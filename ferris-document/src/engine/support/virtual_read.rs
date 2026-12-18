//! The read half of the Virtual `DocField` surface.
//!
//! This module owns what happens after redaction: which virtual fields a
//! projection asks for, how a page is batched, and the per-request memo. The
//! providers, registries and write rules stay in [`super::virtual_fields`].

use super::super::*;
use super::perm::{field_read_allowed, redact_read};
use super::virtual_fields::{
    sql_virtual_field, virtual_field_batch_provider, virtual_field_provider,
};
use ferris_core::{DocumentError, Error, Result, Value};

/// Apply [`redact_read`] and then every virtual field to a document about to be
/// returned.
///
/// This is the single-document form of [`virtual_read_many`]; it computes every
/// virtual field (a detail has no projection) and keeps the historical
/// signature used by the write path.
pub(in crate::engine) fn virtual_read(ctx: &EngineContext<'_>, value: Value) -> Result<Value> {
    let mut values = virtual_read_many(ctx, vec![value], None)?;
    Ok(values.pop().unwrap_or(Value::Null))
}

/// Apply redaction and the virtual fields to a page of documents.
///
/// Redaction runs **first** so a provider cannot observe a `Password` hash or a
/// field above the caller's permlevel, and once more after the providers run so
/// a virtual `Password` field (or one at a restricted permlevel) cannot leak
/// either.
///
/// `projection` is the caller's `ListQuery::fields`: when it is present, only
/// the virtual fields it names are computed. A normal list does not ask for a
/// computed field, so a page with no virtuals in its projection pays **nothing**
/// for them; a detail (`None`) still gets every field. This is the first of the
/// three costs the old per-row loop paid.
///
/// The providers are batched:
///
/// * a [`VirtualFieldBatchProvider`] registered for the `DocType` computes every
///   field it covers in one call (the WASM host, whose guest declares them
///   together, makes one RPC per page);
/// * otherwise each field is computed once for the whole page through
///   [`VirtualFieldContextProvider::compute_many`].
///
/// A field registered with [`register_virtual_field_sql`] is owned by the
/// `SELECT` and is not sent to a provider; it is present on the rows the shape
/// projected it into.
pub(in crate::engine) fn virtual_read_many(
    ctx: &EngineContext<'_>,
    values: Vec<Value>,
    projection: Option<&[String]>,
) -> Result<Vec<Value>> {
    let mut documents: Vec<Value> = values
        .into_iter()
        .map(|value| redact_read(ctx, value))
        .collect();
    let Some(meta) = ctx.meta else {
        return Ok(documents);
    };
    let fields: Vec<&ferris_schema::FieldMeta> = meta
        .fields
        .iter()
        .filter(|field| field.r#virtual && projected(projection, &field.fieldname))
        .collect();
    if fields.is_empty() {
        return Ok(documents);
    }
    if !documents
        .iter()
        .all(|document| matches!(document, Value::Object(_)))
    {
        // A non-object row has no field to compute; the historical contract
        // returns it untouched. Process the object rows one at a time so the
        // batching path keeps its all-objects invariant.
        let mut out = Vec::with_capacity(documents.len());
        for document in documents {
            if matches!(document, Value::Object(_)) {
                let mut single = virtual_read_many(ctx, vec![document], projection)?;
                out.push(single.pop().unwrap_or(Value::Null));
            } else {
                out.push(document);
            }
        }
        return Ok(out);
    }

    // Request memo: only fields whose provider declared itself pure. A page
    // fills the memo for the detail that follows it, and a detail already
    // computed earlier in the same request is not computed again.
    let memo_fields: Vec<&ferris_schema::FieldMeta> = fields
        .iter()
        .copied()
        .filter(|field| {
            field_read_allowed(ctx, field)
                && sql_virtual_field(&ctx.doctype, &field.fieldname).is_none()
                && cacheable_field(ctx, &field.fieldname)
        })
        .collect();
    let memo_keys: Option<Vec<u64>> =
        (!memo_fields.is_empty()).then(|| documents.iter().map(document_key).collect());
    if let Some(keys) = &memo_keys
        && let Some(hit) = memoized_page(ctx, &documents, &memo_fields, keys)
    {
        return Ok(hit);
    }

    let batch = virtual_field_batch_provider(&ctx.doctype);
    let mut batch_fields: Vec<&ferris_schema::FieldMeta> = Vec::new();
    let mut single_fields: Vec<&ferris_schema::FieldMeta> = Vec::new();
    for field in &fields {
        if !field_read_allowed(ctx, field) {
            for document in &mut documents {
                document.remove(&field.fieldname);
            }
            continue;
        }
        if sql_virtual_field(&ctx.doctype, &field.fieldname).is_some() {
            // The shape's `SELECT` materialized it; sending it to a provider
            // would compute the same value twice (and may not have a provider).
            continue;
        }
        if batch
            .as_ref()
            .is_some_and(|provider| provider.covers(&field.fieldname))
        {
            batch_fields.push(field);
        } else {
            single_fields.push(field);
        }
    }

    if let Some(batch) = &batch
        && !batch_fields.is_empty()
    {
        let names: Vec<&str> = batch_fields
            .iter()
            .map(|field| field.fieldname.as_str())
            .collect();
        batch.enrich(ctx, &mut documents, &names)?;
    }

    // Fields are processed in metadata order. The batch already computed its
    // own fields; a per-field provider still sees the earlier values, which is
    // the behaviour the old per-row loop had.
    for field in single_fields {
        let provider = virtual_field_provider(&ctx.doctype, &field.fieldname).ok_or_else(|| {
            Error::Document(DocumentError::VirtualFieldProviderMissing {
                doctype: ctx.doctype.clone(),
                field: field.fieldname.clone(),
            })
        })?;
        let values = provider.compute_many(ctx, &field.fieldname, &documents)?;
        if values.len() != documents.len() {
            return Err(Error::Document(DocumentError::VirtualFieldProviderFailed {
                doctype: ctx.doctype.clone(),
                field: field.fieldname.clone(),
                message: format!(
                    "the provider answered {} values for {} documents",
                    values.len(),
                    documents.len()
                ),
            }));
        }
        for (document, value) in documents.iter_mut().zip(values) {
            document.set(field.fieldname.clone(), value);
        }
    }

    let documents: Vec<Value> = documents
        .into_iter()
        .map(|document| redact_read(ctx, document))
        .collect();
    if let Some(keys) = &memo_keys {
        remember_page(ctx, &documents, &memo_fields, keys);
    }
    Ok(documents)
}

/// Whether `projection` asks for `field`. `None` means "the whole document".
fn projected(projection: Option<&[String]>, field: &str) -> bool {
    projection.is_none_or(|fields| fields.iter().any(|name| name == field))
}

/// A stable hash of the redacted document, used only as a memo key.
///
/// The canonical JSON spelling is the same one the engine persists, so two
/// reads of the same row share a key and a changed column does not. The hash is
/// never trusted for correctness: the memo is scoped to one request and the
/// provider opts in via [`VirtualFieldContextProvider::cacheable`].
#[allow(clippy::collection_is_never_read)] // serde_json::Value is a container; the lint misreads the match
fn document_key(document: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    // A stored row is identified by `name` + `modified`: cheap and stable for
    // the duration of one request. A document without both (a virtual DocType
    // row, a synthetic value) falls back to the canonical JSON, because
    // `Value::Object` is a `HashMap` whose iteration order is not stable.
    let name = document
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let modified = document
        .get("modified")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = if name.is_empty() || modified.is_empty() {
        match document {
            Value::Object(fields) => crate::runtime::canonical_data(fields).unwrap_or_default(),
            other => serde_json::to_string(other).unwrap_or_default(),
        }
    } else {
        format!("{name}\u{0}{modified}")
    };
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The memo key of one `(doctype, field, user, input)` value.
fn memo_key(ctx: &EngineContext<'_>, field: &str, hash: u64) -> crate::auth::VirtualFieldMemoKey {
    let user = ctx.user.as_ref().map_or("", |user| user.id.as_str());
    (
        ctx.doctype.clone(),
        field.to_string(),
        user.to_string(),
        hash,
    )
}

/// Return the page rebuilt from the memo when every cacheable field hits.
///
/// `None` means at least one `(document, field)` is missing; the caller then
/// computes the page normally and fills the memo. A page is all-or-nothing so
/// the batching path never has to mix cached and computed rows.
fn memoized_page(
    ctx: &EngineContext<'_>,
    documents: &[Value],
    fields: &[&ferris_schema::FieldMeta],
    keys: &[u64],
) -> Option<Vec<Value>> {
    if fields.is_empty() || documents.len() != keys.len() {
        return None;
    }
    let mut out = Vec::with_capacity(documents.len());
    for (document, hash) in documents.iter().zip(keys) {
        let mut rebuilt = document.clone();
        for field in fields {
            let value =
                crate::auth::virtual_field_memo_get(&memo_key(ctx, &field.fieldname, *hash))?;
            rebuilt.set(field.fieldname.clone(), value);
        }
        out.push(redact_read(ctx, rebuilt));
    }
    Some(out)
}

/// Store the computed page in the request memo.
fn remember_page(
    ctx: &EngineContext<'_>,
    documents: &[Value],
    fields: &[&ferris_schema::FieldMeta],
    keys: &[u64],
) {
    for (document, hash) in documents.iter().zip(keys) {
        for field in fields {
            if let Some(value) = document.get(&field.fieldname) {
                crate::auth::virtual_field_memo_put(
                    memo_key(ctx, &field.fieldname, *hash),
                    value.clone(),
                );
            }
        }
    }
}

/// Whether the provider that owns `field` opted into the request memo.
fn cacheable_field(ctx: &EngineContext<'_>, field: &str) -> bool {
    if sql_virtual_field(&ctx.doctype, field).is_some() {
        return false;
    }
    if let Some(batch) = virtual_field_batch_provider(&ctx.doctype)
        && batch.covers(field)
    {
        return batch.cacheable();
    }
    virtual_field_provider(&ctx.doctype, field).is_some_and(|provider| provider.cacheable())
}

//! Server-side `fetch_from` / `fetch_if_empty`.
//!
//! Frappe resolves `fetch_from` in the browser when a `Link` changes. That made
//! the Desk and the API disagree: `POST /api/resource` stored a document with
//! the fetched fields empty, and only a Desk form filled them. This module moves
//! the copy to the engine, where every write path reaches it (REST, typed
//! `crud`, `apply`, `create_bulk`), so the stored document is the same whichever
//! surface authored it.
//!
//! ## Rules
//!
//! * `fetch_from = "source.attribute"` reads the document `source` links to and
//!   copies its `attribute` into the field that declares the expression.
//! * `fetch_if_empty = true` only fills a target that is still empty; a value
//!   the caller sent is kept.
//! * The linked document is read **as the caller** (`Permission::Read` plus the
//!   `User Permission` rules). A caller who may not read it gets no values —
//!   the fetch is skipped, never served with system privileges. The read is a
//!   role/owner decision only: a share granted to the caller does not authorize
//!   a server-side fetch, which keeps the fetch from opening a second
//!   connection inside the write's transaction.
//! * A malformed expression, a source field that is not a `Link`, a missing
//!   target field and a linked document that does not exist are **typed**
//!   validation/not-found errors. They are never silently ignored.
//! * A chain that fetches back into itself is refused with a typed error
//!   instead of recursing until the stack runs out.

#![allow(clippy::result_large_err)] // `ferris_core::Error` is the crate-wide type

use super::super::support::{
    DocShape, WriteSink, check_permission, enforce_user_permission_read, read_row_with_shape_via,
};
use super::super::{DocumentEngine, EngineContext, fields_to_value};
use ferris_core::permissions::Permission;
use ferris_core::{Error, Result, ValidationError, Value};
use ferris_schema::{DoctypeMeta, FieldMeta};
use std::collections::{HashMap, HashSet};

/// The longest `fetch_from` chain the resolver follows.
///
/// A legitimate chain is one hop; the recursion only exists so a fetched
/// attribute that is itself blank may resolve its own declaration. Eight hops
/// is far beyond any real declaration and bounds a pathological one.
const MAX_FETCH_DEPTH: usize = 8;

/// One resolved `fetch_from` declaration.
struct FetchSpec {
    /// The `Link` field the local document carries (`customer`).
    source: String,
    /// The attribute on the linked document (`customer_name`).
    attribute: String,
    /// The local field that receives the value.
    target: String,
    /// The local field's declared type, used to coerce the copied value.
    target_fieldtype: String,
    /// Only fill the target while it is empty.
    if_empty: bool,
}

/// Validate the `fetch_from` declarations of `meta` and return them.
///
/// Runs before any read so a broken declaration is a metadata error the author
/// can fix, not a silent no-op.
fn plan(meta: &DoctypeMeta) -> Result<Vec<FetchSpec>> {
    let mut specs = Vec::new();
    for field in &meta.fields {
        let Some((source, attribute)) = parse_spec(field)? else {
            continue;
        };
        // A virtual field is computed on read: there is no column to copy into.
        if field.r#virtual {
            continue;
        }
        // `fetch_from` copies document data. An engine-owned key is stamped by
        // the write path, so a declaration targeting one would forge ownership
        // or lifecycle state; refuse it instead of writing it.
        if super::super::is_engine_field(&field.fieldname) {
            return Err(field_error(
                &field.fieldname,
                "`fetch_from` cannot target an engine-owned field".to_string(),
            ));
        }
        let source_field = meta
            .fields
            .iter()
            .find(|candidate| candidate.fieldname == source)
            .ok_or_else(|| {
                field_error(
                    &field.fieldname,
                    format!(
                        "`fetch_from = \"{source}.{attribute}\"` names `{source}`, which this DocType does not declare"
                    ),
                )
            })?;
        if source_field.fieldtype != "Link" {
            return Err(field_error(
                &field.fieldname,
                format!(
                    "`fetch_from` source `{source}` must be a Link field, not `{}`",
                    source_field.fieldtype
                ),
            ));
        }
        specs.push(FetchSpec {
            source,
            attribute,
            target: field.fieldname.clone(),
            target_fieldtype: field.fieldtype.clone(),
            if_empty: field.fetch_if_empty,
        });
    }
    Ok(specs)
}

/// Split and validate `fetch_from` into `(source, attribute)`.
fn parse_spec(field: &FieldMeta) -> Result<Option<(String, String)>> {
    let Some(raw) = field.fetch_from.as_deref() else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let Some((source, attribute)) = raw.split_once('.') else {
        return Err(field_error(
            &field.fieldname,
            format!("`fetch_from` must be `<link_field>.<field>`, got `{raw}`"),
        ));
    };
    if source.is_empty() || attribute.is_empty() || attribute.contains('.') {
        return Err(field_error(
            &field.fieldname,
            format!("`fetch_from` must be `<link_field>.<field>`, got `{raw}`"),
        ));
    }
    Ok(Some((source.to_string(), attribute.to_string())))
}

fn field_error(field: &str, message: String) -> Error {
    Error::Validation(ValidationError::Field {
        field: field.to_string(),
        message,
    })
}

/// The `DocType` a `Link` field points at.
///
/// A `Dynamic Link` names the doctype in another field (`options` is that
/// field's name), so its value comes from the document. An unresolved dynamic
/// option yields `None` and the fetch is skipped: there is nothing to read.
fn link_doctype(meta: &DoctypeMeta, source: &str, document: &Value) -> Result<Option<String>> {
    let Some(field) = meta
        .fields
        .iter()
        .find(|candidate| candidate.fieldname == source)
    else {
        return Err(field_error(
            source,
            format!("`fetch_from` source `{source}` is not a declared field"),
        ));
    };
    let Some(options) = field
        .options
        .as_deref()
        .map(str::trim)
        .filter(|options| !options.is_empty())
    else {
        return Err(field_error(
            &field.fieldname,
            "a `fetch_from` source needs `options` naming the linked DocType".to_string(),
        ));
    };
    if meta
        .fields
        .iter()
        .any(|candidate| candidate.fieldname == options)
    {
        return Ok(document
            .get(options)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|doctype| !doctype.is_empty())
            .map(str::to_string));
    }
    Ok(Some(options.to_string()))
}

fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.trim().is_empty(),
        _ => false,
    }
}

/// Ensure every statically-known fetch target is materialised **before** a
/// transaction opens.
///
/// `apply`/`create_bulk` prepare rows inside one open transaction on a
/// one-connection pool. A cold metadata lookup for a linked `DocType` would open
/// a second connection and deadlock; warming the cache here keeps the read
/// inside the transaction query-free. A `Dynamic Link` target cannot be known
/// statically and is left to the caller.
pub(in crate::engine) async fn warm(
    engine: &DocumentEngine,
    meta: Option<&DoctypeMeta>,
) -> Result<()> {
    let Some(meta) = meta else {
        return Ok(());
    };
    for field in &meta.fields {
        let Some((source, _)) = parse_spec(field)? else {
            continue;
        };
        let Some(source_field) = meta
            .fields
            .iter()
            .find(|candidate| candidate.fieldname == source)
        else {
            continue;
        };
        if source_field.fieldtype != "Link" {
            continue;
        }
        let Some(options) = source_field
            .options
            .as_deref()
            .map(str::trim)
            .filter(|options| !options.is_empty())
        else {
            continue;
        };
        if meta
            .fields
            .iter()
            .any(|candidate| candidate.fieldname == options)
        {
            continue;
        }
        if ferris_schema::effective_meta(&engine.db, options)
            .await?
            .is_some()
        {
            engine.ensure_table_with(options, None).await?;
        }
    }
    Ok(())
}

/// Copy every declared `fetch_from` into `fields`.
///
/// `changed` is `None` on insert (every declaration applies). On update it is
/// the set of fields the body named: a fetch without `fetch_if_empty` only
/// refreshes when its source changed, and an explicitly sent target is never
/// overwritten.
pub(in crate::engine) async fn apply_fetches(
    engine: &DocumentEngine,
    sink: &mut WriteSink<'_>,
    ctx: &EngineContext<'_>,
    meta: &DoctypeMeta,
    fields: &mut HashMap<String, Value>,
    changed: Option<&HashSet<String>>,
) -> Result<()> {
    let specs = plan(meta)?;
    if specs.is_empty() {
        return Ok(());
    }
    let mut cache: HashMap<(String, String), Value> = HashMap::new();
    for spec in specs {
        let Some(source_value) = fields
            .get(&spec.source)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        if let Some(changed) = changed {
            if changed.contains(&spec.target) {
                continue;
            }
            if !changed.contains(&spec.source) && !spec.if_empty {
                continue;
            }
        }
        if spec.if_empty && !is_blank(fields.get(&spec.target)) {
            continue;
        }
        let document = fields_to_value(fields.clone());
        let Some(doctype) = link_doctype(meta, &spec.source, &document)? else {
            continue;
        };
        let key = (doctype.clone(), source_value.clone());
        if !cache.contains_key(&key) {
            let linked = read_linked(engine, sink, ctx, &doctype, &source_value).await?;
            cache.insert(key.clone(), linked);
        }
        let linked = cache.get(&key).expect("the linked document was just read");
        let value = resolved_field(
            engine,
            sink,
            ctx,
            &doctype,
            linked,
            &spec.attribute,
            &mut Vec::new(),
            0,
        )
        .await?;
        let Some(value) = value else {
            continue;
        };
        fields.insert(
            spec.target.clone(),
            coerce_fetched(&spec.target_fieldtype, value),
        );
    }
    Ok(())
}

/// Read one linked document as the caller.
async fn read_linked(
    engine: &DocumentEngine,
    sink: &mut WriteSink<'_>,
    ctx: &EngineContext<'_>,
    doctype: &str,
    name: &str,
) -> Result<Value> {
    // A linked DocType that was never written has no table yet. `get` ensures it
    // lazily; do the same here so a missing row is `NotFound`, not a SQL error.
    // Inside a batch the table was warmed before the transaction opened.
    engine.ensure_table_with(doctype, None).await?;
    let shape = DocShape::resolve(&engine.db, doctype, sink.dialect(), None).await?;
    let (value, owner) = read_row_with_shape_via(sink, &shape, doctype, name).await?;
    let mut linked_ctx = EngineContext::new(doctype, "");
    linked_ctx.user.clone_from(&ctx.user);
    linked_ctx.allow_anonymous = ctx.allow_anonymous;
    check_permission(&linked_ctx, name, owner.as_deref(), Permission::Read)?;
    enforce_user_permission_read(&linked_ctx, &value)?;
    Ok(value)
}

/// The value of `fieldname` on `document`, resolving that field's own
/// `fetch_from` when it is still empty.
///
/// This is what makes the resolver transitive (a fetched attribute that is
/// itself fetched) and therefore what makes a cycle possible. `stack` holds the
/// `(doctype, name, field)` triples already being resolved; seeing one twice is
/// the cycle.
#[allow(clippy::too_many_arguments)] // the resolver carries the explicit stack and depth
async fn resolved_field(
    engine: &DocumentEngine,
    sink: &mut WriteSink<'_>,
    ctx: &EngineContext<'_>,
    doctype: &str,
    document: &Value,
    fieldname: &str,
    stack: &mut Vec<(String, String, String)>,
    depth: usize,
) -> Result<Option<Value>> {
    if depth > MAX_FETCH_DEPTH {
        return Err(Error::Validation(ValidationError::Invalid(format!(
            "`fetch_from` chain from `{doctype}.{fieldname}` is deeper than {MAX_FETCH_DEPTH} hops"
        ))));
    }
    if !is_blank(document.get(fieldname)) {
        return Ok(document.get(fieldname).cloned());
    }
    let Some(meta) = ferris_schema::effective_meta(&engine.db, doctype).await? else {
        return Ok(None);
    };
    let Some(field) = meta
        .fields
        .iter()
        .find(|candidate| candidate.fieldname == fieldname)
    else {
        return Ok(None);
    };
    let Some((source, attribute)) = parse_spec(field)? else {
        return Ok(None);
    };
    let Some(source_value) = document
        .get(&source)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let Some(target_doctype) = link_doctype(&meta, &source, document)? else {
        return Ok(None);
    };
    let name = document
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let key = (doctype.to_string(), name, fieldname.to_string());
    if stack.contains(&key) {
        return Err(Error::Validation(ValidationError::Invalid(format!(
            "`fetch_from` cycle: {doctype}.{fieldname} resolves back into itself"
        ))));
    }
    stack.push(key);
    let linked = read_linked(engine, sink, ctx, &target_doctype, &source_value).await?;
    let value = Box::pin(resolved_field(
        engine,
        sink,
        ctx,
        &target_doctype,
        &linked,
        &attribute,
        stack,
        depth + 1,
    ))
    .await;
    stack.pop();
    value
}

/// Coerce the copied value to the target field's type.
///
/// The value comes from a JSON document, so a `Check` may be `1` and an `Int`
/// may be `"10"`. Validation runs on the whole document right after the fetch,
/// so an unparseable value is reported there.
fn coerce_fetched(fieldtype: &str, value: Value) -> Value {
    match fieldtype {
        "Check" => Value::from(match &value {
            Value::Bool(flag) => *flag,
            Value::Number(number) => number.as_i64() == Some(1),
            Value::String(text) => matches!(text.as_str(), "1" | "true" | "True"),
            _ => false,
        }),
        "Int" | "Duration" => match &value {
            Value::Number(number) => number.as_i64().map_or_else(|| value.clone(), Value::from),
            Value::String(text) => text
                .parse::<i64>()
                .map_or_else(|_| value.clone(), Value::from),
            _ => value,
        },
        "Float" | "Currency" | "Percent" => match &value {
            Value::Number(number) => number.as_f64().map_or_else(|| value.clone(), Value::from),
            Value::String(text) => text
                .parse::<f64>()
                .map_or_else(|_| value.clone(), Value::from),
            _ => value,
        },
        "JSON" | "Table" => value,
        _ => match &value {
            Value::String(_) | Value::Null => value,
            Value::Bool(flag) => Value::from(flag.to_string()),
            other => Value::from(other.to_string()),
        },
    }
}

//! Virtual DocFields and Virtual DocTypes.
//!
//! Both are Frappe extension points (Virtual DocField: a computed, read-only
//! field; Virtual DocType: a whole data source that lives outside the document
//! tables):
//!
//! * <https://docs.frappe.io/framework/user/en/basics/virtual_docfield>
//! * <https://docs.frappe.io/framework/user/en/basics/doctypes/virtual-doctype>
//!
//! # Why registries instead of traits on the metadata
//!
//! The registry lives in `ferris-document`, not in `ferris-schema`: metadata is
//! serialized and shipped to the browser, and a function/`Arc` cannot cross that
//! boundary. Keeping the provider registration here means the engine stays the
//! single place that resolves a virtual field on read and rejects a write to one,
//! while the metadata only carries the `virtual` flag.
//!
//! # Synchronous providers on purpose
//!
//! The provider signatures are synchronous. An async trait method needs
//! `async_trait` (a dependency this change must not add) or hand-written
//! `Pin<Box<dyn Future …>>` signatures that make every implementation noisier
//! than the data it computes. A provider that needs I/O owns its own bridge: it
//! can block on its own runtime, or pre-compute into memory and return that. The
//! engine calls providers on the read path only, and a virtual field is expected
//! to be cheap and pure — see [`virtual_read`] for the cost note.
//!
//! # Virtual child tables
//!
//! A virtual field whose `fieldtype` is `Table` is the same registry: the
//! provider returns an array of child rows and the engine inserts it like any
//! other computed value. No separate registration or special case exists.

use super::super::*;
use super::virtual_read::virtual_read;
use ferris_core::{DocumentError, Error, Result, Value};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

/// Compute one virtual field from the document as read so far.
///
/// The argument is the redacted document, so a provider never sees a `Password`
/// hash or a field the caller may not read. The returned value is inserted under
/// the field's `fieldname`.
///
/// This is the original, context-free form. It stays supported exactly as it
/// was; a runtime that needs to know *which* `DocType`/field it is answering (a
/// WASM host binding one guest instance to a declaration) registers via
/// [`register_virtual_field_with_context`] instead.
pub type VirtualFieldProvider = fn(&Value) -> Result<Value>;

/// Compute one virtual field with its reading context.
///
/// The engine calls this **after** [`redact_read`], exactly like
/// [`VirtualFieldProvider`]: `document` is the redacted document, `ctx` is the
/// authorized caller's context and `field` is the declared fieldname. A host
/// adapter can therefore dispatch to the component that declared
/// `doctype.field` and still never expose a password hash or a field above the
/// caller's permlevel.
///
/// `Send + Sync` because the process-wide registry outlives a request; a
/// runtime that owns a non-thread-safe instance holds its own lock (see the
/// WASM adapter in `ferris-wasm`).
pub trait VirtualFieldContextProvider: Send + Sync {
    /// Compute the value inserted under `field`.
    ///
    /// # Errors
    ///
    /// The value is not computed when the provider fails; the engine surfaces
    /// the returned [`Error`] unchanged.
    fn compute(&self, ctx: &EngineContext<'_>, field: &str, document: &Value) -> Result<Value>;

    /// Compute `field` for a page of documents in one call.
    ///
    /// The engine calls this **once per field per page** instead of once per
    /// row. The default preserves the historical behaviour by looping
    /// [`Self::compute`], so an existing provider is compatible without
    /// changes; a remote provider (a WASM app) overrides it to make one round
    /// trip. The returned vector is positional: entry *i* is the value for
    /// `documents[i]`, and its length must equal `documents.len()`.
    ///
    /// # Errors
    ///
    /// The whole page fails when the provider fails; the engine surfaces the
    /// returned [`Error`] unchanged and never persists a partial result.
    fn compute_many(
        &self,
        ctx: &EngineContext<'_>,
        field: &str,
        documents: &[Value],
    ) -> Result<Vec<Value>> {
        documents
            .iter()
            .map(|document| self.compute(ctx, field, document))
            .collect()
    }

    /// Whether [`Self::compute`] is a pure function of the redacted document.
    ///
    /// Only a cacheable provider is memoized by a request. The default is
    /// `false`: a provider that reads a clock, a remote service or any state
    /// outside the document must not be reused even when two rows are equal.
    /// The engine still batches a non-cacheable provider; the memo is a second,
    /// independent optimisation.
    fn cacheable(&self) -> bool {
        false
    }
}

/// One batch computation for every virtual field of a page.
///
/// A per-`(doctype, field)` provider cannot batch *across* fields: a page with
/// two virtual fields would still pay two round trips. A runtime that owns all
/// the virtual fields of a `DocType` (the WASM host, whose guest declares them
/// together) registers this additional provider and the engine calls
/// [`Self::enrich`] once for the whole page.
///
/// `fields` are the fieldnames the engine has already authorized and redacted;
/// the provider must set each one on every document. Cross-field dependencies
/// are the provider's business: the engine does not order fields inside one
/// batch, so a field must be derivable from the stored document, not from
/// another virtual field.
pub trait VirtualFieldBatchProvider: Send + Sync {
    /// Whether this provider can compute `field`.
    fn covers(&self, field: &str) -> bool;

    /// Set `fields` on every document in `documents`.
    fn enrich(
        &self,
        ctx: &EngineContext<'_>,
        documents: &mut [Value],
        fields: &[&str],
    ) -> Result<()>;

    /// Whether the whole batch is a pure function of the redacted documents.
    fn cacheable(&self) -> bool {
        false
    }
}

/// Adapt the original `fn` provider to the context-aware registry.
struct FnVirtualFieldProvider(VirtualFieldProvider);

impl VirtualFieldContextProvider for FnVirtualFieldProvider {
    fn compute(&self, _ctx: &EngineContext<'_>, _field: &str, document: &Value) -> Result<Value> {
        (self.0)(document)
    }

    /// The legacy `fn` form is documented as a cheap, pure computation, so the
    /// request memo may reuse it.
    fn cacheable(&self) -> bool {
        true
    }
}

/// A data source for a Virtual DocType.
///
/// The engine authorizes the action **before** calling the provider; the
/// provider is responsible for fetching/storing the real data and for applying
/// its own row-level access rules if its backend has finer-grained ownership
/// than the DocType metadata can express.
///
/// `list` receives the same [`ListQuery`] the SQL list path receives. It owns
/// filtering, ordering and pagination: it returns the page the query's
/// `limit`/`offset` ask for. `count` answers the number of rows matching the
/// query **ignoring** `limit`/`offset`, and is what the engine reports as the
/// list total. The default implementation returns `list(...).len()`, which is
/// only correct for a provider whose `list` already ignores pagination — a
/// paginating provider must override `count`, or its total would be the page
/// size (the defect A9 of `frappe-basics-audit.md` recorded).
///
/// `create`/`update` own naming — a provider that returns a document without a
/// `name` gets a typed error instead of an invented one.
pub trait VirtualDoctypeProvider: Send + Sync {
    fn list(&self, ctx: &EngineContext<'_>, query: &ListQuery) -> Result<Vec<Value>>;
    fn get(&self, ctx: &EngineContext<'_>, name: &str) -> Result<Value>;
    fn create(&self, ctx: &EngineContext<'_>, data: Value) -> Result<Value>;
    fn update(&self, ctx: &EngineContext<'_>, name: &str, data: Value) -> Result<Value>;
    fn delete(&self, ctx: &EngineContext<'_>, name: &str) -> Result<()>;

    /// The total number of rows matching `query`, page bounds ignored.
    ///
    /// The default calls [`Self::list`] with the same query and counts what it
    /// returns, preserving the historical behaviour for a provider that does
    /// not paginate. Override it whenever `list` honours `limit`/`offset`.
    fn count(&self, ctx: &EngineContext<'_>, query: &ListQuery) -> Result<u64> {
        Ok(self.list(ctx, query)?.len() as u64)
    }
}

type FieldKey = (String, String);

static VIRTUAL_FIELDS: OnceLock<RwLock<HashMap<FieldKey, Arc<dyn VirtualFieldContextProvider>>>> =
    OnceLock::new();
static VIRTUAL_DOCTYPES: OnceLock<RwLock<HashMap<String, Arc<dyn VirtualDoctypeProvider>>>> =
    OnceLock::new();

fn fields_registry() -> &'static RwLock<HashMap<FieldKey, Arc<dyn VirtualFieldContextProvider>>> {
    VIRTUAL_FIELDS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn doctypes_registry() -> &'static RwLock<HashMap<String, Arc<dyn VirtualDoctypeProvider>>> {
    VIRTUAL_DOCTYPES.get_or_init(|| RwLock::new(HashMap::new()))
}

static VIRTUAL_FIELD_BATCHES: OnceLock<
    RwLock<HashMap<String, Arc<dyn VirtualFieldBatchProvider>>>,
> = OnceLock::new();
static SQL_VIRTUAL_FIELDS: OnceLock<RwLock<HashMap<FieldKey, String>>> = OnceLock::new();

fn field_batches_registry() -> &'static RwLock<HashMap<String, Arc<dyn VirtualFieldBatchProvider>>>
{
    VIRTUAL_FIELD_BATCHES.get_or_init(|| RwLock::new(HashMap::new()))
}

fn sql_fields_registry() -> &'static RwLock<HashMap<FieldKey, String>> {
    SQL_VIRTUAL_FIELDS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Register the context-free provider for `doctype.field`.
///
/// Re-registering the same pair replaces the previous provider, which makes this
/// idempotent for a dev server that reloads a plugin: repeated registration must
/// not stack duplicates or leak the old function.
pub fn register_virtual_field(doctype: &str, field: &str, provider: VirtualFieldProvider) {
    register_virtual_field_with_context(doctype, field, Arc::new(FnVirtualFieldProvider(provider)));
}

/// Register a context-aware provider for `doctype.field`.
///
/// The engine passes the reading [`EngineContext`] and the field name to
/// [`VirtualFieldContextProvider::compute`], which is what lets a runtime bind a
/// declaration to an instance (for example, one WASM app per
/// `(doctype, field)`). It is the same registry as [`register_virtual_field`],
/// with the same idempotency: re-registering the pair replaces the previous
/// provider, so a hot reload rebinds instead of stacking.
pub fn register_virtual_field_with_context(
    doctype: &str,
    field: &str,
    provider: Arc<dyn VirtualFieldContextProvider>,
) {
    fields_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert((doctype.to_string(), field.to_string()), provider);
}

/// Register the data-source provider for a Virtual DocType.
///
/// Assigning the same DocType again replaces the previous provider for the same
/// idempotency reason as [`register_virtual_field`].
pub fn register_virtual_doctype(doctype: &str, provider: Arc<dyn VirtualDoctypeProvider>) {
    doctypes_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(doctype.to_string(), provider);
}

/// Register the batch provider for every virtual field of `doctype`.
///
/// It supplements, not replaces, the per-`(doctype, field)` providers: the
/// engine uses it for a page when it covers the requested field and falls back
/// to the per-field provider otherwise. Re-registering the same `DocType`
/// replaces the previous batch provider, like the other registries.
pub fn register_virtual_field_batch(doctype: &str, provider: Arc<dyn VirtualFieldBatchProvider>) {
    field_batches_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(doctype.to_string(), provider);
}

/// Declare that `doctype.field` is computed by a SQL expression.
///
/// The expression is **trusted Rust code**, never guest input: it is inserted
/// verbatim in the list/detail `SELECT` as `(expression) AS field`. The
/// registered field must also be declared `virtual` in the `DocType` metadata;
/// the engine uses the declared `fieldtype` to decode the result. A field
/// registered here does not need a provider: the database owns it. Register a
/// dialect-portable expression (or register the provider as well) when the site
/// can run on more than one backend.
pub fn register_virtual_field_sql(doctype: &str, field: &str, expression: impl Into<String>) {
    sql_fields_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert((doctype.to_string(), field.to_string()), expression.into());
}

pub(super) fn virtual_field_provider(
    doctype: &str,
    field: &str,
) -> Option<Arc<dyn VirtualFieldContextProvider>> {
    fields_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(doctype.to_string(), field.to_string()))
        .cloned()
}

pub(super) fn virtual_field_batch_provider(
    doctype: &str,
) -> Option<Arc<dyn VirtualFieldBatchProvider>> {
    field_batches_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(doctype)
        .cloned()
}

pub(super) fn sql_virtual_field(doctype: &str, field: &str) -> Option<String> {
    sql_fields_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(doctype.to_string(), field.to_string()))
        .cloned()
}

/// Every SQL-backed virtual field of `doctype`, as `(field, expression)`.
///
/// `DocShape::resolve` matches these against the declared `virtual` fields, so a
/// registration for a field the metadata does not declare is ignored instead of
/// inventing a column.
pub(in crate::engine) fn sql_virtual_fields(doctype: &str) -> Vec<(String, String)> {
    sql_fields_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|((owner, _), _)| owner == doctype)
        .map(|((_, field), expression)| (field.clone(), expression.clone()))
        .collect()
}

pub(in crate::engine) fn virtual_doctype_provider(
    doctype: &str,
) -> Option<Arc<dyn VirtualDoctypeProvider>> {
    doctypes_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(doctype)
        .cloned()
}

/// Whether the context's DocType is a Virtual DocType.
///
/// The declaration usually travels on the context (`EngineContext::meta`). When
/// it does not — the WASM host's generic docstore context is built from the
/// `DocType` name alone — the registry is the second source: a virtual DocType
/// has no `tab…` shape, so treating it as a stored one would silently read an
/// empty table instead of calling its provider (audit A9).
pub(in crate::engine) fn is_virtual(ctx: &EngineContext<'_>) -> bool {
    ctx.meta.map(|meta| meta.is_virtual).unwrap_or_else(|| {
        ferris_schema::registry::get_doctype(&ctx.doctype).is_some_and(|meta| meta.is_virtual)
    })
}

/// Reject a body that tries to write a field the DocType declares `virtual`.
///
/// Virtual fields are computed on read; accepting a value would persist a value
/// the next read silently overwrites, which is the "silent success" defect
/// `AGENTS.md` §4 forbids. Returns the first offending field so the caller learns
/// exactly which one is read-only.
pub(in crate::engine) fn reject_virtual_field_writes(
    ctx: &EngineContext<'_>,
    fields: &HashMap<String, Value>,
) -> Result<()> {
    let Some(meta) = ctx.meta else {
        return Ok(());
    };
    for field in &meta.fields {
        if field.r#virtual && fields.contains_key(&field.fieldname) {
            return Err(Error::Document(DocumentError::VirtualFieldReadOnly {
                doctype: ctx.doctype.clone(),
                field: field.fieldname.clone(),
            }));
        }
    }
    Ok(())
}

/// Finish a provider write: redact it and require the provider to have named it.
///
/// The engine does not mint a name for a Virtual DocType: the provider owns its
/// identifiers, and inventing one here would create a name the provider cannot
/// resolve on the next read.
pub(in crate::engine) fn finish_virtual_write(
    ctx: &EngineContext<'_>,
    value: Value,
) -> Result<Value> {
    let named = value
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty());
    if !named {
        return Err(Error::Validation(ValidationError::Invalid(format!(
            "the provider for virtual DocType `{}` returned a document without a `name`",
            ctx.doctype
        ))));
    }
    virtual_read(ctx, value)
}

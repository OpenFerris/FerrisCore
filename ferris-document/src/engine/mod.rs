//! Metadata-driven document engine.
//!
//! A single storage layout underpins **both** the typed `#[doctype]` path and
//! the dynamic REST/Desk path, so every write goes through the same lifecycle:
//! validation, lifecycle hooks and (when a user is provided) permissions.
//!
//! Tables are `tab<DocType>` with fixed standard columns plus one real column
//! per declared field (and one table per child table); the document `Value` is
//! reconstructed on read. The column list is **not** written here: it lives in
//! [`ferris_schema::migration::document_columns`], which the migration runner
//! uses too. The engine used to carry its own copy of the `CREATE TABLE`, and
//! the two definitions were incompatible.
//!
//! There is no `data` JSON blob (ADR 0001): columns are the only source of
//! truth, so filters and indexes see every declared field.

use crate::filters::{self, ListFilter};
use ferris_core::User;
use ferris_core::hooks::{DocStatus, DocumentHook};
use ferris_core::{Error, Result, ValidationError, Value};
use ferris_db::{Db, Dialect};
use ferris_schema::DoctypeMeta;
use ferris_schema::contract::NamingType;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};

/// Portable list parameters for the engine (filtering happens in Rust).
#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    /// Legacy equality filters (raw `HashMap` equality on parsed fields).
    pub filters: HashMap<String, Value>,
    /// Structural operator filters (`[[field, op, value, or?], …]`).
    pub filter_ops: Vec<ListFilter>,
    pub fields: Option<Vec<String>>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    /// Column ordering: `"field"`, `"field asc"` or `"field desc"`.
    pub order_by: Option<String>,
    /// Case-insensitive text match over the document's string values.
    ///
    /// The engine answers it from the database's native full-text index when one
    /// is available, which is a **token** match (`alpha` finds `alpha`, not
    /// `alphabet`); without an index it falls back to a case-insensitive
    /// substring scan of every string leaf of the document.
    pub search: Option<String>,
    /// Restrict the result to these document names.
    ///
    /// This is how a predicate the document itself cannot answer is fed to the
    /// engine: the caller resolves it against its own side tables (see
    /// `only_liked` in the API layer) and the engine keeps doing the filtering.
    pub only_names: Option<HashSet<String>>,
    /// Page after this keyset boundary instead of after `offset` rows.
    ///
    /// Cursor paging is what a migration uses: the boundary is a key, not a
    /// position, so a row written while the walk runs cannot shift a page and
    /// skip or repeat another. `offset` is ignored when a cursor is set.
    pub cursor: Option<crate::ListCursor>,
}

/// One page of a list: its rows, the filtered total, and the token that asks
/// for the next page.
///
/// `next_cursor` is `None` exactly when there is no following row. A short page
/// is already the end; a full page asks the engine for one row after its last
/// key (a keyset `LIMIT 1` probe) before handing out a token, so a caller never
/// has to make one extra request to discover the end.
#[derive(Debug, Clone)]
pub struct ListPage {
    pub documents: Vec<Value>,
    pub total: u64,
    pub next_cursor: Option<String>,
}

impl ListQuery {
    pub fn matches(&self, value: &Value) -> bool {
        if !filters::matches_filters(value, &self.filters, &self.filter_ops) {
            return false;
        }
        if let Some(only) = &self.only_names {
            match value.get("name").and_then(Value::as_str) {
                Some(name) if only.contains(name) => {}
                _ => return false,
            }
        }
        if let Some(needle) = &self.search {
            let needle = needle.to_lowercase();
            if needle.is_empty() {
                return true;
            }
            if !contains_string(value, &needle) {
                return false;
            }
        }
        true
    }
}

/// Recursively search all string leaves of `value` for `needle` (case-insensitive).
fn contains_string(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(s) => s.to_lowercase().contains(needle),
        Value::Object(map) => map.values().any(|v| contains_string(v, needle)),
        Value::Array(items) => items.iter().any(|v| contains_string(v, needle)),
        _ => false,
    }
}

/// `tab<DocType>` table name, validated as an identifier.
///
/// Re-exported from [`ferris_schema::migration`]: the engine and the migration
/// runner must derive it identically, and two copies of this rule meant
/// `tabToDo` and `"tabToDo"` — two physical tables on Postgres.
pub use ferris_schema::migration::document_table as table_name;

/// Quote a runtime-derived identifier for the dialect in play.
fn q(dialect: Dialect, name: &str) -> Result<String> {
    Ok(ferris_db::sql::Ident::new(name)?.quote(dialect))
}

fn docstatus_str(status: DocStatus) -> &'static str {
    match status {
        DocStatus::Draft => "draft",
        DocStatus::Submitted => "submitted",
        DocStatus::Cancelled => "cancelled",
    }
}

fn docstatus_from_str(value: &str) -> DocStatus {
    match value {
        "submitted" => DocStatus::Submitted,
        "cancelled" => DocStatus::Cancelled,
        _ => DocStatus::Draft,
    }
}

/// Serde-backed [`DocumentHook`] so hooks can run over an untyped document.
struct MapDocument {
    doctype: String,
    name: String,
    fields: HashMap<String, Value>,
    is_new: bool,
}

impl DocumentHook for MapDocument {
    fn doctype(&self) -> &str {
        &self.doctype
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn get_field(&self, field: &str) -> Option<&Value> {
        self.fields.get(field)
    }
    fn set_field(&mut self, field: String, value: Value) {
        self.fields.insert(field, value);
    }
    fn get_fields(&self) -> &HashMap<String, Value> {
        &self.fields
    }
    fn is_new(&self) -> bool {
        self.is_new
    }
    fn docstatus(&self) -> DocStatus {
        self.fields
            .get("docstatus")
            .and_then(|v| v.as_str())
            .map(docstatus_from_str)
            .unwrap_or(DocStatus::Draft)
    }
    fn set_docstatus(&mut self, status: DocStatus) {
        self.fields
            .insert("docstatus".to_string(), Value::from(docstatus_str(status)));
    }
    fn owner(&self) -> &str {
        self.fields
            .get("owner")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }
    fn set_owner(&mut self, owner: String) {
        self.fields.insert("owner".to_string(), Value::from(owner));
    }
    fn modified_by(&self) -> &str {
        self.fields
            .get("modified_by")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    }
    fn set_modified_by(&mut self, user: String) {
        self.fields
            .insert("modified_by".to_string(), Value::from(user));
    }
}

fn to_fields(data: &Value) -> Result<HashMap<String, Value>> {
    match data {
        Value::Object(map) => Ok(map.clone()),
        _ => Err(Error::Validation(ValidationError::Invalid(
            "document must be an object".to_string(),
        ))),
    }
}

/// Parse a `FieldMeta::default` string into the value its `fieldtype` implies.
///
/// Defaults are declared as strings in the registry, so a `Check` default of
/// `"1"` or an `Int` default of `"10"` has to become the typed value validation
/// expects. An unparseable number falls back to the string, which validation
/// then reports as a bad value.
fn coerce_default(fieldtype: &str, default: &str) -> Value {
    match fieldtype {
        "Check" => Value::from(matches!(default, "1" | "true" | "True")),
        // `"Long Int"` used to sit next to `"Int"`: a fieldtype no producer in
        // the repo emits (verified by grep across all crates, ), so
        // it only existed to launder a typo. The registry's allowlist now
        // rejects it outright; `"Int"` is the only integer fieldtype.
        "Int" => default
            .parse::<i64>()
            .map_or_else(|_| Value::from(default), Value::from),
        "Float" | "Currency" | "Percent" => default
            .parse::<f64>()
            .map_or_else(|_| Value::from(default), Value::from),
        // A `JSON` default is declared as JSON text (`"[]"`, `"{}"`), and the
        // validator requires an object or array. Parsing it here is what makes
        // the declaration mean the value it spells instead of a string that the
        // write is then right to reject.
        "JSON" => match serde_json::from_str::<serde_json::Value>(default) {
            Ok(json @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
                Value::from_json(json)
            }
            _ => Value::from(default),
        },
        _ => Value::from(default),
    }
}

fn fields_to_value(fields: HashMap<String, Value>) -> Value {
    Value::Object(fields.into_iter().collect())
}

/// Settings used by every engine operation.
///
/// **Security:** the engine is default-deny. When `user` is `None`, write
/// operations are rejected with an authorization error unless `allow_anonymous`
/// was explicitly opted in. Prefer resolving the real caller (e.g. via
/// [`crate::with_user`]) over relaxing this flag.
pub struct EngineContext<'a> {
    pub meta: Option<&'a DoctypeMeta>,
    pub doctype: String,
    pub naming_series: String,
    /// How a new document's `name` is minted. Resolved from the doctype's
    /// declaration at construction, so a context that only knows the series
    /// keeps the historical behaviour (series if any, else UUID).
    pub naming_type: NamingType,
    /// Field the name is read from when `naming_type` is
    /// [`NamingType::Field`].
    pub naming_field: Option<String>,
    pub user: Option<User>,
    pub allow_anonymous: bool,
    /// Accept a caller-supplied `name` even when the DocType mints it from a
    /// series/hash/random strategy.
    ///
    /// Only trusted Rust controller paths (`crud` typed inserts) set this; an
    /// HTTP/plugin context leaves it false so a client cannot mint an official
    /// invoice number before the counter does (DOC-16).
    pub allow_explicit_name: bool,
    /// Suppress the plugin `doctype-event` forwarder for this write
    /// (`docstore::write-no-events`): the row is persisted and stamped exactly
    /// as usual, but no guest handler re-enters on it. Used to break the
    /// reentrancy loop a plugin creates when it reacts to its own write.
    pub suppress_events: bool,
    /// The canonical `modified` the client read before this write.
    ///
    /// `update`, `submit`, `cancel` and `delete` compare it with the stored
    /// `modified` **before** writing; a mismatch is a
    /// [`ferris_core::DocumentError::VersionConflict`]. `None` opts out, and
    /// `create` ignores it.
    pub expected_version: Option<String>,
    /// Leave `Password` fields unmasked on read.
    ///
    /// This is an internal authentication-store privilege, not a role: the
    /// login flow has to verify a password against the stored Argon2 hash, and
    /// no HTTP caller may ever see it — including a System Manager. Request
    /// contexts must leave this false; only
    /// `ferris_auth::store_support::system_context` opts in.
    pub reveal_password_hash: bool,
    /// Allow [`DocumentEngine::read_secret`] to decrypt `Secret` fields.
    ///
    /// A separate privilege from [`Self::reveal_password_hash`] because the two
    /// hand out different things: that one returns a hash to compare against,
    /// this one returns the plaintext a connector has to sign or authenticate
    /// with. Neither is a role, and neither is set on a request-derived context.
    /// Reads still mask `Secret` values either way; only this flag makes the
    /// plaintext reachable at all.
    pub reveal_secrets: bool,
    /// The clock, zone and `:Token` values dynamic defaults resolve against.
    ///
    /// See [`DefaultContext`]. `Today`, `Now`, `__user` and `:Token` defaults
    /// read it; a literal default never does.
    pub defaults: DefaultContext,
}

impl<'a> EngineContext<'a> {
    pub fn new(doctype: impl Into<String>, naming_series: impl Into<String>) -> Self {
        let naming_series = naming_series.into();
        let naming_type = NamingType::resolve(None, &naming_series);
        Self {
            meta: None,
            doctype: doctype.into(),
            naming_series,
            naming_type,
            naming_field: None,
            user: None,
            allow_anonymous: false,
            allow_explicit_name: false,
            suppress_events: false,
            expected_version: None,
            reveal_password_hash: false,
            reveal_secrets: false,
            defaults: DefaultContext::default(),
        }
    }

    /// Declare the naming strategy explicitly, overriding the implicit
    /// resolution from the series. `field` is only meaningful for
    /// [`NamingType::Field`].
    pub fn with_naming(mut self, naming_type: NamingType, field: Option<String>) -> Self {
        self.naming_type = naming_type;
        self.naming_field = field;
        self
    }

    /// Trust a Rust caller's explicit `name` for a series-backed DocType.
    ///
    /// The typed `crud` path sets this; request contexts must not.
    #[must_use]
    pub fn with_explicit_name(mut self) -> Self {
        self.allow_explicit_name = true;
        self
    }

    /// Suppress the plugin `doctype-event` forwarder for this operation.
    pub fn suppress_events(mut self) -> Self {
        self.suppress_events = true;
        self
    }

    /// Require the stored row to still carry this `modified` value.
    ///
    /// The engine compares it before writing an `update`/`submit`/`cancel`/
    /// `delete`; a mismatch is [`ferris_core::DocumentError::VersionConflict`].
    /// `create` ignores it.
    pub fn with_expected_version(mut self, expected: impl Into<String>) -> Self {
        self.expected_version = Some(expected.into());
        self
    }

    /// Let `Password` fields through `redact_read` unmasked.
    ///
    /// Only the authentication store needs this (to verify a login against the
    /// stored hash). Never call it on a context built from an HTTP request:
    /// the API response redaction is what keeps hashes off every wire.
    #[must_use]
    pub const fn reveal_password_hash(mut self) -> Self {
        self.reveal_password_hash = true;
        self
    }

    /// Let [`DocumentEngine::read_secret`] decrypt `Secret` fields.
    ///
    /// Only a trusted server-side runtime opts in (the integrations/email
    /// connectors loading their own credentials). Never call it on a context
    /// built from an HTTP request: the plaintext never travels on a wire, and a
    /// read still returns [`ferris_core::secret::SECRET_MASK`] whatever this
    /// says.
    #[must_use]
    pub const fn reveal_secrets(mut self) -> Self {
        self.reveal_secrets = true;
        self
    }

    pub fn with_meta(mut self, meta: &'a DoctypeMeta) -> Self {
        self.meta = Some(meta);
        self
    }

    pub fn with_user(mut self, user: &User) -> Self {
        self.user = Some(user.clone());
        self
    }

    /// Explicitly allow anonymous (unauthenticated) access to this operation.
    ///
    /// Only use for genuinely public write paths; keep the default otherwise.
    pub fn allow_anonymous(mut self, ok: bool) -> Self {
        self.allow_anonymous = ok;
        self
    }
}

/// One write of a [`DocumentEngine::apply`] batch: the operation together with
/// the DocType-specific context it runs under (doctype, naming series, user,
/// metadata).
pub struct ApplyOp<'a> {
    /// The context of the op's DocType.
    pub ctx: EngineContext<'a>,
    /// The write to perform.
    pub op: ApplyKind,
    /// Optional batch-local handle for this op's row.
    ///
    /// A `create`/`upsert` registers the resulting name (including one minted
    /// by a naming series) under this handle; a later `update`/`delete`/
    /// `submit`/`cancel` in the same batch names the row through it — or
    /// through `$ref` inside another document's body — instead of knowing the
    /// name in advance. Handles are unique inside one batch and only resolve to
    /// rows written **earlier** in the same call. An op that addresses an
    /// existing row takes exactly one of `name` (the [`ApplyKind`] field) and
    /// `reference`.
    pub reference: Option<String>,
}

/// The body of an [`ApplyOp`].
pub enum ApplyKind {
    /// Insert a new row.
    ///
    /// Unlike [`Self::Upsert`] this never updates: a name that already exists
    /// is [`DocumentError::AlreadyExists`]. It exists so a batch can create a
    /// row without turning a duplicate into a silent overwrite; a series-backed
    /// DocType still mints its name inside the transaction.
    Create(Value),
    /// Create-or-update by the body's `name`, like `docstore::upsert`.
    Upsert(Value),
    /// Update the named row with the body.
    Update {
        /// Row name.
        name: String,
        /// Partial JSON body.
        data: Value,
    },
    /// Delete the named row.
    Delete {
        /// Row name.
        name: String,
    },
    /// Submit the named draft row: `Draft -> Submitted`.
    ///
    /// The transition runs inside the batch transaction (before-hooks,
    /// validation, the row write and its version row), and its after-points are
    /// delivered with the rest of the batch once it commits. Submitting a row
    /// that is already submitted is [`DocumentError::InvalidTransition`]
    /// (`409 conflict`): the request is well formed but disagrees with the
    /// stored state, so the caller must re-read the document.
    Submit {
        /// Row name.
        name: String,
    },
    /// Cancel the named submitted row: `Submitted -> Cancelled`.
    ///
    /// Same transactional and after-point contract as [`Self::Submit`]. A
    /// draft cannot be cancelled: that is [`DocumentError::InvalidTransition`]
    /// too, not a silent no-op.
    Cancel {
        /// Row name.
        name: String,
    },
}

/// Metadata-driven document engine.
#[derive(Debug, Clone)]
pub struct DocumentEngine {
    db: Db,
    ensured: Arc<OnceLock<RwLock<HashSet<String>>>>,
}

/// The tables already ensured for each process-wide `Db` identity.
///
/// `DocumentEngine::new` is cheap and is called per request in the observability
/// path; the cache must therefore outlive one engine. Keying it by `Db::id`
/// means every clone of one pool shares the same set, and a second database in
/// the same process starts with its own.
static ENSURED_BY_DB: OnceLock<RwLock<HashMap<u64, Arc<OnceLock<RwLock<HashSet<String>>>>>>> =
    OnceLock::new();

fn ensured_for(db_id: u64) -> Arc<OnceLock<RwLock<HashSet<String>>>> {
    let map = ENSURED_BY_DB.get_or_init(|| RwLock::new(HashMap::new()));
    // Every engine construction looks the entry up; the write lock is only
    // needed the first time a database is seen. Keeping it a `RwLock` turns the
    // common path into a shared read instead of serialising every request on one
    // process-wide mutex (audit finding 16).
    if let Some(entry) = map
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&db_id)
    {
        return Arc::clone(entry);
    }
    let mut map = map.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(map.entry(db_id).or_default())
}

pub(crate) mod defaults;
mod read;
mod search;
mod secret;
mod shares;
pub(crate) mod support;
mod write;

pub use defaults::DefaultContext;
pub use write::{AppCommandScope, DEFAULT_APP_COMMAND_TTL_SECONDS, purge_expired_app_commands};

pub use support::SYSTEM_FIELDS;
pub(crate) use support::is_engine_field;
pub use support::{
    VirtualDoctypeProvider, VirtualFieldBatchProvider, VirtualFieldContextProvider,
    VirtualFieldProvider, register_virtual_doctype, register_virtual_field,
    register_virtual_field_batch, register_virtual_field_sql, register_virtual_field_with_context,
};

/// Whether the installed `User Permission` rules admit `document`.
///
/// This is the same predicate the engine applies row by row on reads and
/// writes, exposed so `platform.can` can answer a row-level question instead of
/// only the DocType-level policy. `ctx.meta` must be the effective metadata
/// (the link fields are what make a rule about another DocType reachable), and
/// `ctx.user` is the caller being asked about; a superuser is unrestricted.
#[must_use]
pub fn user_permission_allows_document(ctx: &EngineContext<'_>, document: &Value) -> bool {
    support::user_permission_allows(ctx, document)
}

#[cfg(test)]
mod tests;

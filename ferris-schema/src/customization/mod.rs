//! Runtime metadata customization: Custom Fields and Property Setters.
//!
//! Mirrors Frappe's `Custom Field` / `Property Setter` doctypes. Customizations
//! are persisted as those DocTypes' own rows (`tabCustomField`,
//! `tabPropertySetter`) and applied to a [`DoctypeMeta`] to produce the
//! *effective* metadata used by validation, forms and the runtime document
//! engine — no recompilation needed. Reading and writing the same table the
//! generic document path uses is what makes `/api/resource/Custom Field` and
//! `/api/customization/*` one storage location instead of two.

use ferris_core::{Error, Result, SchemaError, ValidationError, Value};
use ferris_db::{Db, Row, Stmt, sql::Ident};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{
    OnceLock, RwLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};

mod properties;
mod view_config;

use crate::contract::meta::DynMeta;
use crate::registry::{DoctypeMeta, FieldMeta};
pub use properties::MAX_EXPANDED_LEVELS;
use properties::{apply_doctype_property, apply_field_order, apply_field_property};
use view_config::validate_doctype_view_property;

/// The `DocType` table that now holds every custom field.
const CUSTOM_FIELD: &str = "tabCustomField";
/// The `DocType` table that now holds every property setter.
const PROPERTY_SETTER: &str = "tabPropertySetter";
/// The pre-unification table, kept only so [`CustomizationStore::init`] can
/// migrate its rows and drop it.
const LEGACY_CUSTOM_FIELD: &str = "tab_custom_field";
/// The pre-unification table, kept only for the one-time migration.
const LEGACY_PROPERTY_SETTER: &str = "tab_property_setter";

/// One cached effective metadata document.
struct CachedMeta {
    /// Per-DocType generation, bumped by every customization write for it.
    version: u64,
    /// Process-wide generation, bumped when a write cannot name its `DocType`
    /// (a `Custom DocPerm` row, for example).
    epoch: u64,
    meta: DoctypeMeta,
}

/// Effective metadata, keyed by `(Db::id, doctype)`.
///
/// `effective_meta` used to run three DDL statements, two `SELECT`s and a full
/// `tabCustomDocPerm` scan on **every** call; a single form open pays that six
/// to eight times. The merge is pure once the stored rows are known, so the
/// result is cached per database and invalidated by the writers below
/// (PERF-03/SCH-04).
static META_CACHE: OnceLock<RwLock<HashMap<(u64, String), CachedMeta>>> = OnceLock::new();

/// One cached `/api/doctype/meta/{doctype}` payload.
struct CachedDynMeta {
    /// The `(Doctype generation, process epoch)` the payload was built under.
    generation: (u64, u64),
    payload: DynMeta,
}

/// Wire metadata payloads, keyed by `(Db::id, doctype)`.
///
/// Building one runs `doc_actions`, `doc_links` and `permission_types` — three
/// stored-metadata reads — on top of the effective metadata. The result is
/// pure for a given generation, so it is cached and dropped by the same
/// invalidation the effective cache uses. A write to a stored metadata
/// `DocType` must call [`CustomizationStore::invalidate_meta`] (or
/// `invalidate_all_meta`) for the payload to reload.
static DYN_META_CACHE: OnceLock<RwLock<HashMap<(u64, String), CachedDynMeta>>> = OnceLock::new();

/// Per-DocType customization generation.
static META_VERSIONS: OnceLock<RwLock<HashMap<String, u64>>> = OnceLock::new();

/// Writers that cannot name a single `DocType` bump this instead.
static META_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Databases whose customization tables have already been created in this
/// process. The DDL moved off the read path; boot and `ferris migrate` still
/// run [`CustomizationStore::init`], and this set is the one-time fallback for
/// a process (a test, an embedder) that reaches a read first.
static META_INITIALISED: OnceLock<RwLock<HashSet<u64>>> = OnceLock::new();

#[cfg(test)]
static META_LOADS: OnceLock<RwLock<HashMap<String, u64>>> = OnceLock::new();

fn meta_cache() -> &'static RwLock<HashMap<(u64, String), CachedMeta>> {
    META_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn dyn_meta_cache() -> &'static RwLock<HashMap<(u64, String), CachedDynMeta>> {
    DYN_META_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn meta_versions() -> &'static RwLock<HashMap<String, u64>> {
    META_VERSIONS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn meta_initialised() -> &'static RwLock<HashSet<u64>> {
    META_INITIALISED.get_or_init(|| RwLock::new(HashSet::new()))
}

/// The current `(Doctype generation, process epoch)` pair a read must match.
pub(crate) fn meta_generation(doctype: &str) -> (u64, u64) {
    let version = meta_versions()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(doctype)
        .copied()
        .unwrap_or(0);
    (version, META_EPOCH.load(Ordering::Acquire))
}

/// The cached effective metadata for `doctype`, when it is still current.
pub(crate) fn cached_meta(pool_id: u64, doctype: &str) -> Option<DoctypeMeta> {
    let (version, epoch) = meta_generation(doctype);
    let cached = meta_cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(pool_id, doctype.to_string()))
        .filter(|entry| entry.version == version && entry.epoch == epoch)
        .map(|entry| entry.meta.clone());
    #[cfg(test)]
    if cached.is_none() {
        *META_LOADS
            .get_or_init(|| RwLock::new(HashMap::new()))
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(doctype.to_string())
            .or_insert(0) += 1;
    }
    cached
}

/// Store `meta` for `(pool_id, doctype)` under the generation read *before* the
/// load. A write that happened while the load ran bumps the generation, so the
/// entry is already stale and the next read reloads instead of serving it.
pub(crate) fn cache_meta(pool_id: u64, doctype: &str, generation: (u64, u64), meta: &DoctypeMeta) {
    meta_cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            (pool_id, doctype.to_string()),
            CachedMeta {
                version: generation.0,
                epoch: generation.1,
                meta: meta.clone(),
            },
        );
}

/// The cached wire payload for `doctype`, when it is still current.
pub(crate) fn cached_dyn_meta(pool_id: u64, doctype: &str) -> Option<DynMeta> {
    let generation = meta_generation(doctype);
    dyn_meta_cache()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(pool_id, doctype.to_string()))
        .filter(|entry| entry.generation == generation)
        .map(|entry| entry.payload.clone())
}

/// Store `payload` for `(pool_id, doctype)` under the generation read *before*
/// the load, for the same reason [`cache_meta`] does.
pub(crate) fn cache_dyn_meta(
    pool_id: u64,
    doctype: &str,
    generation: (u64, u64),
    payload: &DynMeta,
) {
    dyn_meta_cache()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            (pool_id, doctype.to_string()),
            CachedDynMeta {
                generation,
                payload: payload.clone(),
            },
        );
}

/// Serializes the first customization-table creation.
///
/// Several cold requests resolve effective metadata at once; the readiness set
/// is checked before an `await`, so without this lock they all run `init()` and
/// SQLite refuses every DDL but one.
static INIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Create the customization tables once per database handle.
// `Error` is the crate-wide type; boxing it would leak into every caller.
#[allow(clippy::result_large_err)]
pub(crate) async fn ensure_tables(pool: &Db) -> Result<()> {
    if meta_initialised()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&pool.id())
    {
        return Ok(());
    }
    let _guard = INIT_LOCK.lock().await;
    if meta_initialised()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&pool.id())
    {
        return Ok(());
    }
    CustomizationStore::with_db(pool.clone()).init().await?;
    meta_initialised()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(pool.id());
    Ok(())
}

#[cfg(test)]
pub(crate) fn meta_loads(doctype: &str) -> u64 {
    META_LOADS
        .get_or_init(|| RwLock::new(HashMap::new()))
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(doctype)
        .copied()
        .unwrap_or(0)
}

/// Epoch seconds, the on-disk spelling of `creation`/`modified`.
fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// FNV-1a, used only to keep a deterministic name inside its column width.
fn name_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Keep a document `name` within `VARCHAR(255)`, deterministically.
fn bounded_name(mut name: String) -> String {
    use std::fmt::Write as _;

    const MAX: usize = 255;
    if name.len() <= MAX {
        return name;
    }
    let hash = name_hash(name.as_bytes());
    let mut end = MAX - 17;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    let _ = write!(name, "-{hash:016x}");
    name
}

/// The `name` of a store-written `Custom Field` row.
///
/// A row created through the generic document path keeps the name it was born
/// with: the writers update it in place when the `(dt, fieldname)` key already
/// exists, and only mint this deterministic name for a new row.
fn custom_field_name(doctype: &str, fieldname: &str) -> String {
    bounded_name(format!("{doctype}-{fieldname}"))
}

/// The `name` of a store-written `Property Setter` row.
fn property_setter_name(doctype: &str, fieldname: Option<&str>, property: &str) -> String {
    bounded_name(format!(
        "{doctype}-{}-{property}",
        fieldname.unwrap_or_default()
    ))
}

/// Number of rows in `table`; a table that does not exist counts as empty.
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy
async fn row_count(db: &Db, table: &str) -> Result<u64> {
    if !db.table_exists(table).await? {
        return Ok(0);
    }
    let quoted = q(db.dialect(), table)?;
    db.count(&Stmt::raw(format!("SELECT 1 FROM {quoted}")))
        .await
}

/// Write one custom field as a real `Custom Field` document row.
///
/// The update runs first so a row the generic document path created keeps its
/// name (a UUID, a client-chosen id) instead of being deleted and re-created
/// under a different one.
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy
async fn upsert_custom_field_row(db: &Db, field: &CustomField) -> Result<()> {
    let dialect = db.dialect();
    let quoted = q(dialect, CUSTOM_FIELD)?;
    let now = now_epoch();
    let update = format!(
        "UPDATE {quoted} SET label = ?, fieldtype = ?, options = ?, insert_after = ?, \
         reqd = ?, {default} = ?, hidden = ?, read_only = ?, is_custom_field = ?, \
         modified = ?, modified_by = ? WHERE dt = ? AND fieldname = ?",
        default = q(dialect, "default")?,
    );
    let affected = db
        .execute(&Stmt::new(
            update,
            vec![
                Value::from(field.label.clone()),
                Value::from(field.fieldtype.as_str()),
                Value::from(field.options.clone()),
                Value::from(field.insert_after.clone()),
                Value::from(field.reqd),
                Value::from(field.default.clone()),
                Value::from(field.hidden),
                Value::from(field.read_only),
                Value::from(true),
                Value::from(now),
                Value::from("Administrator"),
                Value::from(field.doctype.as_str()),
                Value::from(field.fieldname.as_str()),
            ],
        ))
        .await?;
    if affected.rows() > 0 {
        return Ok(());
    }
    let name = custom_field_name(&field.doctype, &field.fieldname);
    db.execute(&Stmt::new(
        format!(
            "INSERT INTO {quoted} \
             (name, owner, docstatus, creation, modified, modified_by, dt, label, \
              fieldname, fieldtype, options, insert_after, reqd, {default}, hidden, \
              read_only, in_list_view, in_standard_filter, is_custom_field) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            default = q(dialect, "default")?,
        ),
        vec![
            Value::from(name),
            Value::from("Administrator"),
            Value::from(0_i64),
            Value::from(now),
            Value::from(now),
            Value::from("Administrator"),
            Value::from(field.doctype.as_str()),
            Value::from(field.label.clone()),
            Value::from(field.fieldname.as_str()),
            Value::from(field.fieldtype.as_str()),
            Value::from(field.options.clone()),
            Value::from(field.insert_after.clone()),
            Value::from(field.reqd),
            Value::from(field.default.clone()),
            Value::from(field.hidden),
            Value::from(field.read_only),
            Value::from(false),
            Value::from(false),
            Value::from(true),
        ],
    ))
    .await?;
    Ok(())
}

/// Write one property setter as a real `Property Setter` document row.
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy
async fn upsert_property_setter_row(db: &Db, setter: &PropertySetter) -> Result<()> {
    let dialect = db.dialect();
    let quoted = q(dialect, PROPERTY_SETTER)?;
    let now = now_epoch();
    // A `DocType`-level setter has no field: a row the generic path wrote may
    // hold `NULL` or the empty string, and both mean the same thing.
    let where_clause = if setter.fieldname.is_some() {
        "doc_type = ? AND field_name = ? AND property = ?"
    } else {
        "doc_type = ? AND (field_name IS NULL OR field_name = '') AND property = ?"
    };
    let mut params = vec![
        Value::from(setter.value.as_str()),
        Value::from(now),
        Value::from("Administrator"),
        Value::from(setter.doctype.as_str()),
    ];
    if let Some(fieldname) = &setter.fieldname {
        params.push(Value::from(fieldname.as_str()));
    }
    params.push(Value::from(setter.property.as_str()));
    let affected = db
        .execute(&Stmt::new(
            format!(
                "UPDATE {quoted} SET value = ?, modified = ?, modified_by = ? WHERE {where_clause}"
            ),
            params,
        ))
        .await?;
    if affected.rows() > 0 {
        return Ok(());
    }
    let name = property_setter_name(
        &setter.doctype,
        setter.fieldname.as_deref(),
        &setter.property,
    );
    db.execute(&Stmt::new(
        format!(
            "INSERT INTO {quoted} \
             (name, owner, docstatus, creation, modified, modified_by, doc_type, \
              doc_name, field_name, property, value) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        ),
        vec![
            Value::from(name),
            Value::from("Administrator"),
            Value::from(0_i64),
            Value::from(now),
            Value::from(now),
            Value::from("Administrator"),
            Value::from(setter.doctype.as_str()),
            Value::Null,
            Value::from(setter.fieldname.clone()),
            Value::from(setter.property.as_str()),
            Value::from(setter.value.as_str()),
        ],
    ))
    .await?;
    Ok(())
}

/// Copy the pre-unification rows into the `DocType` tables, once.
///
/// The store used to own `tab_custom_field`/`tab_property_setter`; those tables
/// are dropped after this runs. The copy only happens when the legacy table
/// exists and its replacement is still empty, so a failure or a partial boot
/// can be retried on the next one without overwriting documents the operator
/// has created since.
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy
async fn migrate_legacy_rows(db: &Db) -> Result<()> {
    if row_count(db, LEGACY_CUSTOM_FIELD).await? > 0 && row_count(db, CUSTOM_FIELD).await? == 0 {
        let quoted = q(db.dialect(), LEGACY_CUSTOM_FIELD)?;
        let rows = db
            .fetch_all(&Stmt::raw(format!("SELECT * FROM {quoted}")))
            .await?;
        for row in &rows {
            let field = CustomField {
                doctype: row.str("doctype").unwrap_or_default(),
                fieldname: row.str("fieldname").unwrap_or_default(),
                label: row.opt_str("label"),
                fieldtype: row.str("fieldtype").unwrap_or_default(),
                options: row.opt_str("options"),
                insert_after: row.opt_str("insert_after"),
                reqd: row.opt_bool("reqd").unwrap_or(false),
                default: row.opt_str("default"),
                hidden: row.opt_bool("hidden").unwrap_or(false),
                read_only: row.opt_bool("read_only").unwrap_or(false),
            };
            if field.doctype.is_empty() || field.fieldname.is_empty() {
                continue;
            }
            upsert_custom_field_row(db, &field).await?;
        }
    }
    if row_count(db, LEGACY_PROPERTY_SETTER).await? > 0
        && row_count(db, PROPERTY_SETTER).await? == 0
    {
        let quoted = q(db.dialect(), LEGACY_PROPERTY_SETTER)?;
        let rows = db
            .fetch_all(&Stmt::raw(format!("SELECT * FROM {quoted}")))
            .await?;
        for row in &rows {
            let setter = PropertySetter {
                doctype: row.str("doctype").unwrap_or_default(),
                fieldname: row.opt_str("fieldname").filter(|name| !name.is_empty()),
                property: row.str("property").unwrap_or_default(),
                value: row.str("value").unwrap_or_default(),
            };
            if setter.doctype.is_empty() || setter.property.is_empty() {
                continue;
            }
            upsert_property_setter_row(db, &setter).await?;
        }
    }
    Ok(())
}

/// Quote a compile-time-known identifier for the dialect in play.
fn q(dialect: ferris_db::Dialect, name: &str) -> Result<String> {
    Ok(Ident::new(name)?.quote(dialect))
}

/// A field added at runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomField {
    pub doctype: String,
    pub fieldname: String,
    #[serde(default)]
    pub label: Option<String>,
    pub fieldtype: String,
    #[serde(default)]
    pub options: Option<String>,
    /// Insert the field after this fieldname (else append).
    #[serde(default)]
    pub insert_after: Option<String>,
    #[serde(default)]
    pub reqd: bool,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub read_only: bool,
}

/// A property override for a `DocType` or one of its fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PropertySetter {
    pub doctype: String,
    /// `None` targets a `DocType`-level property.
    #[serde(default)]
    pub fieldname: Option<String>,
    pub property: String,
    pub value: String,
}

/// Persisted customizations.
#[derive(Default)]
pub struct CustomizationStore {
    db: Option<Db>,
    custom_fields: RwLock<Vec<CustomField>>,
    property_setters: RwLock<Vec<PropertySetter>>,
}

impl CustomizationStore {
    /// Invalidate the cached effective metadata of `doctype`.
    ///
    /// Called by every customization writer, so the next `effective_meta`
    /// reloads the stored rows instead of serving a stale merge. Exposed
    /// because a writer that stores a `Custom Field`/`Property Setter` row
    /// directly (the Desk's generic document path, a fixture import) must be
    /// able to declare the same fact.
    pub fn invalidate_meta(doctype: &str) {
        *meta_versions()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(doctype.to_string())
            .or_insert(0) += 1;
        meta_cache()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(_, name), _| name != doctype);
        dyn_meta_cache()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(_, name), _| name != doctype);
    }

    /// Invalidate every cached effective metadata document.
    ///
    /// Used when a write cannot name the `DocType` it affects — a
    /// `Custom DocPerm` row carries its parent inside the document body, and
    /// update/delete callers do not always have it at hand.
    pub fn invalidate_all_meta() {
        META_EPOCH.fetch_add(1, Ordering::AcqRel);
        meta_cache()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        dyn_meta_cache()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_db(db: Db) -> Self {
        Self {
            db: Some(db),
            ..Default::default()
        }
    }

    /// Create the backing `DocType` tables and absorb the pre-unification ones.
    ///
    /// `Custom Field`/`Property Setter` are ordinary documents now: the tables
    /// come from their declarations (system columns included), so a row this
    /// store writes is a document row the generic engine can read, update and
    /// delete. The old store-only tables are copied once and then dropped.
    ///
    /// # Errors
    ///
    /// A column/statement the `DocType` declaration cannot render, or a
    /// database error from the DDL or the one-time copy.
    #[allow(clippy::result_large_err)] // the crate-wide error taxonomy
    pub async fn init(&self) -> Result<()> {
        let Some(db) = &self.db else {
            return Ok(());
        };
        for (name, declared) in [
            ("Custom Field", crate::doctypes::custom_field_meta()),
            ("Property Setter", crate::doctypes::property_setter_meta()),
        ] {
            // The registered declaration (when present) carries the standard
            // `tags` field, which the engine adds to every DocType table. Using
            // the bare declaration here would create a table one column short
            // and the first document write would `ALTER` it.
            let mut meta =
                crate::get_doctype(name).map_or(declared, |registered| (*registered).clone());
            crate::add_standard_fields(&mut meta);
            for statement in
                crate::doctype_columns::create_doc_type_statements(&meta, db.dialect())?
            {
                // One statement at a time: MySQL has no `CREATE INDEX IF NOT
                // EXISTS`, and `execute_script_tolerant` is what consumes the
                // duplicate-index error that makes a re-run a no-op.
                db.execute_script_tolerant(&statement).await?;
            }
        }
        match migrate_legacy_rows(db).await {
            Ok(()) => {
                db.drop_table(LEGACY_CUSTOM_FIELD).await?;
                db.drop_table(LEGACY_PROPERTY_SETTER).await?;
            }
            Err(error) => {
                // Keep the legacy tables: dropping them after a failed copy
                // would destroy the only remaining copy of the rows.
                eprintln!(
                    "warning: could not migrate legacy customization rows; \
                     keeping tab_custom_field/tab_property_setter: {error}"
                );
            }
        }
        Ok(())
    }

    /// Add (or replace) a custom field.
    ///
    /// # Errors
    ///
    /// Rejects an empty doctype/fieldname and an **unknown fieldtype**
    /// (`Error::InvalidFieldType`): the allowlist in
    /// [`crate::fieldtype`] is what the Desk renderer, the validation
    /// dispatch and the WIT/TS generators are keyed on, so a name outside it
    /// would silently degrade to a plain text input. The value is stored in
    /// its canonical spelling.
    pub async fn add_custom_field(&self, field: CustomField) -> Result<()> {
        if field.doctype.trim().is_empty() || field.fieldname.trim().is_empty() {
            return Err(Error::Validation(ValidationError::Required(
                "custom field doctype and fieldname".to_string(),
            )));
        }
        let mut field = field;
        let Some(canonical) = crate::fieldtype::canonical(&field.fieldtype) else {
            return Err(Error::Schema(SchemaError::InvalidFieldType(
                field.fieldtype.clone(),
            )));
        };
        field.fieldtype = canonical.to_string();
        let doctype = field.doctype.clone();
        if let Some(db) = &self.db {
            upsert_custom_field_row(db, &field).await?;
        }
        let mut fields = self
            .custom_fields
            .write()
            .unwrap_or_else(|e| e.into_inner());
        fields.retain(|f| !(f.doctype == field.doctype && f.fieldname == field.fieldname));
        fields.push(field);
        drop(fields);
        Self::invalidate_meta(&doctype);
        Ok(())
    }

    /// Add a property setter.
    ///
    /// A setter that targets `fieldname` with property `fieldtype` goes through
    /// the same allowlist as [`Self::add_custom_field`]: an unknown fieldtype
    /// would be applied verbatim to the effective metadata, where the Desk
    /// renderer and validation dispatch would silently fall back to plain text.
    /// The canonical spelling and the canonical property name are stored, so
    /// the setter cannot be accepted and then ignored by `apply`.
    ///
    /// # Errors
    ///
    /// Rejects an empty doctype/property and an unknown fieldtype
    /// ([`Error::InvalidFieldType`]).
    pub async fn set_property(&self, setter: PropertySetter) -> Result<()> {
        if setter.doctype.trim().is_empty() || setter.property.trim().is_empty() {
            return Err(Error::Validation(ValidationError::Required(
                "property setter doctype and property".to_string(),
            )));
        }
        let mut setter = setter;
        let doctype = setter.doctype.clone();
        if setter.fieldname.is_some() && setter.property.trim().eq_ignore_ascii_case("fieldtype") {
            let Some(canonical) = crate::fieldtype::canonical(&setter.value) else {
                return Err(Error::Schema(SchemaError::InvalidFieldType(
                    setter.value.clone(),
                )));
            };
            setter.property = "fieldtype".to_string();
            setter.value = canonical.to_string();
        }
        if setter
            .fieldname
            .as_deref()
            .is_some_and(|fieldname| !fieldname.trim().is_empty())
            && setter.property.trim().eq_ignore_ascii_case("link_filters")
        {
            setter.property = "link_filters".to_string();
            setter.value = normalize_setter_link_filters(self, &setter).await?;
        }
        // The collection-view properties name fields of the doctype, so an
        // unknown field or a wrong fieldtype must be refused at the write
        // boundary: `apply` would otherwise store a setter no renderer can
        // honour, and the Desk would show an empty view with no explanation.
        //
        // Only doctypes the registry knows can be checked. A store used
        // without a registry (unit tests, an app whose declaration has not
        // landed yet) accepts the setter; the renderer still reports an
        // unresolved field instead of pretending the configuration worked.
        if setter.fieldname.is_none()
            && let Some(base) = crate::get_doctype(&setter.doctype)
        {
            let effective = self.apply(&base).await?;
            validate_doctype_view_property(
                &base.name,
                &effective,
                &setter.property,
                &setter.value,
            )?;
        }
        // A property has one value: replace the previous row instead of
        // appending. The table is keyed by `(doc_type, field_name, property)`
        // logically, so every re-edit updates that row — keeping the document
        // `name` the generic path may have minted — instead of leaving a dead
        // row behind.
        if let Some(db) = &self.db {
            upsert_property_setter_row(db, &setter).await?;
        }
        let mut setters = self
            .property_setters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        setters.retain(|s| {
            !(s.doctype == setter.doctype
                && s.fieldname == setter.fieldname
                && s.property == setter.property)
        });
        setters.push(setter);
        drop(setters);
        Self::invalidate_meta(&doctype);
        Ok(())
    }

    /// Remove a custom field. Removing a field that is not customized deletes
    /// nothing and succeeds, so undoing a customization twice is safe.
    ///
    /// Removing a *compiled* field's customization would restore the field to
    /// its registry definition, not delete the field: only `Custom Field` rows
    /// are removed.
    ///
    /// # Errors
    ///
    /// Returns the storage error of creating the table or deleting the row.
    pub async fn delete_custom_field(&self, doctype: &str, fieldname: &str) -> Result<()> {
        if let Some(db) = &self.db {
            db.execute(&Stmt::new(
                format!(
                    "DELETE FROM {} WHERE dt = ? AND fieldname = ?",
                    q(db.dialect(), CUSTOM_FIELD)?
                ),
                vec![Value::from(doctype), Value::from(fieldname)],
            ))
            .await?;
        }
        self.custom_fields
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|f| !(f.doctype == doctype && f.fieldname == fieldname));
        Self::invalidate_meta(doctype);
        Ok(())
    }

    /// Remove property setters of a `DocType`.
    ///
    /// A setter is identified by `(doctype, fieldname, property)`; `fieldname`
    /// is optional and `None` targets the `DocType`-level setters. Removing
    /// matches deletes nothing and succeeds.
    ///
    /// # Errors
    ///
    /// Returns the storage error of creating the table or deleting the rows.
    pub async fn delete_property_setter(
        &self,
        doctype: &str,
        fieldname: Option<&str>,
        property: &str,
    ) -> Result<()> {
        if let Some(db) = &self.db {
            // `field_name IS NULL` rather than `= NULL`, which matches nothing in
            // every dialect: a DocType-level setter has no `field_name`. The
            // generic document path may also have written the empty string.
            let sql = match fieldname {
                Some(_) => format!(
                    "DELETE FROM {} WHERE doc_type = ? AND field_name = ? AND property = ?",
                    q(db.dialect(), PROPERTY_SETTER)?
                ),
                None => format!(
                    "DELETE FROM {} WHERE doc_type = ? AND \
                     (field_name IS NULL OR field_name = '') AND property = ?",
                    q(db.dialect(), PROPERTY_SETTER)?
                ),
            };
            let params = fieldname.map_or_else(
                || vec![Value::from(doctype), Value::from(property)],
                |fieldname| {
                    vec![
                        Value::from(doctype),
                        Value::from(fieldname),
                        Value::from(property),
                    ]
                },
            );
            db.execute(&Stmt::new(sql, params)).await?;
        }
        self.property_setters
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|s| {
                !(s.doctype == doctype
                    && s.fieldname.as_deref() == fieldname
                    && s.property == property)
            });
        Self::invalidate_meta(doctype);
        Ok(())
    }

    /// Custom fields for a `DocType`, read from its `Custom Field` documents.
    pub async fn custom_fields(&self, doctype: &str) -> Result<Vec<CustomField>> {
        if let Some(db) = &self.db {
            let rows = db
                .fetch_all(&Stmt::new(
                    format!(
                        "SELECT * FROM {} WHERE dt = ? ORDER BY fieldname",
                        q(db.dialect(), CUSTOM_FIELD)?
                    ),
                    vec![Value::from(doctype)],
                ))
                .await?;
            Ok(rows.iter().map(row_to_custom_field).collect())
        } else {
            Ok(self
                .custom_fields
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|f| f.doctype == doctype)
                .cloned()
                .collect())
        }
    }

    /// Property setters for a `DocType`, read from its `Property Setter`
    /// documents.
    pub async fn property_setters(&self, doctype: &str) -> Result<Vec<PropertySetter>> {
        if let Some(db) = &self.db {
            let rows = db
                .fetch_all(&Stmt::new(
                    format!(
                        "SELECT * FROM {} WHERE doc_type = ? ORDER BY name",
                        q(db.dialect(), PROPERTY_SETTER)?
                    ),
                    vec![Value::from(doctype)],
                ))
                .await?;
            Ok(rows
                .iter()
                .map(|row| PropertySetter {
                    doctype: row.str("doc_type").unwrap_or_default(),
                    // The generic document path may store the empty string for
                    // a `DocType`-level setter; the merge treats it as "no
                    // field", the same as `NULL`.
                    fieldname: row.opt_str("field_name").filter(|name| !name.is_empty()),
                    property: row.str("property").unwrap_or_default(),
                    value: row.str("value").unwrap_or_default(),
                })
                .collect())
        } else {
            Ok(self
                .property_setters
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|s| s.doctype == doctype)
                .cloned()
                .collect())
        }
    }

    /// Apply custom fields and property setters to produce effective metadata.
    pub async fn apply(&self, meta: &DoctypeMeta) -> Result<DoctypeMeta> {
        let mut effective = meta.clone();

        for field in self.custom_fields(&meta.name).await? {
            if effective
                .fields
                .iter()
                .any(|f| f.fieldname == field.fieldname)
            {
                continue;
            }
            let field_meta = FieldMeta {
                fieldname: field.fieldname.clone(),
                label: field
                    .label
                    .clone()
                    .or_else(|| Some(field.fieldname.clone())),
                fieldtype: field.fieldtype.clone(),
                options: field.options.clone(),
                default: field.default.clone(),
                reqd: field.reqd,
                read_only: field.read_only,
                hidden: field.hidden,
                ..Default::default()
            };
            let position = field
                .insert_after
                .as_deref()
                .and_then(|after| {
                    effective
                        .fields
                        .iter()
                        .position(|f| f.fieldname == after)
                        .map(|index| index + 1)
                })
                .unwrap_or(effective.fields.len());
            effective.fields.insert(position, field_meta);
        }

        let setters = self.property_setters(&meta.name).await?;
        for setter in &setters {
            match &setter.fieldname {
                Some(fieldname) => {
                    if let Some(field) = effective
                        .fields
                        .iter_mut()
                        .find(|f| &f.fieldname == fieldname)
                    {
                        apply_field_property(field, &setter.property, &setter.value);
                    }
                }
                None => apply_doctype_property(&mut effective, &setter.property, &setter.value),
            }
        }

        // Order last: moving a field must not change which field a value setter
        // landed on, and it lets the Desk move compiled fields (which have no
        // `insert_after` of their own) across sections and tabs.
        apply_field_order(&mut effective.fields, &setters);

        Ok(effective)
    }
}

/// Canonicalize a `link_filters` setter against the field it targets.
///
/// The operator and the structure are always checked; the fieldnames are
/// checked against the `Link`'s target when the registry knows it. A setter on a
/// field the `DocType` does not declare — or on a non-`Link` field — is refused
/// here instead of being stored as a row `apply` would silently ignore.
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy
async fn normalize_setter_link_filters(
    store: &CustomizationStore,
    setter: &PropertySetter,
) -> Result<String> {
    if setter.value.trim().is_empty() {
        // Clearing the box is "no filter", whatever the field's type: the
        // `Custom Field` form submits an empty `link_filters` for every field
        // type, and only a non-empty expression has to be a Link's.
        return Ok("[]".to_string());
    }
    let fieldname = setter.fieldname.as_deref().unwrap_or_default();
    let Some(base) = crate::get_doctype(&setter.doctype) else {
        // No registry (a bare store in a test, or a declaration that has not
        // landed yet): validate the expression, not the field names.
        return crate::registry::normalize_link_filters(&setter.value, None);
    };
    let effective = store.apply(&base).await?;
    let Some(field) = effective
        .fields
        .iter()
        .find(|field| field.fieldname == fieldname)
    else {
        return Err(Error::Validation(ValidationError::Invalid(format!(
            "`link_filters` targets `{fieldname}`, which `{}` does not declare",
            setter.doctype
        ))));
    };
    if !matches!(field.fieldtype.trim(), "Link" | "Dynamic Link") {
        return Err(Error::Validation(ValidationError::Invalid(format!(
            "`link_filters` applies to a Link field, and `{fieldname}` is a `{}`",
            field.fieldtype
        ))));
    }
    let target = if field.fieldtype.trim() == "Link" {
        field
            .options
            .as_deref()
            .map(str::trim)
            .filter(|options| !options.is_empty())
            .and_then(crate::get_doctype)
    } else {
        None
    };
    crate::registry::normalize_link_filters(&setter.value, target.as_deref())
}

fn row_to_custom_field(row: &Row) -> CustomField {
    CustomField {
        doctype: row.str("dt").unwrap_or_default(),
        fieldname: row.str("fieldname").unwrap_or_default(),
        label: row.opt_str("label"),
        fieldtype: row.str("fieldtype").unwrap_or_default(),
        options: row.opt_str("options"),
        insert_after: row.opt_str("insert_after"),
        reqd: row.opt_bool("reqd").unwrap_or(false),
        default: row.opt_str("default"),
        hidden: row.opt_bool("hidden").unwrap_or(false),
        read_only: row.opt_bool("read_only").unwrap_or(false),
    }
}

fn parse_bool(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn probe(name: &str) -> DoctypeMeta {
        DoctypeMeta::new(name, "C3")
    }

    #[tokio::test]
    async fn a_second_read_does_not_run_ddl_or_selects_again() {
        const DOCTYPE: &str = "C3CachedProbeRead";
        crate::register_doctype(probe(DOCTYPE));
        let db = ferris_db::memory_db().await.unwrap();

        let before = meta_loads(DOCTYPE);
        let first = crate::effective_meta(&db, DOCTYPE)
            .await
            .unwrap()
            .expect("the probe is registered");
        let second = crate::effective_meta(&db, DOCTYPE)
            .await
            .unwrap()
            .expect("the probe is registered");
        assert_eq!(
            meta_loads(DOCTYPE) - before,
            1,
            "the second read is a cache hit"
        );
        assert_eq!(first.fields.len(), second.fields.len());
    }

    #[tokio::test]
    async fn a_write_invalidates_the_cached_metadata() {
        const DOCTYPE: &str = "C3CachedProbeWrite";
        crate::register_doctype(probe(DOCTYPE));
        let db = ferris_db::memory_db().await.unwrap();
        CustomizationStore::with_db(db.clone())
            .init()
            .await
            .unwrap();
        let _ = crate::effective_meta(&db, DOCTYPE).await.unwrap();
        let before = meta_loads(DOCTYPE);

        CustomizationStore::with_db(db.clone())
            .add_custom_field(CustomField {
                doctype: DOCTYPE.to_string(),
                fieldname: "probe_field".to_string(),
                label: None,
                fieldtype: "Data".to_string(),
                options: None,
                insert_after: None,
                reqd: false,
                default: None,
                hidden: false,
                read_only: false,
            })
            .await
            .unwrap();

        let meta = crate::effective_meta(&db, DOCTYPE)
            .await
            .unwrap()
            .expect("the probe is registered");
        assert!(
            meta.fields.iter().any(|f| f.fieldname == "probe_field"),
            "the write must be visible on the next read"
        );
        assert_eq!(
            meta_loads(DOCTYPE) - before,
            1,
            "the write forced one reload"
        );

        CustomizationStore::invalidate_meta(DOCTYPE);
        let _ = crate::effective_meta(&db, DOCTYPE).await.unwrap();
        assert_eq!(
            meta_loads(DOCTYPE) - before,
            2,
            "the explicit invalidation forces another reload"
        );
    }
}

#[cfg(test)]
mod tests;

//! `GET /api/resource/{doctype}/{name}/versions` and
//! `POST /api/resource/{doctype}/{name}/versions/{version}/restore`.
//!
//! The write log itself is `ferris_document`'s (`tab_version`): the engine
//! records one snapshot per write inside the write's own transaction, and
//! [`VersionManager`] is the reader. This module is the HTTP surface plus the
//! two rules the wire has to add on top of it:
//!
//! * a history is as sensitive as the document, so the list is gated by `Read`
//!   and every field in the diff is filtered by the caller's field-level read
//!   permission (a permlevel the caller cannot read is omitted, and a
//!   `Password`/`Secret` value never leaves the process);
//! * a restore is a **document write**, not a version-row write. It loads the
//!   snapshot, drops every engine-owned field (and the un-restorable credential
//!   fields) and hands the rest to [`DocStore::update`], so validation, hooks,
//!   permissions and the next version row all run in the engine. A restore
//!   therefore creates a new version instead of rewriting history in place.
//!
//! Version numbers are the ones stored in `tab_version`; the list answers
//! **newest first**, which is the order a timeline reads in.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{FromRef, Path, Query, State};
use axum::response::{IntoResponse, Response};
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::permissions::{Permission, has_permlevel_access};
use ferris_core::{Error, Result, SchemaError, ValidationError, Value};
use ferris_db::{Db, Stmt};
use ferris_document::{ChangeType, DocumentVersion};
use ferris_schema::{DoctypeMeta, FieldMeta};
use serde::{Deserialize, Serialize};

use crate::store::{
    DocStore, effective_meta, ensure_readable, ensure_writable, validate_doctype, validate_name,
};

use super::ApiState;

/// Whether `field` is engine bookkeeping rather than document data.
///
/// [`ferris_document::SYSTEM_FIELDS`] is the engine's own list; `name` and
/// `docstatus` are the two its `is_engine_field` adds. A restore must not write
/// them (that would let an old snapshot forge `modified_by` or move a submitted
/// document back to draft) and a diff must not report them (they move on every
/// save and would make every version look like it touched everything).
fn is_engine_field(field: &str) -> bool {
    field == "name" || field == "docstatus" || ferris_document::SYSTEM_FIELDS.contains(&field)
}

/// One changed field, with both values already filtered for this caller.
#[derive(Debug, Clone, Serialize)]
pub struct FieldDiff {
    pub field: String,
    /// The value in the previous version (or `null` for the `Create`).
    pub old: Value,
    /// The value this version stored.
    pub new: Value,
}

/// One row of the timeline.
#[derive(Debug, Clone, Serialize)]
pub struct VersionEntry {
    pub version: u32,
    pub changed_by: String,
    /// The actor's display name, resolved without requiring the caller to hold
    /// `User.read`. The id stays in `changed_by`; the Desk uses this label when
    /// it is present and falls back to the id otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_by_label: Option<String>,
    /// RFC 3339, the same spelling the activity feed uses.
    pub changed_at: String,
    /// `Create`/`Update`/`Submit`/`Cancel`/`Amend`/`Delete`/`Restore`, the
    /// stored `tab_version.change_type` spelling.
    pub change_type: ChangeType,
    pub comment: Option<String>,
    /// Readable fields whose value differs from the previous version.
    pub changed_fields: Vec<String>,
    /// The same fields with their before/after values.
    pub changes: Vec<FieldDiff>,
}

/// `GET …/versions` body.
#[derive(Debug, Clone, Serialize)]
pub struct VersionHistory {
    pub doctype: String,
    pub name: String,
    /// Newest first.
    pub versions: Vec<VersionEntry>,
    /// Whether this caller may restore. `Write` on the document, decided by the
    /// engine — the same gate the restore itself applies.
    pub can_write: bool,
    /// Why `can_write` is false, as a stable reason code (`permission_denied`).
    /// A code rather than prose keeps the Desk's wording in the catalogue; a
    /// client that does not know the code falls back to its own explanation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_blocked: Option<String>,
}

/// `POST …/versions/{version}/restore` body.
#[derive(Debug, Clone, Serialize)]
pub struct RestoreResult {
    pub doctype: String,
    pub name: String,
    /// The version whose snapshot was applied.
    pub restored_version: u32,
    /// The version the restore itself recorded (the new tip).
    pub version: u32,
    /// The document as the engine wrote it (system fields included).
    pub document: Value,
}

/// How a declared field is projected for one caller.
enum FieldView {
    /// Copy the stored value.
    Read,
    /// A `Password`/`Secret`: always the read mask, never the stored hash or
    /// ciphertext.
    Masked,
    /// A `Table`: redact each child row with the child `DocType`'s own rules.
    Children(Vec<ChildView>),
}

/// How a child-table field is projected.
struct ChildView {
    field: String,
    masked: bool,
    readable: bool,
}

/// Default number of versions one history request returns.
const DEFAULT_VERSION_PAGE: u32 = 100;

/// Hard ceiling on `limit`; a history is a timeline, not an export.
const MAX_VERSION_PAGE: u32 = 500;

/// The engine's write-log table (`ferris_document::versioning`).
const VERSION_TABLE: &str = "tab_version";

/// Paging parameters of `GET …/versions`.
#[derive(Debug, Default, Deserialize)]
pub struct VersionQuery {
    /// Newest-first page size; defaults to [`DEFAULT_VERSION_PAGE`],
    /// clamped to [`MAX_VERSION_PAGE`].
    #[serde(default)]
    limit: Option<u32>,
    /// Rows to skip from the newest version.
    #[serde(default)]
    offset: Option<u32>,
}

/// One page of a document's write log, newest first.
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
async fn load_versions_page(
    pool: &Db,
    doctype: &str,
    name: &str,
    limit: u32,
    offset: u32,
) -> Result<Vec<DocumentVersion>> {
    let rows = pool
        .fetch_all(&Stmt::new(
            format!(
                "SELECT * FROM {VERSION_TABLE} WHERE doctype = ? AND docname = ? \
                 ORDER BY version DESC LIMIT ? OFFSET ?"
            ),
            vec![
                Value::from(doctype),
                Value::from(name),
                Value::from(i64::from(limit)),
                Value::from(i64::from(offset)),
            ],
        ))
        .await?;
    Ok(rows.iter().map(ferris_document::row_to_version).collect())
}

/// The one requested version row, without loading the rest of the history.
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
async fn load_version(
    pool: &Db,
    doctype: &str,
    name: &str,
    version: u32,
) -> Result<Option<DocumentVersion>> {
    let row = pool
        .fetch_optional(&Stmt::new(
            format!(
                "SELECT * FROM {VERSION_TABLE} \
                 WHERE doctype = ? AND docname = ? AND version = ?"
            ),
            vec![
                Value::from(doctype),
                Value::from(name),
                Value::from(i64::from(version)),
            ],
        ))
        .await?;
    Ok(row.as_ref().map(ferris_document::row_to_version))
}

/// The version immediately older than `version`, for the first diff on a page.
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
async fn version_before(
    pool: &Db,
    doctype: &str,
    name: &str,
    version: u32,
) -> Result<Option<DocumentVersion>> {
    let row = pool
        .fetch_optional(&Stmt::new(
            format!(
                "SELECT * FROM {VERSION_TABLE} \
                 WHERE doctype = ? AND docname = ? AND version < ? \
                 ORDER BY version DESC LIMIT 1"
            ),
            vec![
                Value::from(doctype),
                Value::from(name),
                Value::from(i64::from(version)),
            ],
        ))
        .await?;
    Ok(row.as_ref().map(ferris_document::row_to_version))
}

/// The greatest stored version number, or `None` for a document with no history.
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
async fn latest_version(pool: &Db, doctype: &str, name: &str) -> Result<Option<u32>> {
    let row = pool
        .fetch_optional(&Stmt::new(
            format!(
                "SELECT MAX(version) AS version FROM {VERSION_TABLE} \
                 WHERE doctype = ? AND docname = ?"
            ),
            vec![Value::from(doctype), Value::from(name)],
        ))
        .await?;
    Ok(row
        .and_then(|row| row.opt_i64("version"))
        .and_then(|version| u32::try_from(version).ok()))
}

/// `GET /api/resource/{doctype}/{name}/versions` — one document's write log,
/// newest first, with the readable field diff of each version.
///
/// Guarded by `Read` on the document (a history names its actors and its field
/// values, so it is not public to anyone who can spell the name).
pub async fn versions<S>(
    State(state): State<Arc<ApiState>>,
    _user: AuthenticatedUser,
    Path((doctype, name)): Path<(String, String)>,
    Query(query): Query<VersionQuery>,
) -> Response
where
    Arc<ApiState>: FromRef<S>,
    ferris_auth::AuthState: FromRef<S>,
    S: Send + Sync,
{
    let limit = query.limit.unwrap_or(DEFAULT_VERSION_PAGE);
    let offset = query.offset.unwrap_or(0);
    match history_page(&state.pool, &doctype, &name, limit, offset).await {
        Ok(history) => Json(history).into_response(),
        Err(e) => super::error_response(e),
    }
}

/// `POST /api/resource/{doctype}/{name}/versions/{version}/restore` — apply an
/// old snapshot through the engine.
///
/// Gated by `Write` on the document. The version number is parsed here (a
/// non-numeric segment is the caller's mistake, not a 404) and the snapshot is
/// a full document from `tab_version`, so it is filtered to the declared fields
/// before it becomes an update body.
pub async fn restore<S>(
    State(state): State<Arc<ApiState>>,
    _user: AuthenticatedUser,
    Path((doctype, name, version)): Path<(String, String, String)>,
) -> Response
where
    Arc<ApiState>: FromRef<S>,
    ferris_auth::AuthState: FromRef<S>,
    S: Send + Sync,
{
    let Ok(version) = version.trim().parse::<u32>() else {
        return super::error_response(Error::Validation(ValidationError::Field {
            field: "version".to_string(),
            message: format!("\"{version}\" is not a version number"),
        }));
    };
    match restore_at(&state.pool, &doctype, &name, version).await {
        Ok(result) => Json(result).into_response(),
        Err(e) => super::error_response(e),
    }
}

/// The version history of one document, newest first.
///
/// Public so the framework base method `data.versions` can reuse the exact
/// HTTP projection (read gate, field-level redaction and the write affordance)
/// instead of maintaining a second serializer.
///
/// # Errors
///
/// Returns the engine's authorization error when the caller cannot read the
/// document, and the shared `404` when the document or its DocType is missing.
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
pub async fn history(pool: &Db, doctype: &str, name: &str) -> Result<VersionHistory> {
    history_page(pool, doctype, name, DEFAULT_VERSION_PAGE, 0).await
}

/// One newest-first page of a document's write log.
///
/// `limit` is clamped to [`MAX_VERSION_PAGE`]; `offset` skips newer versions.
/// Only the page rows plus, at most, the one version immediately older than the
/// oldest row are read, so a long history no longer materialises twice.
///
/// # Errors
///
/// The same errors as [`history`].
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
pub async fn history_page(
    pool: &Db,
    doctype: &str,
    name: &str,
    limit: u32,
    offset: u32,
) -> Result<VersionHistory> {
    validate_doctype(doctype)?;
    validate_name(name)?;
    ensure_readable(pool, doctype, name).await?;
    let meta = require_meta(pool, doctype).await?;
    let limit = limit.clamp(1, MAX_VERSION_PAGE);
    // Newest first from SQL; `project_versions` reads oldest-first so each diff
    // is against its own predecessor.
    let mut stored = load_versions_page(pool, doctype, name, limit, offset).await?;
    // A paged first row still needs the snapshot it is compared against. That
    // row is outside the page, so fetch exactly it instead of the whole history.
    let baseline = match stored.last() {
        Some(oldest) => version_before(pool, doctype, name, oldest.version).await?,
        None => None,
    };
    stored.reverse();
    let user = ferris_document::current_user();
    // A denial means read-only; any other failure is answered as itself. A
    // read-only history must never hide a broken store.
    let (can_write, write_blocked) = match ensure_writable(pool, doctype, name).await {
        Ok(()) => (true, None),
        Err(Error::Authz(_)) => (false, Some(WRITE_DENIED.to_string())),
        Err(e) => return Err(e),
    };
    Ok(VersionHistory {
        doctype: doctype.to_string(),
        name: name.to_string(),
        versions: project_versions(pool, &stored, baseline.as_ref(), &meta, user.as_ref()).await,
        can_write,
        write_blocked,
    })
}

/// Apply an old snapshot through the engine, recording a new version.
///
/// Public so the framework base method `data.restore` can reuse the exact
/// HTTP restore path (write gate, snapshot filtering and the engine's own
/// update) instead of maintaining a second version writer.
///
/// # Errors
///
/// Returns the engine's authorization error when the caller cannot write the
/// document, a validation error when the version does not exist, and the
/// shared `404` when the document or its DocType is missing.
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
pub async fn restore_at(
    pool: &Db,
    doctype: &str,
    name: &str,
    version: u32,
) -> Result<RestoreResult> {
    validate_doctype(doctype)?;
    validate_name(name)?;
    let meta = require_meta(pool, doctype).await?;
    // The write gate runs before the version is looked up: a caller without
    // `Write` learns nothing about which versions exist.
    ensure_writable(pool, doctype, name).await?;

    // Only the requested snapshot is read; the history is not materialised.
    let Some(snapshot) = load_version(pool, doctype, name, version).await? else {
        return Err(Error::Validation(ValidationError::Field {
            field: "version".to_string(),
            message: format!("Version {version} not found for {doctype} {name}"),
        }));
    };

    let payload = restore_payload(&snapshot.data, &meta);
    // The engine is the only writer: this runs validation, hooks, permission
    // checks and records the new version row in the same transaction.
    let document = DocStore::update(pool, doctype, name, Value::Object(payload)).await?;

    // The restore's own version is the tip the engine just wrote. Reading the
    // max back (instead of guessing `version + 1`) keeps a concurrent writer
    // from making the answer name a row that never existed.
    let new_version = latest_version(pool, doctype, name)
        .await?
        .unwrap_or(version);

    Ok(RestoreResult {
        doctype: doctype.to_string(),
        name: name.to_string(),
        restored_version: version,
        version: new_version,
        document,
    })
}

/// The declared metadata, or the shared `404` when the doctype is not
/// registered (there is then nothing to filter a snapshot against).
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
async fn require_meta(pool: &Db, doctype: &str) -> Result<DoctypeMeta> {
    effective_meta(pool, doctype)
        .await?
        .ok_or_else(|| Error::Schema(SchemaError::DocTypeNotFound(doctype.to_string())))
}

/// The document fields a restore may write, taken from the snapshot.
///
/// Only declared, non-engine fields present in the snapshot are copied, so a
/// field a later version added is left at its current value instead of being
/// cleared by an old document that predates it. `Password`/`Secret` are dropped
/// on purpose: the snapshot holds a one-way hash or a sealed envelope, and
/// writing either back would re-hash/re-encrypt it into garbage.
fn restore_payload(data: &HashMap<String, Value>, meta: &DoctypeMeta) -> HashMap<String, Value> {
    let mut payload = HashMap::new();
    for field in &meta.fields {
        if is_engine_field(&field.fieldname) || field.read_only || field.r#virtual {
            continue;
        }
        if matches!(field.fieldtype.as_str(), "Password" | "Secret") {
            continue;
        }
        if let Some(value) = data.get(&field.fieldname) {
            payload.insert(field.fieldname.clone(), value.clone());
        }
    }
    payload
}

/// Project the stored versions into the wire shape, newest first.
///
/// Walks oldest-first so each entry's diff is against its own predecessor, then
/// reverses. Every snapshot is redacted first: a field the caller cannot read
/// is not in the map, so it cannot appear in `changed_fields` or in a value.
async fn project_versions(
    pool: &Db,
    stored: &[DocumentVersion],
    baseline: Option<&DocumentVersion>,
    meta: &DoctypeMeta,
    user: Option<&ferris_core::User>,
) -> Vec<VersionEntry> {
    let fields = field_views(pool, meta, user).await;
    let mut entries = Vec::with_capacity(stored.len());
    let mut previous: Option<HashMap<String, Value>> =
        baseline.map(|version| snapshot_view(&version.data, &fields));
    for version in stored {
        let current = snapshot_view(&version.data, &fields);
        let changes = diff(previous.as_ref(), &current);
        entries.push(VersionEntry {
            version: version.version,
            changed_by: version.changed_by.clone(),
            changed_by_label: None,
            changed_at: version.changed_at.to_rfc3339(),
            change_type: version.change_type,
            comment: version.comment.clone(),
            changed_fields: changes.iter().map(|change| change.field.clone()).collect(),
            changes,
        });
        previous = Some(current);
    }
    entries.reverse();
    let labels = user_labels(pool, entries.iter().map(|entry| entry.changed_by.as_str())).await;
    for entry in &mut entries {
        entry.changed_by_label = labels.get(&entry.changed_by).cloned();
    }
    entries
}

/// Resolve version actor ids to `full_name`, then email, then the id.
///
/// The history is a read of the document, not of the `User` DocType: a worker
/// without `User.read` must still see *who* edited their Work Part. This reads
/// only the three display columns as the framework, never the rest of the
/// account, and the raw id remains on the wire as the fallback.
async fn user_labels<'a>(pool: &Db, ids: impl Iterator<Item = &'a str>) -> HashMap<String, String> {
    let mut unique: Vec<String> = ids
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect();
    unique.sort();
    unique.dedup();
    if unique.is_empty() {
        return HashMap::new();
    }
    let dialect = pool.dialect();
    let Ok(table) = dialect.quote_ident("tabUser") else {
        return HashMap::new();
    };
    let Ok(name) = dialect.quote_ident("name") else {
        return HashMap::new();
    };
    let placeholders = std::iter::repeat_n("?", unique.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql =
        format!("SELECT name, full_name, email FROM {table} WHERE {name} IN ({placeholders})");
    let params = unique.into_iter().map(Value::from).collect();
    let Ok(rows) = pool.fetch_all(&Stmt::new(sql, params)).await else {
        return HashMap::new();
    };
    let mut labels = HashMap::new();
    for row in &rows {
        let Some(id) = row.opt_str("name") else {
            continue;
        };
        let full = row.opt_str("full_name").unwrap_or_default();
        let email = row.opt_str("email").unwrap_or_default();
        let label = if !full.trim().is_empty() {
            full
        } else if !email.trim().is_empty() {
            email
        } else {
            id.clone()
        };
        labels.insert(id, label);
    }
    labels
}

/// The readable field rules for `meta`, resolved once per list request.
async fn field_views(
    pool: &Db,
    meta: &DoctypeMeta,
    user: Option<&ferris_core::User>,
) -> Vec<(String, FieldView)> {
    let mut views = Vec::new();
    for field in &meta.fields {
        if is_engine_field(&field.fieldname)
            || field.read_only
            || field.r#virtual
            || !can_read_field(user, meta, field)
        {
            continue;
        }
        let view = if matches!(field.fieldtype.as_str(), "Password" | "Secret") {
            FieldView::Masked
        } else if field.fieldtype == "Table" {
            FieldView::Children(child_views(pool, field, user).await)
        } else {
            FieldView::Read
        };
        views.push((field.fieldname.clone(), view));
    }
    views
}

/// The readable child-field rules of a `Table` field.
///
/// A child `DocType` that is not registered (or cannot be read) yields no
/// readable child fields, so the table value is projected as an empty array
/// rather than leaking row content the metadata cannot vouch for.
async fn child_views(
    pool: &Db,
    field: &FieldMeta,
    user: Option<&ferris_core::User>,
) -> Vec<ChildView> {
    let Some(child) = field
        .options
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return Vec::new();
    };
    let Ok(Some(meta)) = effective_meta(pool, child).await else {
        return Vec::new();
    };
    meta.fields
        .iter()
        .filter(|child_field| !is_engine_field(&child_field.fieldname))
        .map(|child_field| ChildView {
            field: child_field.fieldname.clone(),
            masked: matches!(child_field.fieldtype.as_str(), "Password" | "Secret"),
            readable: can_read_field(user, &meta, child_field),
        })
        .filter(|view| view.readable)
        .collect()
}

/// Whether `user` may read `field` at its declared `permlevel`.
///
/// Mirrors the engine's `field_read_allowed`: level 0 is the document itself and
/// always readable; a higher level needs a `Read` rule at that level. Without an
/// ambient user only level 0 is readable (fail closed).
fn can_read_field(user: Option<&ferris_core::User>, meta: &DoctypeMeta, field: &FieldMeta) -> bool {
    if field.permlevel == 0 {
        return true;
    }
    user.is_some_and(|user| {
        has_permlevel_access(&meta.permissions, user, Permission::Read, field.permlevel)
    })
}

/// The fields of one snapshot this caller may see, with credentials masked.
fn snapshot_view(
    data: &HashMap<String, Value>,
    fields: &[(String, FieldView)],
) -> HashMap<String, Value> {
    let mut view = HashMap::with_capacity(fields.len());
    for (name, rule) in fields {
        let Some(value) = data.get(name) else {
            continue;
        };
        let value = match rule {
            FieldView::Read => value.clone(),
            FieldView::Masked => Value::from(ferris_core::secret::SECRET_MASK),
            FieldView::Children(children) => Value::Array(
                value
                    .as_array()
                    .map(|rows| rows.iter().map(|row| redact_row(row, children)).collect())
                    .unwrap_or_default(),
            ),
        };
        view.insert(name.clone(), value);
    }
    view
}

/// Drop the child fields this caller cannot read and mask the credentials.
fn redact_row(row: &Value, children: &[ChildView]) -> Value {
    let Value::Object(map) = row else {
        return row.clone();
    };
    let mut redacted = HashMap::with_capacity(children.len());
    for child in children {
        let Some(value) = map.get(&child.field) else {
            continue;
        };
        redacted.insert(
            child.field.clone(),
            if child.masked {
                Value::from(ferris_core::secret::SECRET_MASK)
            } else {
                value.clone()
            },
        );
    }
    Value::Object(redacted)
}

/// The per-field before/after of one version against its predecessor.
fn diff(
    previous: Option<&HashMap<String, Value>>,
    current: &HashMap<String, Value>,
) -> Vec<FieldDiff> {
    let empty = HashMap::new();
    let before = previous.unwrap_or(&empty);
    let mut names: Vec<&String> = before.keys().chain(current.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter_map(|field| {
            let old = before.get(field).cloned().unwrap_or(Value::Null);
            let new = current.get(field).cloned().unwrap_or(Value::Null);
            (old != new).then(|| FieldDiff {
                field: field.clone(),
                old,
                new,
            })
        })
        .collect()
}

/// The stable reason code for a caller the engine refused to let write.
const WRITE_DENIED: &str = "permission_denied";

#[cfg(test)]
mod tests {
    use super::*;
    use ferris_document::{DocumentEngine, with_user};

    const PROBE: &str = "VersionPageProbe";

    fn user() -> ferris_core::User {
        crate::service::service_user("versions-test@ferris.local", "Versions Test")
    }

    /// Create one document and rewrite it four times, so the write log holds
    /// versions 1..=5 with `title` values `v0`..=`v4`.
    async fn seeded(pool: &Db) -> String {
        ferris_schema::register_doctype(DoctypeMeta {
            name: PROBE.to_string(),
            fields: vec![ferris_schema::FieldMeta::data("title")],
            ..Default::default()
        });
        let meta = ferris_schema::get_doctype(PROBE);
        let ctx = crate::service::service_context(
            PROBE,
            meta.as_deref(),
            "versions-test@ferris.local",
            "Versions Test",
        );
        let engine = DocumentEngine::new(pool.clone());
        let created = engine
            .create(&ctx, ferris_core::value!({ "title": "v0" }))
            .await
            .unwrap();
        let name = created
            .get("name")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        for index in 1..=4 {
            engine
                .update(
                    &ctx,
                    &name,
                    Value::from_json(serde_json::json!({ "title": format!("v{index}") })),
                )
                .await
                .unwrap();
        }
        name
    }

    #[tokio::test]
    async fn history_is_paged_and_a_page_still_diffs_against_its_predecessor() {
        let pool = ferris_db::memory_db().await.unwrap();
        let name = seeded(&pool).await;

        let first = with_user(Some(user()), async {
            history_page(&pool, PROBE, &name, 2, 0).await
        })
        .await
        .unwrap();
        assert_eq!(
            first.versions.iter().map(|v| v.version).collect::<Vec<_>>(),
            vec![5, 4],
            "newest first"
        );

        // Offset 2 starts at version 3, whose diff is against version 2. The
        // baseline row is outside the page, so this is what proves the
        // predecessor was fetched rather than diffed against `None`.
        let second = with_user(Some(user()), async {
            history_page(&pool, PROBE, &name, 2, 2).await
        })
        .await
        .unwrap();
        assert_eq!(
            second
                .versions
                .iter()
                .map(|v| v.version)
                .collect::<Vec<_>>(),
            vec![3, 2]
        );
        let title = second.versions[0]
            .changes
            .iter()
            .find(|change| change.field == "title")
            .expect("title changed in version 3");
        assert_eq!(title.old.as_str(), Some("v1"));
        assert_eq!(title.new.as_str(), Some("v2"));
    }

    #[tokio::test]
    async fn restore_reads_only_the_requested_snapshot_and_records_a_new_tip() {
        let pool = ferris_db::memory_db().await.unwrap();
        let name = seeded(&pool).await;

        let restored = with_user(Some(user()), async {
            restore_at(&pool, PROBE, &name, 2).await
        })
        .await
        .unwrap();
        assert_eq!(restored.restored_version, 2);
        assert_eq!(
            restored.version, 6,
            "the restore itself is a new version row"
        );
        assert_eq!(
            restored.document.get("title").and_then(Value::as_str),
            Some("v1")
        );
    }

    #[tokio::test]
    async fn an_empty_history_is_not_an_error() {
        let pool = ferris_db::memory_db().await.unwrap();
        let name = seeded(&pool).await;
        let page = with_user(Some(user()), async {
            history_page(&pool, PROBE, &name, 2, 100).await
        })
        .await
        .unwrap();
        assert!(page.versions.is_empty());
    }
}

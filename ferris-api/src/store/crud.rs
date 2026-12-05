use ferris_core::{Result, Value};
use ferris_db::Db;
use ferris_document::{DocumentEngine, LikeStore, ListCursor, ListQuery, parse_list_filters};
use ferris_schema::contract::Neighbors;

use crate::types::{ListParams, ListRequest, ListResponse};

use super::customization_bridge::{is_customization_doctype, sync_after_write};
use super::meta::context;
use super::query::{neighbor, normalize_order_by};
use super::{effective_meta, ensure_readable, validate_doctype, validate_name};

/// `DocTypes` whose rows change the *effective* metadata or the wire payload.
///
/// `Custom Field` and `Property Setter` normally go through
/// `CustomizationStore`, which invalidates the cache itself. The Desk can also
/// write them through this generic path, and `Custom DocPerm` only exists here,
/// so a successful write must drop the metadata cache rather than leave a
/// merge that no longer matches the rows (PERF-03).
///
/// `DocType Action`, `DocType Link` and `Permission Type` are folded into
/// `dyn_meta` by `ferris_schema::registry::dyn_meta`, whose cache is keyed by
/// the same generation. Editing one of those rows here must drop that payload
/// too, or the next request would serve the actions/links/permissions read
/// before the write.
const META_DOCTYPES: &[&str] = &[
    "Custom Field",
    "Property Setter",
    "Custom DocPerm",
    // Runtime `DocPerm` rows participate in `effective_meta`'s field rules
    // (permission levels), so a generic write must drop the cached merge.
    "DocPerm",
    // Stored metadata the `/api/doctype/meta` payload projects.
    "DocType Action",
    "DocType Link",
    "Permission Type",
];

/// Drop the cached effective metadata and wire payload after a write to
/// [`META_DOCTYPES`].
///
/// The caches are keyed per `DocType`, but a `Custom DocPerm` body carries its
/// parent only inside the document, and update/delete do not always have it;
/// invalidating everything is rare and cheap next to serving a stale merge.
fn invalidate_meta_after_write(doctype: &str) {
    if META_DOCTYPES.contains(&doctype) {
        ferris_schema::CustomizationStore::invalidate_all_meta();
    }
}

/// Generic document store.
pub struct DocStore;

impl DocStore {
    /// The documents adjacent to `name` in the doctype's list order, for the
    /// form's previous/next controls.
    ///
    /// Neighbours are resolved through the engine's own list path (the same
    /// `EffectiveMeta` + `ListQuery` the list view uses), so the ordering and —
    /// critically — the `Read` permission filter are the engine's, not a second
    /// policy restated here. A document the caller cannot read is not a
    /// neighbour, so prev/next can never link to one.
    ///
    /// # Errors
    ///
    /// Returns a validation error for a malformed doctype/name, the engine's
    /// authorization error when the caller cannot read the document the
    /// neighbours belong to, and its metadata/storage error while listing.
    pub async fn neighbors(pool: &Db, doctype: &str, name: &str) -> Result<Neighbors> {
        validate_doctype(doctype)?;
        validate_name(name)?;
        // The neighbours belong to a document the caller is looking at, so the
        // same `Read` gate as `GET /api/resource/{doctype}/{name}` applies: a
        // caller who cannot read the document does not get to enumerate what is
        // next to it either.
        ensure_readable(pool, doctype, name).await?;
        let prev = neighbor(pool, doctype, name, "lt", "name desc").await?;
        let next = neighbor(pool, doctype, name, "gt", "name asc").await?;
        Ok(Neighbors { prev, next })
    }

    /// Kept for API compatibility; tables are now created on demand.
    ///
    /// Deliberately *not* `async`: it has no `.await` and the
    /// `unused_async` lint fired on every build. The signature change is
    /// source-compatible for a plain call (`DocStore::init(&pool)?`); callers
    /// that awaited it drop the `.await`.
    ///
    /// # Errors
    ///
    /// Never returns an error; the `Result` is kept only so existing callers
    /// keep compiling.
    pub const fn init(_pool: &Db) -> Result<()> {
        Ok(())
    }

    pub async fn list(
        pool: &Db,
        doctype: &str,
        params: &ListParams,
    ) -> Result<ListResponse<Value>> {
        validate_doctype(doctype)?;
        // Clamped like `list_requested`: the engine materialises and orders
        // every row before applying `limit`, so an unbounded client-supplied
        // limit is an amplification factor, not a page size (§A24/§C2).
        let limit = params.limit.unwrap_or(20).clamp(1, 1000);
        let offset = params.offset.unwrap_or(0);
        let meta = effective_meta(pool, doctype).await?;

        let mut query = ListQuery {
            fields: params.fields.clone(),
            limit: Some(limit),
            offset: Some(offset),
            order_by: normalize_order_by(params),
            search: params.search.clone(),
            ..Default::default()
        };
        if let Some(filters) = &params.filters {
            query.filters = filters.clone();
        }
        if let Some(raw) = params.link_filters.as_deref() {
            // The picker sends the filter the field declares; the target
            // `DocType` is the one in the path, so validating against its
            // metadata is what keeps a filter from naming another table's
            // column. An unknown `DocType` is the engine's error, not a
            // silently unfiltered page, so it cannot reach here as a filter.
            let Some(meta) = meta.as_ref() else {
                return Err(ferris_core::Error::Schema(
                    ferris_core::SchemaError::DocTypeNotFound(doctype.to_string()),
                ));
            };
            let canonical = ferris_schema::normalize_link_filters(raw, Some(meta))?;
            query.filter_ops = parse_list_filters(&canonical);
        }

        // The engine now filters by `Permission::Read` against the caller's
        // identity and reports `total` over what survived, so this route no
        // longer hands out every document in the table.
        let (data, total) = DocumentEngine::new(pool.clone())
            .list(&context(doctype, "", meta.as_ref()), &query)
            .await?;

        Ok(ListResponse {
            data,
            total,
            limit,
            offset,
            page: (offset as u64) / (limit.max(1) as u64) + 1,
            page_size: limit,
            next_cursor: None,
        })
    }

    /// Desk list with structural filters, server-side ordering and search.
    ///
    /// This is the endpoint the hydrated frontend uses; it evaluates the
    /// operator filters (`like`, `in`, ranges, AND/OR groups) and the
    /// `order_by` expression in the engine so pagination is authoritative.
    ///
    /// `user` is the caller's identity, needed only to resolve
    /// [`ListRequest::only_liked`]: a like lives in `tab_like` and not in a
    /// document field, so the predicate is turned into a set of docnames here
    /// and the engine does the actual filtering. Without a user the flag is
    /// ignored rather than treated as "match nothing", so an unidentified caller
    /// sees the unfiltered list instead of an empty one.
    pub async fn list_requested(
        pool: &Db,
        doctype: &str,
        req: &ListRequest,
        user: Option<&str>,
    ) -> Result<ListResponse<Value>> {
        validate_doctype(doctype)?;
        let limit = req.limit_page_length.clamp(1, 1000);
        // `limit_start` is a `u64` on the wire, but the engine and the response
        // both address rows with a `u32`; an out-of-range value saturates
        // instead of truncating to a wrong page.
        let offset = u32::try_from(req.limit_start).unwrap_or(u32::MAX);
        let meta = effective_meta(pool, doctype).await?;

        let only_names = match (req.only_liked, user) {
            (Some(true), Some(user)) => Some(
                LikeStore::new(pool.clone())
                    .liked_names(doctype, user)
                    .await?,
            ),
            _ => None,
        };

        // The cursor is opaque to the client; a token this server did not issue
        // (or one from another ordering) is a typed error, not an empty page.
        let cursor = match req.cursor.as_deref() {
            Some(raw) => Some(ListCursor::decode(raw)?),
            None => None,
        };
        // A cursor page is a keyset page: it replaces the numeric offset. The
        // response still reports `offset`/`page` for clients that paint a pager,
        // and reports `offset = 0` for the cursor walk.
        let offset = if cursor.is_some() { 0 } else { offset };

        let query = ListQuery {
            filter_ops: req
                .filters
                .as_deref()
                .map(parse_list_filters)
                .unwrap_or_default(),
            fields: req.fields.clone(),
            limit: Some(limit as u32),
            offset: Some(offset),
            order_by: req.order_by.clone(),
            search: req.search.clone(),
            only_names,
            cursor,
            ..Default::default()
        };

        let page = DocumentEngine::new(pool.clone())
            .list_page(&context(doctype, "", meta.as_ref()), &query)
            .await?;

        Ok(ListResponse {
            data: page.documents,
            total: page.total,
            limit: limit as u32,
            offset,
            page: u64::from(offset) / limit.max(1) + 1,
            page_size: limit as u32,
            next_cursor: page.next_cursor,
        })
    }

    /// Read one document, authorized as the ambient caller.
    ///
    /// This is the single-document IDOR route: it used to read the row with no
    /// context at all, so `GET /api/resource/<DocType>/<name>` returned any
    /// document in the system to any authenticated caller. It now resolves the
    /// caller's identity the same way the write routes do and the engine
    /// enforces `Permission::Read`.
    ///
    /// A caller without `Read` gets `PermissionDenied`, not `404`. That mirrors
    /// Frappe, and it does confirm the row exists — an existence oracle worth
    /// weighing against Frappe's own behaviour in a follow-up.
    pub async fn get(pool: &Db, doctype: &str, name: &str) -> Result<Value> {
        validate_doctype(doctype)?;
        validate_name(name)?;
        let meta = effective_meta(pool, doctype).await?;
        DocumentEngine::new(pool.clone())
            .get(&context(doctype, "", meta.as_ref()), name)
            .await
    }

    pub async fn create(pool: &Db, doctype: &str, mut data: Value) -> Result<Value> {
        validate_doctype(doctype)?;
        // M7: unlike update/delete, `create` takes the name from the request
        // body, so the client-chosen primary key goes through the same gates as
        // a route parameter — a malicious body could otherwise mint `/../`,
        // control-char or over-long names that no handler would ever produce.
        if let Some(name) = data.get("name").and_then(|v| v.as_str()) {
            if !name.is_empty() {
                validate_name(name)?;
            }
        }
        if doctype == crate::workspace_store::WORKSPACE {
            // A workspace's `content` is derived, never authored: rewrite it
            // from the columns this write is about to store so the feed reads
            // the same document the form saved.
            let name = data
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            crate::workspace_store::prepare_write(pool, &name, &mut data).await?;
        }
        let meta = effective_meta(pool, doctype).await?;
        let naming_series = meta
            .as_ref()
            .map(|m| m.naming_series.clone())
            .unwrap_or_default();
        let value = DocumentEngine::new(pool.clone())
            .create(&context(doctype, &naming_series, meta.as_ref()), data)
            .await?;
        // A DocType row is a projection for the operator; the store is what the
        // engine actually reads. Mirror it so `/api/resource/Custom Field` is
        // not a silent no-op (H1/A13).
        if is_customization_doctype(doctype) {
            sync_after_write(pool, doctype, None, Some(&value)).await?;
        }
        invalidate_meta_after_write(doctype);
        if let Some(name) = value.get("name").and_then(Value::as_str) {
            crate::notify::notify_doc_insert(doctype, name, &value);
        }
        Ok(value)
    }

    pub async fn update(pool: &Db, doctype: &str, name: &str, data: Value) -> Result<Value> {
        Self::update_with_version(pool, doctype, name, data, None).await
    }

    /// [`Self::update`] with an optional optimistic-concurrency precondition.
    ///
    /// `expected_version` is the `modified` the caller read. The engine compares
    /// it with the stored row before writing; a mismatch is
    /// [`ferris_core::DocumentError::VersionConflict`] (HTTP 409). `None` keeps
    /// the historical last-write-wins behaviour.
    pub async fn update_with_version(
        pool: &Db,
        doctype: &str,
        name: &str,
        mut data: Value,
        expected_version: Option<&str>,
    ) -> Result<Value> {
        validate_doctype(doctype)?;
        validate_name(name)?;
        if doctype == crate::workspace_store::WORKSPACE {
            crate::workspace_store::prepare_write(pool, name, &mut data).await?;
        }
        // The customization bridge needs the row as it was to remove a field
        // that moved (`dt`/`fieldname`) or to see a property that disappeared.
        let before = if is_customization_doctype(doctype) {
            Some(Self::get(pool, doctype, name).await?)
        } else {
            None
        };
        let meta = effective_meta(pool, doctype).await?;
        let mut ctx = context(doctype, "", meta.as_ref());
        if let Some(expected) = expected_version {
            ctx = ctx.with_expected_version(expected);
        }
        let value = DocumentEngine::new(pool.clone())
            .update(&ctx, name, data)
            .await?;
        if is_customization_doctype(doctype) {
            sync_after_write(pool, doctype, before.as_ref(), Some(&value)).await?;
        }
        invalidate_meta_after_write(doctype);
        // The changed-field diff is not available here; the emitted event still
        // carries the full new document so subscribers can re-render.
        crate::notify::notify_doc_update(doctype, name, &value, &Value::Null, &Value::Null);
        Ok(value)
    }

    /// Explicit partial write (`PATCH /api/resource/{doctype}/{name}`, the
    /// functional equivalent of Frappe's `doc.db_set`).
    ///
    /// Only the fields present in the body change; the rest of the stored
    /// document survives. The write is the ordinary engine update, so it runs
    /// validation, field permissions and the full lifecycle (`OnChange`
    /// included) exactly like `PUT`. What makes it a distinct verb is the
    /// contract: it is a field patch, not a document round-trip, so the
    /// engine-owned identity/bookkeeping fields are refused outright instead
    /// of being silently ignored or accepted when they happen to repeat the
    /// stored value. `PUT` keeps its read-modify-write tolerance.
    ///
    /// `name`, `owner` and `docstatus` have their own lifecycle
    /// (`rename`/`create_owned_by`/`set_docstatus`); allowing them here would
    /// let a patch forge lineage or skip the submit/cancel transition.
    ///
    /// # Errors
    ///
    /// Returns a validation error for a malformed doctype/name or a protected
    /// field in the body, and the engine's own permission, validation or
    /// storage error from the update it delegates to.
    #[allow(clippy::result_large_err)] // the crate-wide `Error`; siblings share it
    pub async fn patch(pool: &Db, doctype: &str, name: &str, data: Value) -> Result<Value> {
        validate_doctype(doctype)?;
        validate_name(name)?;
        if let Some(incoming) = data.as_object() {
            for protected in ["name", "owner", "docstatus"] {
                if incoming.contains_key(protected) {
                    return Err(ferris_core::Error::Validation(
                        ferris_core::ValidationError::Invalid(format!(
                            "`{protected}` cannot be changed by a PATCH; use the dedicated \
                             rename/ownership/docstatus operation"
                        )),
                    ));
                }
            }
        }
        Self::update(pool, doctype, name, data).await
    }

    pub async fn delete(pool: &Db, doctype: &str, name: &str) -> Result<()> {
        Self::delete_with_version(pool, doctype, name, None).await
    }

    /// [`Self::delete`] with an optional optimistic-concurrency precondition.
    ///
    /// The stored `modified` must match `expected_version` (when present) before
    /// the row is removed; a stale caller gets
    /// [`ferris_core::DocumentError::VersionConflict`] instead of deleting a
    /// document it never read.
    pub async fn delete_with_version(
        pool: &Db,
        doctype: &str,
        name: &str,
        expected_version: Option<&str>,
    ) -> Result<()> {
        validate_doctype(doctype)?;
        validate_name(name)?;
        if doctype == crate::workspace_store::WORKSPACE {
            // A standard page is re-seeded on boot and is the app's declaration:
            // deleting it would make it vanish until a restart, and `reset`
            // exists for undoing an edit without removing the row.
            crate::workspace_store::ensure_deletable(pool, name).await?;
        }
        let before = if is_customization_doctype(doctype) {
            Some(Self::get(pool, doctype, name).await?)
        } else {
            None
        };
        let meta = effective_meta(pool, doctype).await?;
        let mut ctx = context(doctype, "", meta.as_ref());
        if let Some(expected) = expected_version {
            ctx = ctx.with_expected_version(expected);
        }
        DocumentEngine::new(pool.clone()).delete(&ctx, name).await?;
        // Removing the DocType row removes the customization it projected; a
        // deleted field must disappear from `effective_meta` on the next read.
        if is_customization_doctype(doctype) {
            sync_after_write(pool, doctype, before.as_ref(), None).await?;
        }
        invalidate_meta_after_write(doctype);
        // The document is gone, so its own activity feed is no longer readable
        // (the endpoint gates on `Read`); the engine recorded the tombstone in
        // the delete transaction, so a later re-creation keeps a continuous
        // history.
        // The row is gone, so the previous document is no longer readable; the
        // event still tells subscribers that this name disappeared.
        crate::notify::notify_doc_delete(doctype, name, None);
        Ok(())
    }
}

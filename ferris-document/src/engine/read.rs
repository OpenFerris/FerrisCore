use super::support::*;
use super::*;
use crate::filters::{self};
use crate::list_sql;
use ferris_core::permissions::Permission;
use ferris_core::permissions::ReadScope;
use ferris_core::{DocumentError, Error, Result, ValidationError, Value};
use ferris_db::Db;
use std::collections::HashSet;
use std::sync::RwLock;

/// Serializes the first `ensure_table` of each database.
///
/// The readiness set is shared per `Db`, but the check and the `CREATE TABLE`
/// are separated by an `await`. A cold form opens the document, its neighbours
/// and its engagement at once; without this lock they all run the same DDL and
/// SQLite rejects every writer but one with `database is locked`.
static ENSURE_TABLE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Hard ceiling on the rows the non-exhaustive list fallback will materialise.
///
/// The fallback filters in Rust because a predicate or a permission decision
/// cannot reach SQL; the page itself is taken afterwards, so the scan cannot be
/// limited to the requested page. This ceiling is what stops one list request
/// over a large table from becoming an out-of-memory. Production is generous
/// (a table that needs a Rust-side filter this large should be narrowed in the
/// query); tests use a small value so the overflow path is cheap to exercise.
#[cfg(not(test))]
const MAX_LIST_SCAN: u32 = 50_000;
#[cfg(test)]
const MAX_LIST_SCAN: u32 = 10;

/// The fallback scan cap, resolved at compile time.
const fn max_list_scan() -> u32 {
    MAX_LIST_SCAN
}

impl DocumentEngine {
    /// The document engine over `db`.
    ///
    /// Every engine records change history and consults document shares: there
    /// is no opt-out flag. `tab_version` and `tab_share` are created lazily (and
    /// cached process-wide per database), so a caller never has to know whether
    /// a site ran the side-table migration.
    pub fn new(db: Db) -> Self {
        let ensured = ensured_for(db.id());
        Self { db, ensured }
    }

    /// The backing database, for callers that need the same connection.
    pub fn db(&self) -> &Db {
        &self.db
    }

    pub(super) fn ensured_tables(&self) -> &RwLock<HashSet<String>> {
        self.ensured.get_or_init(|| RwLock::new(HashSet::new()))
    }

    /// Create the table for `doctype` if needed (cached per process).
    ///
    /// The columns are resolved from the **effective** metadata, so a custom
    /// field gets a real column even though it is not in the compiled
    /// declaration. A `DocType` with no registry entry only gets the system
    /// columns, which keeps ad-hoc test names working.
    pub async fn ensure_table(&self, doctype: &str) -> Result<String> {
        self.ensure_table_with(doctype, None).await
    }

    /// [`Self::ensure_table`] with the caller's metadata as a fallback when the
    /// registry has no entry for `doctype`.
    pub async fn ensure_table_with(
        &self,
        doctype: &str,
        fallback: Option<&DoctypeMeta>,
    ) -> Result<String> {
        let table = table_name(doctype)?;
        let ready = || {
            self.ensured_tables()
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&table)
        };
        if ready() {
            return Ok(table);
        }
        let _guard = ENSURE_TABLE_LOCK.lock().await;
        if ready() {
            return Ok(table);
        }
        let dialect = self.db.dialect();
        let shape = DocShape::resolve(&self.db, doctype, dialect, fallback).await?;
        // The shared definition, so a lazily-created table and a migrated one
        // are the same table. `ensure_table` is already `IF NOT EXISTS`, so this
        // is a no-op when the migration already ran.
        self.db
            .ensure_table(&table, &ferris_schema::migration::document_columns())
            .await?;
        // A table created before these columns existed gains them nullable.
        for name in ["modified_by", "amended_from", "workflow_state"] {
            self.db
                .ensure_column(&table, &ferris_db::sql::Column::new(name, "VARCHAR(255)"))
                .await?;
        }
        if let Some(meta) = &shape.meta {
            // Declared fields get a real column. A fresh table gets them from
            // the generator below; an existing one receives them here as
            // nullable `ALTER TABLE ... ADD COLUMN`.
            for field in &shape.columns {
                if let Some(column) = nullable_column(field, dialect)? {
                    self.db.ensure_column(&table, &column).await?;
                }
            }
            // The generator owns the parent table, the child tables, the
            // declared/unique/search indexes and `document_indexes`.
            for sql in ferris_schema::doctype_columns::create_doc_type_statements(meta, dialect)? {
                self.db.execute_script_tolerant(&sql).await?;
            }
            // Custom fields on a child DocType are not in the compiled child
            // declaration, so the effective child shape adds its columns and
            // link columns to an existing child table.
            for child in &shape.tables {
                let child_table = table_name(&child.child)?;
                for (name, ty) in [
                    ("parent", "VARCHAR(255)"),
                    ("parenttype", "VARCHAR(255)"),
                    ("parentfield", "VARCHAR(255)"),
                    ("idx", "BIGINT"),
                ] {
                    self.db
                        .ensure_column(&child_table, &ferris_db::sql::Column::new(name, ty))
                        .await?;
                }
                for field in &child.columns {
                    if let Some(column) = nullable_column(field, dialect)? {
                        self.db.ensure_column(&child_table, &column).await?;
                    }
                }
                self.db
                    .ensure_index(
                        "parent",
                        &child_table,
                        &["parent", "parentfield", "idx"],
                        false,
                    )
                    .await?;
            }
            // The full-text index is global, not per DocType: it is created
            // with the first DocType that has metadata. A database whose build
            // lacks FTS5 fails here and list search keeps the Rust fallback;
            // that is a warning, never a boot failure.
            if let Err(error) = search::ensure(&self.db).await {
                tracing::warn!(
                    %error,
                    doctype,
                    "full-text search index unavailable; list search falls back to the Rust scan"
                );
            }
        } else {
            // A DocType with no registered metadata (a test or a runtime name)
            // still gets the standard indexes on the system columns.
            for (name, columns, unique) in ferris_schema::migration::document_indexes() {
                self.db.ensure_index(name, &table, columns, unique).await?;
            }
        }
        // Append-only logs declare `sort("creation", "desc")` and grow without
        // bound (an `Audit Event` table is six figures on a real install).
        // Without this index the list is a full scan plus a temp B-tree. It is
        // created here, outside `document_indexes`: that list is checksummed
        // into every doctype's migration, and a new entry there would make
        // `ferris migrate` report checksum drift on an existing database.
        // `ensure_index` is idempotent.
        self.db
            .ensure_index("idx_creation", &table, &["creation"], false)
            .await?;
        self.ensured_tables()
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(table.clone());
        Ok(table)
    }

    /// Re-run the schema for `doctype` after its metadata changed.
    ///
    /// `ensure_table` caches the tables it has ensured per database, so a
    /// runtime `DocType` edit that adds a field would otherwise reuse the
    /// stale cache and never execute the `ALTER TABLE`. This drops the cache
    /// entry first and then ensures the table again.
    ///
    /// # Errors
    ///
    /// The same errors as [`Self::ensure_table`].
    pub async fn refresh_table(&self, doctype: &str) -> Result<String> {
        let table = table_name(doctype)?;
        self.ensured_tables()
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&table);
        self.ensure_table(doctype).await
    }

    /// Forget that `doctype`'s table was ensured, without recreating it.
    ///
    /// The runtime `DocType` lifecycle drops the table and then calls this: a
    /// cache entry left behind would make the next write skip `CREATE TABLE`
    /// and fail on a table that no longer exists for no visible reason. Kept
    /// separate from [`Self::refresh_table`] because this path must not create
    /// anything.
    ///
    /// # Errors
    ///
    /// [`ferris_core::ValidationError::Invalid`] when `doctype` is not a valid
    /// table name.
    #[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy.
    pub fn forget_table(&self, doctype: &str) -> Result<()> {
        let table = table_name(doctype)?;
        self.ensured_tables()
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&table);
        Ok(())
    }

    /// Rebuild the full-text index for one `DocType`.
    ///
    /// # Errors
    ///
    /// The search backend is unavailable (FTS5 not compiled in) or a row cannot
    /// be read/indexed.
    pub async fn reindex_search(&self, doctype: &str) -> Result<usize> {
        super::search::rebuild(&self.db, doctype).await
    }

    /// Read a row **without any authorization**.
    ///
    /// Private on purpose. `get()` and `list()` are the only public reads, and
    /// both authorize; this one exists for the lifecycle operations
    /// (`update`/`delete`/`set_docstatus`), which already authorized against
    /// the *stored* owner with the correct action — `Write`, `Delete`,
    /// `Submit` — and must not be re-gated on `Read` first, or a principal
    /// granted `Write` without `Read` would be unable to save.
    ///
    /// Returns the document together with the `owner` **column**. The column is
    /// the authoritative owner: nothing in a request body can write a column
    /// directly, which is the same reason C1's fix refuses to trust the payload.
    pub(super) async fn read_row(
        &self,
        ctx: &EngineContext<'_>,
        name: &str,
    ) -> Result<(Value, Option<String>)> {
        self.ensure_table_with(&ctx.doctype, ctx.meta).await?;
        read_row_via(
            &mut WriteSink::Db(&self.db),
            &self.db,
            &ctx.doctype,
            name,
            ctx.meta,
        )
        .await
    }

    /// [`Self::read_row`] plus the SQL-backed virtual fields.
    ///
    /// A detail returned to the caller uses this; a write precondition
    /// (`save_single`, a secret read, a lifecycle operation) keeps the stored
    /// row so a computed value can never reach a snapshot or a restore body.
    pub(super) async fn read_row_for_read(
        &self,
        ctx: &EngineContext<'_>,
        name: &str,
    ) -> Result<(Value, Option<String>)> {
        self.ensure_table_with(&ctx.doctype, ctx.meta).await?;
        read_row_for_read_via(
            &mut WriteSink::Db(&self.db),
            &self.db,
            &ctx.doctype,
            name,
            ctx.meta,
        )
        .await
    }

    /// Fetch a document by name, authorized as `ctx.user`.
    ///
    /// The DocType comes from the context, not from a separate argument: a
    /// mismatch between the two used to be possible, and a permission check
    /// against the wrong DocType is a permission check against nothing.
    ///
    /// A principal with no `Read` right gets `PermissionDenied` rather than
    /// `NotFound`, matching Frappe (`frappe/permissions.py::has_permission`).
    /// That does confirm the row exists, which is an existence oracle a
    /// `404` would not have. Kept deliberately for parity with Frappe; it is
    /// recorded as a residual in §C2 of the audit.
    pub async fn get(&self, ctx: &EngineContext<'_>, name: &str) -> Result<Value> {
        self.get_for(ctx, name, Permission::Read).await
    }

    /// Read a row while requiring `action` instead of `Read`.
    ///
    /// Used by operations that must read a document they are not merely
    /// allowed to see — `amend` clones a submitted document into a fresh draft,
    /// so it needs `Permission::Amend` (Frappe lists `amend` among the
    /// per-DocType rights, `frappe/permissions.py:22`). Gating that on `Read`
    /// alone would let any principal who can see a submitted document duplicate
    /// it, which is the same escalation C1 was about, one level down.
    pub async fn get_for(
        &self,
        ctx: &EngineContext<'_>,
        name: &str,
        action: Permission,
    ) -> Result<Value> {
        if is_virtual(ctx) {
            // A Virtual DocType has no row to read, so the permission decision
            // is made against the DocType's rules first and the provider is the
            // only data source. The engine never invents a `tab…` read here.
            self.authorize(ctx, name, None, action).await?;
            let provider = virtual_doctype_provider(&ctx.doctype).ok_or_else(|| {
                Error::Document(DocumentError::VirtualDoctypeProviderMissing {
                    doctype: ctx.doctype.clone(),
                })
            })?;
            return virtual_read(ctx, provider.get(ctx, name)?);
        }
        let (value, owner) = self.read_row_for_read(ctx, name).await?;
        self.ensure_runtime_tables().await?;
        self.authorize(ctx, name, authz_owner(ctx, owner.as_deref()), action)
            .await?;
        // FRA-03: the role rules admit the *action*; a `User Permission` narrows
        // which rows. The decision needs the stored document, so it runs here,
        // once per read, and never as a second policy path.
        enforce_user_permission_read(ctx, &value)?;
        Ok(virtual_read(ctx, value)?)
    }

    /// Read the one document of a Single `DocType`, creating it with its field
    /// defaults on first access.
    ///
    /// A Single (`is_single = true`, Frappe `Single DocType`) has exactly one
    /// document, named after the `DocType` itself, with no list view and no
    /// caller-chosen name. Frappe materialises that row during `migrate`; here
    /// the row is created lazily so a freshly registered Single exists the first
    /// time the Desk opens it, whether or not a migration has run since.
    ///
    /// Materialising the row is a framework concern, not a user action, so the
    /// auto-create **skips `Permission::Create`**: a principal with only `Read`
    /// can open the Single and the defaults are written on their behalf. Every
    /// subsequent read and write is authorized normally (role rules, no owner
    /// shortcut — see [`authz_owner`]).
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError::Invalid`] when the `DocType` is not a Single,
    /// and a permission or storage error from the read/insert it performs.
    pub async fn get_single(&self, ctx: &EngineContext<'_>) -> Result<Value> {
        if !is_single(ctx) {
            return Err(Error::Validation(ValidationError::Invalid(format!(
                "`{}` is not a Single DocType",
                ctx.doctype
            ))));
        }
        // A Single is not a public document by virtue of being single: a read
        // needs an identity (`Read`), and the lazy materialisation below is a
        // framework write on that identity's behalf (DOC-01).
        require_authenticated(ctx, &ctx.doctype, Permission::Read)?;
        let name = ctx.doctype.clone();
        match self.read_row_for_read(ctx, &name).await {
            Ok((value, owner)) => {
                self.ensure_runtime_tables().await?;
                self.authorize(
                    ctx,
                    &name,
                    authz_owner(ctx, owner.as_deref()),
                    Permission::Read,
                )
                .await?;
                enforce_user_permission_read(ctx, &value)?;
                Ok(virtual_read(ctx, value)?)
            }
            Err(Error::Document(DocumentError::NotFound { .. })) => {
                // Materialising the row is a write. It used to skip permission
                // entirely, so any authenticated caller (even one with no grant
                // on the DocType) could create the Single and receive its
                // defaults (DOC-01). A DocType-level `Read` is the minimum for
                // asking to see it.
                self.ensure_runtime_tables().await?;
                self.authorize(ctx, &name, None, Permission::Read).await?;
                self.insert_inner(ctx, None, Value::Object(ferris_core::Map::new()), true)
                    .await
            }
            Err(e) => Err(e),
        }
    }

    /// Save the one document of a Single `DocType` (upsert).
    ///
    /// The document is created with its defaults if it does not exist yet and
    /// updated in place otherwise, so a client never has to know whether the
    /// row has been materialised. `name` is always the `DocType` name; a body
    /// that tries to name the document something else is rejected by the update
    /// path (the engine re-asserts `name`).
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError::Invalid`] when the `DocType` is not a Single,
    /// and a permission, validation or storage error from the update/insert it
    /// performs.
    pub async fn save_single(&self, ctx: &EngineContext<'_>, data: Value) -> Result<Value> {
        if !is_single(ctx) {
            return Err(Error::Validation(ValidationError::Invalid(format!(
                "`{}` is not a Single DocType",
                ctx.doctype
            ))));
        }
        // Saving a Single is a write even when the row does not exist yet. An
        // anonymous context has no identity to authorize, so it is refused
        // before the create-vs-update branch (DOC-01).
        require_authenticated(ctx, &ctx.doctype, Permission::Create)?;
        let name = ctx.doctype.clone();
        match self.read_row(ctx, &name).await {
            Ok(_) => self.update(ctx, &name, data).await,
            Err(Error::Document(DocumentError::NotFound { .. })) => {
                // Creating a Single is still a create: it must be authorized as
                // such before the defaults are written (DOC-01).
                self.ensure_runtime_tables().await?;
                self.authorize(ctx, &name, None, Permission::Create).await?;
                let mut data = match data {
                    Value::Object(map) => map,
                    _ => ferris_core::Map::new(),
                };
                data.insert("name".to_string(), Value::from(name));
                self.insert_inner(ctx, None, Value::Object(data), true)
                    .await
            }
            Err(e) => Err(e),
        }
    }

    /// List documents.
    ///
    /// Filtering, ordering and pagination are pushed into SQL wherever the
    /// storage layer can answer them — see [`crate::list_sql`] for what that
    /// covers and what it cannot. Two things have to hold before SQL may page:
    ///
    /// * the read decision must be known for the whole DocType up front, or
    ///   `LIMIT` would be applied to rows that are about to be dropped and the
    ///   page would come back short with a `total` counting unreadable rows;
    /// * every filter must have reached SQL, or the same `total` would be a
    ///   count of the pushed-down subset only.
    ///
    /// When either is false the list falls back to filtering in Rust, and
    /// `total` counts what survived so the two always agree. Frappe reaches the
    /// same agreement differently: `DatabaseQuery.execute()` folds the permission
    /// condition into the SQL (`add_user_permissions` /
    /// `get_permission_query_conditions`) so it never has a fallback — it has
    /// real columns for every field, and so does this store (ADR 0001).
    pub async fn list(
        &self,
        ctx: &EngineContext<'_>,
        params: &crate::ListQuery,
    ) -> Result<(Vec<Value>, u64)> {
        let page = self.list_page(ctx, params).await?;
        Ok((page.documents, page.total))
    }

    /// [`Self::list`] plus the cursor that asks for the following page.
    ///
    /// The rows and `total` are exactly what [`Self::list`] returns; the extra
    /// token is built from the last row's ordering value and its `name`, so a
    /// caller can page without `OFFSET`.
    pub async fn list_page(
        &self,
        ctx: &EngineContext<'_>,
        params: &crate::ListQuery,
    ) -> Result<crate::ListPage> {
        if is_virtual(ctx) {
            // The provider owns filtering, ordering and pagination (see
            // `VirtualDoctypeProvider::list`); the engine still enforces the
            // DocType-level `Read` rule before handing it the query. The total
            // is the provider's `count`, never the page length: a paginating
            // provider would otherwise report 2 rows for `limit=2` on a
            // 10-row source (audit A9).
            //
            // A cursor is a statement about *this* table's columns; a virtual
            // provider has none. Refusing it is the typed answer, not a page
            // that quietly ignores the boundary.
            if params.cursor.is_some() {
                return Err(Error::Validation(ValidationError::InvalidValue {
                    field: "cursor".to_string(),
                    message: "cursor paging is not available for a virtual DocType".to_string(),
                }));
            }
            self.authorize(ctx, ctx.doctype.as_str(), None, Permission::Read)
                .await?;
            let provider = virtual_doctype_provider(&ctx.doctype).ok_or_else(|| {
                Error::Document(DocumentError::VirtualDoctypeProviderMissing {
                    doctype: ctx.doctype.clone(),
                })
            })?;
            let documents = provider.list(ctx, params)?;
            let total = provider.count(ctx, params)?;
            let documents = virtual_read_many(ctx, documents, params.fields.as_deref())?;
            return Ok(crate::ListPage {
                documents,
                total,
                next_cursor: None,
            });
        }
        let doctype = ctx.doctype.as_str();
        let table = self.ensure_table_with(doctype, ctx.meta).await?;
        let dialect = self.db.dialect();

        let scope = match ctx.user.as_ref() {
            // An anonymous context opted into reads sees every row by
            // definition — `can_read` returns `Ok` for all of them — so there
            // is nothing to filter.
            None if ctx.allow_anonymous => ReadScope::All,
            None => ReadScope::None,
            Some(user) => ferris_core::permissions::read_scope(user, doctype),
        };

        // FRA-03: with a `User Permission` installed every row is a function of
        // its own `Link` values, which the planner cannot fold into the query
        // generically. `read_scope` already answers `PerRow`; this keeps the
        // "SQL may not page it" guarantee independent of the policy
        // classification, so `LIMIT` can never shorten the page or inflate
        // `total` with rows the caller cannot read.
        let value_restricted = ctx.user.as_ref().is_some_and(|user| {
            ferris_core::permissions::has_user_permissions_for(&user.id, doctype)
        });

        // Documents the caller may read only because of a share (DOC8): the role
        // scope in `plan`/`can_read` does not know about `tab_share`, so a shared
        // document would otherwise be missing from the caller's list. Loaded once
        // per page — a set of names, not a query per row — and skipped entirely
        // when the role scope already admits every row (`All`): a share only
        // ever adds a row, and there is nothing to add.
        self.ensure_runtime_tables().await?;
        let shared = if scope == ReadScope::All {
            HashSet::new()
        } else {
            self.readable_share_names(ctx).await?
        };
        let scope = if scope == ReadScope::None && !shared.is_empty() {
            // No role policy grants a read at all, but a share does. Force the
            // per-row path, where `can_read` admits the shared names by name.
            ReadScope::PerRow
        } else {
            scope
        };
        if scope == ReadScope::None {
            return Ok(crate::ListPage {
                documents: Vec::new(),
                total: 0,
                next_cursor: None,
            });
        }

        // The declared fields that own a real column in this dialect, read from
        // the effective metadata, so the plan can never name a column the table
        // does not have and a custom field is pushable like a compiled one.
        let shape = DocShape::resolve(&self.db, doctype, dialect, ctx.meta).await?;
        let columns = &shape.columns;

        // The full-text index answers `search` when it can. Only a DocType the
        // registry knows is indexed (`ensure_table` runs the DDL and every write
        // indexes it), so only that case may trust the index; a metadata-less
        // runtime name keeps the Rust scan over the reconstructed document.
        // Anything the index cannot answer (no FTS5, a term the backend
        // rejects) stays in `params.search` and the Rust scan below applies it
        // exactly as before. The resolved names arrive as `only_names`, the
        // existing "a predicate decided elsewhere" channel, and intersect with
        // whatever the caller already restricted.
        let mut params = params.clone();
        if search::indexable(doctype)
            && let Some(term) = params
                .search
                .as_deref()
                .map(str::trim)
                .filter(|term| !term.is_empty())
        {
            match search::names(&self.db, doctype, term).await {
                Ok(names) => {
                    let names = match params.only_names.take() {
                        Some(only) => names.intersection(&only).cloned().collect(),
                        None => names,
                    };
                    params.only_names = Some(names);
                    params.search = None;
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        doctype,
                        "full-text search index did not answer; keeping the Rust scan"
                    );
                }
            }
        }
        let params = &params;

        // SQL-backed virtual fields: only the ones the caller projected or a
        // Rust-side filter/order needs. A normal list does not ask for them, so
        // the expression never runs; a form/detail does, and it costs one column
        // of the same query. A filter on a virtual field stays in Rust (the
        // planner records it as `NotAColumn`), so the expression has to travel
        // with the row for the fallback to evaluate it.
        let sql_virtuals: Vec<_> = shape
            .sql_virtuals
            .iter()
            .filter(|(field, _)| {
                let name = field.fieldname.as_str();
                params
                    .fields
                    .as_ref()
                    .is_none_or(|fields| fields.iter().any(|candidate| candidate == name))
                    || params.filters.contains_key(name)
                    || params.filter_ops.iter().any(|filter| filter.field == name)
                    || params
                        .order_by
                        .as_deref()
                        .is_some_and(|order| order.split_whitespace().next() == Some(name))
            })
            .cloned()
            .collect();
        let (mut plan, residual) = list_sql::Plan::build(
            dialect,
            &params.filters,
            &params.filter_ops,
            params.search.as_deref(),
            params.order_by.as_deref(),
            columns,
        );
        plan = plan.with_sql_virtuals(&sql_virtuals);
        let mut only_names_in_rust = false;
        if let Some(only) = &params.only_names {
            // A name set is a `name IN (...)`: the one predicate the engine's
            // callers use to hand it a decision reached elsewhere (see
            // `ListQuery::only_names`), and it is always column-backed.
            if only.is_empty() {
                // An empty allow-list matches nothing. Short-circuit rather than
                // emitting `IN ()`, which is a syntax error on every dialect.
                return Ok(crate::ListPage {
                    documents: Vec::new(),
                    total: 0,
                    next_cursor: None,
                });
            }
            // A broad FTS hit or an "only liked" set can exceed SQLite's
            // variable ceiling. Keep the set for the Rust evaluator instead of
            // emitting an `IN` the smallest backend rejects; the page/count
            // path is then the non-exhaustive one, which is correct.
            if only.len() <= 800 {
                plan = plan.with_in("name", only.iter().cloned().collect())?;
            } else {
                only_names_in_rust = true;
            }
        }
        // `true` when the owner-or-share union reached SQL, so `page_is_exhaustive`
        // may stay true even with a non-empty `shared` set. A set too large for
        // the backend's bind ceiling is not pushed and keeps the bounded Rust
        // fallback instead.
        let mut share_pushed = false;
        match scope {
            // `All` needs no narrowing; `PerRow` must not be narrowed here,
            // because a `WHERE owner = ?` would drop rows the policy allows to
            // somebody who merely can also read their own.
            ReadScope::Owner => {
                let user = ctx.user.as_ref();
                if let Some(user) = user {
                    if shared.is_empty() {
                        plan = plan.with_equality("owner", Value::string(&user.id))?;
                    } else if shared.len() <= 800 {
                        // The common share case: `owner = ? OR name IN (...)`,
                        // one disjunction, so SQL can own the page and the
                        // total instead of materialising the table in Rust.
                        // The 800 bound is the same ceiling `only_names` uses
                        // for the smallest backend's variable limit.
                        plan = plan.with_owner_or_names(&user.id, shared.iter().cloned())?;
                        share_pushed = true;
                    }
                }
            }
            ReadScope::All | ReadScope::PerRow => {}
            ReadScope::None => unreachable!("handled above"),
        }
        if !residual.is_empty() {
            tracing::debug!(
                doctype,
                residual = ?residual,
                "filters stayed in Rust: the plan records what could not be pushed into SQL"
            );
        }

        // Cursor paging: the cursor names the last row of the previous page, and
        // the plan turns it into a keyset `WHERE`. A cursor issued for another
        // ordering is refused instead of paging a different set.
        let (order_field, order_desc) = effective_order(params);
        if let Some(cursor) = &params.cursor {
            cursor.identify(doctype, &order_field, order_desc)?;
            plan = plan.with_keyset(&cursor.value, cursor.name.clone(), columns)?;
        }
        let offset = if params.cursor.is_some() {
            0
        } else {
            params.offset.unwrap_or(0)
        };
        let limit = params.limit.unwrap_or(20);
        // SQL may own the page only when it also owns the count.
        let page_is_exhaustive = plan.is_complete()
            && scope != ReadScope::PerRow
            && (shared.is_empty() || share_pushed)
            && !value_restricted
            && !only_names_in_rust;

        let (documents, total, has_more) = if page_is_exhaustive {
            // A cursor page is a keyset page: `LIMIT` with no `OFFSET`, so a
            // row written during the walk cannot shift the boundary.
            let page = if params.cursor.is_some() {
                plan.select_keyset(&table, dialect, limit)?
            } else {
                plan.select_page(&table, dialect, limit, offset)?
            };
            let rows = self.db.fetch_all(&page).await?;
            let total = self
                .db
                .fetch_one(&plan.count(&table, dialect)?)
                .await?
                .count("n");
            let mut documents = rows
                .iter()
                .map(|row| shape.row_to_document(row))
                .collect::<Result<Vec<_>>>()?;
            read_children_batch(
                &mut WriteSink::Db(&self.db),
                &shape,
                doctype,
                &mut documents,
            )
            .await?;
            // A cursor page has no position to compare with `total`, so a full
            // page asks whether one row exists after its last key. The probe
            // is what makes `next_cursor` `None` on the *last* page instead of
            // handing out a token whose follow-up is an empty page.
            let has_more = if params.cursor.is_some() {
                if documents.len() as u64 >= u64::from(limit) {
                    self.has_row_after(
                        &plan,
                        &table,
                        dialect,
                        documents.last(),
                        &order_field,
                        columns,
                    )
                    .await?
                } else {
                    false
                }
            } else {
                (u64::from(offset) + documents.len() as u64) < total
            };
            (documents, total, has_more)
        } else {
            // The fallback cannot express the page's `LIMIT` (it filters in
            // Rust first), so it bounds the scan instead: `cap + 1` rows are
            // fetched, and the extra row is the overflow signal. The check runs
            // before any child table is read, so an oversized scan costs one
            // parent query, never a full materialisation of the children.
            let cap = max_list_scan();
            let rows = self
                .db
                .fetch_all(&plan.select_all_bounded(&table, dialect, cap)?)
                .await?;
            if rows.len() > cap as usize {
                return Err(Error::Validation(ValidationError::Invalid(format!(
                    "list scan for {doctype} exceeded {cap} rows; narrow the filters or add a User Permission predicate"
                ))));
            }
            // The owner column feeds the per-row decision; it travels beside the
            // document instead of inside it, so no value has to be cloned to
            // hydrate the children first.
            let mut values: Vec<Value> = Vec::with_capacity(rows.len());
            let mut owners: Vec<Option<String>> = Vec::with_capacity(rows.len());
            for row in &rows {
                values.push(shape.row_to_document(row)?);
                owners.push(row.opt_str("owner"));
            }
            read_children_batch(&mut WriteSink::Db(&self.db), &shape, doctype, &mut values).await?;
            let mut documents: Vec<Value> = values
                .into_iter()
                .zip(owners)
                .filter_map(|(value, owner)| {
                    // The resource identity the policy is evaluated against is the
                    // row's own name, which the reconstruction always carries.
                    let doc_name = value
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    // A refused row is dropped, not fatal: one unreadable document
                    // must not empty the whole page. A row the caller can only
                    // read through a share is admitted by name (DOC8).
                    if !shared.contains(&doc_name) {
                        can_read(ctx, &doc_name, owner.as_deref()).ok()?;
                    }
                    // FRA-03: a `User Permission` narrows the rows even when the
                    // role/share decision admits them.
                    if !user_permission_allows(ctx, &value) {
                        return None;
                    }
                    Some(value)
                })
                .filter(|value| params.matches(value))
                .collect();

            // A `WHERE` cannot order by a field it has no column for, so the
            // sort stays in Rust whenever the plan could not express it.
            let order_by = params
                .order_by
                .as_deref()
                .filter(|expr| !expr.trim().is_empty())
                .filter(|_| plan.orders_in_rust());
            if let Some(order_by) = order_by {
                documents = filters::order_documents(documents, order_by);
            }

            // The SQL path can express a keyset only over a column; when the
            // ordering stays in Rust the boundary is applied here, after the
            // sort, with the document representation the sort used.
            if let Some(cursor) = &params.cursor {
                documents.retain(|value| after_cursor(value, cursor, order_desc));
            }
            let total = documents.len() as u64;
            let skip = offset as usize;
            let take = limit as usize;
            let has_more = documents.len() > skip.saturating_add(take);
            let documents = documents.into_iter().skip(skip).take(take).collect();
            (documents, total, has_more)
        };

        // The cursor is built from the rows *before* field projection, because
        // a projection may drop the ordering field the cursor needs.
        let next_cursor = if has_more {
            next_cursor(
                &documents,
                doctype,
                &order_field,
                order_desc,
                columns,
                params,
            )?
        } else {
            None
        };

        // Field-level read permissions and `Password` masking happen last, on
        // the rows that survived the filter and the page, so filtering and
        // search still see the real values. The projection is passed through so
        // a list that never asked for a virtual field does not compute one.
        let mut documents = virtual_read_many(ctx, documents, params.fields.as_deref())?;
        if let Some(fields) = &params.fields {
            documents = documents
                .into_iter()
                .map(|value| project(value, fields))
                .collect();
        }
        Ok(crate::ListPage {
            documents,
            total,
            next_cursor,
        })
    }

    /// Whether one row sorts after the last row of a keyset page.
    ///
    /// The probe is a keyset `LIMIT 1` with the same filters, so it answers for
    /// exactly the page boundary the next request would use. It runs only when
    /// a page is full, which is the only case where the answer is unknown.
    // The shared `Error` taxonomy is intentionally not boxed.
    #[allow(clippy::result_large_err)]
    async fn has_row_after(
        &self,
        plan: &list_sql::Plan,
        table: &str,
        dialect: ferris_db::Dialect,
        last: Option<&Value>,
        order_field: &str,
        columns: &[ferris_schema::FieldMeta],
    ) -> Result<bool> {
        let Some(last) = last else {
            return Ok(false);
        };
        let Some(name) = last.get("name").and_then(Value::as_str) else {
            return Ok(false);
        };
        let value = last.get(order_field).cloned().unwrap_or(Value::Null);
        let plan = plan
            .clone()
            .with_keyset(&value, name.to_string(), columns)?;
        Ok(self
            .db
            .fetch_optional(&plan.select_keyset(table, dialect, 1)?)
            .await?
            .is_some())
    }
}

/// The ordering field and direction a list request applies.
///
/// Mirrors the planner: no `order_by` means the engine default `modified desc`,
/// and a blank expression means the same. Used to identify a cursor and to read
/// the ordering value of the last row.
#[allow(clippy::option_if_let_else)]
fn effective_order(params: &crate::ListQuery) -> (String, bool) {
    match params
        .order_by
        .as_deref()
        .map(str::trim)
        .filter(|expr| !expr.is_empty())
    {
        Some(expr) => {
            let mut tokens = expr.split_whitespace();
            let field = tokens.next().unwrap_or("name").to_string();
            let desc = tokens
                .next()
                .is_some_and(|direction| direction.eq_ignore_ascii_case("desc"));
            (field, desc)
        }
        None => ("modified".to_string(), true),
    }
}

/// Whether `value` sorts after the cursor row in the requested direction.
///
/// Empty/missing order values sort last in both directions (`order_documents`
/// documents that rule); a cursor sitting on one has nothing after it.
fn after_cursor(value: &Value, cursor: &crate::ListCursor, desc: bool) -> bool {
    let cell = value.get(&cursor.field);
    let cell_empty = cell.is_none_or(|value| match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        _ => false,
    });
    let cursor_empty = matches!(&cursor.value, Value::Null)
        || matches!(&cursor.value, Value::String(text) if text.is_empty());
    if cursor_empty {
        return false;
    }
    if cell_empty {
        return true;
    }
    let ordering = if desc {
        filters::compare_cells(cell, Some(&cursor.value)).reverse()
    } else {
        filters::compare_cells(cell, Some(&cursor.value))
    };
    ordering.is_gt()
        || (ordering.is_eq()
            && value
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name > cursor.name.as_str()))
}

/// Build the token that asks for the page after `documents`.
///
/// `None` when the last row has no ordering value (there is nothing to key the
/// next page on). On an explicit cursor request that is a typed error: silently
/// stopping would drop the rest of a migration.
#[allow(clippy::result_large_err)]
fn next_cursor(
    documents: &[Value],
    doctype: &str,
    order_field: &str,
    order_desc: bool,
    columns: &[ferris_schema::FieldMeta],
    params: &crate::ListQuery,
) -> Result<Option<String>> {
    let Some(last) = documents.last() else {
        return Ok(None);
    };
    let Some(name) = last.get("name").and_then(Value::as_str) else {
        return Ok(None);
    };
    let value = last.get(order_field).cloned().unwrap_or(Value::Null);
    if matches!(value, Value::Null)
        || !list_sql::cursor_value_is_bindable(order_field, &value, columns)
    {
        if params.cursor.is_some() {
            return Err(Error::Validation(ValidationError::InvalidValue {
                field: "cursor".to_string(),
                message:
                    "cannot continue: the ordering field is empty on the next row; order by a non-null field"
                        .to_string(),
            }));
        }
        return Ok(None);
    }
    Ok(Some(
        crate::ListCursor {
            doctype: doctype.to_string(),
            field: order_field.to_string(),
            desc: order_desc,
            value,
            name: name.to_string(),
        }
        .encode(),
    ))
}

/// Refuse an operation whose context has no acting user.
///
/// `allow_anonymous` is not an identity: a Single's lazy row (and any other
/// operation that needs an owner, a share or a role decision) cannot be
/// authorized without one. The error is the same typed denial a failed
/// permission check produces, so callers keep matching one variant.
#[allow(clippy::result_large_err)] // crate-wide `Error`; boxing it would leak into every caller
fn require_authenticated(ctx: &EngineContext<'_>, name: &str, action: Permission) -> Result<()> {
    if ctx.user.is_some() {
        return Ok(());
    }
    Err(Error::Authz(ferris_core::AuthzError::PermissionDenied {
        action: action.as_str().to_string(),
        resource: format!("{} {name}", ctx.doctype),
    }))
}

// Tests live next to the code because the A7 patch scope lists only this file;
// the shared `engine::tests` modules are outside it.
#[cfg(test)]
mod tests {
    use super::*;
    use ferris_schema::DoctypeMeta;

    fn single_meta() -> DoctypeMeta {
        DoctypeMeta {
            name: "A7SingleSettings".to_string(),
            is_single: true,
            fields: vec![ferris_schema::FieldMeta {
                fieldname: "company".to_string(),
                fieldtype: "Data".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    async fn row_count(db: &Db, doctype: &str) -> u64 {
        let table = ferris_schema::migration::document_table(doctype).unwrap();
        if !db.table_exists(&table).await.unwrap() {
            return 0;
        }
        db.fetch_one(&ferris_db::Stmt::new(
            format!("SELECT COUNT(*) AS n FROM {table}"),
            Vec::new(),
        ))
        .await
        .unwrap()
        .count("n")
    }

    /// DOC-01: materialising a Single is a write, and an anonymous context is
    /// not an identity — even when it opted into anonymous access.
    #[tokio::test]
    async fn single_materialisation_denies_anonymous_read_and_create() {
        let db = ferris_db::memory_db().await.unwrap();
        let engine = DocumentEngine::new(db.clone());
        let meta = single_meta();
        let ctx = EngineContext::new("A7SingleSettings", "")
            .with_meta(&meta)
            .allow_anonymous(true);

        let err = engine.get_single(&ctx).await.unwrap_err();
        assert!(
            matches!(
                err,
                Error::Authz(ferris_core::AuthzError::PermissionDenied { .. })
            ),
            "anonymous get_single must be denied, got {err:?}"
        );
        let err = engine
            .save_single(&ctx, ferris_core::value!({ "company": "x" }))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                Error::Authz(ferris_core::AuthzError::PermissionDenied { .. })
            ),
            "anonymous save_single must be denied, got {err:?}"
        );
        assert_eq!(
            row_count(&db, "A7SingleSettings").await,
            0,
            "a denied request must not materialise the row"
        );
    }

    /// DOC-01: an authenticated principal with the DocType grant materialises
    /// the Single normally, so the guard closes the anonymous hole only.
    #[tokio::test]
    async fn single_materialisation_allows_an_authenticated_reader() {
        let db = ferris_db::memory_db().await.unwrap();
        let engine = DocumentEngine::new(db.clone());
        let meta = single_meta();
        let mut user = ferris_core::User::system_user("a7@local".to_string(), "A7".to_string());
        user.id = "a7@local".to_string();
        user.roles = vec!["System Manager".to_string()];
        let ctx = EngineContext::new("A7SingleSettings", "")
            .with_meta(&meta)
            .with_user(&user);

        let created = engine.get_single(&ctx).await.unwrap();
        assert_eq!(
            created.get("name").and_then(|v| v.as_str()),
            Some("A7SingleSettings")
        );
        assert_eq!(row_count(&db, "A7SingleSettings").await, 1);
    }

    /// PERF-05: a lifecycle filter is converted to the `SMALLINT` column, so the
    /// list is a `WHERE docstatus = ?` instead of a full scan and a Rust word
    /// comparison. The behavioural half lives here; the generated SQL is pinned
    /// in `list_sql::plan::tests`.
    #[tokio::test]
    async fn a_docstatus_filter_returns_only_the_lifecycle_state() {
        let db = ferris_db::memory_db().await.unwrap();
        let engine = DocumentEngine::new(db);
        let ctx = EngineContext::new("C3StatusList", "C3-.#####").allow_anonymous(true);
        let draft = engine
            .create(&ctx, ferris_core::value!({ "title": "draft" }))
            .await
            .unwrap();
        let submitted = engine
            .create(&ctx, ferris_core::value!({ "title": "submitted" }))
            .await
            .unwrap();
        let name = |value: &Value| {
            value
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        engine
            .set_docstatus(&ctx, &name(&submitted), crate::DocStatus::Submitted)
            .await
            .unwrap();

        let params = crate::ListQuery {
            filter_ops: vec![crate::filters::ListFilter {
                field: "docstatus".to_string(),
                op: crate::filters::FilterOp::Equals,
                value: Value::string("submitted"),
                or: false,
            }],
            ..Default::default()
        };
        let (documents, total) = engine.list(&ctx, &params).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(name(&documents[0]), name(&submitted));
        assert_ne!(name(&documents[0]), name(&draft));
    }

    /// FRA-03, end to end: a user limited to `Customer A` sees only `Customer A`
    /// in a list and is refused `Customer B` by name; with no rule installed the
    /// same two calls return both rows and the document.
    #[tokio::test]
    async fn a_user_permission_narrows_the_list_and_the_single_read() {
        use crate::engine::tests::user_permission_source::install;
        use ferris_core::permissions::UserPermissionRule;

        let meta = DoctypeMeta {
            name: "D1Customer".to_string(),
            fields: vec![ferris_schema::FieldMeta::data("title")],
            ..Default::default()
        };
        let db = ferris_db::memory_db().await.unwrap();
        let engine = DocumentEngine::new(db);
        // Anonymous creation is opted in; the row is owned by `ada` so the
        // owner shortcut is what admits it before the narrowing applies.
        let create_ctx = EngineContext::new("D1Customer", "")
            .with_meta(&meta)
            .with_explicit_name()
            .allow_anonymous(true);
        for (name, title) in [("CUST-A", "a"), ("CUST-B", "b")] {
            engine
                .create_owned_by(
                    &create_ctx,
                    "ada@local",
                    ferris_core::value!({ "name": name, "title": title }),
                )
                .await
                .unwrap();
        }

        let mut user = ferris_core::User::system_user("ada@local".to_string(), "Ada".to_string());
        user.id = "ada@local".to_string();
        user.roles = vec!["D1 Reader".to_string()];
        let ctx = EngineContext::new("D1Customer", "")
            .with_meta(&meta)
            .with_user(&user);

        // No rule: the previous behaviour, both rows.
        {
            let _installed = install(Vec::new());
            let (documents, total) = engine
                .list(&ctx, &crate::ListQuery::default())
                .await
                .unwrap();
            assert_eq!(total, 2);
            assert_eq!(documents.len(), 2);
            engine.get(&ctx, "CUST-B").await.unwrap();
        }

        // Restricted to CUST-A: one row, and the other name is a denial.
        let _installed = install(vec![UserPermissionRule::new(
            "ada@local",
            "D1Customer",
            "CUST-A",
        )]);
        let (documents, total) = engine
            .list(&ctx, &crate::ListQuery::default())
            .await
            .unwrap();
        assert_eq!(total, 1, "the total must count only readable rows");
        assert_eq!(documents.len(), 1);
        assert_eq!(
            documents[0].get("name").and_then(Value::as_str),
            Some("CUST-A")
        );
        engine.get(&ctx, "CUST-A").await.unwrap();
        let error = engine
            .get(&ctx, "CUST-B")
            .await
            .expect_err("CUST-B must be denied");
        assert!(
            matches!(
                error,
                Error::Authz(ferris_core::AuthzError::PermissionDenied { .. })
            ),
            "{error:?}"
        );
    }
}

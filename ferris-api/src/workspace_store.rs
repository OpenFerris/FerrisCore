//! Persisting the in-code workspace registry as `Workspace` documents.
//!
//! The workspace registry (`ferris_core::workspaces`) is a process-global map
//! built from compiled declarations. This store is its data-driven mirror:
//! every boot writes each declared workspace into `tabWorkspace` as an ordinary
//! document, so the desk is backed by documents the Desk can list and inspect
//! instead of by an in-memory map alone.
//!
//! Two directions, both idempotent:
//!
//! * [`seed_workspaces`] walks the registry and upserts one row per workspace.
//!   This is what the host calls at boot, after `register_workspace_catalog`.
//! * [`load_workspaces`] reads those rows back into [`WorkspaceSpec`]s, which is
//!   what the desk endpoints lay out. A row whose `content` is missing or
//!   unreadable still yields a workspace, rebuilt from its own columns and child
//!   rows.
//!
//! The full ferris `WorkspaceSpec` travels in the `content` field (Frappe's
//! hidden workspace-content column), because the Frappe-shaped columns cannot
//! represent ferris's nested item groups or the grid `folder`; the columns are a
//! projection, `content` is the source — the same split as `DoctypeStore`'s
//! `meta_json`.
#![allow(clippy::result_large_err)] // `Error` is the crate-wide error type; boxing it would leak into every caller.

use ferris_auth::User;
use ferris_core::workspaces::{WorkspaceItemKind, WorkspaceItemSpec, WorkspaceSpec};
use ferris_core::{Error, Result, SerializationError, Value};
use ferris_db::sql::{Column, Ident, UpsertBuilder, UpsertSet};
use ferris_db::{Db, Stmt};
use ferris_document::{DocumentEngine, EngineContext, ListQuery};
use ferris_schema::DoctypeMeta;
use ferris_schema::contract::{WorkspaceBlock, WorkspaceBlocks};
use std::collections::HashMap;

use crate::service::service_context;

/// The `Workspace` `DocType` this store reads and writes.
pub const WORKSPACE: &str = "Workspace";

/// Framework bookkeeping: the fingerprint the seed wrote for each workspace.
///
/// It is deliberately **not** a `DocType` field: the seed must not add columns
/// to the public `Workspace` document, and the engine rejects a key that the
/// metadata does not declare. Keeping the last seeded fingerprint here is what
/// lets the next boot tell "the declaration changed" (refresh) from "an
/// operator edited the row" (leave it alone) — LOGIC-02.
const SEED_STAMPS_TABLE: &str = "tabWorkspaceSeed";

/// What a [`seed_workspaces`] did.
#[derive(Debug, Default, Clone)]
pub struct WorkspaceSeedReport {
    /// Names of the workspaces the registry declares, in registry order. A row
    /// that already matched the declaration (or an operator's edit) was left
    /// untouched but is still reported here.
    pub seeded: Vec<String>,
    /// `name: error` lines for workspaces that could not be written. A bad
    /// declaration must not stop the boot, so these are reported rather than
    /// returned as an error — the same contract as `seed_singletons`.
    pub warnings: Vec<String>,
}

/// The access-control columns of one `Workspace` row.
///
/// Kept beside the [`WorkspaceSpec`] instead of inside it: the spec is the
/// declaration an app compiles, while these are the stored page's permissions
/// and ordering. A workspace is visible to a viewer only when these admit them
/// ([`visible_to`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceFlags {
    /// Shipped by an app; cannot be deleted and can be reset to its declaration.
    pub standard: bool,
    /// Shared with every signed-in user the roles admit.
    pub public: bool,
    /// Restrict the page to one user (Frappe's `for_user`).
    pub for_user: Option<String>,
    /// Declared display order; lower comes first.
    pub sequence_id: i64,
    /// `Workspace.is_hidden`: addressable by name but left out of the feed.
    pub hidden: bool,
    /// Parent page of a nested workspace.
    pub parent_page: Option<String>,
    /// `Workspace.type`: `Workspace`, `Link` or `URL`.
    pub kind: String,
    /// The row's `owner`, used to admit a private page to the person who made it.
    pub owner: String,
    /// Roles allowed to see the page (`Has Role` child rows).
    pub roles: Vec<String>,
    /// The module the page belongs to (`Workspace.module`); checked against
    /// `User.allow_modules`.
    pub module: String,
}

/// One stored `Workspace` page: its declaration, its access flags and every
/// child-table block.
///
/// [`WorkspaceSpec`] alone cannot carry the flags, the blocks beyond links and
/// shortcuts, or the page's roles, so the feeds would have had to read the row
/// twice and disagree about which shape was authoritative. This is the one
/// projection both `/api/modules` and the page endpoints are built from.
#[derive(Debug, Clone, Default)]
pub struct StoredWorkspace {
    /// The sidebar/declaration shape, with the fields `content` used to be the
    /// only home for (the grid folder, new-tab links).
    pub spec: WorkspaceSpec,
    /// Access-control and ordering columns.
    pub flags: WorkspaceFlags,
    /// The navigation links of the page.
    pub blocks: WorkspaceBlocks,
    /// `Workspace Default Link` rows: which link opens for a role on entry.
    pub default_links: Vec<WorkspaceDefaultLink>,
}

/// One `Workspace Default Link` row: a role and the link it opens.
///
/// `role` is empty for the fallback row that applies to everyone. Rows are
/// evaluated in table order: the first role the viewer holds wins, then the
/// role-less fallback.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceDefaultLink {
    /// Role that owns this rule (`None`/empty = everyone).
    pub role: String,
    /// Target of one of the workspace links (route or URL), or `dashboard`.
    pub link: String,
}

impl StoredWorkspace {
    /// A process-declared workspace, as the DB-less fallback and the tests see
    /// it: standard and public, in declaration order, with blocks projected
    /// from its declared items.
    #[must_use]
    pub fn declared(spec: &WorkspaceSpec, sequence: usize) -> Self {
        let mut document = ferris_core::Map::new();
        document.insert("name".to_string(), Value::from(spec.name.clone()));
        document.insert("label".to_string(), Value::from(spec.label.clone()));
        document.insert("title".to_string(), Value::from(spec.label.clone()));
        document.insert("module".to_string(), Value::from(spec.module.clone()));
        document.insert(
            "icon".to_string(),
            Value::from(spec.icon.clone().unwrap_or_default()),
        );
        document.insert(
            "dashboard".to_string(),
            Value::from(spec.dashboard.clone().unwrap_or_default()),
        );
        document.insert("type".to_string(), Value::from("Workspace"));
        document.insert("standard".to_string(), Value::from(true));
        document.insert("public".to_string(), Value::from(true));
        document.insert(
            "sequence_id".to_string(),
            Value::from(u32::try_from(sequence).unwrap_or(u32::MAX)),
        );
        document.insert("links".to_string(), link_rows(spec));
        document.insert("roles".to_string(), Value::Array(Vec::new()));
        let document = Value::Object(document);
        Self {
            spec: spec.clone(),
            flags: flags_of(&document),
            blocks: blocks_of(&document),
            default_links: Vec::new(),
        }
    }
}

/// Whether `flags` admits `viewer`.
///
/// `None` is the framework's own context (the seed, the boot diagnostics), not
/// a guest: it sees every row. A signed-in user is admitted by, in order, an
/// administrator role, a `for_user` match, a role in `roles`, a public/standard
/// page, or being the row's owner. The order matters: `for_user` and `roles`
/// narrow a page that would otherwise be public, so a private page is never
/// served to everyone because `public` happened to be set.
#[must_use]
pub fn visible_to(flags: &WorkspaceFlags, viewer: Option<&User>) -> bool {
    let Some(user) = viewer else {
        return true;
    };
    if is_admin(user) {
        return true;
    }
    // `User.allow_modules` is a visibility whitelist, not a grant: when it is
    // non-empty a page whose module is outside it is removed from every feed
    // (`/api/modules`, `/api/workspaces`, `/api/workspace/{name}`). An empty
    // list keeps the historical "every module" behaviour.
    let allow_modules = user.allow_modules();
    if !allow_modules.is_empty()
        && !flags.module.is_empty()
        && !allow_modules.iter().any(|module| module == &flags.module)
    {
        return false;
    }
    if let Some(for_user) = flags.for_user.as_deref() {
        return !for_user.is_empty() && for_user == user.id;
    }
    if !flags.roles.is_empty() {
        return flags
            .roles
            .iter()
            .any(|role| user.roles.iter().any(|held| held == role));
    }
    if flags.public || flags.standard {
        return true;
    }
    !flags.owner.is_empty() && flags.owner == user.id
}

/// The framework's administrator roles, which see every page.
fn is_admin(user: &User) -> bool {
    user.roles.iter().any(|role| {
        role.eq_ignore_ascii_case("Administrator") || role.eq_ignore_ascii_case("System Manager")
    })
}

/// Whether a link restricted to `roles` admits `user`.
///
/// Empty roles means "everyone the workspace already admits"; an administrator
/// sees every link, matching the page-level rule.
fn link_roles_admit(roles: &[String], user: &User) -> bool {
    if roles.is_empty() || is_admin(user) {
        return true;
    }
    roles
        .iter()
        .any(|role| user.roles.iter().any(|held| held == role))
}

/// The sidebar items `viewer` may see: role-restricted links removed, and a
/// group dropped when every child behind it was removed.
#[must_use]
pub fn items_for_viewer(page: &StoredWorkspace, viewer: Option<&User>) -> Vec<WorkspaceItemSpec> {
    match viewer {
        None => page.spec.items.clone(),
        Some(user) => visible_items(&page.spec.items, user),
    }
}

fn visible_items(items: &[WorkspaceItemSpec], user: &User) -> Vec<WorkspaceItemSpec> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if !link_roles_admit(&item.roles, user) {
            continue;
        }
        if item.children.is_empty() {
            out.push(item.clone());
            continue;
        }
        let children = visible_items(&item.children, user);
        if children.is_empty() {
            continue;
        }
        let mut copy = item.clone();
        copy.children = children;
        out.push(copy);
    }
    out
}

/// The page as `viewer` sees it: the stored spec with its role-restricted
/// links removed.
#[must_use]
pub fn spec_for_viewer(page: &StoredWorkspace, viewer: Option<&User>) -> WorkspaceSpec {
    let mut spec = page.spec.clone();
    spec.items = items_for_viewer(page, viewer);
    spec
}

/// The link a workspace opens for `viewer` on entry, if a default applies.
///
/// The first `Workspace Default Link` row whose role the viewer holds wins, then
/// a role-less row. The target is matched against the viewer-visible links; a
/// target the viewer cannot see is ignored so a restricted link never leaks as
/// the entry point. `None` means "open the workspace dashboard", which is the
/// historical behaviour.
#[must_use]
pub fn default_link_for(page: &StoredWorkspace, viewer: Option<&User>) -> Option<String> {
    let user = viewer?;
    let mut fallback: Option<&str> = None;
    for row in &page.default_links {
        if row.link.trim().is_empty() {
            continue;
        }
        if row.role.trim().is_empty() {
            fallback.get_or_insert(row.link.as_str());
            continue;
        }
        if user.roles.iter().any(|held| held == &row.role) {
            return Some(row.link.clone());
        }
    }
    fallback.map(str::to_string)
}

/// The engine context for a framework workspace write.
///
/// A workspace is framework-owned, not caller-owned: the seed runs before any
/// request exists, as the system with anonymous access allowed. This is the same
/// rationale as `DoctypeStore::context`; the write surface stays role-governed
/// whenever a real user goes through `/api/resource/Workspace` instead.
fn context(meta: Option<&DoctypeMeta>) -> EngineContext<'_> {
    let mut ctx = EngineContext::new(WORKSPACE, "");
    ctx.meta = meta;
    ctx.allow_anonymous(true)
}

/// Stable fingerprint of the parts a seed owns in a `Workspace` row.
///
/// FNV-1a: deterministic across processes, dependency-free, and only used to
/// decide whether a write is needed — not as a security primitive. The fields
/// are the ones the Desk edits (`label`, `content`, placement); `modified`,
/// `owner` and the child-row framing are engine bookkeeping and are excluded so
/// an engine stamp cannot make every boot look like a declaration change.
fn fingerprint(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The fingerprint of a document body the seed produced or read back.
fn row_fingerprint(document: &Value) -> Option<String> {
    let label = document.get("label").and_then(Value::as_str)?;
    let content = document.get("content").and_then(Value::as_str)?;
    let module = document
        .get("module")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let icon = document
        .get("icon")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let sequence = document
        .get("sequence_id")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    Some(fingerprint(&[
        label,
        content,
        module,
        icon,
        &sequence.to_string(),
    ]))
}

/// Project one declared workspace into a `Workspace` document body.
fn body(spec: &WorkspaceSpec, sequence: usize) -> Result<Value> {
    let json = serde_json::to_value(spec)
        .map_err(|e| Error::Serialization(SerializationError::Json(e)))?;
    let content = serde_json::to_string(&json)
        .map_err(|e| Error::Serialization(SerializationError::Json(e)))?;

    let mut body = ferris_core::Map::new();
    body.insert("name".to_string(), Value::from(spec.name.clone()));
    body.insert("label".to_string(), Value::from(spec.label.clone()));
    body.insert("title".to_string(), Value::from(spec.label.clone()));
    body.insert("module".to_string(), Value::from(spec.module.clone()));
    body.insert(
        "icon".to_string(),
        Value::from(spec.icon.clone().unwrap_or_default()),
    );
    body.insert(
        "dashboard".to_string(),
        Value::from(spec.dashboard.clone().unwrap_or_default()),
    );
    body.insert(
        "folder".to_string(),
        Value::from(spec.folder.clone().unwrap_or_default()),
    );
    // A declared workspace is a standard, public Workspace tile (not a plain
    // Link/URL one), so the desk groups it like any shipped workspace.
    body.insert("type".to_string(), Value::from("Workspace"));
    body.insert("standard".to_string(), Value::from(true));
    body.insert("public".to_string(), Value::from(true));
    body.insert("is_hidden".to_string(), Value::from(false));
    body.insert(
        "sequence_id".to_string(),
        Value::from(u32::try_from(sequence).unwrap_or(u32::MAX)),
    );
    body.insert("content".to_string(), Value::from(content));
    body.insert("links".to_string(), link_rows(spec));
    body.insert("roles".to_string(), Value::Array(Vec::new()));
    Ok(Value::Object(body))
}

/// The `links` child rows of a declared workspace: the doctype/route links and
/// the `Card Break` rows that open a group (its children follow underneath).
fn link_rows(spec: &WorkspaceSpec) -> Value {
    let mut rows = Vec::new();
    let mut idx: i64 = 0;
    for item in &spec.items {
        push_link_rows(item, &spec.name, &mut idx, &mut rows);
    }
    Value::Array(rows)
}

fn push_link_rows(item: &WorkspaceItemSpec, parent: &str, idx: &mut i64, rows: &mut Vec<Value>) {
    if item.children.is_empty() && item.kind() == WorkspaceItemKind::Url {
        *idx += 1;
        let mut row = child_row(parent, "links", *idx);
        row.insert("type".to_string(), Value::from("Link"));
        row.insert("label".to_string(), Value::from(item.label.clone()));
        row.insert(
            "icon".to_string(),
            Value::from(item.icon.clone().unwrap_or_default()),
        );
        row.insert("link_type".to_string(), Value::from("URL"));
        row.insert(
            "url".to_string(),
            Value::from(item.href.clone().unwrap_or_default()),
        );
        if let Some(filters) = item.filters.clone() {
            row.insert("filters".to_string(), Value::from(filters));
        }
        rows.push(Value::Object(row));
        return;
    }
    *idx += 1;
    let mut row = child_row(parent, "links", *idx);
    row.insert("label".to_string(), Value::from(item.label.clone()));
    row.insert(
        "icon".to_string(),
        Value::from(item.icon.clone().unwrap_or_default()),
    );

    if !item.children.is_empty() {
        // A group is a link card: a `Card Break` then its members.
        row.insert("type".to_string(), Value::from("Card Break"));
        rows.push(Value::Object(row));
        for child in &item.children {
            push_link_rows(child, parent, idx, rows);
        }
        return;
    }

    row.insert("type".to_string(), Value::from("Link"));
    match item.kind() {
        WorkspaceItemKind::Doctype => {
            row.insert("link_type".to_string(), Value::from("DocType"));
            row.insert(
                "link_to".to_string(),
                Value::from(item.doctype.clone().unwrap_or_default()),
            );
        }
        WorkspaceItemKind::Route => {
            // A ferris route has no Frappe equivalent; `Page` is the closest
            // `link_type`, with the route as the target.
            row.insert("link_type".to_string(), Value::from("Page"));
            row.insert(
                "link_to".to_string(),
                Value::from(item.route.clone().unwrap_or_default()),
            );
        }
        WorkspaceItemKind::Url => {
            row.insert("link_type".to_string(), Value::from("URL"));
            row.insert(
                "url".to_string(),
                Value::from(item.href.clone().unwrap_or_default()),
            );
        }
        WorkspaceItemKind::Group => {}
    }
    if let Some(filters) = item.filters.clone() {
        row.insert("filters".to_string(), Value::from(filters));
    }
    rows.push(Value::Object(row));
}

/// A child row's shared framing (`idx`/`parent`/`parenttype`/`parentfield`).
fn child_row(parent: &str, parentfield: &str, idx: i64) -> ferris_core::Map {
    let mut row = ferris_core::Map::new();
    row.insert("idx".to_string(), Value::from(idx));
    row.insert("parent".to_string(), Value::from(parent));
    row.insert("parenttype".to_string(), Value::from(WORKSPACE));
    row.insert("parentfield".to_string(), Value::from(parentfield));
    row
}

/// Create the seed-stamp table and read the fingerprints written last time.
async fn seed_stamps(pool: &Db) -> Result<HashMap<String, String>> {
    pool.ensure_table(
        SEED_STAMPS_TABLE,
        &[
            Column::new("name", "VARCHAR(255)").not_null().primary_key(),
            Column::new("hash", "VARCHAR(32)").not_null(),
        ],
    )
    .await?;
    let quoted = Ident::new(SEED_STAMPS_TABLE)?.quote(pool.dialect());
    let rows = pool
        .fetch_all(&Stmt::new(
            format!("SELECT name, hash FROM {quoted}"),
            Vec::new(),
        ))
        .await?;
    let mut stamps = HashMap::new();
    for row in rows {
        if let (Ok(name), Ok(hash)) = (row.str("name"), row.str("hash")) {
            stamps.insert(name, hash);
        }
    }
    Ok(stamps)
}

/// Remember the fingerprint this boot wrote for `name`.
async fn save_stamp(pool: &Db, name: &str, hash: &str) -> Result<()> {
    pool.upsert(
        UpsertBuilder::new(pool.dialect(), SEED_STAMPS_TABLE)
            .values(vec![
                ("name", Value::from(name)),
                ("hash", Value::from(hash)),
            ])
            .conflict_on(["name"])
            .on_update("hash", UpsertSet::Value(Value::from(hash)))
            .build()?,
    )
    .await?;
    Ok(())
}

/// Upsert one declared workspace into `tabWorkspace`.
///
/// A row is written only when the declaration actually changed. When the
/// stored fingerprint no longer matches the one this seed wrote, an operator
/// edited the row: their version wins and the declaration is not re-applied
/// (LOGIC-02). `stamps` is `None` when the bookkeeping table could not be
/// opened; the seed then falls back to the old "write when the body differs"
/// behaviour instead of failing.
async fn upsert(
    pool: &Db,
    engine: &DocumentEngine,
    ctx: &EngineContext<'_>,
    spec: &WorkspaceSpec,
    sequence: usize,
    stamps: Option<&HashMap<String, String>>,
) -> Result<()> {
    let body = body(spec, sequence)?;
    let desired = row_fingerprint(&body).unwrap_or_default();
    let existing = match engine.get(ctx, &spec.name).await {
        Ok(document) => Some(document),
        Err(Error::Document(ferris_core::DocumentError::NotFound { .. })) => None,
        Err(error) => return Err(error),
    };

    match existing {
        Some(document) => {
            let current = row_fingerprint(&document);
            if let Some(stamps) = stamps {
                match stamps.get(&spec.name) {
                    // Same declaration, row untouched since the last seed.
                    Some(stamp)
                        if *stamp == desired && current.as_deref() == Some(stamp.as_str()) =>
                    {
                        return Ok(());
                    }
                    // The row changed since the seed wrote it: it is the
                    // operator's now, so a boot must not revert it.
                    Some(stamp) if current.as_deref() != Some(stamp.as_str()) => {
                        return Ok(());
                    }
                    // A row seeded before this table existed and never touched.
                    None if current.as_deref() == Some(desired.as_str()) => {
                        save_stamp(pool, &spec.name, &desired).await?;
                        return Ok(());
                    }
                    _ => {}
                }
            } else if current.as_deref() == Some(desired.as_str()) {
                return Ok(());
            }
            engine.update(ctx, &spec.name, body).await?;
        }
        None => {
            engine.create(ctx, body).await?;
        }
    }
    if stamps.is_some() {
        save_stamp(pool, &spec.name, &desired).await?;
    }
    Ok(())
}

/// Mirror every declared workspace into `tabWorkspace`.
///
/// Idempotent: an existing row is refreshed only when the declaration changed
/// and the row still matches what the previous seed wrote. An operator edit is
/// preserved across boots. Never fails as a whole — a failure for one workspace
/// is collected in [`WorkspaceSeedReport::warnings`] so one bad declaration
/// cannot abort the boot. Must run **after** `register_workspace_catalog()`.
pub async fn seed_workspaces(pool: &Db) -> WorkspaceSeedReport {
    seed_specs(pool, &ferris_core::workspaces::registered_workspaces()).await
}

/// Mirror an explicit list of declared workspaces into `tabWorkspace`.
///
/// The I/O body of [`seed_workspaces`], split out so tests can seed a fixture
/// list without touching the process-global registry (which the desk/panel tests
/// serialise among themselves but cannot share with this module).
async fn seed_specs(pool: &Db, specs: &[WorkspaceSpec]) -> WorkspaceSeedReport {
    let meta = ferris_schema::get_doctype(WORKSPACE);
    let ctx = context(meta.as_deref());
    let engine = DocumentEngine::new(pool.clone());

    let mut report = WorkspaceSeedReport::default();
    let stamps = match seed_stamps(pool).await {
        Ok(stamps) => Some(stamps),
        Err(error) => {
            // The guard is an optimisation and an edit-preservation mechanism;
            // losing it must not stop the mirror from being written.
            report
                .warnings
                .push(format!("workspace seed bookkeeping unavailable: {error}"));
            None
        }
    };
    for (sequence, spec) in specs.iter().enumerate() {
        match upsert(pool, &engine, &ctx, spec, sequence, stamps.as_ref()).await {
            Ok(()) => report.seeded.push(spec.name.clone()),
            Err(e) => report.warnings.push(format!("{}: {e}", spec.name)),
        }
    }
    report
}

/// Read every stored `Workspace` back into its ferris [`WorkspaceSpec`], with
/// no viewer filter.
///
/// Used by the seed bookkeeping and the tests; the request path uses
/// [`load_workspaces_for`].
///
/// # Errors
///
/// Returns the engine error when `tabWorkspace` cannot be read.
pub async fn load_workspaces(pool: &Db) -> Result<Vec<WorkspaceSpec>> {
    Ok(load_pages(pool)
        .await?
        .into_iter()
        .map(|page| page.spec)
        .collect())
}

/// The specs a `viewer` may see in the feed: role/owner/public filtering
/// applied, hidden pages excluded.
///
/// `None` is the framework's own context and sees everything.
///
/// # Errors
///
/// Returns the engine error when `tabWorkspace` cannot be read.
pub async fn load_workspaces_for(pool: &Db, viewer: Option<&User>) -> Result<Vec<WorkspaceSpec>> {
    Ok(load_pages_for(pool, viewer, false)
        .await?
        .into_iter()
        .map(|page| spec_for_viewer(&page, viewer))
        .collect())
}

/// Read every stored `Workspace` page with its flags and blocks, in display
/// order, with no viewer filter.
///
/// Rows are ordered by `sequence_id` then name, so the layout is stable across
/// boots — the same order the declaration index produced.
///
/// # Errors
///
/// Returns the engine error when `tabWorkspace` cannot be read.
pub async fn load_pages(pool: &Db) -> Result<Vec<StoredWorkspace>> {
    load_pages_named(pool, None).await
}

/// [`load_pages`] with an optional `name = ?` filter.
///
/// `Some(name)` is the single-page read: the filter is a `name` predicate, so
/// SQL answers it and the engine never materialises the other workspaces. The
/// public [`load_pages`] keeps the unfiltered behaviour for the list callers.
///
/// # Errors
///
/// Returns the engine error when `tabWorkspace` cannot be read.
async fn load_pages_named(pool: &Db, name: Option<&str>) -> Result<Vec<StoredWorkspace>> {
    let meta = ferris_schema::get_doctype(WORKSPACE);
    let ctx = context(meta.as_deref());
    let engine = DocumentEngine::new(pool.clone());
    // `limit: None` is explicit: the engine applies its own default page, and
    // the `total` below is what says whether that page was the whole table.
    // LOGIC-03: this used to silently return the first 20 workspaces when an
    // install had more, so later tiles disappeared from the Desk.
    let mut query = ListQuery {
        limit: None,
        ..Default::default()
    };
    if let Some(name) = name {
        query
            .filters
            .insert("name".to_string(), Value::string(name));
    }
    let (mut documents, total) = engine.list(&ctx, &query).await?;
    // A named read asks for at most one row; only the full list needs the
    // second, wider request when the default page was not the whole table.
    if name.is_none() && (documents.len() as u64) < total {
        let limit = u32::try_from(total).unwrap_or(u32::MAX);
        let (all, _) = engine
            .list(
                &ctx,
                &ListQuery {
                    limit: Some(limit),
                    ..Default::default()
                },
            )
            .await?;
        documents = all;
    }

    // `sequence_id` is the declaration index the seed stamped; the name breaks
    // ties (and orders hand-written rows, which have none). This reproduces the
    // registry's declaration order, which the desk layout depends on.
    documents.sort_by(|a, b| {
        let ka = a
            .get("sequence_id")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);
        let kb = b
            .get("sequence_id")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);
        ka.cmp(&kb).then_with(|| {
            let na = a.get("name").and_then(Value::as_str).unwrap_or("");
            let nb = b.get("name").and_then(Value::as_str).unwrap_or("");
            na.cmp(nb)
        })
    });
    Ok(documents.iter().filter_map(page_of).collect())
}

/// The pages `viewer` may see.
///
/// `include_hidden` decides whether `is_hidden` rows are returned: the feed
/// (`/api/modules`, `/api/desk-layout`) leaves them out, while the management
/// list (`/api/workspaces`) needs them so a hidden page can be brought back.
///
/// # Errors
///
/// Returns the engine error when `tabWorkspace` cannot be read.
pub async fn load_pages_for(
    pool: &Db,
    viewer: Option<&User>,
    include_hidden: bool,
) -> Result<Vec<StoredWorkspace>> {
    let mut pages = load_pages(pool).await?;
    pages.retain(|page| visible_to(&page.flags, viewer) && (include_hidden || !page.flags.hidden));
    Ok(pages)
}

/// One page by name, if it exists and `viewer` may see it.
///
/// Hidden pages are returned: a direct link to a hidden workspace is how the
/// page is reached at all, and the flag says "away from the feed", not
/// "inaccessible".
///
/// # Errors
///
/// Returns the engine error when `tabWorkspace` cannot be read.
pub async fn load_page(
    pool: &Db,
    name: &str,
    viewer: Option<&User>,
) -> Result<Option<StoredWorkspace>> {
    let page = load_pages_named(pool, Some(name))
        .await?
        .into_iter()
        .find(|page| page.spec.name == name);
    Ok(page.filter(|page| visible_to(&page.flags, viewer)))
}

/// Read every `Folder` row as a Desk grid folder. A missing/unavailable table
/// yields `None` so the caller keeps the in-code registry fallback.
pub async fn load_folders(pool: &Db) -> Option<Vec<ferris_core::workspaces::WorkspaceFolderSpec>> {
    let meta = ferris_schema::get_doctype("Folder")?;
    let ctx = service_context(
        "Folder",
        Some(meta.as_ref()),
        "folders@ferris.local",
        "Folders",
    );
    let engine = DocumentEngine::new(pool.clone());
    let (rows, _) = engine
        .list(
            &ctx,
            &ListQuery {
                limit: None,
                ..ListQuery::default()
            },
        )
        .await
        .ok()?;
    let mut folders = Vec::new();
    for row in rows {
        let Some(name) = row
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let label = row
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(name);
        folders.push(ferris_core::workspaces::WorkspaceFolderSpec {
            name: name.to_string(),
            label: label.to_string(),
            icon: row
                .get("icon")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|icon| !icon.is_empty())
                .map(str::to_string),
        });
    }
    Some(folders)
}

/// Project one stored row into [`StoredWorkspace`].
fn page_of(doc: &Value) -> Option<StoredWorkspace> {
    Some(StoredWorkspace {
        spec: spec_of(doc)?,
        flags: flags_of(doc),
        blocks: blocks_of(doc),
        default_links: default_link_rows(doc),
    })
}

/// Rebuild one [`WorkspaceSpec`] from a stored row.
///
/// The columns are authoritative: a form save rewrites them, and
/// [`prepare_write`] rewrites `content` from them in the same write, so the feed
/// and the form cannot disagree. `content` is read only for the two things the
/// Frappe columns cannot express — the desk grid folder and a URL shortcut's
/// "open in a new tab" — which the seed writes there on purpose.
fn spec_of(doc: &Value) -> Option<WorkspaceSpec> {
    let name = doc.get("name").and_then(Value::as_str)?.to_string();
    let mut spec = spec_from_columns(doc, &name);
    if let Some(stored) = stored_spec(doc) {
        if spec.folder.is_none() {
            spec.folder = stored.folder;
        }
        for item in &mut spec.items {
            let Some(href) = item.href.as_deref() else {
                continue;
            };
            if let Some(old) = stored
                .items
                .iter()
                .find(|old| old.href.as_deref() == Some(href) && old.label == item.label)
            {
                item.open_in_new_tab = old.open_in_new_tab;
            }
        }
        spec.items = reorder_like(&spec.items, &stored.items);
    }
    Some(spec)
}

/// Restore the declaration order of `items` from `reference`.
///
/// The columns store one flat `links` list, but a group's members and its
/// siblings still need the declared order; the stored `content` is the only
/// place that full order survives, so it is used as the ordering key while the
/// columns remain the data. Items the reference does not
/// know (a link the operator just added) keep their column order and follow the
/// matched ones.
fn reorder_like(
    items: &[WorkspaceItemSpec],
    reference: &[WorkspaceItemSpec],
) -> Vec<WorkspaceItemSpec> {
    let mut used = vec![false; items.len()];
    let mut ordered = Vec::with_capacity(items.len());
    for wanted in reference {
        let Some(index) = items
            .iter()
            .enumerate()
            .position(|(index, item)| !used[index] && same_item(item, wanted))
        else {
            continue;
        };
        used[index] = true;
        let mut item = items[index].clone();
        if !item.children.is_empty() {
            item.children = reorder_like(&item.children, &wanted.children);
        }
        ordered.push(item);
    }
    for (index, item) in items.iter().enumerate() {
        if !used[index] {
            ordered.push(item.clone());
        }
    }
    ordered
}

/// Whether two items are the same declaration: a group by label, a URL by
/// target, a doctype link by doctype, a route by route.
fn same_item(left: &WorkspaceItemSpec, right: &WorkspaceItemSpec) -> bool {
    match (
        left.children.is_empty(),
        right.children.is_empty(),
        left.href.as_deref(),
        right.href.as_deref(),
    ) {
        (false, false, _, _) => left.label == right.label,
        (true, true, Some(left), Some(right)) => left == right,
        (true, true, None, None) => match (&left.doctype, &right.doctype) {
            (Some(left), Some(right)) => left == right,
            (None, None) => left.route == right.route,
            _ => false,
        },
        _ => false,
    }
}

/// The spec last stored in `content`, when it is readable.
fn stored_spec(doc: &Value) -> Option<WorkspaceSpec> {
    let raw = doc.get("content").and_then(Value::as_str)?.trim();
    if raw.is_empty() || raw == "[]" {
        return None;
    }
    match serde_json::from_str::<WorkspaceSpec>(raw) {
        Ok(spec) => Some(spec),
        Err(_) => {
            let name = doc.get("name").and_then(Value::as_str).unwrap_or("");
            tracing::warn!(workspace = %name, "stored `content` is not a valid workspace spec");
            None
        }
    }
}

/// The column projection of a `Workspace` row, plus its child rows.
///
/// `label` wins over `title`: it is the unique field the workspace is named
/// after, so a form that edits it must be the one the feed reflects. `title`
/// remains the fallback for rows that only set the display column.
fn spec_from_columns(doc: &Value, name: &str) -> WorkspaceSpec {
    let label = doc
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| doc.get("title").and_then(Value::as_str))
        .unwrap_or(name)
        .to_string();
    let module = doc
        .get("module")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let icon = doc
        .get("icon")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let dashboard = doc
        .get("dashboard")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let folder = doc
        .get("folder")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    WorkspaceSpec {
        name: name.to_string(),
        label,
        module,
        icon,
        folder,
        dashboard,
        items: items_from_child_rows(doc),
    }
}

/// The access-control columns of a row.
fn flags_of(doc: &Value) -> WorkspaceFlags {
    WorkspaceFlags {
        standard: flag(doc, "standard"),
        public: flag(doc, "public"),
        for_user: string(doc, "for_user"),
        sequence_id: doc.get("sequence_id").and_then(Value::as_i64).unwrap_or(0),
        hidden: flag(doc, "is_hidden"),
        parent_page: string(doc, "parent_page"),
        kind: string(doc, "type").unwrap_or_else(|| "Workspace".to_string()),
        owner: string(doc, "owner").unwrap_or_default(),
        roles: role_rows(doc),
        module: string(doc, "module").unwrap_or_default(),
    }
}

/// Every child table of a row, projected into [`WorkspaceBlocks`].
fn blocks_of(doc: &Value) -> WorkspaceBlocks {
    WorkspaceBlocks {
        links: block_rows(doc, "links"),
    }
}

/// One child table as blocks, in `idx` order.
fn block_rows(doc: &Value, field: &str) -> Vec<WorkspaceBlock> {
    let mut rows: Vec<WorkspaceBlock> = doc
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(block_of)
        .collect();
    // The engine returns the child rows in stored order, which is already
    // `idx`; sorting is a cheap guard against a hand-written row.
    rows.sort_by_key(|row| row.idx);
    rows
}

/// One child row as a block.
fn block_of(row: &Value) -> WorkspaceBlock {
    WorkspaceBlock {
        idx: row.get("idx").and_then(Value::as_i64).unwrap_or(0),
        kind: string(row, "type").unwrap_or_default(),
        label: string(row, "label").unwrap_or_default(),
        icon: string(row, "icon"),
        link_type: string(row, "link_type"),
        link_to: string(row, "link_to"),
        url: string(row, "url"),
        filters: string(row, "filters"),
        description: string(row, "description"),
        hidden: flag(row, "hidden"),
    }
}

/// The `Workspace Default Link` rows of a page, in table order.
fn default_link_rows(doc: &Value) -> Vec<WorkspaceDefaultLink> {
    doc.get("default_links")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let link = string(row, "link")?;
            Some(WorkspaceDefaultLink {
                role: string(row, "role").unwrap_or_default(),
                link,
            })
        })
        .collect()
}

/// The roles of one `Workspace Link` row.
///
/// `Table MultiSelect` stores the names as a comma-separated string; a
/// hand-written row may carry the list directly, so both shapes are accepted.
fn link_roles(row: &Value) -> Vec<String> {
    match row.get("roles") {
        Some(Value::String(raw)) => raw
            .split(',')
            .map(str::trim)
            .filter(|role| !role.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(|value| match value {
                Value::String(role) => Some(role.trim().to_string()),
                Value::Object(_) => string(value, "role").or_else(|| string(value, "name")),
                _ => None,
            })
            .filter(|role| !role.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// The `role` column of the `roles` (`Has Role`) child rows.
fn role_rows(doc: &Value) -> Vec<String> {
    doc.get("roles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            string(row, "role")
                .or_else(|| string(row, "name"))
                .filter(|role| !role.is_empty())
        })
        .collect()
}

/// A non-empty string column, as an owned value.
fn string(doc: &Value, key: &str) -> Option<String> {
    doc.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// A check column, tolerating the `"1"`/`"0"` a hand-written row may carry.
fn flag(doc: &Value, key: &str) -> bool {
    match doc.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_i64().is_some_and(|value| value != 0),
        Some(Value::String(value)) => {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        }
        _ => false,
    }
}

/// Rebuild sidebar items from the `links` child rows.
///
/// `Card Break` rows open a group and the `Link` rows that follow join it, which
/// is how the seed wrote them back out. URL items are stored as `Link` rows with
/// `link_type = URL` and a `url` column.
fn items_from_child_rows(doc: &Value) -> Vec<WorkspaceItemSpec> {
    let mut items: Vec<WorkspaceItemSpec> = Vec::new();
    let mut group: Option<usize> = None;

    for row in doc
        .get("links")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let label = row
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let icon = row
            .get("icon")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let filters = row
            .get("filters")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let roles = link_roles(row);

        if row.get("type").and_then(Value::as_str) == Some("Card Break") {
            items.push(WorkspaceItemSpec {
                label,
                icon,
                filters,
                roles,
                ..Default::default()
            });
            group = Some(items.len() - 1);
            continue;
        }

        let link_type = row.get("link_type").and_then(Value::as_str);
        let target = row
            .get("link_to")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let item = if link_type == Some("URL") {
            let url = row
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            WorkspaceItemSpec {
                label,
                icon,
                href: if url.is_empty() { None } else { Some(url) },
                filters,
                roles,
                ..Default::default()
            }
        } else {
            match link_type {
                Some("DocType") => WorkspaceItemSpec {
                    label,
                    icon,
                    doctype: Some(target),
                    filters,
                    roles,
                    ..Default::default()
                },
                _ => WorkspaceItemSpec {
                    label,
                    icon,
                    route: if target.is_empty() {
                        None
                    } else {
                        Some(target)
                    },
                    filters,
                    roles,
                    ..Default::default()
                },
            }
        };
        match group {
            Some(index) => items[index].children.push(item),
            None => items.push(item),
        }
    }

    items
}

/// Rewrite a `Workspace` write's `content` from the columns it is storing.
///
/// Called by [`crate::store::DocStore`] before the engine writes, so a form save
/// and a `/api/workspace/{name}` save produce one version, and the `content`
/// column the feed reads always matches the columns the form edits. Without this
/// the old `content` won every time and `/api/modules` never saw a link the
/// operator added.
///
/// The one fact the columns cannot express is carried over from the stored
/// `content`: the desk grid folder. Everything else — label, module, icon,
/// links and the dashboard id — comes from the merged document the engine is
/// about to write.
///
/// # Errors
///
/// Returns the engine error when the existing row cannot be read, and a
/// serialization error when the spec cannot be encoded.
pub async fn prepare_write(pool: &Db, name: &str, data: &mut Value) -> Result<()> {
    if !matches!(data, Value::Object(_)) {
        return Ok(());
    }
    let meta = ferris_schema::get_doctype(WORKSPACE);
    let ctx = context(meta.as_deref());
    let engine = DocumentEngine::new(pool.clone());
    // A create the engine will name itself has no name yet: there is nothing to
    // read, and asking for the empty name would turn a valid create into a
    // validation error. The name lands in `content` on the read-back.
    let existing = if name.is_empty() {
        None
    } else {
        match engine.get(&ctx, name).await {
            Ok(document) => Some(document),
            Err(Error::Document(ferris_core::DocumentError::NotFound { .. })) => None,
            Err(error) => return Err(error),
        }
    };

    // Merge the incoming body over the stored row: the engine merges too, and
    // the spec must describe the document that will exist after the write, not
    // only the handful of fields a partial save carried.
    let merged = {
        let mut merged = existing.unwrap_or(Value::Object(ferris_core::Map::new()));
        if let Value::Object(target) = &mut merged
            && let Some(incoming) = data.as_object()
        {
            for (key, value) in incoming {
                target.insert(key.clone(), value.clone());
            }
        }
        merged
    };

    let mut spec = spec_from_columns(&merged, name);
    if let Some(stored) = stored_spec(&merged) {
        if spec.folder.is_none() {
            spec.folder = stored.folder;
        }
        for item in &mut spec.items {
            let Some(href) = item.href.as_deref() else {
                continue;
            };
            if let Some(old) = stored
                .items
                .iter()
                .find(|old| old.href.as_deref() == Some(href) && old.label == item.label)
            {
                item.open_in_new_tab = old.open_in_new_tab;
            }
        }
        spec.items = reorder_like(&spec.items, &stored.items);
    }
    let json = serde_json::to_value(&spec)
        .map_err(|e| Error::Serialization(SerializationError::Json(e)))?;
    let content = serde_json::to_string(&json)
        .map_err(|e| Error::Serialization(SerializationError::Json(e)))?;
    data.set("content".to_string(), Value::from(content));
    Ok(())
}

/// Refuse to delete a standard workspace through the generic resource route.
///
/// A standard workspace is re-seeded on boot and is the page an app declared;
/// deleting it would make it disappear until the next restart, and the reset
/// endpoint exists precisely so an operator can undo an edit without removing
/// the row. Non-standard rows are left to the engine, which enforces `Delete`.
///
/// # Errors
///
/// Returns a validation error for a `standard` row, and the engine error when
/// the row cannot be read.
pub async fn ensure_deletable(pool: &Db, name: &str) -> Result<()> {
    let meta = ferris_schema::get_doctype(WORKSPACE);
    let engine = DocumentEngine::new(pool.clone());
    let document = match engine.get(&context(meta.as_deref()), name).await {
        Ok(document) => document,
        // Let the engine's delete answer "not found" (or the storage error).
        Err(Error::Document(ferris_core::DocumentError::NotFound { .. })) => return Ok(()),
        Err(error) => return Err(error),
    };
    if flag(&document, "standard") {
        return Err(Error::Validation(ferris_core::ValidationError::Invalid(
            format!(
                "workspace `{name}` is standard and cannot be deleted; \
                 POST /api/workspace/{name}/reset restores its declaration"
            ),
        )));
    }
    Ok(())
}

/// Reapply the declaration of a standard workspace without deleting the row.
///
/// The row keeps its identity and gets the seeded body back: label, module,
/// icon, `links`, `shortcuts`, flags and `content`. The seed stamp is updated to
/// the fingerprint just written, so the next boot reads the reset row as
/// "matches the declaration" and does not treat it as an operator edit to
/// preserve.
///
/// # Errors
///
/// Returns a validation error when `name` is not a declaration this process
/// registered, and the engine or serialization error when the row cannot be
/// written.
pub async fn reset_workspace(pool: &Db, name: &str) -> Result<()> {
    let specs = ferris_core::workspaces::registered_workspaces();
    let Some((sequence, spec)) = specs.iter().enumerate().find(|(_, spec)| spec.name == name)
    else {
        return Err(Error::Validation(ferris_core::ValidationError::Invalid(
            format!("workspace `{name}` has no standard declaration to reset"),
        )));
    };

    let body = body(spec, sequence)?;
    let desired = row_fingerprint(&body).unwrap_or_default();
    let meta = ferris_schema::get_doctype(WORKSPACE);
    let ctx = context(meta.as_deref());
    let engine = DocumentEngine::new(pool.clone());
    match engine.get(&ctx, name).await {
        Ok(_) => {
            engine.update(&ctx, name, body).await?;
        }
        Err(Error::Document(ferris_core::DocumentError::NotFound { .. })) => {
            engine.create(&ctx, body).await?;
        }
        Err(error) => return Err(error),
    }
    // Ensure the bookkeeping table exists before writing the stamp: a reset on
    // an install whose seed has not run yet must leave the next boot agreeing
    // with the row.
    seed_stamps(pool).await?;
    save_stamp(pool, name, &desired).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferris_core::workspaces::{WorkspaceItemSpec, WorkspaceSpec};

    /// The production catalog registers these at boot; the store reads the
    /// columns the metadata declares, so a DB-less test must register the same
    /// shape before it can assert on a projected page.
    fn register_workspace_metas() {
        ferris_schema::register_doctype(ferris_schema::doctypes::workspace_meta());
        ferris_schema::register_doctype(ferris_schema::doctypes::workspace_link_meta());
        ferris_schema::register_doctype(ferris_schema::doctypes::workspace_default_link_meta());
        let mut roles = ferris_schema::DoctypeMeta::new("Has Role", "Build").child_table();
        roles.fields.push(ferris_schema::FieldMeta {
            fieldname: "role".into(),
            fieldtype: "Link".into(),
            options: Some("Role".into()),
            ..Default::default()
        });
        ferris_schema::register_doctype(roles);
    }

    /// `Workspace.roles` (the `Has Role` child table) narrows a page that would
    /// otherwise be public. It is a filter over the viewer's `User.roles`, never
    /// a grant: a role row cannot give an account a role it does not hold.
    #[test]
    fn workspace_roles_admit_only_holders() {
        let flags = WorkspaceFlags {
            public: true,
            standard: true,
            roles: vec!["Desk User".into()],
            ..WorkspaceFlags::default()
        };
        let mut holder = ferris_auth::User::system_user("ana@local".into(), "Ana".into());
        holder.roles = vec!["Desk User".into()];
        assert!(visible_to(&flags, Some(&holder)));

        let mut outsider = ferris_auth::User::system_user("bo@local".into(), "Bo".into());
        outsider.roles = vec!["Website User".into()];
        assert!(!visible_to(&flags, Some(&outsider)));

        outsider.roles.push("System Manager".into());
        assert!(
            visible_to(&flags, Some(&outsider)),
            "an administrator sees every page"
        );
    }

    /// A link restricted to roles is removed for a viewer who does not hold one
    /// of them; a group left without visible children disappears with it, and an
    /// administrator keeps the full tree.
    #[test]
    fn link_roles_hide_links_per_viewer() {
        let spec = WorkspaceSpec {
            name: "ops".into(),
            label: "Ops".into(),
            module: "Ops".into(),
            items: vec![
                WorkspaceItemSpec {
                    label: "Open".into(),
                    route: Some("/desk/open".into()),
                    ..WorkspaceItemSpec::default()
                },
                WorkspaceItemSpec {
                    label: "Admin".into(),
                    route: Some("/desk/admin".into()),
                    roles: vec!["System Manager".into()],
                    ..WorkspaceItemSpec::default()
                },
                WorkspaceItemSpec {
                    label: "Group".into(),
                    children: vec![WorkspaceItemSpec {
                        label: "Operations".into(),
                        route: Some("/desk/operations".into()),
                        roles: vec!["Operations".into()],
                        ..WorkspaceItemSpec::default()
                    }],
                    ..WorkspaceItemSpec::default()
                },
            ],
            ..WorkspaceSpec::default()
        };
        let page = StoredWorkspace::declared(&spec, 0);

        let mut worker = ferris_auth::User::system_user("ana@local".into(), "Ana".into());
        worker.roles = vec!["Operations".into()];
        let visible = items_for_viewer(&page, Some(&worker));
        assert_eq!(
            visible
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Open", "Group"]
        );
        assert_eq!(visible[1].children[0].label, "Operations");

        let mut outsider = ferris_auth::User::system_user("bo@local".into(), "Bo".into());
        outsider.roles = vec!["Website User".into()];
        let visible = items_for_viewer(&page, Some(&outsider));
        assert_eq!(
            visible
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Open"],
            "the group disappears when every child is filtered out"
        );

        outsider.roles.push("System Manager".into());
        assert_eq!(
            items_for_viewer(&page, Some(&outsider)).len(),
            3,
            "an administrator sees every link"
        );
    }

    /// The entry link is chosen by role, in table order, with the role-less row
    /// as the fallback. The framework context (no viewer) has no default.
    #[test]
    fn default_link_resolves_by_role_then_fallback() {
        let spec = WorkspaceSpec {
            name: "ops".into(),
            label: "Ops".into(),
            module: "Ops".into(),
            ..WorkspaceSpec::default()
        };
        let mut page = StoredWorkspace::declared(&spec, 0);
        page.default_links = vec![
            WorkspaceDefaultLink {
                role: "Operations".into(),
                link: "/desk/operations".into(),
            },
            WorkspaceDefaultLink {
                role: String::new(),
                link: "dashboard".into(),
            },
        ];

        let mut worker = ferris_auth::User::system_user("ana@local".into(), "Ana".into());
        worker.roles = vec!["Operations".into()];
        assert_eq!(
            default_link_for(&page, Some(&worker)).as_deref(),
            Some("/desk/operations")
        );

        let mut other = ferris_auth::User::system_user("bo@local".into(), "Bo".into());
        other.roles = vec!["Website User".into()];
        assert_eq!(
            default_link_for(&page, Some(&other)).as_deref(),
            Some("dashboard")
        );

        assert_eq!(default_link_for(&page, None), None);
        page.default_links.clear();
        assert_eq!(default_link_for(&page, Some(&worker)), None);
    }

    /// C7: `User.allow_modules` hides a workspace whose module is outside the
    /// whitelist, while an empty list keeps every module visible and an
    /// administrator is never narrowed.
    #[test]
    fn allow_modules_is_a_visibility_whitelist() {
        let flags = WorkspaceFlags {
            public: true,
            module: "Sales".into(),
            ..WorkspaceFlags::default()
        };
        let mut user = ferris_auth::User::system_user("ana@local".into(), "Ana".into());
        user.roles = vec!["Desk User".into()];
        assert!(visible_to(&flags, Some(&user)), "empty list means all");

        user.metadata.insert(
            "allow_modules".into(),
            Value::Array(vec![Value::from("Accounts"), Value::from("HR")]),
        );
        assert!(!visible_to(&flags, Some(&user)));

        user.metadata.insert(
            "allow_modules".into(),
            Value::Array(vec![Value::from("Sales")]),
        );
        assert!(visible_to(&flags, Some(&user)));

        user.metadata.insert(
            "allow_modules".into(),
            Value::Array(vec![Value::from("HR")]),
        );
        user.roles.push("System Manager".into());
        assert!(
            visible_to(&flags, Some(&user)),
            "an administrator keeps the framework-wide view"
        );
    }

    fn sample() -> WorkspaceSpec {
        WorkspaceSpec {
            name: "seed-probe".into(),
            label: "Seed Probe".into(),
            module: "Probe".into(),
            icon: Some("Boxes".into()),
            folder: Some("probe-folder".into()),
            dashboard: None,
            items: vec![
                WorkspaceItemSpec::doctype_titled("ToDo", "Tasks").icon("SquareCheck"),
                WorkspaceItemSpec::url("https://wiki.example.test")
                    .label("Docs")
                    .new_tab(),
                WorkspaceItemSpec::group("More", vec![WorkspaceItemSpec::route("/dashboard")]),
            ],
        }
    }

    #[tokio::test]
    async fn a_seeded_workspace_round_trips_through_content() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();

        let report = seed_specs(&db, &[sample()]).await;
        assert!(report.warnings.is_empty(), "{report:?}");
        assert!(report.seeded.iter().any(|n| n == "seed-probe"));

        let loaded = load_workspaces(&db).await.unwrap();
        let spec = loaded
            .iter()
            .find(|w| w.name == "seed-probe")
            .expect("the seeded workspace reads back");
        // `content` is lossless, including the grid folder and nested groups.
        assert_eq!(spec.folder.as_deref(), Some("probe-folder"));
        assert_eq!(spec.label, "Seed Probe");
        assert_eq!(spec.items.len(), 3);
        assert_eq!(spec.items[0].doctype.as_deref(), Some("ToDo"));
        assert_eq!(
            spec.items[1].href.as_deref(),
            Some("https://wiki.example.test")
        );
        assert_eq!(spec.items[2].kind(), WorkspaceItemKind::Group);
        assert_eq!(
            spec.items[2].children[0].route.as_deref(),
            Some("/dashboard")
        );
    }

    #[tokio::test]
    async fn load_workspaces_keeps_the_declaration_order() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();

        // Deliberately out of alphabetical order: the seed stamps `sequence_id`
        // so the desk reads them back in declaration order, not sorted by name.
        let mut first = sample();
        first.name = "zzz-first".into();
        // `Workspace.label` is unique; the two fixtures need distinct labels.
        first.label = "ZZZ First".into();
        let mut second = sample();
        second.name = "aaa-second".into();
        second.label = "AAA Second".into();
        let report = seed_specs(&db, &[first, second]).await;
        assert!(report.warnings.is_empty(), "{report:?}");

        let loaded = load_workspaces(&db).await.unwrap();
        let names: Vec<&str> = loaded.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["zzz-first", "aaa-second"]);
    }

    #[tokio::test]
    async fn seeding_is_idempotent() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();

        let first = seed_specs(&db, &[sample()]).await;
        let second = seed_specs(&db, &[sample()]).await;
        assert!(first.warnings.is_empty() && second.warnings.is_empty());
        assert_eq!(
            first.seeded.iter().filter(|n| *n == "seed-probe").count(),
            1
        );
        assert_eq!(
            second.seeded.iter().filter(|n| *n == "seed-probe").count(),
            1
        );
    }

    /// LOGIC-02: a boot refreshes a row the seed owns, but never an operator's
    /// edit. The fingerprint of the last seed is what distinguishes them.
    #[tokio::test]
    async fn a_boot_does_not_revert_an_operator_edit() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        let first = seed_specs(&db, &[sample()]).await;
        assert!(first.warnings.is_empty(), "{first:?}");

        let meta = ferris_schema::get_doctype(WORKSPACE);
        let ctx = context(meta.as_deref());
        let mut edited = sample();
        edited.label = "Operator Label".into();
        DocumentEngine::new(db.clone())
            .update(&ctx, "seed-probe", body(&edited, 0).unwrap())
            .await
            .unwrap();

        let second = seed_specs(&db, &[sample()]).await;
        assert!(second.warnings.is_empty(), "{second:?}");
        let loaded = load_workspaces(&db).await.unwrap();
        let spec = loaded
            .iter()
            .find(|w| w.name == "seed-probe")
            .expect("the edited row survives the boot");
        assert_eq!(
            spec.label, "Operator Label",
            "a boot must not revert an operator's workspace edit"
        );
    }

    /// LOGIC-03: more rows than the engine's default page must all load.
    #[tokio::test]
    async fn load_workspaces_reads_every_row_not_only_the_first_page() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        let specs: Vec<WorkspaceSpec> = (0..25)
            .map(|index| {
                let mut spec = sample();
                spec.name = format!("page-probe-{index:02}");
                spec.label = format!("Page Probe {index:02}");
                spec
            })
            .collect();
        let report = seed_specs(&db, &specs).await;
        assert!(report.warnings.is_empty(), "{report:?}");

        let loaded = load_workspaces(&db).await.unwrap();
        assert_eq!(loaded.len(), specs.len());
    }

    /// A single-page read asks SQL for the one `name` instead of loading every
    /// workspace and searching in Rust. The page is still found when it sorts
    /// past the engine's default page size.
    #[tokio::test]
    async fn a_named_page_read_filters_by_name() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        let specs: Vec<WorkspaceSpec> = (0..25)
            .map(|index| {
                let mut spec = sample();
                spec.name = format!("named-probe-{index:02}");
                spec.label = format!("Named Probe {index:02}");
                spec
            })
            .collect();
        let report = seed_specs(&db, &specs).await;
        assert!(report.warnings.is_empty(), "{report:?}");

        let pages = load_pages_named(&db, Some("named-probe-24")).await.unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].spec.name, "named-probe-24");

        let page = load_page(&db, "named-probe-24", None).await.unwrap();
        assert_eq!(
            page.expect("the named page is readable").spec.name,
            "named-probe-24"
        );
        assert!(
            load_page(&db, "named-probe-missing", None)
                .await
                .unwrap()
                .is_none(),
            "a missing name is None, not the first page"
        );
    }

    #[tokio::test]
    async fn a_row_without_content_is_rebuilt_from_its_columns() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        let meta = ferris_schema::get_doctype(WORKSPACE);
        let engine = DocumentEngine::new(db.clone());
        let ctx = context(meta.as_deref());
        let body = Value::from_json(serde_json::json!({
            "name": "hand-written",
            "label": "Hand Written",
            // `Workspace.title` is required by the current meta; a body that
            // omitted it only ever passed while the registry had not been
            // populated yet.
            "title": "Hand Written",
            // `Workspace.type` is required by the current meta; the historical
            // widget row is a Workspace, not a link tile.
            "type": "Workspace",
            "module": "Probe",
            "icon": "FileText",
            "content": "",
            "links": [
                {"idx": 1, "type": "Link", "label": "Tasks", "icon": "SquareCheck",
                 "link_type": "DocType", "link_to": "ToDo"},
                {"idx": 2, "type": "Link", "label": "Docs", "icon": "",
                 "link_type": "URL", "url": "https://wiki.example.test"},
                {"idx": 3, "type": "Card Break", "label": "More", "icon": ""},
                {"idx": 4, "type": "Link", "label": "Dashboard", "link_type": "Page",
                 "link_to": "/dashboard"},
            ],
        }));
        engine.create(&ctx, body).await.unwrap();

        let loaded = load_workspaces(&db).await.unwrap();
        let spec = loaded
            .iter()
            .find(|w| w.name == "hand-written")
            .expect("rebuilt from columns");
        assert_eq!(spec.label, "Hand Written");
        assert_eq!(spec.items.len(), 3);
        assert_eq!(spec.items[0].doctype.as_deref(), Some("ToDo"));
        assert_eq!(
            spec.items[1].href.as_deref(),
            Some("https://wiki.example.test")
        );
        assert_eq!(spec.items[2].kind(), WorkspaceItemKind::Group);
        assert_eq!(
            spec.items[2].children[0].route.as_deref(),
            Some("/dashboard")
        );
    }

    /// The links and flags are projected: the page endpoints answer from this
    /// one shape.
    #[tokio::test]
    async fn a_stored_page_projects_its_flags_and_every_block_table() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        let engine = DocumentEngine::new(db.clone());
        let meta = ferris_schema::get_doctype(WORKSPACE);
        let ctx = context(meta.as_deref());
        // The parent page is a real `Link` to another `Workspace`, so the test
        // has to create the parent it references (the strict link check is part
        // of the write path now).
        engine
            .create_owned_by(
                &ctx,
                "ada@example.com",
                Value::from_json(serde_json::json!({
                    "name": "probe-root",
                    "label": "Probe Root",
                    "title": "Probe Root",
                    "module": "Probe",
                    "type": "Workspace",
                    "standard": true,
                })),
            )
            .await
            .unwrap();
        let body = Value::from_json(serde_json::json!({
            "name": "page-probe",
            "label": "Page Probe",
            "title": "Page Probe",
            "module": "Probe",
            "type": "Workspace",
            "standard": true,
            "public": false,
            "for_user": "ada@example.com",
            "is_hidden": true,
            "sequence_id": 7,
            "parent_page": "probe-root",
            "links": [
                {"idx": 1, "type": "Card Break", "label": "Management"},
                {"idx": 2, "type": "Link", "label": "Tasks", "link_type": "DocType",
                 "link_to": "ToDo", "hidden": true},
                {"idx": 3, "type": "Link", "label": "Wiki", "link_type": "URL",
                 "url": "https://wiki.example.test", "filters": "{}"},
            ],
            "roles": [{"idx": 1, "role": "Desk User"}],
        }));
        engine
            .create_owned_by(&ctx, "ada@example.com", body)
            .await
            .unwrap();

        let pages = load_pages(&db).await.unwrap();
        let page = pages
            .iter()
            .find(|page| page.spec.name == "page-probe")
            .expect("the page projects");
        assert!(page.flags.standard);
        assert!(!page.flags.public);
        assert_eq!(page.flags.for_user.as_deref(), Some("ada@example.com"));
        assert!(page.flags.hidden);
        assert_eq!(page.flags.sequence_id, 7);
        assert_eq!(page.flags.parent_page.as_deref(), Some("probe-root"));
        assert_eq!(page.flags.owner, "ada@example.com");
        assert_eq!(page.flags.roles, vec!["Desk User".to_string()]);

        assert_eq!(page.blocks.links.len(), 3);
        assert!(page.blocks.links[1].hidden);
        assert_eq!(
            page.blocks.links[2].url.as_deref(),
            Some("https://wiki.example.test")
        );
        assert_eq!(page.blocks.links[2].filters.as_deref(), Some("{}"));
    }

    /// Visibility is decided before anything is serialized: a private page is
    /// not shipped to another user, `for_user` narrows a public page, and a
    /// hidden page is simply left out of the feed while staying addressable.
    #[tokio::test]
    async fn the_feed_filters_by_viewer_and_the_list_keeps_hidden_pages() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        let engine = DocumentEngine::new(db.clone());
        let meta = ferris_schema::get_doctype(WORKSPACE);
        let ctx = context(meta.as_deref());
        for (name, public, hidden, owner) in [
            ("private-probe", false, false, "ada@example.com"),
            ("shared-hidden", true, true, "ada@example.com"),
        ] {
            let body = Value::from_json(serde_json::json!({
                "name": name,
                "label": name,
                "title": name,
                "module": "Probe",
                "type": "Workspace",
                "public": public,
                "is_hidden": hidden,
            }));
            engine.create_owned_by(&ctx, owner, body).await.unwrap();
        }

        let ada = ferris_auth::User {
            id: "ada@example.com".into(),
            roles: vec!["Desk User".into()],
            ..Default::default()
        };
        let grace = ferris_auth::User {
            id: "grace@example.com".into(),
            roles: vec!["Desk User".into()],
            ..Default::default()
        };
        let admin = ferris_auth::User {
            id: "root@example.com".into(),
            roles: vec!["System Manager".into()],
            ..Default::default()
        };

        let names = |pages: Vec<StoredWorkspace>| -> Vec<String> {
            pages.into_iter().map(|page| page.spec.name).collect()
        };
        assert_eq!(
            names(load_pages_for(&db, Some(&ada), false).await.unwrap()),
            vec!["private-probe"],
            "the feed leaves the hidden page out"
        );
        assert_eq!(
            names(load_pages_for(&db, Some(&ada), true).await.unwrap()),
            vec!["private-probe", "shared-hidden"],
            "the management list keeps it"
        );
        assert_eq!(
            names(load_pages_for(&db, Some(&grace), true).await.unwrap()),
            vec!["shared-hidden"],
            "another user never sees the private page"
        );
        assert_eq!(
            names(load_pages_for(&db, Some(&admin), true).await.unwrap()),
            vec!["private-probe", "shared-hidden"],
            "an administrator sees every page"
        );
        assert!(
            load_page(&db, "private-probe", Some(&grace))
                .await
                .unwrap()
                .is_none(),
            "a direct name does not disclose it either"
        );
    }

    /// A form save rewrites `content` from the columns, so the link the
    /// operator added is what `/api/modules` reads next; before this the stale
    /// `content` won and the sidebar never changed.
    #[tokio::test]
    async fn a_write_regenerates_content_and_reaches_the_feed() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        let report = seed_specs(&db, &[sample()]).await;
        assert!(report.warnings.is_empty(), "{report:?}");
        let meta = ferris_schema::get_doctype(WORKSPACE);
        let ctx = context(meta.as_deref());

        let mut body = Value::from_json(serde_json::json!({
            "label": "Seed Probe",
            "links": [
                {"idx": 1, "type": "Link", "label": "Reports", "link_type": "DocType",
                 "link_to": "ToDo"},
            ],
        }));
        prepare_write(&db, "seed-probe", &mut body).await.unwrap();
        let content = body.get("content").and_then(Value::as_str).unwrap();
        assert!(content.contains("Reports"), "{content}");

        DocumentEngine::new(db.clone())
            .update(&ctx, "seed-probe", body)
            .await
            .unwrap();
        let spec = load_workspaces(&db)
            .await
            .unwrap()
            .into_iter()
            .find(|spec| spec.name == "seed-probe")
            .expect("reads back");
        assert_eq!(spec.items.len(), 1);
        assert_eq!(spec.items[0].label, "Reports");
        assert_eq!(spec.items[0].doctype.as_deref(), Some("ToDo"));
        // The grid folder the columns cannot carry survives the edit.
        assert_eq!(spec.folder.as_deref(), Some("probe-folder"));
    }

    /// A standard page cannot be deleted; reset restores its declaration in
    /// place and leaves the row (and its name) intact.
    #[tokio::test]
    async fn reset_restores_a_standard_page_and_delete_refuses_it() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        ferris_core::workspaces::register_app_workspaces(
            "workspace-store-reset",
            vec![],
            vec![sample()],
        );
        let report = seed_specs(&db, &[sample()]).await;
        assert!(report.warnings.is_empty(), "{report:?}");

        let error = ensure_deletable(&db, "seed-probe").await;
        assert!(error.is_err(), "a standard page must not be deletable");

        let meta = ferris_schema::get_doctype(WORKSPACE);
        let ctx = context(meta.as_deref());
        let mut edited = sample();
        edited.label = "Operator Label".into();
        DocumentEngine::new(db.clone())
            .update(&ctx, "seed-probe", body(&edited, 0).unwrap())
            .await
            .unwrap();
        assert_eq!(
            load_workspaces(&db)
                .await
                .unwrap()
                .into_iter()
                .find(|spec| spec.name == "seed-probe")
                .unwrap()
                .label,
            "Operator Label"
        );

        reset_workspace(&db, "seed-probe").await.unwrap();
        let reset = load_workspaces(&db)
            .await
            .unwrap()
            .into_iter()
            .find(|spec| spec.name == "seed-probe")
            .expect("the row survives the reset");
        assert_eq!(reset.label, "Seed Probe");
        assert_eq!(reset.items.len(), 3);

        assert!(
            reset_workspace(&db, "not-a-declaration").await.is_err(),
            "only a declared workspace has something to reset to"
        );
    }

    /// A viewer who sees no page must get an empty desk, not the registry
    /// fallback: the fallback exists for an empty table, and answering it after
    /// filtering would hand every signed-in user the private pages the filter
    /// just removed.
    #[tokio::test]
    async fn a_viewer_with_no_visible_page_does_not_get_the_registry_fallback() {
        register_workspace_metas();
        let db = ferris_db::memory_db().await.unwrap();
        ferris_core::workspaces::register_app_workspaces(
            "workspace-store-fallback",
            vec![],
            vec![WorkspaceSpec {
                name: "registry-fallback-probe".into(),
                label: "Registry Fallback Probe".into(),
                module: "fallback".into(),
                ..Default::default()
            }],
        );

        let engine = DocumentEngine::new(db.clone());
        let meta = ferris_schema::get_doctype(WORKSPACE);
        let ctx = context(meta.as_deref());
        engine
            .create_owned_by(
                &ctx,
                "owner@example.com",
                Value::from_json(serde_json::json!({
                    "name": "private-only",
                    "label": "Private Only",
                    "title": "Private Only",
                    "module": "fallback",
                    "type": "Workspace",
                    "for_user": "owner@example.com",
                })),
            )
            .await
            .unwrap();

        let grace = ferris_auth::User {
            id: "grace@example.com".into(),
            roles: vec!["Desk User".into()],
            ..Default::default()
        };
        let layout = crate::desk::load_layout_for(&db, None, Some(&grace)).await;
        assert!(
            layout
                .workspaces
                .iter()
                .all(|workspace| workspace.name != "registry-fallback-probe"),
            "a filtered-empty result must not fall back to the registry"
        );
        assert!(
            layout
                .workspaces
                .iter()
                .all(|workspace| workspace.name != "private-only"),
            "the private page stays private"
        );
    }
}

//! Bulk data entry points: import, export and mass update.
//!
//! Frappe ships these as `Data Import`, `Data Export` and `Bulk Update`, and the
//! Desk already lists the first two as `DocTypes` (`doctypes::data`). A form
//! without a runner is a facade: this module is the runner, built on the same
//! [`DocStore`] the resource routes use, so validation, lifecycle hooks, naming
//! and permissions are the engine's and there is no second write policy.
//!
//! Two rules shape the code: one bad row never sinks the batch (the caller gets
//! the failed rows by index), and every request is bounded — unbounded input is
//! an amplification factor, not an import. The routes are not behind a feature
//! flag: this is the generic store's own surface, like `/api/resource`.
// `ferris_core::Error` is the shared taxonomy; boxing it would make every caller
// match on a `Box` it never inspects.
#![allow(clippy::result_large_err)]

mod batch;
mod jobs;

pub use jobs::*;

pub use batch::{
    CHECKPOINT_TABLE, DataJobProgress, DataJobState, DataJobStore, EXPORT_JOB, ExportJobRequest,
    IMPORT_JOB, ImportJobRequest, JOB_PAGE, STAGE_TABLE, job_progress as job_status,
    run_export_job, run_export_job_pages, run_import_job, run_import_job_rows, set_job_state,
};

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use ferris_auth::User;
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::permissions::{Permission, Resource, check_permission, is_superuser};
use ferris_core::{AuthzError, Error, Result, ValidationError, Value};
use ferris_db::Db;
use ferris_document::{DocumentEngine, EngineContext};
use ferris_schema::DoctypeMeta;
use serde::{Deserialize, Serialize};

use crate::router::{ApiState, error_response};
use crate::store::{DocStore, effective_meta, validate_doctype, validate_name};
use crate::types::ListRequest;

/// Rows accepted by one `POST /api/data/import/{doctype}`.
pub const MAX_IMPORT_ROWS: usize = 1_000;

/// Rows a background import accepts in one staged request.
///
/// The synchronous cap exists because the batch runs inside the request; a job
/// stages the rows and returns, so it can take a larger upload while still
/// bounding the HTTP body. A bigger migration chunks across jobs.
pub const MAX_JOB_IMPORT_ROWS: usize = 100_000;

/// Documents accepted by one `POST /api/data/bulk-update/{doctype}`.
pub const MAX_BULK_NAMES: usize = 1_000;

/// Hard ceiling for one `GET /api/data/export/{doctype}`.
pub const MAX_EXPORT_ROWS: u32 = 10_000;

/// Default export size when the caller does not pass `limit`.
const DEFAULT_EXPORT_LIMIT: u32 = 1_000;

/// `DocStore::list` clamps one page to this many rows, so the export pages at
/// that size instead of asking for a limit the store silently reduces.
const EXPORT_PAGE: u32 = 1_000;

/// Field types that describe layout rather than data.
const LAYOUT_FIELDTYPES: &[&str] = &["Tab Break", "Section Break", "Column Break"];

/// Authorize one bulk data right on `doctype`.
///
/// The role policy alone is not enough: `doc_type_policy` drops `import` when
/// `allow_import` is off and `export` when `allow_export` is off, but the
/// stored engine can be older than the current declaration, so the handler
/// rechecks the capability it reads from `effective_meta`. A superuser keeps
/// the bypass every other engine decision grants them.
///
/// # Errors
///
/// Returns the engine's permission denial when the caller lacks the right, and
/// its metadata/storage error while resolving the `DocType`.
pub async fn authorize_data_action(
    pool: &Db,
    user: &User,
    doctype: &str,
    action: Permission,
) -> Result<()> {
    if !is_superuser(user) {
        let meta = effective_meta(pool, doctype).await?;
        let capability = match action {
            Permission::Import => meta.as_ref().is_some_and(|meta| meta.allow_import),
            Permission::Export => meta.as_ref().is_some_and(|meta| meta.allow_export),
            _ => true,
        };
        if !capability || !check_permission(user, &Resource::new(doctype, "*"), action) {
            return Err(Error::Authz(AuthzError::PermissionDenied {
                action: action.as_str().to_string(),
                resource: doctype.to_string(),
            }));
        }
        return Ok(());
    }
    Ok(())
}

/// How an import treats a row that carries a `name`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportMode {
    Insert,
    Upsert,
}

impl ImportMode {
    fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.unwrap_or("insert") {
            "insert" => Ok(Self::Insert),
            "upsert" => Ok(Self::Upsert),
            other => Err(ValidationError::InvalidValue {
                field: "mode".to_string(),
                message: format!("expected \"insert\" or \"upsert\", got {other:?}"),
            }
            .into()),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Upsert => "upsert",
        }
    }
}

/// Body of `POST /api/data/import/{doctype}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRequest {
    /// One JSON object per row, as `POST /api/resource` would take it.
    #[serde(default)]
    pub rows: Vec<Value>,
    /// `"insert"` (default) or `"upsert"`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Stage the rows and run the import as a background job.
    ///
    /// The synchronous path stays for a small batch; a job is the one to use
    /// for a file larger than [`MAX_IMPORT_ROWS`], because it reports progress,
    /// survives a restart and resumes from its checkpoint.
    #[serde(default)]
    pub as_job: bool,
}

/// A row that did not make it, addressed by its zero-based index in `rows`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowError {
    pub row: usize,
    pub error: String,
}

/// Outcome of one import run; the batch always finishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportReport {
    pub inserted: usize,
    pub updated: usize,
    pub errors: Vec<RowError>,
}

/// Run an import against `doctype` as the ambient caller.
///
/// A plain `insert` first tries the engine's batch `create_bulk`: the whole
/// request commits or rolls back in one transaction, with the physical shape
/// resolved once. If the batch fails for any reason it falls back to the
/// per-row loop below, which reports the failures by row index. That keeps the
/// "one bad row does not sink the batch" contract while making the common
/// all-valid import one transaction instead of N.
///
/// # Errors
///
/// Returns a validation error for a malformed doctype, an unknown mode or a
/// batch over [`MAX_IMPORT_ROWS`]. Row failures are not errors here: they land
/// in [`ImportReport::errors`].
pub async fn run_import(pool: &Db, doctype: &str, req: &ImportRequest) -> Result<ImportReport> {
    validate_doctype(doctype)?;
    if req.rows.len() > MAX_IMPORT_ROWS {
        return Err(ValidationError::Invalid(format!(
            "too many rows: {} (maximum {MAX_IMPORT_ROWS} per request)",
            req.rows.len()
        ))
        .into());
    }
    let mode = ImportMode::parse(req.mode.as_deref())?;

    if mode == ImportMode::Insert
        && !import_needs_per_row(doctype)
        && let Ok(report) = import_insert_bulk(pool, doctype, &req.rows).await
    {
        return Ok(report);
    }

    let mut report = ImportReport {
        inserted: 0,
        updated: 0,
        errors: Vec::new(),
    };
    for (index, row) in req.rows.iter().enumerate() {
        match import_row(pool, doctype, mode, row).await {
            Ok(ImportOutcome::Inserted) => report.inserted += 1,
            Ok(ImportOutcome::Updated) => report.updated += 1,
            Err(error) => report.errors.push(RowError { row: index, error }),
        }
    }
    Ok(report)
}

/// Whether an imported `DocType` must stay on the per-row path.
///
/// `create_bulk` is the engine write only: it does not run the API's
/// customization mirror (`Custom Field`/`Property Setter`/`Custom DocPerm`/
/// `DocPerm`), which also invalidates the cached effective metadata, and it does
/// not derive `Workspace.content` from the columns. Those few names keep the
/// path whose post-write steps are already correct.
fn import_needs_per_row(doctype: &str) -> bool {
    matches!(
        doctype,
        "Custom Field" | "Property Setter" | "Custom DocPerm" | "DocPerm"
    ) || doctype == crate::workspace_store::WORKSPACE
}

/// Try the whole `insert` batch through [`DocumentEngine::create_bulk`].
///
/// Any invalid row, explicit name or engine failure returns `Err`, and the
/// caller falls back to the per-row loop so the failure is still reported
/// against its row instead of failing the request.
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
async fn import_insert_bulk(pool: &Db, doctype: &str, rows: &[Value]) -> Result<ImportReport> {
    if rows.is_empty() {
        return Ok(ImportReport {
            inserted: 0,
            updated: 0,
            errors: Vec::new(),
        });
    }
    // A body `name` is a primary key and goes through the same validation as a
    // route parameter. A bad one falls back so the row loop reports it.
    for row in rows {
        if !matches!(row, Value::Object(_)) {
            return Err(ValidationError::Invalid("row must be a JSON object".to_string()).into());
        }
        if let Some(name) = row.get("name").and_then(Value::as_str)
            && !name.is_empty()
        {
            validate_name(name)?;
        }
    }
    let meta = effective_meta(pool, doctype).await?;
    let inserted = DocumentEngine::new(pool.clone())
        .create_bulk(&import_context(doctype, meta.as_ref()), rows.to_vec())
        .await?;
    // `create_bulk` is the engine write; the REST store also publishes a live
    // insert event per row, so an open Desk refreshes without a manual reload.
    for document in &inserted {
        if let Some(name) = document.get("name").and_then(Value::as_str) {
            crate::notify::notify_doc_insert(doctype, name, document);
        }
    }
    Ok(ImportReport {
        inserted: inserted.len(),
        updated: 0,
        errors: Vec::new(),
    })
}

/// The engine context the REST store would build for this caller.
///
/// Mirrors `crate::store::meta::context` (that helper is `pub(super)` to the
/// store module): the DocType's naming declaration is authoritative, the write
/// runs as the ambient task user, and tests may pin explicit names.
fn import_context<'a>(doctype: &str, meta: Option<&'a DoctypeMeta>) -> EngineContext<'a> {
    let naming_series = meta.map(|m| m.naming_series.clone()).unwrap_or_default();
    let mut ctx = EngineContext::new(doctype, naming_series);
    if let Some(meta) = meta {
        ctx.naming_type = meta.effective_naming_type();
        ctx.naming_field = meta.naming_field.clone();
        ctx.meta = Some(meta);
    }
    ctx.user = ferris_document::current_user();
    #[cfg(test)]
    {
        ctx.allow_explicit_name = true;
    }
    ctx
}

/// What one imported row did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ImportOutcome {
    Inserted,
    Updated,
}

/// Apply one row of an import.
///
/// The single row policy for both the synchronous endpoint and the background
/// job: `upsert` updates a named document, every other row is a `create`, and a
/// failure is the caller-visible message (never a leaked internal error).
///
/// # Errors
///
/// Returns the row's failure message when the row is not an object, or when the
/// store rejects it. The caller records it against the row and keeps going.
pub(crate) async fn import_row(
    pool: &Db,
    doctype: &str,
    mode: ImportMode,
    row: &Value,
) -> std::result::Result<ImportOutcome, String> {
    if !matches!(row, Value::Object(_)) {
        return Err("row must be a JSON object".to_string());
    }
    let target = upsert_name(mode, row);
    let outcome = match target {
        Some(name) => match DocStore::update(pool, doctype, name, row.clone()).await {
            Ok(_) => Ok(ImportOutcome::Updated),
            // An `upsert` of a name that does not exist creates it. Treating
            // the miss as an error would make a resumable job unable to seed a
            // table, which is the opposite of what an upsert is for.
            Err(Error::Document(ferris_core::DocumentError::NotFound { .. })) => {
                DocStore::create(pool, doctype, row.clone())
                    .await
                    .map(|_| ImportOutcome::Inserted)
            }
            Err(error) => Err(error),
        },
        None => DocStore::create(pool, doctype, row.clone())
            .await
            .map(|_| ImportOutcome::Inserted),
    };
    outcome.map_err(|e| row_error_message(&e))
}

/// The name an `upsert` row updates; a row without one is an insert, since
/// inventing a name from other fields would be a naming policy of its own.
fn upsert_name(mode: ImportMode, row: &Value) -> Option<&str> {
    match mode {
        ImportMode::Insert => None,
        ImportMode::Upsert => row
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty()),
    }
}

/// The message a caller may see for a failed row, split like `error_response`:
/// a 4xx-class failure describes the caller's input; anything else stays
/// internal instead of leaking schema details.
fn row_error_message(error: &Error) -> String {
    match error {
        Error::Validation(_) | Error::Authz(_) | Error::Document(_) | Error::Schema(_) => {
            error.to_string()
        }
        _ => "internal error".to_string(),
    }
}

/// Body of `POST /api/data/bulk-update/{doctype}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkUpdateRequest {
    /// Document names to update, in order.
    #[serde(default)]
    pub names: Vec<String>,
    /// The field values applied to every named document.
    pub values: Value,
}

/// A document that could not be updated, addressed by its index in `names`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkRowError {
    pub row: usize,
    pub name: String,
    pub error: String,
}

/// Outcome of one bulk update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkUpdateReport {
    pub updated: usize,
    pub errors: Vec<BulkRowError>,
}

/// Body of `POST /api/data/bulk-delete/{doctype}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkDeleteRequest {
    /// Document names to delete, in order.
    #[serde(default)]
    pub names: Vec<String>,
}

/// A document that could not be deleted, with the server's reason.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkDeleteError {
    pub name: String,
    pub error: String,
}

/// Outcome of one bulk delete; the batch always finishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkDeleteReport {
    /// Documents deleted by this run, in the order they were named.
    pub deleted: Vec<String>,
    pub errors: Vec<BulkDeleteError>,
}

/// Apply `values` to every name, authorizing each document on its own.
///
/// [`DocStore::update`] enforces `Permission::Write` per document, so a caller
/// who may edit one row cannot use this endpoint to edit another. The result is
/// per row for the same reason as the import.
///
/// # Errors
///
/// Returns a validation error for a malformed doctype, a non-object `values`,
/// or more than [`MAX_BULK_NAMES`] names.
pub async fn run_bulk_update(
    pool: &Db,
    doctype: &str,
    req: &BulkUpdateRequest,
) -> Result<BulkUpdateReport> {
    validate_doctype(doctype)?;
    if req.names.len() > MAX_BULK_NAMES {
        return Err(ValidationError::Invalid(format!(
            "too many documents: {} (maximum {MAX_BULK_NAMES} per request)",
            req.names.len()
        ))
        .into());
    }
    if !matches!(req.values, Value::Object(_)) {
        return Err(ValidationError::InvalidValue {
            field: "values".to_string(),
            message: "must be a JSON object of field values".to_string(),
        }
        .into());
    }

    let mut report = BulkUpdateReport {
        updated: 0,
        errors: Vec::new(),
    };
    for (index, name) in req.names.iter().enumerate() {
        match DocStore::update(pool, doctype, name, req.values.clone()).await {
            Ok(_) => report.updated += 1,
            Err(e) => report.errors.push(BulkRowError {
                row: index,
                name: name.clone(),
                error: row_error_message(&e),
            }),
        }
    }
    Ok(report)
}

/// Delete every named document, authorizing each one on its own.
///
/// [`DocStore::delete`] enforces `Permission::Delete` per document, so a caller
/// who may delete one row cannot use this endpoint to delete another. A failed
/// document is recorded with its reason and the next one still runs: the Desk
/// keeps the failures selected for a retry instead of losing the whole batch to
/// the first locked row.
///
/// # Errors
///
/// Returns a validation error for a malformed doctype or more than
/// [`MAX_BULK_NAMES`] names. Per-document failures are not errors here: they
/// land in [`BulkDeleteReport::errors`].
pub async fn run_bulk_delete(
    pool: &Db,
    doctype: &str,
    req: &BulkDeleteRequest,
) -> Result<BulkDeleteReport> {
    validate_doctype(doctype)?;
    if req.names.len() > MAX_BULK_NAMES {
        return Err(ValidationError::Invalid(format!(
            "too many documents: {} (maximum {MAX_BULK_NAMES} per request)",
            req.names.len()
        ))
        .into());
    }

    let mut report = BulkDeleteReport {
        deleted: Vec::new(),
        errors: Vec::new(),
    };
    for name in &req.names {
        match DocStore::delete(pool, doctype, name).await {
            Ok(()) => report.deleted.push(name.clone()),
            Err(e) => report.errors.push(BulkDeleteError {
                name: name.clone(),
                error: row_error_message(&e),
            }),
        }
    }
    Ok(report)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExportQuery {
    /// `csv` (default) or `json`.
    #[serde(default)]
    pub format: Option<String>,
    /// Row cap; clamped to [`MAX_EXPORT_ROWS`].
    #[serde(default)]
    pub limit: Option<u32>,
    /// Structural filters, byte for byte the JSON string
    /// `POST /api/resource/{doctype}/list` accepts (`[[field, op, value, or]]`).
    #[serde(default)]
    pub filters: Option<String>,
    /// The list's order expression (`"creation desc"`). Defaults to `name asc`
    /// so paging through the export is stable.
    #[serde(default)]
    pub order_by: Option<String>,
    /// The list's server-side search term.
    #[serde(default)]
    pub search: Option<String>,
}

/// The header row and the documents of one export.
#[derive(Debug, Clone, Serialize)]
pub struct ExportData {
    pub columns: Vec<String>,
    pub rows: Vec<Value>,
}

/// The column set: the `DocType`'s declared data fields plus `name`, never
/// system columns (`owner`, `docstatus`, …) or layout breaks. A `DocType` with
/// no registered metadata exports its `name`: there is no declared shape.
async fn export_columns(pool: &Db, doctype: &str) -> Result<Vec<String>> {
    let mut columns = vec!["name".to_string()];
    if let Some(meta) = effective_meta(pool, doctype).await? {
        for field in &meta.fields {
            if LAYOUT_FIELDTYPES.contains(&field.fieldtype.as_str()) {
                continue;
            }
            if !columns.iter().any(|column| column == &field.fieldname) {
                columns.push(field.fieldname.clone());
            }
        }
    }
    Ok(columns)
}

/// Read up to `limit` documents authorized as the ambient caller.
///
/// [`DocStore::list_requested`] applies `Permission::Read` row by row (plus
/// user permissions and shares), so an export never contains a document the
/// caller could not open. The store clamps one page to 1000 rows, hence the
/// paging loop; `name asc` keeps the pages stable.
///
/// # Errors
///
/// Returns a validation error for a malformed doctype and the store's own
/// metadata/storage error while resolving or listing the `DocType`.
pub async fn collect_export(pool: &Db, doctype: &str, limit: u32) -> Result<ExportData> {
    let query = ExportQuery {
        limit: Some(limit),
        ..ExportQuery::default()
    };
    collect_export_filtered(pool, doctype, &query).await
}

/// Read the filtered set for one export.
///
/// The filters, ordering and search are the list's, handed to the same
/// [`DocStore::list_requested`] the visible list uses, so an export can never
/// describe a different set from the one on screen. `limit` is clamped to
/// [`MAX_EXPORT_ROWS`].
///
/// # Errors
///
/// Returns a validation error for a malformed doctype and the store's own
/// metadata/storage or filter error.
pub async fn collect_export_filtered(
    pool: &Db,
    doctype: &str,
    query: &ExportQuery,
) -> Result<ExportData> {
    validate_doctype(doctype)?;
    let limit = query
        .limit
        .unwrap_or(DEFAULT_EXPORT_LIMIT)
        .clamp(1, MAX_EXPORT_ROWS);
    let columns = export_columns(pool, doctype).await?;
    let order = export_order(query);

    let mut rows: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    while u32::try_from(rows.len()).unwrap_or(u32::MAX) < limit {
        let collected = u32::try_from(rows.len()).unwrap_or(u32::MAX);
        let take = (limit - collected).min(EXPORT_PAGE);
        let page = export_page(pool, doctype, &columns, query, &order, cursor, take).await?;
        // The store clamps one page to 1000 rows, so `returned` fits in `u32`.
        let returned = u32::try_from(page.rows.len()).unwrap_or(u32::MAX);
        rows.extend(page.rows);
        // A short page is the end. A full page always hands back a cursor (even
        // when it is the last one), so the next round is either more rows or an
        // empty page that reports `None`.
        if returned < take || page.next_cursor.is_none() {
            break;
        }
        cursor = page.next_cursor;
    }
    Ok(ExportData { columns, rows })
}

/// The ordering an export pages by.
///
/// `name asc` is the default because it is total and never null: a keyset over
/// `name` can always continue. A caller-supplied order is honoured, but the
/// export then depends on that field being non-null on every row.
fn export_order(query: &ExportQuery) -> String {
    query
        .order_by
        .as_deref()
        .map(str::trim)
        .filter(|order| !order.is_empty())
        .unwrap_or("name asc")
        .to_string()
}

/// One keyset page of an export.
pub(crate) struct ExportPage {
    pub rows: Vec<Value>,
    pub next_cursor: Option<String>,
}

/// Read one page of the filtered set with a keyset cursor.
///
/// This is the one pager both the synchronous export and the background job
/// use: a page is always "after the last row", never "N rows in", so a bulk
/// export cannot skip or repeat rows written while it runs.
async fn export_page(
    pool: &Db,
    doctype: &str,
    columns: &[String],
    query: &ExportQuery,
    order_by: &str,
    cursor: Option<String>,
    take: u32,
) -> Result<ExportPage> {
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(str::to_string);
    let params = ListRequest {
        limit_start: 0,
        limit_page_length: u64::from(take),
        filters: query.filters.clone(),
        order_by: Some(order_by.to_string()),
        search,
        fields: Some(columns.to_vec()),
        only_liked: None,
        cursor,
    };
    let page = DocStore::list_requested(pool, doctype, &params, None).await?;
    Ok(ExportPage {
        rows: page.data,
        next_cursor: page.next_cursor,
    })
}

/// Render an export as RFC 4180 CSV.
///
/// The header is escaped like any cell, and every text cell is guarded against
/// spreadsheet formula injection: a leading `=`, `+`, `-`, `@`, tab or CR would
/// otherwise be evaluated when the file is opened. Prefixing `'` keeps it text;
/// quoting happens afterwards because the apostrophe is part of the value.
#[must_use]
pub fn to_csv(columns: &[String], rows: &[Value]) -> String {
    let mut out = String::new();
    let header: Vec<String> = columns.iter().map(|column| csv_escape(column)).collect();
    out.push_str(&header.join(","));
    out.push_str("\r\n");
    out.push_str(&csv_body(columns, rows));
    out
}

/// The data rows of a CSV, without the header.
///
/// A streamed export writes the header once and then calls this per page, so a
/// chunk never repeats a blank header line.
#[must_use]
pub(super) fn csv_body(columns: &[String], rows: &[Value]) -> String {
    let mut out = String::new();
    for row in rows {
        let line: Vec<String> = columns
            .iter()
            .map(|column| csv_cell(row.get(column)))
            .collect();
        out.push_str(&line.join(","));
        out.push_str("\r\n");
    }
    out
}

fn csv_cell(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        // A string is the caller's text verbatim: the only cell that can carry
        // a formula.
        Some(Value::String(text)) => csv_escape(text),
        // An exact decimal is a number, not text: write the canonical spelling
        // without JSON quotes (`100`, not `"100"`), so a spreadsheet and a
        // downstream parser read the same value the API returned.
        Some(Value::Decimal(value)) => csv_quote(&ferris_core::canonical_decimal(*value)),
        // Numbers, booleans and JSON bodies cannot start a formula (`-5` is a
        // number, an array/object starts with `[`/`{`), so they are only
        // quoted when their JSON spelling needs it.
        Some(other) => csv_quote(&other.to_string()),
    }
}

fn csv_escape(raw: &str) -> String {
    let formula = raw
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '=' | '+' | '-' | '@' | '\t' | '\r'));
    let mut text = String::with_capacity(raw.len() + 2);
    if formula {
        text.push('\'');
    }
    text.push_str(raw);
    csv_quote(&text)
}

/// RFC 4180: a cell with a delimiter, a quote or a line break is wrapped and
/// its own quotes doubled.
fn csv_quote(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

fn export_filename(doctype: &str, extension: &str) -> String {
    let stem: String = doctype
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{stem}.{extension}")
}

fn attachment_response(content_type: &str, filename: &str, body: String) -> Response {
    let mut headers = HeaderMap::new();
    let content_type = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_TYPE, content_type);
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"));
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (StatusCode::OK, headers, body).into_response()
}

/// `POST /api/data/import/{doctype}`.
///
/// A batch over [`MAX_IMPORT_ROWS`] runs inline; `as_job: true` stages the rows
/// and runs the same per-row policy in the background, with progress and a
/// resumable checkpoint. Both paths share [`import_row`], so the job cannot
/// apply a different policy than the request.
pub async fn import(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(doctype): Path<String>,
    Json(req): Json<ImportRequest>,
) -> Response {
    if let Err(error) =
        authorize_data_action(&state.pool, &user, &doctype, Permission::Import).await
    {
        return error_response(error);
    }
    if req.as_job {
        return jobs::import_as_job(&state, &user, &doctype, &req).await;
    }
    match run_import(&state.pool, &doctype, &req).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => error_response(e),
    }
}

/// `POST /api/data/bulk-update/{doctype}`.
pub async fn bulk_update(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(doctype): Path<String>,
    Json(req): Json<BulkUpdateRequest>,
) -> Response {
    if let Err(error) =
        authorize_data_action(&state.pool, &user, &doctype, Permission::Write).await
    {
        return error_response(error);
    }
    match run_bulk_update(&state.pool, &doctype, &req).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => error_response(e),
    }
}

/// `POST /api/data/bulk-delete/{doctype}`.
pub async fn bulk_delete(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(doctype): Path<String>,
    Json(req): Json<BulkDeleteRequest>,
) -> Response {
    if let Err(error) =
        authorize_data_action(&state.pool, &user, &doctype, Permission::Delete).await
    {
        return error_response(error);
    }
    match run_bulk_delete(&state.pool, &doctype, &req).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => error_response(e),
    }
}

/// `GET /api/data/export/{doctype}?format=csv|json&limit=…&filters=…&order_by=…&search=…`.
pub async fn export(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(doctype): Path<String>,
    Query(query): Query<ExportQuery>,
) -> Response {
    if let Err(error) =
        authorize_data_action(&state.pool, &user, &doctype, Permission::Export).await
    {
        return error_response(error);
    }
    let format = query.format.as_deref().unwrap_or("csv");
    let data = match collect_export_filtered(&state.pool, &doctype, &query).await {
        Ok(data) => data,
        Err(e) => return error_response(e),
    };
    match format {
        "csv" => attachment_response(
            "text/csv; charset=utf-8",
            &export_filename(&doctype, "csv"),
            to_csv(&data.columns, &data.rows),
        ),
        "json" => attachment_response(
            "application/json",
            &export_filename(&doctype, "json"),
            // `Value` serialization only fails on a bug in `Value`; its message
            // is internal either way.
            serde_json::to_string(&data).unwrap_or_else(|_| "internal error".to_string()),
        ),
        other => error_response(
            ValidationError::InvalidValue {
                field: "format".to_string(),
                message: format!("expected \"csv\" or \"json\", got {other:?}"),
            }
            .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::register_probe;

    async fn pool() -> Db {
        ferris_db::memory_db().await.expect("in-memory sqlite")
    }

    fn admin() -> ferris_auth::User {
        let mut user =
            ferris_auth::User::system_user("admin@local".to_string(), "Admin".to_string());
        user.roles = vec!["System Manager".to_string()];
        user
    }

    fn guest() -> ferris_auth::User {
        let mut user =
            ferris_auth::User::system_user("alice@local".to_string(), "Alice".to_string());
        user.id = "alice@local".to_string();
        user
    }

    #[tokio::test]
    async fn import_inserts_the_good_rows_and_reports_the_bad_one() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            let req = ImportRequest {
                rows: vec![
                    ferris_core::value!({ "name": "IMP-1", "title": "one" }),
                    ferris_core::value!({ "name": "IMP-2", "title": "two" }),
                    Value::String("not a row".to_string()),
                ],
                mode: Some("insert".to_string()),
                as_job: false,
            };
            let report = run_import(&pool, "Probe", &req).await.expect("batch runs");
            assert_eq!((report.inserted, report.updated), (2, 0));
            assert_eq!(report.errors.len(), 1);
            assert_eq!(report.errors[0].row, 2);
            let first = DocStore::get(&pool, "Probe", "IMP-1").await.unwrap();
            assert_eq!(first.get("title").and_then(Value::as_str), Some("one"));
        })
        .await;
    }

    /// The all-valid insert path runs through `create_bulk`: one batch, no
    /// per-row fallback, and the report names every row as inserted.
    #[tokio::test]
    async fn import_insert_fast_path_reports_the_whole_batch() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            let req = ImportRequest {
                rows: vec![
                    ferris_core::value!({ "name": "FAST-1", "title": "one" }),
                    ferris_core::value!({ "name": "FAST-2", "title": "two" }),
                    ferris_core::value!({ "name": "FAST-3", "title": "three" }),
                ],
                mode: Some("insert".to_string()),
                as_job: false,
            };
            let report = run_import(&pool, "Probe", &req).await.expect("batch runs");
            assert_eq!(report.inserted, 3);
            assert_eq!(report.updated, 0);
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            for name in ["FAST-1", "FAST-2", "FAST-3"] {
                assert!(
                    DocStore::get(&pool, "Probe", name).await.is_ok(),
                    "{name} was committed by the batch"
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn import_rejects_an_oversized_batch() {
        let pool = pool().await;
        let rows = vec![ferris_core::value!({ "title": "x" }); MAX_IMPORT_ROWS + 1];
        let error = run_import(
            &pool,
            "Probe",
            &ImportRequest {
                rows,
                mode: None,
                as_job: false,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(error, Error::Validation(_)));
    }

    #[tokio::test]
    async fn export_respects_the_row_limit() {
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            for index in 1..=3 {
                let doc = serde_json::json!({ "name": format!("EXP-{index}") });
                DocStore::create(&pool, "Probe", Value::from_json(doc))
                    .await
                    .unwrap();
            }
            let data = collect_export(&pool, "Probe", 2).await.unwrap();
            assert_eq!(data.rows.len(), 2);
            assert_eq!(
                data.rows[0].get("name").and_then(Value::as_str),
                Some("EXP-1")
            );
            let csv = to_csv(&data.columns, &data.rows);
            assert_eq!(csv.lines().count(), 3, "header plus two rows");
        })
        .await;
    }

    #[tokio::test]
    async fn export_applies_the_list_filters_and_search() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            for (name, title) in [("EXP-1", "one"), ("EXP-2", "two"), ("EXP-3", "three")] {
                DocStore::create(
                    &pool,
                    "Probe",
                    ferris_core::value!({ "name": name, "title": title }),
                )
                .await
                .unwrap();
            }
            let filtered = ExportQuery {
                filters: Some(r#"[["title","equals","two",false]]"#.to_string()),
                limit: Some(10),
                ..ExportQuery::default()
            };
            let data = collect_export_filtered(&pool, "Probe", &filtered)
                .await
                .unwrap();
            assert_eq!(data.rows.len(), 1);
            assert_eq!(
                data.rows[0].get("name").and_then(Value::as_str),
                Some("EXP-2")
            );

            let searched = ExportQuery {
                search: Some("EXP-3".to_string()),
                limit: Some(10),
                ..ExportQuery::default()
            };
            let data = collect_export_filtered(&pool, "Probe", &searched)
                .await
                .unwrap();
            assert_eq!(data.rows.len(), 1);
            assert_eq!(
                data.rows[0].get("name").and_then(Value::as_str),
                Some("EXP-3")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn bulk_delete_finishes_the_batch_and_reports_each_failure() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            for name in ["DEL-1", "DEL-2", "DEL-3"] {
                DocStore::create(&pool, "Probe", ferris_core::value!({ "name": name }))
                    .await
                    .unwrap();
            }
            let report = run_bulk_delete(
                &pool,
                "Probe",
                &BulkDeleteRequest {
                    names: vec![
                        "DEL-1".to_string(),
                        "DEL-MISSING".to_string(),
                        "DEL-2".to_string(),
                    ],
                },
            )
            .await
            .unwrap();
            assert_eq!(
                report.deleted,
                vec!["DEL-1".to_string(), "DEL-2".to_string()]
            );
            assert_eq!(report.errors.len(), 1);
            assert_eq!(report.errors[0].name, "DEL-MISSING");
        })
        .await;

        // The delete right is per document: a role without it receives one
        // error per name and the batch still answers instead of failing whole.
        ferris_document::with_user(Some(guest()), async {
            let report = run_bulk_delete(
                &pool,
                "Probe",
                &BulkDeleteRequest {
                    names: vec!["DEL-3".to_string()],
                },
            )
            .await
            .unwrap();
            assert!(report.deleted.is_empty());
            assert_eq!(report.errors.len(), 1);
            assert_eq!(report.errors[0].name, "DEL-3");
        })
        .await;
    }

    #[test]
    fn csv_escapes_quotes_commas_newlines_and_formulas() {
        let columns = vec!["name".to_string(), "title".to_string()];
        let rows = vec![ferris_core::value!({
            "name": "P,1",
            "title": "say \"hi\"\nnext",
        })];
        let csv = to_csv(&columns, &rows);
        assert!(csv.contains("\"P,1\""));
        assert!(csv.contains("\"say \"\"hi\"\"\nnext\""));

        for trigger in ["=1+1", "+cmd", "-cmd", "@cmd"] {
            let rows = vec![ferris_core::value!({ "name": trigger })];
            assert!(to_csv(&["name".to_string()], &rows).contains(&format!("'{trigger}")));
        }

        // A negative number is a number, not a formula: the guard is for text.
        let rows = vec![Value::from_json(serde_json::json!({ "name": -5 }))];
        assert!(to_csv(&["name".to_string()], &rows).contains("\r\n-5\r\n"));
    }

    #[tokio::test]
    async fn bulk_update_is_authorized_per_document() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            for name in ["BULK-1", "BULK-2"] {
                DocStore::create(&pool, "Probe", ferris_core::value!({ "name": name }))
                    .await
                    .unwrap();
            }
            let allowed = BulkUpdateRequest {
                names: vec!["BULK-1".to_string()],
                values: ferris_core::value!({ "title": "updated" }),
            };
            let report = run_bulk_update(&pool, "Probe", &allowed).await.unwrap();
            assert_eq!(report.updated, 1);
            assert!(report.errors.is_empty());
        })
        .await;

        ferris_document::with_user(Some(guest()), async {
            let request = BulkUpdateRequest {
                names: vec!["BULK-1".to_string(), "BULK-2".to_string()],
                values: ferris_core::value!({ "title": "hijacked" }),
            };
            let report = run_bulk_update(&pool, "Probe", &request).await.unwrap();
            assert_eq!(report.updated, 0);
            assert_eq!(report.errors.len(), 2);
            assert_eq!(report.errors[0].name, "BULK-1");
        })
        .await;

        ferris_document::with_user(Some(admin()), async {
            let doc = DocStore::get(&pool, "Probe", "BULK-1").await.unwrap();
            assert_eq!(doc.get("title").and_then(Value::as_str), Some("updated"));
        })
        .await;
    }

    /// Export must preserve the exact decimal text: CSV writes the canonical
    /// spelling (no JSON quotes, no `f64`) and JSON carries the same string the
    /// resource route returned.
    #[tokio::test]
    async fn export_keeps_decimal_as_the_canonical_string() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            DocStore::create(
                &pool,
                "Probe",
                ferris_core::value!({
                    "name": "MONEY-1",
                    "title": "big",
                    "amount": "12345678901234567.89",
                }),
            )
            .await
            .unwrap();

            let data = collect_export_filtered(&pool, "Probe", &ExportQuery::default())
                .await
                .unwrap();
            let amount = data.rows[0].get("amount").cloned().unwrap();
            assert!(
                amount.is_decimal(),
                "the engine must return a Decimal: {amount:?}"
            );
            assert_eq!(
                serde_json::to_value(&amount).unwrap(),
                serde_json::json!("12345678901234567.89")
            );

            let csv = to_csv(&data.columns, &data.rows);
            assert!(
                csv.contains("12345678901234567.89"),
                "CSV lost the exact decimal: {csv}"
            );
            assert!(
                !csv.contains("\"12345678901234567.89\""),
                "CSV quoted the decimal as JSON text: {csv}"
            );

            let json = serde_json::to_string(&data).unwrap();
            assert!(
                json.contains(r#""amount":"12345678901234567.89""#),
                "JSON must carry the decimal string: {json}"
            );
        })
        .await;
    }
}

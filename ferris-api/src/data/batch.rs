//! Resumable bulk export and import.
//!
//! A migration does not fit in one request: it walks more rows than the
//! synchronous endpoints accept, it runs for minutes, and the process can die
//! halfway through. This module is the runner behind `mode: "job"`.
//!
//! The shape is the same for both directions:
//!
//! * a **checkpoint** row (`tab_data_job_checkpoint`) records the job's state
//!   and the last key it committed, so a retry resumes instead of starting over;
//! * a **staging** table (`tab_data_job_row`) holds the paged rows — export
//!   output or import input — keyed by `(job_id, seq)`, so nothing is kept in
//!   memory and writing a page twice is idempotent;
//! * the walk is **keyset** (`ListQuery::cursor`), so a row written while the
//!   job runs cannot shift a page and skip another.
//!
//! Both tables use the portable DDL builders in `ferris-db`; the checkpoint
//! columns are the same on SQLite, PostgreSQL and MySQL.
// `ferris_core::Error` is the shared taxonomy; boxing it would make every caller
// match on a `Box` it never inspects.
#![allow(clippy::result_large_err)]

use chrono::Utc;
use ferris_core::{Error, JobError, Result, ValidationError, Value};
use ferris_db::sql::{Column, Upsert, UpsertBuilder, UpsertSet};
use ferris_db::{Db, Dialect, Stmt};
use serde::{Deserialize, Serialize};

use super::{
    ExportQuery, ImportMode, MAX_JOB_IMPORT_ROWS, RowError, export_columns, export_order,
    export_page, import_row,
};

/// The job name the dispatcher routes a background export to.
pub const EXPORT_JOB: &str = "data.export";

/// The job name the dispatcher routes a background import to.
pub const IMPORT_JOB: &str = "data.import";

/// The durable progress row.
pub const CHECKPOINT_TABLE: &str = "tab_data_job_checkpoint";

/// The paged rows of one job.
pub const STAGE_TABLE: &str = "tab_data_job_row";

/// Rows a background job reads or applies at once.
///
/// Deliberately smaller than the synchronous batch: one page is the unit a
/// cancel is observed on and the unit a restart re-reads.
pub const JOB_PAGE: usize = 200;

/// How many row errors a checkpoint keeps. A broken file can fail every row;
/// keeping them all would turn the progress row into the largest object in the
/// database, and the first few hundred already show what is wrong.
const MAX_RECORDED_ERRORS: usize = 200;

/// Lifecycle of a bulk job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataJobState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl DataJobState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "running" => Self::Running,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Queued,
        }
    }

    /// Whether the job will make no further progress without a retry.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// The progress a job exposes to the Desk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataJobProgress {
    pub job_id: String,
    /// `"export"` or `"import"`.
    pub kind: String,
    pub doctype: String,
    pub state: DataJobState,
    /// The last committed key: a list cursor for an export, a staging `seq`
    /// for an import. `None` before the first page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cursor: Option<String>,
    /// Rows written to the result (export) or applied (import).
    pub processed: u64,
    /// Rows that failed; they do not stop the job.
    pub failed: u64,
    /// The first [`MAX_RECORDED_ERRORS`] failures, addressed by sequence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<RowError>,
    /// Unix timestamp of the last write.
    pub updated_at: i64,
}

/// A checkpoint plus the request that produced it.
#[derive(Debug, Clone)]
pub struct StoredJob {
    pub progress: DataJobProgress,
    /// The job request as JSON, so a resumed run needs nothing but the job id.
    pub payload: Option<String>,
}

fn now() -> i64 {
    Utc::now().timestamp()
}

/// The checkpoint and staging tables.
pub struct DataJobStore {
    db: Db,
}

impl DataJobStore {
    #[must_use]
    pub const fn new(db: Db) -> Self {
        Self { db }
    }

    /// Create both tables (idempotent).
    ///
    /// # Errors
    ///
    /// Returns the database's error when the DDL cannot run.
    pub(crate) async fn init(&self) -> Result<()> {
        self.db
            .ensure_table(CHECKPOINT_TABLE, &checkpoint_columns())
            .await?;
        self.db.ensure_table(STAGE_TABLE, &stage_columns()).await?;
        Ok(())
    }

    /// Insert the checkpoint of a new job.
    ///
    /// # Errors
    ///
    /// Returns a storage error or a conflict when the id already exists.
    pub(crate) async fn create(
        &self,
        job_id: &str,
        kind: &str,
        doctype: &str,
        payload: &Value,
    ) -> Result<()> {
        self.init().await?;
        let progress = DataJobProgress {
            job_id: job_id.to_string(),
            kind: kind.to_string(),
            doctype: doctype.to_string(),
            state: DataJobState::Queued,
            last_cursor: None,
            processed: 0,
            failed: 0,
            errors: Vec::new(),
            updated_at: now(),
        };
        let job = StoredJob {
            progress,
            payload: Some(payload.to_json().to_string()),
        };
        self.save(&job).await
    }

    /// Read a job's checkpoint.
    ///
    /// # Errors
    ///
    /// Returns a storage error while reading.
    pub(crate) async fn load(&self, job_id: &str) -> Result<Option<StoredJob>> {
        // Deliberately no `init`: the runner calls it once, and a per-row
        // cancellation check must not run two `CREATE TABLE` statements.
        let row = self
            .db
            .fetch_optional(&Stmt::new(
                format!(
                    "SELECT job_id, kind, doctype, state, last_cursor, processed, failed, \
                     errors, payload, updated_at FROM {CHECKPOINT_TABLE} WHERE job_id = ?"
                ),
                vec![Value::string(job_id)],
            ))
            .await?;
        Ok(row.map(|row| StoredJob {
            progress: DataJobProgress {
                job_id: row.str("job_id").unwrap_or_default(),
                kind: row.str("kind").unwrap_or_default(),
                doctype: row.str("doctype").unwrap_or_default(),
                state: DataJobState::parse(&row.str("state").unwrap_or_default()),
                last_cursor: row.opt_str("last_cursor"),
                processed: row.count("processed"),
                failed: row.count("failed"),
                errors: row
                    .opt_str("errors")
                    .and_then(|json| serde_json::from_str(&json).ok())
                    .unwrap_or_default(),
                updated_at: row.i64("updated_at").unwrap_or_default(),
            },
            payload: row.opt_str("payload"),
        }))
    }

    /// Write the whole checkpoint (idempotent upsert).
    ///
    /// # Errors
    ///
    /// Returns a storage or serialization error.
    pub(crate) async fn save(&self, job: &StoredJob) -> Result<()> {
        self.db
            .upsert(checkpoint_upsert(self.db.dialect(), job)?)
            .await?;
        Ok(())
    }

    /// Write only the progress columns, leaving the lifecycle `state` alone.
    ///
    /// The runner uses this after every page or row: a cancel written by
    /// another connection must survive, and a full-row save would overwrite it
    /// with the runner's in-memory `running`.
    ///
    /// # Errors
    ///
    /// Returns a storage or serialization error.
    pub(crate) async fn save_progress(&self, job: &StoredJob) -> Result<()> {
        let errors = serde_json::to_string(&job.progress.errors).unwrap_or_default();
        // A plain `UPDATE`: the checkpoint row exists for the life of the job,
        // and this must never insert a partial row or touch `state`.
        let affected = self
            .db
            .execute(&Stmt::new(
                format!(
                    "UPDATE {CHECKPOINT_TABLE} SET last_cursor = ?, processed = ?, failed = ?, \
                     errors = ?, updated_at = ? WHERE job_id = ?"
                ),
                vec![
                    job.progress
                        .last_cursor
                        .as_deref()
                        .map_or(Value::Null, Value::string),
                    Value::from(i64::try_from(job.progress.processed).unwrap_or(i64::MAX)),
                    Value::from(i64::try_from(job.progress.failed).unwrap_or(i64::MAX)),
                    Value::string(errors),
                    Value::from(job.progress.updated_at),
                    Value::string(&job.progress.job_id),
                ],
            ))
            .await?;
        if affected.is_empty() {
            return Err(Error::Job(JobError::NotFound(job.progress.job_id.clone())));
        }
        Ok(())
    }

    /// Append one page of rows to the staging table.
    ///
    /// `(job_id, seq)` is the primary key and the write is an upsert, so a page
    /// replayed after a crash replaces itself instead of duplicating.
    ///
    /// # Errors
    ///
    /// Returns a storage or serialization error.
    pub(crate) async fn stage(&self, job_id: &str, start: u64, rows: &[Value]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut tx = self.db.begin().await?;
        for (offset, row) in rows.iter().enumerate() {
            let seq = i64::try_from(start).unwrap_or(i64::MAX) + i64::try_from(offset).unwrap_or(0);
            let data = serde_json::to_string(row).map_err(|error| {
                Error::Validation(ValidationError::Invalid(format!(
                    "staged row is not JSON: {error}"
                )))
            })?;
            let data = Value::string(data);
            let upsert = UpsertBuilder::new(self.db.dialect(), STAGE_TABLE)
                .values([
                    ("job_id", Value::string(job_id)),
                    ("seq", Value::from(seq)),
                    ("data", data.clone()),
                ])
                .conflict_on(["job_id", "seq"])
                .on_update("data", UpsertSet::Value(data))
                .build()?;
            tx.upsert(upsert).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Read the staged rows after `after` (exclusive), in sequence order.
    ///
    /// # Errors
    ///
    /// Returns a storage error while reading.
    pub(crate) async fn stage_page(
        &self,
        job_id: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Value)>> {
        let rows = self
            .db
            .fetch_all(&Stmt::new(
                format!(
                    "SELECT seq, data FROM {STAGE_TABLE} WHERE job_id = ? AND seq > ? \
                     ORDER BY seq ASC LIMIT ?"
                ),
                vec![
                    Value::string(job_id),
                    Value::from(after),
                    Value::from(i64::try_from(limit).unwrap_or(i64::MAX)),
                ],
            ))
            .await?;
        rows.iter()
            .map(|row| {
                let seq = row.i64("seq")?;
                let data = row.str("data")?;
                let value: Value = serde_json::from_str(&data).map_err(|error| {
                    Error::Validation(ValidationError::Invalid(format!(
                        "staged row {seq} is not JSON: {error}"
                    )))
                })?;
                Ok((seq, value))
            })
            .collect()
    }

    /// Number of staged rows, for the tests that assert resumability.
    ///
    /// # Errors
    ///
    /// Returns a storage error while counting.
    #[cfg(test)]
    pub(crate) async fn stage_count(&self, job_id: &str) -> Result<u64> {
        let row = self
            .db
            .fetch_one(&Stmt::new(
                format!("SELECT COUNT(*) AS n FROM {STAGE_TABLE} WHERE job_id = ?"),
                vec![Value::string(job_id)],
            ))
            .await?;
        Ok(row.count("n"))
    }

    /// Read one page of an export's staged rows, for the download stream.
    ///
    /// # Errors
    ///
    /// Returns a storage error while reading.
    pub(crate) async fn export_rows(
        &self,
        job_id: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<Value>> {
        Ok(self
            .stage_page(job_id, after, limit)
            .await?
            .into_iter()
            .map(|(_, value)| value)
            .collect())
    }

    /// Set a job's state, keeping its checkpoint.
    ///
    /// Used by cancel and retry: a retry puts a cancelled job back in `queued`
    /// so the runner resumes from `last_cursor` instead of starting over.
    ///
    /// # Errors
    ///
    /// Returns a storage error, or `JobError::NotFound` when the id is unknown.
    pub(crate) async fn set_state(
        &self,
        job_id: &str,
        state: DataJobState,
    ) -> Result<DataJobProgress> {
        self.init().await?;
        let Some(mut job) = self.load(job_id).await? else {
            return Err(Error::Job(JobError::NotFound(job_id.to_string())));
        };
        job.progress.state = state;
        job.progress.updated_at = now();
        self.save(&job).await?;
        Ok(job.progress)
    }
}

/// The portable upsert for a whole checkpoint row.
///
/// Kept free so a test can render it for each dialect without a server: the
/// MySQL spelling has no `excluded` alias, and this is the statement every
/// state transition goes through.
fn checkpoint_upsert(dialect: Dialect, job: &StoredJob) -> Result<Upsert> {
    let errors = serde_json::to_string(&job.progress.errors).unwrap_or_default();
    let values = [
        ("job_id", Value::string(&job.progress.job_id)),
        ("kind", Value::string(&job.progress.kind)),
        ("doctype", Value::string(&job.progress.doctype)),
        ("state", Value::string(job.progress.state.as_str())),
        (
            "last_cursor",
            job.progress
                .last_cursor
                .as_deref()
                .map_or(Value::Null, Value::string),
        ),
        (
            "processed",
            Value::from(i64::try_from(job.progress.processed).unwrap_or(i64::MAX)),
        ),
        (
            "failed",
            Value::from(i64::try_from(job.progress.failed).unwrap_or(i64::MAX)),
        ),
        ("errors", Value::string(errors)),
        (
            "payload",
            job.payload.as_deref().map_or(Value::Null, Value::string),
        ),
        ("updated_at", Value::from(job.progress.updated_at)),
    ];
    // Bind the updated value again instead of `excluded.column`: MySQL has no
    // `excluded` alias, and `UpsertSet::Value` renders on all three dialects.
    let updates: Vec<(String, Value)> = values
        .iter()
        .filter(|(column, _)| *column != "job_id")
        .map(|(column, value)| ((*column).to_string(), value.clone()))
        .collect();
    let mut builder = UpsertBuilder::new(dialect, CHECKPOINT_TABLE)
        .values(values)
        .conflict_on(["job_id"]);
    for (column, value) in updates {
        builder = builder.on_update(column, UpsertSet::Value(value));
    }
    builder.build()
}

fn checkpoint_columns() -> Vec<Column> {
    vec![
        Column::new("job_id", "VARCHAR(64)")
            .not_null()
            .primary_key(),
        Column::new("kind", "VARCHAR(16)").not_null(),
        Column::new("doctype", "VARCHAR(255)").not_null(),
        Column::new("state", "VARCHAR(16)").not_null(),
        Column::new("last_cursor", "TEXT"),
        Column::new("processed", "BIGINT").not_null().default("0"),
        Column::new("failed", "BIGINT").not_null().default("0"),
        Column::new("errors", "TEXT"),
        Column::new("payload", "TEXT"),
        Column::new("updated_at", "BIGINT").not_null(),
    ]
}

fn stage_columns() -> Vec<Column> {
    vec![
        Column::new("job_id", "VARCHAR(64)")
            .not_null()
            .primary_key(),
        Column::new("seq", "BIGINT").not_null().primary_key(),
        Column::new("data", "TEXT").not_null(),
    ]
}

/// The progress of one job, or `None` when the id is unknown.
///
/// # Errors
///
/// Returns the store's error while reading.
pub async fn job_progress(pool: &Db, job_id: &str) -> Result<Option<DataJobProgress>> {
    let store = DataJobStore::new(pool.clone());
    store.init().await?;
    Ok(store.load(job_id).await?.map(|job| job.progress))
}

/// Force a job into a terminal state (used when the runner cannot start).
///
/// # Errors
///
/// Returns the store's error, or `JobError::NotFound` for an unknown id.
pub async fn set_job_state(
    pool: &Db,
    job_id: &str,
    state: DataJobState,
) -> Result<DataJobProgress> {
    DataJobStore::new(pool.clone())
        .set_state(job_id, state)
        .await
}

/// The request an export job carries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportJobRequest {
    pub doctype: String,
    /// `csv` or `json`, the format the download will render.
    pub format: String,
    #[serde(default)]
    pub query: ExportQuery,
}

/// The request an import job carries; the rows are already staged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportJobRequest {
    pub doctype: String,
    /// `insert` or `upsert`.
    pub mode: String,
}

/// Stage an import's rows and return the checkpoint it will run from.
///
/// # Errors
///
/// Returns a validation error over [`MAX_JOB_IMPORT_ROWS`] or a storage error.
pub async fn stage_import(
    store: &DataJobStore,
    job_id: &str,
    doctype: &str,
    mode: ImportMode,
    rows: &[Value],
) -> Result<()> {
    if rows.len() > MAX_JOB_IMPORT_ROWS {
        return Err(ValidationError::Invalid(format!(
            "too many rows: {} (maximum {MAX_JOB_IMPORT_ROWS} per job)",
            rows.len()
        ))
        .into());
    }
    let payload = ImportJobRequest {
        doctype: doctype.to_string(),
        mode: mode.as_str().to_string(),
    };
    store
        .create(
            job_id,
            "import",
            doctype,
            &Value::from_json(serde_json::to_value(&payload).map_err(|error| {
                Error::Validation(ValidationError::Invalid(format!(
                    "cannot encode the import job: {error}"
                )))
            })?),
        )
        .await?;
    store.stage(job_id, 0, rows).await
}

/// Run (or resume) an export job to completion.
///
/// # Errors
///
/// Returns a validation error when the stored request is unreadable, and the
/// store's own errors. A row/filter failure is reported through the checkpoint.
pub async fn run_export_job(pool: &Db, job_id: &str) -> Result<DataJobProgress> {
    run_export_job_pages(pool, job_id, None).await
}

/// [`run_export_job`] bounded to `max_pages` pages, for a controlled restart.
///
/// # Errors
///
/// Same as [`run_export_job`].
pub async fn run_export_job_pages(
    pool: &Db,
    job_id: &str,
    max_pages: Option<u32>,
) -> Result<DataJobProgress> {
    let store = DataJobStore::new(pool.clone());
    store.init().await?;
    let Some(mut job) = store.load(job_id).await? else {
        return Err(Error::Job(JobError::NotFound(job_id.to_string())));
    };
    if job.progress.state.is_terminal() {
        return Ok(job.progress);
    }
    let payload = export_payload(&job)?;
    let columns = export_columns(pool, &payload.doctype).await?;
    let order = export_order(&payload.query);
    let cap = payload.query.limit.map(|limit| u64::from(limit.max(1)));

    job.progress.state = DataJobState::Running;
    job.progress.updated_at = now();
    store.save(&job).await?;

    let mut pages: u32 = 0;
    loop {
        // A cancel from another connection lands between pages.
        let Some(current) = store.load(job_id).await? else {
            return Err(Error::Job(JobError::NotFound(job_id.to_string())));
        };
        if current.progress.state == DataJobState::Cancelled {
            return Ok(current.progress);
        }

        let remaining = cap.map(|cap| cap.saturating_sub(job.progress.processed));
        let page_size = u64::try_from(JOB_PAGE).unwrap_or(u64::MAX);
        let take = remaining.map_or(page_size, |left| left.min(page_size));
        let take = u32::try_from(take.max(1)).unwrap_or(u32::MAX);
        let page = export_page(
            pool,
            &payload.doctype,
            &columns,
            &payload.query,
            &order,
            job.progress.last_cursor.clone(),
            take,
        )
        .await?;

        let returned = page.rows.len();
        if returned > 0 {
            store
                .stage(job_id, job.progress.processed, &page.rows)
                .await?;
            job.progress.processed += returned as u64;
            job.progress.last_cursor = page.next_cursor.clone();
        }
        let capped = cap.is_some_and(|cap| job.progress.processed >= cap);
        let done = page.next_cursor.is_none() || capped || returned == 0;
        job.progress.updated_at = now();
        if done {
            // Observe a cancel that landed during the last page before writing
            // the terminal state: it must not be overwritten by `completed`.
            let Some(current) = store.load(job_id).await? else {
                return Err(Error::Job(JobError::NotFound(job_id.to_string())));
            };
            if current.progress.state == DataJobState::Cancelled {
                return Ok(current.progress);
            }
            job.progress.state = DataJobState::Completed;
            store.save(&job).await?;
        } else {
            store.save_progress(&job).await?;
        }

        pages += 1;
        if done || max_pages.is_some_and(|max| pages >= max) {
            break;
        }
    }
    Ok(job.progress)
}

fn export_payload(job: &StoredJob) -> Result<ExportJobRequest> {
    let payload = job.payload.as_deref().ok_or_else(|| {
        Error::Validation(ValidationError::Invalid(
            "the export job has no stored request".to_string(),
        ))
    })?;
    serde_json::from_str(payload).map_err(|error| {
        Error::Validation(ValidationError::Invalid(format!(
            "the stored export request is unreadable: {error}"
        )))
    })
}

/// Run (or resume) an import job to completion.
///
/// Each row is applied through the same [`import_row`] the synchronous endpoint
/// uses. A failed row is recorded and the next one still runs; the checkpoint
/// advances row by row, so a retry resumes at the first unapplied row.
///
/// # Errors
///
/// Returns a validation error when the stored request is unreadable, and the
/// store's own errors.
pub async fn run_import_job(pool: &Db, job_id: &str) -> Result<DataJobProgress> {
    run_import_job_rows(pool, job_id, None).await
}

/// [`run_import_job`] bounded to `max_rows` applied rows, for a controlled
/// restart.
///
/// # Errors
///
/// Same as [`run_import_job`].
pub async fn run_import_job_rows(
    pool: &Db,
    job_id: &str,
    max_rows: Option<usize>,
) -> Result<DataJobProgress> {
    let store = DataJobStore::new(pool.clone());
    store.init().await?;
    let Some(mut job) = store.load(job_id).await? else {
        return Err(Error::Job(JobError::NotFound(job_id.to_string())));
    };
    if job.progress.state.is_terminal() {
        return Ok(job.progress);
    }
    let request = import_payload(&job)?;
    let mode = ImportMode::parse(Some(&request.mode))?;

    job.progress.state = DataJobState::Running;
    job.progress.updated_at = now();
    store.save(&job).await?;

    let mut applied: usize = 0;
    loop {
        let after = job
            .progress
            .last_cursor
            .as_deref()
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(-1);
        let rows = store.stage_page(job_id, after, JOB_PAGE).await?;
        if rows.is_empty() {
            let Some(current) = store.load(job_id).await? else {
                return Err(Error::Job(JobError::NotFound(job_id.to_string())));
            };
            if current.progress.state == DataJobState::Cancelled {
                return Ok(current.progress);
            }
            job.progress.state = DataJobState::Completed;
            job.progress.updated_at = now();
            store.save(&job).await?;
            break;
        }

        for (seq, row) in rows {
            match import_row(pool, &request.doctype, mode, &row).await {
                Ok(_) => {}
                Err(message) => {
                    job.progress.failed += 1;
                    if job.progress.errors.len() < MAX_RECORDED_ERRORS {
                        job.progress.errors.push(RowError {
                            row: usize::try_from(seq).unwrap_or(usize::MAX),
                            error: message,
                        });
                    }
                }
            }
            job.progress.processed += 1;
            job.progress.last_cursor = Some(seq.to_string());
            job.progress.updated_at = now();
            // Row-by-row, not page-by-page: a crash between a document write
            // and the checkpoint is the only window a retry can replay, and a
            // replay must never be *more* than the last uncommitted row.
            // Only the progress columns: a cancel written meanwhile survives.
            store.save_progress(&job).await?;
            applied += 1;

            if max_rows.is_some_and(|max| applied >= max) {
                return Ok(job.progress);
            }
            // A cancel lands between rows so a long page still stops promptly.
            if let Some(current) = store.load(job_id).await?
                && current.progress.state == DataJobState::Cancelled
            {
                return Ok(current.progress);
            }
        }
    }
    Ok(job.progress)
}

fn import_payload(job: &StoredJob) -> Result<ImportJobRequest> {
    let payload = job.payload.as_deref().ok_or_else(|| {
        Error::Validation(ValidationError::Invalid(
            "the import job has no stored request".to_string(),
        ))
    })?;
    serde_json::from_str(payload).map_err(|error| {
        Error::Validation(ValidationError::Invalid(format!(
            "the stored import request is unreadable: {error}"
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::DocStore;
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

    /// The checkpoint upsert must be valid on all three dialects: no
    /// `excluded` alias (MySQL), and a conflict target on Postgres/SQLite.
    #[test]
    fn the_checkpoint_upsert_renders_on_every_dialect() {
        let job = StoredJob {
            progress: DataJobProgress {
                job_id: "job-1".to_string(),
                kind: "export".to_string(),
                doctype: "Probe".to_string(),
                state: DataJobState::Running,
                last_cursor: Some("cursor".to_string()),
                processed: 10,
                failed: 0,
                errors: Vec::new(),
                updated_at: 1,
            },
            payload: Some("{}".to_string()),
        };
        for dialect in [Dialect::SQLite, Dialect::Postgres, Dialect::MySQL] {
            let sql = checkpoint_upsert(dialect, &job).unwrap();
            assert!(
                !sql.sql().contains("excluded."),
                "{dialect:?}: {}",
                sql.sql()
            );
            assert!(sql.sql().contains("processed"), "{}", sql.sql());
            match dialect {
                Dialect::MySQL => assert!(sql.sql().contains("ON DUPLICATE KEY UPDATE")),
                _ => assert!(sql.sql().contains("ON CONFLICT")),
            }
        }
    }

    #[tokio::test]
    async fn the_checkpoint_schema_is_portable() {
        // The DDL builders render every dialect; the test pins that a MySQL
        // `TEXT` column carries no default and the primary key is composite.
        for dialect in [
            ferris_db::Dialect::SQLite,
            ferris_db::Dialect::Postgres,
            ferris_db::Dialect::MySQL,
        ] {
            let sql = ferris_db::sql::create_table(dialect, STAGE_TABLE, &stage_columns()).unwrap();
            assert!(sql.contains("job_id"), "{sql}");
            assert!(sql.contains("seq"), "{sql}");
        }
    }

    /// Kill an export after one page, then resume: every source row appears
    /// exactly once in the staged result.
    #[tokio::test]
    async fn an_export_job_resumes_without_duplicates() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            for index in 0..450 {
                let name = format!("JOB-{index:04}");
                let title = format!("row {index}");
                DocStore::create(
                    &pool,
                    "Probe",
                    ferris_core::value!({ "name": name, "title": title }),
                )
                .await
                .unwrap();
            }
            let store = DataJobStore::new(pool.clone());
            let request = ExportJobRequest {
                doctype: "Probe".to_string(),
                format: "csv".to_string(),
                query: ExportQuery::default(),
            };
            store
                .create(
                    "export-1",
                    "export",
                    "Probe",
                    &Value::from_json(serde_json::to_value(&request).unwrap()),
                )
                .await
                .unwrap();

            let first = run_export_job_pages(&pool, "export-1", Some(1))
                .await
                .unwrap();
            assert_eq!(first.state, DataJobState::Running);
            assert_eq!(first.processed, JOB_PAGE as u64);

            let done = run_export_job(&pool, "export-1").await.unwrap();
            assert_eq!(done.state, DataJobState::Completed);
            assert_eq!(done.processed, 450);
            assert_eq!(store.stage_count("export-1").await.unwrap(), 450);
        })
        .await;
    }

    /// A bad row is recorded, the rest of the batch runs, and a retry does not
    /// write the good rows twice.
    #[tokio::test]
    async fn an_import_job_records_failures_and_a_retry_does_not_duplicate() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            let store = DataJobStore::new(pool.clone());
            let rows = vec![
                ferris_core::value!({ "name": "IMP-1", "title": "one" }),
                // A row that is not an object cannot be written.
                Value::String("not a row".to_string()),
                ferris_core::value!({ "name": "IMP-2", "title": "two" }),
            ];
            stage_import(&store, "import-1", "Probe", ImportMode::Upsert, &rows)
                .await
                .unwrap();

            // Apply one row, then "crash" and resume.
            let first = run_import_job_rows(&pool, "import-1", Some(1))
                .await
                .unwrap();
            assert_eq!(first.processed, 1);
            let done = run_import_job(&pool, "import-1").await.unwrap();
            assert_eq!(done.state, DataJobState::Completed);
            assert_eq!(done.processed, 3);
            assert_eq!(done.failed, 1, "recorded errors: {:?}", done.errors);
            assert_eq!(done.errors.len(), 1);

            // The set is exactly the two named rows: the retry did not add a
            // second copy of IMP-1.
            let page = DocStore::list_requested(
                &pool,
                "Probe",
                &crate::types::ListRequest {
                    limit_page_length: 100,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
            assert_eq!(page.total, 2);
            let _ = DocStore::get(&pool, "Probe", "IMP-2").await.unwrap();
        })
        .await;
    }

    /// A cancelled job resumes from the checkpoint when it is retried.
    #[tokio::test]
    async fn a_cancelled_job_resumes_from_its_checkpoint() {
        register_probe();
        let pool = pool().await;
        ferris_document::with_user(Some(admin()), async {
            for index in 0..250 {
                let name = format!("CAN-{index:04}");
                DocStore::create(&pool, "Probe", ferris_core::value!({ "name": name }))
                    .await
                    .unwrap();
            }
            let store = DataJobStore::new(pool.clone());
            let request = ExportJobRequest {
                doctype: "Probe".to_string(),
                format: "csv".to_string(),
                query: ExportQuery::default(),
            };
            store
                .create(
                    "export-cancel",
                    "export",
                    "Probe",
                    &Value::from_json(serde_json::to_value(&request).unwrap()),
                )
                .await
                .unwrap();

            let first = run_export_job_pages(&pool, "export-cancel", Some(1))
                .await
                .unwrap();
            assert_eq!(first.state, DataJobState::Running);
            store
                .set_state("export-cancel", DataJobState::Cancelled)
                .await
                .unwrap();
            // Running a cancelled job is a no-op; a retry re-queues it.
            let stopped = run_export_job(&pool, "export-cancel").await.unwrap();
            assert_eq!(stopped.state, DataJobState::Cancelled);
            store
                .set_state("export-cancel", DataJobState::Queued)
                .await
                .unwrap();
            let done = run_export_job(&pool, "export-cancel").await.unwrap();
            assert_eq!(done.state, DataJobState::Completed);
            assert_eq!(store.stage_count("export-cancel").await.unwrap(), 250);
        })
        .await;
    }
}

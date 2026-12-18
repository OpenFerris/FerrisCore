//! The background half of the bulk data surface: queue, progress, cancel,
//! retry and the streamed download.
//!
//! The synchronous handlers live in the parent module; this one only starts and
//! observes a job. Keeping it separate is what stops `data/mod.rs` from holding
//! both request paths.
// `ferris_core::Error` is the shared taxonomy; boxing it would make every caller
// match on a `Box` it never inspects.
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use ferris_auth::User;
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::permissions::Permission;
use ferris_core::ports::JobRequest;
use ferris_core::{Error, Result, ValidationError, Value};
use serde::Serialize;
use tokio_stream::wrappers::ReceiverStream;

use super::batch;
use super::{
    DataJobProgress, DataJobState, DataJobStore, EXPORT_JOB, ExportJobRequest, ExportQuery,
    IMPORT_JOB, ImportMode, ImportRequest, JOB_PAGE, MAX_JOB_IMPORT_ROWS, authorize_data_action,
    csv_body, export_columns, export_filename, to_csv, validate_doctype,
};
use crate::router::{ApiState, error_response};

/// The body a request gets when it queued a bulk job.
#[derive(Debug, Clone, Serialize)]
pub struct JobAccepted {
    pub job_id: String,
    pub state: &'static str,
}

/// Stage an import and queue its runner.
pub async fn import_as_job(
    state: &ApiState,
    user: &User,
    doctype: &str,
    req: &ImportRequest,
) -> Response {
    if let Err(error) = validate_doctype(doctype) {
        return error_response(error);
    }
    if req.rows.len() > MAX_JOB_IMPORT_ROWS {
        return error_response(
            ValidationError::Invalid(format!(
                "too many rows: {} (maximum {MAX_JOB_IMPORT_ROWS} per job)",
                req.rows.len()
            ))
            .into(),
        );
    }
    let mode = match ImportMode::parse(req.mode.as_deref()) {
        Ok(mode) => mode,
        Err(error) => return error_response(error),
    };
    let job_id = uuid::Uuid::new_v4().to_string();
    let store = DataJobStore::new(state.pool.clone());
    if let Err(error) = batch::stage_import(&store, &job_id, doctype, mode, &req.rows).await {
        return error_response(error);
    }
    enqueue_data_job(state, user, IMPORT_JOB, &job_id)
}

/// `POST /api/data/export/{doctype}`.
///
/// The synchronous `GET` stays for a small export; this one queues a job that
/// walks the whole filtered set with a cursor and stages the result, so a large
/// migration neither blocks the request nor exhausts memory.
pub async fn export_job(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(doctype): Path<String>,
    Json(query): Json<ExportQuery>,
) -> Response {
    if let Err(error) =
        authorize_data_action(&state.pool, &user, &doctype, Permission::Export).await
    {
        return error_response(error);
    }
    if let Err(error) = validate_doctype(&doctype) {
        return error_response(error);
    }
    let format = query.format.as_deref().unwrap_or("csv");
    if !matches!(format, "csv" | "json") {
        return error_response(
            ValidationError::InvalidValue {
                field: "format".to_string(),
                message: format!("expected \"csv\" or \"json\", got {format:?}"),
            }
            .into(),
        );
    }
    let request = ExportJobRequest {
        doctype: doctype.clone(),
        format: format.to_string(),
        query,
    };
    let payload = match serde_json::to_value(&request) {
        Ok(payload) => Value::from_json(payload),
        Err(error) => {
            return error_response(
                ValidationError::Invalid(format!("cannot encode the export: {error}")).into(),
            );
        }
    };
    let job_id = uuid::Uuid::new_v4().to_string();
    let store = DataJobStore::new(state.pool.clone());
    if let Err(error) = store.create(&job_id, "export", &doctype, &payload).await {
        return error_response(error);
    }
    enqueue_data_job(&state, &user, EXPORT_JOB, &job_id)
}

/// Queue a staged job and answer `202 Accepted`.
fn enqueue_data_job(state: &ApiState, user: &User, job_type: &str, job_id: &str) -> Response {
    let Some(queue) = state.handles.queue() else {
        return error_response(Error::Job(ferris_core::JobError::Connection(
            "no job queue is configured; run the server with jobs enabled".to_string(),
        )));
    };
    // The runner impersonates the caller who asked for the work. `JobRequest`
    // has no principal field, so it travels in the payload and the handler
    // scopes `with_user` to it.
    let payload = Value::from_json(serde_json::json!({
        "job_id": job_id,
        "user_id": user.id,
    }));
    if let Err(error) = queue.enqueue(&JobRequest::new(job_type, payload)) {
        return error_response(error);
    }
    (
        StatusCode::ACCEPTED,
        Json(JobAccepted {
            job_id: job_id.to_string(),
            state: DataJobState::Queued.as_str(),
        }),
    )
        .into_response()
}

/// `GET /api/data/jobs/{job_id}`.
///
/// Progress is authorized against the job's own `DocType` and direction, so a
/// caller who may not export a table cannot read how far its export got.
pub async fn job_progress(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(job_id): Path<String>,
) -> Response {
    let store = DataJobStore::new(state.pool.clone());
    if let Err(error) = store.init().await {
        return error_response(error);
    }
    let Some(job) = (match store.load(&job_id).await {
        Ok(job) => job,
        Err(error) => return error_response(error),
    }) else {
        return error_response(Error::Job(ferris_core::JobError::NotFound(job_id)));
    };
    if let Err(error) = authorize_job(&state, &user, &job.progress).await {
        return error_response(error);
    }
    Json(job.progress).into_response()
}

/// `POST /api/data/jobs/{job_id}/cancel`.
pub async fn cancel_job(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(job_id): Path<String>,
) -> Response {
    let store = DataJobStore::new(state.pool.clone());
    if let Err(error) = store.init().await {
        return error_response(error);
    }
    let Some(job) = (match store.load(&job_id).await {
        Ok(job) => job,
        Err(error) => return error_response(error),
    }) else {
        return error_response(Error::Job(ferris_core::JobError::NotFound(job_id)));
    };
    if let Err(error) = authorize_job(&state, &user, &job.progress).await {
        return error_response(error);
    }
    if job.progress.state.is_terminal() {
        return Json(job.progress).into_response();
    }
    match store.set_state(&job_id, DataJobState::Cancelled).await {
        Ok(progress) => Json(progress).into_response(),
        Err(error) => error_response(error),
    }
}

/// `POST /api/data/jobs/{job_id}/retry`.
///
/// Re-queues a cancelled or failed job without touching its checkpoint, so the
/// runner continues after the last committed row instead of starting over.
pub async fn retry_job(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(job_id): Path<String>,
) -> Response {
    let store = DataJobStore::new(state.pool.clone());
    if let Err(error) = store.init().await {
        return error_response(error);
    }
    let Some(job) = (match store.load(&job_id).await {
        Ok(job) => job,
        Err(error) => return error_response(error),
    }) else {
        return error_response(Error::Job(ferris_core::JobError::NotFound(job_id)));
    };
    if let Err(error) = authorize_job(&state, &user, &job.progress).await {
        return error_response(error);
    }
    if !matches!(
        job.progress.state,
        DataJobState::Cancelled | DataJobState::Failed
    ) {
        return Json(job.progress).into_response();
    }
    let job_type = match job.progress.kind.as_str() {
        "export" => EXPORT_JOB,
        "import" => IMPORT_JOB,
        other => {
            return error_response(
                ValidationError::Invalid(format!("unknown job kind {other:?}")).into(),
            );
        }
    };
    if let Err(error) = store.set_state(&job_id, DataJobState::Queued).await {
        return error_response(error);
    }
    enqueue_data_job(&state, &user, job_type, &job_id)
}

/// `GET /api/data/jobs/{job_id}/download`.
///
/// Streams the staged result a page at a time, so the response never holds the
/// whole export in memory. Only a completed export has a result to download.
pub async fn download_job(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(job_id): Path<String>,
) -> Response {
    let store = DataJobStore::new(state.pool.clone());
    if let Err(error) = store.init().await {
        return error_response(error);
    }
    let Some(job) = (match store.load(&job_id).await {
        Ok(job) => job,
        Err(error) => return error_response(error),
    }) else {
        return error_response(Error::Job(ferris_core::JobError::NotFound(job_id)));
    };
    if let Err(error) = authorize_job(&state, &user, &job.progress).await {
        return error_response(error);
    }
    if job.progress.kind != "export" {
        return error_response(
            ValidationError::Invalid("only an export job has a downloadable result".to_string())
                .into(),
        );
    }
    if job.progress.state != DataJobState::Completed {
        return error_response(
            ValidationError::Invalid("the export has not completed yet".to_string()).into(),
        );
    }
    let request: ExportJobRequest = match job
        .payload
        .as_deref()
        .and_then(|payload| serde_json::from_str(payload).ok())
    {
        Some(request) => request,
        None => {
            return error_response(
                ValidationError::Invalid("the stored export request is unreadable".to_string())
                    .into(),
            );
        }
    };
    let columns = match export_columns(&state.pool, &request.doctype).await {
        Ok(columns) => columns,
        Err(error) => return error_response(error),
    };

    let format = request.format.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<String, std::io::Error>>(8);
    let job_id_for_task = job_id.clone();
    tokio::spawn(async move {
        let result = stream_export(&store, &job_id_for_task, &columns, &format, tx.clone()).await;
        if let Err(error) = result {
            let _ = tx.send(Err(std::io::Error::other(error.to_string()))).await;
        }
    });

    let body = Body::from_stream(ReceiverStream::new(rx));
    let extension = if request.format == "json" {
        "json"
    } else {
        "csv"
    };
    let content_type = if request.format == "json" {
        "application/json"
    } else {
        "text/csv; charset=utf-8"
    };
    attachment_stream(
        content_type,
        &export_filename(&request.doctype, extension),
        body,
    )
}

/// Write the staged result of an export to `tx`, chunk by chunk.
async fn stream_export(
    store: &DataJobStore,
    job_id: &str,
    columns: &[String],
    format: &str,
    tx: tokio::sync::mpsc::Sender<std::result::Result<String, std::io::Error>>,
) -> Result<()> {
    let first = if format == "json" {
        format!(
            "{{\"columns\":{},\"rows\":[",
            serde_json::to_string(columns).unwrap_or_else(|_| "[]".to_string())
        )
    } else {
        to_csv(columns, &[])
    };
    if tx.send(Ok(first)).await.is_err() {
        return Ok(());
    }

    let mut after = -1i64;
    let mut first_row = true;
    loop {
        let rows = store.export_rows(job_id, after, JOB_PAGE).await?;
        if rows.is_empty() {
            break;
        }
        after = after.saturating_add(i64::try_from(rows.len()).unwrap_or(i64::MAX));
        let chunk = if format == "json" {
            let mut out = String::new();
            for row in &rows {
                if !first_row {
                    out.push(',');
                }
                first_row = false;
                out.push_str(&serde_json::to_string(row).unwrap_or_else(|_| "null".to_string()));
            }
            out
        } else {
            csv_body(columns, &rows)
        };
        if tx.send(Ok(chunk)).await.is_err() {
            return Ok(());
        }
    }
    if format == "json" {
        // A closed receiver is a client that went away; nothing to report.
        let _ = tx.send(Ok("]}".to_string())).await;
    }
    Ok(())
}

fn attachment_stream(content_type: &str, filename: &str, body: Body) -> Response {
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

/// Require the job direction's permission on the job's `DocType`.
async fn authorize_job(state: &ApiState, user: &User, job: &DataJobProgress) -> Result<()> {
    let action = match job.kind.as_str() {
        "export" => Permission::Export,
        "import" => Permission::Import,
        other => {
            return Err(ValidationError::Invalid(format!("unknown job kind {other:?}")).into());
        }
    };
    authorize_data_action(&state.pool, user, &job.doctype, action).await
}

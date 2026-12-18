use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRef, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::Value;
use serde::Deserialize;

use crate::store::DocStore;
use crate::types::{ListParams, ListRequest};

use super::{ApiState, error_response};

/// The optional optimistic-concurrency precondition carried by the write
/// routes. A missing value keeps the last-write-wins behaviour; a present one is
/// the `modified` the caller read.
#[derive(Debug, Default, Deserialize)]
pub(super) struct VersionQuery {
    #[serde(default)]
    expected_version: Option<String>,
}

pub(super) async fn list(
    State(state): State<Arc<ApiState>>,
    Path(doctype): Path<String>,
    Query(params): Query<ListParams>,
) -> Response {
    match DocStore::list(&state.pool, &doctype, &params).await {
        Ok(response) => Json(response).into_response(),
        Err(e) => error_response(e),
    }
}

/// The one `/api/resource/{doctype}/list` handler. It always runs on the
/// authenticated router, so the caller is known and [`ListRequest::only_liked`]
/// can be resolved against `tab_like`.
pub(super) async fn list_requested_authed<S>(
    State(state): State<Arc<ApiState>>,
    user: AuthenticatedUser,
    Path(doctype): Path<String>,
    Json(req): Json<ListRequest>,
) -> Response
where
    Arc<ApiState>: FromRef<S>,
    ferris_auth::AuthState: FromRef<S>,
    S: Send + Sync,
{
    respond_list(&state, &doctype, &req, Some(&user.0.id)).await
}

async fn respond_list(
    state: &Arc<ApiState>,
    doctype: &str,
    req: &ListRequest,
    user: Option<&str>,
) -> Response {
    match DocStore::list_requested(&state.pool, doctype, req, user).await {
        Ok(response) => Json(response).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn get_one(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
) -> Response {
    match DocStore::get(&state.pool, &doctype, &name).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

/// `GET /api/resource/{doctype}/{name}/neighbors` — the previous/next docname in
/// list order, for the form's navigation controls.
pub(super) async fn neighbors(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
) -> Response {
    match DocStore::neighbors(&state.pool, &doctype, &name).await {
        Ok(neighbors) => Json(neighbors).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn create(
    State(state): State<Arc<ApiState>>,
    Path(doctype): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    match DocStore::create(&state.pool, &doctype, body).await {
        Ok(value) => (StatusCode::CREATED, Json(value)).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn update(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
    Query(version): Query<VersionQuery>,
    Json(body): Json<Value>,
) -> Response {
    match DocStore::update_with_version(
        &state.pool,
        &doctype,
        &name,
        body,
        version.expected_version.as_deref(),
    )
    .await
    {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

/// `PATCH /api/resource/{doctype}/{name}` — explicit partial write.
///
/// Same engine as `PUT` (hooks, validation, permissions), but the contract is a
/// field patch: only the supplied fields change and `name`/`owner`/`docstatus`
/// are refused. This is the REST equivalent of Frappe's `doc.db_set`.
pub(super) async fn patch(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    match DocStore::patch(&state.pool, &doctype, &name, body).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

/// The runtime lifecycle (`DELETE /api/doctype/{name}`) owns a `DocType` row:
/// the generic resource delete would remove only the metadata document and
/// leave the physical table and the registry entry behind. Refuse it with the
/// route that does the whole job instead of allowing an orphan.
fn reject_doctype_metadata_write(action: &str) -> Response {
    error_response(ferris_core::Error::Validation(
        ferris_core::ValidationError::Invalid(format!(
            "use {action} to change a DocType's lifecycle; the generic resource \
             route would leave its table and registry entry behind"
        )),
    ))
}

pub(super) async fn remove(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
    Query(version): Query<VersionQuery>,
) -> Response {
    if doctype == ferris_document::doctypes::DOCTYPE {
        return reject_doctype_metadata_write("DELETE /api/doctype/<name>");
    }
    match DocStore::delete_with_version(
        &state.pool,
        &doctype,
        &name,
        version.expected_version.as_deref(),
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn submit(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
    Query(version): Query<VersionQuery>,
) -> Response {
    match DocStore::set_docstatus_with_version(
        &state.pool,
        &doctype,
        &name,
        ferris_document::DocStatus::Submitted,
        version.expected_version.as_deref(),
    )
    .await
    {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn cancel(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
    Query(version): Query<VersionQuery>,
) -> Response {
    match DocStore::set_docstatus_with_version(
        &state.pool,
        &doctype,
        &name,
        ferris_document::DocStatus::Cancelled,
        version.expected_version.as_deref(),
    )
    .await
    {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn amend(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
) -> Response {
    match DocStore::amend(&state.pool, &doctype, &name).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn workflow_action(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name, action)): Path<(String, String, String)>,
    Query(version): Query<VersionQuery>,
    Json(_body): Json<Value>,
) -> Response {
    match DocStore::apply_workflow_action(
        &state.pool,
        &doctype,
        &name,
        &action,
        version.expected_version.as_deref(),
    )
    .await
    {
        Ok(value) => Json(value).into_response(),
        Err(e) => match &e {
            ferris_core::Error::Workflow(wf) => {
                let status = match wf {
                    ferris_core::WorkflowError::NotFound(_) => axum::http::StatusCode::NOT_FOUND,
                    ferris_core::WorkflowError::AlreadyExists(_)
                    | ferris_core::WorkflowError::InvalidTransition { .. } => {
                        axum::http::StatusCode::CONFLICT
                    }
                    _ => axum::http::StatusCode::BAD_REQUEST,
                };
                (
                    status,
                    Json(crate::types::ApiError::new(
                        status
                            .canonical_reason()
                            .unwrap_or("error")
                            .to_lowercase()
                            .replace(' ', "_"),
                        e.to_string(),
                    )),
                )
                    .into_response()
            }
            _ => error_response(e),
        },
    }
}

/// `POST /api/resource/{doctype}/restore/{token}` — restore a soft-deleted
/// document from `Deleted Document` while its original name is free.
pub(super) async fn restore(
    State(state): State<Arc<ApiState>>,
    Path((doctype, token)): Path<(String, String)>,
) -> Response {
    match DocStore::restore(&state.pool, &doctype, &token).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

/// `GET /api/single/{doctype}` — read the one document of a Single `DocType`,
/// creating it with its field defaults on first access.
pub(super) async fn get_single(
    State(state): State<Arc<ApiState>>,
    Path(doctype): Path<String>,
) -> Response {
    match DocStore::get_single(&state.pool, &doctype).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

/// `PUT /api/single/{doctype}` — save the one document of a Single `DocType`.
pub(super) async fn save_single(
    State(state): State<Arc<ApiState>>,
    Path(doctype): Path<String>,
    Query(version): Query<VersionQuery>,
    Json(body): Json<Value>,
) -> Response {
    match DocStore::save_single_with_version(
        &state.pool,
        &doctype,
        body,
        version.expected_version.as_deref(),
    )
    .await
    {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

/// `POST /api/resource/{doctype}/{name}/rename` — move a document's primary key.
pub(super) async fn rename(
    State(state): State<Arc<ApiState>>,
    Path((doctype, name)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    // The name is the physical table (`tab<name>`) and the registry key. A
    // rename through the generic route would leave both pointing at the old
    // name, so it is refused rather than half-applied. DocType names are
    // immutable by design (ADR 0001); recreate instead.
    if doctype == ferris_document::doctypes::DOCTYPE {
        return reject_doctype_metadata_write("the DocType builder");
    }
    let new_name = body
        .get("new_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match DocStore::rename(&state.pool, &doctype, &name, new_name).await {
        Ok(document) => Json(document).into_response(),
        Err(e) => error_response(e),
    }
}

//! `POST /api/doctype`, `PUT /api/doctype/{name}`, `DELETE
//! /api/doctype/{name}` and the builder catalogues: the Desk builder's server
//! half. The policy and the DDL live in [`crate::doctype_admin`]; these are the
//! thin HTTP wrappers.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_core::permissions::SYSTEM_MANAGER_ROLE;
use serde::Deserialize;

use super::{ApiState, error_response};
use ferris_schema::DoctypeMeta;

/// `?force=true` on the delete route.
#[derive(Debug, Default, Deserialize)]
pub(super) struct DeleteParams {
    #[serde(default)]
    force: bool,
}

/// `POST /api/doctype` — create a runtime `DocType`.
pub(super) async fn create(
    State(state): State<Arc<ApiState>>,
    Json(meta): Json<DoctypeMeta>,
) -> Response {
    let Some(user) = ferris_document::current_user() else {
        return (StatusCode::UNAUTHORIZED, "authentication required").into_response();
    };
    match crate::doctype_admin::create(&state.pool, &user, meta).await {
        Ok(meta) => (StatusCode::CREATED, Json(meta)).into_response(),
        Err(error) => error_response(error),
    }
}

/// `PUT /api/doctype/{name}` — edit a **custom** `DocType`.
pub(super) async fn update(
    State(state): State<Arc<ApiState>>,
    Path(name): Path<String>,
    Json(meta): Json<DoctypeMeta>,
) -> Response {
    let Some(user) = ferris_document::current_user() else {
        return (StatusCode::UNAUTHORIZED, "authentication required").into_response();
    };
    match crate::doctype_admin::update(&state.pool, &user, &name, meta).await {
        Ok(meta) => Json(meta).into_response(),
        Err(error) => error_response(error),
    }
}

/// `DELETE /api/doctype/{name}?force=true` — delete a **custom** `DocType`,
/// its table and its metadata.
///
/// Without `force` a non-empty table is refused; the report lists the documents
/// and metadata rows that disappeared.
pub(super) async fn delete(
    State(state): State<Arc<ApiState>>,
    Path(name): Path<String>,
    Query(params): Query<DeleteParams>,
) -> Response {
    let Some(user) = ferris_document::current_user() else {
        return (StatusCode::UNAUTHORIZED, "authentication required").into_response();
    };
    match crate::doctype_admin::delete(
        &state.pool,
        &user,
        &name,
        params.force,
        state.policy_path.as_deref(),
    )
    .await
    {
        Ok(report) => Json(report).into_response(),
        Err(error) => error_response(error),
    }
}

/// Whether the caller may read the builder catalogues.
///
/// The builder is a System Manager surface (`doctype_admin` create/update are
/// gated the same way), so the catalogues that drive it are too. A plain
/// authenticated user gets a 403 rather than a partial view of the schema.
/// `Some(response)` is the refusal; `None` means the read may continue.
fn may_read_catalogue() -> Option<Response> {
    let Some(user) = ferris_document::current_user() else {
        return Some((StatusCode::UNAUTHORIZED, "authentication required").into_response());
    };
    if !user.has_role(SYSTEM_MANAGER_ROLE) {
        return Some(error_response(ferris_core::Error::Authz(
            ferris_core::AuthzError::PermissionDenied {
                action: "read the DocType builder catalogue".to_string(),
                resource: "DocType".to_string(),
            },
        )));
    }
    None
}

/// `GET /api/doctype/fieldtypes` — the canonical fieldtype vocabulary.
///
/// Sourced from `ferris_schema::fieldtype::FIELDTYPES`, so the builder can
/// never offer a type the DDL generator does not know (or miss one it does).
pub(super) async fn fieldtypes() -> Response {
    if let Some(response) = may_read_catalogue() {
        return response;
    }
    Json(serde_json::json!({
        "fieldtypes": ferris_schema::fieldtype::describe(),
    }))
    .into_response()
}

/// `GET /api/doctype/modules` — the module names a new `DocType` can join.
///
/// Every registered `DocType` contributes its module, and so does every
/// workspace declaration (a workspace can name a module that has no `DocType`
/// yet). `Custom` is always present because it is the builder's default.
pub(super) async fn modules() -> Response {
    if let Some(response) = may_read_catalogue() {
        return response;
    }
    let mut modules: Vec<String> = ferris_schema::list_doctypes_metas()
        .iter()
        .map(|meta| meta.module.trim().to_string())
        .filter(|module| !module.is_empty())
        .collect();
    modules.extend(
        ferris_core::workspaces::registered_workspaces()
            .into_iter()
            .map(|workspace| workspace.module.trim().to_string())
            .filter(|module| !module.is_empty()),
    );
    modules.push("Custom".to_string());
    modules.sort();
    modules.dedup();
    Json(serde_json::json!({ "modules": modules })).into_response()
}

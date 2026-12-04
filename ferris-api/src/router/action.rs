//! HTTP routes for stored actions: the global list and the two run endpoints.
//!
//! All policy lives in [`crate::action`]; these handlers only authenticate,
//! extract the path/body and choose the status: a successful envelope is `200`,
//! an `ok: false` envelope (a denied `visible_if`/`enabled_if` or a method that
//! refused) is `409`, and a taxonomy error keeps its usual status.

use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_auth::AuthState;
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::Result;

use crate::action::{ActionOutcome, ActionRequest};

use super::{ApiState, RequestLocale, error_response};

/// `GET /api/actions` — the global action rows.
///
/// Same projection as `/api/doctype/actions/{doctype}`: the stored rows with
/// their display strings translated for the request locale, identifiers
/// untouched.
pub(super) async fn list_global(
    State(state): State<Arc<ApiState>>,
    RequestLocale(locale): RequestLocale,
) -> Response {
    match ferris_schema::registry::global_actions(&state.pool).await {
        Ok(mut actions) => {
            crate::action::localize_actions(&mut actions, &state.i18n, &locale);
            Json(serde_json::json!({ "actions": actions })).into_response()
        }
        Err(error) => error_response(error),
    }
}

/// `POST /api/action/{doctype}/{action}` — a document or collection action.
pub(super) async fn run_document<S>(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path((doctype, action)): Path<(String, String)>,
    Json(body): Json<ActionRequest>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    Arc<ApiState>: FromRef<S>,
    AuthState: FromRef<S>,
{
    respond(
        crate::action::execute_document(
            &state.pool,
            &state.methods,
            &user,
            &doctype,
            &action,
            body,
        )
        .await,
    )
}

/// `POST /api/action/global/{action}` — a global action.
pub(super) async fn run_global<S>(
    State(state): State<Arc<ApiState>>,
    AuthenticatedUser(user): AuthenticatedUser,
    Path(action): Path<String>,
    Json(body): Json<ActionRequest>,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    Arc<ApiState>: FromRef<S>,
    AuthState: FromRef<S>,
{
    respond(crate::action::execute_global(&state.pool, &state.methods, &user, &action, body).await)
}

fn respond(result: Result<ActionOutcome>) -> Response {
    match result {
        Ok(outcome) if outcome.ok => Json(outcome).into_response(),
        // A refused action is a state conflict, and the body is the same
        // envelope the Desk already renders for a successful run.
        Ok(outcome) => (StatusCode::CONFLICT, Json(outcome)).into_response(),
        Err(error) => error_response(error),
    }
}

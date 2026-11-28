//! `GET|PUT /api/auth/preferences` — the signed-in user's Desk preferences.
//!
//! The six columns live on the `User` `DocType` (`tab_preferences`/`section_desk`)
//! and are read and written through [`ferris_auth::UserStore`], so the engine
//! owns the column types and the store only touches preference keys. The routes
//! are mounted by the composition root behind the same session + CSRF gate as
//! `PUT /api/auth/language`: they are a self-service mutation of the caller's
//! own account.
//!
//! The wire envelope is:
//!
//! ```json
//! {
//!   "theme": "",
//!   "sidebar_preferences": {},
//!   "mobile_preferences": {},
//!   "view_preferences": {},
//!   "search_preferences": {},
//!   "tree_preferences": {}
//! }
//! ```
//!
//! `PUT` accepts a partial object with those keys; every unknown key is refused
//! and every `*_preferences` value must be a JSON object.

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_login::AuthSession;
use ferris_auth::DeskPreferencesPatch;
use ferris_auth::login::Backend;
use ferris_core::{Error, ValidationError};

use crate::SessionHandlers;

/// `GET /api/auth/preferences` — the caller's preferences, defaults included.
pub async fn get_desk_preferences(
    State(h): State<SessionHandlers>,
    auth_session: AuthSession<Backend>,
) -> Response {
    let Some(user) = auth_session.user().await else {
        return unauthorized("not signed in");
    };
    match h.user_store.desk_preferences(&user.id).await {
        Ok(preferences) => Json(preferences).into_response(),
        Err(error) => crate::router::error_response(error),
    }
}

/// `PUT /api/auth/preferences` — apply a partial patch and answer the full
/// envelope.
pub async fn put_desk_preferences(
    State(h): State<SessionHandlers>,
    auth_session: AuthSession<Backend>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let Some(user) = auth_session.user().await else {
        return unauthorized("not signed in");
    };
    let Json(body) = match body {
        Ok(body) => body,
        // A malformed body is the caller's input, so it keeps its message and
        // is delivered through the shared error taxonomy like every other 400.
        Err(rejection) => {
            return crate::router::error_response(Error::Validation(ValidationError::Invalid(
                rejection.body_text(),
            )));
        }
    };
    let patch = match DeskPreferencesPatch::from_json(body) {
        Ok(patch) => patch,
        Err(error) => return crate::router::error_response(error),
    };
    if let Err(error) = h.user_store.set_desk_preferences(&user.id, &patch).await {
        return crate::router::error_response(error);
    }
    match h.user_store.desk_preferences(&user.id).await {
        Ok(preferences) => Json(preferences).into_response(),
        Err(error) => crate::router::error_response(error),
    }
}

fn unauthorized(message: &str) -> Response {
    (StatusCode::UNAUTHORIZED, message.to_string()).into_response()
}

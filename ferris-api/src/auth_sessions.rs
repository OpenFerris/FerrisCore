//! Authenticated account self-service: the caller's sessions and password.
//!
//! * `GET /api/auth/sessions` — the signed-in account's live sessions, without
//!   the session credential itself (see [`ferris_auth::login::session_handle`]).
//! * `DELETE /api/auth/sessions/{id}` — revoke one of **the caller's own**
//!   sessions. Another account's session answers the same `404` as an unknown
//!   handle.
//! * `POST /api/auth/password` — change the password after proving the current
//!   one. The new hash invalidates the credential fingerprint every session is
//!   bound to, so the current session is re-stamped and every other session is
//!   deleted and announced to the realtime listener.
//!
//! The routes are mounted with the same CSRF gate as `logout` and the API-key
//! lifecycle: they mutate the caller's account. The handlers use
//! [`AuthenticatedUser`], so they work both for a cookie session and for a
//! verified API key; a key caller has no current session and "revoke the
//! others" means all of them.
//!
//! # What is never returned
//!
//! A `tower-sessions` id is the cookie value, i.e. a credential. The list
//! exposes a SHA-256 handle instead. The password body is redacted in `Debug`,
//! no handler logs it, and every response is `Cache-Control: no-store`.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use axum_login::AuthSession;
use chrono::{DateTime, Utc};
use ferris_auth::login::{Backend, SessionUser};
use ferris_auth::middleware::{AuthenticatedUser, notify_session_revoked};
use ferris_core::{AuthError, AuthzError, Error, ValidationError};
use serde::{Deserialize, Serialize};
use tower_sessions::Session;
use tracing::warn;

use crate::router::error_response;
use crate::session::{SessionHandlers, internal_failure, set_cookie};

/// One session row as the account's own `Security` screen renders it.
///
/// Every field is informational except `id`, which addresses the row in
/// `DELETE /api/auth/sessions/{id}`. The values that predate the metadata
/// columns may be `null`; the shape never changes.
#[derive(Debug, Serialize)]
pub struct SessionInfo {
    /// Opaque session handle, never the `tower-sessions` id.
    pub id: String,
    /// RFC 3339 instant the session was opened.
    pub created_at: Option<String>,
    /// RFC 3339 instant the record was last written.
    pub last_seen_at: Option<String>,
    /// Peer address recorded at login.
    pub ip: Option<String>,
    /// `User-Agent` recorded at login.
    pub user_agent: Option<String>,
    /// Whether this is the session behind the request.
    pub current: bool,
}

/// `POST /api/auth/password` body.
#[derive(Deserialize)]
pub struct ChangePasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

/// Neither password may appear in a formatted request.
impl std::fmt::Debug for ChangePasswordRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChangePasswordRequest")
            .field("current_password", &"<redacted>")
            .field("new_password", &"<redacted>")
            .finish()
    }
}

/// Mark every response of this module uncacheable: the body describes the
/// caller's devices and the body of a success carries nothing, but a shared
/// cache must never replay the list.
fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Unix seconds to RFC 3339, or `None` when the row predates the column.
fn timestamp(seconds: Option<i64>) -> Option<String> {
    seconds
        .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
        .map(|instant| instant.to_rfc3339())
}

/// A `400` naming the field the caller has to fix.
fn invalid(field: &str, message: &str) -> Response {
    error_response(Error::Validation(ValidationError::InvalidValue {
        field: field.to_string(),
        message: message.to_string(),
    }))
}

/// `GET /api/auth/sessions` — the caller's live sessions.
///
/// A caller authenticated with an API key has no cookie session, so no row is
/// marked `current`; the list still shows the account's browser sessions.
pub async fn list_sessions(
    State(h): State<SessionHandlers>,
    session: Session,
    user: AuthenticatedUser,
) -> Response {
    let Some(store) = h.session_store.as_ref() else {
        warn!("session list requested without a session store");
        return internal_failure();
    };
    let current = session
        .id()
        .map(|id| ferris_auth::login::session_handle(&id.to_string()));
    let summaries = match store.list_user_sessions(&user.0.id).await {
        Ok(summaries) => summaries,
        Err(error) => {
            warn!(%error, "could not list the account's sessions");
            return internal_failure();
        }
    };
    let sessions: Vec<SessionInfo> = summaries
        .into_iter()
        .map(|summary| SessionInfo {
            current: current.as_deref() == Some(summary.handle.as_str()),
            id: summary.handle,
            // A record written before the column existed has no creation
            // instant; the last write is the best honest answer, never a
            // fabricated `now`.
            created_at: timestamp(summary.created_at.or(summary.last_seen_at)),
            last_seen_at: timestamp(summary.last_seen_at),
            ip: summary.ip,
            user_agent: summary.user_agent,
        })
        .collect();
    no_store(Json(sessions).into_response())
}

/// `DELETE /api/auth/sessions/{id}` — revoke one of the caller's own sessions.
///
/// The `{id}` is the opaque handle returned by the list, not the cookie value.
/// Removing the current session also expires the cookie, which is a sign-out of
/// this browser; the other sessions stay untouched.
pub async fn delete_session(
    State(h): State<SessionHandlers>,
    Path(id): Path<String>,
    session: Session,
    user: AuthenticatedUser,
) -> Response {
    let Some(store) = h.session_store.as_ref() else {
        warn!("session revocation requested without a session store");
        return internal_failure();
    };
    match store.delete_user_session(&user.0.id, &id).await {
        Ok(Some(revoked)) => {
            notify_session_revoked(&user.0.id, Some(&revoked));
            if session.id().map(|id| id.to_string()).as_deref() == Some(revoked.as_str()) {
                // The row is gone; flushing the in-memory record makes
                // `tower-sessions` drop the cookie on this response too.
                let _ = session.flush().await;
                let mut response = StatusCode::NO_CONTENT.into_response();
                set_cookie(&mut response, &h.config.clear_cookie());
                return no_store(response);
            }
            no_store(StatusCode::NO_CONTENT.into_response())
        }
        Ok(None) => error_response(Error::Auth(AuthError::NotFound(format!("session {id}")))),
        Err(error) => {
            warn!(%error, "could not revoke the session");
            internal_failure()
        }
    }
}

/// `POST /api/auth/password` — change the signed-in account's password.
///
/// The current password is proved against the same backend login uses (so an
/// account with MFA still only has to repeat its password here: the second
/// factor is not a re-authentication for a session that already passed it).
/// The engine validates and hashes the new value with the deployment's policy;
/// this handler only adds the "different from the current one" rule.
///
/// A password change moves the credential fingerprint, which `axum-login`
/// compares on every request. The current session is therefore re-stamped with
/// the new fingerprint before the other sessions are deleted, so the caller is
/// not logged out by the operation it just requested.
pub async fn change_password(
    State(h): State<SessionHandlers>,
    auth_session: AuthSession<Backend>,
    session: Session,
    user: AuthenticatedUser,
    Json(req): Json<ChangePasswordRequest>,
) -> Response {
    if req.current_password.is_empty() {
        return invalid("current_password", "must not be empty");
    }
    if req.new_password.is_empty() {
        return invalid("new_password", "must not be empty");
    }
    let record = match h.user_store.login_record_by_id(&user.0.id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(Error::Auth(AuthError::InvalidCredentials)),
        Err(error) => return error_response(error),
    };
    // Prove the current password with the same path a login uses, including its
    // stale-hash rehash (a refusal here writes nothing).
    match auth_session
        .backend()
        .authenticate_record(record.clone(), &req.current_password)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            return error_response(Error::Authz(AuthzError::PermissionDenied {
                action: "change the password".to_string(),
                resource: "own account".to_string(),
            }));
        }
        Err(error) => {
            warn!(%error, "could not verify the current password");
            return internal_failure();
        }
    }
    // "New password must differ" is checked by verification, not string
    // comparison: the stored value is a salted hash, so equality of the
    // plaintexts is the only meaningful test.
    match auth_session
        .backend()
        .authenticate_record(record, &req.new_password)
        .await
    {
        Ok(Some(_)) => {
            return invalid("new_password", "must differ from the current password");
        }
        Ok(None) => {}
        Err(error) => {
            warn!(%error, "could not compare the new password");
            return internal_failure();
        }
    }
    let Some(store) = h.session_store.clone() else {
        warn!("password change requested without a session store");
        return internal_failure();
    };
    if let Err(error) = h
        .user_store
        .set_password(&user.0.id, &req.new_password)
        .await
    {
        // A policy refusal is a `Validation` error and becomes a `400` naming
        // the field; a storage failure becomes the generic `500`.
        return error_response(error);
    }
    // The hash changed, so the session fingerprint did too. Re-login the
    // *current* session with the fresh stamp so it survives its own password
    // change; `AuthSession::login` keeps the id because the session already
    // carries a hash.
    match h.user_store.login_record_by_id(&user.0.id).await {
        Ok(Some(updated)) => {
            let session_user =
                SessionUser::new(updated.user.to_user(), updated.session_auth_hash());
            if let Err(error) = auth_session.login(&session_user).await {
                warn!(%error, "could not re-stamp the current session after a password change");
            }
        }
        Ok(None) => warn!("the account disappeared while changing its password"),
        Err(error) => warn!(%error, "could not read back the account after a password change"),
    }
    let current = session.id().map(|id| id.to_string());
    match store
        .delete_other_user_sessions(&user.0.id, current.as_deref())
        .await
    {
        Ok(revoked) => {
            for id in revoked {
                notify_session_revoked(&user.0.id, Some(&id));
            }
        }
        Err(error) => {
            warn!(%error, "could not revoke the other sessions after a password change");
            return internal_failure();
        }
    }
    no_store(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A formatted request must never publish either password.
    #[test]
    fn the_request_debug_redacts_both_passwords() {
        let request = ChangePasswordRequest {
            current_password: "old-secret".to_string(),
            new_password: "new-secret".to_string(),
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains("old-secret"), "{debug}");
        assert!(!debug.contains("new-secret"), "{debug}");
    }

    /// The optional timestamps are RFC 3339 when known and `null` otherwise.
    #[test]
    fn timestamps_are_rfc3339_or_null() {
        assert_eq!(timestamp(None), None);
        assert_eq!(
            timestamp(Some(0)).as_deref(),
            Some("1970-01-01T00:00:00+00:00")
        );
    }
}

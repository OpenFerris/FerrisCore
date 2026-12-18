//! End-to-end contract for the account self-service endpoints:
//! `GET`/`DELETE /api/auth/sessions` and `POST /api/auth/password`.
//!
//! Every test drives the real router with the real `tower-sessions` +
//! `axum-login` layer, so the CSRF gate, the authentication extractor and the
//! store are exercised exactly as the server mounts them.

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use ferris_auth::UserType;
use tower::ServiceExt;

use super::harness::{TestState, app, test_state};

const PASSWORD: &str = "Harness-Password-123";
const NEW_PASSWORD: &str = "Harness-Password-456";

/// One login's cookie pair and CSRF token, as the browser would keep them.
#[derive(Clone)]
struct Login {
    cookie: String,
    csrf: String,
}

fn cookie_pair(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            let pair = value.split(';').next()?;
            pair.starts_with(&format!("{name}="))
                .then(|| pair.to_string())
        })
}

/// Create an account straight through the store, so the real Argon2 hash is
/// what the login and password endpoints verify.
async fn seed_account(state: &TestState, email: &str) -> String {
    crate::test_support::install_test_keyring();
    state
        .session
        .user_store
        .create(
            email,
            email,
            None,
            UserType::SystemUser,
            PASSWORD,
            &["System Manager".to_string()],
        )
        .await
        .expect("seed the account")
        .id
}

/// Post a login. The user agent is sent on purpose so the session list has
/// something to report.
async fn post_login(state: &TestState, email: &str, password: &str) -> (StatusCode, Option<Login>) {
    let body = serde_json::json!({ "username": email, "password": password }).to_string();
    let response = app(state)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::USER_AGENT, "ferris-test/1.0")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let cookie = cookie_pair(&headers, &state.auth.config.cookie_name);
    let csrf = headers
        .get(ferris_auth::CSRF_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let login = match (cookie, csrf) {
        (Some(cookie), Some(csrf)) => Some(Login { cookie, csrf }),
        _ => None,
    };
    (status, login)
}

/// Send one request. `csrf` is omitted to exercise the gate; `cookie` is `None`
/// for an unauthenticated call.
async fn send(
    state: &TestState,
    method: Method,
    uri: &str,
    login: Option<&Login>,
    csrf: bool,
    body: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(login) = login {
        builder = builder.header(header::COOKIE, login.cookie.clone());
        if csrf {
            builder = builder.header(ferris_auth::CSRF_HEADER, login.csrf.clone());
        }
    }
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app(state)
        .oneshot(
            builder
                .body(Body::from(body.unwrap_or_default().to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn list(state: &TestState, login: &Login) -> serde_json::Value {
    let (status, _, text) = send(
        state,
        Method::GET,
        "/api/auth/sessions",
        Some(login),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).expect("the session list is JSON")
}

/// The raw `tower-sessions` id behind a cookie, for assertions only.
fn raw_session_id(cookie: &str) -> String {
    cookie.split_once('=').expect("cookie pair").1.to_string()
}

/// The list only shows the caller's sessions, reports the metadata collected at
/// login, marks exactly one row as `current`, and publishes the opaque handle
/// instead of the cookie value.
#[tokio::test]
async fn the_list_shows_only_the_callers_sessions_and_never_the_token() {
    let state = test_state().await;
    seed_account(&state, "list-a@harness.local").await;
    seed_account(&state, "list-b@harness.local").await;

    let (status, first) = post_login(&state, "list-a@harness.local", PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let first = first.expect("the login opens a session");
    let (status, second) = post_login(&state, "list-a@harness.local", PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let second = second.expect("the second login opens a session");
    let (status, other) = post_login(&state, "list-b@harness.local", PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let other = other.expect("the other account logs in");

    let sessions = list(&state, &first).await;
    let rows = sessions.as_array().expect("the list is an array");
    assert_eq!(rows.len(), 2, "{sessions}");
    assert_eq!(
        rows.iter().filter(|row| row["current"] == true).count(),
        1,
        "{sessions}"
    );
    for row in rows {
        let id = row["id"].as_str().expect("every row has a handle");
        assert_ne!(id, raw_session_id(&first.cookie), "the token must not leak");
        assert_ne!(
            id,
            raw_session_id(&second.cookie),
            "the token must not leak"
        );
        assert_eq!(row["user_agent"], "ferris-test/1.0", "{sessions}");
        assert!(row["created_at"].is_string(), "{sessions}");
        assert!(row["last_seen_at"].is_string(), "{sessions}");
    }

    let sessions = list(&state, &other).await;
    assert_eq!(sessions.as_array().map(Vec::len), Some(1), "{sessions}");
}

/// Another account's handle is a `404`, exactly like an unknown one, and the
/// owner's session survives the attempt.
#[tokio::test]
async fn another_account_cannot_revoke_a_session() {
    let state = test_state().await;
    seed_account(&state, "owner@harness.local").await;
    seed_account(&state, "attacker@harness.local").await;
    let (_, owner) = post_login(&state, "owner@harness.local", PASSWORD).await;
    let owner = owner.expect("owner login");
    let (_, attacker) = post_login(&state, "attacker@harness.local", PASSWORD).await;
    let attacker = attacker.expect("attacker login");

    let sessions = list(&state, &owner).await;
    let handle = sessions[0]["id"].as_str().unwrap().to_string();

    let (status, _, text) = send(
        &state,
        Method::DELETE,
        &format!("/api/auth/sessions/{handle}"),
        Some(&attacker),
        true,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    assert_eq!(list(&state, &owner).await.as_array().map(Vec::len), Some(1));

    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/session",
        Some(&owner),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the owner's session is still live");
}

/// Revoking one of the caller's own sessions removes exactly that row; its
/// cookie stops authenticating and the other session keeps working.
#[tokio::test]
async fn revoking_one_session_leaves_the_others() {
    let state = test_state().await;
    seed_account(&state, "revoke@harness.local").await;
    let (_, first) = post_login(&state, "revoke@harness.local", PASSWORD).await;
    let first = first.expect("first login");
    let (_, second) = post_login(&state, "revoke@harness.local", PASSWORD).await;
    let second = second.expect("second login");

    let sessions = list(&state, &first).await;
    let current = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["current"] == true)
        .expect("the current row is listed");
    let current_handle = current["id"].as_str().unwrap().to_string();
    let other_handle = sessions
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_string())
        .find(|id| *id != current_handle)
        .expect("the other session is listed");

    let (status, _, text) = send(
        &state,
        Method::DELETE,
        &format!("/api/auth/sessions/{other_handle}"),
        Some(&first),
        true,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");

    assert_eq!(list(&state, &first).await.as_array().map(Vec::len), Some(1));
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/session",
        Some(&second),
        false,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the revoked session no longer authenticates"
    );
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/session",
        Some(&first),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the caller's session is untouched");
}

/// Revoking the current session signs this browser out and expires its cookie.
#[tokio::test]
async fn revoking_the_current_session_clears_the_cookie() {
    let state = test_state().await;
    seed_account(&state, "revoke-current@harness.local").await;
    let (_, login) = post_login(&state, "revoke-current@harness.local", PASSWORD).await;
    let login = login.expect("login");

    let sessions = list(&state, &login).await;
    let handle = sessions[0]["id"].as_str().unwrap().to_string();
    let (status, headers, text) = send(
        &state,
        Method::DELETE,
        &format!("/api/auth/sessions/{handle}"),
        Some(&login),
        true,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    assert!(
        headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.contains("Max-Age=0")),
        "the signed-out browser must lose its cookie"
    );
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/session",
        Some(&login),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// The wrong current password is refused and changes nothing.
#[tokio::test]
async fn a_password_change_rejects_the_wrong_current_password() {
    let state = test_state().await;
    let id = seed_account(&state, "wrong-current@harness.local").await;
    let (_, login) = post_login(&state, "wrong-current@harness.local", PASSWORD).await;
    let login = login.expect("login");
    let before = state
        .session
        .user_store
        .login_record_by_id(&id)
        .await
        .unwrap()
        .unwrap()
        .password_hash;

    let body = serde_json::json!({
        "current_password": "not-the-current-password",
        "new_password": NEW_PASSWORD,
    })
    .to_string();
    let (status, _, text) = send(
        &state,
        Method::POST,
        "/api/auth/password",
        Some(&login),
        true,
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    let after = state
        .session
        .user_store
        .login_record_by_id(&id)
        .await
        .unwrap()
        .unwrap()
        .password_hash;
    assert_eq!(before, after, "a refused change must not touch the hash");
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/session",
        Some(&login),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// A successful change stores a new hash, keeps the current session and revokes
/// every other one; the new password logs in and the old one does not.
#[tokio::test]
async fn a_password_change_updates_the_hash_and_keeps_only_the_current_session() {
    let state = test_state().await;
    let id = seed_account(&state, "change@harness.local").await;
    let (_, other) = post_login(&state, "change@harness.local", PASSWORD).await;
    let other = other.expect("first login");
    let (_, current) = post_login(&state, "change@harness.local", PASSWORD).await;
    let current = current.expect("second login");
    let before = state
        .session
        .user_store
        .login_record_by_id(&id)
        .await
        .unwrap()
        .unwrap()
        .password_hash;

    let body = serde_json::json!({
        "current_password": PASSWORD,
        "new_password": NEW_PASSWORD,
    })
    .to_string();
    let (status, _, text) = send(
        &state,
        Method::POST,
        "/api/auth/password",
        Some(&current),
        true,
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");

    let after = state
        .session
        .user_store
        .login_record_by_id(&id)
        .await
        .unwrap()
        .unwrap()
        .password_hash;
    assert_ne!(before, after, "the password must be re-hashed");

    // The session that asked survives; the other one was revoked.
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/session",
        Some(&current),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the current session must survive");
    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/session",
        Some(&other),
        false,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the other session must be revoked"
    );
    assert_eq!(
        list(&state, &current).await.as_array().map(Vec::len),
        Some(1)
    );

    // The new credential works; the old one is refused.
    let (status, _) = post_login(&state, "change@harness.local", PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = post_login(&state, "change@harness.local", NEW_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
}

/// The same password is refused before the write, and an empty value is a
/// validation error rather than a `500`.
#[tokio::test]
async fn a_password_change_refuses_the_same_or_an_empty_password() {
    let state = test_state().await;
    seed_account(&state, "same-password@harness.local").await;
    let (_, login) = post_login(&state, "same-password@harness.local", PASSWORD).await;
    let login = login.expect("login");

    for (current, new) in [
        (PASSWORD, PASSWORD),
        (PASSWORD, ""),
        ("", NEW_PASSWORD),
        // The store's policy owns the minimum length; the endpoint must surface
        // it as a client error, not a 500.
        (PASSWORD, "short"),
    ] {
        let body = serde_json::json!({
            "current_password": current,
            "new_password": new,
        })
        .to_string();
        let (status, _, text) = send(
            &state,
            Method::POST,
            "/api/auth/password",
            Some(&login),
            true,
            Some(&body),
        )
        .await;
        assert!(
            status.is_client_error(),
            "expected a client error, got {status}: {text}"
        );
    }
}

/// Authentication and CSRF gates: no cookie is `401`, a mutation without the
/// session token is `403`, and the `GET` needs no token.
#[tokio::test]
async fn the_endpoints_require_auth_and_csrf() {
    let state = test_state().await;
    seed_account(&state, "gates@harness.local").await;
    let (_, login) = post_login(&state, "gates@harness.local", PASSWORD).await;
    let login = login.expect("login");

    let (status, _, _) = send(&state, Method::GET, "/api/auth/sessions", None, false, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = send(
        &state,
        Method::GET,
        "/api/auth/sessions",
        Some(&login),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a GET needs no CSRF token");

    let (status, _, _) = send(
        &state,
        Method::DELETE,
        "/api/auth/sessions/whatever",
        Some(&login),
        false,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a DELETE needs the token");

    let body = serde_json::json!({
        "current_password": PASSWORD,
        "new_password": NEW_PASSWORD,
    })
    .to_string();
    let (status, _, _) = send(
        &state,
        Method::POST,
        "/api/auth/password",
        Some(&login),
        false,
        Some(&body),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a POST needs the token");
}

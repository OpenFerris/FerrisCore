//! `GET|PUT /api/auth/preferences`: defaults, partial writes, validation and
//! the session + CSRF gate.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::json;
use tower::ServiceExt;

use super::harness::{app, login_as, request, test_state};

fn defaults() -> serde_json::Value {
    json!({
        "theme": "",
        "sidebar_preferences": {},
        "mobile_preferences": {},
        "view_preferences": {},
        "search_preferences": {},
        "tree_preferences": {},
    })
}

#[tokio::test]
async fn a_signed_in_user_reads_the_default_envelope() {
    let state = test_state().await;
    let (status, text) = request(
        app(&state),
        Method::GET,
        "/api/auth/preferences",
        None,
        &state,
        &["User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body, defaults());
}

#[tokio::test]
async fn a_partial_write_answers_and_persists_the_full_envelope() {
    let state = test_state().await;
    let body = json!({
        "theme": "dark",
        "sidebar_preferences": { "collapsed": true },
        "tree_preferences": { "open": ["A"] },
    })
    .to_string();
    let (status, text) = request(
        app(&state),
        Method::PUT,
        "/api/auth/preferences",
        Some(body),
        &state,
        &["User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["theme"], json!("dark"));
    assert_eq!(body["sidebar_preferences"], json!({ "collapsed": true }));
    assert_eq!(body["tree_preferences"], json!({ "open": ["A"] }));
    assert_eq!(body["mobile_preferences"], json!({}));

    // A second read returns the stored values, not a handler echo.
    let (status, text) = request(
        app(&state),
        Method::GET,
        "/api/auth/preferences",
        None,
        &state,
        &["User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let stored: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(stored["theme"], json!("dark"));
    assert_eq!(stored["tree_preferences"], json!({ "open": ["A"] }));
}

#[tokio::test]
async fn invalid_types_unknown_keys_and_oversize_objects_are_bad_requests() {
    let state = test_state().await;
    for body in [
        json!({ "sidebar_preferences": [] }),
        json!({ "mobile_preferences": "nope" }),
        json!({ "theme": 7 }),
        json!({ "not_a_preference": {} }),
        json!({ "view_preferences": { "blob": "x".repeat(70 * 1024) } }),
    ] {
        let (status, text) = request(
            app(&state),
            Method::PUT,
            "/api/auth/preferences",
            Some(body.to_string()),
            &state,
            &["User"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {text}");
        let error: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(error["error"], json!("bad_request"));
        assert!(
            error["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{body}: {text}"
        );
    }

    // A syntactically malformed body keeps the taxonomy too.
    let (status, text) = request(
        app(&state),
        Method::PUT,
        "/api/auth/preferences",
        Some("{".to_string()),
        &state,
        &["User"],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    let error: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(error["error"], json!("bad_request"));
}

#[tokio::test]
async fn the_endpoint_requires_a_session_and_the_csrf_token() {
    let state = test_state().await;

    let response = app(&state)
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/auth/preferences")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let login = login_as(&state, &["User"]).await;
    let response = app(&state)
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/auth/preferences")
                .header(header::COOKIE, login.cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "a cookie mutation without the session CSRF token is stopped at the gate"
    );
}

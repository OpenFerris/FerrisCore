//! `GET /api/auth/password-policy`: a read-only projection of the configured
//! minimum score. The Security screen explains the policy with these numbers;
//! it has no write verb and no second store.

use axum::http::{Method, StatusCode};

use super::harness::{app, request, test_state};

#[tokio::test]
async fn password_policy_is_readable_and_reports_the_score_scale() {
    let state = test_state().await;
    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/auth/password-policy",
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let policy: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(policy["min_score"].is_u64(), "{policy}");
    assert_eq!(policy["max_score"], 4);
    assert!(policy["min_score"].as_u64().unwrap_or(u64::MAX) <= 4);
}

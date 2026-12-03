//! Link existence over HTTP: a body that points at a missing document is a
//! `422`, and a present one creates the row.

use axum::http::{Method, StatusCode};

use super::harness::{app, request, test_state};

const TARGET: &str = "RouterLinkTarget";
const SOURCE: &str = "RouterLinkSource";

fn register_doctypes() {
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: TARGET.to_string(),
        module: "Test".to_string(),
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: SOURCE.to_string(),
        module: "Test".to_string(),
        fields: vec![
            ferris_schema::FieldMeta::data("title"),
            ferris_schema::FieldMeta::link("customer", TARGET),
        ],
        ..Default::default()
    });
}

fn ambient_admin() -> ferris_auth::User {
    let mut user =
        ferris_auth::User::system_user("link-admin".to_string(), "Link Admin".to_string());
    user.id = "link-admin".to_string();
    user.roles = vec!["System Manager".to_string()];
    user
}

async fn post(
    state: &super::harness::TestState,
    doctype: &str,
    body: serde_json::Value,
) -> (StatusCode, String) {
    request(
        app(state),
        Method::POST,
        &format!("/api/resource/{doctype}"),
        Some(body.to_string()),
        state,
        &["System Manager"],
    )
    .await
}

#[tokio::test]
async fn a_post_with_a_missing_link_is_422_and_a_present_one_creates() {
    register_doctypes();
    let state = test_state().await;

    ferris_document::with_user(Some(ambient_admin()), async {
        let (status, body) = post(
            &state,
            TARGET,
            serde_json::json!({ "name": "T-1", "title": "target" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        let (status, body) = post(
            &state,
            SOURCE,
            serde_json::json!({ "title": "bad", "customer": "MISSING" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains("customer"), "{body}");
        assert!(body.contains("MISSING"), "{body}");

        let (status, body) = post(
            &state,
            SOURCE,
            serde_json::json!({ "title": "ok", "customer": "T-1" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    })
    .await;
}

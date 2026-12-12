//! Wave 0 regression: the two bulk write routes must check the right.
//!
//! `bulk-update` re-creates existing documents, so it needs `write`, not
//! `import`. `bulk-delete` used to extract no user and call no gate at all: any
//! authenticated caller could delete any `DocType`. These tests drive the HTTP
//! surface as a real logged-in user whose role row grants only one right.

use axum::http::{Method, StatusCode};
use ferris_auth::User;

use super::harness::{app, request, test_state};

const DOCTYPE: &str = "BulkAuthzDoc";
const WRITER: &str = "Bulk Authz Writer";
const DELETER: &str = "Bulk Authz Deleter";
const READER: &str = "Bulk Authz Reader";

fn register_doctype() {
    use ferris_core::permissions::PermissionRule;
    use ferris_schema::{DoctypeMeta, FieldMeta};

    ferris_schema::register_doctype(
        DoctypeMeta::new(DOCTYPE, "Test")
            .field(FieldMeta::data("title"))
            .permissions(vec![
                PermissionRule {
                    role: WRITER.into(),
                    read: true,
                    write: true,
                    ..Default::default()
                },
                PermissionRule {
                    role: DELETER.into(),
                    read: true,
                    delete: true,
                    ..Default::default()
                },
                PermissionRule {
                    role: READER.into(),
                    read: true,
                    ..Default::default()
                },
            ]),
    );
}

fn ambient(role: &str) -> User {
    let mut user = User::system_user(format!("{role}@ambient.local"), role.to_string());
    user.roles = vec![role.to_string()];
    user
}

async fn install(state: &super::harness::TestState) -> crate::test_support::EngineScope {
    let scope = crate::test_support::engine_scope();
    crate::authz::install_policies_with_role_permissions(&state.api.pool, None)
        .await
        .expect("the fixture policy installs");
    scope
}

async fn seed(state: &super::harness::TestState, names: &[&str]) {
    ferris_document::with_user(Some(ambient("System Manager")), async {
        for name in names {
            let mut doc = ferris_core::Map::new();
            doc.insert("name".to_string(), ferris_core::Value::from(*name));
            doc.insert("title".to_string(), ferris_core::Value::from("seed"));
            crate::store::DocStore::create(
                &state.api.pool,
                DOCTYPE,
                ferris_core::Value::Object(doc),
            )
            .await
            .expect("seed as admin");
        }
    })
    .await;
}

#[tokio::test]
async fn bulk_update_needs_write_not_import() {
    register_doctype();
    let state = test_state().await;
    let _guard = install(&state).await;
    seed(&state, &["BA-1", "BA-2"]).await;

    let body = serde_json::json!({
        "names": ["BA-1"],
        "values": { "title": "changed by writer" }
    })
    .to_string();

    // A reader has no `write`: the update is refused.
    let (status, text) = ferris_document::with_user(Some(ambient(READER)), async {
        request(
            app(&state),
            Method::POST,
            &format!("/api/data/bulk-update/{DOCTYPE}"),
            Some(body.clone()),
            &state,
            &[READER],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // The writer role grants `write`, so the same request succeeds and the
    // document really changed.
    let (status, text) = ferris_document::with_user(Some(ambient(WRITER)), async {
        request(
            app(&state),
            Method::POST,
            &format!("/api/data/bulk-update/{DOCTYPE}"),
            Some(body),
            &state,
            &[WRITER],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");

    ferris_document::with_user(Some(ambient("System Manager")), async {
        let doc = crate::store::DocStore::get(&state.api.pool, DOCTYPE, "BA-1")
            .await
            .expect("read back");
        assert_eq!(
            doc.get("title").and_then(|value| value.as_str()),
            Some("changed by writer")
        );
    })
    .await;
}

#[tokio::test]
async fn bulk_delete_needs_the_delete_right() {
    register_doctype();
    let state = test_state().await;
    let _guard = install(&state).await;
    seed(&state, &["BD-1", "BD-2"]).await;

    let body = serde_json::json!({ "names": ["BD-1"] }).to_string();

    // A read-only caller cannot delete anything.
    let (status, text) = ferris_document::with_user(Some(ambient(READER)), async {
        request(
            app(&state),
            Method::POST,
            &format!("/api/data/bulk-delete/{DOCTYPE}"),
            Some(body.clone()),
            &state,
            &[READER],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");

    // The document is still there: a rejected request changed nothing.
    ferris_document::with_user(Some(ambient("System Manager")), async {
        crate::store::DocStore::get(&state.api.pool, DOCTYPE, "BD-1")
            .await
            .expect("the refused delete kept the document");
    })
    .await;

    // The role with `delete` can.
    let (status, text) = ferris_document::with_user(Some(ambient(DELETER)), async {
        request(
            app(&state),
            Method::POST,
            &format!("/api/data/bulk-delete/{DOCTYPE}"),
            Some(body),
            &state,
            &[DELETER],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");

    ferris_document::with_user(Some(ambient("System Manager")), async {
        let missing = crate::store::DocStore::get(&state.api.pool, DOCTYPE, "BD-1").await;
        assert!(missing.is_err(), "the authorized delete removed BD-1");
    })
    .await;
}

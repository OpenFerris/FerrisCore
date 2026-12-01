//! C2: `Import`/`Export` are enforced on the bulk data routes.
//!
//! The role policy alone cannot prove this: `doc_type_policy` suppresses a
//! right when the DocType capability is off, and the handler rechecks the same
//! capability. These tests exercise the HTTP surface with a DocType that
//! declares both capabilities and distinct roles.

use axum::http::{Method, StatusCode};
use ferris_auth::User;

use super::harness::{app, request, test_state};

const DOCTYPE: &str = "DataFlagDoc";
const NO_CAP_DOCTYPE: &str = "DataFlagNoCapDoc";
const ROWS_IMPORTER: &str = "Data Flag Importer";
const ROWS_EXPORTER: &str = "Data Flag Exporter";
const ROWS_READER: &str = "Data Flag Reader";

fn register_flags_doctype() {
    use ferris_core::permissions::PermissionRule;
    use ferris_schema::{DoctypeMeta, FieldMeta};

    ferris_schema::register_doctype(
        DoctypeMeta::new(DOCTYPE, "Test")
            .field(FieldMeta::data("title"))
            .allow_import()
            .allow_export()
            .permissions(vec![
                PermissionRule {
                    role: ROWS_IMPORTER.into(),
                    read: true,
                    create: true,
                    write: true,
                    import: true,
                    ..Default::default()
                },
                PermissionRule {
                    role: ROWS_EXPORTER.into(),
                    read: true,
                    export: true,
                    ..Default::default()
                },
                PermissionRule {
                    role: ROWS_READER.into(),
                    read: true,
                    ..Default::default()
                },
            ]),
    );

    // Same export right, but the DocType capability is off: the handler must
    // deny a non-superuser even though the role row grants `export`.
    ferris_schema::register_doctype(
        DoctypeMeta::new(NO_CAP_DOCTYPE, "Test")
            .field(FieldMeta::data("title"))
            .permissions(vec![PermissionRule {
                role: ROWS_EXPORTER.into(),
                read: true,
                export: true,
                ..Default::default()
            }]),
    );
}

fn ambient(role: &str) -> User {
    let mut user = User::system_user(format!("{role}@ambient.local"), role.to_string());
    user.roles = vec![role.to_string()];
    user
}

/// Install the fixture policies inside a process-wide engine scope.
///
/// The engine is process-wide: without the scope, another test installs its
/// own policies between this call and the assertion, and the request reads that
/// engine instead of this one. The scope also restores the previous engine and
/// clears the `User Permission` snapshot on drop.
async fn install(state: &super::harness::TestState) -> crate::test_support::EngineScope {
    let scope = crate::test_support::engine_scope();
    crate::authz::install_policies_with_role_permissions(&state.api.pool, None)
        .await
        .expect("the fixture policy installs");
    scope
}

#[tokio::test]
async fn export_requires_the_export_flag() {
    register_flags_doctype();
    let state = test_state().await;
    let _guard = install(&state).await;

    ferris_document::with_user(Some(ambient("System Manager")), async {
        crate::store::DocStore::create(
            &state.api.pool,
            DOCTYPE,
            ferris_core::value!({"name": "DF-1", "title": "one"}),
        )
        .await
        .expect("seed as admin");
    })
    .await;

    let (status, body) = ferris_document::with_user(Some(ambient(ROWS_READER)), async {
        request(
            app(&state),
            Method::GET,
            &format!("/api/data/export/{DOCTYPE}?format=json"),
            None,
            &state,
            &[ROWS_READER],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = ferris_document::with_user(Some(ambient(ROWS_EXPORTER)), async {
        request(
            app(&state),
            Method::GET,
            &format!("/api/data/export/{DOCTYPE}?format=json"),
            None,
            &state,
            &[ROWS_EXPORTER],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("DF-1"), "{body}");
}

/// C7: a `Page` is a DocType like any other, so a role granted `read` through
/// the Role Permission Manager can open it while a role without the row gets
/// `403`. `System Manager` keeps the declaration's blanket grant.
#[tokio::test]
async fn a_page_is_readable_by_the_role_the_manager_grants() {
    ferris_schema::register_doctype(ferris_schema::doctypes::page_meta());
    let state = test_state().await;

    let store = ferris_auth::docperm::DocPermStore::new(state.api.pool.clone());
    store.init().await.unwrap();
    store
        .upsert(&ferris_auth::docperm::DocPermRow {
            doctype: "Page".to_string(),
            role: "Page Reader".to_string(),
            read: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let _guard = install(&state).await;

    ferris_document::with_user(Some(ambient("System Manager")), async {
        crate::store::DocStore::create(
            &state.api.pool,
            "Page",
            ferris_core::value!({"name": "welcome", "title": "Welcome"}),
        )
        .await
        .expect("seed the page as admin");
    })
    .await;

    let (status, body) = ferris_document::with_user(Some(ambient("Page Reader")), async {
        request(
            app(&state),
            Method::GET,
            "/api/resource/Page/welcome",
            None,
            &state,
            &["Page Reader"],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = ferris_document::with_user(Some(ambient("Reader")), async {
        request(
            app(&state),
            Method::GET,
            "/api/resource/Page/welcome",
            None,
            &state,
            &["Reader"],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// The DocType capability is a second gate: a role row with `export` still
/// cannot export a DocType whose `allow_export` is off. A superuser keeps the
/// administrative bypass.
#[tokio::test]
async fn export_respects_the_doctype_capability() {
    register_flags_doctype();
    let state = test_state().await;
    let _guard = install(&state).await;

    ferris_document::with_user(Some(ambient("System Manager")), async {
        crate::store::DocStore::create(
            &state.api.pool,
            NO_CAP_DOCTYPE,
            ferris_core::value!({"name": "NC-1", "title": "one"}),
        )
        .await
        .expect("seed as admin");
    })
    .await;

    let (status, body) = ferris_document::with_user(Some(ambient(ROWS_EXPORTER)), async {
        request(
            app(&state),
            Method::GET,
            &format!("/api/data/export/{NO_CAP_DOCTYPE}?format=json"),
            None,
            &state,
            &[ROWS_EXPORTER],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = ferris_document::with_user(Some(ambient("System Manager")), async {
        request(
            app(&state),
            Method::GET,
            &format!("/api/data/export/{NO_CAP_DOCTYPE}?format=json"),
            None,
            &state,
            &["System Manager"],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn import_and_bulk_update_require_the_import_flag() {
    register_flags_doctype();
    let state = test_state().await;
    let _guard = install(&state).await;

    let body = serde_json::json!({
        "rows": [{"name": "DF-2", "title": "two"}],
        "mode": "insert",
    })
    .to_string();
    let (status, response) = ferris_document::with_user(Some(ambient(ROWS_READER)), {
        let body = body.clone();
        async {
            request(
                app(&state),
                Method::POST,
                &format!("/api/data/import/{DOCTYPE}"),
                Some(body),
                &state,
                &[ROWS_READER],
            )
            .await
        }
    })
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{response}");

    let (status, response) = ferris_document::with_user(Some(ambient(ROWS_IMPORTER)), {
        let body = body.clone();
        async {
            request(
                app(&state),
                Method::POST,
                &format!("/api/data/import/{DOCTYPE}"),
                Some(body),
                &state,
                &[ROWS_IMPORTER],
            )
            .await
        }
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");

    let bulk = serde_json::json!({
        "names": ["DF-2"],
        "values": {"title": "renamed"},
    })
    .to_string();
    let (status, response) = ferris_document::with_user(Some(ambient(ROWS_READER)), {
        let bulk = bulk.clone();
        async {
            request(
                app(&state),
                Method::POST,
                &format!("/api/data/bulk-update/{DOCTYPE}"),
                Some(bulk),
                &state,
                &[ROWS_READER],
            )
            .await
        }
    })
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{response}");

    let (status, response) = ferris_document::with_user(Some(ambient(ROWS_IMPORTER)), {
        let bulk = bulk.clone();
        async {
            request(
                app(&state),
                Method::POST,
                &format!("/api/data/bulk-update/{DOCTYPE}"),
                Some(bulk),
                &state,
                &[ROWS_IMPORTER],
            )
            .await
        }
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(response.contains("\"updated\":1"), "{response}");
}

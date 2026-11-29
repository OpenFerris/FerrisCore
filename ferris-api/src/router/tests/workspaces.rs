//! The workspace page and aggregate routes over the real router.
#![allow(clippy::large_futures)] // The test drives the real router stack.

use axum::http::{Method, StatusCode};
use ferris_core::Value;
use ferris_document::{DocumentEngine, EngineContext, with_user};

use super::harness::{app, login_as, request, test_state};

/// The production catalog registers these at boot; the route test writes a row
/// through the engine, so it needs the same metadata.
fn register_workspace_metas() {
    ferris_schema::register_doctype(ferris_schema::doctypes::workspace_meta());
    ferris_schema::register_doctype(ferris_schema::doctypes::workspace_link_meta());
    ferris_schema::register_doctype(ferris_schema::doctypes::workspace_shortcut_meta());
    ferris_schema::register_doctype(ferris_schema::doctypes::workspace_chart_meta());
    ferris_schema::register_doctype(ferris_schema::doctypes::workspace_number_card_meta());
    ferris_schema::register_doctype(ferris_schema::doctypes::workspace_quick_list_meta());
    ferris_schema::register_doctype(ferris_schema::doctypes::workspace_custom_block_meta());
    let mut roles = ferris_schema::DoctypeMeta::new("Has Role", "Build").child_table();
    roles.fields.push(ferris_schema::FieldMeta {
        fieldname: "role".into(),
        fieldtype: "Link".into(),
        options: Some("Role".into()),
        ..Default::default()
    });
    ferris_schema::register_doctype(roles);
}

async fn seed_page(
    pool: ferris_db::Db,
    name: &str,
    public: bool,
    standard: bool,
    for_user: Option<&str>,
    owner: &str,
) {
    let meta = ferris_schema::get_doctype("Workspace");
    let mut ctx = EngineContext::new("Workspace", "");
    ctx.meta = meta.as_deref();
    ctx.allow_anonymous = true;
    let body = Value::from_json(serde_json::json!({
        "name": name,
        "label": name,
        "title": name,
        "module": "Build",
        "type": "Workspace",
        "public": public,
        "standard": standard,
        "for_user": for_user,
        "links": [
            {"idx": 1, "type": "Link", "label": "Output", "link_type": "DocType",
             "link_to": "Output"},
        ],
    }));
    DocumentEngine::new(pool)
        // The DocType policy is installed by the composition root; in a route
        // test the owner shortcut is what authorises the harness user, so the
        // fixture is owned by that account.
        .create_owned_by(&ctx, owner, body)
        .await
        .expect("fixture page");
}

/// List, read, save and delete a page over HTTP, and prove the save reaches
/// `/api/modules` (the stale `content` bug).
#[tokio::test]
async fn workspace_pages_are_listed_read_saved_and_deleted() {
    register_workspace_metas();
    let state = test_state().await;
    login_as(&state, &["Desk User"]).await;
    let owner = state
        .session
        .user_store
        .find_by_login("desk_user@harness.local")
        .await
        .unwrap()
        .expect("the harness user exists after login")
        .id;
    seed_page(
        state.api.pool.clone(),
        "http-page",
        true,
        false,
        None,
        &owner,
    )
    .await;

    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/workspaces",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pages: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        pages
            .as_array()
            .unwrap()
            .iter()
            .any(|page| page["name"] == "http-page"),
        "{body}"
    );

    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/workspace/http-page",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(page["blocks"]["links"][0]["label"], "Output");

    // The read shape is also a valid write shape: `blocks`, `items`, `kind` and
    // `hidden` are derived, so a client may send the page back unchanged.
    let mut round_trip = page.clone();
    round_trip["label"] = serde_json::json!("Round Trip");
    let (status, body) = request(
        app(&state),
        Method::PUT,
        "/api/workspace/http-page",
        Some(round_trip.to_string()),
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let saved: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(saved["label"], "Round Trip");
    assert_eq!(saved["blocks"]["links"][0]["label"], "Output");

    let (status, body) = request(
        app(&state),
        Method::PUT,
        "/api/workspace/http-page",
        Some(
            serde_json::json!({
                "label": "HTTP Page",
                "links": [
                    {"idx": 1, "type": "Link", "label": "Input", "link_type": "DocType",
                     "link_to": "Input"},
                ],
            })
            .to_string(),
        ),
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let saved: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(saved["label"], "HTTP Page");
    assert_eq!(saved["blocks"]["links"][0]["label"], "Input");

    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/modules",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("HTTP Page"),
        "the save reaches the feed: {body}"
    );
    assert!(body.contains("Input"), "{body}");

    // `Delete` is not implied by `Write`; the DocType policy is installed by
    // the composition root, so the route test uses the administrator role.
    let (status, body) = request(
        app(&state),
        Method::DELETE,
        "/api/workspace/http-page",
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// The Desk form saves through `/api/resource/Workspace/{name}`; that path must
/// regenerate `content` too, or the sidebar keeps the old links.
#[tokio::test]
async fn the_generic_resource_save_regenerates_content() {
    register_workspace_metas();
    let state = test_state().await;
    login_as(&state, &["Desk User"]).await;
    let owner = state
        .session
        .user_store
        .find_by_login("desk_user@harness.local")
        .await
        .unwrap()
        .expect("the harness user exists after login")
        .id;
    seed_page(
        state.api.pool.clone(),
        "form-page",
        true,
        false,
        None,
        &owner,
    )
    .await;

    // The generic resource route authorises the ambient engine user, which the
    // production router binds; this harness does not, so the test scopes one
    // exactly as `document_routes` does. `prepare_write` (the subject here) is
    // the same either way.
    let mut ambient =
        ferris_auth::User::system_user("harness-admin".into(), "Harness Admin".into());
    ambient.roles = vec!["System Manager".into()];
    let (status, body) = with_user(
        Some(ambient),
        request(
            app(&state),
            Method::PUT,
            "/api/resource/Workspace/form-page",
            Some(
                serde_json::json!({
                    "label": "Form Page",
                    // Deliberately stale: the server must not trust it.
                    "content": "{\"name\":\"form-page\",\"label\":\"Old\",\"items\":[]}",
                    "links": [
                        {"idx": 1, "type": "Link", "label": "Fresh Link",
                         "link_type": "DocType", "link_to": "Output"},
                    ],
                })
                .to_string(),
            ),
            &state,
            &["System Manager"],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/modules",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Form Page"), "{body}");
    assert!(body.contains("Fresh Link"), "{body}");
    assert!(!body.contains("\"label\":\"Old\""), "{body}");
}

/// A standard page is re-seeded on boot: the generic delete must refuse it.
#[tokio::test]
async fn a_standard_page_cannot_be_deleted_over_http() {
    register_workspace_metas();
    let state = test_state().await;
    seed_page(
        state.api.pool.clone(),
        "standard-page",
        true,
        true,
        None,
        "owner@example.com",
    )
    .await;

    let (status, body) = request(
        app(&state),
        Method::DELETE,
        "/api/workspace/standard-page",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("standard"), "{body}");

    // And the generic resource route is guarded by the same check.
    let (status, body) = request(
        app(&state),
        Method::DELETE,
        "/api/resource/Workspace/standard-page",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// Reset reapplies the declared body in place: the row keeps its name and the
/// edit is gone.
#[tokio::test]
async fn reset_restores_the_declaration_over_http() {
    register_workspace_metas();
    ferris_core::workspaces::register_app_workspaces(
        "http-reset-owner",
        vec![],
        vec![ferris_core::workspaces::WorkspaceSpec {
            name: "reset-page".into(),
            label: "Declared Page".into(),
            module: "Build".into(),
            items: vec![ferris_core::workspaces::WorkspaceItemSpec::doctype(
                "Output",
            )],
            ..Default::default()
        }],
    );
    let state = test_state().await;
    login_as(&state, &["Desk User"]).await;
    let owner = state
        .session
        .user_store
        .find_by_login("desk_user@harness.local")
        .await
        .unwrap()
        .expect("the harness user exists after login")
        .id;
    seed_page(
        state.api.pool.clone(),
        "reset-page",
        true,
        true,
        None,
        &owner,
    )
    .await;

    let (status, body) = request(
        app(&state),
        Method::PUT,
        "/api/workspace/reset-page",
        Some(serde_json::json!({ "label": "Edited Page" }).to_string()),
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = request(
        app(&state),
        Method::POST,
        "/api/workspace/reset-page/reset",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(page["label"], "Declared Page");
    assert_eq!(page["name"], "reset-page");
    assert_eq!(page["standard"], true);
}

/// A page restricted to another user does not exist as far as this caller can
/// tell, on the page route or in the list.
#[tokio::test]
async fn a_private_page_is_not_served_to_another_user() {
    register_workspace_metas();
    let state = test_state().await;
    seed_page(
        state.api.pool.clone(),
        "private-page",
        false,
        false,
        Some("somebody-else@example.com"),
        "owner@example.com",
    )
    .await;

    let (status, _) = request(
        app(&state),
        Method::GET,
        "/api/workspace/private-page",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/workspaces",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("private-page"), "{body}");

    // And a write cannot confirm it either.
    let (status, _) = request(
        app(&state),
        Method::PUT,
        "/api/workspace/private-page",
        Some(serde_json::json!({ "label": "Hijacked" }).to_string()),
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = request(
        app(&state),
        Method::DELETE,
        "/api/workspace/private-page",
        None,
        &state,
        &["Desk User"],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The aggregate runs on the engine's list, so `Read` and the operator filters
/// apply; it answers one number instead of a page.
#[tokio::test]
async fn the_aggregate_route_sums_a_filtered_field() {
    let state = test_state().await;
    ferris_schema::register_doctype(
        ferris_schema::DoctypeMeta::new("Aggregate Probe", "Test")
            .field(ferris_schema::FieldMeta::int("qty").label("Qty"))
            .field(ferris_schema::FieldMeta::data("status").label("Status"))
            .permissions([ferris_schema::RolePermission::new("Desk User").read()]),
    );
    let meta = ferris_schema::get_doctype("Aggregate Probe");
    let mut ctx = EngineContext::new("Aggregate Probe", "");
    ctx.meta = meta.as_deref();
    ctx.allow_anonymous = true;
    let engine = DocumentEngine::new(state.api.pool.clone());
    for (name, qty, status) in [
        ("agg-1", 2_i64, "open"),
        ("agg-2", 3_i64, "open"),
        ("agg-3", 9_i64, "closed"),
    ] {
        engine
            .create(
                &ctx,
                Value::from_json(serde_json::json!({
                    "name": name,
                    "qty": qty,
                    "status": status,
                })),
            )
            .await
            .unwrap();
    }

    let (status, body) = request(
        app(&state),
        Method::POST,
        "/api/resource/Aggregate%20Probe/aggregate",
        Some(
            serde_json::json!({
                "operation": "sum",
                "field": "qty",
                "filters": [["status", "equals", "open"]],
            })
            .to_string(),
        ),
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["value"], serde_json::json!(5.0));
    assert_eq!(answer["count"], serde_json::json!(2));
    assert_eq!(answer["total"], serde_json::json!(2));

    let (status, body) = request(
        app(&state),
        Method::POST,
        "/api/resource/Aggregate%20Probe/aggregate",
        Some(
            serde_json::json!({ "operation": "count", "filters": { "status": "open" } })
                .to_string(),
        ),
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["value"], serde_json::json!(2.0));
}

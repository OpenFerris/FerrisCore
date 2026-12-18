//! `GET /api/search`: pages and saved reports are navigation targets, and the
//! endpoint returns them classified so the palette can group the result list.

use axum::http::{Method, StatusCode};

use super::harness::{app, request, test_state};

fn register_categories() {
    ferris_schema::register_doctype(ferris_schema::doctypes::page_meta());
    ferris_schema::register_doctype(ferris_schema::doctypes::report_meta());
}

fn admin() -> ferris_auth::User {
    let mut user =
        ferris_auth::User::system_user("admin@search.local".to_string(), "Admin".to_string());
    user.roles = vec!["System Manager".to_string()];
    user
}

#[tokio::test]
async fn search_returns_pages_and_reports_with_their_kind() {
    register_categories();
    let state = test_state().await;

    ferris_document::with_user(Some(admin()), async {
        crate::store::DocStore::create(
            &state.api.pool,
            "Page",
            ferris_core::value!({
                "name": "ZZ-SEARCH-PAGE",
                "page_name": "search-page",
                "title": "ZZ Search Page",
            }),
        )
        .await
        .expect("the page seeds");

        crate::store::DocStore::create(
            &state.api.pool,
            "Report",
            ferris_core::value!({
                "name": "ZZ-SEARCH-REPORT",
                "report_name": "ZZ Search Report",
                "report_type": "Query Report",
            }),
        )
        .await
        .expect("the report seeds");
    })
    .await;

    let (status, body) = ferris_document::with_user(Some(admin()), async {
        request(
            app(&state),
            Method::GET,
            "/api/search?q=ZZ-SEARCH",
            None,
            &state,
            &["System Manager"],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let hits: Vec<serde_json::Value> =
        serde_json::from_str(&body).unwrap_or_else(|error| panic!("{error}: {body}"));
    let page = hits
        .iter()
        .find(|hit| hit["name"] == "ZZ-SEARCH-PAGE")
        .unwrap_or_else(|| panic!("the page is missing from {body}"));
    assert_eq!(page["kind"], "page");
    assert!(page["route"].as_str().unwrap_or("").contains("/Page/"));

    let report = hits
        .iter()
        .find(|hit| hit["name"] == "ZZ-SEARCH-REPORT")
        .unwrap_or_else(|| panic!("the report is missing from {body}"));
    assert_eq!(report["kind"], "report");
}

#[tokio::test]
async fn a_role_without_read_gets_no_hits() {
    register_categories();
    let state = test_state().await;

    ferris_document::with_user(Some(admin()), async {
        crate::store::DocStore::create(
            &state.api.pool,
            "Page",
            ferris_core::value!({
                "name": "ZZ-HIDDEN-PAGE",
                "page_name": "hidden-page",
                "title": "ZZ Hidden Page",
            }),
        )
        .await
        .expect("the page seeds");
    })
    .await;

    // No DocPerm row grants this role `read` on `Page`; the engine filters the
    // row out, and the answer is an empty hit list rather than a leak.
    let mut nobody =
        ferris_auth::User::system_user("nobody@search.local".to_string(), "Nobody".to_string());
    nobody.roles = vec!["Search Nobody".to_string()];
    let (status, body) = ferris_document::with_user(Some(nobody), async {
        request(
            app(&state),
            Method::GET,
            "/api/search?q=ZZ-HIDDEN",
            None,
            &state,
            &["Search Nobody"],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let hits: Vec<serde_json::Value> =
        serde_json::from_str(&body).unwrap_or_else(|error| panic!("{error}: {body}"));
    assert!(
        hits.iter().all(|hit| hit["name"] != "ZZ-HIDDEN-PAGE"),
        "{body}"
    );
}

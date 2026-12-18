use axum::http::{Method, StatusCode};

use super::harness::{app, request, test_state};
use crate::method::MethodHandler;
use ferris_core::{Result as CoreResult, Value};

/// A Single `DocType` over HTTP: `GET`/`PUT /api/single/{doctype}` read and
/// upsert its one document, while the resource `POST` verb is rejected with
/// `405` because a Single cannot hold separate documents.
#[tokio::test]
async fn single_doctype_is_served_by_the_single_routes() {
    let state = test_state().await;
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: "Router Single Settings".to_string(),
        module: "Test".to_string(),
        is_single: true,
        fields: vec![ferris_schema::FieldMeta {
            fieldname: "company".to_string(),
            fieldtype: "Data".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    });

    // The production router scopes the authenticated user as the ambient
    // engine user (`bind_ambient_user`); this harness has to do the same or
    // every write fails closed. Mirror the identity the harness login opens.
    let mut user = ferris_auth::User::system_user("user-1".to_string(), "User 1".to_string());
    user.id = "user-1".to_string();
    user.roles = vec!["System Manager".to_string()];

    ferris_document::with_user(Some(user), async {
        let (status, body) = request(
            app(&state),
            Method::GET,
            "/api/single/Router%20Single%20Settings",
            None,
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(doc["name"], "Router Single Settings");

        let (status, body) = request(
            app(&state),
            Method::PUT,
            "/api/single/Router%20Single%20Settings",
            Some(serde_json::json!({ "company": "Ferris" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(doc["company"], "Ferris");

        // The resource create verb does not apply to a Single.
        let (status, _) = request(
            app(&state),
            Method::POST,
            "/api/resource/Router%20Single%20Settings",
            Some(serde_json::json!({ "x": 1 }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    })
    .await;
}

/// `GET /api/site-settings` is served (behind the auth layer like the rest of
/// the Desk API) and answers the full `SiteSettings` contract. A blank
/// install answers the all-empty defaults rather than failing, so the Desk
/// chrome (tab title, navbar announcement) never has to special-case a
/// missing setting.
#[tokio::test]
async fn site_settings_route_is_served_with_the_contract() {
    let state = test_state().await;
    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/site-settings",
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Every contract field is on the wire, so the client never sees a
    // missing key it would have to guess a default for.
    let raw: serde_json::Value = serde_json::from_str(&body).unwrap();
    for key in [
        "title_prefix",
        "home_page",
        "announcement",
        "help_link",
        "logo",
        "language",
    ] {
        assert!(raw.get(key).is_some(), "missing `{key}` in {body}");
    }
    let settings: ferris_schema::contract::SiteSettings = serde_json::from_str(&body).unwrap();
    assert_eq!(settings, ferris_schema::contract::SiteSettings::default());
}

/// A method that echoes the document-scoped params back, so the test can assert
/// exactly what `run_doc_method` handed it.
struct EchoParams;

#[async_trait::async_trait]
impl MethodHandler for EchoParams {
    async fn call(&self, params: Value) -> CoreResult<Value> {
        Ok(params)
    }
}

fn router_user(id: &str, roles: &[&str]) -> ferris_auth::User {
    let mut user = ferris_auth::User::system_user(id.to_string(), id.to_string());
    user.id = id.to_string();
    user.roles = roles.iter().map(|role| (*role).to_string()).collect();
    user
}

/// B1: `POST /api/method/run_doc_method` loads the document with the caller's
/// `Read` permission and invokes a registered method with
/// `doc`/`doctype`/`name`/`args`. Missing methods are 404; an unreadable
/// document is 403.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one end-to-end assertion chain, clearer together
#[allow(clippy::large_futures)]
async fn run_doc_method_invokes_a_registered_method_on_a_loaded_document() {
    const DOCTYPE: &str = "Router Doc Method Probe";
    let state = test_state().await;
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: DOCTYPE.to_string(),
        module: "Test".to_string(),
        fields: vec![ferris_schema::FieldMeta {
            fieldname: "title".to_string(),
            fieldtype: "Data".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    });
    state
        .api
        .methods
        .register_base(format!("{DOCTYPE}.echo"), std::sync::Arc::new(EchoParams))
        .expect("the per-DocType method registers");

    let admin = router_user("method-admin@local", &["System Manager"]);
    ferris_document::with_user(Some(admin), async {
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/Router%20Doc%20Method%20Probe",
            Some(serde_json::json!({ "name": "METHOD-1", "title": "hello" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // The short name resolves to `{doctype}.{method}`.
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/method/run_doc_method",
            Some(
                serde_json::json!({
                    "doctype": DOCTYPE,
                    "name": "METHOD-1",
                    "method": "echo",
                    "args": { "amount": 7 },
                })
                .to_string(),
            ),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(answer["doctype"], DOCTYPE);
        assert_eq!(answer["name"], "METHOD-1");
        assert_eq!(answer["doc"]["title"], "hello");
        assert_eq!(answer["args"]["amount"], 7);

        // The exact registered name works too.
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/method/run_doc_method",
            Some(
                serde_json::json!({
                    "doctype": DOCTYPE,
                    "name": "METHOD-1",
                    "method": format!("{DOCTYPE}.echo"),
                })
                .to_string(),
            ),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // A missing method is 404, not a silent success.
        let (status, _) = request(
            app(&state),
            Method::POST,
            "/api/method/run_doc_method",
            Some(
                serde_json::json!({
                    "doctype": DOCTYPE,
                    "name": "METHOD-1",
                    "method": "does_not_exist",
                })
                .to_string(),
            ),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    })
    .await;

    // A caller without `Read` is refused before the method runs.
    let plain = router_user("method-plain@local", &[]);
    ferris_document::with_user(Some(plain), async {
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/method/run_doc_method",
            Some(
                serde_json::json!({
                    "doctype": DOCTYPE,
                    "name": "METHOD-1",
                    "method": "echo",
                })
                .to_string(),
            ),
            &state,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    })
    .await;
}

/// B4: `PATCH /api/resource/{doctype}/{name}` updates only the supplied fields
/// through the normal engine path, and refuses the identity/bookkeeping fields
/// that have their own lifecycle.
#[tokio::test]
#[allow(clippy::large_futures)]
async fn patch_updates_supplied_fields_and_refuses_protected_ones() {
    const DOCTYPE: &str = "Router Patch Probe";
    let state = test_state().await;
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: DOCTYPE.to_string(),
        module: "Test".to_string(),
        fields: vec![
            ferris_schema::FieldMeta {
                fieldname: "title".to_string(),
                fieldtype: "Data".to_string(),
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "note".to_string(),
                fieldtype: "Data".to_string(),
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    let admin = router_user("patch-admin@local", &["System Manager"]);
    ferris_document::with_user(Some(admin), async {
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/Router%20Patch%20Probe",
            Some(
                serde_json::json!({ "name": "PATCH-1", "title": "before", "note": "keep" })
                    .to_string(),
            ),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        let (status, body) = request(
            app(&state),
            Method::PATCH,
            "/api/resource/Router%20Patch%20Probe/PATCH-1",
            Some(serde_json::json!({ "title": "after" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let patched: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(patched["title"], "after");
        assert_eq!(patched["note"], "keep", "unsent fields must survive");

        for protected in [
            serde_json::json!({ "name": "OTHER" }),
            serde_json::json!({ "owner": "mallory@local" }),
            serde_json::json!({ "docstatus": "submitted" }),
        ] {
            let (status, body) = request(
                app(&state),
                Method::PATCH,
                "/api/resource/Router%20Patch%20Probe/PATCH-1",
                Some(protected.to_string()),
                &state,
                &["System Manager"],
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{protected}: {body}");
        }
    })
    .await;
}

/// `POST /api/resource` resolves `fetch_from` server-side, exactly like the Desk
/// form does. The API is not a second, reduced write path.
#[tokio::test]
async fn resource_create_copies_fetch_from() {
    const CUSTOMER: &str = "A7 API Customer";
    const INVOICE: &str = "A7 API Invoice";
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: CUSTOMER.to_string(),
        module: "Test".to_string(),
        fields: vec![
            ferris_schema::FieldMeta {
                fieldname: "customer_name".to_string(),
                fieldtype: "Data".to_string(),
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "currency".to_string(),
                fieldtype: "Data".to_string(),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: INVOICE.to_string(),
        module: "Test".to_string(),
        fields: vec![
            ferris_schema::FieldMeta {
                fieldname: "customer".to_string(),
                fieldtype: "Link".to_string(),
                options: Some(CUSTOMER.to_string()),
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "customer_name".to_string(),
                fieldtype: "Data".to_string(),
                fetch_from: Some("customer.customer_name".to_string()),
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "currency".to_string(),
                fieldtype: "Data".to_string(),
                fetch_from: Some("customer.currency".to_string()),
                fetch_if_empty: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    let state = test_state().await;
    let mut user = ferris_auth::User::system_user("user-1".to_string(), "User 1".to_string());
    user.id = "user-1".to_string();
    user.roles = vec!["System Manager".to_string()];

    ferris_document::with_user(Some(user), async {
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/A7%20API%20Customer",
            Some(
                serde_json::json!({
                    "name": "CUST-1",
                    "customer_name": "Ada Lovelace",
                    "currency": "EUR",
                })
                .to_string(),
            ),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/A7%20API%20Invoice",
            Some(serde_json::json!({ "customer": "CUST-1" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(created["customer_name"], "Ada Lovelace");
        assert_eq!(created["currency"], "EUR");

        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/A7%20API%20Invoice",
            Some(serde_json::json!({ "customer": "CUST-1", "currency": "USD" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let kept: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(kept["currency"], "USD", "fetch_if_empty must keep the body");
    })
    .await;
}

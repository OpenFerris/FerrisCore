//! `POST /api/action/{doctype}/{action}`, `POST /api/action/global/{action}` and
//! `GET /api/actions`.
//!
//! The handler test asserts the wiring the unit tests cannot: a stored row is
//! resolved by name, the document is loaded through `DocStore::get`, the rules
//! and the parameter schema are applied, and the method receives the contract's
//! parameters. The policy itself is covered in `crate::action::tests`.

// The harness's `with_user` futures are large by construction; the rest of the
// suite carries the same warning and none of it is actionable here.
#![allow(clippy::large_futures)]

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use ferris_core::{Result, Value};
use ferris_schema::{DoctypeMeta, FieldMeta};
use serde_json::json;

use super::harness::{TestState, app, request, test_state};
use crate::method::MethodHandler;
use crate::store::DocStore;

const DOCTYPE: &str = "Action Probe";

/// Echoes the params back, so the test can assert exactly what the endpoint
/// handed the method.
struct Echo;

#[async_trait::async_trait]
impl MethodHandler for Echo {
    async fn call(&self, params: Value) -> Result<Value> {
        Ok(params)
    }
}

fn admin() -> ferris_auth::User {
    let mut user =
        ferris_auth::User::system_user("action-admin@local".to_string(), "Admin".to_string());
    user.id = "action-admin@local".to_string();
    user.roles = vec!["System Manager".to_string()];
    user
}

/// The harness creates a `System Manager` login as `system_manager@harness.local`;
/// the ambient caller must be the same identity so the engine and the facts see
/// one user.
fn caller() -> ferris_auth::User {
    let mut user = ferris_auth::User::system_user(
        "system_manager@harness.local".to_string(),
        "System Manager".to_string(),
    );
    user.id = "system_manager@harness.local".to_string();
    user.roles = vec!["System Manager".to_string()];
    user
}

fn register_doctype() {
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        module: "test".to_string(),
        fields: vec![FieldMeta::data("title"), FieldMeta::data("status")],
        ..Default::default()
    });
    ferris_schema::CustomizationStore::invalidate_meta(DOCTYPE);
}

async fn create_action(state: &TestState, row: serde_json::Value) {
    DocStore::create(&state.api.pool, "DocType Action", row.into())
        .await
        .expect("the action row is stored");
}

/// Register the tables the execution endpoint reads, then seed the rows.
async fn seed(state: &TestState) {
    ferris_schema::doctypes::register_doctypes();
    crate::doctypes::register_doctypes();
    register_doctype();

    state
        .api
        .methods
        .register_base(format!("{DOCTYPE}.ack"), Arc::new(Echo))
        .expect("the per-DocType method registers");
    state
        .api
        .methods
        .register_base("global.ping", Arc::new(Echo))
        .expect("the global method registers");

    ferris_document::with_user(Some(admin()), async {
        DocStore::create(
            &state.api.pool,
            DOCTYPE,
            json!({ "name": "AP-1", "title": "hello", "status": "active" }).into(),
        )
        .await
        .expect("the probe document is stored");

        for row in [
            json!({
                "name": "ap-ack",
                "document_type": DOCTYPE,
                "label": "Acknowledge",
                "action_type": "Server Action",
                "action": format!("{DOCTYPE}.ack"),
                "context": "Document",
                "target": "Document",
                "refresh": "Document",
                "params": [
                    { "param_name": "note", "required": 1, "value_type": "string" }
                ],
            }),
            json!({
                "name": "ap-locked",
                "document_type": DOCTYPE,
                "label": "Locked",
                "action_type": "Server Action",
                "action": format!("{DOCTYPE}.ack"),
                "context": "Document",
                "target": "Document",
                "requires": "false",
            }),
            json!({
                "name": "ap-hidden",
                "document_type": DOCTYPE,
                "label": "Hidden",
                "action_type": "Server Action",
                "action": format!("{DOCTYPE}.ack"),
                "context": "Document",
                "target": "Document",
                "visible_if": "false",
            }),
            json!({
                "name": "ap-route",
                "document_type": DOCTYPE,
                "label": "Open",
                "action_type": "Route",
                "action": "/desk/Action%20Probe",
                "context": "Document",
                "target": "Document",
            }),
            json!({
                "name": "ap-bulk",
                "document_type": DOCTYPE,
                "label": "Bulk",
                "action_type": "Server Action",
                "action": format!("{DOCTYPE}.ack"),
                "context": "Collection",
                "target": "Selection",
                "refresh": "List",
            }),
            json!({
                "name": "global-ping",
                "document_type": "",
                "label": "Ping",
                "action_type": "Server Action",
                "action": "global.ping",
                "context": "Global",
                "target": "None",
                "refresh": "None",
                "params": [
                    { "param_name": "city", "value_type": "string" }
                ],
            }),
        ] {
            create_action(state, row).await;
        }
    })
    .await;
}

fn body(value: &serde_json::Value) -> String {
    value.to_string()
}

async fn post(state: &TestState, uri: &str, payload: serde_json::Value) -> (StatusCode, String) {
    ferris_document::with_user(
        Some(caller()),
        request(
            app(state),
            Method::POST,
            uri,
            Some(body(&payload)),
            state,
            &["System Manager"],
        ),
    )
    .await
}

/// A document action is resolved by row name, loads the document with `Read`,
/// validates its required parameter, and hands the method the contract params.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one end-to-end chain, clearer together
async fn a_document_action_runs_through_the_row() {
    let state = test_state().await;
    seed(&state).await;

    let (status, response) = post(
        &state,
        &format!("/api/action/{}/ap-ack", DOCTYPE.replace(' ', "%20")),
        json!({
            "context": "document",
            "name": "AP-1",
            "args": { "note": "checked" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let answer: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["message"], "Acknowledge");
    assert_eq!(answer["refresh"], "document");
    assert_eq!(answer["redirect"], serde_json::Value::Null);
    assert_eq!(answer["data"]["doctype"], DOCTYPE);
    assert_eq!(answer["data"]["name"], "AP-1");
    assert_eq!(answer["data"]["doc"]["title"], "hello");
    assert_eq!(answer["data"]["args"]["note"], "checked");
    assert_eq!(answer["data"]["action"]["name"], "ap-ack");
    assert_eq!(answer["data"]["action"]["action_type"], "Server Action");
    assert_eq!(answer["data"]["selection"], json!([]));

    // A required parameter is enforced.
    let (status, response) = post(
        &state,
        &format!("/api/action/{}/ap-ack", DOCTYPE.replace(' ', "%20")),
        json!({ "context": "document", "name": "AP-1" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");

    // An unknown row is a typed 404, not a method lookup.
    let (status, _) = post(
        &state,
        &format!("/api/action/{}/missing", DOCTYPE.replace(' ', "%20")),
        json!({ "context": "document", "name": "AP-1" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // `requires` is fail-closed with 403.
    let (status, _) = post(
        &state,
        &format!("/api/action/{}/ap-locked", DOCTYPE.replace(' ', "%20")),
        json!({ "context": "document", "name": "AP-1" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // `visible_if` refuses with 409 and the action envelope.
    let (status, response) = post(
        &state,
        &format!("/api/action/{}/ap-hidden", DOCTYPE.replace(' ', "%20")),
        json!({ "context": "document", "name": "AP-1" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    let answer: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["refresh"], "none");

    // A client-only action is never executed by the server.
    let (status, _) = post(
        &state,
        &format!("/api/action/{}/ap-route", DOCTYPE.replace(' ', "%20")),
        json!({ "context": "document", "name": "AP-1" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// `expected_version` compares with the stored `modified`.
#[tokio::test]
async fn expected_version_is_a_conflict_when_it_is_stale() {
    let state = test_state().await;
    seed(&state).await;

    let modified = {
        let mut value = None;
        ferris_document::with_user(Some(admin()), async {
            let document = DocStore::get(&state.api.pool, DOCTYPE, "AP-1")
                .await
                .unwrap();
            value = document
                .get("modified")
                .and_then(Value::as_str)
                .map(str::to_string);
        })
        .await;
        value.expect("the document has a `modified` stamp")
    };

    let uri = format!("/api/action/{}/ap-ack", DOCTYPE.replace(' ', "%20"));
    let (status, response) = post(
        &state,
        &uri,
        json!({
            "context": "document",
            "name": "AP-1",
            "args": { "note": "x" },
            "expected_version": modified,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");

    let (status, response) = post(
        &state,
        &uri,
        json!({
            "context": "document",
            "name": "AP-1",
            "args": { "note": "x" },
            "expected_version": "stale",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
}

/// Collection actions never loop: the method receives the selection, and an
/// empty selection or one above the cap is refused before it runs.
#[tokio::test]
async fn a_selection_action_requires_a_bounded_selection() {
    let state = test_state().await;
    seed(&state).await;
    let uri = format!("/api/action/{}/ap-bulk", DOCTYPE.replace(' ', "%20"));

    let (status, response) = post(
        &state,
        &uri,
        json!({ "context": "collection", "selection": ["AP-1"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let answer: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(answer["refresh"], "list");
    assert_eq!(answer["data"]["selection"], json!(["AP-1"]));
    assert_eq!(answer["data"]["name"], serde_json::Value::Null);
    assert_eq!(answer["data"]["doc"], serde_json::Value::Null);

    let (status, _) = post(
        &state,
        &uri,
        json!({ "context": "collection", "selection": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let too_many: Vec<String> = (0..=crate::action::MAX_SELECTION)
        .map(|index| format!("AP-{index}"))
        .collect();
    let (status, _) = post(
        &state,
        &uri,
        json!({ "context": "collection", "selection": too_many }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A document request against a collection-only row is refused.
    let (status, _) = post(
        &state,
        &uri,
        json!({ "context": "document", "name": "AP-1" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Global actions are listed and run outside any `DocType`.
#[tokio::test]
async fn global_actions_are_listed_and_dispatched() {
    let state = test_state().await;
    seed(&state).await;

    let (status, response) = ferris_document::with_user(
        Some(caller()),
        request(
            app(&state),
            Method::GET,
            "/api/actions",
            None,
            &state,
            &["System Manager"],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let payload: serde_json::Value = serde_json::from_str(&response).unwrap();
    let actions = payload["actions"].as_array().expect("actions array");
    assert!(
        actions.iter().any(|action| action["name"] == "global-ping"),
        "the global row is listed: {response}"
    );
    assert!(
        actions.iter().all(|action| action["name"] != "ap-ack"),
        "document rows are not global: {response}"
    );

    let (status, response) = post(
        &state,
        "/api/action/global/global-ping",
        json!({ "args": { "city": "Madrid" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let answer: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["refresh"], "none");
    assert_eq!(answer["data"]["doctype"], "");
    assert_eq!(answer["data"]["args"]["city"], "Madrid");
    assert_eq!(answer["data"]["selection"], json!([]));

    // A document row is not reachable through the global endpoint.
    let (status, _) = post(&state, "/api/action/global/ap-ack", json!({ "args": {} })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

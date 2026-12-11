//! Grouped aggregate route over the real router.
//!
//! The endpoint reuses `DocumentEngine::list`, so these tests exercise the same
//! read permission, operator filters and scan bound the list view has. The
//! bodies are the shape the Desk's Report Builder posts.
#![allow(clippy::large_futures)] // The test drives the real router stack.

use axum::http::{Method, StatusCode};
use ferris_core::Value;
use ferris_document::{DocumentEngine, EngineContext};

use super::harness::{TestState, app, request, test_state};

fn register_probe(name: &str) {
    ferris_schema::register_doctype(
        ferris_schema::DoctypeMeta::new(name, "Test")
            .field(ferris_schema::FieldMeta::data("status").label("Status"))
            .field(ferris_schema::FieldMeta::data("region").label("Region"))
            .field(ferris_schema::FieldMeta::int("qty").label("Qty"))
            .permissions([ferris_schema::RolePermission::new("Desk User").read()]),
    );
}

async fn seeded_state(name: &str, rows: &[(&str, &str, i64)]) -> TestState {
    register_probe(name);
    let state = test_state().await;
    let meta = ferris_schema::get_doctype(name);
    let mut ctx = EngineContext::new(name, "");
    ctx.meta = meta.as_deref();
    ctx.allow_anonymous = true;
    let engine = DocumentEngine::new(state.api.pool.clone());
    for (index, (status, region, qty)) in rows.iter().enumerate() {
        engine
            .create_owned_by(
                &ctx,
                "seed@local",
                Value::from_json(serde_json::json!({
                    "name": format!("{name}-{index}"),
                    "status": status,
                    "region": region,
                    "qty": qty,
                })),
            )
            .await
            .expect("seed row");
    }
    state
}

fn endpoint(name: &str) -> String {
    format!("/api/resource/{}/aggregate", name.replace(' ', "%20"))
}

async fn post(
    state: &TestState,
    name: &str,
    body: serde_json::Value,
    roles: &[&str],
) -> (StatusCode, String) {
    request(
        app(state),
        Method::POST,
        &endpoint(name),
        Some(body.to_string()),
        state,
        roles,
    )
    .await
}

/// One group field and a count: the Desk's simplest grouped report.
#[tokio::test]
async fn the_grouped_route_counts_one_field() {
    const DOCTYPE: &str = "Aggregate Group One";
    let state = seeded_state(
        DOCTYPE,
        &[
            ("open", "north", 10),
            ("closed", "north", 20),
            ("open", "south", 5),
        ],
    )
    .await;

    let (status, body) = post(
        &state,
        DOCTYPE,
        serde_json::json!({
            "group_by": ["status"],
            "aggregates": [{ "func": "count" }],
        }),
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).unwrap();

    assert_eq!(answer["operation"], "group");
    assert_eq!(answer["groups"], 2);
    assert_eq!(answer["total"], 3);
    assert_eq!(answer["scanned"], 3);
    assert_eq!(answer["truncated"], false);
    assert_eq!(answer["columns"][0]["fieldname"], "status");
    assert_eq!(answer["columns"][0]["kind"], "group");
    assert_eq!(answer["columns"][1]["fieldname"], "count");
    assert_eq!(answer["columns"][1]["kind"], "aggregate");
    assert_eq!(answer["totals"]["count"], 3);

    let rows = answer["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let count_for = |status: &str| -> i64 {
        rows.iter()
            .find(|row| row["status"] == status)
            .and_then(|row| row["count"].as_i64())
            .unwrap_or_else(|| panic!("no group for {status}: {rows:?}"))
    };
    assert_eq!(count_for("open"), 2);
    assert_eq!(count_for("closed"), 1);
}

/// Two group fields and every aggregate function; totals cover the whole scan.
#[tokio::test]
async fn the_grouped_route_supports_two_fields_and_functions() {
    const DOCTYPE: &str = "Aggregate Group Two";
    let state = seeded_state(
        DOCTYPE,
        &[
            ("open", "north", 10),
            ("open", "north", 20),
            ("open", "south", 5),
            ("closed", "north", 7),
        ],
    )
    .await;

    let (status, body) = post(
        &state,
        DOCTYPE,
        serde_json::json!({
            "group_by": ["status", "region"],
            "aggregates": [
                { "func": "count" },
                { "func": "sum", "field": "qty" },
                { "func": "avg", "field": "qty" },
                { "func": "min", "field": "qty" },
                { "func": "max", "field": "qty" }
            ],
        }),
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).unwrap();

    assert_eq!(answer["groups"], 3);
    assert_eq!(answer["totals"]["count"], 4);
    assert_eq!(answer["totals"]["sum_qty"], 42);
    assert_eq!(answer["totals"]["avg_qty"], 10.5);
    assert_eq!(answer["totals"]["min_qty"], 5);
    assert_eq!(answer["totals"]["max_qty"], 20);
    assert_eq!(answer["columns"].as_array().unwrap().len(), 7);

    let rows = answer["rows"].as_array().unwrap();
    let north_open = rows
        .iter()
        .find(|row| row["status"] == "open" && row["region"] == "north")
        .unwrap_or_else(|| panic!("no open/north group: {rows:?}"));
    assert_eq!(north_open["count"], 2);
    assert_eq!(north_open["sum_qty"], 30);
    assert_eq!(north_open["avg_qty"], 15);
    assert_eq!(north_open["min_qty"], 10);
    assert_eq!(north_open["max_qty"], 20);

    // A filter narrows both the groups and the totals.
    let (status, body) = post(
        &state,
        DOCTYPE,
        serde_json::json!({
            "group_by": ["status"],
            "aggregates": [{ "func": "sum", "field": "qty", "alias": "total" }],
            "filters": [["status", "equals", "open"]],
        }),
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["total"], 3);
    assert_eq!(answer["totals"]["total"], 35);
    assert_eq!(answer["rows"].as_array().unwrap().len(), 1);
}

/// A caller without `Read` sees no rows and no aggregate: the engine's list
/// policy is the only authority, exactly as in the list view.
#[tokio::test]
async fn the_grouped_route_does_not_leak_rows_without_read() {
    // The grouped route answers from the process-wide permission engine. A
    // sibling test that installs its own fixture policy (and restores it on
    // drop) must not interleave with this read, or the OutSider check below
    // reads the wrong engine. Every test that swaps the engine takes this lock
    // (`AGENTS.md` §4); this one only reads it, and reads it for the whole test.
    let _lock = crate::test_support::process_lock();
    const DOCTYPE: &str = "Aggregate Group Guarded";
    let state = seeded_state(DOCTYPE, &[("open", "north", 10), ("closed", "north", 20)]).await;

    let (status, body) = post(
        &state,
        DOCTYPE,
        serde_json::json!({
            "group_by": ["status"],
            "aggregates": [{ "func": "count" }, { "func": "sum", "field": "qty" }],
        }),
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let visible: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        visible["groups"], 2,
        "the seeded rows are visible to an admin"
    );

    let (status, body) = post(
        &state,
        DOCTYPE,
        serde_json::json!({
            "group_by": ["status"],
            "aggregates": [{ "func": "count" }, { "func": "sum", "field": "qty" }],
        }),
        &["Outsider"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["total"], 0);
    assert_eq!(answer["groups"], 0);
    assert_eq!(answer["rows"].as_array().unwrap().len(), 0);
    assert_eq!(answer["totals"]["count"], 0);
    assert_eq!(answer["totals"]["sum_qty"], 0);
}

/// Unknown group/aggregate fields are a `400`, never an empty column.
#[tokio::test]
async fn the_grouped_route_rejects_an_unknown_field() {
    const DOCTYPE: &str = "Aggregate Group Missing";
    let state = seeded_state(DOCTYPE, &[("open", "north", 10)]).await;

    let (status, body) = post(
        &state,
        DOCTYPE,
        serde_json::json!({
            "group_by": ["does_not_exist"],
            "aggregates": [{ "func": "count" }],
        }),
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("does_not_exist"), "{body}");

    let (status, body) = post(
        &state,
        DOCTYPE,
        serde_json::json!({
            "group_by": ["status"],
            "aggregates": [{ "func": "sum", "field": "does_not_exist" }],
        }),
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("does_not_exist"), "{body}");
}

/// Grouping by an engine-stamped field is valid even though it is not declared.
#[tokio::test]
async fn the_grouped_route_accepts_engine_fields() {
    const DOCTYPE: &str = "Aggregate Group Engine Field";
    let state = seeded_state(DOCTYPE, &[("open", "north", 10)]).await;

    let (status, body) = post(
        &state,
        DOCTYPE,
        serde_json::json!({
            "group_by": ["docstatus"],
            "aggregates": [{ "func": "count" }],
        }),
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["columns"][0]["fieldname"], "docstatus");
    assert_eq!(answer["rows"][0]["docstatus"], "draft");
    assert_eq!(answer["rows"][0]["count"], 1);
}

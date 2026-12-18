//! The `Report.filters` hook: a valid declaration is stored, an invalid one is
//! refused with the entry and field the parser named.
//!
//! The hook is installed process-wide (that is what the server boot does) and
//! the test holds the crate's process lock while it writes, so a parallel test
//! cannot observe the registration half-applied. No other test in this binary
//! writes a `Report` row, so the hook cannot disturb one.

use ferris_core::{Error, User};
use ferris_document::{DocumentEngine, EngineContext};
use ferris_schema::DoctypeMeta;
use serde_json::json;

use super::*;
use crate::test_support::process_lock;

fn admin() -> User {
    let mut user = User::system_user("admin@local".to_string(), "Admin".to_string());
    user.roles = vec!["System Manager".to_string()];
    user
}

async fn report_meta() -> (ferris_db::Db, DoctypeMeta) {
    ferris_schema::doctypes::register_doctypes();
    let pool = ferris_db::memory_db().await.unwrap();
    let meta = crate::store::effective_meta(&pool, REPORT)
        .await
        .unwrap()
        .expect("Report is registered");
    (pool, meta)
}

fn body(filters: serde_json::Value) -> Value {
    Value::from_json(json!({
        "report_name": "Declared",
        "ref_doctype": "DocType",
        "report_type": "Script Report",
        "query": "",
        "script": "return #{ columns: [], rows: [] }",
        "filters": filters,
    }))
}

#[tokio::test]
async fn a_valid_declaration_is_stored_and_read_back() {
    let _lock = process_lock();
    install();
    let (pool, meta) = report_meta().await;
    let mut ctx = EngineContext::new(REPORT.to_string(), "");
    ctx.meta = Some(&meta);
    ctx.user = Some(admin());

    let doc = DocumentEngine::new(pool.clone())
        .create(
            &ctx,
            body(json!([
                { "fieldname": "status", "label": "Status", "fieldtype": "Select",
                  "options": "open\nclosed", "default": "open", "reqd": true }
            ])),
        )
        .await
        .expect("a valid declaration is stored");

    let filters = doc
        .get("filters")
        .and_then(Value::as_array)
        .expect("the JSON column reads back as an array");
    assert_eq!(filters.len(), 1);
    assert_eq!(
        filters[0].get("fieldname").and_then(Value::as_str),
        Some("status")
    );
}

#[tokio::test]
async fn an_invalid_declaration_is_refused_on_create() {
    let _lock = process_lock();
    install();
    let (pool, meta) = report_meta().await;
    let mut ctx = EngineContext::new(REPORT.to_string(), "");
    ctx.meta = Some(&meta);
    ctx.user = Some(admin());

    let error = DocumentEngine::new(pool)
        .create(
            &ctx,
            body(json!([
                { "fieldname": "status", "fieldtype": "Wat" }
            ])),
        )
        .await
        .expect_err("an unknown fieldtype is refused");
    let text = error.to_string();
    assert!(text.contains("Report.filters[0].fieldtype"), "{text}");
    assert!(text.contains("Wat"), "{text}");
}

#[tokio::test]
async fn an_invalid_declaration_is_refused_on_update() {
    let _lock = process_lock();
    install();
    let (pool, meta) = report_meta().await;
    let mut ctx = EngineContext::new(REPORT.to_string(), "");
    ctx.meta = Some(&meta);
    ctx.user = Some(admin());
    let engine = DocumentEngine::new(pool);

    let doc = engine
        .create(&ctx, body(json!([])))
        .await
        .expect("an empty declaration is valid");
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .expect("the report has a name");

    let error = engine
        .update(
            &ctx,
            name,
            Value::from_json(json!({
                "filters": [{ "fieldname": "customer", "fieldtype": "Link" }]
            })),
        )
        .await
        .expect_err("a Link filter needs its target");
    assert!(matches!(&error, Error::Validation(_)), "{error:?}");
    let text = error.to_string();
    assert!(text.contains("Report.filters[0].options"), "{text}");
}

#[tokio::test]
async fn a_report_without_filters_still_saves() {
    let _lock = process_lock();
    install();
    let (pool, meta) = report_meta().await;
    let mut ctx = EngineContext::new(REPORT.to_string(), "");
    ctx.meta = Some(&meta);
    ctx.user = Some(admin());

    let mut body = body(json!(null));
    body.remove("filters");
    DocumentEngine::new(pool)
        .create(&ctx, body)
        .await
        .expect("an absent declaration is valid");
}

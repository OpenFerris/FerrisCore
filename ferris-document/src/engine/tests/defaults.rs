//! Dynamic defaults and server-side `fetch_from`.
//!
//! These exercise the engine, not the Desk: a write through `create`/`update`
//! must resolve `Today`/`Now`/`__user`/`:Token` and copy `fetch_from` exactly as
//! `POST /api/resource` does, because both go through the same path.

use super::*;
use crate::DefaultContext;
use chrono::{DateTime, FixedOffset, Utc};

fn field(fieldname: &str, fieldtype: &str) -> ferris_schema::FieldMeta {
    ferris_schema::FieldMeta {
        fieldname: fieldname.to_string(),
        fieldtype: fieldtype.to_string(),
        ..Default::default()
    }
}

fn defaulted(fieldname: &str, fieldtype: &str, default: &str) -> ferris_schema::FieldMeta {
    ferris_schema::FieldMeta {
        default: Some(default.to_string()),
        ..field(fieldname, fieldtype)
    }
}

fn doctype(name: &str, fields: Vec<ferris_schema::FieldMeta>) -> DoctypeMeta {
    DoctypeMeta {
        name: name.to_string(),
        fields,
        ..Default::default()
    }
}

fn context<'a>(meta: &'a DoctypeMeta, user: &ferris_core::User) -> EngineContext<'a> {
    let mut ctx = EngineContext::new(meta.name.clone(), "")
        .with_meta(meta)
        .with_user(user);
    ctx.defaults = DefaultContext::new()
        .with_now(
            DateTime::parse_from_rfc3339("2026-12-02T22:30:00Z")
                .unwrap()
                .with_timezone(&Utc),
        )
        .with_timezone_offset(FixedOffset::east_opt(2 * 3600).unwrap())
        .with_token("Company", "Ferris");
    ctx
}

/// `Today`/`Now`/`__user`/`:Company` all resolve, and every value is valid for
/// its fieldtype on the way through `validate`.
#[tokio::test]
async fn create_resolves_dynamic_defaults_for_every_doctype() {
    let meta = doctype(
        "A7 Dynamic Defaults Create",
        vec![
            defaulted("today", "Date", "Today"),
            defaulted("stamp", "Datetime", "Now"),
            defaulted("author", "Data", "__user"),
            defaulted("company", "Data", ":Company"),
        ],
    );
    ferris_schema::register_doctype(meta.clone());
    let engine = engine().await;
    let admin = sysadmin();
    let ctx = context(&meta, &admin);

    let doc = engine
        .create(&ctx, Value::Object(ferris_core::Map::new()))
        .await
        .expect("the defaults must resolve");
    assert_eq!(doc.get("today"), Some(&Value::from("2026-12-03")));
    assert_eq!(doc.get("stamp"), Some(&Value::from("2026-12-03 00:30:00")));
    assert_eq!(doc.get("author"), Some(&Value::from("admin@local")));
    assert_eq!(doc.get("company"), Some(&Value::from("Ferris")));
}

/// An explicit `null` is a value the caller chose, not an absent key.
#[tokio::test]
async fn an_explicit_null_is_not_defaulted() {
    let meta = doctype(
        "A7 Dynamic Defaults Null",
        vec![defaulted("today", "Date", "Today")],
    );
    ferris_schema::register_doctype(meta.clone());
    let engine = engine().await;
    let admin = sysadmin();
    let ctx = context(&meta, &admin);

    let doc = engine
        .create(&ctx, ferris_core::value!({ "today": null }))
        .await
        .unwrap();
    assert!(
        doc.get("today").is_none_or(Value::is_null),
        "an explicit null must survive, got {:?}",
        doc.get("today")
    );
}

/// A save is not an insert: a value the document already has is never replaced.
#[tokio::test]
async fn update_leaves_an_existing_value_alone() {
    let meta = doctype(
        "A7 Dynamic Defaults Update",
        vec![defaulted("today", "Date", "Today")],
    );
    ferris_schema::register_doctype(meta.clone());
    let engine = engine().await;
    let admin = sysadmin();
    let ctx = context(&meta, &admin);

    let created = engine
        .create(&ctx, ferris_core::value!({ "today": "2026-01-01" }))
        .await
        .unwrap();
    let name = created
        .get("name")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();

    let updated = engine
        .update(&ctx, &name, ferris_core::value!({ "today": "2026-02-02" }))
        .await
        .unwrap();
    assert_eq!(updated.get("today"), Some(&Value::from("2026-02-02")));

    // Clearing it is an explicit choice: the default must not refill it.
    let cleared = engine
        .update(&ctx, &name, ferris_core::value!({ "today": null }))
        .await
        .unwrap();
    assert!(
        cleared.get("today").is_none_or(Value::is_null),
        "an explicit clear must not be defaulted on update"
    );
}

/// A `Link` that is not a `Link` field is a typed metadata error, not a panic.
#[tokio::test]
async fn a_malformed_fetch_from_is_a_typed_error() {
    let meta = doctype(
        "A7 Malformed Fetch",
        vec![
            field("customer", "Link"),
            ferris_schema::FieldMeta {
                fetch_from: Some("customer".to_string()),
                ..field("customer_name", "Data")
            },
        ],
    );
    ferris_schema::register_doctype(meta.clone());
    let engine = engine().await;
    let ctx = context(&meta, &sysadmin());
    let err = engine
        .create(&ctx, ferris_core::value!({ "customer": "CUST-1" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Field { .. })),
        "{err:?}"
    );
}

const CUSTOMER: &str = "A7 Fetch Customer";
const INVOICE: &str = "A7 Fetch Invoice";

fn customer_meta() -> DoctypeMeta {
    doctype(
        CUSTOMER,
        vec![field("customer_name", "Data"), field("currency", "Data")],
    )
}

fn invoice_meta() -> DoctypeMeta {
    doctype(
        INVOICE,
        vec![
            ferris_schema::FieldMeta {
                options: Some(CUSTOMER.to_string()),
                ..field("customer", "Link")
            },
            ferris_schema::FieldMeta {
                fetch_from: Some("customer.customer_name".to_string()),
                ..field("customer_name", "Data")
            },
            ferris_schema::FieldMeta {
                fetch_from: Some("customer.currency".to_string()),
                fetch_if_empty: true,
                ..field("currency", "Data")
            },
        ],
    )
}

async fn seed_customer(engine: &DocumentEngine, admin: &ferris_core::User, name: &str) {
    let meta = customer_meta();
    let ctx = EngineContext::new(CUSTOMER, "")
        .with_meta(&meta)
        .with_user(admin)
        .with_explicit_name();
    engine
        .create(
            &ctx,
            ferris_core::value!({
                "name": name,
                "customer_name": "Ada Lovelace",
                "currency": "EUR",
            }),
        )
        .await
        .unwrap();
}

/// `fetch_from` copies on insert, and `fetch_if_empty` keeps a value the caller
/// sent.
#[tokio::test]
async fn fetch_from_copies_on_insert_and_fetch_if_empty_respects_the_body() {
    let customer = customer_meta();
    let invoice = invoice_meta();
    ferris_schema::register_doctype(customer);
    ferris_schema::register_doctype(invoice.clone());
    let engine = engine().await;
    let admin = sysadmin();
    seed_customer(&engine, &admin, "CUST-1").await;
    let ctx = context(&invoice, &admin);

    let fetched = engine
        .create(&ctx, ferris_core::value!({ "customer": "CUST-1" }))
        .await
        .unwrap();
    assert_eq!(
        fetched.get("customer_name"),
        Some(&Value::from("Ada Lovelace"))
    );
    assert_eq!(fetched.get("currency"), Some(&Value::from("EUR")));

    let kept = engine
        .create(
            &ctx,
            ferris_core::value!({ "customer": "CUST-1", "currency": "USD" }),
        )
        .await
        .unwrap();
    assert_eq!(kept.get("currency"), Some(&Value::from("USD")));
}

/// A `fetch_from` that resolves back into itself is refused with a typed error.
#[tokio::test]
async fn a_fetch_cycle_is_a_typed_error() {
    const A: &str = "A7 Fetch Cycle A";
    const B: &str = "A7 Fetch Cycle B";
    let meta_a = doctype(
        A,
        vec![
            ferris_schema::FieldMeta {
                options: Some(B.to_string()),
                ..field("b", "Link")
            },
            ferris_schema::FieldMeta {
                fetch_from: Some("b.value".to_string()),
                ..field("value", "Data")
            },
        ],
    );
    let meta_b = doctype(
        B,
        vec![
            ferris_schema::FieldMeta {
                options: Some(A.to_string()),
                ..field("a", "Link")
            },
            ferris_schema::FieldMeta {
                fetch_from: Some("a.value".to_string()),
                ..field("value", "Data")
            },
        ],
    );
    ferris_schema::register_doctype(meta_a.clone());
    ferris_schema::register_doctype(meta_b.clone());
    let engine = engine().await;
    let admin = sysadmin();

    // B first with no link, then A pointing at B. Both values stay empty.
    let b_ctx = EngineContext::new(B, "")
        .with_meta(&meta_b)
        .with_user(&admin)
        .with_explicit_name();
    engine
        .create(&b_ctx, ferris_core::value!({ "name": "B-1" }))
        .await
        .unwrap();
    let a_ctx = EngineContext::new(A, "")
        .with_meta(&meta_a)
        .with_user(&admin)
        .with_explicit_name();
    engine
        .create(&a_ctx, ferris_core::value!({ "name": "A-1", "b": "B-1" }))
        .await
        .unwrap();
    let stored_a = engine.get(&a_ctx, "A-1").await.unwrap();
    assert!(
        stored_a.get("value").is_none_or(Value::is_null),
        "the first hop must stay empty, got {stored_a:?}"
    );
    // Close the loop one side at a time: the first save still reads B with an
    // empty `a`, so it does not recurse. Once both pointers are stored, the
    // chain A.value -> B.value -> A.value is real.
    engine
        .update(&b_ctx, "B-1", ferris_core::value!({ "a": "A-1" }))
        .await
        .unwrap();
    let err = engine
        .update(&b_ctx, "B-1", ferris_core::value!({ "a": "A-1" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(_)),
        "a fetch cycle must be a typed validation error, got {err:?}"
    );
}

/// A link to a document that does not exist is the engine's typed `NotFound`.
#[tokio::test]
async fn a_missing_fetch_source_is_a_typed_error() {
    let customer = customer_meta();
    let invoice = invoice_meta();
    ferris_schema::register_doctype(customer);
    ferris_schema::register_doctype(invoice.clone());
    let engine = engine().await;
    let ctx = context(&invoice, &sysadmin());

    let err = engine
        .create(&ctx, ferris_core::value!({ "customer": "MISSING" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Document(DocumentError::NotFound { .. })),
        "a missing source must be a typed NotFound, got {err:?}"
    );
}

//! Link existence on the write path: create, update, `apply`, child rows,
//! Dynamic Links, `Table MultiSelect` and virtual targets.
//!
//! The checks are batched per target `DocType` and share the operation's
//! connection, so these tests also cover a `$ref`/same-batch row being visible
//! to the check.

use super::*;

const CUSTOMER: &str = "B2LinkCustomer";
const LINE: &str = "B2LinkLine";
const ORDER: &str = "B2LinkOrder";
const VIRTUAL: &str = "B2LinkVirtual";

/// Target, child and source declarations. Idempotent (the registry replaces by
/// name) so every test can call it without ordering constraints.
fn register_link_doctypes() {
    ferris_schema::register_doctype(DoctypeMeta {
        name: CUSTOMER.to_string(),
        fields: vec![field("title", "Data", 0)],
        ..Default::default()
    });
    ferris_schema::register_doctype(DoctypeMeta {
        name: LINE.to_string(),
        is_child_table: true,
        fields: vec![
            field("note", "Data", 0),
            ferris_schema::FieldMeta::link("item", CUSTOMER),
        ],
        ..Default::default()
    });
    ferris_schema::register_doctype(DoctypeMeta {
        name: ORDER.to_string(),
        is_submittable: true,
        fields: vec![
            field("title", "Data", 0),
            // Two links to the same target: the batch must not query twice.
            ferris_schema::FieldMeta::link("customer", CUSTOMER),
            ferris_schema::FieldMeta::link("approver", CUSTOMER),
            // The target `DocType` travels in `owner_type`.
            field("owner_type", "Data", 0),
            ferris_schema::FieldMeta::dynamic_link("owner_name", "owner_type"),
            ferris_schema::FieldMeta::table_multi_select("tags", CUSTOMER),
            ferris_schema::FieldMeta::table("lines", LINE),
            ferris_schema::FieldMeta::link("virtual_ref", VIRTUAL),
        ],
        ..Default::default()
    });
    ferris_schema::register_doctype(DoctypeMeta {
        name: VIRTUAL.to_string(),
        is_virtual: true,
        fields: vec![field("title", "Data", 0)],
        ..Default::default()
    });
}

fn context(doctype: &'static str) -> EngineContext<'static> {
    EngineContext::new(doctype, "").allow_anonymous(true)
}

/// A customer row and the source context.
async fn seed_customer() -> (DocumentEngine, String) {
    register_link_doctypes();
    let engine = engine().await;
    let created = engine
        .create(&context(CUSTOMER), ferris_core::value!({ "title": "Acme" }))
        .await
        .expect("the customer seeds");
    let name = created
        .get("name")
        .and_then(Value::as_str)
        .expect("the customer has a name")
        .to_string();
    (engine, name)
}

fn link_error(error: &Error) -> (&str, &str, &str, &str) {
    match error {
        Error::Validation(ValidationError::LinkNotFound {
            doctype,
            field,
            target,
            value,
        }) => (doctype, field, target, value),
        other => panic!("expected LinkNotFound, got {other:?}"),
    }
}

/// A missing Link fails the create with a typed error naming all four facts.
#[tokio::test]
async fn create_with_a_missing_link_is_refused() {
    let (engine, _customer) = seed_customer().await;
    let err = engine
        .create(
            &context(ORDER),
            ferris_core::value!({
                "title": "bad",
                "customer": "NO-SUCH-CUSTOMER",
            }),
        )
        .await
        .unwrap_err();
    let (doctype, field, target, value) = link_error(&err);
    assert_eq!(doctype, ORDER);
    assert_eq!(field, "customer");
    assert_eq!(target, CUSTOMER);
    assert_eq!(value, "NO-SUCH-CUSTOMER");
}

/// A present Link is accepted.
#[tokio::test]
async fn create_with_an_existing_link_succeeds() {
    let (engine, customer) = seed_customer().await;
    let created = engine
        .create(
            &context(ORDER),
            serde_json::json!({ "title": "ok", "customer": customer.clone() }).into(),
        )
        .await
        .expect("an existing customer is a valid link");
    assert_eq!(
        created.get("customer").and_then(Value::as_str),
        Some(customer.as_str())
    );
}

/// Updating to a missing value is refused; moving back to a present one works.
#[tokio::test]
async fn update_checks_the_new_link_value() {
    let (engine, customer) = seed_customer().await;
    let created = engine
        .create(
            &context(ORDER),
            serde_json::json!({ "title": "ok", "customer": customer.clone() }).into(),
        )
        .await
        .unwrap();
    let name = created
        .get("name")
        .and_then(Value::as_str)
        .expect("name")
        .to_string();

    let err = engine
        .update(
            &context(ORDER),
            &name,
            ferris_core::value!({ "customer": "GONE" }),
        )
        .await
        .unwrap_err();
    let (_, field, _, value) = link_error(&err);
    assert_eq!(field, "customer");
    assert_eq!(value, "GONE");

    let updated = engine
        .update(
            &context(ORDER),
            &name,
            serde_json::json!({ "customer": customer.clone() }).into(),
        )
        .await
        .expect("the stored customer is still valid");
    assert_eq!(
        updated.get("customer").and_then(Value::as_str),
        Some(customer.as_str())
    );
}

/// A Dynamic Link reads its target `DocType` from the sibling field.
#[tokio::test]
async fn dynamic_link_checks_against_the_named_target() {
    let (engine, customer) = seed_customer().await;
    let valid = engine
        .create(
            &context(ORDER),
            ferris_core::value!({
                "title": "dynamic",
                "owner_type": CUSTOMER,
                "owner_name": customer,
            }),
        )
        .await
        .expect("a present dynamic target is valid");
    assert!(valid.get("owner_name").is_some());

    let err = engine
        .create(
            &context(ORDER),
            ferris_core::value!({
                "title": "dynamic-bad",
                "owner_type": CUSTOMER,
                "owner_name": "MISSING-DYNAMIC",
            }),
        )
        .await
        .unwrap_err();
    let (_, field, target, value) = link_error(&err);
    assert_eq!(field, "owner_name");
    assert_eq!(target, CUSTOMER);
    assert_eq!(value, "MISSING-DYNAMIC");
}

/// `Table MultiSelect` validates every name it carries.
#[tokio::test]
async fn table_multiselect_checks_each_name() {
    let (engine, customer) = seed_customer().await;
    let err = engine
        .create(
            &context(ORDER),
            ferris_core::value!({
                "title": "tags",
                "tags": [customer, "UNKNOWN-TAG"],
            }),
        )
        .await
        .unwrap_err();
    let (_, field, target, value) = link_error(&err);
    assert_eq!(field, "tags");
    assert_eq!(target, CUSTOMER);
    assert_eq!(value, "UNKNOWN-TAG");
}

/// Child-table Links are checked too, including the row index in the field path.
#[tokio::test]
async fn child_table_links_are_checked() {
    let (engine, customer) = seed_customer().await;
    let err = engine
        .create(
            &context(ORDER),
            ferris_core::value!({
                "title": "children",
                "lines": [
                    { "note": "first", "item": customer },
                    { "note": "second", "item": "UNKNOWN-LINE-ITEM" },
                ],
            }),
        )
        .await
        .unwrap_err();
    let (_, field, target, value) = link_error(&err);
    assert_eq!(field, "lines[1].item");
    assert_eq!(target, CUSTOMER);
    assert_eq!(value, "UNKNOWN-LINE-ITEM");
}

/// Two links to the same `DocType` are resolved together: a valid pair passes and
/// a single missing value is reported once.
#[tokio::test]
async fn two_links_to_the_same_target_are_one_batch() {
    let (engine, customer) = seed_customer().await;
    engine
        .create(
            &context(ORDER),
            serde_json::json!({
                "title": "two",
                "customer": customer.clone(),
                "approver": customer.clone(),
            })
            .into(),
        )
        .await
        .expect("both references point at the same existing row");

    let err = engine
        .create(
            &context(ORDER),
            ferris_core::value!({
                "title": "two-bad",
                "customer": customer,
                "approver": "MISSING-APPROVER",
            }),
        )
        .await
        .unwrap_err();
    let (_, field, _, value) = link_error(&err);
    assert_eq!(field, "approver");
    assert_eq!(value, "MISSING-APPROVER");
}

/// A virtual target has no table, so the check must defer to its provider.
#[tokio::test]
async fn a_virtual_target_is_not_queried() {
    let (engine, _customer) = seed_customer().await;
    // A decoy `tab…` table with no rows proves the check never runs SQL for a
    // virtual target: a naive query would report the value as missing.
    let table = crate::engine::table_name(VIRTUAL).unwrap();
    engine
        .db
        .execute(&Stmt::new(
            format!("CREATE TABLE {table} (name VARCHAR(255) PRIMARY KEY)"),
            Vec::new(),
        ))
        .await
        .unwrap();
    let created = engine
        .create(
            &context(ORDER),
            ferris_core::value!({
                "title": "virtual",
                "virtual_ref": "anything-the-provider-owns",
            }),
        )
        .await
        .expect("a virtual `DocType` has no `tab` table to query");
    assert_eq!(
        created.get("virtual_ref").and_then(Value::as_str),
        Some("anything-the-provider-owns")
    );
}

/// A submit is a save: it re-validates Links, so a stored reference whose
/// target disappeared cannot be blessed by the transition.
#[tokio::test]
async fn submit_refuses_a_dangling_link() {
    let (engine, customer) = seed_customer().await;
    let created = engine
        .create(
            &context(ORDER),
            serde_json::json!({ "title": "draft", "customer": customer.clone() }).into(),
        )
        .await
        .unwrap();
    let name = created
        .get("name")
        .and_then(Value::as_str)
        .expect("name")
        .to_string();
    engine
        .delete(&context(CUSTOMER), &customer)
        .await
        .expect("the target row is removed");

    let err = engine
        .set_docstatus(&context(ORDER), &name, DocStatus::Submitted)
        .await
        .unwrap_err();
    let (_, field, target, value) = link_error(&err);
    assert_eq!(field, "customer");
    assert_eq!(target, CUSTOMER);
    assert_eq!(value, customer);
}

/// `apply` runs the same check inside its transaction, and an earlier create in
/// the batch is visible to it.
#[tokio::test]
async fn apply_validates_links_inside_the_batch_transaction() {
    let (engine, _customer) = seed_customer().await;
    let written = engine
        .apply(vec![
            ApplyOp {
                ctx: context(CUSTOMER),
                op: ApplyKind::Create(ferris_core::value!({ "title": "batch customer" })),
                reference: Some("customer".to_string()),
            },
            ApplyOp {
                ctx: context(ORDER),
                op: ApplyKind::Create(ferris_core::value!({
                    "title": "batch order",
                    "customer": { "$ref": "customer" },
                })),
                reference: None,
            },
        ])
        .await
        .expect("the batch's own earlier row is a valid link");
    assert_eq!(written.len(), 2);
}

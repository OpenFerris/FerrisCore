//! Batch references: `ApplyOp::reference` and `{"$ref": "<handle>"}` bodies.
//!
//! These pin the P0.2 acceptance that a naming series can mint the invoice name
//! inside the transaction and the rest of the batch still address and link to
//! it: the handle only resolves to a row written earlier, a duplicate handle is
//! an error, and a failed op rolls the whole thing (and the series counter)
//! back.

use super::*;

/// Register a submittable invoice with an automatic naming series.
fn register_invoice(doctype: &str) {
    ferris_schema::register_doctype(DoctypeMeta {
        name: doctype.to_string(),
        is_submittable: true,
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });
}

/// Register a ledger row whose top-level Link and child-table Link both point
/// at `invoice`.
fn register_ledger(doctype: &str, line_doctype: &str, invoice: &str) {
    ferris_schema::register_doctype(DoctypeMeta {
        name: line_doctype.to_string(),
        fields: vec![
            ferris_schema::FieldMeta {
                fieldname: "invoice".to_string(),
                fieldtype: "Link".to_string(),
                options: Some(invoice.to_string()),
                ..Default::default()
            },
            ferris_schema::FieldMeta::data("note"),
        ],
        ..Default::default()
    });
    ferris_schema::register_doctype(DoctypeMeta {
        name: doctype.to_string(),
        fields: vec![
            ferris_schema::FieldMeta::data("title"),
            ferris_schema::FieldMeta {
                fieldname: "invoice".to_string(),
                fieldtype: "Link".to_string(),
                options: Some(invoice.to_string()),
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "lines".to_string(),
                fieldtype: "Table".to_string(),
                options: Some(line_doctype.to_string()),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
}

fn generated(doctype: &str, series: &str) -> EngineContext<'static> {
    EngineContext::new(doctype, series).allow_anonymous(true)
}

/// The acceptance case: a series-minted invoice, a GL row (top-level and child
/// Links) pointing at it through `$ref`, and its submit — all in one `apply`.
#[tokio::test]
async fn apply_links_and_submits_a_series_minted_invoice() {
    const INVOICE: &str = "B2RefInvoiceProbe";
    const LEDGER: &str = "B2RefGlProbe";
    const LINE: &str = "B2RefGlLineProbe";
    register_invoice(INVOICE);
    register_ledger(LEDGER, LINE, INVOICE);

    let engine = engine().await;
    let written = engine
        .apply(vec![
            ApplyOp {
                ctx: generated(INVOICE, "B2REFINV-.#####"),
                op: ApplyKind::Create(ferris_core::value!({ "title": "invoice" })),
                reference: Some("invoice".to_string()),
            },
            ApplyOp {
                ctx: generated(LEDGER, "B2REFGL-.#####"),
                op: ApplyKind::Create(ferris_core::value!({
                    "title": "debit",
                    "invoice": { "$ref": "invoice" },
                    "lines": [{
                        "invoice": { "$ref": "invoice" },
                        "note": "line",
                    }],
                })),
                reference: None,
            },
            ApplyOp {
                ctx: generated(INVOICE, "B2REFINV-.#####"),
                op: ApplyKind::Submit {
                    name: String::new(),
                },
                reference: Some("invoice".to_string()),
            },
        ])
        .await
        .expect("create + linked GL + submit commits as one batch");

    let invoice_name = written[0]
        .get("name")
        .and_then(Value::as_str)
        .expect("the series minted a name")
        .to_string();
    assert_eq!(invoice_name, "B2REFINV-00001");
    assert_eq!(
        written[2].get("docstatus").and_then(Value::as_str),
        Some("submitted"),
        "the submit addressed the invoice through its batch handle"
    );

    let invoice = engine
        .get(&generated(INVOICE, "B2REFINV-.#####"), &invoice_name)
        .await
        .expect("the invoice is committed and submitted");
    assert_eq!(
        invoice.get("docstatus").and_then(Value::as_str),
        Some("submitted")
    );

    let ledger = engine
        .get(&generated(LEDGER, "B2REFGL-.#####"), "B2REFGL-00001")
        .await
        .expect("the ledger row is committed");
    assert_eq!(
        ledger.get("invoice").and_then(Value::as_str),
        Some(invoice_name.as_str()),
        "the top-level Link resolved `$ref` to the minted name"
    );
    let line = ledger
        .get("lines")
        .and_then(Value::as_array)
        .and_then(|lines| lines.first())
        .expect("the child row is stored");
    assert_eq!(
        line.get("invoice").and_then(Value::as_str),
        Some(invoice_name.as_str()),
        "the child-table Link resolved `$ref` too"
    );
}

/// A failing ledger row unwinds the invoice and the naming counter: nothing is
/// written and the next create draws the first series number.
#[tokio::test]
async fn a_failed_linked_create_rolls_back_the_invoice_and_the_counter() {
    const INVOICE: &str = "B2RefRollbackInvoiceProbe";
    const LEDGER: &str = "B2RefRollbackGlProbe";
    const LINE: &str = "B2RefRollbackGlLineProbe";
    const SERIES: &str = "B2REFRB-.#####";
    register_invoice(INVOICE);
    register_ledger(LEDGER, LINE, INVOICE);
    // Make the ledger row fail validation after the invoice and its handle are
    // already written in the transaction.
    ferris_schema::register_doctype(DoctypeMeta {
        name: LEDGER.to_string(),
        fields: vec![
            ferris_schema::FieldMeta {
                fieldname: "title".to_string(),
                fieldtype: "Data".to_string(),
                reqd: true,
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "invoice".to_string(),
                fieldtype: "Link".to_string(),
                options: Some(INVOICE.to_string()),
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    let engine = engine().await;
    let err = engine
        .apply(vec![
            ApplyOp {
                ctx: generated(INVOICE, SERIES),
                op: ApplyKind::Create(ferris_core::value!({ "title": "invoice" })),
                reference: Some("invoice".to_string()),
            },
            ApplyOp {
                ctx: generated(LEDGER, "B2REFRBGL-.#####"),
                op: ApplyKind::Create(ferris_core::value!({
                    "title": "",
                    "invoice": { "$ref": "invoice" },
                })),
                reference: None,
            },
            ApplyOp {
                ctx: generated(INVOICE, SERIES),
                op: ApplyKind::Submit {
                    name: String::new(),
                },
                reference: Some("invoice".to_string()),
            },
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Required(_))),
        "expected the ledger's required-field failure, got {err:?}"
    );

    let (_, invoice_total) = engine
        .list(&generated(INVOICE, SERIES), &ListQuery::default())
        .await
        .expect("the invoice list is readable");
    assert_eq!(invoice_total, 0, "the invoice rolled back");
    let (_, ledger_total) = engine
        .list(
            &generated(LEDGER, "B2REFRBGL-.#####"),
            &ListQuery::default(),
        )
        .await
        .expect("the ledger list is readable");
    assert_eq!(ledger_total, 0, "no ledger row survives");

    let next = engine
        .create(
            &generated(INVOICE, SERIES),
            ferris_core::value!({ "title": "after rollback" }),
        )
        .await
        .expect("a valid invoice is created after the rollback");
    assert_eq!(
        next.get("name").and_then(Value::as_str),
        Some("B2REFRB-00001"),
        "a reverted batch must not consume the invoice series number"
    );
}

/// An unknown `$ref` is a typed error that names the handle, and the invoice
/// created before it is rolled back.
#[tokio::test]
async fn an_unknown_ref_fails_the_batch_and_names_the_handle() {
    const INVOICE: &str = "B2RefUnknownInvoiceProbe";
    const LEDGER: &str = "B2RefUnknownGlProbe";
    const LINE: &str = "B2RefUnknownGlLineProbe";
    register_invoice(INVOICE);
    register_ledger(LEDGER, LINE, INVOICE);

    let engine = engine().await;
    let err = engine
        .apply(vec![
            ApplyOp {
                ctx: generated(INVOICE, "B2REFU-.#####"),
                op: ApplyKind::Create(ferris_core::value!({ "title": "invoice" })),
                reference: Some("invoice".to_string()),
            },
            ApplyOp {
                ctx: generated(LEDGER, "B2REFUGL-.#####"),
                op: ApplyKind::Create(ferris_core::value!({
                    "title": "debit",
                    "invoice": { "$ref": "missing" },
                })),
                reference: None,
            },
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Invalid(ref message)) if message.contains("missing")),
        "the error must name the unknown handle, got {err:?}"
    );
    let (_, total) = engine
        .list(&generated(INVOICE, "B2REFU-.#####"), &ListQuery::default())
        .await
        .expect("the invoice list is readable");
    assert_eq!(total, 0, "the invoice rolled back with the failed batch");
}

/// A forward reference is unknown at the point it is used: handles only see
/// rows written **earlier** in the same batch.
#[tokio::test]
async fn a_forward_ref_is_unknown() {
    const INVOICE: &str = "B2RefForwardInvoiceProbe";
    const LEDGER: &str = "B2RefForwardGlProbe";
    const LINE: &str = "B2RefForwardGlLineProbe";
    register_invoice(INVOICE);
    register_ledger(LEDGER, LINE, INVOICE);

    let engine = engine().await;
    let err = engine
        .apply(vec![
            ApplyOp {
                ctx: generated(LEDGER, "B2REFFGL-.#####"),
                op: ApplyKind::Create(ferris_core::value!({
                    "title": "debit",
                    "invoice": { "$ref": "later" },
                })),
                reference: None,
            },
            ApplyOp {
                ctx: generated(INVOICE, "B2REFF-.#####"),
                op: ApplyKind::Create(ferris_core::value!({ "title": "invoice" })),
                reference: Some("later".to_string()),
            },
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Invalid(ref message)) if message.contains("later")),
        "a handle declared after its use is unknown, got {err:?}"
    );
}

/// Two ops cannot register the same handle, and the duplicate check fires
/// before the second row is written.
#[tokio::test]
async fn a_duplicate_reference_is_an_error() {
    const INVOICE: &str = "B2RefDuplicateInvoiceProbe";
    register_invoice(INVOICE);

    let engine = engine().await;
    let err = engine
        .apply(vec![
            ApplyOp {
                ctx: generated(INVOICE, "B2REFD-.#####"),
                op: ApplyKind::Create(ferris_core::value!({ "title": "first" })),
                reference: Some("dup".to_string()),
            },
            ApplyOp {
                ctx: generated(INVOICE, "B2REFD-.#####"),
                op: ApplyKind::Create(ferris_core::value!({ "title": "second" })),
                reference: Some("dup".to_string()),
            },
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Invalid(ref message)) if message.contains("dup")),
        "the duplicate handle must be named, got {err:?}"
    );
    let (_, total) = engine
        .list(&generated(INVOICE, "B2REFD-.#####"), &ListQuery::default())
        .await
        .expect("the invoice list is readable");
    assert_eq!(total, 0, "the batch rolled back");
}

/// `name` keeps working without a handle, and an op cannot set both.
#[tokio::test]
async fn a_name_still_addresses_a_row_and_name_plus_ref_is_rejected() {
    const INVOICE: &str = "B2RefNameInvoiceProbe";
    register_invoice(INVOICE);

    let engine = engine().await;
    let ctx = generated(INVOICE, "B2REFN-.#####");
    let name = engine
        .create(&ctx, ferris_core::value!({ "title": "by name" }))
        .await
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .expect("a name")
        .to_string();

    let written = engine
        .apply(vec![ApplyOp {
            ctx: generated(INVOICE, "B2REFN-.#####"),
            op: ApplyKind::Submit { name: name.clone() },
            reference: None,
        }])
        .await
        .expect("a submit by name keeps working");
    assert_eq!(
        written[0].get("docstatus").and_then(Value::as_str),
        Some("submitted")
    );

    let err = engine
        .apply(vec![ApplyOp {
            ctx: generated(INVOICE, "B2REFN-.#####"),
            op: ApplyKind::Update {
                name,
                data: ferris_core::value!({ "title": "nope" }),
            },
            reference: Some("handle".to_string()),
        }])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Invalid(ref message)) if message.contains("both")),
        "name + reference must be rejected, got {err:?}"
    );
}

/// `update` and `delete` address the row by handle too.
#[tokio::test]
async fn update_and_delete_resolve_a_reference() {
    const INVOICE: &str = "B2RefEditInvoiceProbe";
    register_invoice(INVOICE);

    let engine = engine().await;
    let written = engine
        .apply(vec![
            ApplyOp {
                ctx: generated(INVOICE, "B2REFE-.#####"),
                op: ApplyKind::Create(ferris_core::value!({ "title": "draft" })),
                reference: Some("row".to_string()),
            },
            ApplyOp {
                ctx: generated(INVOICE, "B2REFE-.#####"),
                op: ApplyKind::Update {
                    name: String::new(),
                    data: ferris_core::value!({ "title": "edited" }),
                },
                reference: Some("row".to_string()),
            },
            ApplyOp {
                ctx: generated(INVOICE, "B2REFE-.#####"),
                op: ApplyKind::Delete {
                    name: String::new(),
                },
                reference: Some("row".to_string()),
            },
        ])
        .await
        .expect("create + update + delete by handle in one batch");
    // A delete contributes no document, so only the create and the update are
    // returned, in op order.
    assert_eq!(written.len(), 2);
    assert_eq!(
        written[1].get("title").and_then(Value::as_str),
        Some("edited")
    );
    let (_, total) = engine
        .list(&generated(INVOICE, "B2REFE-.#####"), &ListQuery::default())
        .await
        .expect("the list is readable");
    assert_eq!(total, 0, "the delete by handle removed the row");
}

//! Lifecycle transitions (`submit`/`cancel`) inside a batch `apply`.
//!
//! These pin the P0.2 contract: the transition runs in the batch
//! transaction, so a create and its submit commit together (or roll back
//! together), and its after-points are delivered once, after the commit. The
//! rules that a repeated submit or a cancel of a draft is a typed conflict
//! belong here too.

use super::*;
use ferris_schema::contract::NamingType;

/// A single `apply` can create the document and submit it in the same
/// transaction: the create, the ledger row and the `Draft -> Submitted`
/// transition all commit together, and the returned transition row carries the
/// final `docstatus`.
#[tokio::test]
async fn apply_creates_and_submits_in_one_transaction() {
    const INVOICE: &str = "B2TxInvoiceProbe";
    const LEDGER: &str = "B2TxLedgerProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: INVOICE.to_string(),
        is_submittable: true,
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });
    ferris_schema::register_doctype(DoctypeMeta {
        name: LEDGER.to_string(),
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });

    let engine = engine().await;
    let written = engine
        .apply(vec![
            ApplyOp {
                ctx: EngineContext::new(INVOICE, "")
                    .with_naming(NamingType::Prompt, None)
                    .allow_anonymous(true),
                op: ApplyKind::Create(ferris_core::value!({
                    "name": "B2TX-INV-1",
                    "title": "invoice",
                })),
                reference: None,
            },
            ApplyOp {
                ctx: EngineContext::new(LEDGER, "B2TXGL-.#####").allow_anonymous(true),
                op: ApplyKind::Create(ferris_core::value!({ "title": "debit" })),
                reference: None,
            },
            ApplyOp {
                ctx: EngineContext::new(INVOICE, "")
                    .with_naming(NamingType::Prompt, None)
                    .allow_anonymous(true),
                op: ApplyKind::Submit {
                    name: "B2TX-INV-1".to_string(),
                },
                reference: None,
            },
        ])
        .await
        .expect("create + ledger + submit commits as one batch");

    assert_eq!(written.len(), 3, "every non-delete op returns its row");
    assert_eq!(
        written[1].get("name").and_then(Value::as_str),
        Some("B2TXGL-00001"),
        "the ledger row is named by the series inside the same transaction"
    );
    assert_eq!(
        written[2].get("docstatus").and_then(Value::as_str),
        Some("submitted"),
        "the submit op returns the transitioned row"
    );

    let stored = engine
        .get(
            &EngineContext::new(INVOICE, "")
                .with_naming(NamingType::Prompt, None)
                .allow_anonymous(true),
            "B2TX-INV-1",
        )
        .await
        .expect("the invoice is committed");
    assert_eq!(
        stored.get("docstatus").and_then(Value::as_str),
        Some("submitted")
    );
    assert!(
        engine
            .get(
                &EngineContext::new(LEDGER, "B2TXGL-.#####").allow_anonymous(true),
                "B2TXGL-00001",
            )
            .await
            .is_ok()
    );
}

/// If any op in the batch fails, the invoice, the ledger row and the naming
/// counter all roll back: nothing was created and the series still hands out
/// its first number afterwards.
#[tokio::test]
async fn a_failed_apply_rolls_back_the_creates_and_the_naming_counter() {
    const INVOICE: &str = "B2TxRollbackInvoiceProbe";
    const LEDGER: &str = "B2TxRollbackLedgerProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: INVOICE.to_string(),
        is_submittable: true,
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });
    ferris_schema::register_doctype(DoctypeMeta {
        name: LEDGER.to_string(),
        fields: vec![ferris_schema::FieldMeta {
            fieldname: "title".to_string(),
            fieldtype: "Data".to_string(),
            reqd: true,
            ..Default::default()
        }],
        ..Default::default()
    });

    let engine = engine().await;
    let err = engine
        .apply(vec![
            ApplyOp {
                ctx: EngineContext::new(INVOICE, "")
                    .with_naming(NamingType::Prompt, None)
                    .allow_anonymous(true),
                op: ApplyKind::Create(ferris_core::value!({
                    "name": "B2TX-RB-1",
                    "title": "invoice",
                })),
                reference: None,
            },
            ApplyOp {
                // The required `title` is empty: the ledger insert mints its
                // name, then validation fails.
                ctx: EngineContext::new(LEDGER, "B2TXRB-.#####").allow_anonymous(true),
                op: ApplyKind::Create(ferris_core::value!({ "title": "" })),
                reference: None,
            },
            ApplyOp {
                ctx: EngineContext::new(INVOICE, "")
                    .with_naming(NamingType::Prompt, None)
                    .allow_anonymous(true),
                op: ApplyKind::Submit {
                    name: "B2TX-RB-1".to_string(),
                },
                reference: None,
            },
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Required(_))),
        "expected the ledger's required-field failure, got {err:?}"
    );

    assert!(
        matches!(
            engine
                .get(
                    &EngineContext::new(INVOICE, "")
                        .with_naming(NamingType::Prompt, None)
                        .allow_anonymous(true),
                    "B2TX-RB-1",
                )
                .await,
            Err(Error::Document(DocumentError::NotFound { .. }))
        ),
        "the invoice must roll back with the failing ledger row"
    );
    let (ledger_docs, ledger_total) = engine
        .list(
            &EngineContext::new(LEDGER, "B2TXRB-.#####").allow_anonymous(true),
            &ListQuery::default(),
        )
        .await
        .expect("the ledger list is readable");
    assert_eq!(ledger_total, 0, "no ledger row survives: {ledger_docs:?}");

    let next = engine
        .create(
            &EngineContext::new(LEDGER, "B2TXRB-.#####").allow_anonymous(true),
            ferris_core::value!({ "title": "after rollback" }),
        )
        .await
        .expect("a valid ledger row is created after the rollback");
    assert_eq!(
        next.get("name").and_then(Value::as_str),
        Some("B2TXRB-00001"),
        "a reverted batch must not consume the ledger's series number"
    );
}

/// A `cancel` op in a batch that later fails is rolled back with the rest: the
/// invoice stays submitted. A successful cancel does persist, and the returned
/// row is the cancelled document.
#[tokio::test]
async fn apply_cancel_commits_and_rolls_back_with_the_batch() {
    const INVOICE: &str = "B2TxCancelInvoiceProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: INVOICE.to_string(),
        is_submittable: true,
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });

    let engine = engine().await;
    let ctx = EngineContext::new(INVOICE, "B2TXC-.#####").allow_anonymous(true);
    let name = engine
        .create(&ctx, ferris_core::value!({ "title": "cancel me" }))
        .await
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .expect("a minted name")
        .to_string();
    engine
        .set_docstatus(&ctx, &name, DocStatus::Submitted)
        .await
        .expect("seed a submitted invoice");

    // A cancel followed by a failing op: the whole batch unwinds, so the
    // invoice is still submitted and the after-points never see a cancel.
    let err = engine
        .apply(vec![
            ApplyOp {
                ctx: EngineContext::new(INVOICE, "B2TXC-.#####").allow_anonymous(true),
                op: ApplyKind::Cancel { name: name.clone() },
                reference: None,
            },
            ApplyOp {
                ctx: EngineContext::new(INVOICE, "B2TXC-.#####").allow_anonymous(true),
                op: ApplyKind::Update {
                    name: "B2TXC-MISSING".to_string(),
                    data: ferris_core::value!({ "title": "would be written" }),
                },
                reference: None,
            },
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Document(DocumentError::NotFound { .. })),
        "the missing row aborts the batch, got {err:?}"
    );
    let stored = engine
        .get(&ctx, &name)
        .await
        .expect("the row is still there");
    assert_eq!(
        stored.get("docstatus").and_then(Value::as_str),
        Some("submitted"),
        "a rolled-back cancel must leave the invoice submitted"
    );

    // A committed cancel persists and returns the cancelled row.
    let written = engine
        .apply(vec![ApplyOp {
            ctx: EngineContext::new(INVOICE, "B2TXC-.#####").allow_anonymous(true),
            op: ApplyKind::Cancel { name: name.clone() },
            reference: None,
        }])
        .await
        .expect("the cancel commits");
    assert_eq!(
        written[0].get("docstatus").and_then(Value::as_str),
        Some("cancelled")
    );
    let stored = engine
        .get(&ctx, &name)
        .await
        .expect("the row is still there");
    assert_eq!(
        stored.get("docstatus").and_then(Value::as_str),
        Some("cancelled")
    );
}

/// The after-points of a transition are delivered once, after the batch
/// commits, and a hook that re-reads the row sees the final `docstatus`.
#[tokio::test]
async fn apply_transition_after_hooks_run_once_after_commit_and_see_the_final_state() {
    use std::sync::{Arc, Mutex};

    const DOCTYPE: &str = "B2TxAfterInvoiceProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        is_submittable: true,
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });

    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    let engine = DocumentEngine::new(db.clone());
    let log: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::new(Mutex::new(Vec::new()));

    // Only the points a submit emits (create does not run OnChange), so the
    // log is exactly the transition's sequence.
    for point in [HookPoint::OnSubmit, HookPoint::OnChange] {
        let log = Arc::clone(&log);
        let hook_db = db.clone();
        let event = point.as_str().to_string();
        HookRegistry::replace_global(
            &format!("b2-p02-transition-{event}"),
            DOCTYPE.to_string(),
            point,
            Box::new(
                move |hook_ctx: &mut HookContext, _doc: &mut dyn DocumentHook| {
                    let log = Arc::clone(&log);
                    let hook_db = hook_db.clone();
                    let event = event.clone();
                    let docname = hook_ctx.docname.clone();
                    Box::pin(async move {
                        // Re-read through a second engine: an uncommitted row
                        // would be `NotFound`, which also fails this test.
                        let nested = DocumentEngine::new(hook_db);
                        let read_ctx = EngineContext::new(DOCTYPE, "")
                            .with_naming(NamingType::Prompt, None)
                            .allow_anonymous(true);
                        let stored = nested.get(&read_ctx, &docname).await?;
                        let status = stored
                            .get("docstatus")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        log.lock().unwrap().push((event, status));
                        Ok(())
                    })
                },
            ),
            0,
            None,
        );
    }

    engine
        .apply(vec![
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "")
                    .with_naming(NamingType::Prompt, None)
                    .allow_anonymous(true),
                op: ApplyKind::Create(ferris_core::value!({
                    "name": "B2TX-AFTER-1",
                    "title": "created and submitted",
                })),
                reference: None,
            },
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "")
                    .with_naming(NamingType::Prompt, None)
                    .allow_anonymous(true),
                op: ApplyKind::Submit {
                    name: "B2TX-AFTER-1".to_string(),
                },
                reference: None,
            },
        ])
        .await
        .expect("the create + submit batch commits");

    assert_eq!(
        *log.lock().unwrap(),
        vec![
            ("on_submit".to_string(), Some("submitted".to_string())),
            ("on_change".to_string(), Some("submitted".to_string())),
        ],
        "each transition point fires exactly once, after the commit, seeing the final state"
    );
}

/// `write-disposition.silent` on a transition reaches the engine context as
/// `suppress_events`, so the plugin forwarder does not re-enter on the write;
/// a loud transition in the same batch is unaffected.
#[tokio::test]
async fn apply_transition_honours_suppress_events() {
    use std::sync::{Arc, Mutex};

    const DOCTYPE: &str = "B2TxSilentInvoiceProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        is_submittable: true,
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });

    let engine = engine().await;
    let ctx = EngineContext::new(DOCTYPE, "B2TXS-.#####").allow_anonymous(true);
    let quiet = engine
        .create(&ctx, ferris_core::value!({ "title": "quiet" }))
        .await
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .expect("a name")
        .to_string();
    let loud = engine
        .create(&ctx, ferris_core::value!({ "title": "loud" }))
        .await
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .expect("a name")
        .to_string();

    let seen: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let seen = Arc::clone(&seen);
        HookRegistry::replace_global(
            "b2-p02-transition-silent",
            DOCTYPE.to_string(),
            HookPoint::OnSubmit,
            Box::new(move |ctx: &mut HookContext, _doc: &mut dyn DocumentHook| {
                let seen = Arc::clone(&seen);
                let suppressed = ctx.suppress_events();
                Box::pin(async move {
                    seen.lock().unwrap().push(suppressed);
                    Ok(())
                })
            }),
            0,
            None,
        );
    }

    engine
        .apply(vec![
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "B2TXS-.#####")
                    .allow_anonymous(true)
                    .suppress_events(),
                op: ApplyKind::Submit { name: quiet },
                reference: None,
            },
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "B2TXS-.#####").allow_anonymous(true),
                op: ApplyKind::Submit { name: loud },
                reference: None,
            },
        ])
        .await
        .expect("both transitions commit");

    assert_eq!(
        *seen.lock().unwrap(),
        [true, false],
        "the silent transition must not re-enter the plugin forwarder"
    );
}

/// A repeated submit and a cancel of a draft are `conflict`, not silent no-ops:
/// the stored state disagrees with the request, and the caller has to re-read
/// the document before choosing an action.
#[tokio::test]
async fn apply_rejects_submit_of_submitted_and_cancel_of_draft() {
    const DOCTYPE: &str = "B2TxConflictInvoiceProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        is_submittable: true,
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });

    let engine = engine().await;
    let ctx = EngineContext::new(DOCTYPE, "B2TXCF-.#####").allow_anonymous(true);
    let draft = engine
        .create(&ctx, ferris_core::value!({ "title": "still a draft" }))
        .await
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .expect("a name")
        .to_string();
    let submitted = engine
        .create(&ctx, ferris_core::value!({ "title": "already submitted" }))
        .await
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .expect("a name")
        .to_string();
    engine
        .set_docstatus(&ctx, &submitted, DocStatus::Submitted)
        .await
        .expect("seed a submitted invoice");

    let err = engine
        .apply(vec![ApplyOp {
            ctx: EngineContext::new(DOCTYPE, "B2TXCF-.#####").allow_anonymous(true),
            op: ApplyKind::Submit {
                name: submitted.clone(),
            },
            reference: None,
        }])
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Document(DocumentError::InvalidTransition { ref from, ref to, .. })
                if from == "submitted" && to == "submitted"
        ),
        "a repeated submit is a typed conflict, got {err:?}"
    );

    let err = engine
        .apply(vec![ApplyOp {
            ctx: EngineContext::new(DOCTYPE, "B2TXCF-.#####").allow_anonymous(true),
            op: ApplyKind::Cancel { name: draft },
            reference: None,
        }])
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Document(DocumentError::InvalidTransition { ref from, ref to, .. })
                if from == "draft" && to == "cancelled"
        ),
        "cancelling a draft is a typed conflict, got {err:?}"
    );
}

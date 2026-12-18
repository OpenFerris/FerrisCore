//! Batch-write lifecycle tests: `apply`, `create_bulk` and the deferred
//! `after_*` delivery.
//!
//! Every batch path writes its rows inside one transaction, collects the
//! after-points with the written documents and delivers them only once the
//! transaction commits. These tests pin both halves of that contract: a
//! committed batch fires each point exactly once per document (in order), and a
//! reverted batch fires none. The `OnSubmit` test belongs here too because it is
//! the same rule on a single transition: the handler re-reads a committed row.

use super::*;

/// A submit's `OnSubmit` handler must re-read the row as **submitted**: the
/// after-points run after `COMMIT`, so the transaction which wrote the new
/// `docstatus` is no longer holding an uncommitted row.
#[tokio::test]
async fn on_submit_rereads_the_document_as_submitted() {
    use std::sync::{Arc, Mutex};

    const DOCTYPE: &str = "B2SubmitRereadProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        is_submittable: true,
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });

    // A cloneable pool so the hook can open a read while the engine still owns
    // the (already committed) transaction handle.
    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    let engine = DocumentEngine::new(db.clone());
    let ctx = EngineContext::new(DOCTYPE, "B2SR-.#####").allow_anonymous(true);
    let name = engine
        .create(&ctx, ferris_core::value!({ "title": "submit me" }))
        .await
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .expect("a name")
        .to_string();

    let seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let hook_db = db.clone();
    let hook_seen = Arc::clone(&seen);
    HookRegistry::replace_global(
        "b2-submit-rereads-the-row",
        DOCTYPE.to_string(),
        HookPoint::OnSubmit,
        Box::new(
            move |hook_ctx: &mut HookContext, _doc: &mut dyn DocumentHook| {
                let db = hook_db.clone();
                let docname = hook_ctx.docname.clone();
                let seen = Arc::clone(&hook_seen);
                Box::pin(async move {
                    let nested = DocumentEngine::new(db);
                    let read_ctx = EngineContext::new(DOCTYPE, "B2SR-.#####").allow_anonymous(true);
                    let stored = nested.get(&read_ctx, &docname).await?;
                    *seen.lock().unwrap() = stored
                        .get("docstatus")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    Ok(())
                })
            },
        ),
        0,
        None,
    );

    engine
        .set_docstatus(&ctx, &name, DocStatus::Submitted)
        .await
        .unwrap();
    assert_eq!(
        seen.lock().unwrap().as_deref(),
        Some("submitted"),
        "the OnSubmit handler must observe the committed transition"
    );
}

/// A reverted `apply` must not fire a single after-* point: the row those
/// points describe was rolled back, so a listener (the plugin forwarder, a
/// notification, a nested write) would be reacting to a document that never
/// existed. The hooks are collected inside the transaction and only delivered
/// once it commits.
#[tokio::test]
async fn a_rolled_back_apply_emits_no_after_hooks() {
    use std::sync::{Arc, Mutex};

    const DOCTYPE: &str = "B2ApplyRollbackProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });
    let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    for point in [
        HookPoint::AfterInsert,
        HookPoint::AfterSave,
        HookPoint::OnUpdate,
        HookPoint::OnChange,
    ] {
        let log = Arc::clone(&log);
        let event = point.as_str().to_string();
        HookRegistry::replace_global(
            &format!("b2-apply-rollback-{event}"),
            DOCTYPE.to_string(),
            point,
            Box::new(move |_ctx: &mut HookContext, _doc: &mut dyn DocumentHook| {
                let log = Arc::clone(&log);
                let event = event.clone();
                Box::pin(async move {
                    log.lock().unwrap().push(event);
                    Ok(())
                })
            }),
            0,
            None,
        );
    }

    let engine = engine().await;
    let err = engine
        .apply(vec![
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "B2AR-.#####").allow_anonymous(true),
                op: ApplyKind::Upsert(ferris_core::value!({ "title": "rolled back" })),
                reference: None,
            },
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "B2AR-.#####").allow_anonymous(true),
                op: ApplyKind::Update {
                    name: "B2AR-99999".to_string(),
                    data: ferris_core::value!({ "title": "nope" }),
                },
                reference: None,
            },
        ])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Document(DocumentError::NotFound { .. })),
        "{err}"
    );
    assert!(
        log.lock().unwrap().is_empty(),
        "a reverted batch must announce nothing, got {:?}",
        *log.lock().unwrap()
    );
}

/// A committed `apply` delivers the after-* points exactly once per document,
/// in op order, with the same per-document sequence a single call uses: an
/// insert gets `AfterInsert` + `OnUpdate`; an update gets `AfterSave` +
/// `OnUpdate` + `OnChange` (the title changed). Deferring them to after the
/// commit must not duplicate or drop a point.
#[tokio::test]
async fn a_committed_apply_emits_one_after_hook_sequence_per_document() {
    use std::sync::{Arc, Mutex};

    const DOCTYPE: &str = "B2ApplyAfterProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });

    let engine = engine().await;
    let ctx = EngineContext::new(DOCTYPE, "B2AA-.#####").allow_anonymous(true);
    let existing = engine
        .create(&ctx, ferris_core::value!({ "title": "seed" }))
        .await
        .unwrap()
        .get("name")
        .and_then(Value::as_str)
        .expect("a seeded name")
        .to_string();

    // Registered after the seed so only the batch is counted.
    let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    for point in [
        HookPoint::AfterInsert,
        HookPoint::AfterSave,
        HookPoint::OnUpdate,
        HookPoint::OnChange,
    ] {
        let log = Arc::clone(&log);
        let event = point.as_str().to_string();
        HookRegistry::replace_global(
            &format!("b2-apply-after-{event}"),
            DOCTYPE.to_string(),
            point,
            Box::new(
                move |hook_ctx: &mut HookContext, _doc: &mut dyn DocumentHook| {
                    let log = Arc::clone(&log);
                    let event = event.clone();
                    let docname = hook_ctx.docname.clone();
                    Box::pin(async move {
                        log.lock().unwrap().push(format!("{event}:{docname}"));
                        Ok(())
                    })
                },
            ),
            0,
            None,
        );
    }

    let written = engine
        .apply(vec![
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "B2AA-.#####").allow_anonymous(true),
                op: ApplyKind::Upsert(ferris_core::value!({
                    "name": (existing.clone()),
                    "title": "edited",
                })),
                reference: None,
            },
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "B2AA-.#####").allow_anonymous(true),
                op: ApplyKind::Upsert(ferris_core::value!({ "title": "fresh" })),
                reference: None,
            },
        ])
        .await
        .unwrap();
    assert_eq!(written.len(), 2);
    let fresh = written[1]
        .get("name")
        .and_then(Value::as_str)
        .expect("a minted name")
        .to_string();

    assert_eq!(
        *log.lock().unwrap(),
        vec![
            format!("after_save:{existing}"),
            format!("on_update:{existing}"),
            format!("on_change:{existing}"),
            format!("after_insert:{fresh}"),
            format!("on_update:{fresh}"),
        ],
        "each committed document gets exactly its own after-point sequence"
    );
}

/// A batch can create a row and update it through its `reference`; both ops
/// use the shape resolved before the transaction opened, so the second op sees
/// the row the first wrote and the returned document is the updated one.
#[tokio::test]
async fn apply_creates_and_updates_a_row_in_one_batch() {
    const DOCTYPE: &str = "B2ApplyCreateUpdateProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });

    let engine = engine().await;
    let written = engine
        .apply(vec![
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "B2CU-.#####").allow_anonymous(true),
                op: ApplyKind::Create(ferris_core::value!({ "title": "first" })),
                reference: Some("row".to_string()),
            },
            ApplyOp {
                ctx: EngineContext::new(DOCTYPE, "B2CU-.#####").allow_anonymous(true),
                op: ApplyKind::Update {
                    name: String::new(),
                    data: ferris_core::value!({ "title": "second" }),
                },
                reference: Some("row".to_string()),
            },
        ])
        .await
        .unwrap();
    assert_eq!(written.len(), 2);
    assert_eq!(
        written[1].get("title").and_then(Value::as_str),
        Some("second"),
        "the update must be the row the create wrote"
    );
    assert_eq!(
        written[0].get("name"),
        written[1].get("name"),
        "both ops address the same document"
    );
}

/// A rolled-back `create_bulk` must not fire a single after-* point either:
/// the rows (and their minted names) were reverted, so a listener would be
/// reacting to documents that never existed. This is the `create_bulk`
/// counterpart of `a_rolled_back_apply_emits_no_after_hooks`.
#[tokio::test]
async fn a_rolled_back_bulk_create_emits_no_after_hooks() {
    use std::sync::{Arc, Mutex};

    const DOCTYPE: &str = "B2BulkRollbackEventsProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        fields: vec![ferris_schema::FieldMeta {
            fieldname: "title".to_string(),
            fieldtype: "Data".to_string(),
            reqd: true,
            ..Default::default()
        }],
        ..Default::default()
    });

    let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    for point in [HookPoint::AfterInsert, HookPoint::OnUpdate] {
        let log = Arc::clone(&log);
        let event = point.as_str().to_string();
        HookRegistry::replace_global(
            &format!("b2-bulk-rollback-{event}"),
            DOCTYPE.to_string(),
            point,
            Box::new(move |_ctx: &mut HookContext, _doc: &mut dyn DocumentHook| {
                let log = Arc::clone(&log);
                let event = event.clone();
                Box::pin(async move {
                    log.lock().unwrap().push(event);
                    Ok(())
                })
            }),
            0,
            None,
        );
    }

    let engine = engine().await;
    let ctx = EngineContext::new(DOCTYPE, "B2BRE-.#####").allow_anonymous(true);
    // The second body has no usable `title` (the Desk sends `""` for a cleared
    // required input), so the first row is written, then validation fails and
    // the whole batch unwinds.
    let err = engine
        .create_bulk(
            &ctx,
            vec![
                ferris_core::value!({ "title": "written then reverted" }),
                ferris_core::value!({ "title": "" }),
            ],
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Required(_))),
        "expected the required-field failure, got {err:?}"
    );
    assert!(
        log.lock().unwrap().is_empty(),
        "a reverted bulk create must announce nothing, got {:?}",
        *log.lock().unwrap()
    );
}

/// A rolled-back `create_bulk` must not burn a naming-series number: the mint
/// happens inside the batch transaction, like `apply`'s upsert, so the counter
/// unwinds with the rows. The next create draws the name the batch would have
/// used.
#[tokio::test]
async fn a_rolled_back_bulk_create_does_not_burn_a_series_number() {
    const DOCTYPE: &str = "B2BulkNamingRollbackProbe";
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        fields: vec![ferris_schema::FieldMeta {
            fieldname: "title".to_string(),
            fieldtype: "Data".to_string(),
            reqd: true,
            ..Default::default()
        }],
        ..Default::default()
    });

    let engine = engine().await;
    let ctx = EngineContext::new(DOCTYPE, "B2BN-.#####").allow_anonymous(true);

    // The second body has no usable `title` (the Desk sends `""` for a cleared
    // required input), so validation fails after both names were minted and the
    // first row was written; the whole batch unwinds.
    let err = engine
        .create_bulk(
            &ctx,
            vec![
                ferris_core::value!({ "title": "first" }),
                ferris_core::value!({ "title": "" }),
            ],
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Validation(ValidationError::Required(_))),
        "expected the required-field failure, got {err:?}"
    );

    // Nothing persisted, and the counter is back where it was.
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "after rollback" }))
        .await
        .unwrap();
    assert_eq!(
        created.get("name").and_then(|v| v.as_str()),
        Some("B2BN-00001"),
        "a reverted bulk create must not consume a naming-series number"
    );
}

use super::*;

#[tokio::test]
async fn a_registered_workflow_gates_a_transition() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::{
        StateStyle, Workflow, WorkflowState, WorkflowTransition, global_workflow_engine,
    };

    // A doctype name no other test uses, so the process-global workflow registry
    // cannot leak into them (there is one registry per process).
    let doctype = "WorkflowGateDoc";
    global_workflow_engine()
        .register(Workflow {
            name: "Gate".to_string(),
            doctype: doctype.to_string(),
            initial_state: "Open".to_string(),
            states: vec![
                WorkflowState {
                    state: "Open".to_string(),
                    label: None,
                    style: StateStyle::Default,
                    doc_status: DocStatus::Draft,
                    allow_edit: vec![],
                    allowed_actions: vec![],
                    auto_assign: None,
                    capabilities: vec![
                        "write".into(),
                        "delete".into(),
                        "rename".into(),
                        "submit".into(),
                    ],
                    color: None,
                },
                WorkflowState {
                    state: "Approved".to_string(),
                    label: None,
                    style: StateStyle::Default,
                    doc_status: DocStatus::Submitted,
                    allow_edit: vec![],
                    allowed_actions: vec![],
                    auto_assign: None,
                    capabilities: vec!["cancel".into()],
                    color: None,
                },
            ],
            // Only `Submit` is declared; `Cancel` is not.
            transitions: vec![WorkflowTransition {
                name: None,
                action: "Submit".to_string(),
                from_state: "Open".to_string(),
                to_state: "Approved".to_string(),
                allowed_roles: vec![],
                condition: None,
                required_fields: vec![],
                notify: false,
                label: None,
                capability: None,
            }],
        })
        .expect("register the gating workflow once");

    let engine = engine().await;
    let ctx = EngineContext::new(doctype, "WG-.#####").allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "gate me" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    // The declared transition is allowed.
    let submitted = engine
        .set_docstatus(&ctx, &name, DocStatus::Submitted)
        .await
        .expect("the workflow declares Open -> Approved on Submit");
    assert_eq!(
        submitted.get("docstatus").and_then(|v| v.as_str()),
        Some("submitted")
    );

    // `Submitted -> Cancelled` is a legal `DocStatus` move, but the workflow has
    // no transition for it, so the workflow refuses. Without DOC6 this call
    // would succeed on `can_transition_to` alone.
    let err = engine
        .set_docstatus(&ctx, &name, DocStatus::Cancelled)
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Workflow(_)),
        "the workflow must refuse a transition it does not declare, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// DOC7 — version history is recorded on the write path
// ---------------------------------------------------------------------------

/// DOC7: a write through the engine records a version, and
/// the version survives a round trip through `VersionManager::get_versions`.
///
/// Before the wiring, `tab_version` was cascaded on delete but nothing ever
/// inserted a row, so history was always empty.
#[tokio::test]
async fn the_engine_records_version_history() {
    let _lock = crate::test_scope::lock();
    use crate::versioning::{ChangeType, VersionManager};

    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    register_common_doctypes();
    let engine = DocumentEngine::new(db.clone());
    let ctx = EngineContext::new("Versioned", "V-.#####").allow_anonymous(true);

    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "first" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    let manager = VersionManager::with_db(db);
    let versions = manager.get_versions("Versioned", &name).await.unwrap();
    assert_eq!(versions.len(), 1, "an insert records exactly one version");
    assert_eq!(versions[0].version, 1);
    assert_eq!(versions[0].change_type, ChangeType::Create);
    assert_eq!(
        versions[0].data.get("title").and_then(|v| v.as_str()),
        Some("first"),
        "the recorded version is the document the engine stored"
    );

    // An update appends a second version, numbered after the first.
    engine
        .update(&ctx, &name, ferris_core::value!({ "title": "second" }))
        .await
        .unwrap();
    let versions = manager.get_versions("Versioned", &name).await.unwrap();
    assert_eq!(versions.len(), 2, "an update appends a version");
    assert_eq!(versions[1].version, 2);
    assert_eq!(versions[1].change_type, ChangeType::Update);
    assert_eq!(
        versions[1].data.get("title").and_then(|v| v.as_str()),
        Some("second")
    );
}

/// DOC7: submit, cancel, rename and delete are recorded by the engine too, so
/// the API layer no longer needs a second writer.
#[tokio::test]
async fn transitions_rename_and_delete_record_history() {
    let _lock = crate::test_scope::lock();
    use crate::versioning::{ChangeType, VersionManager};

    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    register_common_doctypes();
    let engine = DocumentEngine::new(db.clone());
    let meta = DoctypeMeta {
        name: "History".to_string(),
        module: "Test".to_string(),
        allow_rename: true,
        ..Default::default()
    };
    let ctx = EngineContext::new("History", "H-.#####")
        .allow_anonymous(true)
        .with_meta(&meta);

    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "h" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    let manager = VersionManager::with_db(db.clone());

    // Rename is a draft operation now (DOC-15); it carries the history to the
    // new name instead of orphaning it.
    engine.rename(&ctx, &name, "H-RENAMED").await.unwrap();
    assert!(
        manager
            .get_versions("History", &name)
            .await
            .unwrap()
            .is_empty(),
        "the old name must not keep the history"
    );
    let renamed = "H-RENAMED";
    assert_eq!(
        manager
            .get_versions("History", renamed)
            .await
            .unwrap()
            .len(),
        1,
        "the Create version moved with the document"
    );

    engine
        .set_docstatus(&ctx, renamed, DocStatus::Submitted)
        .await
        .unwrap();
    engine
        .set_docstatus(&ctx, renamed, DocStatus::Cancelled)
        .await
        .unwrap();
    let versions = manager.get_versions("History", renamed).await.unwrap();
    assert_eq!(
        versions.iter().map(|v| v.change_type).collect::<Vec<_>>(),
        vec![ChangeType::Create, ChangeType::Submit, ChangeType::Cancel]
    );

    // SEC-07/DX-01: a cancelled document keeps its history and gains a trash
    // row, so cancelling and deleting cannot erase the evidence.
    engine.delete(&ctx, renamed).await.unwrap();
    let versions = manager.get_versions("History", "H-RENAMED").await.unwrap();
    assert_eq!(
        versions.iter().map(|v| v.change_type).collect::<Vec<_>>(),
        vec![
            ChangeType::Create,
            ChangeType::Submit,
            ChangeType::Cancel,
            ChangeType::Delete
        ]
    );
    assert!(
        versions.last().unwrap().data.is_empty(),
        "the delete marker carries no document body"
    );
    let trash = engine
        .deleted_documents("History", "H-RENAMED")
        .await
        .unwrap();
    assert_eq!(trash.len(), 1, "the cancelled document is in the trash");
    assert_eq!(
        trash[0].data.get("title").and_then(|v| v.as_str()),
        Some("h"),
        "the trash row holds the complete snapshot"
    );
}

/// Framework audit/log DocTypes are their own history: a write must not append
/// a second full snapshot to `tab_version`. A business DocType keeps recording,
/// so the skip is narrow rather than a disable switch.
#[tokio::test]
async fn framework_log_doctypes_do_not_record_version_history() {
    let _lock = crate::test_scope::lock();
    let engine = engine().await;
    let db = engine.db();
    let log_ctx = EngineContext::new("Audit Event", "").allow_anonymous(true);
    engine
        .create(&log_ctx, ferris_core::value!({ "title": "an audit row" }))
        .await
        .unwrap();

    let business_ctx = EngineContext::new("Versioned", "VL-.#####").allow_anonymous(true);
    engine
        .create(
            &business_ctx,
            ferris_core::value!({ "title": "a business row" }),
        )
        .await
        .unwrap();

    let count = |doctype: &'static str| {
        let db = db.clone();
        async move {
            db.fetch_one(&Stmt::new(
                format!(
                    "SELECT COUNT(*) AS n FROM {} WHERE doctype = ?",
                    crate::versioning::TAB_VERSION
                ),
                vec![Value::from(doctype)],
            ))
            .await
            .unwrap()
            .count("n")
        }
    };
    assert_eq!(
        count("Audit Event").await,
        0,
        "a framework log DocType must not write a version row"
    );
    assert!(
        count("Versioned").await > 0,
        "a business DocType must keep its history"
    );
}

// ---------------------------------------------------------------------------
// DOC8 — a share grants access where the role rules deny
// ---------------------------------------------------------------------------

/// DOC8: a stored share grants `Read` and `Write` to a user
/// the role rules refuse, and the share does not widen anyone else's access.
///
/// Before the wiring, `ShareManager` had no production caller: `tab_share` was
/// cascaded on delete but never written, so a shared document did not exist as a
/// concept.
#[tokio::test]
async fn a_share_grants_access_where_roles_deny() {
    let _lock = crate::test_scope::lock();
    use crate::sharing::{ShareManager, SharePermission};

    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    register_common_doctypes();
    let engine = DocumentEngine::new(db.clone());
    let admin = sysadmin();
    let alice = plain_user();
    let admin_ctx = EngineContext::new("Shared", "S-.#####").with_user(&admin);
    let alice_ctx = EngineContext::new("Shared", "S-.#####").with_user(&alice);

    let created = engine
        .create(&admin_ctx, ferris_core::value!({ "title": "secret" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    // Baseline: alice is refused by the role rules on the admin-owned document.
    let err = engine.get(&alice_ctx, &name).await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::Authz(ferris_core::AuthzError::PermissionDenied { .. })
        ),
        "expected a denial before the share, got {err:?}"
    );

    // Grant read + write to alice.
    let shares = ShareManager::with_db(db.clone());
    shares.init().await.unwrap();
    shares
        .share(
            "Shared",
            &name,
            "alice@local",
            vec![SharePermission::Read, SharePermission::Write],
            "admin@local",
        )
        .await
        .unwrap();

    // Now alice can read and write the document she does not own.
    let read = engine
        .get(&alice_ctx, &name)
        .await
        .expect("the share grants Read");
    assert_eq!(read.get("title").and_then(|v| v.as_str()), Some("secret"));
    engine
        .update(
            &alice_ctx,
            &name,
            ferris_core::value!({ "title": "edited by alice" }),
        )
        .await
        .expect("the share grants Write");

    // A third party with no share is still refused — the grant is per user.
    let mut bob = ferris_core::User::system_user("bob@local".to_string(), "Bob".to_string());
    bob.id = "bob@local".to_string();
    let bob_ctx = EngineContext::new("Shared", "S-.#####").with_user(&bob);
    let err = engine.get(&bob_ctx, &name).await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::Authz(ferris_core::AuthzError::PermissionDenied { .. })
        ),
        "a share must not widen access for an unrelated user, got {err:?}"
    );
}

/// DOC8: a shared document appears in the caller's `list`, even though it is not
/// in the caller's role scope.
#[tokio::test]
async fn a_shared_document_appears_in_the_list() {
    let _lock = crate::test_scope::lock();
    use crate::ListQuery;
    use crate::sharing::{ShareManager, SharePermission};

    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    register_common_doctypes();
    let engine = DocumentEngine::new(db.clone());
    let admin = sysadmin();
    let alice = plain_user();
    let admin_ctx = EngineContext::new("ListShared", "L-.#####").with_user(&admin);
    let alice_ctx = EngineContext::new("ListShared", "L-.#####").with_user(&alice);

    let created = engine
        .create(&admin_ctx, ferris_core::value!({ "title": "shared row" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    // Baseline: the list is empty for alice.
    let (rows, _) = engine
        .list(&alice_ctx, &ListQuery::default())
        .await
        .unwrap();
    assert!(rows.is_empty(), "alice starts with no visible documents");

    let shares = ShareManager::with_db(db.clone());
    shares.init().await.unwrap();
    shares
        .share(
            "ListShared",
            &name,
            "alice@local",
            vec![SharePermission::Read],
            "admin@local",
        )
        .await
        .unwrap();

    let (rows, total) = engine
        .list(&alice_ctx, &ListQuery::default())
        .await
        .unwrap();
    assert_eq!(total, 1, "the shared document is counted once");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get("name").and_then(|v| v.as_str()),
        Some(name.as_str()),
        "the shared document is the one listed"
    );
}

#[tokio::test]
async fn insert_validates_a_workflow_state() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::{
        StateStyle, Workflow, WorkflowState, WorkflowTransition, global_workflow_engine,
    };

    let doctype = "WorkflowInsertDoc";
    global_workflow_engine()
        .register(Workflow {
            name: "Insert Gate".to_string(),
            doctype: doctype.to_string(),
            initial_state: "Open".to_string(),
            states: vec![
                WorkflowState {
                    state: "Open".to_string(),
                    label: None,
                    style: StateStyle::Default,
                    doc_status: DocStatus::Draft,
                    allow_edit: vec![],
                    allowed_actions: vec![],
                    auto_assign: None,
                    capabilities: Vec::new(),
                    color: None,
                },
                WorkflowState {
                    state: "Pending".to_string(),
                    label: None,
                    style: StateStyle::Warning,
                    doc_status: DocStatus::Draft,
                    allow_edit: vec![],
                    allowed_actions: vec![],
                    auto_assign: None,
                    capabilities: vec![
                        "write".into(),
                        "delete".into(),
                        "rename".into(),
                        "submit".into(),
                    ],
                    color: None,
                },
                WorkflowState {
                    state: "Approved".to_string(),
                    label: None,
                    style: StateStyle::Success,
                    doc_status: DocStatus::Submitted,
                    allow_edit: vec![],
                    allowed_actions: vec![],
                    auto_assign: None,
                    capabilities: Vec::new(),
                    color: None,
                },
            ],
            transitions: vec![
                WorkflowTransition {
                    name: None,
                    action: "Submit".to_string(),
                    from_state: "Open".to_string(),
                    to_state: "Pending".to_string(),
                    allowed_roles: vec![],
                    condition: None,
                    required_fields: vec![],
                    notify: false,
                    label: None,
                    capability: None,
                },
                WorkflowTransition {
                    name: None,
                    action: "Approve".to_string(),
                    from_state: "Pending".to_string(),
                    to_state: "Approved".to_string(),
                    allowed_roles: vec![],
                    condition: None,
                    required_fields: vec![],
                    notify: false,
                    label: None,
                    capability: None,
                },
                WorkflowTransition {
                    name: None,
                    action: "Approve".to_string(),
                    from_state: "Open".to_string(),
                    to_state: "Approved".to_string(),
                    allowed_roles: vec![],
                    condition: None,
                    required_fields: vec![],
                    notify: false,
                    label: None,
                    capability: None,
                },
            ],
        })
        .expect("register the insert-gating workflow once");

    let engine = engine().await;
    let ctx = EngineContext::new(doctype, "").allow_anonymous(true);

    let initial = engine
        .create(
            &ctx,
            ferris_core::value!({ "title": "initial", "workflow_state": "Open" }),
        )
        .await
        .expect("the initial state is valid on insert");
    assert_eq!(
        initial.get("workflow_state").and_then(Value::as_str),
        Some("Open")
    );

    let reachable = engine
        .create(
            &ctx,
            ferris_core::value!({ "title": "reachable", "workflow_state": "Pending" }),
        )
        .await
        .expect("a declared draft transition is valid on insert");
    assert_eq!(
        reachable.get("workflow_state").and_then(Value::as_str),
        Some("Pending")
    );

    let submitted = engine
        .create(
            &ctx,
            ferris_core::value!({ "title": "submitted", "workflow_state": "Approved" }),
        )
        .await;
    assert!(
        matches!(submitted, Err(Error::Validation(_))),
        "an insert always creates a draft, got {submitted:?}"
    );

    let no_workflow = EngineContext::new("Note", "").allow_anonymous(true);
    let refused = engine
        .create(
            &no_workflow,
            ferris_core::value!({ "title": "refused", "workflow_state": "Open" }),
        )
        .await;
    assert!(
        matches!(refused, Err(Error::Validation(_))),
        "a doctype without a workflow must refuse workflow_state, got {refused:?}"
    );
}

// ---------------------------------------------------------------------------
// B1 — workflow capabilities gate the document engine
// ---------------------------------------------------------------------------

fn cap_workflow(doctype: &str, caps: &[&str]) -> crate::workflow::Workflow {
    use crate::workflow::{StateStyle, Workflow, WorkflowState, WorkflowTransition};
    use ferris_core::DocStatus;
    Workflow {
        name: format!("{doctype} wf"),
        doctype: doctype.to_string(),
        initial_state: "Draft".to_string(),
        states: vec![WorkflowState {
            state: "Draft".to_string(),
            label: None,
            style: StateStyle::Default,
            doc_status: DocStatus::Draft,
            allow_edit: vec![],
            allowed_actions: vec![],
            auto_assign: None,
            capabilities: caps.iter().map(|c| (*c).to_string()).collect(),
            color: None,
        }],
        transitions: vec![],
    }
}

#[tokio::test]
async fn cap_write_absent_blocks_update_present_allows() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::global_workflow_engine;
    let no_write = "CapWriteAbsentDoc";
    let with_write = "CapWritePresentDoc";
    let _ = global_workflow_engine().register(cap_workflow(no_write, &[]));
    let _ = global_workflow_engine().register(cap_workflow(with_write, &["write"]));

    for (doctype, should_fail) in [(no_write, true), (with_write, false)] {
        ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
            name: doctype.to_string(),
            fields: vec![field_meta("title", "Data", 0)],
            ..Default::default()
        });
        let engine = engine().await;
        let meta = ferris_schema::get_doctype(doctype).unwrap();
        let ctx = EngineContext::new(doctype, "CW-.#####")
            .with_meta(meta.as_ref())
            .allow_anonymous(true);
        let created = engine
            .create(&ctx, ferris_core::value!({ "title": "x" }))
            .await
            .unwrap();
        let name = created.get("name").unwrap().as_str().unwrap().to_string();
        let result = engine
            .update(&ctx, &name, ferris_core::value!({ "title": "y" }))
            .await;
        if should_fail {
            let err = result.unwrap_err();
            assert!(matches!(err, Error::Validation(_)), "{err:?}");
        } else {
            let updated = result.unwrap();
            assert_eq!(updated.get("title").and_then(Value::as_str), Some("y"));
        }
    }
}

#[tokio::test]
async fn cap_delete_absent_blocks_delete_submitted_stays_blocked() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::global_workflow_engine;
    use ferris_core::DocStatus;
    // no delete capability
    let no_delete = "CapDeleteAbsentDoc";
    let _ = global_workflow_engine().register(cap_workflow(no_delete, &[]));
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: no_delete.to_string(),
        is_submittable: true,
        fields: vec![field_meta("title", "Data", 0)],
        ..Default::default()
    });
    let engine = engine().await;
    let meta = ferris_schema::get_doctype(no_delete).unwrap();
    let ctx = EngineContext::new(no_delete, "CD-.#####")
        .with_meta(meta.as_ref())
        .allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    let err = engine.delete(&ctx, &name).await.unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("is not deletable from workflow state"),
        "{err}"
    );

    // base Submitted stays blocked even if state advertises delete
    let sub = "CapDeleteSubmittedDoc";
    use crate::workflow::{StateStyle, Workflow, WorkflowState};
    let _ = global_workflow_engine().register(Workflow {
        name: format!("{sub} wf"),
        doctype: sub.to_string(),
        initial_state: "Draft".to_string(),
        states: vec![
            WorkflowState {
                state: "Draft".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["delete".to_string(), "submit".to_string()],
                color: None,
            },
            WorkflowState {
                state: "Submitted".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Submitted,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["delete".to_string()],
                color: None,
            },
        ],
        transitions: vec![crate::workflow::WorkflowTransition {
            name: None,
            action: "Submit".to_string(),
            from_state: "Draft".to_string(),
            to_state: "Submitted".to_string(),
            allowed_roles: vec![],
            condition: None,
            required_fields: vec![],
            notify: false,
            label: None,
            capability: None,
        }],
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: sub.to_string(),
        is_submittable: true,
        fields: vec![field_meta("title", "Data", 0)],
        ..Default::default()
    });
    let engine2 = (super::engine)().await;
    let meta2 = ferris_schema::get_doctype(sub).unwrap();
    let ctx2 = EngineContext::new(sub, "CS-.#####")
        .with_meta(meta2.as_ref())
        .allow_anonymous(true);
    let created2 = engine2
        .create(&ctx2, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name2 = created2.get("name").unwrap().as_str().unwrap().to_string();
    engine2
        .set_docstatus(&ctx2, &name2, DocStatus::Submitted)
        .await
        .unwrap();
    let err = engine2.delete(&ctx2, &name2).await.unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
    assert!(
        err.to_string()
            .contains("Submitted Record cannot be deleted"),
        "{err}"
    );
}

#[tokio::test]
async fn cap_rename_absent_blocks_rename() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::global_workflow_engine;
    let doctype = "CapRenameAbsentDoc";
    let _ = global_workflow_engine().register(cap_workflow(doctype, &[]));
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: doctype.to_string(),
        allow_rename: true,
        fields: vec![field_meta("title", "Data", 0)],
        ..Default::default()
    });
    let engine = engine().await;
    let meta = ferris_schema::get_doctype(doctype).unwrap();
    let ctx = EngineContext::new(doctype, "CR-.#####")
        .with_meta(meta.as_ref())
        .allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    let err = engine.rename(&ctx, &name, "CR-2").await.unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
}

#[tokio::test]
async fn cap_amend_absent_blocks_amend() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::global_workflow_engine;
    use ferris_core::DocStatus;
    let doctype = "CapAmendAbsentDoc";
    // cancelled state without amend capability
    use crate::workflow::{StateStyle, Workflow, WorkflowState};
    let _ = global_workflow_engine().register(Workflow {
        name: format!("{doctype} wf"),
        doctype: doctype.to_string(),
        initial_state: "Draft".to_string(),
        states: vec![
            WorkflowState {
                state: "Draft".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["submit".to_string()],
                color: None,
            },
            WorkflowState {
                state: "Submitted".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Submitted,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["cancel".to_string()],
                color: None,
            },
            WorkflowState {
                state: "Cancelled".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Cancelled,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec![],
                color: None,
            },
        ],
        transitions: vec![
            crate::workflow::WorkflowTransition {
                name: None,
                action: "Submit".to_string(),
                from_state: "Draft".to_string(),
                to_state: "Submitted".to_string(),
                allowed_roles: vec![],
                condition: None,
                required_fields: vec![],
                notify: false,
                label: None,
                capability: None,
            },
            crate::workflow::WorkflowTransition {
                name: None,
                action: "Cancel".to_string(),
                from_state: "Submitted".to_string(),
                to_state: "Cancelled".to_string(),
                allowed_roles: vec![],
                condition: None,
                required_fields: vec![],
                notify: false,
                label: None,
                capability: None,
            },
        ],
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: doctype.to_string(),
        is_submittable: true,
        fields: vec![
            field_meta("title", "Data", 0),
            field_meta("amended_from", "Data", 0),
        ],
        ..Default::default()
    });
    let engine = engine().await;
    let meta = ferris_schema::get_doctype(doctype).unwrap();
    let ctx = EngineContext::new(doctype, "CA-.#####")
        .with_meta(meta.as_ref())
        .allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    engine
        .set_docstatus(&ctx, &name, DocStatus::Submitted)
        .await
        .unwrap();
    engine
        .set_docstatus(&ctx, &name, DocStatus::Cancelled)
        .await
        .unwrap();
    let err = engine.amend(&ctx, &name).await.unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
}

#[tokio::test]
async fn cap_docstatus_absent_blocks_submit() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::global_workflow_engine;
    use ferris_core::DocStatus;
    let doctype = "CapDocstatusAbsentDoc";
    let _ = global_workflow_engine().register(cap_workflow(doctype, &[])); // Draft lacks submit
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: doctype.to_string(),
        is_submittable: true,
        fields: vec![field_meta("title", "Data", 0)],
        ..Default::default()
    });
    let engine = engine().await;
    let meta = ferris_schema::get_doctype(doctype).unwrap();
    let ctx = EngineContext::new(doctype, "CD2-.#####")
        .with_meta(meta.as_ref())
        .allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    let err = engine
        .set_docstatus(&ctx, &name, DocStatus::Submitted)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
}

#[tokio::test]
async fn cap_validation_mandatory_depends_on() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::global_workflow_engine;
    let no_write = "CapMandatoryDoc";
    let with_write = "CapMandatoryOkDoc";
    let _ = global_workflow_engine().register(cap_workflow(no_write, &[]));
    let _ = global_workflow_engine().register(cap_workflow(with_write, &["write"]));

    // no write => __cap_write false => mandatory inactive => ok even if empty
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: no_write.to_string(),
        fields: vec![ferris_schema::FieldMeta {
            fieldname: "amount".to_string(),
            fieldtype: "Currency".to_string(),
            mandatory_depends_on: Some("__cap_write".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    });
    let meta = ferris_schema::get_doctype(no_write).unwrap();
    let doc = ferris_core::value!({ "workflow_state": "Draft" });
    crate::validation::validate_mandatory_conditions(meta.as_ref(), &doc).unwrap();

    // with write => __cap_write true => mandatory active => empty amount errors
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: with_write.to_string(),
        fields: vec![ferris_schema::FieldMeta {
            fieldname: "amount".to_string(),
            fieldtype: "Currency".to_string(),
            mandatory_depends_on: Some("__cap_write".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    });
    let meta2 = ferris_schema::get_doctype(with_write).unwrap();
    let doc2 = ferris_core::value!({ "workflow_state": "Draft" });
    let err = crate::validation::validate_mandatory_conditions(meta2.as_ref(), &doc2).unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
}

// ---------------------------------------------------------------------------
// Workflow action (custom transitions)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn workflow_action_draft_to_pending_updates_state_not_docstatus() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::{
        StateStyle, Workflow, WorkflowState, WorkflowTransition, global_workflow_engine,
    };
    let doctype = "WorkflowActionDraftPendingDoc";
    let _ = global_workflow_engine().register(Workflow {
        name: "WA".to_string(),
        doctype: doctype.to_string(),
        initial_state: "Draft".to_string(),
        states: vec![
            WorkflowState {
                state: "Draft".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["advance".to_string()],
                color: None,
            },
            WorkflowState {
                state: "Pending".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["approve".to_string()],
                color: None,
            },
        ],
        transitions: vec![WorkflowTransition {
            name: None,
            action: "Advance".to_string(),
            from_state: "Draft".to_string(),
            to_state: "Pending".to_string(),
            allowed_roles: vec![],
            condition: None,
            required_fields: vec![],
            notify: false,
            label: None,
            capability: None,
        }],
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: doctype.to_string(),
        fields: vec![field_meta("title", "Data", 0)],
        ..Default::default()
    });
    let engine = engine().await;
    let ctx = EngineContext::new(doctype, "").allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    let updated = engine
        .apply_workflow_action(&ctx, &name, "Advance")
        .await
        .unwrap();
    assert_eq!(
        updated.get("workflow_state").and_then(Value::as_str),
        Some("Pending")
    );
    assert_eq!(
        updated.get("docstatus").and_then(Value::as_str),
        Some("draft")
    );
}

#[tokio::test]
async fn workflow_action_pending_to_submitted_requires_submit() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::{
        StateStyle, Workflow, WorkflowState, WorkflowTransition, global_workflow_engine,
    };
    let doctype = "WorkflowActionApproveDoc";
    let _ = global_workflow_engine().register(Workflow {
        name: "WA2".to_string(),
        doctype: doctype.to_string(),
        initial_state: "Pending".to_string(),
        states: vec![
            WorkflowState {
                state: "Pending".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["approve".to_string(), "submit".to_string()],
                color: None,
            },
            WorkflowState {
                state: "Approved".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Submitted,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec![],
                color: None,
            },
        ],
        transitions: vec![WorkflowTransition {
            name: None,
            action: "Approve".to_string(),
            from_state: "Pending".to_string(),
            to_state: "Approved".to_string(),
            allowed_roles: vec![],
            condition: None,
            required_fields: vec![],
            notify: false,
            label: None,
            capability: None,
        }],
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: doctype.to_string(),
        is_submittable: true,
        fields: vec![field_meta("title", "Data", 0)],
        ..Default::default()
    });
    let engine = engine().await;
    let ctx = EngineContext::new(doctype, "").allow_anonymous(true);
    let created = engine
        .create(
            &ctx,
            ferris_core::value!({ "title": "x", "workflow_state": "Pending" }),
        )
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    // no Submit permission -> rejected
    let denied_meta = ferris_schema::get_doctype(doctype).unwrap();
    let denied_ctx = EngineContext::new(doctype, "").with_meta(denied_meta.as_ref());
    let err = engine
        .apply_workflow_action(&denied_ctx, &name, "Approve")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Authz(_)), "{err:?}");

    // With Submit permission (sysadmin) it succeeds and updates both.
    let admin = sysadmin();
    let admin_meta = ferris_schema::get_doctype(doctype).unwrap();
    let admin_ctx = EngineContext::new(doctype, "")
        .with_meta(admin_meta.as_ref())
        .with_user(&admin);
    let ok = engine
        .apply_workflow_action(&admin_ctx, &name, "Approve")
        .await
        .unwrap();
    assert_eq!(
        ok.get("workflow_state").and_then(Value::as_str),
        Some("Approved")
    );
    assert_eq!(
        ok.get("docstatus").and_then(Value::as_str),
        Some("submitted")
    );
}

#[tokio::test]
async fn workflow_action_capability_missing_rejected() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::{
        StateStyle, Workflow, WorkflowState, WorkflowTransition, global_workflow_engine,
    };
    let doctype = "WorkflowActionCapDoc";
    let _ = global_workflow_engine().register(Workflow {
        name: "WAC".to_string(),
        doctype: doctype.to_string(),
        initial_state: "Draft".to_string(),
        states: vec![WorkflowState {
            state: "Draft".to_string(),
            label: None,
            style: StateStyle::Default,
            doc_status: DocStatus::Draft,
            allow_edit: vec![],
            allowed_actions: vec![],
            auto_assign: None,
            capabilities: vec![],
            color: None,
        }],
        transitions: vec![WorkflowTransition {
            name: None,
            action: "Advance".to_string(),
            from_state: "Draft".to_string(),
            to_state: "Draft".to_string(),
            allowed_roles: vec![],
            condition: None,
            required_fields: vec![],
            notify: false,
            label: None,
            capability: Some("submit".to_string()),
        }],
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: doctype.to_string(),
        fields: vec![field_meta("title", "Data", 0)],
        ..Default::default()
    });
    let engine = engine().await;
    let ctx = EngineContext::new(doctype, "").allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    let err = engine
        .apply_workflow_action(&ctx, &name, "Advance")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Validation(_)), "{err:?}");
}

#[tokio::test]
async fn workflow_action_role_not_allowed_rejected() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::{
        StateStyle, Workflow, WorkflowState, WorkflowTransition, global_workflow_engine,
    };
    let doctype = "WorkflowActionRoleDoc";
    let _ = global_workflow_engine().register(Workflow {
        name: "WAR".to_string(),
        doctype: doctype.to_string(),
        initial_state: "Draft".to_string(),
        states: vec![
            WorkflowState {
                state: "Draft".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["advance".to_string()],
                color: None,
            },
            WorkflowState {
                state: "Pending".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec![],
                color: None,
            },
        ],
        transitions: vec![WorkflowTransition {
            name: None,
            action: "Advance".to_string(),
            from_state: "Draft".to_string(),
            to_state: "Pending".to_string(),
            allowed_roles: vec!["Manager".to_string()],
            condition: None,
            required_fields: vec![],
            notify: false,
            label: None,
            capability: None,
        }],
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: doctype.to_string(),
        fields: vec![field_meta("title", "Data", 0)],
        ..Default::default()
    });
    let engine = engine().await;
    let ctx = EngineContext::new(doctype, "").allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    let err = engine
        .apply_workflow_action(&ctx, &name, "Advance")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Workflow(_)), "{err:?}");
}

#[tokio::test]
async fn workflow_action_condition_and_required_fields_rejected() {
    let _lock = crate::test_scope::lock();
    use crate::workflow::{
        StateStyle, Workflow, WorkflowCondition, WorkflowState, WorkflowTransition,
        global_workflow_engine,
    };
    let doctype = "WorkflowActionCondDoc";
    let _ = global_workflow_engine().register(Workflow {
        name: "WACOND".to_string(),
        doctype: doctype.to_string(),
        initial_state: "Draft".to_string(),
        states: vec![
            WorkflowState {
                state: "Draft".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec!["advance".to_string()],
                color: None,
            },
            WorkflowState {
                state: "Pending".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec![],
                color: None,
            },
        ],
        transitions: vec![WorkflowTransition {
            name: None,
            action: "Advance".to_string(),
            from_state: "Draft".to_string(),
            to_state: "Pending".to_string(),
            allowed_roles: vec![],
            condition: Some(WorkflowCondition {
                field: "status".to_string(),
                equals: Value::from("ready"),
            }),
            required_fields: vec!["amount".to_string()],
            notify: false,
            label: None,
            capability: None,
        }],
    });
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: doctype.to_string(),
        fields: vec![
            field_meta("title", "Data", 0),
            field_meta("status", "Data", 0),
            field_meta("amount", "Int", 0),
        ],
        ..Default::default()
    });
    let engine = engine().await;
    let ctx = EngineContext::new(doctype, "").allow_anonymous(true);
    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "x" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    // condition not met
    let err = engine
        .apply_workflow_action(&ctx, &name, "Advance")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Workflow(_)), "{err:?}");
}

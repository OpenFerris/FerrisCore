//! `GET …/versions` and `POST …/versions/{version}/restore`.
//!
//! The rules under test are the two the route adds on top of the engine's write
//! log: the same `Read`/`Write` policy as the document itself, and a restore
//! that is an ordinary engine write (so validation and the next version row
//! happen) rather than a rewrite of history in place.
//!
//! The suite pins `Probe` docnames (`V-1`, …) through `DocStore`, which runs
//! with the ambient user wrapped by `with_user` exactly like the production
//! middleware (`bind_ambient_user`).

// The harness's `with_user` futures are large by construction; the rest of the
// suite carries the same warning and none of it is actionable here.
#![allow(clippy::large_futures)]

use axum::http::{Method, StatusCode};
use ferris_core::{PermissionRule, Value};
use ferris_document::{DocumentEngine, EngineContext};
use ferris_schema::{DoctypeMeta, FieldMeta};
use serde_json::json;

use super::harness::{TestState, app, request, test_state};
use crate::store::DocStore;
use crate::test_support::register_probe;

fn admin() -> ferris_auth::User {
    let mut user = ferris_auth::User::system_user("admin@local".to_string(), "Admin".to_string());
    user.id = "admin@local".to_string();
    user.roles = vec!["System Manager".to_string()];
    user
}

fn user(id: &str, roles: &[&str]) -> ferris_auth::User {
    let mut user = ferris_auth::User::system_user(id.to_string(), id.to_string());
    user.id = id.to_string();
    user.roles = roles.iter().copied().map(str::to_string).collect();
    user
}

/// A doctype with one field at `permlevel` 1, readable only by `Payroll`.
fn register_ledger() {
    ferris_schema::register_doctype(DoctypeMeta {
        name: "Version Ledger".to_string(),
        module: "test".to_string(),
        fields: vec![
            FieldMeta::data("title"),
            FieldMeta {
                fieldname: "salary".to_string(),
                fieldtype: "Data".to_string(),
                permlevel: 1,
                ..Default::default()
            },
        ],
        permissions: vec![PermissionRule {
            role: "Payroll".to_string(),
            read: true,
            permlevel: 1,
            ..Default::default()
        }],
        ..Default::default()
    });
    ferris_schema::CustomizationStore::invalidate_meta("Version Ledger");
}

async fn get(state: &TestState, uri: &str) -> (StatusCode, String) {
    request(
        app(state),
        Method::GET,
        uri,
        None,
        state,
        &["System Manager"],
    )
    .await
}

/// The timeline is newest first, names the actor and the stored change type,
/// and carries the before/after of the fields that moved.
#[tokio::test]
async fn versions_are_listed_newest_first_with_the_actor_and_diff() {
    register_probe();
    let state = test_state().await;
    ferris_document::with_user(Some(admin()), async {
        DocStore::create(
            &state.api.pool,
            "Probe",
            ferris_core::value!({ "name": "V-1", "title": "first", "qty": 4 }),
        )
        .await
        .unwrap();
        DocStore::update(
            &state.api.pool,
            "Probe",
            "V-1",
            ferris_core::value!({ "title": "second" }),
        )
        .await
        .unwrap();

        let (status, body) = get(&state, "/api/resource/Probe/V-1/versions").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        let versions = payload["versions"].as_array().expect("versions array");
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0]["version"], 2);
        assert_eq!(versions[1]["version"], 1);
        assert_eq!(versions[0]["changed_by"], "admin@local");
        assert_eq!(versions[0]["change_type"], "Update");
        assert_eq!(versions[1]["change_type"], "Create");
        assert_eq!(versions[0]["changed_fields"], json!(["title"]));
        assert_eq!(versions[0]["changes"][0]["field"], "title");
        assert_eq!(versions[0]["changes"][0]["old"], "first");
        assert_eq!(versions[0]["changes"][0]["new"], "second");
        // The engine-owned stamps are never "fields the user changed".
        let names = versions[0]["changed_fields"].as_array().unwrap();
        for engine_field in ["modified", "modified_by", "owner", "creation", "docstatus"] {
            assert!(!names.iter().any(|name| name == engine_field));
        }
        assert_eq!(payload["can_write"], true);
    })
    .await;
}

/// A caller who cannot read the document cannot read its history either.
#[tokio::test]
async fn the_version_list_is_gated_by_read() {
    register_probe();
    let state = test_state().await;
    let ctx = {
        let mut ctx = EngineContext::new("Probe", "PRO-.#####");
        ctx.allow_explicit_name = true;
        ctx.user = Some(admin());
        ctx
    };
    ferris_document::with_user(Some(admin()), async {
        DocumentEngine::new(state.api.pool.clone())
            .create_owned_by(
                &ctx,
                "bob@local",
                ferris_core::value!({ "name": "SECRET-1", "title": "bob's" }),
            )
            .await
            .unwrap();
    })
    .await;

    ferris_document::with_user(Some(user("mallory@local", &[])), async {
        let (status, body) = get(&state, "/api/resource/Probe/SECRET-1/versions").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    })
    .await;

    // The owner reads their own history.
    ferris_document::with_user(Some(user("bob@local", &[])), async {
        let (status, body) = get(&state, "/api/resource/Probe/SECRET-1/versions").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["versions"].as_array().unwrap().len(), 1);
    })
    .await;
}

/// A field above the caller's permlevel is absent from the diff: no name, no
/// old value, no new value. The `Payroll` role reads it normally.
#[tokio::test]
async fn a_field_the_caller_cannot_read_never_reaches_the_diff() {
    register_ledger();
    let state = test_state().await;
    let ctx = {
        let mut ctx = EngineContext::new("Version Ledger", "VL-.#####");
        ctx.allow_explicit_name = true;
        ctx.user = Some(admin());
        ctx
    };
    ferris_document::with_user(Some(admin()), async {
        DocumentEngine::new(state.api.pool.clone())
            .create_owned_by(
                &ctx,
                "mallory@local",
                ferris_core::value!({ "name": "VL-1", "title": "offer", "salary": "100" }),
            )
            .await
            .unwrap();
        DocStore::update(
            &state.api.pool,
            "Version Ledger",
            "VL-1",
            ferris_core::value!({ "salary": "200" }),
        )
        .await
        .unwrap();
    })
    .await;

    // Owner, but not `Payroll`: the salary change is invisible.
    ferris_document::with_user(Some(user("mallory@local", &[])), async {
        let (status, body) = get(&state, "/api/resource/Version%20Ledger/VL-1/versions").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains("salary"), "the field name leaked: {body}");
        assert!(!body.contains("\"100\""), "the old value leaked: {body}");
        assert!(!body.contains("\"200\""), "the new value leaked: {body}");
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["versions"][0]["changed_fields"], json!([]));
    })
    .await;

    // The role that holds the permlevel rule sees name and values.
    ferris_document::with_user(Some(user("mallory@local", &["Payroll"])), async {
        let (status, body) = get(&state, "/api/resource/Version%20Ledger/VL-1/versions").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["versions"][0]["changed_fields"], json!(["salary"]));
        assert_eq!(payload["versions"][0]["changes"][0]["old"], "100");
        assert_eq!(payload["versions"][0]["changes"][0]["new"], "200");
    })
    .await;
}

/// A caller who may read through a read-only share sees the history but is told
/// why the restore is unavailable (`can_write` false + reason code) and is
/// still refused by the write route itself.
#[tokio::test]
async fn a_read_only_share_sees_the_history_but_cannot_restore() {
    use ferris_document::sharing::{ShareManager, SharePermission};

    register_probe();
    let state = test_state().await;
    let ctx = {
        let mut ctx = EngineContext::new("Probe", "PRO-.#####");
        ctx.allow_explicit_name = true;
        ctx.user = Some(admin());
        ctx
    };
    ferris_document::with_user(Some(admin()), async {
        DocumentEngine::new(state.api.pool.clone())
            .create_owned_by(
                &ctx,
                "bob@local",
                ferris_core::value!({ "name": "SH-1", "title": "shared" }),
            )
            .await
            .unwrap();
        let shares = ShareManager::with_db(state.api.pool.clone());
        shares.init().await.unwrap();
        shares
            .share(
                "Probe",
                "SH-1",
                "mallory@local",
                vec![SharePermission::Read],
                "admin@local",
            )
            .await
            .unwrap();
    })
    .await;

    ferris_document::with_user(Some(user("mallory@local", &[])), async {
        let (status, body) = get(&state, "/api/resource/Probe/SH-1/versions").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["can_write"], false, "{body}");
        assert_eq!(payload["write_blocked"], "permission_denied", "{body}");

        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/Probe/SH-1/versions/1/restore",
            None,
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    })
    .await;
}

/// The restore is a document write: the old values land, the system fields stay
/// the engine's, and a **new** version records the change.
#[tokio::test]
async fn restore_applies_the_snapshot_and_records_a_new_version() {
    register_probe();
    let state = test_state().await;
    ferris_document::with_user(Some(admin()), async {
        let created = DocStore::create(
            &state.api.pool,
            "Probe",
            ferris_core::value!({ "name": "R-1", "title": "first", "qty": 4 }),
        )
        .await
        .unwrap();
        let created_at = created.get("creation").cloned().expect("creation");
        let created_owner = created.get("owner").cloned().expect("owner");
        DocStore::update(
            &state.api.pool,
            "Probe",
            "R-1",
            ferris_core::value!({ "title": "second", "qty": 9 }),
        )
        .await
        .unwrap();

        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/Probe/R-1/versions/1/restore",
            None,
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["restored_version"], 1);
        assert_eq!(payload["version"], 3, "the restore recorded a new version");
        assert_eq!(payload["document"]["title"], "first");
        assert_eq!(payload["document"]["qty"], 4);

        // The engine owns the system columns: an old snapshot cannot forge
        // them, so the document keeps its real creation/owner/docstatus.
        let document = DocStore::get(&state.api.pool, "Probe", "R-1")
            .await
            .unwrap();
        let value = |field: &str| document.get(field).cloned().unwrap_or(Value::Null);
        assert_eq!(value("creation"), created_at);
        assert_eq!(value("owner"), created_owner);
        assert_eq!(value("docstatus"), Value::from("draft"));
        assert_eq!(value("modified_by"), Value::from("admin@local"));
        assert_eq!(value("title"), Value::from("first"));

        // History grew instead of being rewritten.
        let (status, body) = get(&state, "/api/resource/Probe/R-1/versions").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        let versions = payload["versions"].as_array().unwrap();
        assert_eq!(versions.len(), 3);
        assert_eq!(versions[0]["version"], 3);
        assert_eq!(versions[0]["change_type"], "Update");
        assert_eq!(versions[0]["changed_fields"], json!(["qty", "title"]));
    })
    .await;
}

/// A caller who cannot write the document cannot restore it either.
#[tokio::test]
async fn restore_is_gated_by_write() {
    register_probe();
    let state = test_state().await;
    let ctx = {
        let mut ctx = EngineContext::new("Probe", "PRO-.#####");
        ctx.allow_explicit_name = true;
        ctx.user = Some(admin());
        ctx
    };
    ferris_document::with_user(Some(admin()), async {
        DocumentEngine::new(state.api.pool.clone())
            .create_owned_by(
                &ctx,
                "bob@local",
                ferris_core::value!({ "name": "W-1", "title": "bob's" }),
            )
            .await
            .unwrap();
    })
    .await;

    ferris_document::with_user(Some(user("mallory@local", &[])), async {
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/Probe/W-1/versions/1/restore",
            None,
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        // The row is untouched: the gate ran before any write.
        let stored = DocStore::get(&state.api.pool, "Probe", "W-1").await;
        assert!(
            stored.is_err(),
            "the denied caller cannot even read it back"
        );
    })
    .await;
}

/// Unknown version, unknown name, unknown doctype and a history that belongs to
/// another document are refused with the shared taxonomy.
#[tokio::test]
async fn restore_refuses_unknown_versions_names_and_doctypes() {
    register_probe();
    let state = test_state().await;
    ferris_document::with_user(Some(admin()), async {
        DocStore::create(
            &state.api.pool,
            "Probe",
            ferris_core::value!({ "name": "U-1", "title": "only" }),
        )
        .await
        .unwrap();
        // A second document whose history has a version `U-1` does not.
        DocStore::create(
            &state.api.pool,
            "Probe",
            ferris_core::value!({ "name": "U-2", "title": "other" }),
        )
        .await
        .unwrap();
        DocStore::update(
            &state.api.pool,
            "Probe",
            "U-2",
            ferris_core::value!({ "title": "moved" }),
        )
        .await
        .unwrap();

        let cases = [
            // Version 2 exists for U-2, not for U-1.
            (
                "/api/resource/Probe/U-1/versions/2/restore",
                StatusCode::BAD_REQUEST,
            ),
            (
                "/api/resource/Probe/U-1/versions/99/restore",
                StatusCode::BAD_REQUEST,
            ),
            (
                "/api/resource/Probe/U-1/versions/abc/restore",
                StatusCode::BAD_REQUEST,
            ),
            (
                "/api/resource/Probe/NOPE-1/versions/1/restore",
                StatusCode::NOT_FOUND,
            ),
            (
                "/api/resource/Nope/U-1/versions/1/restore",
                StatusCode::NOT_FOUND,
            ),
        ];
        for (uri, expected) in cases {
            let (status, body) = request(
                app(&state),
                Method::POST,
                uri,
                None,
                &state,
                &["System Manager"],
            )
            .await;
            assert_eq!(status, expected, "{uri}: {body}");
        }

        // Nothing was written by the refusals.
        let (status, body) = get(&state, "/api/resource/Probe/U-1/versions").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(payload["versions"].as_array().unwrap().len(), 1);
    })
    .await;
}

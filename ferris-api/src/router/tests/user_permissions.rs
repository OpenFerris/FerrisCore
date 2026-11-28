//! The `User Permission` admin routes: gate, natural key, delete and snapshot.
//!
//! The snapshot is process-wide; every test here uses a user id and a
//! `DocType` that no other test names, and the delete path leaves the entry
//! empty rather than calling `clear()` (which would race `authz::install`'s
//! test over the same global).

use axum::http::{Method, StatusCode};
use ferris_auth::UserType;

use super::harness::{app, request, test_state};

/// A target user with no roles: the rules never apply to the caller.
async fn target_user(state: &super::harness::TestState, email: &str) -> String {
    state
        .session
        .user_store
        .create(
            email,
            "User Permission Target",
            None,
            UserType::SystemUser,
            "Harness-Password-123",
            &[],
        )
        .await
        .unwrap()
        .id
}

fn register_doctype(name: &str) {
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: name.to_string(),
        module: "Test".to_string(),
        fields: vec![ferris_schema::FieldMeta::data("title")],
        ..Default::default()
    });
}

/// Reading is admin-only across users; a plain user may read **their own**
/// rules (the Desk labels a picker with them) and nothing else.
#[tokio::test]
async fn listing_is_scoped_to_admins_except_for_the_callers_own_rules() {
    let state = test_state().await;
    let target = target_user(&state, "up-own@harness.local").await;
    // The empty-roles login is the only "plain user" the harness can mint; its
    // id is what a non-admin may read without a filter.
    let plain = {
        let _ = super::harness::login_as(&state, &[]).await;
        state
            .session
            .user_store
            .find_by_login("guest@harness.local")
            .await
            .unwrap()
            .expect("the empty-roles login exists")
            .id
    };

    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/authz/user-permissions",
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "[]");

    // A plain user with no filter sees their own (empty) list.
    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/authz/user-permissions",
        None,
        &state,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "[]");

    // …and may ask for their own rules explicitly.
    let (status, body) = request(
        app(&state),
        Method::GET,
        &format!("/api/authz/user-permissions?user={plain}"),
        None,
        &state,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "[]");

    // Another user's rules are refused, even when the id is guessed.
    let (status, body) = request(
        app(&state),
        Method::GET,
        &format!("/api/authz/user-permissions?user={target}"),
        None,
        &state,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = request(
        app(&state),
        Method::GET,
        "/api/authz/user-permissions?user=someone-else",
        None,
        &state,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Every verb that changes rows is refused before any store access.
    let (status, body) = request(
        app(&state),
        Method::POST,
        "/api/authz/user-permissions",
        Some(
            serde_json::json!({
                "user": target,
                "allow": "UPGateCustomer",
                "for_value": "CUST-A",
            })
            .to_string(),
        ),
        &state,
        &["Sales"],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = request(
        app(&state),
        Method::DELETE,
        &format!("/api/authz/user-permissions?user={target}&allow=UPGateCustomer&for_value=CUST-A"),
        None,
        &state,
        &["Sales"],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// The store's natural key is `(user, allow, for_value)`: a second `POST` for
/// the same key updates the row (there is never a duplicate), and both writes
/// republish the snapshot the engine serves.
#[tokio::test]
async fn an_admin_creates_updates_in_place_and_the_snapshot_follows() {
    register_doctype("UPCustomer");
    register_doctype("UPOrder");
    let state = test_state().await;
    let target = target_user(&state, "up-write@harness.local").await;

    let (status, body) = request(
        app(&state),
        Method::POST,
        "/api/authz/user-permissions",
        Some(
            serde_json::json!({
                "user": target,
                "allow": "UPCustomer",
                "for_value": "CUST-A",
            })
            .to_string(),
        ),
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rule: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(rule["user"], target);
    assert_eq!(rule["allow"], "UPCustomer");
    assert_eq!(rule["for_value"], "CUST-A");
    assert_eq!(rule["applicable_for"], serde_json::Value::Null);
    assert_eq!(rule["apply_to_all_doctypes"], false);

    // Same key, different scope: update, not a second row.
    let (status, body) = request(
        app(&state),
        Method::POST,
        "/api/authz/user-permissions",
        Some(
            serde_json::json!({
                "user": target,
                "allow": "UPCustomer",
                "for_value": "CUST-A",
                "applicable_for": "UPOrder",
            })
            .to_string(),
        ),
        &state,
        &["Administrator"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rule: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(rule["applicable_for"], "UPOrder");

    let (status, body) = request(
        app(&state),
        Method::GET,
        &format!("/api/authz/user-permissions?user={target}&allow=UPCustomer"),
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    assert_eq!(rows.len(), 1, "one natural key, one row: {rows:?}");
    assert_eq!(rows[0]["applicable_for"], "UPOrder");

    // The runtime snapshot is what the engine reads; it must already carry the
    // updated rule, without waiting for the periodic reload.
    let installed = ferris_auth::user_permission::rules_for(&target);
    assert_eq!(installed.len(), 1, "{installed:?}");
    assert_eq!(installed[0].allow, "UPCustomer");
    assert_eq!(installed[0].applicable_for.as_deref(), Some("UPOrder"));

    let (status, _) = request(
        app(&state),
        Method::DELETE,
        &format!("/api/authz/user-permissions?user={target}&allow=UPCustomer&for_value=CUST-A"),
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        ferris_auth::user_permission::rules_for(&target).is_empty(),
        "the deleted rule must leave the snapshot"
    );
    let (status, body) = request(
        app(&state),
        Method::GET,
        &format!("/api/authz/user-permissions?user={target}"),
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "[]");
}

/// The link targets are validated before a row is written, and a rejected
/// request persists nothing.
#[tokio::test]
async fn invalid_link_targets_and_flags_are_refused_without_a_write() {
    register_doctype("UPPlain");
    let state = test_state().await;
    let target = target_user(&state, "up-invalid@harness.local").await;
    let path = format!("/api/authz/user-permissions?user={target}");

    let cases = [
        (
            serde_json::json!({
                "user": "no-such-user",
                "allow": "UPPlain",
                "for_value": "X",
            }),
            StatusCode::NOT_FOUND,
            "unknown user",
        ),
        (
            serde_json::json!({
                "user": target,
                "allow": "UPNoSuchDocType",
                "for_value": "X",
            }),
            StatusCode::NOT_FOUND,
            "unknown allow",
        ),
        (
            serde_json::json!({
                "user": target,
                "allow": "UPPlain",
                "for_value": "X",
                "applicable_for": "UPNoSuchDocType",
            }),
            StatusCode::NOT_FOUND,
            "unknown applicable_for",
        ),
        (
            serde_json::json!({
                "user": target,
                "allow": "UPPlain",
                "for_value": "",
            }),
            StatusCode::BAD_REQUEST,
            "missing for_value",
        ),
        (
            serde_json::json!({
                "user": target,
                "allow": "UPPlain",
                "for_value": "X",
                "applicable_for": "UPPlain",
                "apply_to_all_doctypes": true,
            }),
            StatusCode::BAD_REQUEST,
            "scoped and global at once",
        ),
        (
            serde_json::json!({
                "user": target,
                "allow": "UPPlain",
                "for_value": "X",
                "hide_descendants": true,
            }),
            StatusCode::BAD_REQUEST,
            "hide_descendants on a non-tree",
        ),
    ];

    for (body, expected, label) in cases {
        let (status, response) = request(
            app(&state),
            Method::POST,
            "/api/authz/user-permissions",
            Some(body.to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, expected, "{label}: {response}");
    }

    let (status, body) = request(
        app(&state),
        Method::GET,
        &path,
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "[]", "a refused write must not persist a row");
}

/// Deleting a row that does not exist is a no-op, exactly like the role
/// permissions endpoint; deleting without the full natural key is a `400`.
#[tokio::test]
async fn delete_is_idempotent_and_requires_the_whole_key() {
    let state = test_state().await;
    let target = target_user(&state, "up-delete@harness.local").await;

    let (status, body) = request(
        app(&state),
        Method::DELETE,
        &format!("/api/authz/user-permissions?user={target}&allow=UPMissing&for_value=X"),
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, body) = request(
        app(&state),
        Method::DELETE,
        &format!("/api/authz/user-permissions?user={target}&allow=UPMissing"),
        None,
        &state,
        &["System Manager"],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

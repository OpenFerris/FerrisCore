//! A4/A12/A15 over HTTP: the metadata rules the Desk paints are also enforced
//! by the server on a direct `/api/resource` write.
//!
//! These drive the real router (auth, CSRF, ambient user) and assert on the
//! status code a client sees, not on an internal helper.

use axum::http::{Method, StatusCode};

use super::harness::{app, request, test_state};

const RULES_DOCTYPE: &str = "Router Rule Probe";
const INVALID_DOCTYPE: &str = "Router Invalid Rule Probe";

/// Fields covering the conditional family and the field properties A4/A15
/// declare but the engine used to ignore.
fn register_rules_doctype() {
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: RULES_DOCTYPE.to_string(),
        module: "Test".to_string(),
        fields: vec![
            ferris_schema::FieldMeta::data("kind"),
            ferris_schema::FieldMeta::data("amount_type"),
            ferris_schema::FieldMeta {
                fieldname: "amount".to_string(),
                fieldtype: "Currency".to_string(),
                mandatory_depends_on: Some(
                    "doc.kind == 'invoice' && doc.amount_type in ('gross', 'net')".to_string(),
                ),
                ..Default::default()
            },
            ferris_schema::FieldMeta::check("locked"),
            ferris_schema::FieldMeta {
                fieldname: "note".to_string(),
                fieldtype: "Data".to_string(),
                read_only_depends_on: Some("doc.locked".to_string()),
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "code".to_string(),
                fieldtype: "Data".to_string(),
                set_only_once: true,
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "qty".to_string(),
                fieldtype: "Int".to_string(),
                non_negative: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    });
}

/// A field whose condition the parser cannot understand: the server must refuse
/// the write instead of silently switching the rule off.
fn register_invalid_doctype() {
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: INVALID_DOCTYPE.to_string(),
        module: "Test".to_string(),
        fields: vec![
            ferris_schema::FieldMeta::data("kind"),
            ferris_schema::FieldMeta {
                fieldname: "amount".to_string(),
                fieldtype: "Currency".to_string(),
                mandatory_depends_on: Some("doc.kind ===".to_string()),
                ..Default::default()
            },
        ],
        ..Default::default()
    });
}

fn ambient_admin() -> ferris_auth::User {
    let mut user = ferris_auth::User::system_user("user-1".to_string(), "User 1".to_string());
    user.id = "user-1".to_string();
    user.roles = vec!["System Manager".to_string()];
    user
}

#[tokio::test]
async fn the_server_enforces_conditional_mandatory_read_only_and_set_only_once() {
    register_rules_doctype();
    let state = test_state().await;

    ferris_document::with_user(Some(ambient_admin()), async {
        // A direct POST that omits a conditionally required field is a 400.
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/Router%20Rule%20Probe",
            Some(serde_json::json!({ "kind": "invoice", "amount_type": "gross" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        // The `&&` + `in` expression is satisfied by a filled field.
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/Router%20Rule%20Probe",
            Some(
                serde_json::json!({
                    "kind": "invoice",
                    "amount_type": "net",
                    "amount": 10,
                    "locked": true,
                    "note": "first",
                    "code": "A"
                })
                .to_string(),
            ),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let name = serde_json::from_str::<serde_json::Value>(&body).unwrap()["name"]
            .as_str()
            .expect("the response carries the name")
            .to_string();
        let uri = format!("/api/resource/Router%20Rule%20Probe/{name}");

        // `read_only_depends_on` blocks a changed value while it holds.
        let (status, body) = request(
            app(&state),
            Method::PUT,
            &uri,
            Some(serde_json::json!({ "note": "second" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("read-only"), "{body}");

        // `set_only_once` blocks changing the value after creation.
        let (status, body) = request(
            app(&state),
            Method::PUT,
            &uri,
            Some(serde_json::json!({ "code": "B" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("set only once"), "{body}");

        // `non_negative` refuses a negative number.
        let (status, body) = request(
            app(&state),
            Method::PUT,
            &uri,
            Some(serde_json::json!({ "qty": -1 }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains(">= 0"), "{body}");

        // An untouched update still succeeds (the rules compare, not forbid).
        let (status, body) = request(
            app(&state),
            Method::PUT,
            &uri,
            Some(serde_json::json!({ "kind": "quote" }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // `is_submittable` is the DocType declaration, not a permission.
        let (status, body) = request(
            app(&state),
            Method::POST,
            &format!("{uri}/submit"),
            None,
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("not a submittable"), "{body}");
    })
    .await;
}

#[tokio::test]
async fn an_unparsable_condition_fails_closed() {
    register_invalid_doctype();
    let state = test_state().await;

    ferris_document::with_user(Some(ambient_admin()), async {
        let (status, body) = request(
            app(&state),
            Method::POST,
            "/api/resource/Router%20Invalid%20Rule%20Probe",
            Some(serde_json::json!({ "kind": "invoice", "amount": 5 }).to_string()),
            &state,
            &["System Manager"],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("invalid condition"), "{body}");
    })
    .await;
}

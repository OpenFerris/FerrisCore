//! `link_filters` over HTTP: the picker's search endpoint applies the `Link`
//! field's declared filter on top of `search`, and refuses a filter that names
//! a field the queried `DocType` does not store.

use axum::http::{Method, StatusCode};

use super::harness::{app, request, test_state};

const TARGET: &str = "RouterLinkFilterTarget";
const SOURCE: &str = "RouterLinkFilterSource";

fn register_doctypes() {
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: TARGET.to_string(),
        module: "Test".to_string(),
        fields: vec![
            ferris_schema::FieldMeta::data("title"),
            ferris_schema::FieldMeta::select("status", "Open\nClosed"),
        ],
        ..Default::default()
    });
    // The declaration carries the filter even though the endpoint receives it
    // from the field; this is the same metadata the Desk reads.
    ferris_schema::register_doctype(ferris_schema::DoctypeMeta {
        name: SOURCE.to_string(),
        module: "Test".to_string(),
        fields: vec![
            ferris_schema::FieldMeta::data("title"),
            ferris_schema::FieldMeta::link("target", TARGET)
                .link_filters(r#"[["status","equals","Open"]]"#),
        ],
        ..Default::default()
    });
}

fn admin() -> ferris_auth::User {
    let mut user = ferris_auth::User::system_user(
        "link-filter-admin".to_string(),
        "Link Filter Admin".to_string(),
    );
    user.id = "link-filter-admin".to_string();
    user.roles = vec!["System Manager".to_string()];
    user
}

/// Percent-encode a query value. The JSON filter carries `[`, `]`, `"` and
/// `,`, which a raw URL must not.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn names(body: &str) -> Vec<String> {
    let parsed: serde_json::Value =
        serde_json::from_str(body).unwrap_or_else(|error| panic!("{error}: {body}"));
    parsed["data"]
        .as_array()
        .unwrap_or_else(|| panic!("no data array in {body}"))
        .iter()
        .filter_map(|row| row["name"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn a_document_outside_the_filter_is_not_offered_and_search_still_narrows() {
    register_doctypes();
    let state = test_state().await;

    ferris_document::with_user(Some(admin()), async {
        for (name, title, status) in [
            ("LFT-1", "Fix it", "Open"),
            ("LFT-2", "Ship it", "Closed"),
            ("LFT-3", "Fix the other one", "Open"),
        ] {
            crate::store::DocStore::create(
                &state.api.pool,
                TARGET,
                ferris_core::value!({ "name": name, "title": title, "status": status }),
            )
            .await
            .expect("the target seeds");
        }
    })
    .await;

    let filter = encode(r#"[["status","equals","Open"]]"#);
    let all = ferris_document::with_user(Some(admin()), async {
        request(
            app(&state),
            Method::GET,
            &format!("/api/resource/{TARGET}"),
            None,
            &state,
            &["System Manager"],
        )
        .await
    })
    .await;
    assert_eq!(all.0, StatusCode::OK, "{}", all.1);
    assert_eq!(names(&all.1).len(), 3, "{}", all.1);

    let (status, body) = ferris_document::with_user(Some(admin()), async {
        request(
            app(&state),
            Method::GET,
            &format!("/api/resource/{TARGET}?link_filters={filter}"),
            None,
            &state,
            &["System Manager"],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut found = names(&body);
    found.sort();
    assert_eq!(
        found,
        vec!["LFT-1".to_string(), "LFT-3".to_string()],
        "{body}"
    );

    // The search term is applied *with* the filter, not instead of it.
    let (status, body) = ferris_document::with_user(Some(admin()), async {
        request(
            app(&state),
            Method::GET,
            &format!("/api/resource/{TARGET}?search=other&link_filters={filter}"),
            None,
            &state,
            &["System Manager"],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(names(&body), vec!["LFT-3".to_string()], "{body}");

    let (status, body) = ferris_document::with_user(Some(admin()), async {
        request(
            app(&state),
            Method::GET,
            &format!("/api/resource/{TARGET}?search=Fix&link_filters={filter}"),
            None,
            &state,
            &["System Manager"],
        )
        .await
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut found = names(&body);
    found.sort();
    assert_eq!(
        found,
        vec!["LFT-1".to_string(), "LFT-3".to_string()],
        "{body}"
    );
}

#[tokio::test]
async fn a_filter_the_target_cannot_answer_is_a_client_error() {
    register_doctypes();
    let state = test_state().await;

    for raw in [
        r#"[["status","=","Open"]]"#,
        r#"[["status","regex","Open"]]"#,
        r#"[["missing","equals","Open"]]"#,
        // A fieldname must be a plain identifier, never a SQL fragment.
        r#"[["name; DROP TABLE","equals","x"]]"#,
        "not json",
    ] {
        let filter = encode(&raw);
        let (status, body) = ferris_document::with_user(Some(admin()), async {
            request(
                app(&state),
                Method::GET,
                &format!("/api/resource/{TARGET}?link_filters={filter}"),
                None,
                &state,
                &["System Manager"],
            )
            .await
        })
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{raw} should be a 400, got {status}: {body}"
        );
    }
}

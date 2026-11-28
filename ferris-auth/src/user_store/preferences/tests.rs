use ferris_core::{Error, Value};
use ferris_db::{Db, Ident, Stmt};

use super::{DeskPreferences, DeskPreferencesPatch, MAX_PREFERENCES_BYTES};
use crate::{UserStore, UserType};

/// The six preference columns, in wire order.
const PREFERENCE_FIELDS: [&str; 6] = [
    "theme",
    "sidebar_preferences",
    "mobile_preferences",
    "view_preferences",
    "search_preferences",
    "tree_preferences",
];

async fn memory_db() -> Db {
    ferris_db::memory_db().await.unwrap()
}

/// One initialized store and the id of an account it created.
async fn seeded() -> (UserStore, String) {
    let store = UserStore::new(memory_db().await);
    store.init().await.unwrap();
    let user = store
        .create(
            "prefs@example.com",
            "Prefs User",
            Some("prefs"),
            UserType::SystemUser,
            "Secret-Password1",
            &["User".to_string()],
        )
        .await
        .unwrap();
    (store, user.id)
}

fn object(value: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn quoted(store: &UserStore, value: &str) -> String {
    Ident::new(value)
        .expect("a literal identifier")
        .quote(store.db().dialect())
}

/// Write a raw column value, bypassing the engine, to simulate a legacy row.
async fn write_raw(store: &UserStore, id: &str, column: &str, value: &str) {
    store
        .db()
        .execute(&Stmt::new(
            format!(
                "UPDATE {} SET {} = ? WHERE {} = ?",
                quoted(store, &ferris_document::table_name("User").unwrap()),
                quoted(store, column),
                quoted(store, "name"),
            ),
            vec![Value::from(value), Value::from(id)],
        ))
        .await
        .unwrap();
}

/// The document with the six preference columns and the engine's own stamps
/// removed, so two snapshots can be compared for "nothing else changed".
fn without_preferences(document: &Value) -> Value {
    let mut document = document.clone();
    for name in PREFERENCE_FIELDS {
        document.remove(name);
    }
    document.remove("modified");
    document.remove("modified_by");
    document
}

#[tokio::test]
async fn missing_or_invalid_columns_read_as_the_default_envelope() {
    let (store, id) = seeded().await;

    assert_eq!(
        store.desk_preferences(&id).await.unwrap(),
        DeskPreferences::default()
    );
    // An unknown account reads the defaults too.
    assert_eq!(
        store.desk_preferences("no-such-user").await.unwrap(),
        DeskPreferences::default()
    );

    // A legacy column that is not JSON, and one that is JSON but not an
    // object, both read as the empty object.
    write_raw(&store, &id, "sidebar_preferences", "not json").await;
    write_raw(&store, &id, "tree_preferences", "[1, 2]").await;
    let preferences = store.desk_preferences(&id).await.unwrap();
    assert!(preferences.sidebar_preferences.is_empty());
    assert!(preferences.tree_preferences.is_empty());
    assert_eq!(preferences, DeskPreferences::default());
}

#[tokio::test]
async fn write_then_read_and_a_second_patch_keeps_the_untouched_keys() {
    let (store, id) = seeded().await;
    let patch = DeskPreferencesPatch {
        theme: Some("dark".to_string()),
        sidebar_preferences: Some(object(&serde_json::json!({ "collapsed": true }))),
        ..DeskPreferencesPatch::default()
    };
    store.set_desk_preferences(&id, &patch).await.unwrap();

    let preferences = store.desk_preferences(&id).await.unwrap();
    assert_eq!(preferences.theme, "dark");
    assert_eq!(
        preferences.sidebar_preferences.get("collapsed"),
        Some(&serde_json::json!(true))
    );
    assert!(preferences.mobile_preferences.is_empty());

    // A second partial patch writes only its own key.
    let second = DeskPreferencesPatch {
        mobile_preferences: Some(object(&serde_json::json!({ "tab": "desk" }))),
        ..DeskPreferencesPatch::default()
    };
    store.set_desk_preferences(&id, &second).await.unwrap();

    let preferences = store.desk_preferences(&id).await.unwrap();
    assert_eq!(preferences.theme, "dark");
    assert_eq!(
        preferences.sidebar_preferences.get("collapsed"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        preferences.mobile_preferences.get("tab"),
        Some(&serde_json::json!("desk"))
    );
}

#[tokio::test]
async fn only_the_preference_columns_change() {
    let (store, id) = seeded().await;
    let before = store.load(&id).await.unwrap().unwrap();

    let patch = DeskPreferencesPatch {
        theme: Some("light".to_string()),
        view_preferences: Some(object(&serde_json::json!({ "grid": true }))),
        ..DeskPreferencesPatch::default()
    };
    store.set_desk_preferences(&id, &patch).await.unwrap();

    let after = store.load(&id).await.unwrap().unwrap();
    assert_eq!(
        without_preferences(&before),
        without_preferences(&after),
        "roles, password, language and every other column must be untouched"
    );
}

#[tokio::test]
async fn an_unknown_user_write_is_a_no_op() {
    let (store, _) = seeded().await;
    let patch = DeskPreferencesPatch {
        theme: Some("dark".to_string()),
        ..DeskPreferencesPatch::default()
    };

    store
        .set_desk_preferences("no-such-user", &patch)
        .await
        .unwrap();
    assert!(store.find_by_id("no-such-user").await.unwrap().is_none());
}

#[tokio::test]
async fn invalid_types_unknown_keys_and_oversize_values_are_refused() {
    for body in [
        serde_json::json!({ "sidebar_preferences": [] }),
        serde_json::json!({ "mobile_preferences": "not an object" }),
        serde_json::json!({ "view_preferences": null }),
        serde_json::json!({ "theme": 7 }),
        serde_json::json!({ "not_a_preference": {} }),
        serde_json::json!([1, 2, 3]),
    ] {
        assert!(
            matches!(
                DeskPreferencesPatch::from_json(body.clone()),
                Err(Error::Validation(_))
            ),
            "expected a validation error for {body}"
        );
    }

    // The theme bound is inclusive at 64 characters.
    assert!(
        DeskPreferencesPatch::from_json(serde_json::json!({ "theme": "t".repeat(64) })).is_ok()
    );

    let huge = "x".repeat(MAX_PREFERENCES_BYTES);
    assert!(matches!(
        DeskPreferencesPatch::from_json(
            serde_json::json!({ "view_preferences": { "blob": huge } })
        ),
        Err(Error::Validation(_))
    ));

    // A patch built directly, without `from_json`, is validated by the store.
    let (store, id) = seeded().await;
    let patch = DeskPreferencesPatch {
        theme: Some("t".repeat(65)),
        ..DeskPreferencesPatch::default()
    };
    assert!(matches!(
        store.set_desk_preferences(&id, &patch).await,
        Err(Error::Validation(_))
    ));
}

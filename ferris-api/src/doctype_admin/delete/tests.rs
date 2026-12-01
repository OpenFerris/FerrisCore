//! Lifecycle tests for runtime `DocType` deletion.

use ferris_core::error::{SchemaError, ValidationError};
use ferris_core::{Error, Value, value};
use ferris_db::Stmt;
use ferris_document::{DocumentEngine, EngineContext};
use ferris_schema::{DoctypeMeta, FieldMeta};

use super::*;

fn admin() -> User {
    let mut user = User::system_user("admin@local".to_string(), "Admin".to_string());
    user.id = "admin@local".to_string();
    user.roles = vec![SYSTEM_MANAGER_ROLE.to_string()];
    user
}

fn reader() -> User {
    let mut user = User::system_user("reader@local".to_string(), "Reader".to_string());
    user.id = "reader@local".to_string();
    user
}

fn meta(name: &str) -> DoctypeMeta {
    DoctypeMeta {
        name: name.to_string(),
        fields: vec![
            FieldMeta {
                fieldname: "title".to_string(),
                fieldtype: "Data".to_string(),
                ..Default::default()
            },
            FieldMeta {
                fieldname: "qty".to_string(),
                fieldtype: "Int".to_string(),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

async fn scalar(pool: &Db, sql: &str, value: &str) -> i64 {
    pool.fetch_scalar::<i64>(&Stmt::new(sql, vec![Value::from(value)]))
        .await
        .unwrap()
        .unwrap_or_default()
}

#[tokio::test]
async fn a_non_admin_cannot_delete_a_doctype() {
    let pool = ferris_db::memory_db().await.unwrap();
    crate::doctype_admin::create(&pool, &admin(), meta("DeleteDeniedProbe"))
        .await
        .unwrap();

    let error = delete(&pool, &reader(), "DeleteDeniedProbe", true, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Authz(AuthzError::PermissionDenied { .. })
    ));
    assert!(ferris_schema::get_doctype("DeleteDeniedProbe").is_some());
}

#[tokio::test]
async fn a_compiled_or_reserved_doctype_cannot_be_deleted() {
    let pool = ferris_db::memory_db().await.unwrap();
    // A framework-owned name is refused before the registry is consulted.
    let error = delete(&pool, &admin(), "User", true, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Validation(ValidationError::Invalid(_))
    ));

    // A registered declaration with `custom = false` belongs to the code.
    let compiled = DoctypeMeta {
        name: "DeleteCompiledProbe".to_string(),
        fields: vec![FieldMeta::data("title")],
        ..Default::default()
    };
    ferris_schema::register_doctype(compiled.clone());
    let error = delete(&pool, &admin(), &compiled.name, true, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Validation(ValidationError::Invalid(_))
    ));
    assert!(ferris_schema::get_doctype(&compiled.name).is_some());
}

#[tokio::test]
async fn an_unknown_doctype_is_not_found() {
    let pool = ferris_db::memory_db().await.unwrap();
    let error = delete(&pool, &admin(), "DeleteMissingProbe", true, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Schema(SchemaError::DocTypeNotFound(_))
    ));
}

#[tokio::test]
async fn a_referenced_doctype_is_refused() {
    let pool = ferris_db::memory_db().await.unwrap();
    let admin = admin();

    // A `Table` field on the parent names the child.
    let child = DoctypeMeta {
        name: "DeleteRefChild".to_string(),
        is_child_table: true,
        fields: vec![FieldMeta::data("item")],
        ..Default::default()
    };
    crate::doctype_admin::create(&pool, &admin, child)
        .await
        .unwrap();
    let parent = DoctypeMeta {
        name: "DeleteRefParent".to_string(),
        fields: vec![FieldMeta {
            fieldname: "lines".to_string(),
            fieldtype: "Table".to_string(),
            options: Some("DeleteRefChild".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    crate::doctype_admin::create(&pool, &admin, parent)
        .await
        .unwrap();

    let error = delete(&pool, &admin, "DeleteRefChild", true, None)
        .await
        .unwrap_err();
    let Error::Validation(ValidationError::Constraint(message)) = error else {
        panic!("a referenced DocType must be a constraint error");
    };
    assert!(message.contains("DeleteRefParent.lines"), "{message}");
    assert!(ferris_schema::get_doctype("DeleteRefChild").is_some());

    // A `Link` field is the other shape of the same reference.
    let target = DoctypeMeta {
        name: "DeleteLinkTarget".to_string(),
        fields: vec![FieldMeta::data("title")],
        ..Default::default()
    };
    crate::doctype_admin::create(&pool, &admin, target)
        .await
        .unwrap();
    let source = DoctypeMeta {
        name: "DeleteLinkSource".to_string(),
        fields: vec![FieldMeta {
            fieldname: "target".to_string(),
            fieldtype: "Link".to_string(),
            options: Some("DeleteLinkTarget".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    crate::doctype_admin::create(&pool, &admin, source)
        .await
        .unwrap();

    let error = delete(&pool, &admin, "DeleteLinkTarget", true, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Validation(ValidationError::Constraint(_))
    ));
}

#[tokio::test]
async fn a_custom_link_field_blocks_deletion_and_its_rows_are_cleared_with_the_target() {
    let pool = ferris_db::memory_db().await.unwrap();
    let admin = admin();
    crate::doctype_admin::create(&pool, &admin, meta("DeleteCustomHost"))
        .await
        .unwrap();
    crate::doctype_admin::create(&pool, &admin, meta("DeleteCustomTarget"))
        .await
        .unwrap();

    let store = ferris_schema::CustomizationStore::with_db(pool.clone());
    store.init().await.unwrap();
    store
        .add_custom_field(ferris_schema::CustomField {
            doctype: "DeleteCustomHost".to_string(),
            fieldname: "target".to_string(),
            label: None,
            fieldtype: "Link".to_string(),
            options: Some("DeleteCustomTarget".to_string()),
            insert_after: None,
            reqd: false,
            default: None,
            hidden: false,
            read_only: false,
        })
        .await
        .unwrap();

    let error = delete(&pool, &admin, "DeleteCustomTarget", true, None)
        .await
        .unwrap_err();
    let Error::Validation(ValidationError::Constraint(message)) = error else {
        panic!("a custom Link field must block deletion");
    };
    assert!(message.contains("DeleteCustomHost.target"), "{message}");

    // Remove the reference, then put a customization on the target itself:
    // deleting it must take the row with it.
    store
        .delete_custom_field("DeleteCustomHost", "target")
        .await
        .unwrap();
    store
        .add_custom_field(ferris_schema::CustomField {
            doctype: "DeleteCustomTarget".to_string(),
            fieldname: "note".to_string(),
            label: None,
            fieldtype: "Data".to_string(),
            options: None,
            insert_after: None,
            reqd: false,
            default: None,
            hidden: false,
            read_only: false,
        })
        .await
        .unwrap();
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM tab_custom_field WHERE doctype = ?",
            "DeleteCustomTarget",
        )
        .await,
        1
    );

    delete(&pool, &admin, "DeleteCustomTarget", true, None)
        .await
        .unwrap();
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM tab_custom_field WHERE doctype = ?",
            "DeleteCustomTarget",
        )
        .await,
        0
    );
}

#[tokio::test]
async fn an_empty_custom_doctype_deletes_its_table_and_metadata() {
    let pool = ferris_db::memory_db().await.unwrap();
    let admin = admin();
    let name = "DeleteEmptyProbe";
    crate::doctype_admin::create(&pool, &admin, meta(name))
        .await
        .unwrap();
    assert!(pool.table_exists("tabDeleteEmptyProbe").await.unwrap());
    assert!(
        ferris_schema::effective_meta(&pool, name)
            .await
            .unwrap()
            .is_some()
    );

    let report = delete(&pool, &admin, name, false, None).await.unwrap();
    assert_eq!(report.documents, 0);
    assert!(!report.forced);

    assert!(!pool.table_exists("tabDeleteEmptyProbe").await.unwrap());
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM tabDocType WHERE name = ?",
            name
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM tabDocField WHERE parent = ?",
            name
        )
        .await,
        0
    );
    // The registry and the effective-metadata cache no longer resolve it.
    assert!(ferris_schema::get_doctype(name).is_none());
    assert!(
        ferris_schema::effective_meta(&pool, name)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !ferris_schema::list_doctypes()
            .iter()
            .any(|entry| entry == name)
    );
}

#[tokio::test]
async fn documents_require_force_and_force_removes_them() {
    let pool = ferris_db::memory_db().await.unwrap();
    let admin = admin();
    let name = "DeleteFullProbe";
    let created = crate::doctype_admin::create(&pool, &admin, meta(name))
        .await
        .unwrap();

    let engine = DocumentEngine::new(pool.clone());
    let ctx = EngineContext::new(name, "DEL-.#####")
        .with_meta(&created)
        .allow_anonymous(true);
    let document = engine
        .create(&ctx, value!({ "title": "row", "qty": 1 }))
        .await
        .unwrap();
    assert!(document.get("name").and_then(Value::as_str).is_some());

    let error = delete(&pool, &admin, name, false, None).await.unwrap_err();
    let Error::Validation(ValidationError::Constraint(message)) = error else {
        panic!("a non-empty table must be a constraint error");
    };
    assert!(message.contains("force=true"), "{message}");
    assert!(pool.table_exists("tabDeleteFullProbe").await.unwrap());
    assert!(ferris_schema::get_doctype(name).is_some());

    let report = delete(&pool, &admin, name, true, None).await.unwrap();
    assert_eq!(report.documents, 1);
    assert!(report.forced);
    assert!(!pool.table_exists("tabDeleteFullProbe").await.unwrap());
    assert!(ferris_schema::get_doctype(name).is_none());
}

#[tokio::test]
async fn the_doc_type_row_is_gone_even_when_the_table_had_a_metadata_row() {
    let pool = ferris_db::memory_db().await.unwrap();
    let admin = admin();
    let name = "DeleteMetaProbe";
    crate::doctype_admin::create(&pool, &admin, meta(name))
        .await
        .unwrap();

    // The stored row is what a boot would reload into the registry.
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM tabDocType WHERE name = ?",
            name
        )
        .await,
        1
    );
    delete(&pool, &admin, name, false, None).await.unwrap();
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM tabDocType WHERE name = ?",
            name
        )
        .await,
        0
    );
}

//! A13/H1: a `Custom Field`/`Property Setter` written through the generic
//! DocType path must change the effective metadata the engine reads.
//!
//! The engine merges `tab_custom_field`/`tab_property_setter`; the DocTypes are
//! stored in `tabCustomField`/`tabPropertySetter`. The store bridges the two, and
//! these tests drive the bridge end-to-end (create, edit, delete) through
//! [`DocStore`], the same functions the `/api/resource` routes call.

use ferris_core::Value;

use crate::test_support::register_probe;

use super::super::DocStore;
use super::harness::{admin, pool};

async fn priority_field(pool: &ferris_db::Db) -> Option<ferris_schema::FieldMeta> {
    ferris_schema::effective_meta(pool, "Probe")
        .await
        .unwrap()
        .expect("Probe is registered")
        .fields
        .into_iter()
        .find(|field| field.fieldname == "priority")
}

#[tokio::test]
async fn a_custom_field_written_through_the_doctype_reaches_effective_meta() {
    register_probe();
    ferris_schema::doctypes::register_doctypes();
    let pool = pool().await;
    DocStore::init(&pool).unwrap();

    ferris_document::with_user(Some(admin()), async {
        let created = DocStore::create(
            &pool,
            "Custom Field",
            ferris_core::value!({
                "dt": "Probe",
                "fieldname": "priority",
                "label": "Priority",
                "fieldtype": "Data",
                "insert_after": "title"
            }),
        )
        .await
        .expect("a Custom Field is a normal document write");
        let name = created
            .get("name")
            .and_then(Value::as_str)
            .expect("the row has a name")
            .to_string();

        let field = priority_field(&pool).await.expect("the field is effective");
        assert_eq!(field.label.as_deref(), Some("Priority"));
        assert_eq!(
            field.fieldtype, "Data",
            "the declared type travels with the field"
        );

        // Editing the DocType row edits the same customization.
        DocStore::update(
            &pool,
            "Custom Field",
            &name,
            ferris_core::value!({ "label": "Priority (edited)" }),
        )
        .await
        .unwrap();
        let field = priority_field(&pool)
            .await
            .expect("the field is still effective");
        assert_eq!(field.label.as_deref(), Some("Priority (edited)"));

        // Deleting it must remove it from the merge, not leave a ghost.
        DocStore::delete(&pool, "Custom Field", &name)
            .await
            .unwrap();
        assert!(
            priority_field(&pool).await.is_none(),
            "a deleted Custom Field must disappear from effective_meta"
        );
    })
    .await;
}

#[tokio::test]
async fn a_property_setter_written_through_the_doctype_reaches_effective_meta() {
    register_probe();
    ferris_schema::doctypes::register_doctypes();
    let pool = pool().await;
    DocStore::init(&pool).unwrap();

    ferris_document::with_user(Some(admin()), async {
        let created = DocStore::create(
            &pool,
            "Property Setter",
            ferris_core::value!({
                "doc_type": "Probe",
                "field_name": "title",
                "property": "read_only",
                "value": "1"
            }),
        )
        .await
        .expect("a Property Setter is a normal document write");
        let name = created
            .get("name")
            .and_then(Value::as_str)
            .expect("the row has a name")
            .to_string();

        let title = |meta: &ferris_schema::DoctypeMeta| {
            meta.fields
                .iter()
                .find(|field| field.fieldname == "title")
                .cloned()
                .expect("Probe has a title field")
        };
        let meta = ferris_schema::effective_meta(&pool, "Probe")
            .await
            .unwrap()
            .unwrap();
        assert!(title(&meta).read_only, "the setter must be effective");

        // The same key edited replaces the value instead of stacking rows.
        DocStore::update(
            &pool,
            "Property Setter",
            &name,
            ferris_core::value!({ "value": "0" }),
        )
        .await
        .unwrap();
        let meta = ferris_schema::effective_meta(&pool, "Probe")
            .await
            .unwrap()
            .unwrap();
        assert!(!title(&meta).read_only, "the edited setter wins");

        DocStore::delete(&pool, "Property Setter", &name)
            .await
            .unwrap();
        let meta = ferris_schema::effective_meta(&pool, "Probe")
            .await
            .unwrap()
            .unwrap();
        assert!(!title(&meta).read_only, "the deleted setter is gone");
    })
    .await;
}

/// A `Custom Field` row also drives the DocType's own `in_list_view` column:
/// the bridge writes it as the property setter the merge already understands.
#[tokio::test]
async fn the_doctype_list_flag_is_mirrored_as_a_property_setter() {
    register_probe();
    ferris_schema::doctypes::register_doctypes();
    let pool = pool().await;
    DocStore::init(&pool).unwrap();

    ferris_document::with_user(Some(admin()), async {
        DocStore::create(
            &pool,
            "Custom Field",
            ferris_core::value!({
                "dt": "Probe",
                "fieldname": "priority",
                "label": "Priority",
                "fieldtype": "Data",
                "in_list_view": true
            }),
        )
        .await
        .unwrap();

        let field = priority_field(&pool).await.expect("the field is effective");
        assert!(
            field.in_list_view,
            "the DocType's In List View check box must have an effect"
        );
    })
    .await;
}

/// A custom `Link` field carries its `link_filters` through the `Custom Field`
/// DocType: the bridge writes it as the property setter the merge applies, and
/// an expression the engine cannot parse is refused instead of stored.
#[tokio::test]
async fn a_custom_link_field_link_filters_reaches_effective_meta() {
    register_probe();
    ferris_schema::doctypes::register_doctypes();
    let pool = pool().await;
    DocStore::init(&pool).unwrap();

    ferris_document::with_user(Some(admin()), async {
        DocStore::create(
            &pool,
            "Custom Field",
            ferris_core::value!({
                "dt": "Probe",
                "fieldname": "related",
                "label": "Related",
                "fieldtype": "Link",
                "options": "Probe",
                "link_filters": r#"[["status","equals","Open"]]"#
            }),
        )
        .await
        .expect("a Link custom field with filters is accepted");

        let meta = ferris_schema::effective_meta(&pool, "Probe")
            .await
            .unwrap()
            .expect("Probe is registered");
        let field = meta
            .fields
            .iter()
            .find(|field| field.fieldname == "related")
            .expect("the custom field is effective");
        assert_eq!(
            field.link_filters.as_deref(),
            Some(r#"[["status","equals","Open",false]]"#)
        );

        let refused = DocStore::create(
            &pool,
            "Custom Field",
            ferris_core::value!({
                "dt": "Probe",
                "fieldname": "broken_link",
                "fieldtype": "Link",
                "options": "Probe",
                "link_filters": r#"[["status","=","Open"]]"#
            }),
        )
        .await;
        assert!(
            refused.is_err(),
            "an operator the engine does not know must be refused"
        );
    })
    .await;
}

/// A `DocType Action` written through the generic resource path must drop the
/// cached `/api/doctype/meta` payload, not only the effective-metadata merge.
///
/// The payload is cached per `(Db::id, doctype, generation)`; before the write
/// it carries no actions, so a stale cache would keep the new row invisible.
#[tokio::test]
async fn an_action_written_through_the_doctype_invalidates_the_dyn_meta_cache() {
    register_probe();
    ferris_schema::doctypes::register_doctypes();
    let pool = pool().await;
    DocStore::init(&pool).unwrap();

    ferris_document::with_user(Some(admin()), async {
        // Warm the payload while the action table is still empty.
        let meta = ferris_schema::effective_meta(&pool, "Probe")
            .await
            .unwrap()
            .expect("Probe is registered");
        let before = ferris_schema::dyn_meta(&pool, &meta).await.unwrap();
        assert!(before.actions.is_empty());

        DocStore::create(
            &pool,
            "DocType Action",
            ferris_core::value!({
                "name": "probe-ack",
                "document_type": "Probe",
                "label": "Acknowledge",
                "action_type": "Server Action",
                "action": "probe.ack",
                "context": "Document",
                "target": "Document"
            }),
        )
        .await
        .expect("an action is a normal document write");

        let meta = ferris_schema::effective_meta(&pool, "Probe")
            .await
            .unwrap()
            .expect("Probe is registered");
        let after = ferris_schema::dyn_meta(&pool, &meta).await.unwrap();
        assert_eq!(
            after.actions.len(),
            1,
            "a generic write must invalidate the cached payload"
        );
        assert_eq!(after.actions[0].name, "probe-ack");
    })
    .await;
}

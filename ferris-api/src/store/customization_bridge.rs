//! Keep the `Custom Field`/`Property Setter` `DocType` rows and the tables
//! `effective_meta` reads in sync.
//!
//! The engine merges `tab_custom_field` and `tab_property_setter`
//! (`ferris_schema::customization`). The Desk also exposes the homonymous
//! `DocTypes` (`Custom Field`, `Property Setter`), which the generic document
//! path stores in `tabCustomField`/`tabPropertySetter`. Before this bridge,
//! creating a row through the `DocType` returned `201` and changed nothing: two
//! storage locations, one of them unread.
//!
//! The canonical location stays `tab_custom_field`/`tab_property_setter`: the
//! `/api/customization/*` endpoints, `ferris migrate` and every reader already
//! agree on it, so the `DocType` write is mirrored into it instead of moving the
//! engine onto the wider document tables. The `DocType` row remains the editable
//! projection: the columns are mapped here (`dt`→`doctype`,
//! `field_name`→`fieldname`, …), with `in_list_view`/`in_standard_filter`
//! expressed as the property setters the merge already applies.
//!
//! The mirror runs after the document write. A failure (an unknown fieldtype,
//! a malformed property) is surfaced as the request's error rather than
//! silently leaving the `DocType` row without effect; both writes are separate
//! transactions, so a rejected mirror can leave the `DocType` row behind, which
//! the caller can correct or delete.

#![allow(clippy::result_large_err)] // the crate-wide error taxonomy; boxing it would leak

use ferris_core::{Result, Value};
use ferris_db::Db;
use ferris_schema::{CustomField, CustomizationStore, PropertySetter};

/// The `DocType` whose row is a custom field.
const CUSTOM_FIELD_DOCTYPE: &str = "Custom Field";
/// The `DocType` whose row is a property setter.
const PROPERTY_SETTER_DOCTYPE: &str = "Property Setter";

/// Whether a write to `doctype` must be mirrored into the customization store.
pub(super) fn is_customization_doctype(doctype: &str) -> bool {
    matches!(doctype, CUSTOM_FIELD_DOCTYPE | PROPERTY_SETTER_DOCTYPE)
}

/// Mirror a successful `DocType` write into the tables `effective_meta` reads.
///
/// `before` is the row as stored before an update/delete (`None` on create);
/// `after` is the row just written (`None` on delete). A moved key (`dt` or
/// `fieldname` for a custom field, `doc_type`/`field_name`/`property` for a
/// setter) removes the old canonical row before the new one is written, so an
/// edit cannot leave a ghost field behind.
///
/// # Errors
///
/// The store's validation (unknown fieldtype, malformed doctype/property) and
/// its storage errors.
pub(super) async fn sync_after_write(
    pool: &Db,
    doctype: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> Result<()> {
    match doctype {
        CUSTOM_FIELD_DOCTYPE => sync_custom_field(pool, before, after).await,
        PROPERTY_SETTER_DOCTYPE => sync_property_setter(pool, before, after).await,
        _ => Ok(()),
    }
}

/// A non-empty string column of a document body.
fn text(document: &Value, key: &str) -> Option<String> {
    document
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// A `Check` column of a document body, accepting the three wire spellings the
/// engine writes back (`true`, `1`, `"1"`).
fn flag(document: &Value, key: &str) -> bool {
    match document.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_i64().is_some_and(|value| value != 0),
        Some(Value::Decimal(number)) => !number.is_zero(),
        Some(Value::String(value)) => value == "1" || value.eq_ignore_ascii_case("true"),
        Some(Value::Null | Value::Array(_) | Value::Object(_)) | None => false,
    }
}

/// `(dt, fieldname)` — the key of a custom field.
fn custom_field_key(document: &Value) -> Option<(String, String)> {
    Some((text(document, "dt")?, text(document, "fieldname")?))
}

/// `(doc_type, field_name, property)` — the key of a property setter.
///
/// An empty `field_name` means the setter targets the `DocType` itself (`None`),
/// exactly like the canonical row's nullable `fieldname`.
fn property_setter_key(document: &Value) -> Option<(String, Option<String>, String)> {
    Some((
        text(document, "doc_type")?,
        text(document, "field_name"),
        text(document, "property")?,
    ))
}

/// Remove a custom field and the property setters scoped to it, the same pair
/// `/api/customization/{doctype}/fields/{fieldname}` removes.
async fn remove_custom_field(
    store: &CustomizationStore,
    doctype: &str,
    fieldname: &str,
) -> Result<()> {
    for setter in store.property_setters(doctype).await? {
        if setter.fieldname.as_deref() == Some(fieldname) {
            store
                .delete_property_setter(doctype, Some(fieldname), &setter.property)
                .await?;
        }
    }
    store.delete_custom_field(doctype, fieldname).await
}

/// Write `in_list_view`/`in_standard_filter` as the property setters the merge
/// applies, so the `DocType`'s own check boxes are not a third no-op surface.
async fn mirror_list_flags(
    store: &CustomizationStore,
    doctype: &str,
    fieldname: &str,
    document: &Value,
) -> Result<()> {
    for property in ["in_list_view", "in_standard_filter"] {
        // Only when the body carries the column: a create that omits it means
        // "use the default", not "clear whatever a setter stored".
        if document.get(property).is_some() {
            store
                .set_property(PropertySetter {
                    doctype: doctype.to_string(),
                    fieldname: Some(fieldname.to_string()),
                    property: property.to_string(),
                    value: if flag(document, property) { "1" } else { "0" }.to_string(),
                })
                .await?;
        }
    }
    Ok(())
}

async fn sync_custom_field(pool: &Db, before: Option<&Value>, after: Option<&Value>) -> Result<()> {
    let before_key = before.and_then(custom_field_key);
    let after_key = after.and_then(custom_field_key);
    let store = CustomizationStore::with_db(pool.clone());
    store.init().await?;

    if let Some((doctype, fieldname)) = &before_key
        && after_key.as_ref() != Some(&(doctype.clone(), fieldname.clone()))
    {
        remove_custom_field(&store, doctype, fieldname).await?;
    }

    let (Some(document), Some((doctype, fieldname))) = (after, after_key) else {
        return Ok(());
    };
    let fieldtype = text(document, "fieldtype").unwrap_or_else(|| "Data".to_string());
    store
        .add_custom_field(CustomField {
            doctype: doctype.clone(),
            fieldname: fieldname.clone(),
            label: text(document, "label"),
            fieldtype,
            options: text(document, "options"),
            insert_after: text(document, "insert_after"),
            reqd: flag(document, "reqd"),
            default: text(document, "default"),
            hidden: flag(document, "hidden"),
            read_only: flag(document, "read_only"),
        })
        .await?;
    mirror_list_flags(&store, &doctype, &fieldname, document).await?;
    mirror_link_filters(&store, &doctype, &fieldname, document).await
}

/// Write `link_filters` as the property setter the merge applies.
///
/// The canonical custom-field row has no `link_filters` column (adding one
/// would need a migration); the property setter is the same mechanism
/// `in_list_view`/`in_standard_filter` already use, and its write path
/// validates the expression against the field it targets.
async fn mirror_link_filters(
    store: &CustomizationStore,
    doctype: &str,
    fieldname: &str,
    document: &Value,
) -> Result<()> {
    let Some(raw) = document.get("link_filters").and_then(Value::as_str) else {
        return Ok(());
    };
    store
        .set_property(PropertySetter {
            doctype: doctype.to_string(),
            fieldname: Some(fieldname.to_string()),
            property: "link_filters".to_string(),
            value: raw.trim().to_string(),
        })
        .await
}

async fn sync_property_setter(
    pool: &Db,
    before: Option<&Value>,
    after: Option<&Value>,
) -> Result<()> {
    let before_key = before.and_then(property_setter_key);
    let after_key = after.and_then(property_setter_key);
    let store = CustomizationStore::with_db(pool.clone());
    store.init().await?;

    if let Some((doctype, fieldname, property)) = &before_key
        && after_key.as_ref() != Some(&(doctype.clone(), fieldname.clone(), property.clone()))
    {
        store
            .delete_property_setter(doctype, fieldname.as_deref(), property)
            .await?;
    }

    let (Some(document), Some((doctype, fieldname, property))) = (after, after_key) else {
        return Ok(());
    };
    store
        .set_property(PropertySetter {
            doctype,
            fieldname,
            property,
            value: document
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(value: serde_json::Value) -> Value {
        serde_json::from_value(value).expect("the fixture is a Value")
    }

    #[test]
    fn a_custom_field_key_maps_the_doctype_columns() {
        let row = document(serde_json::json!({
            "dt": "ToDo",
            "fieldname": "priority",
            "label": "Priority"
        }));
        assert_eq!(
            custom_field_key(&row),
            Some(("ToDo".to_string(), "priority".to_string()))
        );
        // An incomplete row is not a customization, never a half-written one.
        assert_eq!(
            custom_field_key(&document(serde_json::json!({ "dt": "ToDo" }))),
            None
        );
        assert!(flag(&document(serde_json::json!({ "reqd": "1" })), "reqd"));
        assert!(!flag(&document(serde_json::json!({ "reqd": "0" })), "reqd"));
    }

    #[test]
    fn an_empty_property_setter_field_targets_the_doctype() {
        let row = document(serde_json::json!({
            "doc_type": "ToDo",
            "field_name": "",
            "property": "title_field",
            "value": "title"
        }));
        assert_eq!(
            property_setter_key(&row),
            Some(("ToDo".to_string(), None, "title_field".to_string()))
        );
    }
}

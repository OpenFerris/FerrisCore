//! Stored `UI Extension` rows as the UI feed's extension sets.
//!
//! UI extensions are app metadata seeded through `fixtures/*.json` (or edited
//! as documents); the Desk reads them from `/api/ui-extensions`, just like the
//! stored widgets and dashboards. A read failure returns `None` so the caller
//! keeps the in-code registry fallback.

use std::collections::BTreeMap;

use ferris_core::Value;
use ferris_db::Db;
use ferris_document::{DocumentEngine, ListQuery};
use ferris_schema::contract;

use crate::service::service_context;

/// The `DocType` a form-view / UI extension definition is stored as.
pub const UI_EXTENSION: &str = "UI Extension";
const SERVICE_ID: &str = "ui-extensions@ferris.local";
const MAX_EXTENSIONS: u32 = 2000;

/// Every enabled `UI Extension` row grouped by owning app, or `None` when the
/// table cannot be read.
pub async fn db_apps(pool: &Db) -> Option<Vec<contract::AppUi>> {
    let meta = ferris_schema::get_doctype(UI_EXTENSION)?;
    let ctx = service_context(
        UI_EXTENSION,
        Some(meta.as_ref()),
        SERVICE_ID,
        "UI Extensions",
    );
    let engine = DocumentEngine::new(pool.clone());
    let query = ListQuery {
        fields: Some(vec![
            "name".to_string(),
            "app".to_string(),
            "slot".to_string(),
            "target_doctype".to_string(),
            "component".to_string(),
            "label".to_string(),
            "props".to_string(),
            "requires".to_string(),
            "enabled".to_string(),
        ]),
        order_by: Some("name asc".to_string()),
        limit: Some(MAX_EXTENSIONS),
        ..ListQuery::default()
    };
    let (rows, _) = match engine.list(&ctx, &query).await {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!(%error, "reading UI Extension documents failed");
            return None;
        }
    };
    let mut grouped: BTreeMap<String, Vec<contract::UiExtension>> = BTreeMap::new();
    for row in &rows {
        if !truthy(row.get("enabled")) {
            continue;
        }
        let Some(owner) = row
            .get("app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|app| !app.is_empty())
        else {
            continue;
        };
        let Some(component) = row
            .get("component")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|component| !component.is_empty())
        else {
            continue;
        };
        let slot = row
            .get("slot")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|slot| !slot.is_empty())
            .unwrap_or("form.view");
        grouped
            .entry(owner.to_string())
            .or_default()
            .push(contract::UiExtension {
                slot: slot.to_string(),
                doctype: text(row.get("target_doctype")),
                component: component.to_string(),
                label: text(row.get("label")),
                props: pairs(row.get("props")),
                requires: text(row.get("requires")),
            });
    }
    Some(
        grouped
            .into_iter()
            .map(|(owner, extensions)| contract::AppUi {
                owner,
                extensions,
                ..contract::AppUi::default()
            })
            .collect(),
    )
}

fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => matches!(text.trim(), "1" | "true" | "True" | "yes" | "Yes"),
        Some(Value::Number(number)) => number.as_i64().is_some_and(|n| n != 0),
        Some(Value::Decimal(number)) => !number.is_zero(),
        _ => false,
    }
}

/// `props` as `(name, value)` pairs; a JSON field holds an array of pairs or
/// `{name, value}` objects, and a malformed value reads as empty.
fn pairs(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(pair) = item.as_array() {
                let name = pair.first()?.as_str()?.trim();
                if name.is_empty() {
                    return None;
                }
                return Some((
                    name.to_string(),
                    pair.get(1).map_or_else(String::new, scalar),
                ));
            }
            let name = item.get("name").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            Some((
                name.to_string(),
                item.get("value").map_or_else(String::new, scalar),
            ))
        })
        .collect()
}

fn scalar(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Decimal(number) => ferris_core::canonical_decimal(*number),
        Value::Null | Value::Array(_) | Value::Object(_) => String::new(),
    }
}

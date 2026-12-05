//! `GET /api/doctype/form-tours/{doctype}` — the guided tours of a form.
//!
//! Frappe stores a tour as a `Form Tour` document with `Form Tour Step` rows;
//! the Desk reads them and renders the overlay. Keeping the read here, next to
//! the Actions/Links readers, means a tour is ordinary site metadata: a missing
//! `Form Tour` DocType is an empty list, never a boot failure.
//!
//! Reference: <https://docs.frappe.io/framework/user/en/form-tours>.

// `ferris_core::Error` is the shared taxonomy; boxing it would make every
// caller match on a Box it never inspects.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use ferris_core::{Error, ValidationError, Value};

use crate::router::{ApiState, error_response};
use crate::store::{DocStore, effective_meta};
use crate::types::ListParams;

/// The `DocType` that stores tours.
const TOUR_DOCTYPE: &str = "Form Tour";
/// Hard cap: a form with hundreds of tours is a metadata mistake, and the Desk
/// only ever offers the first one for a doctype.
const MAX_TOURS: u32 = 50;

/// Fields every document carries even when the `DocType` does not declare them.
///
/// A step may highlight one of them (`name`, the ownership/status columns or a
/// child row's parent columns), so a missing declaration is not a typo.
const ENGINE_FIELDS: [&str; 12] = [
    "name",
    "owner",
    "docstatus",
    "creation",
    "modified",
    "modified_by",
    "amended_from",
    "workflow_state",
    "idx",
    "parent",
    "parentfield",
    "parenttype",
];

/// `GET /api/doctype/form-tours/{doctype}` — the tours declared for `doctype`,
/// each with its `steps` array, in the stored order.
pub async fn list(State(state): State<Arc<ApiState>>, Path(doctype): Path<String>) -> Response {
    match tours(&state.pool, &doctype).await {
        Ok(tours) => Json(serde_json::json!({ "tours": tours })).into_response(),
        Err(e) => error_response(e),
    }
}

/// The tours declared for `doctype`, as the endpoint's `tours` array.
///
/// Shared by the REST handler and the SSR bridge so both render the same list.
/// A database that never created the metadata DocType has no tours: absent
/// table is empty, never an error.
///
/// # Errors
///
/// A failed list read (authorization, database or serialization).
pub async fn tours(pool: &ferris_db::Db, doctype: &str) -> ferris_core::Result<Vec<Value>> {
    if ferris_schema::get_doctype(TOUR_DOCTYPE).is_none() {
        return Ok(Vec::new());
    }
    let params = ListParams {
        filters: Some(HashMap::from([(
            "reference_doctype".to_string(),
            Value::from(doctype),
        )])),
        limit: Some(MAX_TOURS),
        ..ListParams::default()
    };
    let page = DocStore::list(pool, TOUR_DOCTYPE, &params).await?;
    let mut tours = Vec::with_capacity(page.data.len());
    for tour in page.data {
        // A row saved before this validation existed (or written outside the
        // server) must not reach the Desk: a tour that names a missing field
        // would paint an overlay over nothing. Drop it and say why.
        let reference = tour
            .get("reference_doctype")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let steps = tour
            .get("steps")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Err(error) = validate_tour(pool, reference, &steps).await {
            let name = tour.get("name").and_then(Value::as_str).unwrap_or("");
            tracing::warn!(%error, tour = name, "skipping invalid Form Tour");
            continue;
        }
        tours.push(tour);
    }
    Ok(tours)
}

/// Validate one tour against the `DocType` it targets.
///
/// The check runs at two ends. The server calls it from the `Form Tour`
/// `Validate` hook so a bad tour never becomes a row, and [`tours`] calls it on
/// read so a legacy row the hook never saw is dropped instead of rendered.
///
/// A `next_condition` only has to parse: an expression naming document facts
/// (`is_new`, a field the current row does not have) is `Unsupported`, not
/// malformed, and is evaluated later against the live document.
///
/// # Errors
///
/// [`ValidationError::Invalid`] when the reference is empty/unknown, the tour
/// has no steps, a step names an unknown field or parent field, a table step's
/// parent is not a `Table`/points at an unknown child `DocType`, or a
/// `next_condition` is syntactically invalid.
pub async fn validate_tour(
    pool: &ferris_db::Db,
    reference: &str,
    steps: &[Value],
) -> ferris_core::Result<()> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(invalid("Form Tour requires a reference DocType"));
    }
    let Some(meta) = effective_meta(pool, reference).await? else {
        return Err(invalid(format!(
            "Form Tour references unknown DocType `{reference}`"
        )));
    };
    if steps.is_empty() {
        return Err(invalid("Form Tour requires at least one step"));
    }

    for (offset, step) in steps.iter().enumerate() {
        let label = step_label(offset + 1, step_text(step, "title"));
        let fieldname = step_text(step, "fieldname").trim();
        if fieldname.is_empty() {
            return Err(invalid(format!("{label} requires a fieldname")));
        }

        if step_flag(step, "is_table_field") {
            let parent_field = step_text(step, "parent_field").trim();
            if parent_field.is_empty() {
                return Err(invalid(format!(
                    "{label} is a table field but names no parent field"
                )));
            }
            let Some(parent) = meta
                .fields
                .iter()
                .find(|field| field.fieldname == parent_field)
            else {
                return Err(invalid(format!(
                    "{label} names unknown parent field `{parent_field}` on `{reference}`"
                )));
            };
            if parent.fieldtype != "Table" {
                return Err(invalid(format!(
                    "{label} parent field `{parent_field}` on `{reference}` is `{}`, not a Table",
                    parent.fieldtype
                )));
            }
            let child = parent.options.as_deref().unwrap_or_default().trim();
            if child.is_empty() {
                return Err(invalid(format!(
                    "{label} parent field `{parent_field}` names no child DocType"
                )));
            }
            let Some(child_meta) = effective_meta(pool, child).await? else {
                return Err(invalid(format!(
                    "{label} parent field `{parent_field}` references unknown DocType `{child}`"
                )));
            };
            if !has_field(&child_meta, fieldname) {
                return Err(invalid(format!(
                    "{label} names unknown field `{fieldname}` on `{child}`"
                )));
            }
        } else if !has_field(&meta, fieldname) {
            return Err(invalid(format!(
                "{label} names unknown field `{fieldname}` on `{reference}`"
            )));
        }

        let condition = step_text(step, "next_condition").trim();
        if !condition.is_empty()
            && let Err(error) = ferris_schema::rules::evaluate(condition, &|_: &str| None)
            && error.kind == ferris_schema::rules::RuleErrorKind::Syntax
        {
            return Err(invalid(format!(
                "{label} has an invalid next condition: {error}"
            )));
        }
    }
    Ok(())
}

/// A validation error naming the tour metadata that must be fixed.
fn invalid(message: impl Into<String>) -> Error {
    Error::Validation(ValidationError::Invalid(message.into()))
}

/// Whether `fieldname` is declared on `meta` or is one of the engine columns.
fn has_field(meta: &ferris_schema::DoctypeMeta, fieldname: &str) -> bool {
    ENGINE_FIELDS.contains(&fieldname)
        || meta.fields.iter().any(|field| field.fieldname == fieldname)
}

/// Read a string member of a step, treating a missing/null value as empty.
fn step_text<'a>(step: &'a Value, key: &str) -> &'a str {
    step.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Read a `Check` member, tolerating the string/number spellings a store may
/// hand back.
fn step_flag(step: &Value, key: &str) -> bool {
    match step.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => matches!(text.as_str(), "1" | "true" | "True"),
        Some(Value::Number(number)) => number.as_i64() == Some(1),
        _ => false,
    }
}

/// `Form Tour step N`, naming the title when the row carries one.
fn step_label(index: usize, title: &str) -> String {
    let title = title.trim();
    if title.is_empty() {
        format!("Form Tour step {index}")
    } else {
        format!("Form Tour step {index} (`{title}`)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferris_schema::{DoctypeMeta, FieldMeta, register_doctype, unregister_doctype};

    const PARENT: &str = "Tour Validation Parent";
    const CHILD: &str = "Tour Validation Child";

    /// Register the parent/child pair and remove it when the test ends.
    struct Fixture {
        _scope: crate::test_support::ScopeGuard,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            unregister_doctype(PARENT);
            unregister_doctype(CHILD);
        }
    }

    fn fixture() -> Fixture {
        let scope = crate::test_support::process_lock();
        register_doctype(
            DoctypeMeta::new(PARENT, "Test")
                .field(FieldMeta::data("title"))
                .field(FieldMeta::table("items", CHILD)),
        );
        register_doctype(DoctypeMeta::new(CHILD, "Test").field(FieldMeta::data("label")));
        Fixture { _scope: scope }
    }

    fn step(value: serde_json::Value) -> Value {
        Value::from_json(value)
    }

    async fn pool() -> ferris_db::Db {
        ferris_db::memory_db().await.unwrap()
    }

    #[tokio::test]
    async fn accepts_a_tour_that_names_real_fields() {
        let _fixture = fixture();
        let pool = pool().await;
        let steps = vec![
            step(serde_json::json!({
                "fieldname": "title",
                "title": "Title",
                // `Unsupported` is not `Syntax`: the expression parses and is
                // evaluated later against the live document.
                "next_condition": "__islocal",
            })),
            step(serde_json::json!({
                "fieldname": "label",
                "title": "Row label",
                "is_table_field": true,
                "parent_field": "items",
            })),
        ];

        validate_tour(&pool, PARENT, &steps).await.unwrap();
    }

    #[tokio::test]
    async fn rejects_an_unknown_parent_field() {
        let _fixture = fixture();
        let pool = pool().await;
        let steps = vec![step(serde_json::json!({
            "fieldname": "label",
            "title": "Row label",
            "is_table_field": true,
            "parent_field": "missing_table",
        }))];

        let error = validate_tour(&pool, PARENT, &steps).await.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("step 1"), "{message}");
        assert!(message.contains("missing_table"), "{message}");
    }

    #[tokio::test]
    async fn rejects_an_unknown_child_field() {
        let _fixture = fixture();
        let pool = pool().await;
        let steps = vec![step(serde_json::json!({
            "fieldname": "missing",
            "title": "Row label",
            "is_table_field": true,
            "parent_field": "items",
        }))];

        let error = validate_tour(&pool, PARENT, &steps).await.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("step 1"), "{message}");
        assert!(message.contains(CHILD), "{message}");
    }

    #[tokio::test]
    async fn rejects_a_table_step_whose_parent_is_not_a_table() {
        let _fixture = fixture();
        let pool = pool().await;
        let steps = vec![step(serde_json::json!({
            "fieldname": "label",
            "title": "Row label",
            "is_table_field": true,
            "parent_field": "title",
        }))];

        let error = validate_tour(&pool, PARENT, &steps).await.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("step 1"), "{message}");
        assert!(message.contains("not a Table"), "{message}");
    }

    #[tokio::test]
    async fn rejects_a_syntactically_invalid_next_condition() {
        let _fixture = fixture();
        let pool = pool().await;
        let steps = vec![step(serde_json::json!({
            "fieldname": "title",
            "title": "Title",
            "next_condition": "docstatus ==",
        }))];

        let error = validate_tour(&pool, PARENT, &steps).await.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("step 1"), "{message}");
        assert!(message.contains("invalid next condition"), "{message}");
    }
}

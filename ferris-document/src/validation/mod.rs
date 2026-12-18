//! Document validation.
//!
//! One dispatch ([`validate_field`]) maps every canonical fieldtype to its
//! rule; the rules compose through the shared `number_value`/`integer_value`
//! parsers instead of copying them, so "what counts as a valid value of type
//! X" is stated once per type. Types without a rule (`Text`, `Heading`,
//! the layout breaks…) carry no invariant beyond `reqd`, `max_length` and
//! the declared bounds, which the same function applies to every field.

use std::collections::HashMap;

use ferris_core::{Error, Result, ValidationError, Value};
use ferris_schema::DoctypeMeta;
use ferris_schema::rules::{RuleContext, evaluate_with as evaluate_rule_with, rule_value};

/// Validate a single field
pub fn validate_field(
    field_name: &str,
    value: &Value,
    field_meta: &ferris_schema::FieldMeta,
) -> Result<()> {
    // Required check. The Desk sends `""` for a cleared input, not `null`, so
    // testing only `is_null` let an empty required field through.
    if field_meta.reqd && (value.is_null() || value.as_str().is_some_and(str::is_empty)) {
        return Err(ferris_core::Error::Validation(
            ferris_core::ValidationError::Required(
                field_meta
                    .label
                    .as_ref()
                    .unwrap_or(&field_meta.fieldname)
                    .to_string(),
            ),
        ));
    }

    // Skip further validation if value is null and not required
    if value.is_null() && !field_meta.reqd {
        return Ok(());
    }

    // Type-specific validation
    match field_meta.fieldtype.as_str() {
        "Link" => validate_link(field_name, value, field_meta)?,
        "Select" => validate_select(field_name, value, field_meta)?,
        "Email" => validate_email(field_name, value)?,
        "Phone" => validate_phone(field_name, value)?,
        "URL" => validate_url(field_name, value)?,
        "Currency" => validate_currency(field_name, value, field_meta)?,
        "Float" => validate_number(field_name, value, field_meta)?,
        "Int" => validate_integer(field_name, value, field_meta)?,
        // the typed fieldtypes that used to fall through the
        // catch-all and accepted anything (a `Percent` stored `"abc"`, a
        // `Signature` stored an object).
        "Percent" => validate_percent(field_name, value, field_meta)?,
        "Rating" => validate_rating(field_name, value, field_meta)?,
        "Duration" => validate_duration(field_name, value, field_meta)?,
        "Geolocation" => validate_geolocation(field_name, value)?,
        "Signature" => validate_signature(field_name, value)?,
        "Attach" | "Attach Image" => validate_attach(field_name, value)?,
        "Date" | "Datetime" | "Time" => {
            validate_datetime(field_name, value, &field_meta.fieldtype)?;
        }
        "Check" => validate_boolean(field_name, value)?,
        "JSON" => validate_json(field_name, value)?,
        _ => {}
    }

    // Length validation
    if let Some(max_len) = field_meta.max_length
        && let Some(s) = value.as_str()
        && s.chars().count() > max_len as usize
    {
        // A7: `s.len()` counts *bytes*, so `max_length: 10` rejected a
        // 10-character multibyte string (`"日本語日本語"` is 30 bytes). Frappe
        // compares characters (`len` on a unicode string), so do the same.
        return Err(ferris_core::Error::Validation(
            ferris_core::ValidationError::Field {
                field: field_name.to_string(),
                message: format!("Maximum length is {max_len} characters"),
            },
        ));
    }

    // Range validation for numbers. `Currency`/`Percent` already checked their
    // bounds with `Decimal` in `validate_currency`; re-checking through `f64`
    // here would reintroduce the rounding the exact path exists to avoid.
    let decimal_field = matches!(field_meta.fieldtype.as_str(), "Currency" | "Percent");
    if !decimal_field {
        if let Some(max_val) = &field_meta.max_value {
            validate_max_value(field_name, value, max_val)?;
        }

        if let Some(min_val) = &field_meta.min_value {
            validate_min_value(field_name, value, min_val)?;
        }
    }

    Ok(())
}

fn field_error(field_name: &str, message: impl Into<String>) -> ferris_core::Error {
    ferris_core::Error::Validation(ferris_core::ValidationError::Field {
        field: field_name.to_string(),
        message: message.into(),
    })
}

/// Whether a document value counts as "not filled" for a required rule.
///
/// The Desk sends `""` for a cleared input and the engine stores `null` for a
/// column with no value, so both mean empty. A child table with zero rows is
/// empty too, matching the form's "required table" affordance.
fn is_empty_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Bool(_) | Value::Number(_) | Value::Decimal(_) | Value::Object(_) => false,
    }
}

/// Evaluate a metadata condition against the document being written.
///
/// This is the server half of the one grammar the Desk also uses. Unlike the
/// Desk, an expression the parser does not understand is an **error**: silently
/// skipping a rule would disable a mandatory/read-only constraint because of a
/// typo in metadata.
///
/// The context is deliberately empty. The engine validates a parent document
/// only — it never validates a child-table row on its own — so there is no
/// parent document to bind `parent.<field>` to, and a write does not carry the
/// form's unsaved flag. [`RuleContext::default`] therefore turns `__islocal`,
/// `__unsaved` and `parent.<field>` into an explicit
/// [`ferris_schema::rules::RuleErrorKind::Unsupported`] → `ValidationError::Invalid`,
/// which is the fail-closed policy, not a silent `false`.

/// Whether `doctype`'s current workflow state (or the absence of a workflow)
/// advertises `capability`. Mirrors `crate::engine::write::workflow::allows_capability`
/// without depending on the private `engine::write` module path.
fn capability_allowed(doctype: &str, document: &Value, capability: &str) -> bool {
    let Some(workflow) = crate::workflow::global_workflow_engine().get(doctype) else {
        return true;
    };
    let state_name = document
        .get("workflow_state")
        .and_then(Value::as_str)
        .filter(|state| !state.is_empty())
        .unwrap_or(workflow.initial_state.as_str());
    workflow.allows(state_name, capability)
}

/// A source of extra facts for a condition evaluation.
///
/// The document's own fields are always consulted first; `extra` only supplies
/// facts the document does not carry itself (`__cap_write`, `__cap_delete`,
/// ...). A `HashMap` or any closure returning `Option<Value>` both qualify, so
/// callers can either pre-build the capability map or compute it lazily.
pub trait ExtraLookup {
    fn get_extra(&self, name: &str) -> Option<Value>;
}

impl ExtraLookup for Option<&HashMap<String, Value>> {
    fn get_extra(&self, name: &str) -> Option<Value> {
        self.and_then(|map| map.get(name).cloned())
    }
}

impl ExtraLookup for &HashMap<String, Value> {
    fn get_extra(&self, name: &str) -> Option<Value> {
        self.get(name).cloned()
    }
}

impl<F> ExtraLookup for F
where
    F: Fn(&str) -> Option<Value>,
{
    fn get_extra(&self, name: &str) -> Option<Value> {
        self(name)
    }
}

#[allow(clippy::result_large_err)] // the crate-wide error taxonomy; boxing it would leak
pub(crate) fn evaluate_condition<E>(
    document: &Value,
    expression: &str,
    fieldname: &str,
    extra: E,
) -> Result<bool>
where
    E: ExtraLookup,
{
    let lookup = |name: &str| {
        if let Some(value) = document.get(name) {
            return Some(rule_value(value));
        }
        extra.get_extra(name).map(|v| rule_value(&v))
    };
    evaluate_rule_with(expression, &lookup, &RuleContext::default()).map_err(|error| {
        Error::Validation(ValidationError::Invalid(format!(
            "field `{fieldname}` has an invalid condition `{expression}`: {error}"
        )))
    })
}

/// Enforce `mandatory_depends_on` on the document being written.
///
/// `reqd` is already checked per field by [`validate_field`]; this adds the
/// conditional half so a direct `POST /api/resource` cannot skip a field the
/// form would have required. `depends_on` is deliberately not consulted: it is
/// visibility, not a write rule.
///
/// # Errors
///
/// `ValidationError::Required` when an active condition leaves the field empty,
/// and `ValidationError::Invalid` when the expression cannot be parsed.
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy; boxing it would leak
pub fn validate_mandatory_conditions(meta: &DoctypeMeta, document: &Value) -> Result<()> {
    // B1: the capability facts come from the registered workflow (if any).
    // Without a workflow `allows_capability` is true for every capability, so
    // the base behaviour is preserved.
    let extra = |name: &str| -> Option<Value> {
        if let Some(capability) = name.strip_prefix("__cap_") {
            return Some(Value::Bool(capability_allowed(
                &meta.name, document, capability,
            )));
        }
        None
    };
    for field in &meta.fields {
        let Some(expression) = field
            .mandatory_depends_on
            .as_deref()
            .filter(|expression| !expression.trim().is_empty())
        else {
            continue;
        };
        let active = evaluate_condition(document, expression, &field.fieldname, &extra)?;
        if !active {
            continue;
        }
        let value = document
            .get(&field.fieldname)
            .cloned()
            .unwrap_or(Value::Null);
        if is_empty_value(&value) {
            return Err(Error::Validation(ValidationError::Required(
                field.label.as_ref().unwrap_or(&field.fieldname).clone(),
            )));
        }
    }
    Ok(())
}

/// Enforce the update-only field rules: `set_only_once` and
/// `read_only_depends_on`.
///
/// Both compare the document about to be persisted with the stored row, so a
/// read-modify-write round trip that repeats an unchanged value never faults.
/// They run on update only: a new document may set a write-once field and a
/// read-only-now expression describes a state, not a creation rule.
///
/// # Errors
///
/// `ValidationError::Invalid` when a write-once field changes, when a field
/// made read-only by its condition changes, or when a condition cannot be
/// parsed.
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy; boxing it would leak
#[allow(clippy::implicit_hasher)] // the caller always passes the engine's map
pub fn validate_update_rules(
    meta: &DoctypeMeta,
    stored: &HashMap<String, Value>,
    document: &Value,
) -> Result<()> {
    for field in &meta.fields {
        let previous = stored.get(&field.fieldname).cloned().unwrap_or(Value::Null);
        let current = document
            .get(&field.fieldname)
            .cloned()
            .unwrap_or(Value::Null);
        let changed = previous != current;

        if field.set_only_once && changed && !is_empty_value(&previous) {
            return Err(Error::Validation(ValidationError::Invalid(format!(
                "`{}` is set only once and cannot be changed after creation \
                 (stored {:?}, got {:?})",
                field.fieldname, previous, current
            ))));
        }

        let Some(expression) = field
            .read_only_depends_on
            .as_deref()
            .filter(|expression| !expression.trim().is_empty())
        else {
            continue;
        };
        let extra = |name: &str| -> Option<Value> {
            if let Some(capability) = name.strip_prefix("__cap_") {
                return Some(Value::Bool(capability_allowed(
                    &meta.name, document, capability,
                )));
            }
            None
        };
        let active = evaluate_condition(document, expression, &field.fieldname, &extra)?;
        if active && changed {
            return Err(Error::Validation(ValidationError::Invalid(format!(
                "`{}` is read-only while `{expression}` holds \
                 (stored {:?}, got {:?})",
                field.fieldname, previous, current
            ))));
        }
    }
    Ok(())
}

use rules::*;

mod format;
mod rules;

#[cfg(test)]
mod tests;

pub use format::{is_valid_email, is_valid_phone, is_valid_url};

//! Validation and canonicalization of a `Link` field's `link_filters`.
//!
//! A `Link` may narrow the documents its picker offers. The declaration is the
//! same structural filter grammar the list views already use — rows of
//! `[field, operator, value, or?]` — so the server applies it with the very
//! engine that answers `POST /api/resource/{doctype}/list`, and the Desk sends
//! it back to the same search endpoint. No second filter language and no SQL:
//! the fieldname must be a plain identifier that names a stored column of the
//! target `DocType`, the operator must be one [`FilterOp`] knows, and the value
//! is data, never an expression.
//!
//! The function here does both jobs on purpose:
//!
//! - [`validate_link_filters`] is the write-time gate for a declared `DocType`,
//!   a runtime one and a `Property Setter`;
//! - [`normalize_link_filters`] returns the canonical spelling the store keeps,
//!   so two equivalent rows (a missing `or` flag, `IN` supplied as a JSON
//!   array) cannot reach the wire as different bytes.

use ferris_core::{Error, ValidationError};
use serde_json::Value;

use crate::contract::list::FilterOp;
use crate::registry::DoctypeMeta;

/// The one error shape this module produces.
fn invalid(message: impl Into<String>) -> Error {
    Error::Validation(ValidationError::Invalid(message.into()))
}

/// Whether `field` names a column a list filter can read on `meta`.
///
/// A system column (`name`, `owner`, `docstatus`, `creation`, `modified`, …) is
/// always filterable; a declared field is only filterable when it has a real
/// column, which excludes layout breaks and child tables.
fn filterable_field(meta: &DoctypeMeta, field: &str) -> bool {
    if crate::migration::is_indexable_column(field) {
        return true;
    }
    meta.fields.iter().any(|declared| {
        declared.fieldname == field
            && !declared.r#virtual
            && !crate::fieldtype::NON_STORED_FIELDTYPES.contains(&declared.fieldtype.trim())
    })
}

/// The scalar spelling of a filter value, or `None` when the JSON is a shape a
/// list filter cannot carry (an object, or an array outside `in`).
fn scalar(value: &Value) -> Option<String> {
    Some(match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => String::new(),
        Value::Array(_) | Value::Object(_) => return None,
    })
}

/// The value of one row, canonicalized: `in` accepts a JSON array as the
/// shorthand for the comma-separated text the engine reads.
fn row_value(value: &Value, op: FilterOp) -> ferris_core::Result<String> {
    if op == FilterOp::In
        && let Value::Array(items) = value
    {
        if items.is_empty() {
            return Err(invalid("an `in` filter needs at least one value"));
        }
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(scalar(item).ok_or_else(|| {
                invalid("an `in` filter accepts only strings, numbers or booleans")
            })?);
        }
        if parts.iter().any(|part| part.trim().is_empty()) {
            return Err(invalid("an `in` filter cannot carry an empty value"));
        }
        return Ok(parts.join(","));
    }
    scalar(value).ok_or_else(|| {
        invalid(
            "a link filter value must be a string, number, boolean or null \
             (`in` also accepts a JSON array)",
        )
    })
}

/// Validate `raw` and return its canonical JSON spelling.
///
/// `target` is the `DocType` the `Link` points at. When it is known, every
/// fieldname must be a stored column of it; when it is not (a `Dynamic Link`,
/// or a target declared later in the same bundle), only the structure is
/// checked and the API validates the field names again against the `DocType`
/// actually queried.
///
/// An empty string is "no filter" and canonicalizes to `[]`.
///
/// # Errors
///
/// [`ValidationError::Invalid`] for a non-array payload, a malformed row, an
/// unknown operator, a fieldname that is not a plain identifier, or a fieldname
/// the target does not store.
pub fn normalize_link_filters(
    raw: &str,
    target: Option<&DoctypeMeta>,
) -> ferris_core::Result<String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok("[]".to_string());
    }
    let parsed: Value = serde_json::from_str(text)
        .map_err(|error| invalid(format!("link_filters is not valid JSON: {error}")))?;
    let rows = parsed.as_array().ok_or_else(|| {
        invalid("link_filters must be a JSON array of [field, operator, value] rows")
    })?;

    let mut canonical = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let row = row.as_array().ok_or_else(|| {
            invalid(format!(
                "link_filters row #{index} is not a [field, operator, value] array"
            ))
        })?;
        if !(3..=4).contains(&row.len()) {
            return Err(invalid(format!(
                "link_filters row #{index} has {} elements; expected [field, operator, value] with an optional `or` flag",
                row.len()
            )));
        }
        let field = row[0]
            .as_str()
            .ok_or_else(|| invalid(format!("link_filters row #{index} field is not a string")))?;
        if field.trim() != field || field.is_empty() {
            return Err(invalid(format!(
                "link_filters row #{index} field {field:?} is empty or has surrounding whitespace"
            )));
        }
        // The planner quotes filters through `Ident`; validating here rejects a
        // name that could never be a column before it reaches the engine.
        ferris_db::sql::Ident::new(field).map_err(|_| {
            invalid(format!(
                "link_filters field `{field}` is not a valid column name"
            ))
        })?;

        let token = row[1].as_str().ok_or_else(|| {
            invalid(format!(
                "link_filters row #{index} operator is not a string"
            ))
        })?;
        let op = FilterOp::from_str(token).ok_or_else(|| {
            invalid(format!(
                "link_filters row #{index} uses operator `{token}`; allowed operators are like, equals, in, gt, gte, lt, lte"
            ))
        })?;
        let value = row_value(&row[2], op)
            .map_err(|_| invalid(format!("link_filters row #{index} has an unusable value")))?;
        let or = match row.get(3) {
            None => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(invalid(format!(
                    "link_filters row #{index} `or` flag is not a boolean"
                )));
            }
        };

        if let Some(meta) = target
            && !filterable_field(meta, field)
        {
            return Err(invalid(format!(
                "link_filters field `{field}` is not a stored field of `{}`",
                meta.name
            )));
        }

        canonical.push(serde_json::json!([field, op.as_str(), value, or]));
    }

    serde_json::to_string(&canonical)
        .map_err(|error| invalid(format!("link_filters could not be normalized: {error}")))
}

/// Whether `raw` is a valid `link_filters` declaration for `target`.
///
/// # Errors
///
/// See [`normalize_link_filters`].
pub fn validate_link_filters(raw: &str, target: Option<&DoctypeMeta>) -> ferris_core::Result<()> {
    normalize_link_filters(raw, target).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::FieldMeta;

    fn target() -> DoctypeMeta {
        DoctypeMeta {
            name: "Probe Target".to_string(),
            module: "Test".to_string(),
            fields: vec![
                FieldMeta::data("title"),
                FieldMeta::select("status", "Open\nClosed"),
                FieldMeta::table("lines", "Probe Line"),
                FieldMeta::section_break("details"),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn a_structural_row_is_accepted_and_canonicalized() {
        let canonical =
            normalize_link_filters(r#"[["status","equals","Open"]]"#, Some(&target())).unwrap();
        assert_eq!(canonical, r#"[["status","equals","Open",false]]"#);
    }

    #[test]
    fn an_empty_declaration_is_no_filter() {
        assert_eq!(normalize_link_filters("   ", None).unwrap(), "[]");
        assert!(validate_link_filters("", Some(&target())).is_ok());
    }

    #[test]
    fn in_accepts_the_json_array_shorthand() {
        let canonical =
            normalize_link_filters(r#"[["status","in",["Open","Closed"]]]"#, Some(&target()))
                .unwrap();
        assert_eq!(canonical, r#"[["status","in","Open,Closed",false]]"#);
    }

    #[test]
    fn a_document_name_and_a_system_column_are_filterable() {
        for field in ["name", "owner", "docstatus", "title"] {
            let raw = format!(r#"[["{field}","equals","x"]]"#);
            assert!(
                validate_link_filters(&raw, Some(&target())).is_ok(),
                "{field} should be filterable"
            );
        }
    }

    #[test]
    fn a_non_stored_or_unknown_field_is_refused() {
        for field in ["lines", "details", "missing", "title; DROP TABLE x"] {
            let raw = format!(r#"[["{field}","equals","x"]]"#);
            assert!(
                validate_link_filters(&raw, Some(&target())).is_err(),
                "{field} must be refused"
            );
        }
    }

    #[test]
    fn an_unknown_operator_is_refused() {
        for operator in ["=", "!=", "regex", "sql"] {
            let raw = format!(r#"[["status","{operator}","Open"]]"#);
            assert!(
                validate_link_filters(&raw, Some(&target())).is_err(),
                "{operator} must be refused"
            );
        }
    }

    #[test]
    fn a_malformed_payload_is_refused() {
        for raw in [
            "not json",
            "{}",
            r#"[["status"]]"#,
            r#"[["status","equals"]]"#,
            r#"[["status","equals","Open",false,"extra"]]"#,
            r#"[["status","equals",{"sql":"1=1"}]]"#,
            r#"[["status","in",[]]]"#,
            r#"[["status","equals","Open","yes"]]"#,
        ] {
            assert!(
                validate_link_filters(raw, Some(&target())).is_err(),
                "{raw} must be refused"
            );
        }
    }

    #[test]
    fn fields_are_structural_only_when_the_target_is_unknown() {
        assert!(validate_link_filters(r#"[["unknown","equals","x"]]"#, None).is_ok());
        assert!(validate_link_filters(r#"[["unknown","equals","x"]]"#, Some(&target())).is_err());
    }
}

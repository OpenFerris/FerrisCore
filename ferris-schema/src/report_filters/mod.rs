//! Declarative report filters: the `Report.filters` JSON contract.
//!
//! A `Query Report` derives its filters from the `:placeholders` its SQL
//! declares. A `Script Report` has none — Rhai is not scanned for `:names` — so
//! it declares them as JSON on the `Report` row:
//!
//! ```json
//! [
//!   {
//!     "fieldname": "status",
//!     "label": "Status",
//!     "fieldtype": "Select",
//!     "options": "open\nclosed",
//!     "default": "open",
//!     "reqd": true
//!   }
//! ]
//! ```
//!
//! One parser serves three call sites: the save-time validation of the `Report`
//! row, the definition the Desk paints, and the run request that the server
//! validates before executing the script. Keeping them here means the three
//! cannot disagree about what a valid declaration or a valid value is.
//!
//! The supported fieldtypes are deliberately a subset of
//! [`crate::fieldtype::FIELDTYPES`]: a report filter is a scalar control, not a
//! child table. `Link` and `Select` must name their target/choices in
//! `options`; every default must already have the type the control would send.

use std::collections::HashSet;

use ferris_core::{Error, Map, Result, ValidationError, Value};
use serde::{Deserialize, Serialize};

/// The fieldtypes a declarative report filter may use.
pub const FILTER_FIELDTYPES: &[&str] = &[
    "Date", "Data", "Link", "Select", "Check", "Int", "Float", "Currency",
];

/// One filter a report declares: the shape the Desk paints and the server
/// enforces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeclarativeFilter {
    /// The key in the `filters` object the script receives.
    pub fieldname: String,
    /// The human label; defaults to `fieldname` when the declaration omits it.
    pub label: String,
    /// One of [`FILTER_FIELDTYPES`].
    pub fieldtype: String,
    /// The value used when the caller omits the filter, if any.
    pub default: Option<Value>,
    /// Newline-separated choices for `Select`, the target DocType for `Link`.
    pub options: Option<String>,
    /// Whether a run without a value is refused.
    pub reqd: bool,
}

impl DeclarativeFilter {
    /// The label to paint: never blank, so a declaration that omits it still
    /// has an accessible name.
    #[must_use]
    pub fn label(&self) -> &str {
        if self.label.trim().is_empty() {
            &self.fieldname
        } else {
            &self.label
        }
    }
}

/// Parse and validate the `Report.filters` JSON.
///
/// Accepts the stored shape (a JSON array, as the `JSON` column reads back) and
/// a JSON **string** (the form a text column or a hand-written `reports/*.json`
/// may carry). `Null`, an absent value and an empty string mean "no declared
/// filters" and answer an empty list.
///
/// Every error names the entry and the field that failed, e.g.
/// `Report.filters[1].fieldtype: unknown fieldtype …`.
pub fn parse_declarative_filters(raw: &Value) -> Result<Vec<DeclarativeFilter>> {
    let value = match raw {
        Value::Null => return Ok(Vec::new()),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(Vec::new());
            }
            serde_json::from_str::<serde_json::Value>(text)
                .map(Value::from_json)
                .map_err(|error| validation(format!("Report.filters is not valid JSON: {error}")))?
        }
        other => other.clone(),
    };
    let Value::Array(entries) = value else {
        return Err(validation(
            "Report.filters must be a JSON array of filter declarations",
        ));
    };

    let mut filters = Vec::with_capacity(entries.len());
    let mut seen: HashSet<String> = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let filter = parse_filter(index, entry)?;
        if !seen.insert(filter.fieldname.clone()) {
            return Err(filter_error(
                index,
                "fieldname",
                format!("duplicate fieldname `{}`", filter.fieldname),
            ));
        }
        filters.push(filter);
    }
    Ok(filters)
}

fn parse_filter(index: usize, raw: &Value) -> Result<DeclarativeFilter> {
    let Value::Object(map) = raw else {
        return Err(filter_error(
            index,
            "",
            "every filter must be a JSON object",
        ));
    };

    let fieldname = match map.get("fieldname") {
        Some(Value::String(name)) if !name.trim().is_empty() => name.trim().to_string(),
        _ => {
            return Err(filter_error(
                index,
                "fieldname",
                "a non-empty string is required",
            ));
        }
    };
    if !is_filter_identifier(&fieldname) {
        return Err(filter_error(
            index,
            "fieldname",
            format!(
                "`{fieldname}` is not a valid filter name; use letters, digits and underscores \
                 (and do not start with a digit)"
            ),
        ));
    }

    let label = match map.get("label") {
        None | Some(Value::Null) => fieldname.clone(),
        Some(Value::String(label)) if label.trim().is_empty() => fieldname.clone(),
        Some(Value::String(label)) => label.trim().to_string(),
        Some(_) => {
            return Err(filter_error(index, "label", "must be a string"));
        }
    };

    let fieldtype = match map.get("fieldtype") {
        Some(Value::String(fieldtype)) if !fieldtype.trim().is_empty() => {
            fieldtype.trim().to_string()
        }
        _ => {
            return Err(filter_error(
                index,
                "fieldtype",
                "a non-empty string is required",
            ));
        }
    };
    if !FILTER_FIELDTYPES.contains(&fieldtype.as_str()) {
        return Err(filter_error(
            index,
            "fieldtype",
            format!(
                "unknown fieldtype `{fieldtype}`; expected one of {}",
                FILTER_FIELDTYPES.join(", ")
            ),
        ));
    }

    let options = match map.get("options") {
        None | Some(Value::Null) => None,
        Some(Value::String(options)) if options.trim().is_empty() => None,
        Some(Value::String(options)) => Some(options.trim().to_string()),
        Some(_) => {
            return Err(filter_error(index, "options", "must be a string"));
        }
    };
    if matches!(fieldtype.as_str(), "Link" | "Select") && options.is_none() {
        let what = if fieldtype == "Link" {
            "the target DocType"
        } else {
            "its newline-separated choices"
        };
        return Err(filter_error(
            index,
            "options",
            format!("a {fieldtype} filter must declare {what}"),
        ));
    }

    let reqd = match map.get("reqd") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(reqd)) => *reqd,
        Some(_) => {
            return Err(filter_error(index, "reqd", "must be a boolean"));
        }
    };

    let default = match map.get("default") {
        None | Some(Value::Null) => None,
        Some(value) => {
            validate_default(index, &fieldname, &fieldtype, options.as_deref(), value)?;
            Some(normalize_numeric(&fieldtype, value))
        }
    };

    Ok(DeclarativeFilter {
        fieldname,
        label,
        fieldtype,
        default,
        options,
        reqd,
    })
}

/// Reject a declared default the control could never produce.
fn validate_default(
    index: usize,
    fieldname: &str,
    fieldtype: &str,
    options: Option<&str>,
    value: &Value,
) -> Result<()> {
    let valid = match fieldtype {
        "Check" => matches!(value, Value::Bool(_)),
        "Int" => integer_value(value).is_some(),
        "Float" | "Currency" => number_value(value).is_some(),
        "Select" => select_value(options, value).is_some(),
        // `Date`, `Data` and `Link` are text controls.
        _ => non_empty_text(value).is_some(),
    };
    if valid {
        return Ok(());
    }
    let expected = match fieldtype {
        "Check" => "a boolean".to_string(),
        "Int" => "an integer".to_string(),
        "Float" | "Currency" => "a number".to_string(),
        "Select" => format!(
            "one of the declared choices ({})",
            select_choices(options).join(", ")
        ),
        _ => "a non-empty string".to_string(),
    };
    Err(filter_error(
        index,
        "default",
        format!("`{fieldname}` default must be {expected}"),
    ))
}

/// Validate the values a run request carries against the declaration.
///
/// The answer is the object the script receives: declared defaults fill the
/// gaps, blanks are treated as absent, and every value is coerced to the type
/// its control declares. A missing required filter, an undeclared key, a value
/// of the wrong type and a `Select` outside its choices are all
/// [`ValidationError::InvalidValue`] naming the filter, which the HTTP layer
/// answers as `422`.
pub fn validate_filter_values(declared: &[DeclarativeFilter], values: &Value) -> Result<Value> {
    let supplied = match values {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        _ => {
            return Err(value_error(
                "filters",
                "must be an object of declared filter values",
            ));
        }
    };

    for key in supplied.keys() {
        if !declared.iter().any(|filter| &filter.fieldname == key) {
            return Err(value_error(key, "is not a filter this report declares"));
        }
    }

    let mut resolved = Map::new();
    for filter in declared {
        let present = supplied
            .get(&filter.fieldname)
            .filter(|value| !is_blank(value));
        let value = match present {
            Some(value) => coerce_value(filter, value)?,
            None => match &filter.default {
                Some(default) => default.clone(),
                None if filter.reqd => {
                    return Err(value_error(&filter.fieldname, "is required"));
                }
                None => continue,
            },
        };
        resolved.insert(filter.fieldname.clone(), value);
    }
    Ok(Value::Object(resolved))
}

fn coerce_value(filter: &DeclarativeFilter, value: &Value) -> Result<Value> {
    match filter.fieldtype.as_str() {
        "Check" => match value {
            Value::Bool(value) => Ok(Value::Bool(*value)),
            _ => Err(value_error(&filter.fieldname, "must be a boolean")),
        },
        "Int" => integer_value(value)
            .map(Value::from)
            .ok_or_else(|| value_error(&filter.fieldname, "must be an integer")),
        "Float" => number_value(value)
            .map(Value::from)
            .ok_or_else(|| value_error(&filter.fieldname, "must be a number")),
        "Currency" => value
            .as_decimal()
            .or_else(|| value.as_str().and_then(Value::parse_decimal))
            .map(Value::decimal)
            .or_else(|| number_value(value).map(Value::from))
            .ok_or_else(|| value_error(&filter.fieldname, "must be a number")),
        "Select" => select_value(filter.options.as_deref(), value)
            .map(Value::string)
            .ok_or_else(|| {
                let choices = select_choices(filter.options.as_deref()).join(", ");
                value_error(
                    &filter.fieldname,
                    format!("must be one of the declared choices ({choices})"),
                )
            }),
        "Date" | "Data" => non_empty_text(value)
            .map(|text| Value::string(text.to_string()))
            .ok_or_else(|| value_error(&filter.fieldname, "must be a string")),
        "Link" => non_empty_text(value)
            .map(|text| Value::string(text.to_string()))
            .ok_or_else(|| value_error(&filter.fieldname, "must be the name of a linked document")),
        // `parse_filter` refuses anything else, so this is unreachable for a
        // declaration that came through the parser.
        other => Err(value_error(
            &filter.fieldname,
            format!("uses the unknown filter fieldtype `{other}`"),
        )),
    }
}

fn is_filter_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn non_empty_text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn number_value(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
        })
        .filter(|number| number.is_finite())
}

fn integer_value(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_str()
            .and_then(|text| text.trim().parse::<i64>().ok())
    })
}

fn select_choices(options: Option<&str>) -> Vec<String> {
    options
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|choice| !choice.is_empty())
        .map(str::to_string)
        .collect()
}

fn select_value(options: Option<&str>, value: &Value) -> Option<String> {
    let text = non_empty_text(value)?;
    if select_choices(options).iter().any(|choice| choice == text) {
        Some(text.to_string())
    } else {
        None
    }
}

/// Normalize a numeric default to the JSON value its control would send, so the
/// Desk paints a number rather than text and the script receives the same type.
fn normalize_numeric(fieldtype: &str, value: &Value) -> Value {
    match fieldtype {
        "Int" => integer_value(value).map_or_else(|| value.clone(), Value::from),
        "Float" => number_value(value).map_or_else(|| value.clone(), Value::from),
        "Currency" => value
            .as_decimal()
            .or_else(|| value.as_str().and_then(Value::parse_decimal))
            .map_or_else(|| value.clone(), Value::decimal),
        _ => value.clone(),
    }
}

fn is_blank(value: &Value) -> bool {
    value.as_str().is_some_and(|text| text.trim().is_empty())
}

fn validation(message: impl Into<String>) -> Error {
    Error::Validation(ValidationError::Invalid(message.into()))
}

fn filter_error(index: usize, field: &str, message: impl std::fmt::Display) -> Error {
    let path = if field.is_empty() {
        format!("Report.filters[{index}]")
    } else {
        format!("Report.filters[{index}].{field}")
    };
    validation(format!("{path}: {message}"))
}

fn value_error(field: &str, message: impl std::fmt::Display) -> Error {
    Error::Validation(ValidationError::InvalidValue {
        field: field.to_string(),
        message: message.to_string(),
    })
}

#[cfg(test)]
mod tests;

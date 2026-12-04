//! Argument validation against the row's `Widget Param` schema.
//!
//! The same child `DocType` backs dashboard widgets and actions, so the meaning
//! of `required`, `options`, `value_type` and `depends_on` is not redefined
//! here; this module only enforces it on the server.

use std::collections::HashSet;

use ferris_core::{Error, Map, Result, ValidationError, Value};
use ferris_schema::contract::WidgetParam;
use ferris_schema::rules::{evaluate, rule_value};

use super::field_error;

/// Validate `args` against the row's parameter schema.
///
/// Unknown keys are refused (a typo must not be silently dropped), a required
/// parameter is required only while its `depends_on` is true, a `number`/`bool`
/// parameter must parse, and a parameter that declares `options` only accepts a
/// declared value. `depends_on` sees the document plus the submitted arguments,
/// so one parameter can depend on another. A malformed expression is a `400`:
/// the apply validator already parses metadata, and executing against an
/// expression the server cannot prove would be a guess.
///
/// # Errors
///
/// [`ValidationError::Field`] for an unknown key or an unparseable value,
/// [`ValidationError::Required`] for a missing active required parameter, and
/// [`ValidationError::Invalid`] for a malformed `depends_on`.
pub fn validate_args(params: &[WidgetParam], args: &Map, document: &Value) -> Result<()> {
    let declared: HashSet<&str> = params
        .iter()
        .map(|param| param.name.trim())
        .filter(|name| !name.is_empty())
        .collect();
    for key in args.keys() {
        if !declared.contains(key.as_str()) {
            return Err(field_error(&format!("args.{key}"), "unknown parameter"));
        }
    }

    let lookup = |name: &str| {
        args.get(name)
            .map(rule_value)
            .or_else(|| document.get(name).map(rule_value))
    };
    for param in params {
        let name = param.name.trim();
        if name.is_empty() {
            continue;
        }
        let active = match param
            .depends_on
            .as_deref()
            .map(str::trim)
            .filter(|expression| !expression.is_empty())
        {
            None => true,
            Some(expression) => evaluate(expression, &lookup).map_err(|error| {
                Error::Validation(ValidationError::Invalid(format!(
                    "parameter `{name}` has an invalid `depends_on` `{expression}`: {error}"
                )))
            })?,
        };
        if !active {
            continue;
        }
        let Some(value) = args.get(name) else {
            if param.required {
                return Err(missing_parameter(param, name));
            }
            continue;
        };
        if is_empty(value) {
            if param.required {
                return Err(missing_parameter(param, name));
            }
            continue;
        }
        validate_value(param, name, value)?;
    }
    Ok(())
}

fn validate_value(param: &WidgetParam, name: &str, value: &Value) -> Result<()> {
    match param.value_type.trim().to_ascii_lowercase().as_str() {
        "number" => {
            let ok = matches!(value, Value::Number(_) | Value::Decimal(_))
                || value
                    .as_str()
                    .is_some_and(|text| text.trim().parse::<f64>().is_ok());
            if !ok {
                return Err(field_error(name, "must be a number"));
            }
        }
        "bool" => {
            let ok = matches!(value, Value::Bool(_))
                || value.as_str().is_some_and(|text| {
                    matches!(
                        text.trim().to_ascii_lowercase().as_str(),
                        "true" | "false" | "1" | "0"
                    )
                });
            if !ok {
                return Err(field_error(name, "must be a boolean"));
            }
        }
        _ => {}
    }
    // `options` is the allowed-value list of a select, whatever the value type
    // says: a param that declares one only accepts a declared value.
    if !param.options.is_empty() {
        let Some(text) = value.as_str() else {
            return Err(field_error(
                name,
                "must be text to match the declared options",
            ));
        };
        if !param.options.iter().any(|option| option == text) {
            return Err(field_error(
                name,
                format!("must be one of {}", param.options.join(", ")),
            ));
        }
    }
    Ok(())
}

fn missing_parameter(param: &WidgetParam, name: &str) -> Error {
    let label = param
        .label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or(name);
    Error::Validation(ValidationError::Required(label.to_string()))
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        _ => false,
    }
}

//! The wire envelope of one run.
//!
//! A method may return the envelope itself (an object with a boolean `ok`);
//! otherwise its return value becomes `data` on a successful envelope. An
//! `ok: false` envelope is still a `Result::Ok` at this layer so the router can
//! answer it as a `409` with the same body the Desk already knows.

use ferris_core::Value;
use ferris_schema::contract::DynDocAction;

use serde::Serialize;

/// The normalized answer of one run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActionOutcome {
    pub ok: bool,
    pub message: Option<String>,
    /// Lowercase `auto` | `document` | `list` | `none`.
    pub refresh: String,
    pub redirect: Option<String>,
    pub data: Value,
    /// Close the dialog even when `data` is present.
    pub close: bool,
}

/// Normalize a `refresh` value to the lowercase wire vocabulary.
#[must_use]
pub fn normalize_refresh(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_ascii_lowercase();
    matches!(lowered.as_str(), "auto" | "document" | "list" | "none").then_some(lowered)
}

/// Normalize a method's return value into the action envelope.
///
/// An object with a boolean `ok` is used as the envelope (known fields are
/// projected, `refresh` is lowercased and unknown values fall back to the row).
/// Anything else is a successful result wrapped as `{ ok: true, data: <value> }`.
#[must_use]
pub fn normalize_outcome(value: Value, action: &DynDocAction) -> ActionOutcome {
    let fallback = action_refresh(action);
    let Value::Object(mut object) = value else {
        return ActionOutcome {
            ok: true,
            message: success_message(action),
            refresh: fallback,
            redirect: None,
            data: value,
            close: false,
        };
    };
    let Some(ok) = object.get("ok").and_then(Value::as_bool) else {
        return ActionOutcome {
            ok: true,
            message: success_message(action),
            refresh: fallback,
            redirect: None,
            data: Value::Object(object),
            close: false,
        };
    };
    let refresh = object
        .get("refresh")
        .and_then(Value::as_str)
        .and_then(normalize_refresh)
        .unwrap_or(fallback);
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string);
    let redirect = object
        .get("redirect")
        .and_then(Value::as_str)
        .map(str::to_string);
    let close = object
        .get("close")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let data = object.remove("data").unwrap_or(Value::Null);
    ActionOutcome {
        ok,
        message,
        refresh,
        redirect,
        data,
        close,
    }
}

/// A refused action (`visible_if`/`enabled_if`): a `409` the Desk renders with
/// the same envelope as a successful run.
pub(super) fn denied(action: &DynDocAction, reason: &str) -> ActionOutcome {
    ActionOutcome {
        ok: false,
        message: Some(format!("action `{}` {reason}", action.name)),
        refresh: "none".to_string(),
        redirect: None,
        data: Value::Null,
        close: false,
    }
}

fn action_refresh(action: &DynDocAction) -> String {
    normalize_refresh(&action.refresh).unwrap_or_else(|| "auto".to_string())
}

fn success_message(action: &DynDocAction) -> Option<String> {
    let message = action
        .success_message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .or_else(|| {
            let label = action.label.trim();
            (!label.is_empty()).then_some(label)
        })
        .unwrap_or(action.name.as_str());
    (!message.is_empty()).then(|| message.to_string())
}

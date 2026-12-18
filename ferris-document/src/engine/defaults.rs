//! Dynamic document defaults: the explicit context and the resolver.
//!
//! A `FieldMeta::default` is declared as a string, but a few strings are not
//! literals: Frappe treats them as *dynamic* values resolved at write time.
//! This module owns that resolution and nothing else. The engine calls it from
//! the insert path (for every `DocType`, not just a Single) and from the update
//! path for a field that is still empty.
//!
//! ## Supported tokens
//!
//! | Token       | Value                                                        |
//! |-------------|--------------------------------------------------------------|
//! | `Today`     | today's date in the caller's zone                            |
//! | `Now`       | the current datetime in the caller's zone                    |
//! | `__user`    | the active user's id                                         |
//! | `:Token`    | a value the context was built with (e.g. `:Company`)         |
//!
//! `Today`/`Now` need a clock and a zone; `__user` needs a user; `:Token` needs
//! that token in [`DefaultContext::tokens`]. A missing input is a **typed**
//! validation error, never an empty string and never the literal token: a field
//! that silently stored `"__user"` would fail validation anyway, and a literal
//! `":Company"` in a Link is worse than a clear refusal.
//!
//! The context is explicit on purpose. The engine does not read `Utc::now()`,
//! the process environment or a site file here: [`EngineContext::defaults`]
//! carries the clock and tokens the caller resolved, so a test can pin a date
//! and a multi-tenant host can resolve `:Company` per request.

#![allow(clippy::result_large_err)] // `ferris_core::Error` is the crate-wide type

use chrono::{DateTime, FixedOffset, Local, Offset, Utc};
use ferris_core::{Error, Result, User, ValidationError, Value};
use ferris_schema::FieldMeta;
use std::collections::HashMap;

use super::EngineContext;
use super::coerce_default;

/// Everything a dynamic default may need, resolved by the caller.
#[derive(Debug, Clone)]
pub struct DefaultContext {
    /// The clock `Today`/`Now` read. Tests pin it; a request leaves it at
    /// [`Utc::now`].
    pub now: DateTime<Utc>,
    /// The zone applied to [`Self::now`]. `None` falls back to the user's
    /// configured offset, then to the process-local zone.
    pub timezone: Option<FixedOffset>,
    /// Values for `:Token` defaults, keyed **without** the leading colon.
    ///
    /// `Company` is a token here, not a concept this crate knows: a caller that
    /// has a company resolves `:Company` by inserting `("Company", value)`.
    pub tokens: HashMap<String, String>,
}

impl Default for DefaultContext {
    fn default() -> Self {
        Self {
            now: Utc::now(),
            timezone: None,
            tokens: HashMap::new(),
        }
    }
}

impl DefaultContext {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pin the clock used by `Today`/`Now`.
    #[must_use]
    pub const fn with_now(mut self, now: DateTime<Utc>) -> Self {
        self.now = now;
        self
    }

    /// Set the zone explicitly.
    #[must_use]
    pub const fn with_timezone_offset(mut self, offset: FixedOffset) -> Self {
        self.timezone = Some(offset);
        self
    }

    /// Set the zone from a config string (`UTC`, `+02:00`, `-0500`).
    ///
    /// A named zone such as `Europe/Madrid` needs a timezone database; this
    /// crate deliberately carries no new dependency for it, so the name is
    /// recorded as "unset" and resolution falls back to the process-local zone.
    /// A host that needs an IANA name passes [`Self::with_timezone_offset`].
    #[must_use]
    pub fn with_timezone(mut self, name: &str) -> Self {
        if let Some(offset) = parse_offset(name) {
            self.timezone = Some(offset);
        }
        self
    }

    /// Add one `:Token` value.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>, value: impl Into<String>) -> Self {
        self.tokens.insert(token.into(), value.into());
        self
    }
}

/// Parse a fixed UTC offset (`UTC`, `Z`, `+02:00`, `-0500`, `+03`).
///
/// Named IANA zones return `None`; see [`DefaultContext::with_timezone`].
#[must_use]
pub fn parse_offset(name: &str) -> Option<FixedOffset> {
    let text = name.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("utc") || text.eq_ignore_ascii_case("gmt") {
        return FixedOffset::east_opt(0);
    }
    if text == "Z" || text == "z" {
        return FixedOffset::east_opt(0);
    }
    let (sign, rest) = match text.as_bytes().first()? {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return None,
    };
    let (hours, minutes) = match rest.split_once(':') {
        Some((hours, minutes)) => (hours, minutes),
        None if rest.len() == 4 => rest.split_at(2),
        None if rest.len() <= 2 => (rest, "0"),
        None => return None,
    };
    let hours: i32 = hours.parse().ok()?;
    let minutes: i32 = minutes.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// The zone a default is rendered in.
fn offset_for(defaults: &DefaultContext, user: Option<&User>) -> FixedOffset {
    defaults
        .timezone
        .or_else(|| {
            user.and_then(|user| user.timezone.as_deref())
                .and_then(parse_offset)
        })
        .unwrap_or_else(|| defaults.now.with_timezone(&Local).offset().fix())
}

fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.trim().is_empty(),
        _ => false,
    }
}

/// Fill every declared default the caller left **absent** on insert.
///
/// An explicit `null` is a value the caller chose (it means "no value"), so a
/// key that is present is never defaulted. This is the historical Single rule,
/// now applied to every `DocType`: a default is metadata, not a Single feature.
pub(in crate::engine) fn apply_insert_defaults(
    ctx: &EngineContext<'_>,
    fields: &mut HashMap<String, Value>,
) -> Result<()> {
    let Some(meta) = ctx.meta else {
        return Ok(());
    };
    for field in &meta.fields {
        if fields.contains_key(&field.fieldname) {
            continue;
        }
        // Engine-owned keys (`owner`, `docstatus`, `name`, …) are stamped by the
        // write path and are not document data. A declaration cannot default
        // them.
        if super::is_engine_field(&field.fieldname) {
            continue;
        }
        // A virtual field is computed on read and has no storage; defaulting it
        // would be discarded by the next read.
        if field.r#virtual {
            continue;
        }
        // A field that declares `fetch_from` is filled by the fetch, not by its
        // own default: otherwise the default would make `fetch_if_empty` see a
        // value on insert and the copy could never happen. If the fetch finds
        // nothing, the field stays empty rather than falling back silently.
        if field.fetch_from.is_some() {
            continue;
        }
        if let Some(value) = resolve_default(field, &ctx.defaults, ctx.user.as_ref())? {
            fields.insert(field.fieldname.clone(), value);
        }
    }
    Ok(())
}

/// Fill a default on update **only** for a field the body did not name and
/// which is still empty.
///
/// The body wins: a field it carried (including an explicit `null`, which is how
/// a caller clears a value) is never defaulted. An existing value is never
/// replaced. This is deliberately narrower than insert; the test
/// `update_leaves_an_existing_value_alone` pins it.
pub(in crate::engine) fn apply_update_defaults(
    ctx: &EngineContext<'_>,
    fields: &mut HashMap<String, Value>,
    explicit: &std::collections::HashSet<String>,
) -> Result<()> {
    let Some(meta) = ctx.meta else {
        return Ok(());
    };
    for field in &meta.fields {
        if explicit.contains(&field.fieldname) || !is_blank(fields.get(&field.fieldname)) {
            continue;
        }
        if super::is_engine_field(&field.fieldname) {
            continue;
        }
        if field.r#virtual {
            continue;
        }
        if field.fetch_from.is_some() {
            continue;
        }
        if let Some(value) = resolve_default(field, &ctx.defaults, ctx.user.as_ref())? {
            fields.insert(field.fieldname.clone(), value);
        }
    }
    Ok(())
}

/// Resolve one field's declared default.
///
/// `None` when the field has no default. A token that needs an input the
/// context lacks is [`ValidationError::Field`].
pub(in crate::engine) fn resolve_default(
    field: &FieldMeta,
    defaults: &DefaultContext,
    user: Option<&User>,
) -> Result<Option<Value>> {
    let Some(raw) = field.default.as_deref() else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let offset = offset_for(defaults, user);
    let local = defaults.now.with_timezone(&offset);
    let missing = |message: String| {
        Error::Validation(ValidationError::Field {
            field: field.fieldname.clone(),
            message,
        })
    };
    let value = match raw {
        "Today" => {
            let date = local.format("%Y-%m-%d").to_string();
            if field.fieldtype == "Datetime" {
                Value::from(format!("{date} 00:00:00"))
            } else {
                Value::from(date)
            }
        }
        "Now" => {
            let date = local.format("%Y-%m-%d").to_string();
            if field.fieldtype == "Date" {
                Value::from(date)
            } else if field.fieldtype == "Time" {
                Value::from(local.format("%H:%M:%S").to_string())
            } else {
                Value::from(local.format("%Y-%m-%d %H:%M:%S").to_string())
            }
        }
        "__user" => match user.map(|user| user.id.as_str()) {
            Some(id) if !id.is_empty() => Value::from(id.to_string()),
            _ => {
                return Err(missing(
                    "the `__user` default needs an active user, and this write has none"
                        .to_string(),
                ));
            }
        },
        token if token.starts_with(':') => {
            let key = &token[1..];
            match defaults.tokens.get(key) {
                Some(value) if !value.is_empty() => Value::from(value.clone()),
                _ => {
                    return Err(missing(format!(
                        "the `{token}` default is not resolved: this write has no `{key}` in its context"
                    )));
                }
            }
        }
        literal => coerce_default(&field.fieldtype, literal),
    };
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(fieldname: &str, fieldtype: &str, default: &str) -> FieldMeta {
        FieldMeta {
            fieldname: fieldname.to_string(),
            fieldtype: fieldtype.to_string(),
            default: Some(default.to_string()),
            ..Default::default()
        }
    }

    fn at(now: &str) -> DefaultContext {
        DefaultContext::new()
            .with_now(
                DateTime::parse_from_rfc3339(now)
                    .unwrap()
                    .with_timezone(&Utc),
            )
            .with_timezone_offset(FixedOffset::east_opt(2 * 3600).unwrap())
    }

    #[test]
    fn today_and_now_use_the_context_clock_and_zone() {
        let defaults = at("2026-12-02T22:30:00Z");
        let today = resolve_default(&field("d", "Date", "Today"), &defaults, None)
            .unwrap()
            .unwrap();
        assert_eq!(today, Value::from("2026-12-03"));
        let now = resolve_default(&field("t", "Datetime", "Now"), &defaults, None)
            .unwrap()
            .unwrap();
        assert_eq!(now, Value::from("2026-12-03 00:30:00"));
    }

    #[test]
    fn today_on_a_datetime_is_midnight() {
        let defaults = at("2026-12-02T10:00:00Z");
        let value = resolve_default(&field("t", "Datetime", "Today"), &defaults, None)
            .unwrap()
            .unwrap();
        assert_eq!(value, Value::from("2026-12-02 00:00:00"));
    }

    #[test]
    fn a_token_without_its_input_is_a_typed_error() {
        let defaults = DefaultContext::new();
        let err =
            resolve_default(&field("owner", "Link", ":Company"), &defaults, None).unwrap_err();
        assert!(matches!(
            err,
            Error::Validation(ValidationError::Field { .. })
        ));

        let err = resolve_default(&field("owner", "Data", "__user"), &defaults, None).unwrap_err();
        assert!(matches!(
            err,
            Error::Validation(ValidationError::Field { .. })
        ));
    }

    #[test]
    fn a_context_token_resolves_and_a_literal_still_coerces() {
        let defaults = DefaultContext::new().with_token("Company", "Ferris");
        let value = resolve_default(&field("company", "Link", ":Company"), &defaults, None)
            .unwrap()
            .unwrap();
        assert_eq!(value, Value::from("Ferris"));
        let value = resolve_default(&field("qty", "Int", "7"), &defaults, None)
            .unwrap()
            .unwrap();
        assert_eq!(value, Value::from(7));
    }

    #[test]
    fn offsets_parse_and_names_do_not() {
        assert_eq!(parse_offset("+02:00"), FixedOffset::east_opt(7200));
        assert_eq!(
            parse_offset("-05:30"),
            FixedOffset::east_opt(-(5 * 3600 + 1800))
        );
        assert_eq!(parse_offset("UTC"), FixedOffset::east_opt(0));
        assert_eq!(parse_offset("Europe/Madrid"), None);
    }
}

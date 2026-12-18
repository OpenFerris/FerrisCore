//! Per-user Desk preferences stored on the `User` document.
//!
//! The six columns this module owns are ordinary fields of the `User` `DocType`
//! (`tab_preferences` / `section_desk`): `theme` and five opaque JSON objects the
//! Desk defines. They are deliberately **not** authorization state, credentials
//! or secrets, so the store exposes them through the same engine path as every
//! other user write — never raw SQL — and only touches the keys the caller sent.
//!
//! Reads treat a missing column, a column that is not valid JSON and a JSON
//! value that is not an object all as the empty object, so a legacy row or a
//! partially written client can never make the preferences endpoint fail.

// `Error` is the crate-wide error type; boxing it here would leak into every
// caller and diverge from the rest of the store.
#![allow(clippy::result_large_err)]

use ferris_core::{Error, Map, Result, SerializationError, ValidationError, Value};
use serde::{Deserialize, Serialize};

use super::UserStore;
use crate::store_support::system_context;

/// Longest `theme` value the engine accepts, in characters.
pub const MAX_THEME_CHARS: usize = 64;

/// Largest serialized `*_preferences` object, in bytes. The check is strict:
/// a value of exactly this size is refused.
pub const MAX_PREFERENCES_BYTES: usize = 64 * 1024;

/// One preference object: a JSON object the Desk owns the shape of.
pub type PreferencesObject = serde_json::Map<String, serde_json::Value>;

/// The full Desk preference envelope for one account.
// `serde_json::Value` has no `Eq` (its numbers are floats), so `Eq` cannot be
// derived even though every preference is a JSON value.
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeskPreferences {
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub sidebar_preferences: PreferencesObject,
    #[serde(default)]
    pub mobile_preferences: PreferencesObject,
    #[serde(default)]
    pub view_preferences: PreferencesObject,
    #[serde(default)]
    pub search_preferences: PreferencesObject,
    #[serde(default)]
    pub tree_preferences: PreferencesObject,
}

impl DeskPreferences {
    /// Project a stored `User` document onto the envelope.
    ///
    /// A missing or non-object JSON column reads as `{}`; a missing `theme`
    /// reads as the empty string.
    fn from_document(document: &Value) -> Self {
        Self {
            theme: document
                .get("theme")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            sidebar_preferences: object_field(document, "sidebar_preferences"),
            mobile_preferences: object_field(document, "mobile_preferences"),
            view_preferences: object_field(document, "view_preferences"),
            search_preferences: object_field(document, "search_preferences"),
            tree_preferences: object_field(document, "tree_preferences"),
        }
    }
}

/// One JSON object column of a stored document, or an empty object.
fn object_field(document: &Value, name: &str) -> PreferencesObject {
    document
        .get(name)
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(key, value)| (key.clone(), value.to_json()))
                .collect()
        })
        .unwrap_or_default()
}

/// A partial update: only the keys the caller sent are written.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DeskPreferencesPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidebar_preferences: Option<PreferencesObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mobile_preferences: Option<PreferencesObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_preferences: Option<PreferencesObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_preferences: Option<PreferencesObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree_preferences: Option<PreferencesObject>,
}

impl DeskPreferencesPatch {
    /// Parse and validate a request body.
    ///
    /// The body must be a JSON object; every known key has the type the column
    /// declares (`theme` a string, each preference a JSON object) and an
    /// unknown key is refused rather than silently dropped. `null` is not an
    /// object, so it is refused too.
    ///
    /// # Errors
    ///
    /// [`ValidationError`] for a malformed body, an unknown key or a value that
    /// exceeds [`MAX_THEME_CHARS`] / [`MAX_PREFERENCES_BYTES`].
    pub fn from_json(body: serde_json::Value) -> Result<Self> {
        let serde_json::Value::Object(map) = body else {
            return Err(invalid("preferences body must be a JSON object"));
        };
        let mut patch = Self::default();
        for (key, value) in map {
            match key.as_str() {
                "theme" => {
                    let theme = value
                        .as_str()
                        .ok_or_else(|| field_error("theme", "expected a string"))?;
                    patch.theme = Some(theme.to_string());
                }
                "sidebar_preferences" => {
                    patch.sidebar_preferences = Some(object_value("sidebar_preferences", &value)?);
                }
                "mobile_preferences" => {
                    patch.mobile_preferences = Some(object_value("mobile_preferences", &value)?);
                }
                "view_preferences" => {
                    patch.view_preferences = Some(object_value("view_preferences", &value)?);
                }
                "search_preferences" => {
                    patch.search_preferences = Some(object_value("search_preferences", &value)?);
                }
                "tree_preferences" => {
                    patch.tree_preferences = Some(object_value("tree_preferences", &value)?);
                }
                other => return Err(invalid(format!("unknown preference key: {other}"))),
            }
        }
        patch.validate()?;
        Ok(patch)
    }

    /// Whether the patch would write nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.theme.is_none() && self.objects().iter().all(|(_, object)| object.is_none())
    }

    /// Validate the bounds the engine column cannot express (object size).
    ///
    /// The theme length and the JSON type are also enforced by the `DocType`
    /// declaration; checking them here keeps a caller-built patch honest even
    /// when it never went through [`Self::from_json`].
    ///
    /// # Errors
    ///
    /// [`ValidationError`] for an oversized theme or preference object.
    pub fn validate(&self) -> Result<()> {
        if let Some(theme) = &self.theme
            && theme.chars().count() > MAX_THEME_CHARS
        {
            return Err(field_error(
                "theme",
                format!("must be at most {MAX_THEME_CHARS} characters"),
            ));
        }
        for (name, object) in self.objects() {
            let Some(object) = object else { continue };
            let length = serde_json::to_vec(object)
                .map_err(|e| Error::Serialization(SerializationError::Json(e)))?
                .len();
            if length >= MAX_PREFERENCES_BYTES {
                return Err(field_error(
                    name,
                    format!("must be smaller than {MAX_PREFERENCES_BYTES} bytes"),
                ));
            }
        }
        Ok(())
    }

    /// The patch as the six optional fields, paired with their column names.
    const fn objects(&self) -> [(&'static str, Option<&PreferencesObject>); 5] {
        [
            ("sidebar_preferences", self.sidebar_preferences.as_ref()),
            ("mobile_preferences", self.mobile_preferences.as_ref()),
            ("view_preferences", self.view_preferences.as_ref()),
            ("search_preferences", self.search_preferences.as_ref()),
            ("tree_preferences", self.tree_preferences.as_ref()),
        ]
    }

    /// Convert into the engine document the update receives: only the keys the
    /// caller actually sent.
    fn to_fields(&self) -> Map {
        let mut fields = Map::new();
        if let Some(theme) = &self.theme {
            fields.insert("theme".to_string(), Value::from(theme.as_str()));
        }
        for (name, object) in self.objects() {
            if let Some(object) = object {
                fields.insert(
                    name.to_string(),
                    Value::from(serde_json::Value::Object(object.clone())),
                );
            }
        }
        fields
    }
}

impl UserStore {
    /// The account's Desk preferences, with every missing or invalid column
    /// reading as its default. An unknown account also reads the defaults.
    ///
    /// # Errors
    ///
    /// Storage or document-decoding errors from the engine.
    pub async fn desk_preferences(&self, id: &str) -> Result<DeskPreferences> {
        Ok(self
            .document_by_id(id)
            .await?
            .as_ref()
            .map(DeskPreferences::from_document)
            .unwrap_or_default())
    }

    /// Apply `patch` to the six preference columns and nothing else.
    ///
    /// The write goes through the document engine under the store's
    /// `System Manager` context, so column types and validation stay the
    /// engine's and roles, password and API keys are never in the update
    /// payload. A patch with no keys, or one addressed to an unknown account,
    /// is a no-op.
    ///
    /// # Errors
    ///
    /// [`ValidationError`] when the patch is out of bounds, and storage errors
    /// from the engine.
    pub async fn set_desk_preferences(&self, id: &str, patch: &DeskPreferencesPatch) -> Result<()> {
        patch.validate()?;
        if patch.is_empty() || self.document_by_id(id).await?.is_none() {
            return Ok(());
        }
        let meta = crate::doctypes::user_meta();
        let ctx = system_context(&meta);
        self.engine
            .update(&ctx, id, Value::Object(patch.to_fields()))
            .await?;
        Ok(())
    }
}

/// A preference value that must be a JSON object.
fn object_value(name: &str, value: &serde_json::Value) -> Result<PreferencesObject> {
    value
        .as_object()
        .cloned()
        .ok_or_else(|| field_error(name, "expected a JSON object"))
}

fn field_error(field: &str, message: impl Into<String>) -> Error {
    Error::Validation(ValidationError::Field {
        field: field.to_string(),
        message: message.into(),
    })
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Validation(ValidationError::Invalid(message.into()))
}

#[cfg(test)]
mod tests;

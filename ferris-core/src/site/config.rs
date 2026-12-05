//! The persisted form of a site.
//!
//! A site is Frappe's unit of deployment: one directory under `sites/` holding
//! its own database credentials, files root and plugin instances. Its
//! `site_config.json` is edited by operators and read by `ferris serve --site`
//! before any engine type exists, so the file keeps the **flat** Frappe keys
//! (`db_name`, `db_type`, `db_host`, `db_port`, `db_user`, `db_password`,
//! `db_ssl_mode`) next to the Ferris ones. The nested [`DatabaseConfig`] is
//! rebuilt on load from those keys; the tunables it also carries (pool sizes,
//! timeouts) are not part of the Frappe shape and stay at their defaults.
//!
//! Every field of the wire form is `#[serde(default)]`: a file written by
//! Frappe, by a smaller earlier build or by hand must still load, and a missing
//! key must produce the documented default instead of a parse error.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{DatabaseConfig, DatabaseType, SslMode};
use crate::{ConfigError, Error, Result, ValidationError};

use super::is_valid_site_name;

const fn default_enabled() -> bool {
    true
}

/// The Redis a new site points at, and the value written to
/// `common_site_config.json` so a deployment can override it once.
pub(super) const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";

/// The locale a site serves when it names none, and the one locale the binary
/// is guaranteed to have a catalogue for.
pub const DEFAULT_LOCALE: &str = "en";

fn default_locale() -> String {
    DEFAULT_LOCALE.to_string()
}

fn default_supported_locales() -> Vec<String> {
    // Both catalogues the binary embeds. A site with no `[i18n]` policy is
    // still useful in Spanish; the HTML falls back to English for any missing
    // key, so advertising both costs nothing.
    vec![DEFAULT_LOCALE.to_string(), "es".to_string()]
}

/// Trim, drop blanks and duplicates, and never return an empty policy.
fn normalize_locales(locales: Vec<String>) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::with_capacity(locales.len());
    for locale in locales {
        let locale = locale.trim();
        if !locale.is_empty() && !normalized.iter().any(|seen| seen == locale) {
            normalized.push(locale.to_string());
        }
    }
    if normalized.is_empty() {
        default_supported_locales()
    } else {
        normalized
    }
}

/// A site's configuration, as `sites/<site>/site_config.json` stores it.
#[derive(Debug, Clone)]
pub struct SiteConfig {
    /// Directory name under `sites/`, and the name `--site` takes.
    pub name: String,
    /// The `Host` this site answers for. Empty means "same as `name`".
    pub host_name: String,
    /// Whether the site is served. A disabled site keeps its files and data.
    pub enabled: bool,
    pub database: DatabaseConfig,
    pub redis_url: String,
    /// The files root for this site; empty means `<site>/private/files`.
    pub files_path: PathBuf,
    /// Apps installed in this site, mirroring `apps.txt`.
    pub apps: Vec<String>,
    /// Per-site overrides for an app's `[config]` defaults, keyed by app name.
    pub plugins: BTreeMap<String, serde_json::Value>,
    /// Version of each installed app, captured from the catalogue at the
    /// moment its component was copied into this site.
    ///
    /// The instance owns a real copy of the wasm, so this map is the record of
    /// what that copy is: replacing `apps/<app>/<app>.wasm` does not change it,
    /// and `install_app(..., force = true)` is the only writer.
    pub app_versions: BTreeMap<String, String>,
    /// Locale served when the client sends no usable `Accept-Language`.
    pub default_locale: String,
    /// Locales this site advertises through `GET /api/i18n`.
    pub supported_locales: Vec<String>,
    /// `allow_cors` from the effective config (site over common). `None` keeps
    /// the bench's `[server] enable_cors`; `Some(false)` disables it.
    pub allow_cors: Option<bool>,
    /// `max_file_size` in **bytes**, as Frappe stores it. The CLI maps it to
    /// the engine's `max_file_size_mb`; `None` keeps `[files]`.
    pub max_file_size: Option<u64>,
    /// Arbitrary keys from this site's `site_config.json` — the `frappe.conf`
    /// equivalent. Kept verbatim so a key this build does not know survives a
    /// read/write round trip.
    pub extra: BTreeMap<String, serde_json::Value>,
    /// The optional `extra_config` object, also preserved verbatim and applied
    /// after [`SiteConfig::extra`] when looking a key up.
    pub extra_config: BTreeMap<String, serde_json::Value>,
    /// Arbitrary keys from `common_site_config.json`, the deployment-wide
    /// defaults. They are **not** written back into `site_config.json`; the
    /// site's own keys win. [`SiteConfig::conf`] exposes the merged view.
    pub common: BTreeMap<String, serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl SiteConfig {
    /// A site with the documented defaults: Postgres on localhost, `db_name`
    /// derived from the site name, the shared Redis, no app installed.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        let now = Utc::now();
        Self {
            host_name: name.clone(),
            database: default_database(&name),
            name,
            enabled: true,
            redis_url: DEFAULT_REDIS_URL.to_string(),
            files_path: PathBuf::new(),
            apps: Vec::new(),
            plugins: BTreeMap::new(),
            app_versions: BTreeMap::new(),
            default_locale: DEFAULT_LOCALE.to_string(),
            supported_locales: default_supported_locales(),
            allow_cors: None,
            max_file_size: None,
            extra: BTreeMap::new(),
            extra_config: BTreeMap::new(),
            common: BTreeMap::new(),
            created_at: now,
            updated_at: now,
        }
    }

    /// Parse a `site_config.json`.
    ///
    /// `name_hint` is the directory name; it fills `name` when the file omits it
    /// (the common case for a file copied from another site).
    ///
    /// # Errors
    ///
    /// [`Error::Serialization`] when the JSON does not parse, and
    /// [`Error::Config`] when a flat key holds a value this build does not
    /// implement (an unknown `db_type` or `db_ssl_mode`) — reported instead of
    /// silently falling back to Postgres.
    pub fn from_json(json: &str, name_hint: &str) -> Result<Self> {
        Self::from_json_with_common(json, None, name_hint)
    }

    /// Parse a site file merged under `common_site_config.json`.
    ///
    /// The merge follows Frappe's precedence inside the files themselves:
    /// `site_config.json` > `common_site_config.json` > the documented
    /// default. Environment variables are applied later by the CLI (and win
    /// over both). A missing or blank common file is not an error.
    ///
    /// Unknown keys are preserved: the site's own keys live in
    /// [`SiteConfig::extra`]/[`SiteConfig::extra_config`], the common ones in
    /// [`SiteConfig::common`]. Only the site's keys are written back by
    /// [`SiteConfig::to_json`], so loading a site never copies the deployment
    /// defaults into its own file.
    ///
    /// # Errors
    ///
    /// Same as [`SiteConfig::from_json`], plus a malformed common file.
    pub fn from_json_with_common(
        json: &str,
        common_json: Option<&str>,
        name_hint: &str,
    ) -> Result<Self> {
        let site_raw: serde_json::Map<String, serde_json::Value> = serde_json::from_str(json)?;
        let site_file: SiteFile =
            serde_json::from_value(serde_json::Value::Object(site_raw.clone()))?;

        let mut common_file = None;
        let mut effective = site_file.clone();
        if let Some(common_json) = common_json
            && !common_json.trim().is_empty()
        {
            let common_raw: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(common_json)?;
            let parsed: SiteFile =
                serde_json::from_value(serde_json::Value::Object(common_raw.clone()))?;
            let mut merged = common_raw;
            merged.extend(site_raw);
            effective = serde_json::from_value(serde_json::Value::Object(merged))?;
            common_file = Some(parsed);
        }

        // `name` is the directory identity, never a deployment-wide default.
        let name = if site_file.name.trim().is_empty() {
            name_hint.to_string()
        } else {
            site_file.name
        };
        if !is_valid_site_name(&name) {
            return Err(Error::Validation(ValidationError::Invalid(format!(
                "invalid site name `{name}`: use letters, digits, `.`, `-` or `_`"
            ))));
        }
        let r#type = parse_db_type(&effective.db_type)?;
        let db_name = if effective.db_name.trim().is_empty() {
            database_name(&name)
        } else {
            effective.db_name
        };
        // SQLite is a single-writer database, but WAL lets readers and the
        // writer work in parallel, so a small pool is both safe and useful.
        // Eight connections matches the concurrency the rest of the stack
        // assumes; `min_connections` stays at zero because an idle SQLite
        // handle buys nothing and a generated site should not hold file
        // descriptors it is not using.
        let (max_connections, min_connections) = match r#type {
            DatabaseType::SQLite => (8, 0),
            DatabaseType::Postgres | DatabaseType::MySQL => (10, 2),
        };
        let database = DatabaseConfig {
            r#type,
            host: non_empty(effective.db_host, "127.0.0.1"),
            port: if effective.db_port == 0 {
                default_port(r#type)
            } else {
                effective.db_port
            },
            name: db_name.clone(),
            user: non_empty(effective.db_user, &db_name),
            password: effective.db_password,
            max_connections,
            min_connections,
            connect_timeout_secs: 10,
            idle_timeout_secs: 300,
            max_lifetime_secs: 1800,
            slow_query_ms: 500,
            ssl_mode: parse_ssl_mode(&effective.db_ssl_mode)?,
            schema: None,
        };
        let mut common = common_file
            .as_ref()
            .map(|file| file.extra.clone())
            .unwrap_or_default();
        if let Some(file) = &common_file {
            common.extend(file.extra_config.clone());
        }
        Ok(Self {
            host_name: if effective.host_name.trim().is_empty() {
                name.clone()
            } else {
                effective.host_name
            },
            name,
            enabled: effective.enabled,
            database,
            redis_url: non_empty(effective.redis_url, DEFAULT_REDIS_URL),
            files_path: PathBuf::from(effective.files_path),
            apps: effective.apps,
            plugins: effective.plugins,
            app_versions: effective.app_versions,
            default_locale: non_empty(effective.default_locale, DEFAULT_LOCALE),
            supported_locales: normalize_locales(effective.supported_locales),
            allow_cors: effective.allow_cors,
            max_file_size: effective.max_file_size,
            extra: site_file.extra,
            extra_config: site_file.extra_config,
            common,
            created_at: effective.created_at.unwrap_or_else(Utc::now),
            updated_at: effective.updated_at.unwrap_or_else(Utc::now),
        })
    }

    /// A value from the arbitrary (`frappe.conf`) layer: the site's own
    /// `extra_config` wins over its top-level unknown keys, and both win over
    /// the common file.
    #[must_use]
    pub fn conf(&self, key: &str) -> Option<&serde_json::Value> {
        self.extra_config
            .get(key)
            .or_else(|| self.extra.get(key))
            .or_else(|| self.common.get(key))
    }

    /// The effective arbitrary keys, site over common, sorted by name.
    #[must_use]
    pub fn conf_values(&self) -> BTreeMap<String, serde_json::Value> {
        let mut values = self.common.clone();
        values.extend(self.extra_config.clone());
        values.extend(self.extra.clone());
        values
    }

    /// Render the JSON written to `site_config.json`.
    ///
    /// # Errors
    ///
    /// [`Error::Serialization`] only when a `plugins` override cannot be
    /// encoded (it is already JSON, so this is a defect, not user input).
    pub fn to_json(&self) -> Result<String> {
        let file = SiteFile {
            name: self.name.clone(),
            host_name: self.host_name.clone(),
            enabled: self.enabled,
            redis_url: self.redis_url.clone(),
            files_path: self.files_path.to_string_lossy().into_owned(),
            apps: self.apps.clone(),
            plugins: self.plugins.clone(),
            app_versions: self.app_versions.clone(),
            default_locale: self.default_locale.clone(),
            supported_locales: self.supported_locales.clone(),
            allow_cors: self.allow_cors,
            max_file_size: self.max_file_size,
            extra_config: self.extra_config.clone(),
            extra: self.extra.clone(),
            created_at: Some(self.created_at),
            updated_at: Some(self.updated_at),
            db_name: self.database.name.clone(),
            db_type: db_type_str(self.database.r#type).to_string(),
            db_host: self.database.host.clone(),
            db_port: self.database.port,
            db_user: self.database.user.clone(),
            db_password: self.database.password.clone(),
            db_ssl_mode: ssl_mode_str(self.database.ssl_mode).to_string(),
        };
        Ok(serde_json::to_string_pretty(&file)?)
    }
}

/// The on-disk shape: Ferris keys plus Frappe's flat database keys.
///
/// `extra` is a `flatten` map on purpose: a key this build does not know is
/// kept and written back instead of being silently discarded.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SiteFile {
    // `name` is kept so a file can move with its directory; the directory name
    // is authoritative and fills it when the key is absent.
    #[serde(default)]
    name: String,
    #[serde(default)]
    host_name: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default)]
    redis_url: String,
    #[serde(default)]
    files_path: String,
    #[serde(default)]
    apps: Vec<String>,
    #[serde(default)]
    plugins: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    app_versions: BTreeMap<String, String>,
    #[serde(default = "default_locale")]
    default_locale: String,
    #[serde(default = "default_supported_locales")]
    supported_locales: Vec<String>,
    // Engine-mapped Frappe keys. `None` keeps the bench value; the CLI maps
    // both onto its own config. Keys without an engine equivalent stay in
    // `extra` and are documented as not mapped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow_cors: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_file_size: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    extra_config: BTreeMap<String, serde_json::Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    updated_at: Option<DateTime<Utc>>,
    // Frappe-compatible flat database keys.
    #[serde(default)]
    db_name: String,
    #[serde(default)]
    db_type: String,
    #[serde(default)]
    db_host: String,
    #[serde(default)]
    db_port: u16,
    #[serde(default)]
    db_user: String,
    #[serde(default)]
    db_password: String,
    #[serde(default)]
    db_ssl_mode: String,
}

/// The arbitrary keys of a JSON object (used for `common_site_config.json`,
/// whose `default_site`/`serve_default_site` are read by [`SiteManager`]).
///
/// [`SiteManager`]: super::SiteManager
pub(super) fn extra_values(json: &str) -> Result<BTreeMap<String, serde_json::Value>> {
    let file: SiteFile = serde_json::from_str(json)?;
    let mut values = file.extra;
    values.extend(file.extra_config);
    Ok(values)
}

fn non_empty(value: String, fallback: &str) -> String {
    if value.trim().is_empty() {
        fallback.to_string()
    } else {
        value
    }
}

/// The database and user a new site gets: the site name with the characters a
/// SQL identifier refuses replaced.
fn database_name(site: &str) -> String {
    site.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

const fn default_port(r#type: DatabaseType) -> u16 {
    match r#type {
        DatabaseType::Postgres => 5432,
        DatabaseType::MySQL => 3306,
        DatabaseType::SQLite => 0,
    }
}

fn default_database(site: &str) -> DatabaseConfig {
    let name = database_name(site);
    DatabaseConfig {
        r#type: DatabaseType::Postgres,
        host: "127.0.0.1".to_string(),
        port: 5432,
        name: name.clone(),
        user: name,
        password: String::new(),
        max_connections: 10,
        min_connections: 2,
        connect_timeout_secs: 10,
        idle_timeout_secs: 300,
        max_lifetime_secs: 1800,
        slow_query_ms: 500,
        ssl_mode: SslMode::Prefer,
        schema: None,
    }
}

const fn db_type_str(r#type: DatabaseType) -> &'static str {
    match r#type {
        DatabaseType::Postgres => "postgres",
        DatabaseType::MySQL => "mysql",
        DatabaseType::SQLite => "sqlite",
    }
}

/// Parse `db_type`, accepting Frappe's spellings (`mariadb`) next to ours.
///
/// An empty value is a file written by this framework before the key existed,
/// so it defaults to Postgres; anything else unknown is refused.
fn parse_db_type(raw: &str) -> Result<DatabaseType> {
    let value = raw.trim().to_ascii_lowercase();
    match value.as_str() {
        "" | "postgres" | "postgresql" => Ok(DatabaseType::Postgres),
        "mysql" | "mariadb" => Ok(DatabaseType::MySQL),
        "sqlite" | "sqlite3" => Ok(DatabaseType::SQLite),
        other => Err(Error::Config(ConfigError::Invalid {
            key: "db_type".to_string(),
            msg: format!("unknown database type `{other}`"),
        })),
    }
}

const fn ssl_mode_str(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "disable",
        SslMode::Allow => "allow",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
        SslMode::VerifyCa => "verify-ca",
        SslMode::VerifyFull => "verify-full",
    }
}

fn parse_ssl_mode(raw: &str) -> Result<SslMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "prefer" => Ok(SslMode::Prefer),
        "disable" => Ok(SslMode::Disable),
        "allow" => Ok(SslMode::Allow),
        "require" => Ok(SslMode::Require),
        "verify-ca" => Ok(SslMode::VerifyCa),
        "verify-full" => Ok(SslMode::VerifyFull),
        other => Err(Error::Config(ConfigError::Invalid {
            key: "db_ssl_mode".to_string(),
            msg: format!("unknown ssl mode `{other}`"),
        })),
    }
}

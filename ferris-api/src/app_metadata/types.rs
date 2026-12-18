//! Data types for the on-disk app metadata bundle.
//!
//! One [`MetadataBundle`] is the parsed form of a plugin world
//! (`plugins/<app>/`): its `doctypes/`, `fixtures/` (including `Workflow`
//! DocType rows), `hooks.json`, `reports/`, `print_formats/`, `server_scripts/`,
//! `client_scripts/` and `actions/` trees. The bundle keeps the source path of
//! every entry so an error can name the file the operator has to fix.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use ferris_core::Value;
use ferris_schema::DoctypeMeta;
use serde::{Deserialize, Serialize};

/// The metadata directory of a `DocType` declaration.
pub const DOCTYPES_DIR: &str = "doctypes";
/// The metadata directory of reference rows.
pub const FIXTURES_DIR: &str = "fixtures";
/// The app hook file, at the root of the world.
pub const HOOKS_FILE: &str = "hooks.json";
/// The metadata directory of `Report` rows.
pub const REPORTS_DIR: &str = "reports";
/// The metadata directory of `Print Format` rows.
pub const PRINT_FORMATS_DIR: &str = "print_formats";
/// The metadata directory of `Server Script` rows.
pub const SERVER_SCRIPTS_DIR: &str = "server_scripts";
/// The metadata directory of `Client Script` rows.
pub const CLIENT_SCRIPTS_DIR: &str = "client_scripts";
/// The metadata directory of managed `DocType Action` rows.
pub const ACTIONS_DIR: &str = "actions";

/// The framework `DocType` a `reports/*.json` file writes.
pub const REPORT_DOCTYPE: &str = "Report";
/// The framework `DocType` a `print_formats/*.json` file writes.
pub const PRINT_FORMAT_DOCTYPE: &str = "Print Format";
/// The framework `DocType` a `server_scripts/*.json` file writes.
pub const SERVER_SCRIPT_DOCTYPE: &str = "Server Script";
/// The framework `DocType` a `client_scripts/*.json` file writes.
pub const CLIENT_SCRIPT_DOCTYPE: &str = "Client Script";
/// The framework `DocType` an `actions/*.json` file writes.
pub const ACTION_DOCTYPE: &str = "DocType Action";

/// Document fields a fixture may name but the engine owns.
///
/// They are removed before a write: `owner`, `creation`, `modified`,
/// `modified_by` and `docstatus` describe the stored row, not the declaration,
/// and the engine refuses a body that tries to move them.
pub const SYSTEM_FIELDS: [&str; 5] = ["owner", "creation", "modified", "modified_by", "docstatus"];

/// One parsed `doctypes/*.json` file.
#[derive(Debug, Clone)]
pub struct DoctypeFile {
    /// The file the declaration came from.
    pub path: PathBuf,
    /// The declaration, with the same JSON shape `DoctypeMeta` accepts.
    pub meta: DoctypeMeta,
}

/// How a fixture file writes the rows it declares.
///
/// `create` is the default and the safe one: a row that already exists is left
/// untouched, so a re-applied bundle never overwrites live data. `upsert` is
/// the explicit opt-in for reference data that must follow the file (currencies,
/// units, statuses); it rewrites an existing row when the declaration differs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FixtureMode {
    /// Insert a missing row; leave an existing one alone.
    #[default]
    Create,
    /// Insert a missing row; update an existing one when the file differs.
    Upsert,
}

impl fmt::Display for FixtureMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Create => "create",
            Self::Upsert => "upsert",
        })
    }
}

/// One fixture row from `fixtures/*.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct FixtureRecord {
    /// The file the row came from.
    pub path: PathBuf,
    /// The `DocType` the row belongs to.
    pub doctype: String,
    /// The row name used for the upsert.
    pub name: String,
    /// What to do when the row already exists.
    pub mode: FixtureMode,
    /// The document body, without the wrapper `doctype` or system fields.
    pub value: Value,
}

/// One row of a framework metadata `DocType` (`Report`, `Print Format`, …).
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataRecord {
    /// The file the row came from.
    pub path: PathBuf,
    /// The target `DocType`, resolved from the directory.
    pub doctype: String,
    /// The row name used for the upsert.
    pub name: String,
    /// The document body, without system fields.
    pub value: Value,
}

/// Doc event handlers: `DocType -> event -> handlers`.
///
/// The event key is the `snake_case` spelling of a
/// [`ferris_core::hooks::HookPoint`]; [`super::parse_hook_point`] resolves it.
pub type DocEvents = BTreeMap<String, BTreeMap<String, Vec<String>>>;

/// Scheduler handlers: cadence or cron expression -> jobs.
pub type SchedulerHooks = BTreeMap<String, Vec<String>>;

/// Field-derivation handlers: `DocType -> published methods`.
///
/// A patch method receives the in-flight document and returns a JSON object of
/// `{field: value}` pairs. The host applies the pairs to the document before
/// validation, so the generic form and `/api/resource` see the same derived
/// values. Only published methods are accepted: a `server_script:` handler
/// cannot derive fields in place, because the script row wires itself at its
/// own lifecycle point.
pub type PatchHooks = BTreeMap<String, Vec<String>>;

/// The contents of `hooks.json`.
///
/// Parsed and validated by this crate; registering the handlers in the runtime
/// [`ferris_core::hooks::HookRegistry`] and the scheduler is the host's job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HooksFile {
    /// Document lifecycle handlers, keyed by `DocType` then event.
    pub doc_events: DocEvents,
    /// Scheduler declarations, keyed by cadence or cron expression.
    pub scheduler: SchedulerHooks,
    /// Field-derivation handlers, keyed by `DocType` then published method.
    pub patch: PatchHooks,
}

/// Everything a plugin world declares in files.
#[derive(Debug, Clone, Default)]
pub struct MetadataBundle {
    /// The owning app, derived from the world directory's final component.
    pub app: String,
    /// The world directory the bundle was read from.
    pub root: PathBuf,
    /// Parsed `doctypes/*.json` declarations, in file-name order.
    pub doctypes: Vec<DoctypeFile>,
    /// Parsed `fixtures/*.json` rows, in file-name order.
    pub fixtures: Vec<FixtureRecord>,
    /// Parsed `hooks.json`, when the file exists.
    pub hooks: Option<HooksFile>,
    /// Parsed `reports/*.json` rows.
    pub reports: Vec<MetadataRecord>,
    /// Parsed `print_formats/*.json` rows.
    pub print_formats: Vec<MetadataRecord>,
    /// Parsed `server_scripts/*.json` rows.
    pub server_scripts: Vec<MetadataRecord>,
    /// Parsed `client_scripts/*.json` rows.
    pub client_scripts: Vec<MetadataRecord>,
    /// Parsed `actions/*.json` rows.
    pub actions: Vec<MetadataRecord>,
}

impl MetadataBundle {
    /// An empty bundle for `app`, rooted at `root`.
    #[must_use]
    pub fn new(app: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        Self {
            app: app.into(),
            root: root.into(),
            ..Self::default()
        }
    }

    /// The path of the bundle's `hooks.json`.
    #[must_use]
    pub fn hooks_path(&self) -> PathBuf {
        self.root.join(HOOKS_FILE)
    }
}

/// The error classes [`MetadataError`] distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataErrorKind {
    /// A filesystem operation failed.
    Io,
    /// The file is not valid JSON.
    InvalidJson,
    /// The JSON is valid but not the shape the contract declares.
    InvalidFormat,
    /// A required field is missing.
    MissingField,
    /// A `DocType`, fixture or row has no `name`.
    MissingName,
    /// The same name is declared more than once in the bundle.
    Duplicate,
    /// The name belongs to the framework.
    ReservedDoctype,
    /// Another app already owns the name.
    ForeignDoctype,
    /// A fixture or hook names a `DocType` that does not exist.
    UnknownDoctype,
    /// `hooks.json` has the wrong shape or an unknown event/cadence.
    InvalidHook,
    /// A handler is neither `app.module.function` nor `server_script:<name>`.
    InvalidHandler,
    /// The schema registry rejected the declaration.
    Schema,
    /// A database write failed.
    Storage,
}

impl MetadataErrorKind {
    /// A short lowercase label for diagnostics.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Io => "io",
            Self::InvalidJson => "invalid json",
            Self::InvalidFormat => "invalid format",
            Self::MissingField => "missing field",
            Self::MissingName => "missing name",
            Self::Duplicate => "duplicate",
            Self::ReservedDoctype => "reserved doctype",
            Self::ForeignDoctype => "foreign doctype",
            Self::UnknownDoctype => "unknown doctype",
            Self::InvalidHook => "invalid hook",
            Self::InvalidHandler => "invalid handler",
            Self::Schema => "schema",
            Self::Storage => "storage",
        }
    }
}

/// One problem in the bundle, tied to the file that carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataError {
    /// The file (or directory) the problem belongs to.
    pub path: PathBuf,
    /// The error class.
    pub kind: MetadataErrorKind,
    /// A human-readable explanation, including the offending value.
    pub message: String,
}

impl MetadataError {
    /// Build an error for `path`.
    #[must_use]
    pub fn new(
        path: impl Into<PathBuf>,
        kind: MetadataErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for MetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): {}",
            self.path.display(),
            self.kind.label(),
            self.message
        )
    }
}

impl std::error::Error for MetadataError {}

/// How many rows of one kind [`super::apply`] created, updated or left alone.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyCounters {
    /// Rows that did not exist and were written.
    pub created: usize,
    /// Rows that existed and were rewritten because the file changed.
    pub updated: usize,
    /// Rows that already matched the declaration.
    pub skipped: usize,
    /// Managed rows that were removed because the file no longer declares them.
    pub deleted: usize,
}

impl ApplyCounters {
    /// Every row the step visited, including the ones it removed.
    #[must_use]
    pub const fn total(self) -> usize {
        self.created + self.updated + self.skipped + self.deleted
    }
}

/// What [`super::apply`] did for one app.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyReport {
    /// The app the bundle belongs to.
    pub app: String,
    /// `doctypes/*.json` results.
    pub doctypes: ApplyCounters,
    /// `fixtures/*.json` results.
    pub fixtures: ApplyCounters,
    /// `reports/*.json` results.
    pub reports: ApplyCounters,
    /// `print_formats/*.json` results.
    pub print_formats: ApplyCounters,
    /// `server_scripts/*.json` results.
    pub server_scripts: ApplyCounters,
    /// `client_scripts/*.json` results.
    pub client_scripts: ApplyCounters,
    /// `actions/*.json` results, including the managed rows it reconciled away.
    pub actions: ApplyCounters,
}

impl ApplyReport {
    /// An empty report for `app`.
    #[must_use]
    pub fn new(app: impl Into<String>) -> Self {
        Self {
            app: app.into(),
            ..Self::default()
        }
    }
}

/// The file name of `path`, or the whole path when it has none.
#[must_use]
pub fn file_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

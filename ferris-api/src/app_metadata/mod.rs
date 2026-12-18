//! App metadata declared in files.
//!
//! A plugin's durable metadata lives in its world, `plugins/<app>/`, not in its
//! WASM descriptor: `doctypes/`, `fixtures/` (including `Workflow` DocType
//! rows), `hooks.json`, `reports/`, `print_formats/`, `server_scripts/`,
//! `client_scripts/` and `actions/`. This module is the Core half of that
//! contract:
//!
//! * [`load`] parses the tree into a [`MetadataBundle`];
//! * [`validate`] checks the whole bundle against the contract and the live
//!   schema registry, returning **every** problem with the file that carries
//!   it;
//! * [`apply`] registers the `DocType`s, creates their tables and writes
//!   fixtures (including `Workflow` DocType rows) and framework metadata rows,
//!   in the fixed order
//!   the contract requires. Fixtures default to `create` and only touch
//!   existing rows when the file opts into `upsert`.
//!
//! The files are the source of truth and re-applying is idempotent. Removing a
//! file never deletes a `DocType`; `actions/*.json` is the one metadata tree the
//! pass reconciles, because those rows are managed by the app (`managed = true`)
//! and the file decides which ones exist. Operator rows (`app = ""`) are never
//! touched. `hooks.json` is parsed and validated here, but registering its
//! handlers in [`ferris_core::hooks::HookRegistry`] and the scheduler belongs to
//! the host, which is the only layer that owns those runtime registries. That
//! layer also resolves whether an `app.module.function` handler is published and
//! whether a `server_script:<name>` row exists: this bundle can check the shape,
//! not the runtime catalogue. The same split applies to the `patch` table: this
//! crate validates that each entry names a published-method shape and a known
//! `DocType`, while the host installs it at the pre-validation point and
//! applies the object the method returns.
//!
//! `customizations/` (Custom Field / Property Setter) and `locales/*.toml` are
//! outside this bundle: `ferris migrate` already applies the former and boot
//! merges the latter.

mod apply;
mod load;
mod types;
mod validate;

#[cfg(test)]
mod tests;

pub use apply::apply;
pub use load::load;
pub use types::{
    ACTION_DOCTYPE, ACTIONS_DIR, ApplyCounters, ApplyReport, CLIENT_SCRIPT_DOCTYPE,
    CLIENT_SCRIPTS_DIR, DOCTYPES_DIR, DocEvents, DoctypeFile, FIXTURES_DIR, FixtureMode,
    FixtureRecord, HOOKS_FILE, HooksFile, MetadataBundle, MetadataError, MetadataErrorKind,
    MetadataRecord, PRINT_FORMAT_DOCTYPE, PRINT_FORMATS_DIR, PatchHooks, REPORT_DOCTYPE,
    REPORTS_DIR, SERVER_SCRIPT_DOCTYPE, SERVER_SCRIPTS_DIR, SchedulerHooks,
};
pub use validate::{parse_hook_point, validate};

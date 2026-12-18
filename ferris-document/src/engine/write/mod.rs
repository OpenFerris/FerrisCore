//! Write paths of the [`DocumentEngine`].
//!
//! One concern per file: naming, insert, update, delete, `apply`, `docstatus`
//! and the workflow gate. The module is a folder precisely so a change to one
//! path cannot push a single 900-line file past the size limit the repository
//! enforces (`AGENTS.md` §4); `mod.rs` only declares and re-exports.
//!
//! Cross-file helpers are `pub(super)` and reach each other through `super::`
//! (or `use super::naming::mint_name`), never by duplicating a rule.

mod amend;
mod apply;
mod delete;
mod docstatus;
mod fetch;
mod idempotency;
mod insert;
mod naming;
mod rename;
mod update;
mod workflow;
mod workflow_action;

// `mint_name` and `enforce_workflow` are free functions used by another file in
// this folder; re-export them at the folder root so `use super::naming::mint_name`
// stays a single, greppable import.
pub(in crate::engine) use idempotency::APP_COMMAND_TABLE;
pub(in crate::engine) use idempotency::ensure_app_command_table;
pub use idempotency::{
    AppCommandScope, DEFAULT_APP_COMMAND_TTL_SECONDS, purge_expired_app_commands,
};
pub(super) use naming::mint_name;
pub(super) use workflow::enforce_workflow;

use super::EngineContext;
use ferris_core::{DocumentError, Error, Result, Value};

/// Reject a stale optimistic-concurrency precondition.
///
/// `document` must be the row as **stored**: the caller reads it inside the
/// transaction that is about to write, so the comparison is against the value
/// the write would replace. `expected_version` is the canonical `modified` the
/// client loaded; `None` means the caller opted out.
pub(super) fn check_expected_version(
    ctx: &EngineContext<'_>,
    doctype: &str,
    name: &str,
    document: &Value,
) -> Result<()> {
    let Some(expected) = ctx.expected_version.as_deref() else {
        return Ok(());
    };
    let current = document
        .get("modified")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if expected == current {
        return Ok(());
    }
    Err(Error::Document(DocumentError::VersionConflict {
        doctype: doctype.to_string(),
        name: name.to_string(),
        expected: expected.to_string(),
        current: current.to_string(),
    }))
}

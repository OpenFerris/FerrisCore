//! DocTypes declared by `ferris-auth` (the Users section).
//!
//! These are the identity, access-control and audit DocTypes the Users
//! workspace links to. The registry lives in
//! `ferris-schema`; this module only declares the metas and registers them
//! (§14.1).
//!
//! Decision recorded in the plan (§16.2, D3 "completo", 2026-10-10): `User` and
//! `Role` are declared here as metadata DocTypes. The document engine is the
//! source of truth for them: `UserStore`, `DocPermStore` and `ApiKeyManager`
//! all read and write through it (`store_support.rs`), so the
//! declarations are the live storage, not a target shape.
//!
//! `User.roles` (a JSON array) is the **single source of truth** for
//! authorization: it is what the login path and the permission engine read and
//! what `UserStore` writes. The `Has Role` child table is **not** a grant and
//! does not duplicate it: it is the typed target of `Workspace.roles`, the list
//! of roles a stored workspace page admits. `workspace_store::visible_to`
//! intersects that list with the viewer's `User.roles`; a page with
//! an empty list is public/standard, and the table never adds a role to an
//! account. The rest of the section has no live equivalent and is pure
//! navigation metadata.
//!
//! `Role Profile` and `Module Profile` are deliberately **not** declared. A
//! profile would duplicate `User.roles` and `User.allow_modules`, and nothing
//! expanded it at login or save; carrying a DocType no code reads is dead
//! surface. The live fields are the two on `User`.
//!
//! The audit DocTypes are declared here but written by the host: `Activity Log`
//! and `Access Log` rows come from `ferris-server`'s observability sink
//! (`record_activity` / `write_audit`), and `Audit Event` from its global
//! document-write observer, never from this crate. `Access Log` and `Audit
//! Event` are therefore live and stay in the Users workspace; removing one
//! would break a writer that lives outside `ferris-auth`.
//!
//! Field sets are deliberately Frappe-shaped but trimmed to what a declaration
//! needs; a DocType grows fields when something reads them, not before.
//!
//! One file per DocType keeps each declaration reviewable on its own; the
//! registration order lives in [`metas`].
#![allow(clippy::doc_markdown)]

mod access_log;
mod activity_log;
mod api_key;
mod audit_event;
mod common;
mod docperm;
mod has_role;
mod metas;
mod role;
mod user;
mod user_group;
mod user_invitation;
mod user_permission;
mod user_type;

#[cfg(test)]
mod tests;

pub use access_log::access_log_meta;
pub use activity_log::activity_log_meta;
pub use api_key::api_key_meta;
pub use audit_event::audit_event_meta;
pub use common::MODULE;
pub use docperm::docperm_meta;
pub use has_role::has_role_meta;
pub use metas::{doctype_metas, register_doctypes};
pub use role::role_meta;
pub use user::user_meta;
pub use user_group::user_group_meta;
pub use user_invitation::user_invitation_meta;
pub use user_permission::user_permission_meta;
pub use user_type::user_type_meta;

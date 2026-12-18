//! The `Has Role` child table.

use ferris_schema::{DoctypeMeta, FieldMeta};

use super::common::MODULE;

/// The `Has Role` child table: one role in a parent document's role list.
///
/// Frappe declares this under `core/doctype/has_role` (`istable: 1`), but the
/// identity surface is owned here, so it is declared with the Users DocTypes.
///
/// **Not** a grant and not a second copy of `User.roles`. `User.roles` (a JSON
/// array) is the single source of truth for what a user holds; this table is
/// the target of `Workspace.roles`, the list of roles a stored workspace page
/// admits. `ferris_api::workspace_store::visible_to` intersects the two, so a
/// page with a non-empty list is visible only to a holder of one of its roles.
/// An empty list means public/standard, and no row here ever adds a role to an
/// account. A child table carries no permissions of its own.
#[must_use]
pub fn has_role_meta() -> DoctypeMeta {
    DoctypeMeta::new("Has Role", MODULE)
        .description("One role grant, embedded in a parent document.")
        .child_table()
        .field(FieldMeta::link("role", "Role").label("Role").in_list_view())
}

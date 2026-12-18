//! The `Workspace` DocType and its child tables (Desk section **Build**).

use crate::builders::RolePermission;
use crate::registry::{DoctypeMeta, FieldMeta};

use super::consts::BUILD_MODULE;

/// Full read/write/print/export/share/report for a desk role.
///
/// `Workspace` grants the same rights to both desk roles in Frappe, so this is
/// the shared rule for `Workspace Manager` and `Desk User`.
#[must_use]
fn workspace_role(role: &str) -> RolePermission {
    RolePermission::new(role)
        .read()
        .write()
        .create()
        .delete()
        .print()
        .email()
        .export()
        .share()
        .report()
}

/// The `Workspace` DocType — a Desk workspace definition.
///
/// This is the faithful projection of Frappe's `desk/doctype/workspace`
/// (`workspace.json`): the same fields, the same six child tables and the same
/// two desk-role permissions. The compiled `ferris_core::workspaces` registry
/// stays the in-code seed (see `ferris-api::workspace_store`), and a `Workspace`
/// document is the persisted, inspectable form of one declared workspace.
///
/// Two deliberate deviations from Frappe:
///
/// * the layout-only breaks (`Tab Break`/`Section Break`/`Column Break`) are
///   omitted, as in every other ferris declaration — a declaration describes
///   data, not form grouping;
/// * the document is named after the ferris workspace id (`data`, `build`, …)
///   rather than `autoname: field:label`, because the id is the stable key the
///   registry, the grid and every saved arrangement already use.
#[must_use]
pub fn workspace_meta() -> DoctypeMeta {
    DoctypeMeta::new("Workspace", BUILD_MODULE)
        .description("A Desk workspace: its sidebar links and the native dashboard it opens.")
        .title_field("label")
        .sort("modified", "desc")
        .allow_rename()
        .track_changes()
        .allow_delete()
        .fields(workspace_fields())
        .fields(workspace_child_fields())
        .permissions([
            workspace_role("Workspace Manager"),
            workspace_role("Desk User"),
        ])
}

/// The scalar fields of `Workspace`.
///
/// Only the layout-only breaks are missing; see [`workspace_meta`].
fn workspace_fields() -> Vec<FieldMeta> {
    vec![
        FieldMeta::tab_break("tab_workspace").label("Workspace"),
        FieldMeta::section_break("section_identity").label("Identity"),
        // Identity and destination.
        FieldMeta::data("label")
            .label("Name")
            .required()
            .unique()
            .in_list_view(),
        // `Icon` used to be the fieldtype here: a name no producer of the
        // framework emits and that is not in Frappe's list either, so with the allowlist enforced it would now be rejected at
        // registration. The value is a plain icon name, hence `Data`.
        FieldMeta::data("icon").label("Icon"),
        FieldMeta::data("title").label("Title").in_list_view(),
        FieldMeta::int("sequence_id").label("Sequence Id"),
        FieldMeta::data("for_user").label("For User"),
        FieldMeta::link("parent_page", "Workspace").label("Parent Page"),
        FieldMeta::link("module", "Module Def")
            .label("Module")
            .required()
            .in_list_view()
            .in_standard_filter()
            .description(
                "The module this workspace belongs to. Decides which module's dock \
                 entry and sidebar it appears under.",
            ),
        // Native dashboard rendered by this workspace (optional id, not a Link).
        FieldMeta::data("dashboard").label("Dashboard"),
        // Grid folder this workspace icon lands in (a `Folder` row name).
        FieldMeta::data("folder").label("Folder"),
        // Owning app when seeded from a fixture; empty for built-in/operator rows.
        FieldMeta::data("app").label("App").hidden(),
        // Workspace vs. a plain link tile.
        FieldMeta::tab_break("tab_content").label("Content"),
        FieldMeta::section_break("section_links").label("Links"),
        FieldMeta::select("type", "Workspace\nLink\nURL")
            .label("Type")
            .default_value("Workspace")
            .required(),
        FieldMeta::select("link_type", "DocType\nPage\nReport").label("Link Type"),
        FieldMeta::dynamic_link("link_to", "link_type").label("Link To"),
        FieldMeta::data("external_link")
            .label("External Link")
            .options("URL"),
        FieldMeta::check("standard").label("Standard").default_value("0"),
        FieldMeta::select(
            "indicator_color",
            "green\ncyan\nblue\norange\nyellow\ngray\ngrey\nred\npink\ndarkgrey\npurple\nlight-blue",
        )
        .label("Indicator Color"),
        FieldMeta::link("restrict_to_domain", "Domain").label("Restrict to Domain"),
        FieldMeta::check("hide_custom")
            .label("Hide Custom DocTypes and Reports")
            .default_value("0")
            .description(
                "Checking this will hide custom doctypes and reports cards in the \
                 Links section",
            ),
        FieldMeta::check("public")
            .label("Public")
            .default_value("0")
            .read_only()
            .in_list_view()
            .in_standard_filter(),
        FieldMeta::check("is_hidden")
            .label("Is Hidden")
            .default_value("0"),
        FieldMeta::new("content", "Long Text")
            .label("Content")
            .hidden()
            .default_value("[]"),
        FieldMeta::link("module_onboarding", "Module Onboarding").label("Module Onboarding"),
    ]
}

/// The child tables of `Workspace`: its six Frappe tables plus the `roles`
/// (`Has Role`) list.
fn workspace_child_fields() -> Vec<FieldMeta> {
    vec![
        FieldMeta::tab_break("tab_items").label("Items"),
        FieldMeta::section_break("section_items").label("Workspace Items"),
        FieldMeta::table("links", "Workspace Link").label("Links"),
        FieldMeta::tab_break("tab_default_link").label("Default Link"),
        FieldMeta::section_break("section_default_links").label("Default Links"),
        FieldMeta::table("default_links", "Workspace Default Link").label("Default Links"),
        FieldMeta::tab_break("tab_permissions").label("Permissions"),
        FieldMeta::section_break("section_roles").label("Roles"),
        FieldMeta::table("roles", "Has Role").label("Roles"),
    ]
}

/// The `Workspace Link` child table: one link card in a workspace sidebar.
///
/// Frappe's `desk/doctype/workspace_link`. A `type` of `Card Break` starts a new
/// link card; the `Link` rows that follow belong to it.
#[must_use]
pub fn workspace_link_meta() -> DoctypeMeta {
    DoctypeMeta::new("Workspace Link", BUILD_MODULE)
        .description("One link or card break in a workspace.")
        .child_table()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::select("type", "Link\nCard Break")
                .label("Type")
                .default_value("Link")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::data("label")
                .label("Label")
                .required()
                .in_list_view(),
        )
        .field(FieldMeta::data("icon").label("Icon"))
        .field(FieldMeta::html("description").label("Description"))
        .field(
            FieldMeta::check("hidden")
                .label("Hidden")
                .default_value("0"),
        )
        .field(
            FieldMeta::select("link_type", "DocType\nPage\nReport\nURL")
                .label("Link Type")
                .in_list_view(),
        )
        .field(
            FieldMeta::dynamic_link("link_to", "link_type")
                .label("Link To")
                .in_list_view(),
        )
        .field(FieldMeta::data("url").label("URL").options("URL"))
        .field(FieldMeta::code("filters").label("Filters").options("JSON"))
        .field(FieldMeta::link("doctype_layout", "DocType Layout").label("DocType Layout"))
        .field(FieldMeta::data("dependencies").label("Dependencies"))
        .field(FieldMeta::link("only_for", "Country").label("Only for"))
        .field(
            FieldMeta::table_multi_select("roles", "Role")
                .label("Roles")
                .description(
                    "Only show this link to users holding one of these roles. \
                     Leave it empty to show it to everyone.",
                ),
        )
        .field(
            FieldMeta::check("onboard")
                .label("Onboard")
                .default_value("0"),
        )
        .field(
            FieldMeta::check("is_query_report")
                .label("Is Query Report")
                .default_value("0"),
        )
        .field(FieldMeta::int("link_count").label("Link Count").hidden())
        .field(
            FieldMeta::link("report_ref_doctype", "DocType")
                .label("Report Ref DocType")
                .read_only(),
        )
}

/// The `Workspace Default Link` child table: which link a workspace opens for a
/// role when the user enters it.
///
/// Rows are evaluated in order: the first row whose `role` the viewer holds
/// wins, then a row with no role (everyone), and finally the workspace
/// dashboard. `link` is the target of one of the workspace's own links (its
/// route or URL) or the literal `dashboard`.
#[must_use]
pub fn workspace_default_link_meta() -> DoctypeMeta {
    DoctypeMeta::new("Workspace Default Link", BUILD_MODULE)
        .description("The link a workspace opens for a role when it is entered.")
        .child_table()
        .field(
            FieldMeta::link("role", "Role")
                .label("Role")
                .description("Leave it empty to apply to everyone."),
        )
        .field(
            FieldMeta::data("link")
                .label("Link")
                .required()
                .description(
                    "The target of one of this workspace's links (its route or URL), \
                     or `dashboard` for the workspace dashboard.",
                ),
        )
}

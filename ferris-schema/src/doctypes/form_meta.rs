//! Per-doctype form metadata: actions, links and permission types.

use crate::registry::{DoctypeMeta, FieldMeta};

use super::consts::BUILD_MODULE;

use super::permissions::{all_users_read, system_manager};

/// A document action declared on a DocType (Frappe's `DocType Action`).
///
/// Actions are the buttons a form, list or report offers: `Server Action`
/// calls a method, `Route` opens a Desk route and `Widget` opens an app
/// widget. They are stored per doctype, so the metadata feed carries them and
/// the Desk never hardcodes one. A row without `document_type` is a global
/// action (`context = Global`), served outside any DocType. Parameters reuse
/// the `Widget Param` child table, the same schema widgets declare.
///
/// Frappe's controller lifecycle that runs them is described at
/// <https://docs.frappe.io/framework/user/en/basics/doctypes/controllers>.
#[must_use]
#[allow(clippy::too_many_lines)] // One declaration per contract field, grouped by tab.
pub fn doctype_action_meta() -> DoctypeMeta {
    DoctypeMeta::new("DocType Action", BUILD_MODULE)
        .description("A document or global action declared outside the code.")
        .sort("modified", "desc")
        .allow_delete()
        .field(FieldMeta::tab_break("tab_details").label("Details"))
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::link("document_type", "DocType")
                .label("Document Type")
                .in_list_view()
                .description("Empty for a global action (`context = Global`)."),
        )
        .field(
            FieldMeta::data("label")
                .label("Label")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::select("action_type", "Server Action\nRoute\nWidget")
                .label("Action Type")
                .default_value("Server Action"),
        )
        .field(
            FieldMeta::data("action")
                .label("Action")
                .required()
                .description("Method, route path or `app/widget` reference."),
        )
        .field(
            FieldMeta::select(
                "context",
                "Document\nCollection\nDocument + Collection\nGlobal",
            )
            .label("Context")
            .default_value("Document"),
        )
        .field(
            FieldMeta::select("target", "Document\nSelection\nQuery\nNone")
                .label("Target")
                .description("What the action receives; blank derives it from the context."),
        )
        .field(
            FieldMeta::select("placement", "Menu\nToolbar\nPrimary\nButton")
                .label("Placement")
                .default_value("Menu"),
        )
        .field(FieldMeta::data("group").label("Group"))
        .field(
            FieldMeta::int("order")
                .label("Order")
                .default_value("0")
                .description("Ascending inside the group, then by label."),
        )
        .field(
            FieldMeta::data("icon")
                .label("Icon")
                .description("Lucide name; an unknown name means no icon."),
        )
        .field(
            FieldMeta::select("variant", "Default\nPrimary\nDanger")
                .label("Variant")
                .default_value("Default"),
        )
        .field(
            FieldMeta::small_text("description")
                .label("Description")
                .description("Tooltip or menu subtitle."),
        )
        .field(FieldMeta::tab_break("tab_behavior").label("Behavior"))
        .field(FieldMeta::section_break("section_behavior").label("Rule Expressions"))
        .field(
            FieldMeta::data("requires")
                .label("Requires")
                .description("Rule expression; the action is hidden when it is false."),
        )
        .field(
            FieldMeta::data("visible_if")
                .label("Visible If")
                .description("Rule expression controlling visibility."),
        )
        .field(
            FieldMeta::data("enabled_if")
                .label("Enabled If")
                .description("Rule expression controlling whether the action can run."),
        )
        .field(
            FieldMeta::check("show_disabled")
                .label("Show Disabled")
                .default_value("0")
                .description("Paint the action disabled when `enabled_if` is false."),
        )
        .field(FieldMeta::section_break("section_outcome").label("Confirmation and Result"))
        .field(
            FieldMeta::check("confirm")
                .label("Confirm")
                .default_value("0"),
        )
        .field(
            FieldMeta::small_text("confirm_message")
                .label("Confirm Message")
                .description("Default confirmation copy when empty."),
        )
        .field(
            FieldMeta::data("success_message")
                .label("Success Message")
                .description("Defaults to the action label."),
        )
        .field(
            FieldMeta::select("refresh", "Auto\nDocument\nList\nNone")
                .label("Refresh")
                .default_value("Auto"),
        )
        .field(
            FieldMeta::select("result_view", "Toast\nDialog\nNone")
                .label("Result View")
                .default_value("Toast"),
        )
        .field(
            FieldMeta::check("row_action")
                .label("Row Action")
                .default_value("0")
                .description("Also offer it in each list row (Document context only)."),
        )
        .field(FieldMeta::tab_break("tab_params").label("Parameters"))
        .field(FieldMeta::section_break("section_params").label("Parameters"))
        .field(
            FieldMeta::table("params", "Widget Param")
                .label("Params")
                .description("Arguments the action collects before it runs."),
        )
        .field(FieldMeta::tab_break("tab_lifecycle").label("Lifecycle"))
        .field(FieldMeta::section_break("section_lifecycle").label("Lifecycle"))
        .field(
            FieldMeta::check("hidden")
                .label("Hidden")
                .default_value("0")
                .description("Statically hide the action."),
        )
        .field(
            FieldMeta::data("app")
                .label("App")
                .description("Owning app; empty means site-owned."),
        )
        .field(
            FieldMeta::check("managed")
                .label("Managed")
                .default_value("0")
                .description("Set by `actions/` apply; reconciled on every apply."),
        )
        .permission(system_manager())
}

/// A document link declared on a DocType (Frappe's `DocType Link`).
///
/// A link feeds the Connections panel: it names the linked doctype
/// (`link_doctype`) and the field on this doctype that points at it
/// (`link_fieldname`), optionally inside a child table (`table_fieldname`).
/// Declared alongside the controller surface at
/// <https://docs.frappe.io/framework/user/en/basics/doctypes/controllers>.
#[must_use]
pub fn doctype_link_meta() -> DoctypeMeta {
    DoctypeMeta::new("DocType Link", BUILD_MODULE)
        .description("A document link declared on a DocType.")
        .sort("modified", "desc")
        .allow_delete()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::link("document_type", "DocType")
                .label("Document Type")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::link("link_doctype", "DocType")
                .label("Link DocType")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::data("link_fieldname")
                .label("Link Fieldname")
                .required(),
        )
        .field(FieldMeta::data("table_fieldname").label("Table Fieldname"))
        .field(FieldMeta::data("group").label("Group"))
        .field(FieldMeta::check("hidden").label("Hidden"))
        .field(FieldMeta::check("custom").label("Custom"))
        .permission(system_manager())
}

/// A custom permission type declared for a DocType (Frappe's `Permission Type`).
///
/// Frappe's permission types add app-defined rights (`approve`, `verify`, …)
/// beyond the fixed read/write/… flags; this row records one (`perm_type`) and
/// the role that grants it. Reference:
/// <https://docs.frappe.io/framework/permission-types>.
#[must_use]
pub fn permission_type_meta() -> DoctypeMeta {
    DoctypeMeta::new("Permission Type", BUILD_MODULE)
        .description("A custom permission type declared for a DocType.")
        .sort("modified", "desc")
        .allow_delete()
        .field(
            FieldMeta::data("perm_type")
                .label("Permission Type")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::link("document_type", "DocType")
                .label("Document Type")
                .required()
                .in_list_view(),
        )
        .field(FieldMeta::data("label").label("Label"))
        .field(FieldMeta::check("custom").label("Custom"))
        .permission(system_manager())
}

/// A guided tour of a DocType form (Frappe's `Form Tour`).
///
/// A tour is data, not code: the `Form Tour Step` child table names the field
/// to highlight, the copy to show and the condition that decides whether the
/// next step is reachable. The Desk reads the rows through
/// `GET /api/doctype/form-tours/{doctype}` and renders the overlay; a tour a
/// site does not have is simply absent.
///
/// Reference: <https://docs.frappe.io/framework/user/en/form-tours>.
#[must_use]
pub fn form_tour_meta() -> DoctypeMeta {
    DoctypeMeta::new("Form Tour", BUILD_MODULE)
        .description("A guided tour of a DocType form.")
        .title_field("title")
        .sort("modified", "desc")
        .allow_delete()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::data("title")
                .label("Title")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::link("reference_doctype", "DocType")
                .label("Reference DocType")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::check("enabled")
                .label("Enabled")
                .default_value("1"),
        )
        .field(
            FieldMeta::data("route")
                .label("Route")
                .description(
                    "Optional Desk path; empty applies to every form of the DocType. A trailing * matches a prefix.",
                ),
        )
        .field(
            FieldMeta::data("reference_name")
                .label("Document")
                .description(
                    "Optional document name; empty applies to every document of the DocType.",
                ),
        )
        .field(FieldMeta::check("is_standard").label("Is Standard"))
        .field(FieldMeta::check("save_on_completion").label("Save on Completion"))
        .field(FieldMeta::check("show_first_document_tour").label("Show First Document Tour"))
        .field(FieldMeta::check("include_name_field").label("Include Name Field"))
        .field(FieldMeta::table("steps", "Form Tour Step").label("Steps"))
        .permission(system_manager())
        .permission(all_users_read())
}

/// One step of a [`form_tour_meta`] tour.
///
/// `fieldname` is the field to highlight; `parent_field` names the child-table
/// field when the target lives inside a row (`is_table_field`). `position` is a
/// popover placement hint (`bottom`, `top`, `left`, `right`). `next_condition`
/// is the same expression language `depends_on` uses: the step is skipped when
/// it evaluates false.
#[must_use]
pub fn form_tour_step_meta() -> DoctypeMeta {
    DoctypeMeta::new("Form Tour Step", BUILD_MODULE)
        .description("One step of a Form Tour.")
        .child_table()
        .sort("idx", "asc")
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::link("parent", "Form Tour")
                .label("Form Tour")
                .required(),
        )
        .field(FieldMeta::data("fieldname").label("Fieldname").required())
        .field(FieldMeta::data("title").label("Title").required())
        .field(FieldMeta::text("description").label("Description"))
        .field(
            FieldMeta::select("position", "bottom\ntop\nleft\nright")
                .label("Position")
                .default_value("bottom"),
        )
        .field(FieldMeta::check("hide_buttons").label("Hide Buttons"))
        .field(FieldMeta::code("next_condition").label("Next Condition"))
        .field(FieldMeta::check("is_table_field").label("Is Table Field"))
        .field(FieldMeta::data("parent_field").label("Parent Field"))
        .permission(system_manager())
}

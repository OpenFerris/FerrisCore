//! Workflow DocTypes (Build section).

use crate::registry::{DoctypeMeta, FieldMeta};

use super::consts::BUILD_MODULE;
use super::permissions::system_manager;

#[must_use]
pub fn workflow_meta() -> DoctypeMeta {
    DoctypeMeta::new("Workflow", BUILD_MODULE)
        .description("A workflow definition bound to a DocType.")
        .title_field("doctype")
        .allow_rename()
        .allow_delete()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::link("doctype", "DocType")
                .label("DocType")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::check("is_active")
                .label("Is Active")
                .default_value("1")
                .in_list_view(),
        )
        .field(
            FieldMeta::data("initial_state")
                .label("Initial State")
                .required(),
        )
        .field(FieldMeta::text("description").label("Description"))
        .field(FieldMeta::table("states", "Workflow State").label("States"))
        .field(FieldMeta::table("transitions", "Workflow Transition").label("Transitions"))
        .permission(system_manager())
}

#[must_use]
pub fn workflow_state_meta() -> DoctypeMeta {
    DoctypeMeta::new("Workflow State", BUILD_MODULE)
        .description("One state of a workflow.")
        .child_table()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::data("state")
                .label("State")
                .required()
                .in_list_view(),
        )
        .field(FieldMeta::data("label").label("Label").in_list_view())
        .field(
            FieldMeta::select("doc_status", "draft\nsubmitted\ncancelled")
                .label("Doc Status")
                .default_value("draft"),
        )
        .field(
            FieldMeta::select(
                "style",
                "default\nprimary\ninfo\nsuccess\nwarning\ndanger\ninverse",
            )
            .label("Style")
            .default_value("default"),
        )
        .field(FieldMeta::data("color").label("Color"))
        .field(FieldMeta::table_multi_select("allow_edit", "Role").label("Allow Edit"))
        .field(FieldMeta::data("auto_assign").label("Auto Assign"))
        .field(
            FieldMeta::table_multi_select("capabilities", "Workflow Capability")
                .label("Capabilities"),
        )
}

#[must_use]
pub fn workflow_transition_meta() -> DoctypeMeta {
    DoctypeMeta::new("Workflow Transition", BUILD_MODULE)
        .description("One transition of a workflow.")
        .child_table()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::data("action")
                .label("Action")
                .required()
                .in_list_view(),
        )
        .field(FieldMeta::data("label").label("Label"))
        .field(
            FieldMeta::data("from_state")
                .label("From State")
                .required()
                .in_list_view(),
        )
        .field(
            FieldMeta::data("to_state")
                .label("To State")
                .required()
                .in_list_view(),
        )
        .field(FieldMeta::table_multi_select("allowed_roles", "Role").label("Allowed Roles"))
        .field(FieldMeta::link("capability", "Workflow Capability").label("Capability"))
        .field(FieldMeta::data("condition").label("Condition"))
        .field(
            FieldMeta::data("required_fields")
                .label("Required Fields")
                .description("separados por comas"),
        )
        .field(
            FieldMeta::check("notify")
                .label("Notify")
                .default_value("0"),
        )
}

#[must_use]
pub fn workflow_capability_meta() -> DoctypeMeta {
    DoctypeMeta::new("Workflow Capability", BUILD_MODULE)
        .description("A capability a workflow state can advertise.")
        .title_field("label")
        .allow_delete()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(FieldMeta::data("label").label("Label").in_list_view())
        .field(
            FieldMeta::select("kind", "write\nlifecycle\naction\ninfo")
                .label("Kind")
                .default_value("info"),
        )
        .field(FieldMeta::text("description").label("Description"))
        .permission(system_manager())
}

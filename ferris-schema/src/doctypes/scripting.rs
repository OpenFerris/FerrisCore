//! Scripting DocTypes: browser and server scripts (Desk section **Build**).
//!
//! `Client Script` is browser JavaScript, delivered by
//! `GET /api/scripts/client/{doctype}` and executed by the Desk. `Server
//! Script` is **Rhai**, run by the sandboxed `ferris-script` engine: a
//! `DocType Event` row runs on a document lifecycle point, an `API` row is
//! exposed as `/api/method/script.<script_name>`. The server never evaluates
//! Python or JavaScript.

use crate::registry::{DoctypeMeta, FieldMeta};

use super::consts::BUILD_MODULE;

use super::permissions::system_manager;

/// A script the Desk runs in the browser.
#[must_use]
pub fn client_script_meta() -> DoctypeMeta {
    DoctypeMeta::new("Client Script", BUILD_MODULE)
        .description("A script the Desk runs in the browser.")
        .title_field("dt")
        .sort("modified", "desc")
        .allow_delete()
        .field(
            FieldMeta::link("dt", "DocType")
                .label("Document Type")
                .in_list_view(),
        )
        .field(
            FieldMeta::check("enabled")
                .label("Enabled")
                .default_value("1")
                .in_list_view(),
        )
        .field(
            FieldMeta::code("script")
                .label("Script")
                .options("JS")
                .description("JavaScript source the browser loads; no build step."),
        )
        .permission(system_manager())
}

/// A script the server runs on a document event or API call.
#[must_use]
pub fn server_script_meta() -> DoctypeMeta {
    DoctypeMeta::new("Server Script", BUILD_MODULE)
        .description("A Rhai script the server runs on a document event or API call.")
        .title_field("script_name")
        .sort("modified", "desc")
        .allow_delete()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::data("script_name")
                .label("Script Name")
                .required()
                .in_list_view()
                .description("An API row is called as /api/method/script.<script_name>."),
        )
        .field(
            FieldMeta::select("script_type", "DocType Event\nAPI")
                .label("Script Type")
                .default_value("DocType Event")
                .in_list_view(),
        )
        .field(
            FieldMeta::select(
                "event_type",
                "Before Insert\nAfter Insert\nBefore Save\nAfter Save\nBefore Submit\n\
                 After Submit\nBefore Cancel\nAfter Cancel\nBefore Delete\nAfter Delete",
            )
            .label("Event Type")
            .description("Ignored when Script Type is API."),
        )
        .field(
            FieldMeta::link("reference_doctype", "DocType")
                .label("Reference DocType")
                .description("Ignored when Script Type is API."),
        )
        .field(
            FieldMeta::check("enabled")
                .label("Enabled")
                .default_value("1"),
        )
        .field(
            FieldMeta::code("script")
                .label("Script")
                .options("Rhai")
                .description(
                    "Rhai source. Strings use double quotes; no network, files or database.",
                ),
        )
        .permission(system_manager())
}

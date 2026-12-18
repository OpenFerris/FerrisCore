//! App-definition DocTypes stored as fixtures: folders, routes, methods and
//! UI extensions.
//!
//! These definitions used to travel through `describe()`'s WIT declarations.
//! They are durable metadata now: an app writes rows in `fixtures/*.json`, the
//! fixture pipeline applies them to these DocTypes and the host reads them from
//! the database. `Widget`, `Dashboard` and `Workspace` already have their own
//! DocTypes and are seeded the same way.

use crate::registry::{DoctypeMeta, FieldMeta};

use super::consts::BUILD_MODULE;
use super::permissions::system_manager;

/// A Desk grid folder grouping workspaces.
#[must_use]
pub fn folder_meta() -> DoctypeMeta {
    DoctypeMeta::new("Folder", BUILD_MODULE)
        .description("A group of workspace icons in the Desk grid.")
        .title_field("label")
        .sort("name", "asc")
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::data("label")
                .label("Label")
                .required()
                .in_list_view(),
        )
        .field(FieldMeta::data("icon").label("Icon").in_list_view())
        .field(
            FieldMeta::data("app")
                .label("App")
                .hidden()
                .description("Owning app; stamped by the fixture pipeline."),
        )
        .permission(system_manager())
}

/// One HTTP or stream route an app owns.
#[must_use]
pub fn route_meta() -> DoctypeMeta {
    DoctypeMeta::new("Route", BUILD_MODULE)
        .description("One HTTP or stream route mounted by an app.")
        .title_field("path")
        .sort("name", "asc")
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::data("path")
                .label("Path")
                .required()
                .in_list_view()
                .description("Literal prefix mounted at the server root, e.g. /apps/billing."),
        )
        .field(
            FieldMeta::data("method")
                .label("Method")
                .default_value("*")
                .in_list_view()
                .description("HTTP method or `*`."),
        )
        .field(
            FieldMeta::select("kind", "http\nstream")
                .label("Kind")
                .default_value("http")
                .in_list_view(),
        )
        .field(
            FieldMeta::data("auth")
                .label("Auth")
                .description("Empty inherits auth-mode; otherwise `none`, `session` or `capability:<name>`."),
        )
        .field(
            FieldMeta::int("body_limit")
                .label("Body Limit")
                .description("Maximum request body in bytes."),
        )
        .field(
            FieldMeta::json("tls_server")
                .label("TLS Server")
                .description("Optional tls-server record as JSON: cert, key, ca, client_auth, sni, alpn, min_version."),
        )
        .field(
            FieldMeta::json("listener")
                .label("Listener")
                .description("Optional stream-listen record as JSON for a stream route."),
        )
        .field(FieldMeta::data("app").label("App").hidden())
        .permission(system_manager())
}

/// One API method an app publishes at `/api/method/<name>`.
#[must_use]
pub fn method_meta() -> DoctypeMeta {
    DoctypeMeta::new("Method", BUILD_MODULE)
        .description("One API method published by an app, or an override of an existing one.")
        .sort("name", "asc")
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::json("params")
                .label("Params")
                .default_value("[]")
                .description("Array of [name, type] pairs."),
        )
        .field(
            FieldMeta::data("returns")
                .label("Returns")
                .default_value("json")
                .in_list_view(),
        )
        .field(FieldMeta::text("description").label("Description"))
        .field(
            FieldMeta::check("overrides")
                .label("Overrides")
                .default_value("0")
                .in_list_view(),
        )
        .field(FieldMeta::data("app").label("App").hidden())
        .permission(system_manager())
}

/// One UI extension row: the body replacement of a DocType form (`form-view`).
#[must_use]
pub fn ui_extension_meta() -> DoctypeMeta {
    DoctypeMeta::new("UI Extension", BUILD_MODULE)
        .description(
            "A UI extension mounted by the Desk; currently the form.view body replacement.",
        )
        .title_field("component")
        .sort("name", "asc")
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(
            FieldMeta::data("slot")
                .label("Slot")
                .default_value("form.view")
                .in_list_view(),
        )
        .field(
            FieldMeta::data("target_doctype")
                .label("DocType")
                .in_list_view()
                .description("DocType this form view replaces; required to match a form."),
        )
        .field(
            FieldMeta::data("component")
                .label("Component")
                .required()
                .in_list_view()
                .description("Custom element name (without `ferris-`), or `iframe`."),
        )
        .field(FieldMeta::data("label").label("Label"))
        .field(
            FieldMeta::json("props")
                .label("Props")
                .default_value("[]")
                .description(
                    "Initial props as [name, value] pairs; `$field` projects from the document.",
                ),
        )
        .field(FieldMeta::data("requires").label("Requires"))
        .field(
            FieldMeta::check("enabled")
                .label("Enabled")
                .default_value("1")
                .in_list_view(),
        )
        .field(FieldMeta::data("app").label("App").hidden())
        .permission(system_manager())
}

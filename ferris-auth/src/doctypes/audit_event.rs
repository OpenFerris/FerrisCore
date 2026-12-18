//! The `Audit Event` DocType.
//!
//! Structured, append-only evidence of a committed document write. The host's
//! global audit hook writes one row per insert/update/submit/cancel/trash, with
//! the acting user, the plugin whose dispatch caused it and the request/job
//! correlation id. It lives beside `Activity Log` and `Access Log`: no role gets
//! write/create/delete through the generic engine, and the host's append-only
//! guard rejects an update or a delete even for `System Manager`.

use ferris_schema::{DoctypeMeta, FieldMeta, RolePermission};

use super::common::MODULE;

/// `System Manager` reads the trail; nobody edits it.
fn audit_read() -> RolePermission {
    RolePermission::new("System Manager").read()
}

/// One committed document write.
#[must_use]
pub fn audit_event_meta() -> DoctypeMeta {
    DoctypeMeta::new("Audit Event", MODULE)
        .description("Append-only evidence of committed document writes.")
        .sort("creation", "desc")
        .read_only()
        .field(FieldMeta::section_break("section_details").label("Details"))
        .field(FieldMeta::data("actor").label("Actor").in_list_view())
        .field(FieldMeta::data("app").label("App").in_list_view())
        .field(FieldMeta::data("doctype").label("DocType").in_list_view())
        .field(
            FieldMeta::data("document_name")
                .label("Document")
                .in_list_view(),
        )
        .field(FieldMeta::data("action").label("Action").in_list_view())
        .field(FieldMeta::data("request_id").label("Request ID"))
        .field(FieldMeta::data("job_id").label("Job ID"))
        .permission(audit_read())
}

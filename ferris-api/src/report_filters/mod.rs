//! Save-time validation of the declarative `Report.filters` JSON.
//!
//! [`ferris_schema::report_filters`] owns the contract: the supported
//! fieldtypes, the `fieldname`/`label`/`fieldtype`/`default`/`options`/`reqd`
//! shape, and the errors that name the offending entry. This module only wires
//! it into the document lifecycle, so a `Report` row cannot be stored with a
//! declaration the runner would later refuse.
//!
//! The hook runs at [`HookPoint::Validate`] for every write path the host
//! exposes (typed CRUD, `POST /api/resource/Report`, data import, app
//! metadata), which is why it is installed once at boot instead of being
//! repeated in each caller. `install` is idempotent: re-registering the tag
//! replaces the previous entry.
//!
//! A `Query Report` derives its filters from its SQL placeholders and leaves
//! this field empty; an empty or absent value is valid for every report type.

use ferris_core::Value;
use ferris_core::hooks::{HookPoint, HookRegistry};

/// The `DocType` whose `filters` field this hook validates.
pub const REPORT: &str = "Report";

/// The registry tag that makes [`install`] idempotent.
pub const HOOK_TAG: &str = "ferris-api-report-filters";

/// Mount the `Report.filters` validator.
///
/// Call after the catalog is registered, before any request or app-metadata
/// apply can write a `Report` row. Safe to call more than once.
pub fn install() {
    HookRegistry::replace_global(
        HOOK_TAG,
        REPORT.to_string(),
        HookPoint::Validate,
        Box::new(|_context, document| {
            let raw = document
                .get_field("filters")
                .cloned()
                .unwrap_or(Value::Null);
            let outcome =
                ferris_schema::report_filters::parse_declarative_filters(&raw).map(|_| ());
            Box::pin(async move { outcome })
        }),
        0,
        None,
    );
}

#[cfg(test)]
mod tests;

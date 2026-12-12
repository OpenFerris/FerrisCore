//! Names an app must never declare or replace.
//!
//! The registry's origin check already protects anything the framework has
//! registered, but a plugin can be described **before**
//! `register_core_doctypes` runs in some embeddings. This static set is the
//! defense for that window: the names that carry identity, permissions and the
//! storage contract itself.
//!
//! The list covers **every** DocType a compiled framework build can register,
//! including the feature-gated verticals (`File`, `Communication`, `Email
//! Queue`, `Print Format`, the integrations). An app is refused one of these
//! names even in a build where that feature is off: the name belongs to the
//! framework namespace, so enabling the feature later cannot collide with a
//! guest that claimed it. `Version` stays reserved as the name of the
//! `tab_version` document history even though the live release DocType is
//! `App Version`.
#![allow(clippy::doc_markdown)]

use std::collections::HashSet;
use std::sync::LazyLock;

/// Framework DocType names an app must never declare or replace.
const RESERVED_DOCTYPE_NAMES: &[&str] = &[
    "API Key",
    "API Request Log",
    "Access Log",
    "Activity Log",
    "App Version",
    "Assignment Rule",
    "Audit Event",
    "Auto Email Report",
    "Auto Repeat",
    "Automation Flow",
    "Automation Trigger Queue",
    "Calendar View",
    "Client Script",
    "Communication",
    "Connected App",
    "Country",
    "Currency",
    "Custom DocPerm",
    "Custom Field",
    "Custom HTML Block",
    "Custom Translation",
    "Customize Form",
    "Dashboard",
    "Dashboard Chart",
    "Dashboard Layout",
    "Dashboard Settings",
    "Dashboard Widget",
    "Deleted Document",
    "Desired State",
    "Desk Layout",
    "DocField",
    "DocPerm",
    "DocType",
    "DocType Action",
    "DocType Layout",
    "DocType Link",
    "Document Naming Rule",
    "Document Naming Rule Condition",
    "Document Naming Settings",
    "Domain",
    "Email Account",
    "Email Domain",
    "Email Group",
    "Email Queue",
    "Email Settings",
    "Email Template",
    "Error Log",
    "Event",
    "File",
    "Form Tour",
    "Form Tour Step",
    "Global Search Settings",
    "Google Calendar",
    "Google Contacts",
    "Google Settings",
    "Has Role",
    "Inbound Email",
    "Kanban Board",
    "LDAP Settings",
    "Language",
    "List Filter",
    "Milestone",
    "Module Def",
    "Module Onboarding",
    "Navbar Settings",
    "Notification",
    "Notification Settings",
    "Number Card",
    "OAuth Client",
    "OAuth Provider",
    "Page",
    "Path Log",
    "Permission Inspector",
    "Permission Type",
    "Print Format",
    "Print Settings",
    "Property Setter",
    "Push Notification",
    "RQ Job",
    "RQ Worker",
    "Reminder",
    "Report",
    "Role",
    "Role Permission Manager",
    "SMS Log",
    "Scheduled Job Log",
    "Scheduled Job Type",
    "Server Script",
    "Session",
    "Social Login Key",
    "System Settings",
    "Tag",
    "Tag Link",
    "ToDo",
    "Translation",
    "User",
    "User Doctype Permissions",
    "User Group",
    "User Invitation",
    "User Permission",
    "User Type",
    "Version",
    "View Log",
    "Web Form",
    "Web Page",
    "Webhook",
    "Website Script",
    "Website Settings",
    "Website Theme",
    "Widget",
    "Widget Param",
    "Workflow",
    "Workflow Capability",
    "Workflow State",
    "Workflow Transition",
    "Workspace",
    "Workspace Chart",
    "Workspace Custom Block",
    "Workspace Link",
    "Workspace Number Card",
    "Workspace Quick List",
    "Workspace Shortcut",
];

/// [`RESERVED_DOCTYPE_NAMES`] in the same normalized form the check uses.
pub(super) static RESERVED_DOCTYPES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    RESERVED_DOCTYPE_NAMES
        .iter()
        .map(|name| normalize_doctype_name(name))
        .collect()
});

/// Whether `name` is a framework-owned DocType name.
///
/// The comparison is the registry's own: whitespace removed and lowercased, so
/// `To Do` and `todo` are the same protected name. The runtime DocType builder
/// and the app registration path share this predicate instead of keeping two
/// lists that can drift.
#[must_use]
pub fn is_reserved_doctype_name(name: &str) -> bool {
    RESERVED_DOCTYPES.contains(&normalize_doctype_name(name))
}

/// The comparison key for a DocType name: whitespace removed, lowercased.
///
/// `document_table` already strips whitespace, so `ToDo` and `To Do` are one
/// table; case-folding also closes the MySQL "table names are case-insensitive"
/// gap. The stored `DocTypeMeta.name` keeps its original spelling.
pub(super) fn normalize_doctype_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

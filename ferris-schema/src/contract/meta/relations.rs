//! Document actions, links and the Connections payload.

use serde::{Deserialize, Serialize};

use crate::contract::ui::WidgetParam;

/// One document or global action, as the server reads it from a stored
/// `DocType Action` row.
///
/// Actions are declared outside the code (on a `DocType`, or with an empty
/// `document_type` for a global action), so they travel with the metadata
/// instead of being hardcoded in the Desk. Every field is defaulted because the
/// rows are stored data: an older or hand-authored row may omit any of them and
/// must still parse. Rule fields (`requires`, `visible_if`, `enabled_if`) are
/// expressions in the shared `depends_on` language, not a second rule engine.
#[allow(clippy::struct_excessive_bools)] // The wire contract mirrors the stored row.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynDocAction {
    /// Row name and the identifier the execution endpoint resolves.
    #[serde(default)]
    pub name: String,
    /// `DocType` the action belongs to; empty for a global action.
    #[serde(default)]
    pub document_type: String,
    /// Button label; empty when the row did not set one.
    #[serde(default)]
    pub label: String,
    /// `Server Action`, `Route` or `Widget` (Frappe's `action_type`).
    #[serde(default)]
    pub action_type: String,
    /// The method, route path or `app/widget` reference the action invokes.
    #[serde(default)]
    pub action: String,
    /// `Document`, `Collection`, `Document + Collection` or `Global`.
    #[serde(default)]
    pub context: String,
    /// `Document`, `Selection`, `Query` or `None`.
    #[serde(default)]
    pub target: String,
    /// `Menu`, `Toolbar`, `Primary` or `Button`.
    #[serde(default)]
    pub placement: String,
    /// Optional grouping of actions in the Desk.
    #[serde(default)]
    pub group: Option<String>,
    /// Ascending position inside the group, then by label.
    #[serde(default)]
    pub order: i64,
    /// Lucide icon name; unknown means no icon, never an error.
    #[serde(default)]
    pub icon: Option<String>,
    /// `Default`, `Primary` or `Danger`.
    #[serde(default)]
    pub variant: String,
    /// Tooltip or menu subtitle.
    #[serde(default)]
    pub description: Option<String>,
    /// Rule expression the caller must satisfy (fail-closed on the server).
    #[serde(default)]
    pub requires: Option<String>,
    /// Rule expression controlling visibility.
    #[serde(default)]
    pub visible_if: Option<String>,
    /// Rule expression controlling whether the action can run.
    #[serde(default)]
    pub enabled_if: Option<String>,
    /// Paint a false `enabled_if` as disabled instead of hiding the action.
    #[serde(default)]
    pub show_disabled: bool,
    /// Ask for confirmation before running.
    #[serde(default)]
    pub confirm: bool,
    /// Confirmation copy; the Desk supplies a default when empty.
    #[serde(default)]
    pub confirm_message: Option<String>,
    /// Arguments the action collects, in the shared widget parameter schema.
    #[serde(default)]
    pub params: Vec<WidgetParam>,
    /// Message shown after a successful run; defaults to `label`.
    #[serde(default)]
    pub success_message: Option<String>,
    /// `Auto`, `Document`, `List` or `None`.
    #[serde(default)]
    pub refresh: String,
    /// `Toast`, `Dialog` or `None`.
    #[serde(default)]
    pub result_view: String,
    /// Also offer the action in each list row (Document context only).
    #[serde(default)]
    pub row_action: bool,
    /// Static hide.
    #[serde(default)]
    pub hidden: bool,
    /// Owning app; empty means site-owned.
    #[serde(default)]
    pub app: Option<String>,
    /// Set by `actions/` apply and reconciled on the next apply.
    #[serde(default)]
    pub managed: bool,
}

/// One document link, as the server reads it from a stored `DocType Link` row.
///
/// A link declares a Connections-panel relationship from this doctype to
/// another (`link_doctype`) through a field (`link_fieldname`), optionally
/// nested inside a child table (`table_fieldname`). Defaulted for the same
/// reason as [`DynDocAction`]: the rows are stored data.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynDocLink {
    /// Row name, so the Customize editor can delete exactly this link.
    #[serde(default)]
    pub name: String,
    /// DocType on the other side of the link.
    #[serde(default)]
    pub link_doctype: String,
    /// Field on this doctype that points at the linked document.
    #[serde(default)]
    pub link_fieldname: String,
    /// Child table carrying the link field, when it is not on the parent.
    #[serde(default)]
    pub table_fieldname: Option<String>,
    /// Optional grouping of links in the Connections panel.
    #[serde(default)]
    pub group: Option<String>,
    /// Hidden links stay declared but are not offered in the UI.
    #[serde(default)]
    pub hidden: bool,
}

/// One document in a Connections group.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionDocument {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
}

/// One connected DocType and the documents that point at the current row.
///
/// The server builds these from the `DocType Link` declarations; the Desk only
/// renders them, so the shape lives in the contract instead of in either side.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionGroup {
    #[serde(default)]
    pub link_doctype: String,
    #[serde(default)]
    pub link_fieldname: String,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub documents: Vec<ConnectionDocument>,
}

/// The Connections payload of one document
/// (`GET /api/doctype/connections/{doctype}/{name}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Connections {
    #[serde(default)]
    pub connections: Vec<ConnectionGroup>,
}

//! Ferris API - generic REST layer over the JSON document store.

mod action;
pub mod activity;
mod aggregate;
mod api_keys;
pub mod app_metadata;
mod auth_sessions;
pub mod authz;
mod collab;
mod custom_docperm;
mod customization;
mod dashboard_layout;
mod dashboard_layout_doc;
mod dashboard_settings;
pub mod dashboards;
pub mod data;
mod desired_state;
pub mod desk;
mod doc_meta;
mod doctype_admin;
pub mod doctypes;
mod engagement;
pub mod form_tours;
mod graphql;
mod invitation;
mod log;
pub mod method;
mod mfa;
mod module;
pub mod notifications;
pub mod notify;
pub mod oauth;
mod openapi;
pub mod panel;
mod password_policy;
mod permission_admin;
mod preferences;
mod recovery;
pub mod report_filters;
pub mod router;
mod rpc;
mod seed;
pub(crate) mod service;
mod session;
pub mod shutdown;
mod site;
pub mod store;
pub mod tags;
mod themes;
pub mod types;
mod ui;
pub mod ui_extensions_store;
pub mod widgets;
mod workspace_pages;
pub mod workspace_store;
pub mod workspaces;

pub use activity::{activity, feed as activity_feed};
pub use api_keys::{create_api_key, delete_api_key, list_api_keys};
pub use auth_sessions::{change_password, delete_session, list_sessions};
pub use authz::{PolicyInstall, PolicySource, install_policies, install_policies_from_path};
pub use collab::{
    add_assignment, add_attachment, add_share, list_assignments, list_attachments, list_shares,
    remove_assignment, remove_attachment, remove_share,
};
pub use customization::{
    delete_custom_field, delete_property_setter, ensure_can_customize, export_customization,
    get_customization, put_custom_field, put_property_setter, read_customization,
    remove_custom_field, remove_property_setter, save_custom_field, save_property_setter,
};
pub use desired_state::{DesiredState, DesiredStateStore, PublishOutcome};
pub use desk::{modules, search};
pub use doctypes::register_doctypes;
pub use engagement::{add_comment, engagement, list_comments, toggle_like};
pub use graphql::{GraphQlError, GraphQlRequest, GraphQlResponse, execute_query};
pub use invitation::{accept_invitation, create_invitation, delete_invitation, list_invitations};
pub use log::client_report;
pub use method::{MethodHandler, MethodRegistry};
pub use mfa::{activate, disable, enable};
pub use module::{
    Module, ModuleOrder, ModuleRegistry, ModuleState, OpenApiFragment, ServiceContext, ServiceRoles,
};
pub use oauth::{OAuthState, oauth_router, oauth_router_with_manager, oauth_router_with_state};
pub use openapi::openapi_spec;
pub use panel::{
    events, get_notification_settings, mark_notifications_read, notifications,
    put_notification_settings,
};
pub use preferences::{get_desk_preferences, put_desk_preferences};
pub use recovery::{
    confirm_email_verification, confirm_password_reset, request_email_verification,
    request_password_reset,
};
pub use router::{ApiState, api_router_with_app_state, api_router_with_modules};
pub use rpc::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, dispatch, dispatch_batch};
pub use seed::{ReferenceSeedReport, SeedReport, seed_reference_data, seed_singletons};
pub use session::{
    SessionHandlers, login, logout, logout_all, session as session_me, set_language, verify_mfa,
};
pub use site::site_settings;
pub use store::{DocStore, effective_meta, ensure_writable};
pub use themes::{
    ThemeSpec, all_themes, builtin_themes, dark_theme, light_theme, register_theme,
    register_themes, themes as themes_handler,
};
pub use types::{ApiError, ListParams, ListResponse, Order};
pub use ui::ui_extensions;
pub use widgets::{script_by_name, script_by_path, stylesheet_by_name};
pub use workspace_store::{
    StoredWorkspace, WorkspaceDefaultLink, WorkspaceFlags, WorkspaceSeedReport, default_link_for,
    items_for_viewer, load_page, load_pages_for, load_workspaces, load_workspaces_for,
    reset_workspace, seed_workspaces, spec_for_viewer, visible_to,
};

#[cfg(test)]
pub(crate) mod test_support;

/// The canonical wire contract, re-exported so `ferris-api` and `ferris-web`
/// can name the same types without either having to depend on `ferris-schema`
/// directly.
pub use ferris_schema::contract;

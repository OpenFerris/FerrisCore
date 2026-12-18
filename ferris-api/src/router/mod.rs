//! REST router: `/api/resource/{doctype}[/{name}]` and `/api/method/{method}`.

mod action;
mod doctype;
mod doctype_admin;
mod error;
mod locale;
mod methods;
mod resource;
mod role_permissions;
mod routes;
mod state;
mod user_permissions;
mod versions;
mod widget_assets;

pub use error::error_response;
pub use locale::RequestLocale;
pub use routes::{api_router_with_app_state, api_router_with_modules};
pub use state::ApiState;
pub use versions::{FieldDiff, RestoreResult, VersionEntry, VersionHistory, history, restore_at};

#[cfg(test)]
mod tests;

//! Admin surface for `User Permission` rows.
//!
//! The engine already enforces the rules (`ferris-document`'s read/write
//! narrowing); this module only lets an operator manage the rows and keeps the
//! runtime snapshot in step. Every write goes through
//! [`UserPermissionStore`] — the same store the boot path loads — and then
//! [`ferris_auth::user_permission::refresh`] republishes the snapshot, so a
//! change is live on the next query without waiting for the periodic reload.
//!
//! # The natural key is the identity
//!
//! The store's own key is `(user, allow, for_value)`: re-saving an existing
//! key updates the row instead of adding a second one
//! ([`UserPermissionStore::upsert`]). `POST` keeps that contract, so a
//! duplicate is not an error that leaves two policies behind — it is the
//! update the operator asked for, and the response is the merged row.
//!
//! # Who may do what
//!
//! Listing, creating and deleting require the same roles as the
//! `User Permission` declaration's own permission (System Manager /
//! Administrator, [`is_permissions_admin`]). A non-admin may still read
//! **their own** rules: the desk needs them to label a picker, and the engine
//! already shows that caller nothing else. Any other `user` filter is refused,
//! and a non-admin can never write.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_auth::UserStore;
use ferris_auth::middleware::AuthenticatedUser;
use ferris_auth::user_permission::{UserPermissionStore, refresh, validate_rule_values};
use ferris_core::permissions::{Permission, Resource, UserPermissionRule, check_permission};
use ferris_core::{DocumentError, Error, SchemaError, ValidationError};
use serde::{Deserialize, Serialize};

use super::role_permissions::is_permissions_admin;
use super::{ApiState, error_response};

/// One stored rule, as the admin screen reads it.
///
/// `user` is part of the payload because this is the admin list (the per-user
/// `doc_meta::user_permissions` helper omits it: there the caller *is* the
/// user). The natural key plus the three flags is everything the store keeps.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UserPermissionRuleView {
    /// The user the rule narrows (`User.name`).
    pub user: String,
    /// The `DocType` whose values are allowed.
    pub allow: String,
    /// The one allowed value of [`Self::allow`].
    pub for_value: String,
    /// The `DocType` narrowed when the rule is scoped to one, if any.
    pub applicable_for: Option<String>,
    /// Whether the rule reaches every `DocType` linking to [`Self::allow`].
    pub apply_to_all_doctypes: bool,
    /// Whether the descendants of a tree [`Self::for_value`] are included.
    pub hide_descendants: bool,
}

impl UserPermissionRuleView {
    fn from_rule(rule: &UserPermissionRule) -> Self {
        Self {
            user: rule.user.clone(),
            allow: rule.allow.clone(),
            for_value: rule.for_value.clone(),
            applicable_for: rule.applicable_for.clone(),
            apply_to_all_doctypes: rule.apply_to_all_doctypes,
            hide_descendants: rule.hide_descendants,
        }
    }
}

/// `GET /api/authz/user-permissions` filters.
#[derive(Debug, Deserialize)]
pub(super) struct UserPermissionQuery {
    /// The user whose rules to read. Absent means "every user" for an admin and
    /// "me" for everybody else.
    user: Option<String>,
    /// The allowed `DocType`, e.g. `Customer`.
    allow: Option<String>,
}

/// `POST /api/authz/user-permissions` body.
///
/// Every field is optional at the type level so the rejection is the shared
/// `ValidationError` (a `400` with a useful message) instead of axum's own
/// extractor text.
#[derive(Debug, Default, Deserialize)]
pub(super) struct UserPermissionBody {
    #[serde(default)]
    user: String,
    #[serde(default)]
    allow: String,
    #[serde(default)]
    for_value: String,
    #[serde(default)]
    applicable_for: Option<String>,
    #[serde(default)]
    apply_to_all_doctypes: bool,
    #[serde(default)]
    hide_descendants: bool,
}

/// `DELETE /api/authz/user-permissions` query parameters.
///
/// The natural key is in the query string, not in path segments: a document
/// name may contain `/`, and a path parameter would need double-encoding to
/// survive the router.
#[derive(Debug, Default, Deserialize)]
pub(super) struct UserPermissionDeleteQuery {
    user: Option<String>,
    allow: Option<String>,
    for_value: Option<String>,
}

fn permissions_forbidden(action: &str) -> Response {
    error_response(Error::Authz(ferris_core::AuthzError::PermissionDenied {
        action: action.to_string(),
        resource: "tabUserPermission".to_string(),
    }))
}

fn invalid(message: impl Into<String>) -> Response {
    error_response(Error::Validation(ValidationError::Invalid(message.into())))
}

/// Trim a required text field, or `None`.
fn required(value: &str, _field: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    Some(value.to_string())
}

/// The typed rejection for a `DocType` name that is not in the registry.
fn unregistered_doctype(doctype: &str, field: &str) -> Option<Response> {
    if ferris_schema::get_doctype(doctype).is_some() {
        return None;
    }
    Some(error_response(Error::Schema(SchemaError::DocTypeNotFound(
        format!("{doctype} (referenced by `{field}`)"),
    ))))
}

/// Whether the caller may read and write `User Permission` rows.
///
/// `System Manager`/`Administrator` keep the historical blanket right; a role
/// that holds `DocPerm.set_user_permissions` on the `User Permission` DocType
/// is delegated the same operation without gaining the role matrix. The check
/// runs through the same engine every document write uses, so the server is
/// still the authority and an operator can revoke the delegation.
fn may_manage_user_permissions(user: &AuthenticatedUser) -> bool {
    is_permissions_admin(user)
        || check_permission(
            &user.0,
            &Resource::new("User Permission", "*"),
            Permission::SetUserPermissions,
        )
}

/// The stored rules, filtered by the query. Admin scope is checked first.
pub(super) async fn list_user_permissions(
    State(state): State<Arc<ApiState>>,
    user: AuthenticatedUser,
    Query(query): Query<UserPermissionQuery>,
) -> Response {
    let admin = may_manage_user_permissions(&user);
    let requested = query
        .user
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    // A non-admin only ever sees their own rules, whether they ask for them
    // explicitly or omit the filter.
    let target: Option<String> = if admin {
        requested.map(str::to_string)
    } else {
        match requested {
            Some(other) if other != user.0.id => {
                return permissions_forbidden("read another user's permissions");
            }
            _ => Some(user.0.id.clone()),
        }
    };

    let store = UserPermissionStore::new(state.pool.clone());
    if let Err(error) = store.init().await {
        return error_response(error);
    }
    let rules = match &target {
        Some(target) => store.list_for_user(target).await,
        None => store.list_all().await,
    };
    let rules = match rules {
        Ok(rules) => rules,
        Err(error) => return error_response(error),
    };
    let allow = query
        .allow
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let entries: Vec<UserPermissionRuleView> = rules
        .iter()
        .filter(|rule| allow.is_none_or(|wanted| rule.allow == wanted))
        .map(UserPermissionRuleView::from_rule)
        .collect();
    Json(entries).into_response()
}

/// Create or update one rule and refresh the snapshot.
pub(super) async fn upsert_user_permission(
    State(state): State<Arc<ApiState>>,
    user: AuthenticatedUser,
    Json(body): Json<UserPermissionBody>,
) -> Response {
    if !may_manage_user_permissions(&user) {
        return permissions_forbidden("manage user permissions");
    }

    let Some(target_user) = required(&body.user, "user") else {
        return invalid("`user` is required");
    };
    let Some(allow) = required(&body.allow, "allow") else {
        return invalid("`allow` is required");
    };
    let Some(for_value) = required(&body.for_value, "for_value") else {
        return invalid("`for_value` is required");
    };
    let applicable_for = body
        .applicable_for
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    // The `DocType` links are the two names that make the rule meaningful: an
    // unknown target would be stored and never applied.
    if let Some(response) = unregistered_doctype(&allow, "allow") {
        return response;
    }
    if let Some(scoped) = &applicable_for
        && let Some(response) = unregistered_doctype(scoped, "applicable_for")
    {
        return response;
    }
    if applicable_for.is_some() && body.apply_to_all_doctypes {
        return invalid(
            "`applicable_for` and `apply_to_all_doctypes` are mutually exclusive; \
             a rule either narrows one DocType or every DocType that links to `allow`",
        );
    }

    // The `user` field is a Link to `User`: the value must be a real document
    // name (a `User.name`, not an email), or the rule would never match the
    // engine's `user.id`.
    match UserStore::new(state.pool.clone())
        .find_by_id(&target_user)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            return error_response(Error::Document(DocumentError::NotFound {
                doctype: "User".to_string(),
                name: target_user,
            }));
        }
        Err(error) => return error_response(error),
    }

    // The store's `BeforeValidate` hook enforces this on a booted server; call
    // the same function here so a store used without the hook still refuses an
    // unhonourable tree rule (and never persists one that would fail refresh).
    if let Err(error) = validate_rule_values(body.hide_descendants, &allow) {
        return error_response(error);
    }

    let rule = UserPermissionRule {
        user: target_user.clone(),
        allow: allow.clone(),
        for_value: for_value.clone(),
        applicable_for,
        apply_to_all_doctypes: body.apply_to_all_doctypes,
        hide_descendants: body.hide_descendants,
        descendants: Vec::new(),
    };
    let store = UserPermissionStore::new(state.pool.clone());
    if let Err(error) = store.init().await {
        return error_response(error);
    }
    if let Err(error) = store.upsert(&rule).await {
        return error_response(error);
    }
    // Publish the new rules before answering: the next engine read must see
    // this row, and a failed refresh must be visible instead of silently
    // leaving the previous snapshot in force.
    if let Err(error) = refresh(&state.pool).await {
        return error_response(error);
    }
    let stored = match store.list_for_user(&target_user).await {
        Ok(rules) => rules
            .iter()
            .find(|stored| {
                stored.allow == allow && stored.for_value == for_value && stored.user == target_user
            })
            .map(UserPermissionRuleView::from_rule),
        Err(error) => return error_response(error),
    };
    // A write that succeeded but cannot be read back reports the submitted
    // rule rather than pretending the write did not happen.
    stored.map_or_else(
        || Json(UserPermissionRuleView::from_rule(&rule)).into_response(),
        |entry| Json(entry).into_response(),
    )
}

/// Delete one rule by its natural key and refresh the snapshot.
pub(super) async fn delete_user_permission(
    State(state): State<Arc<ApiState>>,
    user: AuthenticatedUser,
    Query(query): Query<UserPermissionDeleteQuery>,
) -> Response {
    if !may_manage_user_permissions(&user) {
        return permissions_forbidden("manage user permissions");
    }
    let Some(target_user) = query
        .user
        .as_deref()
        .and_then(|value| required(value, "user"))
    else {
        return invalid("`user` is required");
    };
    let Some(allow) = query
        .allow
        .as_deref()
        .and_then(|value| required(value, "allow"))
    else {
        return invalid("`allow` is required");
    };
    let Some(for_value) = query
        .for_value
        .as_deref()
        .and_then(|value| required(value, "for_value"))
    else {
        return invalid("`for_value` is required");
    };

    let store = UserPermissionStore::new(state.pool.clone());
    if let Err(error) = store.init().await {
        return error_response(error);
    }
    if let Err(error) = store.delete(&target_user, &allow, &for_value).await {
        return error_response(error);
    }
    // A deleted rule must stop restricting immediately; a refresh that fails
    // is reported (the previous snapshot keeps the now-deleted rule, which is
    // restrictive, not permissive).
    match refresh(&state.pool).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error_response(error),
    }
}

#[cfg(test)]
mod tests {
    use super::UserPermissionRuleView;
    use ferris_core::permissions::UserPermissionRule;

    /// The view is the store's rule minus the resolved descendants, and keeps
    /// the natural key (`user`, `allow`, `for_value`) intact.
    /// C2: a role holding `set_user_permissions` on `User Permission` may
    /// manage the rows, while a plain role may not.
    #[test]
    fn the_set_user_permissions_flag_delegates_the_admin_surface() {
        use ferris_auth::User;
        use ferris_auth::middleware::AuthenticatedUser;
        use ferris_core::permissions::{
            Permission, PermissionEngine, Policy, PolicyStatement, Principal, Resource,
            set_global_engine,
        };

        static SERIALISE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = SERIALISE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = ferris_core::permissions::global_engine_ref()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut engine = PermissionEngine::default();
        engine.add_policy(Policy::new(vec![PolicyStatement::allow(
            vec![Principal::role("User Admin")],
            vec![Permission::SetUserPermissions],
            vec![Resource::new("User Permission", "*")],
        )]));
        set_global_engine(engine);

        let mut user = User::system_user("ua@local".into(), "UA".into());
        user.roles = vec!["User Admin".into()];
        assert!(super::may_manage_user_permissions(&AuthenticatedUser(
            user.clone()
        )));
        user.roles = vec!["Reader".into()];
        assert!(!super::may_manage_user_permissions(&AuthenticatedUser(
            user
        )));

        set_global_engine(previous);
    }

    #[test]
    fn the_view_keeps_the_stored_key_and_flags() {
        let rule = UserPermissionRule::new("u1", "Customer", "CUST-A")
            .with_applicable_for("Sales Order")
            .with_hide_descendants(true);
        let view = UserPermissionRuleView::from_rule(&rule);
        assert_eq!(view.user, "u1");
        assert_eq!(view.allow, "Customer");
        assert_eq!(view.for_value, "CUST-A");
        assert_eq!(view.applicable_for.as_deref(), Some("Sales Order"));
        assert!(view.hide_descendants);
        assert!(!view.apply_to_all_doctypes);
    }
}

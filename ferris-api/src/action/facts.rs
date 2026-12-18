//! The facts a `requires`/`visible_if`/`enabled_if` expression may read.
//!
//! The synthetic identifiers come first, then the document's own fields. A bare
//! `can_write` is a fact, and because the grammar only takes `.includes(...)`
//! after `doc.`/`parent.`, the documented member form is
//! `doc.roles.includes('System Manager')` — [`ActionFacts::lookup`] resolves
//! `roles` to the synthetic value before it ever looks at a column.
//! `is_new`/`is_dirty` are always `false` because the server only executes
//! stored rows.

use ferris_core::permissions::{Permission, Resource, check_permission};
use ferris_core::{Result, Value};
use ferris_db::Db;
use ferris_schema::rules::{RuleValue, evaluate, rule_value};

/// The facts a rule expression may read on the server.
///
/// Mirrors the Desk's `ActionFacts`. The fields are exactly the boolean facts
/// the shared contract names; folding them into enums would obscure the
/// wire-facing shape.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct ActionFacts {
    pub roles: String,
    pub custom_permissions: String,
    pub can_read: bool,
    pub can_write: bool,
    pub can_create: bool,
    pub can_delete: bool,
    pub can_submit: bool,
    pub can_cancel: bool,
    pub can_amend: bool,
    pub is_new: bool,
    pub is_dirty: bool,
    pub selection_count: usize,
    pub page: &'static str,
    pub user: String,
}

impl ActionFacts {
    /// The facts for `user` over `doctype` (or over no `DocType` for a global
    /// action, where every `can_*` is `false`: there is nothing to authorize).
    #[must_use]
    pub(super) fn new(
        user: &ferris_core::User,
        doctype: Option<&str>,
        custom_permissions: String,
        selection_count: usize,
        page: &'static str,
    ) -> Self {
        let resource = doctype.map(|doctype| Resource::new("doctype", doctype));
        let can = |permission: Permission| {
            resource
                .as_ref()
                .is_some_and(|resource| check_permission(user, resource, permission))
        };
        Self {
            roles: user.roles.join(","),
            custom_permissions,
            can_read: can(Permission::Read),
            can_write: can(Permission::Write),
            can_create: can(Permission::Create),
            can_delete: can(Permission::Delete),
            can_submit: can(Permission::Submit),
            can_cancel: can(Permission::Cancel),
            can_amend: can(Permission::Amend),
            is_new: false,
            is_dirty: false,
            selection_count,
            page,
            user: user.id.clone(),
        }
    }

    /// Evaluate `expression` against these facts and `document`.
    ///
    /// Fail-closed: an empty expression allows the action, and a malformed one
    /// (or one that asks for a member the language does not define) denies it.
    /// A metadata typo must never turn a guard off.
    #[must_use]
    pub fn allows(&self, expression: Option<&str>, document: &Value) -> bool {
        let Some(expression) = expression.map(str::trim).filter(|text| !text.is_empty()) else {
            return true;
        };
        let lookup = |name: &str| self.lookup(name, document);
        matches!(evaluate(expression, &lookup), Ok(true))
    }

    fn lookup(&self, name: &str, document: &Value) -> Option<RuleValue> {
        match name {
            "roles" => Some(RuleValue::Text(self.roles.clone())),
            "custom_permissions" => Some(RuleValue::Text(self.custom_permissions.clone())),
            "can_read" => Some(RuleValue::Bool(self.can_read)),
            "can_write" => Some(RuleValue::Bool(self.can_write)),
            "can_create" => Some(RuleValue::Bool(self.can_create)),
            "can_delete" => Some(RuleValue::Bool(self.can_delete)),
            "can_submit" => Some(RuleValue::Bool(self.can_submit)),
            "can_cancel" => Some(RuleValue::Bool(self.can_cancel)),
            "can_amend" => Some(RuleValue::Bool(self.can_amend)),
            "is_new" => Some(RuleValue::Bool(self.is_new)),
            "is_dirty" => Some(RuleValue::Bool(self.is_dirty)),
            // The cap is 500, so the cast cannot lose a meaningful digit.
            #[allow(clippy::cast_precision_loss)]
            "selection_count" => Some(RuleValue::Number(self.selection_count as f64)),
            "page" => Some(RuleValue::Text(self.page.to_string())),
            "user" => Some(RuleValue::Text(self.user.clone())),
            field => document.get(field).map(rule_value),
        }
    }
}

pub(super) async fn facts_for(
    pool: &Db,
    user: &ferris_core::User,
    doctype: Option<&str>,
    owner: Option<&str>,
    selection_count: usize,
    page: &'static str,
) -> Result<ActionFacts> {
    let custom_permissions = match doctype {
        Some(doctype) => granted_custom_permissions(pool, user, doctype, owner).await?,
        None => String::new(),
    };
    Ok(ActionFacts::new(
        user,
        doctype,
        custom_permissions,
        selection_count,
        page,
    ))
}

/// The custom permission types `user` holds on `doctype`, comma-separated.
///
/// The list starts from the declared `Permission Type` rows and asks the same
/// `has_custom_permission_on` the permission matrix uses, so a superuser and an
/// `if_owner` rule answer exactly as they do everywhere else.
async fn granted_custom_permissions(
    pool: &Db,
    user: &ferris_core::User,
    doctype: &str,
    owner: Option<&str>,
) -> Result<String> {
    let mut names = Vec::new();
    for permission in crate::doc_meta::permission_types(pool, doctype).await? {
        if crate::authz::has_custom_permission_on(pool, user, doctype, owner, &permission.perm_type)
            .await?
        {
            names.push(permission.perm_type);
        }
    }
    Ok(names.join(","))
}

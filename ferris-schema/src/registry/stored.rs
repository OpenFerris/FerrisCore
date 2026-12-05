//! Stored `DocType` metadata: Actions, Links and Permission Types.
//!
//! Frappe keeps these three as ordinary `DocType` documents (`DocType Action`,
//! `DocType Link`, `Permission Type`) and folds them into the metadata payload.
//! The rows are site data, not compiled metadata, so they are read here — in
//! `ferris-schema`, the crate every consumer already has — instead of in one
//! API layer. The REST endpoint, the SSR bridge and the WASM `data` import then
//! project the same bytes, and a permission row cannot disagree with the
//! payload a Desk renders.
//!
//! Missing tables mean "no rows", never an error: a database that never created
//! its metadata `DocType` documents is a valid empty install. A malformed row is corrupt
//! metadata and fails loudly.

// `ferris_core::Error` is the shared taxonomy; boxing it would make every
// caller match on a Box it never inspects.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;

use ferris_core::permissions::PermissionRule;
use ferris_core::{Error, Result, SerializationError, ValidationError, Value};
use ferris_db::sql::Ident;
use ferris_db::{Db, Stmt};

use crate::contract::meta::{DynCustomPermission, DynDocAction, DynDocLink, DynMeta};
use crate::contract::ui::WidgetParam;

use super::DoctypeMeta;
use crate::CustomizationStore;

const ACTION_TABLE: &str = "tabDocTypeAction";
const LINK_TABLE: &str = "tabDocTypeLink";
const PERMISSION_TYPE_TABLE: &str = "tabPermissionType";
const ACTION_PARAM_DOCTYPE: &str = "Widget Param";

/// The columns each stored-metadata table is read from.
///
/// Columns are the only source of truth (ADR 0001): there is no `data` blob to
/// decode. The lists mirror the `DoctypeMeta` declarations in
/// `crate::doctypes::form_meta`; a column the table does not have is a schema
/// mismatch, not something to paper over.
const ACTION_COLUMNS: &[&str] = &[
    "name",
    "document_type",
    "label",
    "action_type",
    "action",
    "context",
    "target",
    "placement",
    "group",
    "order",
    "icon",
    "variant",
    "description",
    "requires",
    "visible_if",
    "enabled_if",
    "show_disabled",
    "confirm",
    "confirm_message",
    "success_message",
    "refresh",
    "result_view",
    "row_action",
    "hidden",
    "app",
    "managed",
];
const LINK_COLUMNS: &[&str] = &[
    "name",
    "document_type",
    "link_doctype",
    "link_fieldname",
    "table_fieldname",
    "group",
    "hidden",
];
const PERMISSION_TYPE_COLUMNS: &[&str] = &["name", "document_type", "perm_type"];

/// Every row of `table` matching `filter` as a document built from `columns`.
///
/// `filter` is a `WHERE` fragment with `?` placeholders plus its bound values.
/// It is always a compile-time string (never user input); the value is bound,
/// so the query stays parameterised. A filter is what keeps these reads off the
/// whole table: the stored metadata tables are shared by every `DocType`, and
/// only one `DocType`'s rows are ever projected into a payload.
async fn table_rows(
    pool: &Db,
    table: &str,
    columns: &[&str],
    filter: Option<(&str, Vec<Value>)>,
) -> Result<Vec<Value>> {
    if !pool.table_exists(table).await? {
        return Ok(Vec::new());
    }
    let select = columns
        .iter()
        .map(|column| Ident::new(column).map(|ident| ident.quote(pool.dialect())))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join(", ");
    let quoted = Ident::new(table)?.quote(pool.dialect());
    let (sql, params) = match filter {
        Some((predicate, params)) => (
            format!("SELECT {select} FROM {quoted} WHERE {predicate} ORDER BY name"),
            params,
        ),
        None => (
            format!("SELECT {select} FROM {quoted} ORDER BY name"),
            Vec::new(),
        ),
    };
    let rows = pool.fetch_all(&Stmt::new(sql, params)).await?;
    let mut documents = Vec::with_capacity(rows.len());
    for row in rows {
        let mut document = ferris_core::Map::new();
        for column in columns {
            if let Some(text) = row.opt_str(column) {
                document.insert((*column).to_string(), Value::from(text));
            } else if let Some(number) = row.opt_i64(column) {
                document.insert((*column).to_string(), Value::from(number));
            } else if let Some(flag) = row.opt_bool(column) {
                document.insert((*column).to_string(), Value::Bool(flag));
            }
        }
        documents.push(Value::Object(document));
    }
    Ok(documents)
}

/// Every stored row of `table` whose `document_type` is `doctype`.
async fn rows_for(pool: &Db, table: &str, doctype: &str, columns: &[&str]) -> Result<Vec<Value>> {
    table_rows(
        pool,
        table,
        columns,
        Some(("document_type = ?", vec![Value::from(doctype)])),
    )
    .await
}

fn text(value: &Value, field: &str) -> String {
    value
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn optional_text(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn toggle(value: &Value, field: &str) -> bool {
    value.get(field).is_some_and(|value| match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_i64().is_some_and(|n| n != 0),
        Value::Decimal(number) => !number.is_zero(),
        Value::String(text) => text == "1" || text.eq_ignore_ascii_case("true"),
        Value::Null | Value::Array(_) | Value::Object(_) => false,
    })
}

fn integer(value: &Value, field: &str) -> i64 {
    value
        .get(field)
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|raw| raw.trim().parse().ok()))
        })
        .unwrap_or(0)
}

/// `group` (empty first), then `order` ascending, then `label`.
fn sort_actions(actions: &mut [DynDocAction]) {
    actions.sort_by(|left, right| {
        left.group
            .as_deref()
            .unwrap_or("")
            .cmp(right.group.as_deref().unwrap_or(""))
            .then_with(|| left.order.cmp(&right.order))
            .then_with(|| left.label.cmp(&right.label))
    });
}

/// Load the `Widget Param` rows of the given actions, grouped by parent.
///
/// The child table is shared with `Dashboard Widget`, so `parenttype` keeps the
/// two apart and `parent IN (…)` keeps the read to the actions actually being
/// projected. `idx` preserves the authored order; a row without a parameter
/// name is dropped because it cannot be addressed as an argument.
async fn action_params(pool: &Db, parents: &[&str]) -> Result<HashMap<String, Vec<WidgetParam>>> {
    const COLUMNS: &[&str] = &[
        "parent",
        "param_name",
        "label",
        "value_type",
        "default",
        "options",
        "required",
        "description",
        "group",
        "placeholder",
        "depends_on",
        "read_only",
        "hidden",
    ];
    let table = crate::migration::document_table(ACTION_PARAM_DOCTYPE)?;
    if parents.is_empty() || !pool.table_exists(&table).await? {
        return Ok(HashMap::new());
    }
    let select = COLUMNS
        .iter()
        .map(|column| Ident::new(column).map(|ident| ident.quote(pool.dialect())))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join(", ");
    let quoted = Ident::new(&table)?.quote(pool.dialect());
    let placeholders = vec!["?"; parents.len()].join(", ");
    let mut params = Vec::with_capacity(parents.len() + 1);
    params.push(Value::from("DocType Action"));
    params.extend(parents.iter().map(|parent| Value::from(*parent)));
    let rows = pool
        .fetch_all(&Stmt::new(
            format!(
                "SELECT {select} FROM {quoted} WHERE parenttype = ? AND parent IN ({placeholders}) \
                 ORDER BY parent, idx"
            ),
            params,
        ))
        .await?;
    let mut grouped: HashMap<String, Vec<WidgetParam>> = HashMap::new();
    for row in rows {
        let Some(parent) = row.opt_str("parent").filter(|parent| !parent.is_empty()) else {
            continue;
        };
        let name = row
            .opt_str("param_name")
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty());
        let Some(name) = name else {
            continue;
        };

        grouped.entry(parent).or_default().push(WidgetParam {
            name,
            label: clean(row.opt_str("label")),
            value_type: clean(row.opt_str("value_type")).unwrap_or_else(|| "string".to_string()),
            default: clean(row.opt_str("default")),
            options: json_strings(row.opt_str("options")),
            required: row.opt_bool("required").unwrap_or(false),
            description: clean(row.opt_str("description")),
            group: clean(row.opt_str("group")),
            placeholder: clean(row.opt_str("placeholder")),
            depends_on: clean(row.opt_str("depends_on")),
            read_only: row.opt_bool("read_only").unwrap_or(false),
            hidden: row.opt_bool("hidden").unwrap_or(false),
        });
    }
    Ok(grouped)
}

fn action_from_row(row: &Value, params: &mut HashMap<String, Vec<WidgetParam>>) -> DynDocAction {
    let name = text(row, "name");
    let params = params.remove(&name).unwrap_or_default();
    DynDocAction {
        name,
        document_type: text(row, "document_type"),
        label: text(row, "label"),
        action_type: text(row, "action_type"),
        action: text(row, "action"),
        context: text(row, "context"),
        target: text(row, "target"),
        placement: text(row, "placement"),
        group: optional_text(row, "group"),
        order: integer(row, "order"),
        icon: optional_text(row, "icon"),
        variant: text(row, "variant"),
        description: optional_text(row, "description"),
        requires: optional_text(row, "requires"),
        visible_if: optional_text(row, "visible_if"),
        enabled_if: optional_text(row, "enabled_if"),
        show_disabled: toggle(row, "show_disabled"),
        confirm: toggle(row, "confirm"),
        confirm_message: optional_text(row, "confirm_message"),
        params,
        success_message: optional_text(row, "success_message"),
        refresh: text(row, "refresh"),
        result_view: text(row, "result_view"),
        row_action: toggle(row, "row_action"),
        hidden: toggle(row, "hidden"),
        app: optional_text(row, "app"),
        managed: toggle(row, "managed"),
    }
}

/// Trim a stored string and treat empty as absent.
fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// A JSON array of strings; a malformed value yields no options.
fn json_strings(raw: Option<String>) -> Vec<String> {
    raw.and_then(|raw| serde_json::from_str::<Vec<String>>(raw.trim()).ok())
        .unwrap_or_default()
}

async fn load_actions(pool: &Db, filter: Option<(&str, Vec<Value>)>) -> Result<Vec<DynDocAction>> {
    let rows = table_rows(pool, ACTION_TABLE, ACTION_COLUMNS, filter).await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let names: Vec<String> = rows
        .iter()
        .map(|row| text(row, "name"))
        .filter(|name| !name.is_empty())
        .collect();
    let parents: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut params = action_params(pool, &parents).await?;
    let mut actions: Vec<DynDocAction> = rows
        .iter()
        .map(|row| action_from_row(row, &mut params))
        .collect();
    sort_actions(&mut actions);
    Ok(actions)
}

/// The actions declared for `doctype`, in stable display order.
///
/// # Errors
///
/// A malformed stored row, or a database failure while reading the table.
pub async fn doc_actions(pool: &Db, doctype: &str) -> Result<Vec<DynDocAction>> {
    load_actions(
        pool,
        Some(("document_type = ?", vec![Value::from(doctype)])),
    )
    .await
}

/// The global actions (`document_type` empty, `context = Global`).
///
/// A global action is not attached to a `DocType`, so it answers outside any
/// document metadata payload. The order is the same as [`doc_actions`].
///
/// # Errors
///
/// A malformed stored row, or a database failure while reading the table.
pub async fn global_actions(pool: &Db) -> Result<Vec<DynDocAction>> {
    load_actions(
        pool,
        // A row written before the column was populated reads as empty in
        // Rust, so the predicate accepts both spellings of "no document type".
        Some((
            "(document_type = ? OR document_type IS NULL)",
            vec![Value::from("")],
        )),
    )
    .await
}

/// The connections declared for `doctype`, in stable display order.
///
/// # Errors
///
/// A malformed stored row, or a database failure while reading the table.
pub async fn doc_links(pool: &Db, doctype: &str) -> Result<Vec<DynDocLink>> {
    let mut links: Vec<DynDocLink> = rows_for(pool, LINK_TABLE, doctype, LINK_COLUMNS)
        .await?
        .into_iter()
        .map(|row| DynDocLink {
            name: text(&row, "name"),
            link_doctype: text(&row, "link_doctype"),
            link_fieldname: text(&row, "link_fieldname"),
            table_fieldname: optional_text(&row, "table_fieldname"),
            group: optional_text(&row, "group"),
            hidden: toggle(&row, "hidden"),
        })
        .collect();
    links.sort_by(|left, right| {
        left.group
            .cmp(&right.group)
            .then_with(|| left.link_doctype.cmp(&right.link_doctype))
    });
    Ok(links)
}

/// The permission types declared for `doctype`.
///
/// `role` is empty: this is the *declaration*. The assignment to roles lives in
/// `Custom DocPerm.custom_permissions` and is reported by the permission
/// inventory.
///
/// # Errors
///
/// A malformed stored row, or a database failure while reading the table.
pub async fn permission_types(pool: &Db, doctype: &str) -> Result<Vec<DynCustomPermission>> {
    let mut permissions: Vec<DynCustomPermission> = rows_for(
        pool,
        PERMISSION_TYPE_TABLE,
        doctype,
        PERMISSION_TYPE_COLUMNS,
    )
    .await?
    .into_iter()
    .map(|row| DynCustomPermission {
        perm_type: text(&row, "perm_type"),
        role: String::new(),
    })
    .filter(|permission| !permission.perm_type.is_empty())
    .collect();
    permissions.sort_by(|left, right| left.perm_type.cmp(&right.perm_type));
    permissions.dedup_by(|left, right| left.perm_type == right.perm_type);
    Ok(permissions)
}

/// The runtime `DocPerm` rows of one `DocType`, as permission rules.
///
/// `DocPerm` is written by the Role Permission Manager (`ferris-auth`'s
/// `DocPermStore`) and by the generic resource route. Its level-0 rows already
/// reach the runtime policy through the install path; folding them into the
/// effective metadata is what makes a level > 0 row restrict its field too.
/// Before this, a row created by the manager was stored, translated as
/// "untranslated permlevel", and the field check only ever saw the compiled
/// declaration plus `Custom DocPerm`.
///
/// A missing table reads as "no rows": a process that never booted the auth
/// store is a valid empty install, not a metadata failure.
async fn runtime_docperms(pool: &Db, doctype: &str) -> Result<Vec<PermissionRule>> {
    const TABLE: &str = "tabDocPerm";
    if !pool.table_exists(TABLE).await? {
        return Ok(Vec::new());
    }
    let quoted = Ident::new(TABLE)?.quote(pool.dialect());
    let rows = pool
        .fetch_all(&Stmt::new(
            format!("SELECT * FROM {quoted} WHERE doc_type = ? ORDER BY role, permlevel"),
            vec![Value::from(doctype)],
        ))
        .await?;
    let mut rules = Vec::with_capacity(rows.len());
    for row in rows {
        let role = row.opt_str("role").unwrap_or_default().trim().to_string();
        if role.is_empty() {
            continue;
        }
        let flag = |name: &str| row.opt_bool(name).unwrap_or(false);
        let permlevel = row.opt_i64("permlevel").unwrap_or(0);
        let permlevel = u8::try_from(permlevel).map_err(|_| {
            Error::Validation(ValidationError::Invalid(format!(
                "DocPerm permlevel {permlevel} is out of range"
            )))
        })?;
        rules.push(PermissionRule {
            role,
            read: flag("read"),
            write: flag("write"),
            create: flag("create"),
            delete: flag("delete"),
            submit: flag("submit"),
            cancel: flag("cancel"),
            amend: flag("amend"),
            print: flag("print"),
            email: flag("email"),
            share: flag("share"),
            report: flag("report"),
            import: flag("import"),
            export: flag("export"),
            select: flag("select"),
            set_user_permissions: flag("set_user_permissions"),
            permlevel,
            if_owner: flag("if_owner"),
            apply_to_all_doctypes: flag("apply_to_all_doctypes"),
            custom_permissions: Vec::new(),
        });
    }
    Ok(rules)
}

/// Effective metadata for `doctype`: the registry definition with the site's
/// custom fields, property setters, runtime `DocPerm` rows and
/// `Custom DocPerm` overrides applied.
///
/// This is the same merge the REST endpoint and the SSR bridge use. A caller
/// that only needs the compiled shape uses [`super::get_doctype`]; a caller
/// that renders a form or answers a permission question uses this.
///
/// # Errors
///
/// A database failure while loading customizations or overrides, or a malformed
/// stored customization.
pub async fn effective_meta(pool: &Db, doctype: &str) -> Result<Option<DoctypeMeta>> {
    let Some(meta) = super::get_doctype(doctype) else {
        return Ok(None);
    };
    if let Some(cached) = crate::customization::cached_meta(pool.id(), doctype) {
        return Ok(Some(cached));
    }
    let generation = crate::customization::meta_generation(doctype);
    // The DDL ran at boot/migration. This fallback covers a process that never
    // booted the server (a test, an embedder) and is guarded per `Db::id`, so a
    // request no longer pays for `ensure_table`/`ensure_index` on every call.
    crate::customization::ensure_tables(pool).await?;
    let store = CustomizationStore::with_db(pool.clone());
    let mut meta = store.apply(&meta).await?;
    // Runtime rows first, then site overrides: the order the policy install
    // uses, so a `select` Custom DocPerm revokes both the compiled and the
    // persisted rule for its role.
    meta.permissions
        .extend(runtime_docperms(pool, doctype).await?);
    crate::custom_docperm::apply(pool, doctype, &mut meta).await?;
    crate::customization::cache_meta(pool.id(), doctype, generation, &meta);
    Ok(Some(meta))
}

/// Build the complete wire metadata for `meta`: the registry view plus the
/// stored Actions, Links and Permission Types.
///
/// This is the one projection the REST endpoint, the SSR bridge and the WASM
/// `data` import use. A caller that needs the *effective* metadata (with site
/// customizations applied) passes the already-effective `meta`.
///
/// # Errors
///
/// A stored row that cannot be decoded, or a metadata shape that cannot be
/// projected onto the wire contract.
pub async fn dyn_meta(pool: &Db, meta: &DoctypeMeta) -> Result<DynMeta> {
    if let Some(cached) = crate::customization::cached_dyn_meta(pool.id(), &meta.name) {
        return Ok(cached);
    }
    // Read the generation before the loads, so a customization write that lands
    // while they run leaves the stored entry stale instead of freezing it.
    let generation = crate::customization::meta_generation(&meta.name);
    let mut payload = DynMeta::from_serde_meta(meta)
        .map_err(|error| Error::Validation(ValidationError::Invalid(error)))?;
    payload.actions = doc_actions(pool, &meta.name).await?;
    payload.links = doc_links(pool, &meta.name).await?;
    payload.custom_permissions = permission_types(pool, &meta.name).await?;
    crate::customization::cache_dyn_meta(pool.id(), &meta.name, generation, &payload);
    Ok(payload)
}

/// Serialize [`dyn_meta`] as the JSON string the WIT `data` import carries.
///
/// # Errors
///
/// [`dyn_meta`]'s failures, plus a serialization failure.
pub async fn dyn_meta_json(pool: &Db, meta: &DoctypeMeta) -> Result<String> {
    let payload = dyn_meta(pool, meta).await?;
    serde_json::to_string(&payload)
        .map_err(|error| Error::Serialization(SerializationError::Json(error)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(value: serde_json::Value) -> Value {
        serde_json::from_value(value).expect("the fixture is a Value")
    }

    /// C3: a level > 0 row written by the Role Permission Manager (into
    /// `tabDocPerm`) reaches `effective_meta`, so the field check sees it. A
    /// role without the level is refused; the role named by the row is allowed.
    #[tokio::test]
    async fn runtime_docperm_level_rules_reach_the_field_check() {
        use ferris_core::permissions::{Permission, has_permlevel_access};
        use ferris_core::user::User;
        use ferris_db::Stmt;

        let doctype = "C3 PermLevel Doc";
        crate::register_doctype(DoctypeMeta {
            name: doctype.to_string(),
            module: "Test".to_string(),
            fields: vec![crate::FieldMeta::data("secret").permlevel(1)],
            permissions: vec![PermissionRule {
                role: "Reader".into(),
                read: true,
                ..Default::default()
            }],
            ..Default::default()
        });

        let pool = ferris_db::memory_db().await.unwrap();
        pool.execute(&Stmt::new(
            "CREATE TABLE tabDocPerm (\
                 name TEXT PRIMARY KEY, doc_type TEXT, role TEXT, permlevel INTEGER, \
                 read BOOLEAN, write BOOLEAN)",
            Vec::new(),
        ))
        .await
        .unwrap();
        pool.execute(&Stmt::new(
            "INSERT INTO tabDocPerm (name, doc_type, role, permlevel, read, write) \
             VALUES (?, ?, ?, ?, ?, ?)",
            vec![
                Value::from("C3|Auditor|1"),
                Value::from(doctype),
                Value::from("Auditor"),
                Value::from(1_i64),
                Value::Bool(true),
                Value::Bool(false),
            ],
        ))
        .await
        .unwrap();

        let meta = effective_meta(&pool, doctype)
            .await
            .unwrap()
            .expect("the fixture is registered");
        let reader = User {
            roles: vec!["Reader".into()],
            ..User::system_user("reader@local".into(), "Reader".into())
        };
        let auditor = User {
            roles: vec!["Auditor".into()],
            ..User::system_user("auditor@local".into(), "Auditor".into())
        };
        assert!(
            !has_permlevel_access(&meta.permissions, &reader, Permission::Read, 1),
            "the reader has no level-1 row"
        );
        assert!(
            has_permlevel_access(&meta.permissions, &auditor, Permission::Read, 1),
            "the manager-written row must grant the level"
        );
    }

    #[test]
    fn action_fields_default_when_the_stored_row_omits_them() {
        let action: DynDocAction =
            serde_json::from_str(r#"{"name":"alerta.ack"}"#).expect("a partial row parses");
        assert_eq!(action.name, "alerta.ack");
        assert!(action.document_type.is_empty());
        assert!(action.label.is_empty());
        assert_eq!(action.order, 0);
        assert!(action.params.is_empty());
        assert!(!action.show_disabled);
        assert!(!action.confirm);
        assert!(!action.row_action);
        assert!(!action.hidden);
        assert!(!action.managed);
    }

    async fn action_tables(pool: &Db) {
        pool.execute(&Stmt::new(
            "CREATE TABLE tabDocTypeAction (\
                 name TEXT PRIMARY KEY, document_type TEXT, label TEXT, action_type TEXT, \
                 action TEXT, context TEXT, target TEXT, placement TEXT, \"group\" TEXT, \
                 \"order\" INTEGER, icon TEXT, variant TEXT, description TEXT, requires TEXT, \
                 visible_if TEXT, enabled_if TEXT, show_disabled BOOLEAN, confirm BOOLEAN, \
                 confirm_message TEXT, success_message TEXT, refresh TEXT, result_view TEXT, \
                 row_action BOOLEAN, hidden BOOLEAN, app TEXT, managed BOOLEAN)",
            Vec::new(),
        ))
        .await
        .unwrap();
        pool.execute(&Stmt::new(
            "CREATE TABLE tabWidgetParam (\
                 name TEXT PRIMARY KEY, parent TEXT, parenttype TEXT, idx INTEGER, \
                 param_name TEXT, label TEXT, value_type TEXT, \"default\" TEXT, \
                 options TEXT, required BOOLEAN, description TEXT, \"group\" TEXT, \
                 placeholder TEXT, depends_on TEXT, read_only BOOLEAN, hidden BOOLEAN)",
            Vec::new(),
        ))
        .await
        .unwrap();
    }

    async fn insert_action(
        pool: &Db,
        name: &str,
        document_type: &str,
        label: &str,
        group: &str,
        order: i64,
    ) {
        pool.execute(&Stmt::new(
            "INSERT INTO tabDocTypeAction (\
                 name, document_type, label, action_type, action, context, target, \
                 placement, \"group\", \"order\", variant, refresh, result_view, hidden, managed) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                Value::from(name),
                Value::from(document_type),
                Value::from(label),
                Value::from("Server Action"),
                Value::from("alerta.ack"),
                Value::from("Document"),
                Value::from("Document"),
                Value::from("Menu"),
                Value::from(group),
                Value::from(order),
                Value::from("Default"),
                Value::from("Auto"),
                Value::from("Toast"),
                Value::Bool(false),
                Value::Bool(false),
            ],
        ))
        .await
        .unwrap();
    }

    async fn insert_param(
        pool: &Db,
        row: &str,
        parent: &str,
        parenttype: &str,
        idx: i64,
        param_name: &str,
        options: &str,
    ) {
        pool.execute(&Stmt::new(
            "INSERT INTO tabWidgetParam (\
                 name, parent, parenttype, idx, param_name, label, value_type, \"default\", \
                 options, required, description, \"group\", placeholder, depends_on, \
                 read_only, hidden) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                Value::from(row),
                Value::from(parent),
                Value::from(parenttype),
                Value::from(idx),
                Value::from(param_name),
                Value::from(param_name),
                Value::from("string"),
                Value::from(""),
                Value::from(options),
                Value::Bool(true),
                Value::from("Description"),
                Value::from("Group"),
                Value::from("Placeholder"),
                Value::from("doc.status == 'open'"),
                Value::Bool(false),
                Value::Bool(false),
            ],
        ))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn doc_actions_sort_by_group_then_order_and_carry_params() {
        let pool = ferris_db::memory_db().await.unwrap();
        action_tables(&pool).await;
        insert_action(&pool, "a-late", "Alerta", "Zeta", "Group A", 2).await;
        insert_action(&pool, "a-first", "Alerta", "Alfa", "", 5).await;
        insert_action(&pool, "a-early", "Alerta", "Beta", "Group A", 1).await;
        insert_action(&pool, "other", "Otra", "Otra", "", 0).await;
        insert_param(&pool, "p2", "a-late", "DocType Action", 2, "motivo", "").await;
        insert_param(
            &pool,
            "p1",
            "a-late",
            "DocType Action",
            1,
            "nota",
            r#"["uno","dos"]"#,
        )
        .await;
        // Same parent name but a different parenttype: it must not be attached.
        insert_param(&pool, "p3", "a-late", "Dashboard Widget", 1, "foreign", "").await;

        let actions = doc_actions(&pool, "Alerta").await.unwrap();
        let names: Vec<&str> = actions.iter().map(|action| action.name.as_str()).collect();
        assert_eq!(names, ["a-first", "a-early", "a-late"]);

        let late = &actions[2];
        assert_eq!(late.document_type, "Alerta");
        assert_eq!(late.group.as_deref(), Some("Group A"));
        assert_eq!(late.order, 2);
        assert_eq!(late.params.len(), 2, "only DocType Action params attach");
        assert_eq!(late.params[0].name, "nota");
        assert_eq!(late.params[0].options, ["uno", "dos"]);
        assert!(late.params[0].required);
        assert_eq!(late.params[0].description.as_deref(), Some("Description"));
        assert_eq!(late.params[0].group.as_deref(), Some("Group"));
        assert_eq!(late.params[0].placeholder.as_deref(), Some("Placeholder"));
        assert_eq!(
            late.params[0].depends_on.as_deref(),
            Some("doc.status == 'open'")
        );
        assert_eq!(late.params[1].name, "motivo");

        let other = doc_actions(&pool, "Otra").await.unwrap();
        assert_eq!(other.len(), 1);
        assert!(other[0].params.is_empty());
    }

    #[tokio::test]
    async fn global_actions_are_the_rows_without_document_type() {
        let pool = ferris_db::memory_db().await.unwrap();
        action_tables(&pool).await;
        insert_action(&pool, "global-second", "", "Second", "", 1).await;
        insert_action(&pool, "global-first", "", "First", "", 0).await;
        insert_action(&pool, "scoped", "Alerta", "Scoped", "", 0).await;

        let actions = global_actions(&pool).await.unwrap();
        let names: Vec<&str> = actions.iter().map(|action| action.name.as_str()).collect();
        assert_eq!(names, ["global-first", "global-second"]);
        assert!(actions.iter().all(|action| action.document_type.is_empty()));
    }

    #[tokio::test]
    async fn actions_read_as_empty_when_the_tables_do_not_exist() {
        let pool = ferris_db::memory_db().await.unwrap();
        assert!(doc_actions(&pool, "Alerta").await.unwrap().is_empty());
        assert!(global_actions(&pool).await.unwrap().is_empty());
    }

    #[test]
    fn a_toggle_accepts_the_three_wire_spellings_and_rejects_the_rest() {
        for raw in [
            serde_json::json!({"flag": true}),
            serde_json::json!({"flag": 1}),
            serde_json::json!({"flag": "1"}),
            serde_json::json!({"flag": "true"}),
        ] {
            assert!(toggle(&document(raw), "flag"));
        }
        for raw in [
            serde_json::json!({"flag": false}),
            serde_json::json!({"flag": 0}),
            serde_json::json!({"flag": "0"}),
            serde_json::json!({"flag": null}),
            serde_json::json!({}),
        ] {
            assert!(!toggle(&document(raw), "flag"));
        }
    }

    #[tokio::test]
    async fn links_and_permission_types_are_filtered_by_doctype() {
        let pool = ferris_db::memory_db().await.unwrap();
        pool.execute(&Stmt::new(
            "CREATE TABLE tabDocTypeLink (\
                 name TEXT PRIMARY KEY, document_type TEXT, link_doctype TEXT, \
                 link_fieldname TEXT, table_fieldname TEXT, \"group\" TEXT, hidden BOOLEAN)",
            Vec::new(),
        ))
        .await
        .unwrap();
        pool.execute(&Stmt::new(
            "CREATE TABLE tabPermissionType (\
                 name TEXT PRIMARY KEY, document_type TEXT, perm_type TEXT)",
            Vec::new(),
        ))
        .await
        .unwrap();

        for (name, document_type, link_doctype, group) in [
            ("l2", "Alerta", "Zeta", Some("B")),
            ("l1", "Alerta", "Alfa", None),
            ("l3", "Alerta", "Beta", Some("B")),
            ("foreign-link", "Otra", "Alfa", None),
        ] {
            pool.execute(&Stmt::new(
                "INSERT INTO tabDocTypeLink \
                     (name, document_type, link_doctype, link_fieldname, table_fieldname, \
                      \"group\", hidden) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                vec![
                    Value::from(name),
                    Value::from(document_type),
                    Value::from(link_doctype),
                    Value::from("parent"),
                    Value::from("items"),
                    Value::from(group),
                    Value::Bool(false),
                ],
            ))
            .await
            .unwrap();
        }
        for (name, document_type, perm_type) in [
            ("p2", "Alerta", "approve"),
            ("p1", "Alerta", "approve"),
            ("p3", "Alerta", "audit"),
            ("foreign-perm", "Otra", "approve"),
        ] {
            pool.execute(&Stmt::new(
                "INSERT INTO tabPermissionType (name, document_type, perm_type) VALUES (?, ?, ?)",
                vec![
                    Value::from(name),
                    Value::from(document_type),
                    Value::from(perm_type),
                ],
            ))
            .await
            .unwrap();
        }

        let links = doc_links(&pool, "Alerta").await.unwrap();
        let names: Vec<&str> = links.iter().map(|link| link.name.as_str()).collect();
        assert_eq!(names, ["l1", "l3", "l2"]);

        let permissions = permission_types(&pool, "Alerta").await.unwrap();
        let perm_types: Vec<&str> = permissions
            .iter()
            .map(|permission| permission.perm_type.as_str())
            .collect();
        assert_eq!(perm_types, ["approve", "audit"], "deduplicated and sorted");
        assert!(
            permissions
                .iter()
                .all(|permission| permission.role.is_empty())
        );
    }

    #[tokio::test]
    async fn dyn_meta_is_cached_until_a_customization_write_invalidates_it() {
        const DOCTYPE: &str = "C3DynMetaCacheProbe";
        crate::register_doctype(DoctypeMeta::new(DOCTYPE, "Test"));
        let pool = ferris_db::memory_db().await.unwrap();
        action_tables(&pool).await;
        insert_action(&pool, "cache-a", DOCTYPE, "A", "", 0).await;
        let meta = crate::get_doctype(DOCTYPE).expect("the probe is registered");

        let first = dyn_meta(&pool, &meta).await.unwrap();
        assert_eq!(first.actions.len(), 1);

        // Written behind the cache, without an invalidation: the payload still
        // comes from the cache, which is exactly what the generation guards.
        insert_action(&pool, "cache-b", DOCTYPE, "B", "", 1).await;
        let cached = dyn_meta(&pool, &meta).await.unwrap();
        assert_eq!(cached.actions.len(), 1, "the second call is a cache hit");

        // A customization write for the doctype drops the entry, so the next
        // call observes the row that was written in between.
        CustomizationStore::invalidate_meta(DOCTYPE);
        let reloaded = dyn_meta(&pool, &meta).await.unwrap();
        assert_eq!(reloaded.actions.len(), 2, "invalidation reloads the rows");
    }
}

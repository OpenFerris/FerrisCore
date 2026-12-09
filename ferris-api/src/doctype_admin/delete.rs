//! Deleting a runtime `DocType`: the irreversible half of the Desk builder.
//!
//! A compiled declaration is refused because it comes back on the next boot; a
//! custom one is dropped together with its physical table and every metadata row
//! that named it. Two rules make the operation safe:
//!
//! * a `DocType` another declaration still points at (a `Table`/`Link` field, a
//!   declared workspace link) is refused; the operator removes the reference
//!   first, so no page opens a link to a table that is gone; and
//! * a table with documents is refused unless `force = true`, because dropping
//!   it destroys those rows and no metadata cleanup can bring them back.
//!
//! Everything that disappears is listed in [`DeletionReport`], so the Desk (and
//! an operator reading a log) can state the consequences instead of guessing.
#![allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy.

use std::path::Path;

use ferris_core::error::{AuthzError, SchemaError, ValidationError};
use ferris_core::permissions::SYSTEM_MANAGER_ROLE;
use ferris_core::{Error, Result, User, Value};
use ferris_db::sql::Ident;
use ferris_db::{Db, Stmt};
use ferris_document::DocumentEngine;

use super::is_reserved;

/// What [`delete`] removed.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DeletionReport {
    /// The `DocType` that is gone.
    pub doctype: String,
    /// Document rows dropped with the table (`0` when the table was absent).
    pub documents: u64,
    /// Whether [`delete`] had to be called with `force`.
    pub forced: bool,
    /// Metadata rows removed, by table, after the table itself was dropped.
    pub cleared: Vec<String>,
}

/// One metadata table/column pair that names a `DocType`.
struct Cleanup {
    table: &'static str,
    /// `?` is the deleted name.
    condition: &'static str,
    /// How the table is named in [`DeletionReport::cleared`].
    label: &'static str,
}

/// Every row that must disappear with a custom `DocType`.
///
/// The list is intentionally explicit: a table added later does not get cleaned
/// until someone adds it here, and that omission is visible in this array rather
/// than hidden behind a generic cascade. `tabDocType`/`tabDocField` are the
/// stored metadata; the rest are the rows that name a `DocType` directly.
const CLEANUP: &[Cleanup] = &[
    // The stored metadata itself. The DocType row is the registry mirror; its
    // `fields` child table is a real table (`tabDocField`).
    Cleanup {
        table: "tabDocField",
        condition: "parent = ?",
        label: "DocField rows",
    },
    // Customizations that target the DocType. There are two storage shapes:
    // the engine's customization tables (`tab_custom_field`/
    // `tab_property_setter`, the rows `effective_meta` merges) and the DocType
    // tables the Desk can browse (`tabCustomField`/`tabPropertySetter`). Their
    // parent columns are named differently (`doctype`, `dt`, `doc_type`).
    Cleanup {
        table: "tab_custom_field",
        condition: "doctype = ?",
        label: "custom fields",
    },
    Cleanup {
        table: "tabCustomField",
        condition: "dt = ?",
        label: "Custom Field documents",
    },
    Cleanup {
        table: "tab_property_setter",
        condition: "doctype = ?",
        label: "property setters",
    },
    Cleanup {
        table: "tabPropertySetter",
        condition: "doc_type = ?",
        label: "Property Setter documents",
    },
    // Per-doctype form metadata.
    Cleanup {
        table: "tabDocTypeAction",
        condition: "document_type = ?",
        label: "DocType Action rows",
    },
    Cleanup {
        table: "tabDocTypeLink",
        condition: "document_type = ? OR link_doctype = ?",
        label: "DocType Link rows",
    },
    Cleanup {
        table: "tabPermissionType",
        condition: "document_type = ?",
        label: "Permission Type rows",
    },
    Cleanup {
        table: "tabFormTourStep",
        condition: "parent IN (SELECT name FROM tabFormTour WHERE reference_doctype = ?)",
        label: "Form Tour Step rows",
    },
    Cleanup {
        table: "tabFormTour",
        condition: "reference_doctype = ?",
        label: "Form Tour rows",
    },
    // Scripts and form layouts bound to this DocType. They are unusable once
    // its table is gone, so they go with it rather than becoming dead config.
    Cleanup {
        table: "tabClientScript",
        condition: "dt = ?",
        label: "Client Script rows",
    },
    Cleanup {
        table: "tabServerScript",
        condition: "reference_doctype = ?",
        label: "Server Script rows",
    },
    Cleanup {
        table: "tabDocTypeLayout",
        condition: "document_type = ?",
        label: "DocType Layout rows",
    },
    // Permission rows, in both stores: the DocType's own `DocPerm` documents
    // (field `doc_type`) and the site overrides (child `parent`).
    Cleanup {
        table: "tabDocPerm",
        condition: "doc_type = ?",
        label: "DocPerm rows",
    },
    Cleanup {
        table: "tabCustomDocPerm",
        condition: "parent = ?",
        label: "Custom DocPerm rows",
    },
    // Navigation and dashboards reading the DocType as data. A *declared*
    // workspace link is refused before this runs; these are the stored rows.
    Cleanup {
        table: "tabWorkspace",
        condition: "link_type = 'DocType' AND link_to = ?",
        label: "Workspace links",
    },
    Cleanup {
        table: "tabWorkspaceLink",
        condition: "link_type = 'DocType' AND link_to = ?",
        label: "Workspace Link rows",
    },
    Cleanup {
        table: "tabWorkspaceShortcut",
        condition: "type = 'DocType' AND link_to = ?",
        label: "Workspace Shortcut rows",
    },
    Cleanup {
        table: "tabReport",
        condition: "ref_doctype = ?",
        label: "Report rows",
    },
    Cleanup {
        table: "tabDashboardChart",
        condition: "document_type = ?",
        label: "Dashboard Chart rows",
    },
    Cleanup {
        table: "tabNumberCard",
        condition: "document_type = ?",
        label: "Number Card rows",
    },
    Cleanup {
        table: "tabKanbanBoard",
        condition: "doc_type = ?",
        label: "Kanban Board rows",
    },
    Cleanup {
        table: "tabCalendarView",
        condition: "doc_type = ?",
        label: "Calendar View rows",
    },
    // The version chain of the documents the table used to hold. Kept only
    // while `force` dropped real documents; an empty table has none.
    Cleanup {
        table: "tab_version",
        condition: "doctype = ?",
        label: "version history",
    },
    Cleanup {
        table: "tab_version_anchor",
        condition: "doctype = ?",
        label: "version retention anchors",
    },
];

fn require_admin(user: &User) -> Result<()> {
    if user.has_role(SYSTEM_MANAGER_ROLE) {
        return Ok(());
    }
    Err(Error::Authz(AuthzError::PermissionDenied {
        action: "delete doctypes".to_string(),
        resource: "DocType".to_string(),
    }))
}

/// Reject a compiled, reserved or still-referenced `DocType`.
fn ensure_deletable(name: &str) -> Result<()> {
    if is_reserved(name) {
        return Err(Error::Validation(ValidationError::Invalid(format!(
            "`{name}` is a framework-owned DocType and cannot be deleted"
        ))));
    }
    let Some(meta) = ferris_schema::get_doctype(name) else {
        return Err(Error::Schema(SchemaError::DocTypeNotFound(
            name.to_string(),
        )));
    };
    if !meta.custom {
        return Err(Error::Validation(ValidationError::Invalid(format!(
            "`{name}` is declared in code and cannot be deleted at runtime"
        ))));
    }
    Ok(())
}

/// Whether `field.fieldtype` is a reference to `target`.
fn is_reference(fieldtype: &str, options: Option<&str>, target: &str) -> bool {
    matches!(fieldtype, "Table" | "Link" | "Table MultiSelect")
        && options.map(str::trim) == Some(target)
}

/// Collect every registered declaration that points at `target`.
fn registry_references(target: &str) -> Vec<String> {
    let mut references = Vec::new();
    for meta in ferris_schema::list_doctypes_metas() {
        if meta.name == target {
            continue;
        }
        for field in &meta.fields {
            if is_reference(&field.fieldtype, field.options.as_deref(), target) {
                references.push(format!("{}.{}", meta.name, field.fieldname));
            }
        }
    }
    references
}

/// Collect custom fields that point at `target` from either storage shape.
async fn custom_field_references(pool: &Db, target: &str) -> Result<Vec<String>> {
    let mut references = Vec::new();
    // The engine's customization store and the browsable `Custom Field`
    // DocType name their parent differently (`doctype` vs `dt`), so each pair
    // carries its own column.
    for (table, doctype_column) in [("tab_custom_field", "doctype"), ("tabCustomField", "dt")] {
        if !pool.table_exists(table).await? {
            continue;
        }
        let quoted = Ident::new(table)?.quote(pool.dialect());
        let rows = pool
            .fetch_all(&Stmt::raw(format!(
                "SELECT {doctype_column} AS doctype, fieldname, fieldtype, options FROM {quoted}"
            )))
            .await?;
        for row in rows {
            let fieldtype = row.opt_str("fieldtype").unwrap_or_default();
            let options = row.opt_str("options");
            if is_reference(&fieldtype, options.as_deref(), target) {
                let doctype = row.opt_str("doctype").unwrap_or_default();
                let fieldname = row.opt_str("fieldname").unwrap_or_default();
                references.push(format!("{doctype}.{fieldname} (custom field)"));
            }
        }
    }
    Ok(references)
}

/// Declared workspace links (registered in code) that point at `target`.
fn declared_workspace_references(target: &str) -> Vec<String> {
    fn walk(
        workspace: &str,
        items: &[ferris_core::workspaces::WorkspaceItemSpec],
        target: &str,
        out: &mut Vec<String>,
    ) {
        for item in items {
            if item.doctype.as_deref() == Some(target) {
                out.push(format!("workspace `{workspace}`"));
            }
            if !item.children.is_empty() {
                walk(workspace, &item.children, target, out);
            }
        }
    }

    let mut references = Vec::new();
    for workspace in ferris_core::workspaces::registered_workspaces() {
        walk(&workspace.name, &workspace.items, target, &mut references);
    }
    references
}

/// Delete one **custom** `DocType`, its table and its metadata.
///
/// `force` is the operator's confirmation that the documents in the table may be
/// destroyed; without it a non-empty table is a `ValidationError::Constraint`.
///
/// # Errors
///
/// Non-admin caller, an unknown/compiled/reserved name, a name another
/// declaration or workspace still references, a non-empty table without
/// `force`, or a database failure.
pub async fn delete(
    pool: &Db,
    user: &User,
    name: &str,
    force: bool,
    policy_path: Option<&Path>,
) -> Result<DeletionReport> {
    require_admin(user)?;
    // Validates the characters and is what the `DROP TABLE` below quotes.
    let table = ferris_schema::migration::document_table(name)?;
    ensure_deletable(name)?;

    let mut references = registry_references(name);
    references.extend(custom_field_references(pool, name).await?);
    references.extend(declared_workspace_references(name));
    references.sort();
    references.dedup();
    if !references.is_empty() {
        return Err(Error::Validation(ValidationError::Constraint(format!(
            "`{name}` is still referenced by {}; remove the reference before deleting it",
            references.join(", ")
        ))));
    }

    let quoted = Ident::new(&table)?.quote(pool.dialect());
    let table_exists = pool.table_exists(&table).await?;
    let documents = if table_exists {
        pool.count(&Stmt::raw(format!("SELECT 1 FROM {quoted}")))
            .await?
    } else {
        0
    };
    if documents > 0 && !force {
        return Err(Error::Validation(ValidationError::Constraint(format!(
            "`{name}` still holds {documents} document(s); pass ?force=true to drop the table and them"
        ))));
    }

    let engine = DocumentEngine::new(pool.clone());
    if table_exists {
        pool.drop_table(&table).await?;
    }
    engine.forget_table(name)?;

    let name_value = Value::from(name);
    let mut cleared = Vec::new();
    for cleanup in CLEANUP {
        let values = if cleanup.condition.matches('?').count() == 2 {
            vec![name_value.clone(), name_value.clone()]
        } else {
            vec![name_value.clone()]
        };
        let removed = delete_where(pool, cleanup.table, cleanup.condition, values).await?;
        if removed > 0 {
            cleared.push(format!("{} ({removed})", cleanup.label));
        }
    }

    // The stored metadata row is last: while it exists, a failed cleanup leaves
    // the DocType visible and the operator can retry. The registry entry goes
    // before the row so no concurrent request serves metadata whose table is
    // already gone.
    let meta_rows = delete_where(pool, "tabDocType", "name = ?", vec![name_value]).await?;
    if meta_rows > 0 {
        cleared.push(format!("DocType row ({meta_rows})"));
    }
    ferris_schema::unregister_doctype(name);
    ferris_schema::CustomizationStore::invalidate_meta(name);
    ferris_schema::CustomizationStore::invalidate_all_meta();

    // The deleted DocType may have contributed `DocPerm`/`Custom DocPerm`
    // statements; rebuild so a right attached to it cannot survive in the live
    // policy.
    crate::authz::install_policies_with_role_permissions(pool, policy_path).await?;

    Ok(DeletionReport {
        doctype: name.to_string(),
        documents,
        forced: force,
        cleared,
    })
}

/// `DELETE FROM table WHERE condition`, tolerating a table the site never
/// created.
async fn delete_where(pool: &Db, table: &str, condition: &str, values: Vec<Value>) -> Result<u64> {
    if !pool.table_exists(table).await? {
        return Ok(0);
    }
    let quoted = Ident::new(table)?.quote(pool.dialect());
    let affected = pool
        .execute(&Stmt::new(
            format!("DELETE FROM {quoted} WHERE {condition}"),
            values,
        ))
        .await?;
    Ok(affected.rows())
}

#[cfg(test)]
mod tests;

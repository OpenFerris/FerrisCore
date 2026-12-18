//! Link existence checks for the write path.
//!
//! A `Link`/`Dynamic Link`/`Table MultiSelect` value is a reference, and a
//! reference to a row that does not exist is a broken document. The field
//! validator deliberately says nothing about existence (it has no database);
//! this module is the one place that resolves every reference of a document
//! against the database the write will use.
//!
//! The design constraints are:
//!
//! * **one batched query per target `DocType`** — a document with two links to
//!   `Customer` costs one `SELECT`, not two;
//! * **the operation's own connection** — [`WriteSink`] is either the pool or
//!   the batch transaction, so `apply` validates against rows written earlier
//!   in the same transaction;
//! * **no invented SQL for virtual targets** — a Virtual `DocType` owns its rows
//!   and has no `tab…` table; its provider is the only authority on existence.
//!
//! The names are bound as parameters and the target table is quoted through
//! [`q`], so a value or `DocType` name is never interpolated into SQL.

use super::super::{Error, Result, ValidationError, Value, q, table_name};
use super::{DocShape, WriteSink, normalized_fieldtype, virtual_doctype_provider};
use ferris_db::Stmt;
use ferris_schema::FieldMeta;
use std::collections::{BTreeMap, HashSet};

/// One reference value together with the field path that carried it.
struct LinkRef {
    /// `customer`, or `lines[0].item` inside a child table.
    field: String,
    value: String,
}

/// Validate every non-empty Link of `document` against its target `DocType`.
///
/// `shape` is the effective physical shape the write already resolved: it
/// carries the parent's declared columns and each child table's fields, so no
/// metadata query runs here (and none can open a second connection while a
/// batch transaction holds the first).
///
/// A virtual target is skipped: it has no table, and only its provider can
/// answer existence. An empty value is skipped: optional links are routinely
/// cleared (`""`, not `null`), and `reqd` is the rule that decides whether an
/// empty link is allowed.
///
/// # Errors
///
/// [`ValidationError::LinkNotFound`] naming the source `DocType`, field path,
/// target `DocType` and missing value. A malformed `DocType` name is the usual
/// typed identifier error from [`table_name`], never a panic.
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy; boxing it would leak
pub(in crate::engine) async fn validate_links(
    sink: &mut WriteSink<'_>,
    doctype: &str,
    shape: &DocShape,
    document: &Value,
) -> Result<()> {
    let mut references: BTreeMap<String, Vec<LinkRef>> = BTreeMap::new();
    collect_columns(&mut references, &shape.columns, document, None);
    for table in &shape.tables {
        let Some(rows) = document.get(&table.fieldname).and_then(Value::as_array) else {
            continue;
        };
        for (index, row) in rows.iter().enumerate() {
            collect_columns(
                &mut references,
                &table.columns,
                row,
                Some((&table.fieldname, index)),
            );
        }
    }

    for (target, refs) in references {
        if refs.is_empty() || target_is_virtual(&target) {
            continue;
        }
        check_target(sink, doctype, &target, &refs).await?;
    }
    Ok(())
}

/// Collect the Link references of one object (the document or a child row).
fn collect_columns(
    references: &mut BTreeMap<String, Vec<LinkRef>>,
    columns: &[FieldMeta],
    document: &Value,
    child: Option<(&str, usize)>,
) {
    for field in columns {
        let path = match child {
            Some((parent, index)) => format!("{parent}[{index}].{}", field.fieldname),
            None => field.fieldname.clone(),
        };
        match normalized_fieldtype(field) {
            // A singular link: `options` is the target `DocType`. An array on a
            // `Link` field is not the declared shape (the rename path still
            // rewrites the legacy multi-value spelling), so only a string is a
            // reference here; `Table MultiSelect` is the multi-value type.
            "Link" => {
                let target = field_options(field);
                if let (Some(target), Some(value)) =
                    (target, non_empty_string(document, &field.fieldname))
                {
                    if !is_internal_route(&target, value) {
                        push(references, &target, path, value);
                    }
                }
            }
            // `options` names the field that carries the target `DocType`.
            "Dynamic Link" => {
                let target = field_options(field)
                    .and_then(|fieldname| non_empty_string(document, &fieldname));
                if let (Some(target), Some(value)) =
                    (target, non_empty_string(document, &field.fieldname))
                {
                    if !is_internal_route(&target, value) {
                        push(references, target, path, value);
                    }
                }
            }
            "Table MultiSelect" => {
                let Some(target) = field_options(field) else {
                    continue;
                };
                for value in multi_select_values(document.get(&field.fieldname)) {
                    push(references, &target, path.clone(), &value);
                }
            }
            _ => {}
        }
    }
}

/// Whether a `Page` link is really an internal route.
///
/// A `Workspace` projects each declared route as a `Page` link whose
/// `link_to` is the route (for example `/time-dashboard`), because Frappe's
/// `Workspace Link` has no route type. Such a value is not the name of a
/// `Page` document, so resolving it against `tabPage` would reject a perfectly
/// valid workspace. A document name cannot start with `/`, which makes the
/// shape unambiguous.
fn is_internal_route(target: &str, value: &str) -> bool {
    target == "Page" && value.starts_with('/')
}

/// The declared `options` of a Link-like field, trimmed and non-empty.
fn field_options(field: &FieldMeta) -> Option<String> {
    field
        .options
        .as_deref()
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .map(str::to_string)
}

/// A non-empty string value of `field` in `document`.
fn non_empty_string<'a>(document: &'a Value, field: &str) -> Option<&'a str> {
    document
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

/// The names a `Table MultiSelect` holds.
///
/// The wire shape is a JSON array of names; the legacy/persisted spelling can
/// be a JSON string or a comma-separated string, so all three are honoured. An
/// entry that is not a string is ignored here (the fieldtype validator is the
/// place that would reject it); this function only answers "which names were
/// written".
fn multi_select_values(value: Option<&Value>) -> Vec<String> {
    let keep = |names: Vec<String>| -> Vec<String> {
        names
            .into_iter()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect()
    };
    match value {
        Some(Value::Array(items)) => keep(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        ),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Vec::new();
            }
            if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) {
                return keep(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                );
            }
            // The documented legacy shape: `"a, b"`.
            keep(text.split(',').map(str::to_string).collect())
        }
        _ => Vec::new(),
    }
}

fn push(references: &mut BTreeMap<String, Vec<LinkRef>>, target: &str, field: String, value: &str) {
    references
        .entry(target.to_string())
        .or_default()
        .push(LinkRef {
            field,
            value: value.to_string(),
        });
}

/// Whether `target` owns its rows through a provider rather than a `tab…`
/// table, so SQL must not be attempted.
fn target_is_virtual(target: &str) -> bool {
    ferris_schema::get_doctype(target).is_some_and(|meta| meta.is_virtual)
        || virtual_doctype_provider(target).is_some()
}

/// Check every value of one target `DocType` with one query (chunked only when a
/// document carries more names than a backend accepts in an `IN` list).
#[allow(clippy::result_large_err)] // the crate-wide error taxonomy; boxing it would leak
async fn check_target(
    sink: &mut WriteSink<'_>,
    doctype: &str,
    target: &str,
    references: &[LinkRef],
) -> Result<()> {
    let table = table_name(target)?;
    // A target with no table has no rows to resolve. Every registered `DocType`
    // gets its table at boot/migration; an unmigrated target (a test fixture, a
    // half-built install) is therefore "nothing to check yet" rather than a
    // reason to reject every write that points at it. Once the table exists,
    // the check is strict.
    if !sink.table_exists(&table).await? {
        return Ok(());
    }

    // Deduplicate before binding: two fields pointing at the same row are one
    // name in the query, and the error still names the field that carried it.
    let mut unique: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for reference in references {
        if seen.insert(reference.value.as_str()) {
            unique.push(reference.value.clone());
        }
    }

    // SQLite's historical variable ceiling is 999; 800 leaves room for the
    // fixed terms a caller may add. A pathological document is still O(n/800)
    // queries, never one per row.
    let mut found: HashSet<String> = HashSet::new();
    for chunk in unique.chunks(800) {
        let holes = vec!["?"; chunk.len()].join(", ");
        let stmt = Stmt::new(
            format!(
                "SELECT name FROM {} WHERE name IN ({holes})",
                q(sink.dialect(), &table)?
            ),
            chunk.iter().cloned().map(Value::from).collect(),
        );
        for row in sink.fetch_all(&stmt).await? {
            if let Some(name) = row.opt_str("name") {
                found.insert(name);
            }
        }
    }

    for reference in references {
        if !found.contains(&reference.value) {
            return Err(link_not_found(doctype, reference, target));
        }
    }
    Ok(())
}

fn link_not_found(doctype: &str, reference: &LinkRef, target: &str) -> Error {
    Error::Validation(ValidationError::LinkNotFound {
        doctype: doctype.to_string(),
        field: reference.field.clone(),
        target: target.to_string(),
        value: reference.value.clone(),
    })
}

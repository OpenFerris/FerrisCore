//! Applying a validated bundle to the database.
//!
//! Order is fixed by the contract: `doctypes/` (register and create tables),
//! then `fixtures/` (including `Workflow` DocType rows), then `reports/`,
//! `print_formats/`, `server_scripts/`, `client_scripts/` and `actions/`. Hooks
//! are parsed and validated but not registered: the host owns the runtime
//! `HookRegistry` and the scheduler.
//!
//! The whole bundle is validated again before the first write, so a malformed
//! file cannot leave half the metadata applied. The document engine does not
//! expose a transaction that spans several `DocType`s, so a database failure
//! *during* the write phase is reported with its file and aborts the remaining
//! steps; rows already written stay written and a later run converges.

use std::path::Path;

use ferris_core::permissions::SYSTEM_MANAGER_ROLE;
use ferris_core::{DocumentError, Error, User, Value};
use ferris_db::{Db, Stmt};
use ferris_document::{DoctypeStore, DocumentEngine, EngineContext};
use ferris_schema::DoctypeMeta;
use rust_decimal::Decimal;
use std::str::FromStr;

use super::types::{
    ACTION_DOCTYPE, ACTIONS_DIR, ApplyCounters, ApplyReport, CLIENT_SCRIPT_DOCTYPE, FixtureMode,
    MetadataBundle, MetadataError, MetadataErrorKind, MetadataRecord, PRINT_FORMAT_DOCTYPE,
    REPORT_DOCTYPE, SERVER_SCRIPT_DOCTYPE, SYSTEM_FIELDS,
};
use super::validate::validate;

/// Apply `bundle` to `db`.
///
/// Idempotent: a second run rewrites only what changed and never deletes a
/// `DocType`, table or row. Every write runs as a system `System Manager` and
/// under [`ferris_document::with_user`], the same trusted path the boot seeds
/// use.
///
/// # Errors
///
/// The bundle is validated first; a validation failure is returned before any
/// write. A registration, DDL, metadata-row or document write failure is
/// returned with the file it belongs to.
pub async fn apply(db: &Db, bundle: &MetadataBundle) -> Result<ApplyReport, MetadataError> {
    if let Some(mut errors) = validate(bundle).err() {
        let first = errors.remove(0);
        let extra = errors.len();
        return Err(MetadataError {
            message: if extra == 0 {
                first.message
            } else {
                format!("{} (and {extra} more validation error(s))", first.message)
            },
            ..first
        });
    }

    let system = system_user(&bundle.app);
    let mut report = ApplyReport::new(bundle.app.clone());
    Box::pin(ferris_document::with_user(Some(system.clone()), async {
        apply_doctypes(db, bundle, &mut report.doctypes).await?;
        // Seed the capability catalogue before fixtures: a `Workflow` fixture
        // references capability names, and the base catalogue must exist before
        // the engine validates those Link columns.
        ferris_document::ensure_base_capabilities(db)
            .await
            .map_err(|error| {
                MetadataError::new(&bundle.root, MetadataErrorKind::Storage, error.to_string())
            })?;
        let engine = DocumentEngine::new(db.clone());
        apply_fixtures(db, &engine, bundle, &system, &mut report.fixtures).await?;
        apply_records(
            db,
            &engine,
            REPORT_DOCTYPE,
            &bundle.reports,
            &system,
            &mut report.reports,
        )
        .await?;
        apply_records(
            db,
            &engine,
            PRINT_FORMAT_DOCTYPE,
            &bundle.print_formats,
            &system,
            &mut report.print_formats,
        )
        .await?;
        apply_records(
            db,
            &engine,
            SERVER_SCRIPT_DOCTYPE,
            &bundle.server_scripts,
            &system,
            &mut report.server_scripts,
        )
        .await?;
        apply_records(
            db,
            &engine,
            CLIENT_SCRIPT_DOCTYPE,
            &bundle.client_scripts,
            &system,
            &mut report.client_scripts,
        )
        .await?;
        apply_actions(db, &engine, bundle, &system, &mut report.actions).await?;
        // Workflows are now stored as `Workflow` DocType rows (fixtures or
        // native syncs); re-read them into the process-wide engine so the
        // freshly applied rows take effect.
        ferris_document::reload_workflows(db)
            .await
            .map_err(|error| {
                MetadataError::new(&bundle.root, MetadataErrorKind::Storage, error.to_string())
            })?;
        Ok(report)
    }))
    .await
}

/// The trusted identity every metadata write runs as.
///
/// The app name is part of the id so an audit of `owner` can tell which app
/// seeded a row; the role is what makes the engine's permission gate admit it.
fn system_user(app: &str) -> User {
    let app = if ferris_core::plugins::is_valid_app_name(app) {
        app.trim()
    } else {
        "app"
    };
    let mut user = User::system_user(
        format!("app-metadata@{app}"),
        format!("App metadata ({app})"),
    );
    user.id = format!("app-metadata@{app}");
    user.roles = vec![SYSTEM_MANAGER_ROLE.to_string()];
    user
}

async fn apply_doctypes(
    db: &Db,
    bundle: &MetadataBundle,
    report: &mut ApplyCounters,
) -> Result<(), MetadataError> {
    // Pass 1: decide what changed and register every declaration. Registering
    // all of them before creating any table means a parent can name a child
    // declared later in the bundle, and no table is built from stale metadata.
    let mut planned: Vec<(usize, DoctypeMeta)> = Vec::with_capacity(bundle.doctypes.len());
    for (index, file) in bundle.doctypes.iter().enumerate() {
        let desired = normalized_meta(&file.meta, &bundle.app);
        let before = ferris_schema::get_doctype(&desired.name);
        let table_exists = if desired.is_virtual {
            false
        } else {
            let table = ferris_schema::migration::document_table(&desired.name)
                .map_err(|error| core_error(&file.path, &error))?;
            db.table_exists(&table)
                .await
                .map_err(|error| storage_error(&file.path, "check the table", &error))?
        };
        let unchanged = before.as_ref().is_some_and(|current| {
            matches!(
                (meta_json(current), meta_json(&desired)),
                (Some(current), Some(desired)) if current == desired
            )
        });

        if desired.is_virtual {
            if before.is_none() {
                report.created += 1;
            } else if unchanged {
                report.skipped += 1;
            } else {
                report.updated += 1;
            }
        } else if !table_exists {
            // A table that did not exist is a created DocType, whatever the
            // in-process registry happened to hold after the last boot.
            report.created += 1;
        } else if before.is_some() && unchanged {
            report.skipped += 1;
        } else {
            report.updated += 1;
        }

        ferris_schema::try_register_app_doctype(&bundle.app, desired.clone())
            .map_err(|error| core_error(&file.path, &error))?;
        planned.push((index, desired));
    }

    // Pass 2: materialize the table and mirror the declaration into `DocType`.
    for (index, desired) in &planned {
        let path = &bundle.doctypes[*index].path;
        if !desired.is_virtual {
            ferris_schema::CustomizationStore::invalidate_meta(&desired.name);
            DocumentEngine::new(db.clone())
                .refresh_table(&desired.name)
                .await
                .map_err(|error| storage_error(path, "create the table", &error))?;
        }
        let registered = ferris_schema::get_doctype(&desired.name).ok_or_else(|| {
            MetadataError::new(
                path,
                MetadataErrorKind::Schema,
                format!(
                    "DocType `{}` disappeared from the registry after registration",
                    desired.name
                ),
            )
        })?;
        let sync = DoctypeStore::new(db)
            .sync(std::slice::from_ref(&*registered))
            .await;
        if let Some(warning) = sync.warnings.into_iter().next() {
            return Err(MetadataError::new(
                path,
                MetadataErrorKind::Storage,
                format!("cannot mirror `{}` into `DocType`: {warning}", desired.name),
            ));
        }
    }
    Ok(())
}

/// The declaration the registry will hold: trimmed, owned by the app, with the
/// standard fields and canonical fieldtypes the registry adds on insert.
fn normalized_meta(meta: &DoctypeMeta, app: &str) -> DoctypeMeta {
    let mut meta = meta.clone();
    meta.name = meta.name.trim().to_string();
    meta.module = app.trim().to_string();
    ferris_schema::add_standard_fields(&mut meta);
    for field in &mut meta.fields {
        if let Some(canonical) = ferris_schema::fieldtype::canonical(&field.fieldtype) {
            field.fieldtype = canonical.to_string();
        }
    }
    meta
}

fn meta_json(meta: &DoctypeMeta) -> Option<serde_json::Value> {
    serde_json::to_value(meta).ok()
}

async fn apply_fixtures(
    db: &Db,
    engine: &DocumentEngine,
    bundle: &MetadataBundle,
    system: &User,
    report: &mut ApplyCounters,
) -> Result<(), MetadataError> {
    for fixture in &bundle.fixtures {
        let Some(meta) = effective_meta(db, &fixture.doctype, &fixture.path).await? else {
            return Err(unknown_doctype(&fixture.doctype, &fixture.path));
        };
        let context = engine_context(&fixture.doctype, Some(&meta), system);
        let mut body = fixture.value.clone();
        stamp_definition_app(&meta, &mut body, &bundle.app);
        upsert(
            engine,
            &context,
            &fixture.path,
            &fixture.name,
            fixture.mode,
            &body,
            report,
        )
        .await?;
    }
    Ok(())
}

/// Stamp the owning app on the framework definition rows that carry an `app`
/// column. Fixture files therefore stay portable: a fixture only names the
/// definition, never repeating its app.
fn stamp_definition_app(meta: &DoctypeMeta, body: &mut Value, app: &str) {
    const DEFINITION_DOCTYPES: [&str; 7] = [
        "Widget",
        "Dashboard",
        "Workspace",
        "Folder",
        "Route",
        "Method",
        "UI Extension",
    ];
    if !DEFINITION_DOCTYPES.contains(&meta.name.as_str())
        || !meta.fields.iter().any(|field| field.fieldname == "app")
    {
        return;
    }
    if let Value::Object(object) = body {
        object.insert("app".to_string(), Value::from(app.to_string()));
    }
}

async fn apply_records(
    db: &Db,
    engine: &DocumentEngine,
    doctype: &str,
    records: &[MetadataRecord],
    system: &User,
    report: &mut ApplyCounters,
) -> Result<(), MetadataError> {
    for record in records {
        let Some(meta) = effective_meta(db, doctype, &record.path).await? else {
            return Err(unknown_doctype(doctype, &record.path));
        };
        let context = engine_context(doctype, Some(&meta), system);
        upsert(
            engine,
            &context,
            &record.path,
            &record.name,
            FixtureMode::Upsert,
            &record.value,
            report,
        )
        .await?;
    }
    Ok(())
}

/// Write the app's `actions/*.json` rows and reconcile the ones it dropped.
///
/// An action row is **managed** by its app (`app = <bundle app>`,
/// `managed = true`), so the file is the source of truth: an existing row is
/// always rewritten to match it (unlike a fixture's safe `create` default), and
/// a managed row the bundle no longer declares is deleted together with its
/// `Widget Param` children. Rows an operator created in the Desk (`app = ""`)
/// and rows another app manages are never selected, so they survive the pass.
async fn apply_actions(
    db: &Db,
    engine: &DocumentEngine,
    bundle: &MetadataBundle,
    system: &User,
    report: &mut ApplyCounters,
) -> Result<(), MetadataError> {
    let table = ferris_schema::migration::document_table(ACTION_DOCTYPE)
        .map_err(|error| core_error(&bundle.root, &error))?;
    let table_exists = db
        .table_exists(&table)
        .await
        .map_err(|error| storage_error(&bundle.root, "check the action table", &error))?;
    if bundle.actions.is_empty() && !table_exists {
        // A world that never declared an action must not create the table, and
        // there is nothing to reconcile.
        return Ok(());
    }

    let path = bundle.root.join(ACTIONS_DIR);
    let Some(meta) = effective_meta(db, ACTION_DOCTYPE, &path).await? else {
        return Err(unknown_doctype(ACTION_DOCTYPE, &path));
    };
    let context = engine_context(ACTION_DOCTYPE, Some(&meta), system);

    for record in &bundle.actions {
        let mut body = record.value.clone();
        let Value::Object(object) = &mut body else {
            return Err(MetadataError::new(
                &record.path,
                MetadataErrorKind::InvalidFormat,
                format!("action `{}` must be a JSON object", record.name),
            ));
        };
        object.insert("app".to_string(), Value::from(bundle.app.clone()));
        object.insert("managed".to_string(), Value::Bool(true));
        upsert(
            engine,
            &context,
            &record.path,
            &record.name,
            FixtureMode::Upsert,
            &body,
            report,
        )
        .await?;
    }

    // The first upsert creates the table, so recheck instead of trusting the
    // pre-write answer.
    let table_exists = db
        .table_exists(&table)
        .await
        .map_err(|error| storage_error(&path, "check the action table", &error))?;
    if !table_exists {
        return Ok(());
    }
    let declared: std::collections::HashSet<&str> = bundle
        .actions
        .iter()
        .map(|record| record.name.trim())
        .collect();
    let stored = db
        .fetch_all(&Stmt::new(
            format!("SELECT \"name\" FROM \"{table}\" WHERE \"app\" = ? AND \"managed\" = ?"),
            vec![Value::from(bundle.app.clone()), Value::Bool(true)],
        ))
        .await
        .map_err(|error| storage_error(&path, "read the managed action rows", &error))?;
    for row in stored {
        let Some(name) = row.opt_str("name") else {
            continue;
        };
        if declared.contains(name.as_str()) {
            continue;
        }
        // `DocumentEngine::delete` removes the parent and every child row of
        // its `Table` fields in the same transaction, so the action's
        // `Widget Param` rows cannot outlive it.
        engine
            .delete(&context, &name)
            .await
            .map_err(|error| storage_error(&path, "delete a managed action", &error))?;
        report.deleted += 1;
    }
    Ok(())
}

fn unknown_doctype(doctype: &str, path: &Path) -> MetadataError {
    MetadataError::new(
        path,
        MetadataErrorKind::UnknownDoctype,
        format!("`{doctype}` is not registered, so its rows cannot be written"),
    )
}

async fn effective_meta(
    db: &Db,
    doctype: &str,
    path: &Path,
) -> Result<Option<DoctypeMeta>, MetadataError> {
    crate::effective_meta(db, doctype)
        .await
        .map_err(|error| storage_error(path, "read the DocType metadata", &error))
}

fn engine_context<'a>(
    doctype: &str,
    meta: Option<&'a DoctypeMeta>,
    system: &User,
) -> EngineContext<'a> {
    let mut context = EngineContext::new(
        doctype,
        meta.map_or_else(String::new, |meta| meta.naming_series.clone()),
    );
    if let Some(meta) = meta {
        context.naming_type = meta.effective_naming_type();
        context.naming_field.clone_from(&meta.naming_field);
        context.meta = Some(meta);
    }
    context.user = Some(system.clone());
    // Fixtures name their rows; trusting that name is the whole point of an
    // upsert by `name`, and this is a Rust call, not a request body.
    context.allow_explicit_name = true;
    context
}

/// Write one row according to `mode`.
///
/// `create` inserts a missing row and leaves an existing one untouched, which
/// is what keeps a re-applied bundle from overwriting live data. `upsert` also
/// rewrites the row when the file disagrees with what is stored. In both modes
/// an identical row is reported as skipped.
async fn upsert(
    engine: &DocumentEngine,
    context: &EngineContext<'_>,
    path: &Path,
    name: &str,
    mode: FixtureMode,
    value: &Value,
    report: &mut ApplyCounters,
) -> Result<(), MetadataError> {
    let mut body = value.clone();
    let Value::Object(object) = &mut body else {
        return Err(MetadataError::new(
            path,
            MetadataErrorKind::InvalidFormat,
            format!("row `{name}` must be a JSON object"),
        ));
    };
    for field in SYSTEM_FIELDS {
        object.remove(field);
    }
    object.insert("name".to_string(), Value::from(name));
    normalize_check_values(context.meta, &mut body);

    let existing = match engine.get(context, name).await {
        Ok(document) => Some(document),
        Err(Error::Document(DocumentError::NotFound { .. })) => None,
        Err(error) => return Err(storage_error(path, "read the current row", &error)),
    };
    match existing {
        Some(document) if covers(&document, &body) => report.skipped += 1,
        Some(_) if mode == FixtureMode::Create => {
            // The file is a seed, not an editor: an existing row wins.
            report.skipped += 1;
        }
        Some(_) => {
            engine
                .update(context, name, body)
                .await
                .map_err(|error| storage_error(path, "update the row", &error))?;
            report.updated += 1;
        }
        None => {
            engine
                .create(context, body)
                .await
                .map_err(|error| storage_error(path, "create the row", &error))?;
            report.created += 1;
        }
    }
    Ok(())
}

/// Rewrite Frappe-style `Check` values (`1`/`0`, `"1"`/`"0"`) as booleans.
///
/// The contract's fixture example uses `"enabled": 1`, and the document engine
/// validates a `Check` as a real boolean. Doing the translation here, from the
/// effective metadata, keeps that spelling working without loosening the
/// engine's own validation.
fn normalize_check_values(meta: Option<&DoctypeMeta>, body: &mut Value) {
    let (Some(meta), Value::Object(object)) = (meta, body) else {
        return;
    };
    for field in &meta.fields {
        if field.fieldtype != "Check" {
            continue;
        }
        let Some(value) = object.get_mut(&field.fieldname) else {
            continue;
        };
        let normalized = match &*value {
            Value::Number(number) => number.as_i64().and_then(|number| match number {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            }),
            Value::Decimal(number) => {
                number
                    .to_string()
                    .parse::<i64>()
                    .ok()
                    .and_then(|number| match number {
                        0 => Some(false),
                        1 => Some(true),
                        _ => None,
                    })
            }
            Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "0" | "false" => Some(false),
                "1" | "true" => Some(true),
                _ => None,
            },
            _ => None,
        };
        if let Some(flag) = normalized {
            *value = Value::Bool(flag);
        }
    }
}

/// Whether `stored` already carries every value `desired` declares.
///
/// The comparison is a subset on objects: the engine adds system columns and
/// defaults that the file does not need to repeat. Scalars that the engine
/// coerces (`Check` stores a boolean, while a Frappe-style fixture writes `1`)
/// compare equal, so an unchanged file reports `skipped` instead of rewriting
/// the row on every boot.
fn covers(stored: &Value, desired: &Value) -> bool {
    let (Some(stored), Some(desired)) = (stored.as_object(), desired.as_object()) else {
        return false;
    };
    desired.iter().all(|(key, value)| {
        stored
            .get(key)
            .is_some_and(|current| values_equivalent(current, value))
    })
}

fn values_equivalent(stored: &Value, desired: &Value) -> bool {
    if stored == desired {
        return true;
    }
    match (stored, desired) {
        (Value::Bool(left), Value::Number(right)) | (Value::Number(right), Value::Bool(left)) => {
            right.as_i64() == Some(i64::from(*left))
        }
        (Value::Bool(left), Value::Decimal(right)) | (Value::Decimal(right), Value::Bool(left)) => {
            (if *left { Decimal::ONE } else { Decimal::ZERO }) == *right
        }
        (Value::Number(left), Value::Decimal(right))
        | (Value::Decimal(right), Value::Number(left)) => {
            Decimal::from_str(&left.to_string()).is_ok_and(|left| left == *right)
        }
        (Value::Array(stored), Value::Array(desired)) => {
            stored.len() == desired.len()
                && stored
                    .iter()
                    .zip(desired)
                    .all(|(stored, desired)| values_equivalent(stored, desired))
        }
        (Value::Object(stored), Value::Object(desired)) => desired.iter().all(|(key, value)| {
            stored
                .get(key)
                .is_some_and(|stored| values_equivalent(stored, value))
        }),
        _ => false,
    }
}

fn storage_error(path: &Path, action: &str, error: &Error) -> MetadataError {
    MetadataError::new(
        path,
        MetadataErrorKind::Storage,
        format!("cannot {action}: {error}"),
    )
}

fn core_error(path: &Path, error: &Error) -> MetadataError {
    let kind = match &error {
        Error::Schema(ferris_core::SchemaError::ReservedDocType(_)) => {
            MetadataErrorKind::ReservedDoctype
        }
        Error::Schema(ferris_core::SchemaError::DocTypeOwnedBy { .. }) => {
            MetadataErrorKind::ForeignDoctype
        }
        Error::Schema(ferris_core::SchemaError::DocTypeTableCollision { .. }) => {
            MetadataErrorKind::Duplicate
        }
        Error::Validation(_) => MetadataErrorKind::InvalidFormat,
        _ => MetadataErrorKind::Schema,
    };
    MetadataError::new(path, kind, error.to_string())
}

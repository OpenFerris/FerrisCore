//! Validating a bundle before anything is registered or written.
//!
//! Every check is collected: the operator gets the whole list, each entry
//! carrying the file that has to change. The registry-dependent checks (reserved
//! names, another app's `DocType`, table collisions) run against the live
//! `ferris-schema` registry, which is why the caller must register the framework
//! `DocTypes` first.
//!
//! Order matters for a stored install: call this (and [`super::apply`]) before
//! `ferris_document::DoctypeStore::load_into_registry`, which registers a stored
//! `DocType` under the framework origin. Once a name is a framework origin the
//! registry refuses an app declaration of it, so loading first would make every
//! app bundle look reserved on the next boot.

use std::collections::{HashMap, HashSet};

use ferris_core::{Error, HookPoint, SchemaError, ValidationError, Value};

use super::types::{
    ACTION_DOCTYPE, CLIENT_SCRIPT_DOCTYPE, DocEvents, MetadataBundle, MetadataError,
    MetadataErrorKind, PRINT_FORMAT_DOCTYPE, PatchHooks, REPORT_DOCTYPE, SERVER_SCRIPT_DOCTYPE,
    SchedulerHooks,
};

/// The values `DocType Action.action_type` accepts.
const ACTION_TYPES: [&str; 3] = ["Server Action", "Route", "Widget"];
/// The values `DocType Action.context` accepts.
const ACTION_CONTEXTS: [&str; 4] = ["Document", "Collection", "Document + Collection", "Global"];
/// The values `DocType Action.target` accepts.
const ACTION_TARGETS: [&str; 4] = ["Document", "Selection", "Query", "None"];
/// The values `DocType Action.placement` accepts.
const ACTION_PLACEMENTS: [&str; 4] = ["Menu", "Toolbar", "Primary", "Button"];
/// The values `DocType Action.variant` accepts.
const ACTION_VARIANTS: [&str; 3] = ["Default", "Primary", "Danger"];
/// The values `DocType Action.refresh` accepts.
const ACTION_REFRESH: [&str; 4] = ["Auto", "Document", "List", "None"];
/// The values `DocType Action.result_view` accepts.
const ACTION_RESULT_VIEWS: [&str; 3] = ["Toast", "Dialog", "None"];

/// Validate `bundle` against the contract and the live registry.
///
/// Returns every problem found, not only the first. Nothing is registered,
/// created or written: [`super::apply`] calls this again before its first write,
/// so a bundle that fails here cannot leave metadata behind.
///
/// # Errors
///
/// A `Vec` with one [`MetadataError`] per problem.
pub fn validate(bundle: &MetadataBundle) -> Result<(), Vec<MetadataError>> {
    let mut errors = Vec::new();
    let app_valid = validate_app_name(bundle, &mut errors);
    validate_doctypes(bundle, app_valid, &mut errors);
    validate_fixtures(bundle, &mut errors);
    validate_hooks(bundle, &mut errors);
    validate_rows(&bundle.reports, REPORT_DOCTYPE, "reports", &mut errors);
    validate_rows(
        &bundle.print_formats,
        PRINT_FORMAT_DOCTYPE,
        "print_formats",
        &mut errors,
    );
    validate_rows(
        &bundle.server_scripts,
        SERVER_SCRIPT_DOCTYPE,
        "server_scripts",
        &mut errors,
    );
    validate_rows(
        &bundle.client_scripts,
        CLIENT_SCRIPT_DOCTYPE,
        "client_scripts",
        &mut errors,
    );
    validate_actions(bundle, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_app_name(bundle: &MetadataBundle, errors: &mut Vec<MetadataError>) -> bool {
    let app = bundle.app.trim();
    if !ferris_core::plugins::is_valid_app_name(app) {
        errors.push(MetadataError::new(
            &bundle.root,
            MetadataErrorKind::InvalidFormat,
            format!(
                "`{}` is not a valid app name: use letters, digits, `-` or `_` (at most 64 characters)",
                bundle.app
            ),
        ));
        return false;
    }
    true
}

fn validate_doctypes(bundle: &MetadataBundle, app_valid: bool, errors: &mut Vec<MetadataError>) {
    let mut by_name: HashMap<String, std::path::PathBuf> = HashMap::new();
    let mut by_table: HashMap<String, String> = HashMap::new();
    for file in &bundle.doctypes {
        let name = file.meta.name.trim();
        if name.is_empty() {
            errors.push(MetadataError::new(
                &file.path,
                MetadataErrorKind::MissingName,
                "a DocType declaration needs a non-empty `name`",
            ));
            continue;
        }
        if let Some(first) = by_name.insert(name.to_string(), file.path.clone()) {
            errors.push(MetadataError::new(
                &file.path,
                MetadataErrorKind::Duplicate,
                format!(
                    "DocType `{name}` is declared twice; the first declaration is in {}",
                    first.display()
                ),
            ));
            continue;
        }
        match ferris_schema::migration::document_table(name) {
            Ok(table) => {
                let key = table.to_ascii_lowercase();
                if let Some(other) = by_table.insert(key, name.to_string())
                    && other != name
                {
                    errors.push(MetadataError::new(
                        &file.path,
                        MetadataErrorKind::Duplicate,
                        format!(
                            "DocTypes `{other}` and `{name}` map to the same physical table `{table}`"
                        ),
                    ));
                }
            }
            Err(error) => errors.push(MetadataError::new(
                &file.path,
                MetadataErrorKind::InvalidFormat,
                format!("DocType `{name}` has an unusable name: {error}"),
            )),
        }
        if app_valid
            && let Err(error) = ferris_schema::validate_app_doctype(&bundle.app, &file.meta)
        {
            errors.push(core_error(&file.path, &error));
        }
    }
}

fn validate_fixtures(bundle: &MetadataBundle, errors: &mut Vec<MetadataError>) {
    let mut seen: HashMap<(String, String), std::path::PathBuf> = HashMap::new();
    for fixture in &bundle.fixtures {
        let doctype = fixture.doctype.trim();
        if !known_doctype(doctype, bundle) {
            errors.push(MetadataError::new(
                &fixture.path,
                MetadataErrorKind::UnknownDoctype,
                format!(
                    "fixture `{}` targets `{doctype}`, which is neither declared by this app nor registered",
                    fixture.name
                ),
            ));
        }
        if fixture.name.trim().is_empty() {
            errors.push(MetadataError::new(
                &fixture.path,
                MetadataErrorKind::MissingName,
                "a fixture needs a non-empty `name`",
            ));
            continue;
        }
        let key = (doctype.to_string(), fixture.name.trim().to_string());
        if let Some(first) = seen.insert(key, fixture.path.clone()) {
            errors.push(MetadataError::new(
                &fixture.path,
                MetadataErrorKind::Duplicate,
                format!(
                    "fixture `{}` of `{doctype}` is declared twice; the first declaration is in {}",
                    fixture.name,
                    first.display()
                ),
            ));
        }
    }
}

fn validate_hooks(bundle: &MetadataBundle, errors: &mut Vec<MetadataError>) {
    let Some(hooks) = &bundle.hooks else {
        return;
    };
    let path = bundle.hooks_path();
    validate_doc_events(bundle, &hooks.doc_events, &path, errors);
    validate_scheduler(&hooks.scheduler, &path, errors);
    validate_patches(bundle, &hooks.patch, &path, errors);
}

fn validate_doc_events(
    bundle: &MetadataBundle,
    events: &DocEvents,
    path: &std::path::Path,
    errors: &mut Vec<MetadataError>,
) {
    for (doctype, handlers_by_event) in events {
        let doctype = doctype.trim();
        if !known_doctype(doctype, bundle) {
            errors.push(MetadataError::new(
                path,
                MetadataErrorKind::UnknownDoctype,
                format!("`doc_events` names `{doctype}`, which is not a registered DocType"),
            ));
        }
        for (event, handlers) in handlers_by_event {
            if parse_hook_point(event).is_none() {
                errors.push(MetadataError::new(
                    path,
                    MetadataErrorKind::InvalidHook,
                    format!("`{event}` is not a HookPoint event of `{doctype}`"),
                ));
            }
            for handler in handlers {
                if let Err(message) = validate_handler(handler, true) {
                    errors.push(MetadataError::new(
                        path,
                        MetadataErrorKind::InvalidHandler,
                        format!("handler for `{doctype}.{event}`: {message}"),
                    ));
                }
            }
        }
    }
}

fn validate_scheduler(
    scheduler: &SchedulerHooks,
    path: &std::path::Path,
    errors: &mut Vec<MetadataError>,
) {
    for (cadence, jobs) in scheduler {
        if !valid_schedule_key(cadence) {
            errors.push(MetadataError::new(
                path,
                MetadataErrorKind::InvalidHook,
                format!(
                    "`{cadence}` is neither a fixed cadence (all, hourly, daily, weekly, monthly, yearly) nor a cron expression"
                ),
            ));
        }
        for job in jobs {
            if let Err(message) = validate_handler(job, false) {
                errors.push(MetadataError::new(
                    path,
                    MetadataErrorKind::InvalidHandler,
                    format!("scheduler handler `{job}` for `{cadence}`: {message}"),
                ));
            }
        }
    }
}

fn validate_patches(
    bundle: &MetadataBundle,
    patches: &PatchHooks,
    path: &std::path::Path,
    errors: &mut Vec<MetadataError>,
) {
    for (doctype, handlers) in patches {
        let doctype = doctype.trim();
        if !known_doctype(doctype, bundle) {
            errors.push(MetadataError::new(
                path,
                MetadataErrorKind::UnknownDoctype,
                format!("`patch` names `{doctype}`, which is not a registered DocType"),
            ));
        }
        for handler in handlers {
            if !is_method_path(handler.trim()) {
                errors.push(MetadataError::new(
                    path,
                    MetadataErrorKind::InvalidHandler,
                    format!(
                        "patch handler for `{doctype}` is `{handler}`; a patch must name a published method (`app.module.function`), never `server_script:`"
                    ),
                ));
            }
        }
    }
}

fn validate_rows(
    rows: &[super::types::MetadataRecord],
    expected_doctype: &str,
    directory: &str,
    errors: &mut Vec<MetadataError>,
) {
    let mut seen: HashMap<String, std::path::PathBuf> = HashMap::new();
    for row in rows {
        if row.doctype != expected_doctype {
            errors.push(MetadataError::new(
                &row.path,
                MetadataErrorKind::InvalidFormat,
                format!(
                    "`{directory}` writes `{expected_doctype}` rows, but this record claims `{}`",
                    row.doctype
                ),
            ));
        }
        if row.name.trim().is_empty() {
            errors.push(MetadataError::new(
                &row.path,
                MetadataErrorKind::MissingName,
                format!("a `{expected_doctype}` record needs a non-empty `name`"),
            ));
            continue;
        }
        if row.value.as_object().is_none() {
            errors.push(MetadataError::new(
                &row.path,
                MetadataErrorKind::InvalidFormat,
                format!("`{}` must be a JSON object", row.name),
            ));
            continue;
        }
        if let Some(first) = seen.insert(row.name.trim().to_string(), row.path.clone()) {
            errors.push(MetadataError::new(
                &row.path,
                MetadataErrorKind::Duplicate,
                format!(
                    "`{expected_doctype}` row `{}` is declared twice; the first declaration is in {}",
                    row.name,
                    first.display()
                ),
            ));
        }
    }
}

/// Validate every `actions/*.json` row.
///
/// The file is the source of truth for the app's managed `DocType Action` rows,
/// so a typo here is not a seed the operator can fix later: it is metadata the
/// next apply would write. The checks mirror the wire contract (`context`,
/// `action_type`, `target`, `placement`, `variant`, `refresh`, `result_view`)
/// and the rule grammar (`ferris_schema::rules`); the expression is parsed but
/// never evaluated, because its facts (roles, permissions, document fields) only
/// exist on the request that runs the action.
fn validate_actions(bundle: &MetadataBundle, errors: &mut Vec<MetadataError>) {
    let mut seen: HashMap<String, std::path::PathBuf> = HashMap::new();
    for row in &bundle.actions {
        let name = row.name.trim();
        if row.doctype != ACTION_DOCTYPE {
            errors.push(MetadataError::new(
                &row.path,
                MetadataErrorKind::InvalidFormat,
                format!(
                    "`actions` writes `{ACTION_DOCTYPE}` rows, but this record claims `{}`",
                    row.doctype
                ),
            ));
        }
        if name.is_empty() {
            errors.push(MetadataError::new(
                &row.path,
                MetadataErrorKind::MissingName,
                format!("a `{ACTION_DOCTYPE}` record needs a non-empty `name`"),
            ));
            continue;
        }
        if let Some(first) = seen.insert(name.to_string(), row.path.clone()) {
            errors.push(MetadataError::new(
                &row.path,
                MetadataErrorKind::Duplicate,
                format!(
                    "action `{name}` is declared twice; the first declaration is in {}",
                    first.display()
                ),
            ));
        }
        let Some(object) = row.value.as_object() else {
            errors.push(MetadataError::new(
                &row.path,
                MetadataErrorKind::InvalidFormat,
                format!("action `{name}` must be a JSON object"),
            ));
            continue;
        };
        validate_action(bundle, &row.path, name, object, errors);
    }
}

fn validate_action(
    bundle: &MetadataBundle,
    path: &std::path::Path,
    name: &str,
    object: &ferris_core::Map,
    errors: &mut Vec<MetadataError>,
) {
    let context = action_enum(
        object,
        "context",
        &ACTION_CONTEXTS,
        "Document",
        path,
        name,
        errors,
    );
    let global = context.as_deref() == Some("Global");
    validate_action_target(bundle, path, name, object, global, errors);

    if action_string(object, "label")
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        errors.push(MetadataError::new(
            path,
            MetadataErrorKind::MissingField,
            format!("action `{name}` needs a non-empty `label`"),
        ));
    }

    action_enum(
        object,
        "action_type",
        &ACTION_TYPES,
        "Server Action",
        path,
        name,
        errors,
    );
    if action_string(object, "action")
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        errors.push(MetadataError::new(
            path,
            MetadataErrorKind::MissingField,
            format!("action `{name}` needs a non-empty `action`"),
        ));
    }

    action_enum(
        object,
        "target",
        &ACTION_TARGETS,
        derived_target(context.as_deref().unwrap_or("Document")),
        path,
        name,
        errors,
    );
    action_enum(
        object,
        "placement",
        &ACTION_PLACEMENTS,
        "Menu",
        path,
        name,
        errors,
    );
    action_enum(
        object,
        "variant",
        &ACTION_VARIANTS,
        "Default",
        path,
        name,
        errors,
    );
    action_enum(
        object,
        "refresh",
        &ACTION_REFRESH,
        "Auto",
        path,
        name,
        errors,
    );
    action_enum(
        object,
        "result_view",
        &ACTION_RESULT_VIEWS,
        "Toast",
        path,
        name,
        errors,
    );

    for field in ["requires", "visible_if", "enabled_if"] {
        validate_action_rule(object, field, path, name, errors);
    }

    validate_action_params(object, path, name, errors);
}

/// Parse one rule expression, refusing only a grammar error.
///
/// `Unsupported` means the expression uses a fact this metadata pass cannot
/// supply — a synthetic `roles`/`can_write`/`selection_count` or `__islocal` —
/// which the request that runs the action does provide.
fn validate_action_rule(
    object: &ferris_core::Map,
    field: &str,
    path: &std::path::Path,
    name: &str,
    errors: &mut Vec<MetadataError>,
) {
    let Some(expression) = action_string(object, field) else {
        return;
    };
    if expression.trim().is_empty() {
        return;
    }
    if let Err(error) = ferris_schema::rules::evaluate(&expression, &|_: &str| None)
        && error.kind == ferris_schema::rules::RuleErrorKind::Syntax
    {
        errors.push(MetadataError::new(
            path,
            MetadataErrorKind::InvalidFormat,
            format!("action `{name}` has an invalid `{field}`: {error}"),
        ));
    }
}

/// The `document_type` link: required unless the action is global, and it must
/// name a `DocType` this bundle declares or the registry already holds.
fn validate_action_target(
    bundle: &MetadataBundle,
    path: &std::path::Path,
    name: &str,
    object: &ferris_core::Map,
    global: bool,
    errors: &mut Vec<MetadataError>,
) {
    let document_type = action_string(object, "document_type");
    match document_type.as_deref().map(str::trim) {
        None | Some("") if !global => errors.push(MetadataError::new(
            path,
            MetadataErrorKind::MissingField,
            format!("action `{name}` needs a `document_type` unless its `context` is `Global`"),
        )),
        Some(doctype) if !doctype.is_empty() && !known_doctype(doctype, bundle) => {
            errors.push(MetadataError::new(
                path,
                MetadataErrorKind::UnknownDoctype,
                format!(
                    "action `{name}` targets `{doctype}`, which is neither declared by this app nor registered"
                ),
            ));
        }
        _ => {}
    }
}

/// The `target` an action with this `context` uses unless the file says more.
fn derived_target(context: &str) -> &'static str {
    match context {
        "Collection" => "Selection",
        "Global" => "None",
        _ => "Document",
    }
}

fn validate_action_params(
    object: &ferris_core::Map,
    path: &std::path::Path,
    name: &str,
    errors: &mut Vec<MetadataError>,
) {
    let Some(params) = object.get("params") else {
        return;
    };
    let Some(items) = params.as_array() else {
        errors.push(MetadataError::new(
            path,
            MetadataErrorKind::InvalidFormat,
            format!("action `{name}` has `params` that must be an array of objects"),
        ));
        return;
    };
    let mut seen = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        let Some(param) = item.as_object() else {
            errors.push(MetadataError::new(
                path,
                MetadataErrorKind::InvalidFormat,
                format!("action `{name}` has `params[{index}]` that is not a JSON object"),
            ));
            continue;
        };
        let param_name = param
            .get("param_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let Some(param_name) = param_name else {
            errors.push(MetadataError::new(
                path,
                MetadataErrorKind::MissingField,
                format!("action `{name}` has a parameter without a non-empty `param_name`"),
            ));
            continue;
        };
        if !seen.insert(param_name.to_string()) {
            errors.push(MetadataError::new(
                path,
                MetadataErrorKind::Duplicate,
                format!("action `{name}` declares the parameter `{param_name}` twice"),
            ));
        }
    }
}

/// Read an optional text field: absent, `null` and non-text all read as `None`.
fn action_string(object: &ferris_core::Map, key: &str) -> Option<String> {
    match object.get(key) {
        Some(Value::String(value)) => Some(value.clone()),
        _ => None,
    }
}

/// Read a `Select` field, defaulting a missing one and refusing an unknown
/// value with the file and action name.
fn action_enum(
    object: &ferris_core::Map,
    key: &str,
    allowed: &[&str],
    default: &str,
    path: &std::path::Path,
    name: &str,
    errors: &mut Vec<MetadataError>,
) -> Option<String> {
    let Some(value) = object.get(key) else {
        return Some(default.to_string());
    };
    let Some(text) = value.as_str() else {
        errors.push(MetadataError::new(
            path,
            MetadataErrorKind::InvalidFormat,
            format!("action `{name}` has a non-text `{key}`"),
        ));
        return None;
    };
    let text = text.trim();
    if text.is_empty() {
        return Some(default.to_string());
    }
    if !allowed.contains(&text) {
        errors.push(MetadataError::new(
            path,
            MetadataErrorKind::InvalidFormat,
            format!(
                "action `{name}` has `{key} = {text}`, which is not one of {}",
                allowed.join(", ")
            ),
        ));
        return None;
    }
    Some(text.to_string())
}

/// Whether `name` is a `DocType` of this bundle or already registered.
fn known_doctype(name: &str, bundle: &MetadataBundle) -> bool {
    let name = name.trim();
    bundle
        .doctypes
        .iter()
        .any(|file| file.meta.name.trim() == name)
        || ferris_schema::get_doctype(name).is_some()
}

/// Resolve the `snake_case` event spelling to a [`HookPoint`].
///
/// `None` for any key the engine does not emit.
#[must_use]
pub fn parse_hook_point(event: &str) -> Option<HookPoint> {
    serde_json::from_value::<HookPoint>(serde_json::Value::String(event.trim().to_string())).ok()
}

/// Check a handler's shape: `app.module.function`, or `server_script:<name>`
/// where a Server Script reference is allowed.
fn validate_handler(handler: &str, allow_server_script: bool) -> Result<(), String> {
    let handler = handler.trim();
    if handler.is_empty() {
        return Err("the handler is empty".to_string());
    }
    if let Some(name) = handler.strip_prefix("server_script:") {
        if !allow_server_script {
            return Err(
                "the scheduler only accepts published methods (`app.module.function`), not `server_script:` handlers"
                    .to_string(),
            );
        }
        if name.trim().is_empty() {
            return Err("a `server_script:` handler needs a script name".to_string());
        }
        return Ok(());
    }
    if is_method_path(handler) {
        return Ok(());
    }
    Err(format!(
        "`{handler}` is neither `app.module.function` nor `server_script:<name>`"
    ))
}

fn is_method_path(handler: &str) -> bool {
    let parts: Vec<&str> = handler.split('.').collect();
    parts.len() >= 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        })
}

/// Whether `cadence` is a fixed Frappe cadence or something cron-shaped.
///
/// `ferris-api` cannot depend on `ferris-scheduler` (the scheduler is a
/// Framework vertical), so this checks the shape only. The host parses the
/// expression again with the real cron parser before registering it.
fn valid_schedule_key(cadence: &str) -> bool {
    let cadence = cadence.trim();
    if matches!(
        cadence.to_ascii_lowercase().as_str(),
        "all" | "hourly" | "daily" | "weekly" | "monthly" | "yearly"
    ) {
        return true;
    }
    let fields = cadence.split_whitespace().count();
    (5..=6).contains(&fields) && !cadence.eq_ignore_ascii_case("cron")
}

fn core_error(path: &std::path::Path, error: &Error) -> MetadataError {
    let kind = match &error {
        Error::Schema(SchemaError::ReservedDocType(_)) => MetadataErrorKind::ReservedDoctype,
        Error::Schema(SchemaError::DocTypeOwnedBy { .. }) => MetadataErrorKind::ForeignDoctype,
        Error::Schema(SchemaError::DocTypeTableCollision { .. }) => MetadataErrorKind::Duplicate,
        Error::Validation(ValidationError::Required(_)) => MetadataErrorKind::MissingField,
        Error::Validation(_) => MetadataErrorKind::InvalidFormat,
        _ => MetadataErrorKind::Schema,
    };
    MetadataError::new(path, kind, error.to_string())
}

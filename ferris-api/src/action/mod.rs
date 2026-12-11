//! Server-side execution of the stored `DocType Action` rows.
//!
//! The Desk never posts a method name: it names the **row**, and this module
//! resolves the row, loads the document (or the selection), evaluates the
//! declarative rules and then — and only then — calls the method through the
//! [`MethodRegistry`]. `Route` and `Widget` actions are client-only and are
//! refused here; the server runs `Server Action` rows and nothing else.
//!
//! The router in `router/action.rs` is a thin HTTP skin over [`execute_document`]
//! and [`execute_global`]. Keeping the policy here means the same rules can be
//! exercised without mounting the whole server, and there is exactly one place
//! that decides whether an action may run.
//!
//! Authorization is deliberately **not** re-implemented: the [`MethodRegistry`]
//! still applies its own policy, and `requires`/`visible_if`/`enabled_if` are an
//! additional, fail-closed guard. The document `Read` check is the engine's, via
//! [`DocStore::get`].

// The shared taxonomy is the crate-wide error type; boxing it here would make
// every caller match a `Box` it never inspects.
#![allow(clippy::result_large_err)]

mod context;
mod facts;
mod outcome;
mod params;

use ferris_core::i18n::{I18n, Locale, MetaTranslate};
use ferris_core::{AuthzError, DocumentError, Error, Map, Result, ValidationError, Value};
use ferris_db::Db;
use ferris_schema::contract::DynDocAction;
use serde::Deserialize;

use crate::method::MethodRegistry;
use crate::store::{DocStore, validate_doctype};

pub use context::{
    RequestContext, accepts, effective_context, effective_target, is_reserved_doctype,
    request_context,
};
pub use facts::ActionFacts;
pub use outcome::{ActionOutcome, normalize_outcome, normalize_refresh};
pub use params::validate_args;

use facts::facts_for;

/// Path segment reserved for the global-action endpoint.
///
/// `POST /api/action/global/{action}` is a static route, so a `DocType` literally
/// named `global` can never be reached through the document endpoint. The
/// reserved word is checked (case-insensitively) in [`execute_document`] as
/// well: a client that guesses the route must get a typed answer, not a silent
/// lookup in the wrong table.
pub const RESERVED_DOCTYPE: &str = "global";

/// Hard cap on the documents one collection action may name.
///
/// The server does not loop: the method receives the selection and pages it.
/// The cap bounds the request body, not the result set.
pub const MAX_SELECTION: usize = 500;

/// The body of `POST /api/action/{doctype}/{action}` and
/// `POST /api/action/global/{action}`.
///
/// Every field is optional because a document action only needs `name`, a
/// collection action only needs `selection` (or `filters`) and a global action
/// only needs `args`. The context is inferred from the payload when omitted and
/// then checked against the stored row.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ActionRequest {
    /// `document`, `collection` or `global`; inferred when absent.
    #[serde(default)]
    pub context: Option<String>,
    /// The document the action runs on (document context).
    #[serde(default)]
    pub name: Option<String>,
    /// The document names of a `Selection` action (collection context).
    #[serde(default)]
    pub selection: Vec<String>,
    /// The filter list a `Query` action receives (collection context).
    #[serde(default)]
    pub filters: Vec<Value>,
    /// Method arguments, validated against the row's `params`. Absent means `{}`.
    #[serde(default)]
    pub args: Option<Value>,
    /// The `modified` the client read; a mismatch is a `409`.
    #[serde(default)]
    pub expected_version: Option<Value>,
}

/// Execute a document or collection action.
///
/// # Errors
///
/// `404` for an unknown or mismatched row, `403` for a failed `requires`, `409`
/// for a stale `expected_version`, and whatever [`DocStore::get`] or the method
/// itself returns. A failed `visible_if`/`enabled_if`, and a method that returns
/// `ok: false`, come back as an [`ActionOutcome`] with `ok = false` (the router
/// answers `409`).
#[allow(clippy::too_many_lines)] // document and collection arms read better together
pub async fn execute_document(
    pool: &Db,
    methods: &MethodRegistry,
    user: &ferris_core::User,
    doctype: &str,
    action_name: &str,
    body: ActionRequest,
) -> Result<ActionOutcome> {
    if is_reserved_doctype(doctype) {
        return Err(field_error(
            "doctype",
            "`global` is reserved for global actions; use `POST /api/action/global/{action}`",
        ));
    }
    validate_doctype(doctype)?;
    let row = resolve(pool, Some(doctype), action_name).await?;
    // `doc_actions` already filters by `document_type`; pin the identity so a
    // future storage change cannot widen the lookup.
    if row.document_type != doctype {
        return Err(not_found(action_name));
    }

    let ActionRequest {
        context,
        name,
        selection,
        filters,
        args,
        expected_version,
    } = body;
    let default = if selection.is_empty() {
        RequestContext::Document
    } else {
        RequestContext::Collection
    };
    let context = request_context(context.as_deref(), !selection.is_empty(), default)?;
    if context == RequestContext::Global {
        return Err(field_error(
            "context",
            "use `POST /api/action/global/{action}` for a global action",
        ));
    }
    ensure_accepts(&row, context)?;
    let args = normalize_args(args)?;

    match context {
        RequestContext::Document => {
            let name = name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| Error::Validation(ValidationError::Required("name".to_string())))?;
            let document = DocStore::get(pool, doctype, name).await?;
            if let Some(expected) = expected_version.as_ref() {
                check_expected_version(&document, expected, doctype, name)?;
            }
            run(
                pool,
                methods,
                user,
                &row,
                Dispatch {
                    doctype,
                    name: Some(name),
                    doc: document,
                    args,
                    selection: Vec::new(),
                    filters: Vec::new(),
                    page: "form",
                },
            )
            .await
        }
        RequestContext::Collection => {
            if expected_version.is_some() {
                return Err(field_error(
                    "expected_version",
                    "only a document action has a version",
                ));
            }
            if same(effective_target(&row), "Selection") && selection.is_empty() {
                return Err(field_error(
                    "selection",
                    "a Selection action needs at least one document",
                ));
            }
            if selection.len() > MAX_SELECTION {
                return Err(field_error(
                    "selection",
                    format!("at most {MAX_SELECTION} documents per call"),
                ));
            }
            run(
                pool,
                methods,
                user,
                &row,
                Dispatch {
                    doctype,
                    name: None,
                    doc: Value::Null,
                    args,
                    selection,
                    filters,
                    page: "list",
                },
            )
            .await
        }
        RequestContext::Global => unreachable!("global was refused above"),
    }
}

/// Execute a global action (`document_type` empty, `context = Global`).
///
/// # Errors
///
/// The same classes as [`execute_document`], plus a `404` when the row belongs
/// to a `DocType` (it is not a global action, whatever the URL says).
pub async fn execute_global(
    pool: &Db,
    methods: &MethodRegistry,
    user: &ferris_core::User,
    action_name: &str,
    body: ActionRequest,
) -> Result<ActionOutcome> {
    let ActionRequest {
        context,
        name,
        selection,
        filters,
        args,
        expected_version,
    } = body;
    let context = request_context(context.as_deref(), false, RequestContext::Global)?;
    if context != RequestContext::Global {
        return Err(field_error(
            "context",
            "the global endpoint only runs global actions",
        ));
    }
    if name.is_some() || !selection.is_empty() || !filters.is_empty() {
        return Err(field_error(
            "context",
            "a global action runs without a document, a selection or filters",
        ));
    }
    if expected_version.is_some() {
        return Err(field_error(
            "expected_version",
            "a global action has no document version",
        ));
    }

    let row = resolve(pool, None, action_name).await?;
    if !row.document_type.trim().is_empty() {
        return Err(not_found(action_name));
    }
    ensure_accepts(&row, RequestContext::Global)?;
    let args = normalize_args(args)?;
    run(
        pool,
        methods,
        user,
        &row,
        Dispatch {
            doctype: "",
            name: None,
            doc: Value::Null,
            args,
            selection: Vec::new(),
            filters: Vec::new(),
            page: "global",
        },
    )
    .await
}

/// Translate the display strings of a list of actions, keeping the text the
/// catalogue does not know.
///
/// Same projection as [`crate::doc_meta::localize_dyn_meta`] applies to the
/// actions of a metadata payload; the list endpoints do not build a payload, so
/// they need it for the bare rows. Identifiers (`name`, `action`, `action_type`,
/// `target`, rule expressions) stay byte-identical.
pub fn localize_actions(actions: &mut [DynDocAction], i18n: &I18n, locale: &Locale) {
    let translator = MetaTranslate::new(i18n, locale);
    for action in actions {
        action.label = translator.literal(&action.label).into_owned();
        for value in [
            &mut action.description,
            &mut action.confirm_message,
            &mut action.success_message,
        ] {
            localize_optional(&translator, value);
        }
        for param in &mut action.params {
            localize_optional(&translator, &mut param.label);
            localize_optional(&translator, &mut param.description);
            localize_optional(&translator, &mut param.placeholder);
        }
    }
}

fn localize_optional(translator: &MetaTranslate<'_>, value: &mut Option<String>) {
    if let Some(text) = value.take() {
        *value = Some(translator.literal(&text).into_owned());
    }
}

/// One resolved execution: everything the rules, the parameters and the method
/// receive.
struct Dispatch<'a> {
    doctype: &'a str,
    name: Option<&'a str>,
    doc: Value,
    args: Map,
    selection: Vec<String>,
    filters: Vec<Value>,
    page: &'static str,
}

async fn run(
    pool: &Db,
    methods: &MethodRegistry,
    user: &ferris_core::User,
    row: &DynDocAction,
    request: Dispatch<'_>,
) -> Result<ActionOutcome> {
    let doctype = (!request.doctype.is_empty()).then_some(request.doctype);
    let owner = request.doc.get("owner").and_then(Value::as_str);
    let facts = facts_for(
        pool,
        user,
        doctype,
        owner,
        request.selection.len(),
        request.page,
    )
    .await?;

    if !facts.allows(row.requires.as_deref(), &request.doc) {
        return Err(Error::Authz(AuthzError::PermissionDenied {
            action: format!("run action `{}`", row.name),
            resource: doctype.map_or_else(
                || "global action".to_string(),
                |doctype| format!("doctype `{doctype}`"),
            ),
        }));
    }
    if !facts.allows(row.visible_if.as_deref(), &request.doc) {
        return Ok(outcome::denied(row, "is not available"));
    }
    if !facts.allows(row.enabled_if.as_deref(), &request.doc) {
        return Ok(outcome::denied(row, "is disabled"));
    }
    validate_args(&row.params, &request.args, &request.doc)?;
    dispatch(methods, row, &request).await
}

async fn dispatch(
    methods: &MethodRegistry,
    row: &DynDocAction,
    request: &Dispatch<'_>,
) -> Result<ActionOutcome> {
    match action_type(row)? {
        StoredActionType::Server => {
            let method = row.action.trim();
            if method.is_empty() {
                return Err(Error::Validation(ValidationError::Required(
                    "action".to_string(),
                )));
            }
            let params = method_params(row, request);
            let value = methods.call(method, params).await?;
            Ok(normalize_outcome(value, row))
        }
        StoredActionType::Route | StoredActionType::Widget => Err(field_error(
            "action_type",
            format!(
                "`{}` actions run in the Desk and are never executed by the server",
                action_type_label(row)
            ),
        )),
    }
}

enum StoredActionType {
    Server,
    Route,
    Widget,
}

fn action_type(row: &DynDocAction) -> Result<StoredActionType> {
    match row.action_type.trim().to_ascii_lowercase().as_str() {
        "" | "server action" => Ok(StoredActionType::Server),
        "route" => Ok(StoredActionType::Route),
        "widget" => Ok(StoredActionType::Widget),
        other => Err(field_error(
            "action_type",
            format!("unknown action type `{other}`; expected `Server Action`, `Route` or `Widget`"),
        )),
    }
}

fn action_type_label(row: &DynDocAction) -> &str {
    let declared = row.action_type.trim();
    if declared.is_empty() {
        "Server Action"
    } else {
        declared
    }
}

fn method_params(row: &DynDocAction, request: &Dispatch<'_>) -> Value {
    let mut action = Map::new();
    action.insert("name".to_string(), Value::from(row.name.clone()));
    action.insert(
        "action_type".to_string(),
        Value::from(action_type_label(row)),
    );
    action.insert("action".to_string(), Value::from(row.action.clone()));

    let mut params = Map::new();
    params.insert("action".to_string(), Value::Object(action));
    params.insert("doctype".to_string(), Value::from(request.doctype));
    params.insert(
        "name".to_string(),
        request.name.map_or(Value::Null, Value::from),
    );
    params.insert("doc".to_string(), request.doc.clone());
    params.insert("args".to_string(), Value::Object(request.args.clone()));
    params.insert(
        "selection".to_string(),
        Value::Array(request.selection.iter().cloned().map(Value::from).collect()),
    );
    params.insert("filters".to_string(), Value::Array(request.filters.clone()));
    Value::Object(params)
}

async fn resolve(pool: &Db, doctype: Option<&str>, action_name: &str) -> Result<DynDocAction> {
    let rows = match doctype {
        Some(doctype) => crate::doc_meta::doc_actions(pool, doctype).await?,
        None => ferris_schema::registry::global_actions(pool).await?,
    };
    rows.into_iter()
        .find(|row| row.name == action_name)
        .ok_or_else(|| not_found(action_name))
}

fn ensure_accepts(row: &DynDocAction, requested: RequestContext) -> Result<()> {
    if accepts(row, requested) {
        return Ok(());
    }
    let kind = match requested {
        RequestContext::Document => "document",
        RequestContext::Collection => "collection",
        RequestContext::Global => "global",
    };
    Err(field_error(
        "context",
        format!(
            "action `{}` does not accept a {kind} request (context `{}`, target `{}`)",
            row.name,
            effective_context(row),
            effective_target(row)
        ),
    ))
}

fn normalize_args(args: Option<Value>) -> Result<Map> {
    match args {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map),
        Some(_) => Err(field_error("args", "must be a JSON object")),
    }
}

fn check_expected_version(
    document: &Value,
    expected: &Value,
    doctype: &str,
    name: &str,
) -> Result<()> {
    let current = document
        .get("modified")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let expected = match expected {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Decimal(number) => number.to_string(),
        _ => {
            return Err(field_error(
                "expected_version",
                "must be the `modified` string the document was read at",
            ));
        }
    };
    if expected == current {
        return Ok(());
    }
    Err(Error::Document(DocumentError::VersionConflict {
        doctype: doctype.to_string(),
        name: name.to_string(),
        expected,
        current: current.to_string(),
    }))
}

fn not_found(action_name: &str) -> Error {
    Error::Document(DocumentError::NotFound {
        doctype: "action".to_string(),
        name: action_name.to_string(),
    })
}

fn field_error(field: &str, message: impl Into<String>) -> Error {
    Error::Validation(ValidationError::Field {
        field: field.to_string(),
        message: message.into(),
    })
}

fn same(value: &str, expected: &str) -> bool {
    value.trim().eq_ignore_ascii_case(expected)
}

#[cfg(test)]
mod tests;

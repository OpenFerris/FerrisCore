//! Workspace page endpoints: list, read, save, delete and reset.
//!
//! Behind `/api/workspaces` and `/api/workspace/{name}`. They run inside
//! `require_auth` (and the CSRF gate for writes), and every handler resolves the
//! caller from the session, never from the body:
//!
//! * reads are filtered by the page flags ([`crate::workspace_store::visible_to`]),
//!   so a private page is not even disclosed to another user;
//! * writes go through [`DocStore`], so the engine's `Write`/`Delete`
//!   permission, validation and versioning are the only policy;
//! * deleting a `standard` page is refused by the store, and `reset` is the
//!   supported way to undo an edit.
//!
//! `PUT` also makes the stored page authoritative: [`DocStore::update`] rewrites
//! `content` from the columns in the same write, which is what makes an edit in
//! the form reach `/api/modules`.
#![allow(clippy::large_futures)] // `DocStore::update` owns the engine's whole write path.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::{DocumentError, Error, Value};
use ferris_schema::contract::{DeskLayout, DeskModule};

use crate::router::{ApiState, RequestLocale, error_response};
use crate::store::DocStore;
use crate::workspace_store::{self, WORKSPACE};

/// `GET /api/workspaces` — every page the caller may see, hidden ones included.
///
/// The management list needs the hidden rows so a page can be brought back; it
/// is still filtered by the same visibility rule as the feed, so it cannot be
/// used to enumerate another user's private page.
pub async fn list<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    user: AuthenticatedUser,
    RequestLocale(locale): RequestLocale,
) -> Response
where
    std::sync::Arc<ApiState>: axum::extract::FromRef<S>,
    ferris_auth::AuthState: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    match workspace_store::load_pages_for(&state.pool, Some(&user.0), true).await {
        Ok(pages) => {
            let mut layout = DeskLayout {
                icons: Vec::new(),
                workspaces: pages
                    .iter()
                    .map(crate::desk::workspace_module_page)
                    .collect(),
            };
            crate::desk::localize_layout(&mut layout, &state.i18n, &locale);
            Json(layout.workspaces).into_response()
        }
        Err(error) => error_response(error),
    }
}

/// `GET /api/workspace/{name}` — one page with its flags and blocks.
///
/// A page the caller may not see answers `404`, not `403`: the existence of
/// somebody else's private workspace is itself information.
pub async fn get<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    user: AuthenticatedUser,
    Path(name): Path<String>,
    RequestLocale(locale): RequestLocale,
) -> Response
where
    std::sync::Arc<ApiState>: axum::extract::FromRef<S>,
    ferris_auth::AuthState: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    match workspace_store::load_page(&state.pool, &name, Some(&user.0)).await {
        Ok(Some(page)) => Json(localize(
            &state,
            &locale,
            crate::desk::workspace_module_page(&page),
        ))
        .into_response(),
        Ok(None) => not_found(&name),
        Err(error) => error_response(error),
    }
}

/// `PUT /api/workspace/{name}` — save a page and regenerate its `content`.
///
/// The body may be partial: the engine merges it over the stored row, and
/// [`workspace_store::prepare_write`] (called by [`DocStore::update`]) computes
/// `content` from the merged document before the single write.
pub async fn put<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    user: AuthenticatedUser,
    Path(name): Path<String>,
    RequestLocale(locale): RequestLocale,
    Json(mut body): Json<Value>,
) -> Response
where
    std::sync::Arc<ApiState>: axum::extract::FromRef<S>,
    ferris_auth::AuthState: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    if !matches!(body, Value::Object(_)) {
        return error_response(Error::Validation(ferris_core::ValidationError::Invalid(
            "a workspace body must be a JSON object".to_string(),
        )));
    }
    match reachable(&state.pool, &name, &user.0).await {
        Ok(Some(true)) | Ok(None) => {}
        // A page private to somebody else is not writable by this caller, and
        // answering `403` would confirm it exists.
        Ok(Some(false)) => return not_found(&name),
        Err(error) => return error_response(error),
    }
    normalize_page_body(&mut body);
    // The URL names the row; a body that disagrees must not rename it behind
    // the caller's back (renames have their own endpoint).
    body.set("name".to_string(), Value::from(name.clone()));

    let pool = state.pool.clone();
    let owner = user.0.clone();
    let target = name.clone();
    let saved = ferris_document::with_user(Some(owner), async move {
        DocStore::update(&pool, WORKSPACE, &target, body).await
    })
    .await;
    match saved {
        Ok(_) => respond_page(&state, &name, &locale).await,
        Err(error) => error_response(error),
    }
}

/// `DELETE /api/workspace/{name}` — delete a non-standard page.
///
/// The engine enforces `Delete`; the store refuses a `standard` row before the
/// engine runs, so the answer says why instead of pretending the page exists
/// until the next boot.
pub async fn delete<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    user: AuthenticatedUser,
    Path(name): Path<String>,
) -> Response
where
    std::sync::Arc<ApiState>: axum::extract::FromRef<S>,
    ferris_auth::AuthState: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    match reachable(&state.pool, &name, &user.0).await {
        Ok(Some(true)) | Ok(None) => {}
        Ok(Some(false)) => return not_found(&name),
        Err(error) => return error_response(error),
    }
    let pool = state.pool.clone();
    let owner = user.0.clone();
    let result = ferris_document::with_user(Some(owner), async move {
        DocStore::delete(&pool, WORKSPACE, &name).await
    })
    .await;
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error_response(error),
    }
}

/// `POST /api/workspace/{name}/reset` — reapply the app's declaration.
///
/// The row is updated in place, never deleted and re-created, so its `name`,
/// owner and history survive. A reset requires `Write` when the row exists; a
/// missing row is re-created from the declaration (the app still owns it).
pub async fn reset<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    user: AuthenticatedUser,
    Path(name): Path<String>,
    RequestLocale(locale): RequestLocale,
) -> Response
where
    std::sync::Arc<ApiState>: axum::extract::FromRef<S>,
    ferris_auth::AuthState: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    match reachable(&state.pool, &name, &user.0).await {
        Ok(Some(true)) | Ok(None) => {}
        Ok(Some(false)) => return not_found(&name),
        Err(error) => return error_response(error),
    }
    let pool = state.pool.clone();
    let owner = user.0.clone();
    let existing = ferris_document::with_user(Some(owner.clone()), {
        let pool = pool.clone();
        let name = name.clone();
        async move { DocStore::get(&pool, WORKSPACE, &name).await }
    })
    .await;
    match existing {
        Ok(_) => {
            let pool = pool.clone();
            let name = name.clone();
            if let Err(error) = ferris_document::with_user(Some(owner), async move {
                crate::store::ensure_writable(&pool, WORKSPACE, &name).await
            })
            .await
            {
                return error_response(error);
            }
        }
        Err(Error::Document(DocumentError::NotFound { .. })) => {}
        Err(error) => return error_response(error),
    }

    match workspace_store::reset_workspace(&state.pool, &name).await {
        Ok(()) => respond_page(&state, &name, &locale).await,
        Err(error) => error_response(error),
    }
}

/// Accept the page shape `GET /api/workspace/{name}` answers with.
///
/// A client that reads a page and writes it back unchanged sends `blocks`,
/// `items`, `kind`, `hidden` and a `roles` list of strings — none of which is a
/// `Workspace` column. Translating them here keeps the read shape and the write
/// shape the same, so a round trip is not a `400` over a derived field. An
/// explicit `links`/`shortcuts`/… array still wins over `blocks`, which lets a
/// client edit one table without resending the rest.
fn normalize_page_body(body: &mut Value) {
    let Ok(json) = serde_json::to_value(&*body) else {
        return;
    };
    let serde_json::Value::Object(mut object) = json else {
        return;
    };

    const BLOCK_TABLES: &[(&str, &str)] = &[
        ("links", "links"),
        ("shortcuts", "shortcuts"),
        ("charts", "charts"),
        ("number_cards", "number_cards"),
        ("quick_lists", "quick_lists"),
        ("custom_blocks", "custom_blocks"),
    ];
    if let Some(serde_json::Value::Object(blocks)) = object.remove("blocks") {
        for (table, key) in BLOCK_TABLES {
            if !object.contains_key(*table)
                && let Some(rows) = blocks.get(*key)
            {
                object.insert((*table).to_string(), rows.clone());
            }
        }
    }
    if let Some(kind) = object.remove("kind") {
        object.entry("type").or_insert(kind);
    }
    if let Some(hidden) = object.remove("hidden") {
        object.entry("is_hidden").or_insert(hidden);
    }
    object.remove("items");
    if let Some(roles) = object.remove("roles") {
        let rows = match roles {
            serde_json::Value::Array(values) => values
                .into_iter()
                .map(|value| match value {
                    serde_json::Value::String(role) => serde_json::json!({ "role": role }),
                    row => row,
                })
                .collect(),
            other => vec![other],
        };
        object.insert("roles".to_string(), serde_json::Value::Array(rows));
    }

    *body = Value::from_json(serde_json::Value::Object(object));
}

/// Whether `user` may reach a page for a write.
///
/// `Ok(Some(true))` is "exists and is reachable": visible under the page flags,
/// or owned by the caller (an owner keeps control of a page they restricted to
/// a role they do not hold). `Ok(Some(false))` is "exists but is private to
/// somebody else" and must answer `404`, never `403`, so a write cannot confirm
/// the page's existence. `Ok(None)` is "no such page"; the engine's own write
/// answers that case.
async fn reachable(
    pool: &ferris_db::Db,
    name: &str,
    user: &ferris_auth::User,
) -> ferris_core::Result<Option<bool>> {
    Ok(workspace_store::load_pages(pool)
        .await?
        .iter()
        .find(|page| page.spec.name == name)
        .map(|page| {
            workspace_store::visible_to(&page.flags, Some(user)) || page.flags.owner == user.id
        }))
}

/// Read a page back as the framework (the write just authorised this caller)
/// and answer with its localized module.
async fn respond_page(
    state: &ApiState,
    name: &str,
    locale: &ferris_core::i18n::Locale,
) -> Response {
    match workspace_store::load_page(&state.pool, name, None).await {
        Ok(Some(page)) => Json(localize(
            state,
            locale,
            crate::desk::workspace_module_page(&page),
        ))
        .into_response(),
        Ok(None) => not_found(name),
        Err(error) => error_response(error),
    }
}

/// Localize one module with the installed catalogue.
fn localize(
    state: &ApiState,
    locale: &ferris_core::i18n::Locale,
    module: DeskModule,
) -> DeskModule {
    let mut layout = DeskLayout {
        icons: Vec::new(),
        workspaces: vec![module],
    };
    crate::desk::localize_layout(&mut layout, &state.i18n, locale);
    layout.workspaces.into_iter().next().unwrap_or_default()
}

/// A page that does not exist or that the caller may not see.
fn not_found(name: &str) -> Response {
    error_response(Error::Document(DocumentError::NotFound {
        doctype: WORKSPACE.to_string(),
        name: name.to_string(),
    }))
}

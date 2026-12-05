//! Notification feed, mark-read endpoints and the login-time producer.

use std::collections::HashMap;

use axum::{
    Json,
    extract::{FromRef, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::Value;
use ferris_db::Db;
use ferris_document::{DocumentEngine, ListQuery};

use ferris_schema::contract::{Notification, NotificationFeed};

use super::context::{
    FEED_LIMIT, caller_context, panel_context, str_field, subject_context, to_notif,
};
use crate::ApiState;
use crate::core_doctypes::{NOTIFICATION, NOTIFICATION_SETTINGS};
use crate::store::effective_meta;

/// Whether the user wants the login notification. A missing settings document
/// means enabled, matching the field default.
pub async fn notify_on_login(pool: &Db, user_id: &str) -> bool {
    let engine = DocumentEngine::new(pool.clone());
    let meta = effective_meta(pool, NOTIFICATION_SETTINGS)
        .await
        .ok()
        .flatten();
    engine
        .get(
            &subject_context(NOTIFICATION_SETTINGS, meta.as_ref(), user_id),
            user_id,
        )
        .await
        .ok()
        .and_then(|d| d.get("notify_on_login").and_then(|v| v.as_bool()))
        .unwrap_or(true)
}

/// Create a notification addressed to `user_id`, owned by them.
///
/// Authored as the service user because the producer runs outside any
/// authenticated request (at login). The document is owned by the *recipient*,
/// not by the service user, so that the owner rule in
/// `ferris_auth::permissions::check_permission` lets them mark it read later.
/// That is why this calls `create_owned_by` rather than `create`: a
/// `Notification` is created *for* its subject, not *by* it.
///
/// The recipient is passed as an argument rather than smuggled in as an
/// `owner` key in the body — the engine rejects a body that disagrees with the
/// owner it was given (§C1).
pub async fn push_notification(
    pool: &Db,
    user_id: &str,
    title: &str,
    description: &str,
    route: &str,
) -> ferris_core::Result<()> {
    let meta = effective_meta(pool, NOTIFICATION).await?;
    let engine = DocumentEngine::new(pool.clone());
    let data = Value::from_json(serde_json::json!({
        "user": user_id,
        "notification_type": "General",
        "title": title,
        "description": description,
        "route": route,
        "is_read": false,
    }));
    let created = engine
        .create_owned_by(&panel_context(NOTIFICATION, meta.as_ref()), user_id, data)
        .await?;
    // Hand the stored row to the live transport, if one is installed, so an open
    // Desk session sees it without waiting for a refetch. The publish is a
    // no-op when no server has wired the bus (tests, embedded engine).
    let payload = serde_json::to_value(to_notif(&created)).unwrap_or(serde_json::Value::Null);
    crate::notifications::publish(user_id, Value::from_json(payload));
    Ok(())
}

/// `GET /api/notifications` — the signed-in user's feed plus the unread count.
pub async fn notifications<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    user: AuthenticatedUser,
) -> Response
where
    std::sync::Arc<ApiState>: FromRef<S>,
    ferris_auth::AuthState: FromRef<S>,
    S: Send + Sync,
{
    let user_id = user.0.id.clone();
    let engine = DocumentEngine::new(state.pool.clone());

    let feed_query = ListQuery {
        filters: HashMap::from([("user".to_string(), Value::from(user_id.as_str()))]),
        order_by: Some("creation desc".to_string()),
        limit: Some(FEED_LIMIT),
        ..Default::default()
    };
    let meta = effective_meta(&state.pool, NOTIFICATION)
        .await
        .ok()
        .flatten();
    let read_ctx = caller_context(NOTIFICATION, meta.as_ref(), &user.0);
    let items: Vec<Notification> = engine
        .list(&read_ctx, &feed_query)
        .await
        .map(|(docs, _)| docs.iter().map(to_notif).collect())
        .unwrap_or_default();

    // The unread badge counts every unread notification, not just the loaded
    // page, so it is a separate count over the same user filter.
    let unread_query = ListQuery {
        filters: HashMap::from([
            ("user".to_string(), Value::from(user_id.as_str())),
            ("is_read".to_string(), Value::from(false)),
        ]),
        limit: Some(1),
        ..Default::default()
    };
    let unread = engine
        .list(&read_ctx, &unread_query)
        .await
        .map(|(_, total)| total)
        .unwrap_or(0);

    Json(NotificationFeed { items, unread }).into_response()
}

/// Mark every unread notification owned by `user_id` as read in one statement.
///
/// The previous implementation listed the rows and called `engine.update` per
/// row: one read plus one transaction per notification. The feed is owned by its
/// recipient, so the owner column is the whole predicate; a single `UPDATE` is
/// the same decision without the N round-trips. `is_read` is a `Check` column,
/// so the value is bound as a boolean and not spliced as the literal `1`.
#[allow(clippy::result_large_err)] // `ferris_core::Error` is the shared taxonomy
async fn mark_all_read(pool: &Db, user_id: &str) -> ferris_core::Result<()> {
    let table = ferris_schema::migration::document_table(NOTIFICATION)?;
    let now = chrono::Utc::now().timestamp();
    pool.execute(&ferris_db::Stmt::new(
        format!(
            "UPDATE {table} SET is_read = ?, modified = ?, modified_by = ? \
             WHERE owner = ? AND is_read = ?"
        ),
        vec![
            Value::from(true),
            Value::from(now),
            Value::string(user_id),
            Value::string(user_id),
            Value::from(false),
        ],
    ))
    .await?;
    Ok(())
}

/// `POST /api/notifications/read` — mark every notification of the signed-in
/// user as read.
pub async fn mark_notifications_read<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    user: AuthenticatedUser,
) -> Response
where
    std::sync::Arc<ApiState>: FromRef<S>,
    ferris_auth::AuthState: FromRef<S>,
    S: Send + Sync,
{
    // Best effort, like the per-row loop it replaces: one failed bulk update
    // must not turn the route into a 500 the client did not ask for.
    if let Err(error) = mark_all_read(&state.pool, &user.0.id).await {
        tracing::warn!(%error, user = %user.0.id, "failed to mark notifications read");
    }

    StatusCode::NO_CONTENT.into_response()
}

/// Whether `name` is a notification belonging to `user`.
///
/// The read runs as the caller so the engine's owner rule applies, and the
/// `user` field is checked explicitly as well: a `Notification` is owned by its
/// *recipient*, so the owner match is what stops one user from touching
/// another's row by name.
async fn owns_notification(pool: &Db, user: &ferris_auth::User, name: &str) -> bool {
    let engine = DocumentEngine::new(pool.clone());
    let meta = effective_meta(pool, NOTIFICATION).await.ok().flatten();
    let read_ctx = caller_context(NOTIFICATION, meta.as_ref(), user);
    engine
        .get(&read_ctx, name)
        .await
        .is_ok_and(|doc| str_field(&doc, "user") == user.id)
}

/// Update a **single** notification of the signed-in user.
async fn update_owned_notification(
    pool: &Db,
    user: &ferris_auth::User,
    name: &str,
    data: Value,
) -> Response {
    if !owns_notification(pool, user, name).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    let engine = DocumentEngine::new(pool.clone());
    let meta = effective_meta(pool, NOTIFICATION).await.ok().flatten();
    let ctx = panel_context(NOTIFICATION, meta.as_ref());
    match engine.update(&ctx, name, data).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => crate::router::error_response(e),
    }
}

/// `POST /api/notifications/{name}/read` — mark one notification as read.
pub async fn mark_notification_read<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    Path(name): Path<String>,
    user: AuthenticatedUser,
) -> Response
where
    std::sync::Arc<ApiState>: FromRef<S>,
    ferris_auth::AuthState: FromRef<S>,
    S: Send + Sync,
{
    update_owned_notification(
        &state.pool,
        &user.0,
        &name,
        Value::from_json(serde_json::json!({ "is_read": true })),
    )
    .await
}

/// `POST /api/notifications/{name}/dismiss` — remove one of the signed-in user's
/// notifications from their feed.
pub async fn dismiss_notification<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    Path(name): Path<String>,
    user: AuthenticatedUser,
) -> Response
where
    std::sync::Arc<ApiState>: FromRef<S>,
    ferris_auth::AuthState: FromRef<S>,
    S: Send + Sync,
{
    if !owns_notification(&state.pool, &user.0, &name).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    let engine = DocumentEngine::new(state.pool.clone());
    let meta = effective_meta(&state.pool, NOTIFICATION)
        .await
        .ok()
        .flatten();
    let ctx = panel_context(NOTIFICATION, meta.as_ref());
    match engine.delete(&ctx, &name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => crate::router::error_response(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One `UPDATE` marks the recipient's unread rows and leaves everyone
    /// else's feed alone. The owner column is the guard: a `Notification` is
    /// owned by its recipient, so `user` in the predicate would be redundant
    /// and the handler never passes a foreign id.
    #[tokio::test]
    async fn mark_all_read_updates_only_the_recipients_unread_rows() {
        crate::core_doctypes::register_core_doctypes();
        let pool = ferris_db::memory_db().await.unwrap();
        for (recipient, title) in [
            ("ada@example.com", "one"),
            ("ada@example.com", "two"),
            ("grace@example.com", "other"),
        ] {
            push_notification(&pool, recipient, title, "", "/desk")
                .await
                .unwrap();
        }

        mark_all_read(&pool, "ada@example.com").await.unwrap();

        let engine = DocumentEngine::new(pool.clone());
        let ctx = panel_context(NOTIFICATION, None);
        let feed = |user: &str| ListQuery {
            filters: HashMap::from([("user".to_string(), Value::from(user))]),
            ..Default::default()
        };

        let (ada, _) = engine
            .list(&ctx, &feed("ada@example.com"))
            .await
            .unwrap();
        assert_eq!(ada.len(), 2);
        assert!(
            ada.iter()
                .all(|doc| doc.get("is_read").and_then(Value::as_bool) == Some(true)),
            "both of ada's notifications are read"
        );

        let (grace, _) = engine
            .list(&ctx, &feed("grace@example.com"))
            .await
            .unwrap();
        assert_eq!(grace.len(), 1);
        assert_eq!(
            grace[0].get("is_read").and_then(Value::as_bool),
            Some(false),
            "another user's notification is untouched"
        );
    }
}

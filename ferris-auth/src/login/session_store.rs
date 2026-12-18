//! A `tower-sessions` store backed by [`ferris_db::Db`].
//!
//! The table is `tab_session_store`:
//!
//! | column    | type           | purpose                                   |
//! |-----------|----------------|-------------------------------------------|
//! | `id`      | `VARCHAR(255)` | the `tower_sessions::session::Id`, Base64 |
//! | `user_id` | `VARCHAR(255)` | the account behind the session, or `NULL` |
//! | `data`    | `TEXT NOT NULL`| the session map, serialized JSON          |
//! | `expiry`  | `BIGINT NOT NULL`| expiry as a Unix timestamp (seconds)     |
//! | `created_at` | `BIGINT`    | when the record was first written (seconds) |
//! | `last_seen_at` | `BIGINT`  | when the record was last written (seconds) |
//! | `ip`      | `VARCHAR(255)` | peer address stamped at login, or `NULL` |
//! | `user_agent` | `VARCHAR(512)` | client `User-Agent` stamped at login, or `NULL` |
//!
//! `user_id` is denormalised out of the JSON map (key
//! [`USER_ID_KEY`](super::keys::USER_ID_KEY)) so "sign out everywhere" is one
//! indexed `DELETE` instead of a full scan and deserialisation of every row.
//! It is also what lets the realtime handshake tell a live socket's owner
//! apart from a forged cookie id.
//!
//! `id` is a bounded `VARCHAR` rather than `TEXT` because MySQL refuses a
//! `TEXT`/`BLOB` primary key without a key length, and the store must run on
//! all three dialects. The encoded id is a fixed 22 characters, so nothing is
//! lost.
//!
//! The values are JSON, and only the *data map* is stored — the id and expiry
//! are columns. Nothing in this module logs session contents: errors carry the
//! driver message (table/column names, never bound values) and the sweep only
//! counts rows.

use std::sync::Arc;

use async_trait::async_trait;
use ferris_core::Value;
use ferris_db::sql::{Column, Ident};
use ferris_db::{Db, Stmt, UpsertBuilder, UpsertSet};
use time::OffsetDateTime;
use tokio::sync::OnceCell;
use tower_sessions::{
    ExpiredDeletion, SessionStore,
    session::{Id, Record},
    session_store,
};

/// The table this store owns.
pub const SESSION_TABLE: &str = "tab_session_store";

/// The identity a live session carries, as the realtime handshake reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub user_id: String,
    pub email: String,
    pub roles: Vec<String>,
    pub session_id: String,
}

/// A session as the account's own `Security` screen sees it.
///
/// The `handle` is a SHA-256 digest of the `tower-sessions` id, never the id
/// itself: the id is the cookie value, so returning it would expose a credential
/// for another device. The digest is stable for the life of the session and
/// enough to address it in `DELETE /api/auth/sessions/{id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// Opaque, non-reversible handle derived from the session id.
    pub handle: String,
    /// Unix seconds of the first write, when the row predates the column.
    pub created_at: Option<i64>,
    /// Unix seconds of the last write to the record.
    pub last_seen_at: Option<i64>,
    /// Peer address recorded at login.
    pub ip: Option<String>,
    /// Client `User-Agent` recorded at login.
    pub user_agent: Option<String>,
}

/// The opaque handle a session list exposes for `id`.
///
/// The session id is the cookie value, so it is a credential: it is hashed with
/// a domain separator and never leaves the server. The digest cannot be reversed
/// and is only useful to an authenticated owner addressing their own session.
#[must_use]
pub fn session_handle(id: &str) -> String {
    crate::crypto::sha256_hex(format!("ferris.auth.session.handle.v1:{id}").as_bytes())
}

/// The largest `id` the `tower-sessions` base64 encoding produces (22 bytes).
/// `VARCHAR(255)` matches the rest of the framework's key columns.
fn columns() -> Vec<Column> {
    vec![
        Column::new("id", "VARCHAR(255)").not_null().primary_key(),
        Column::new("user_id", "VARCHAR(255)"),
        Column::new("data", "TEXT").not_null(),
        Column::new("expiry", "BIGINT").not_null(),
        Column::new("created_at", "BIGINT"),
        Column::new("last_seen_at", "BIGINT"),
        Column::new("ip", "VARCHAR(255)"),
        Column::new("user_agent", "VARCHAR(512)"),
    ]
}

/// The account id stored in `record`, when the session was stamped by a login.
fn record_user_id(record: &Record) -> Option<&str> {
    record
        .data
        .get(super::keys::USER_ID_KEY)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// A trimmed string from the session map, or `None` when absent/empty.
fn record_string(record: &Record, key: &str) -> Option<String> {
    record
        .data
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The current Unix timestamp, in seconds.
fn now_unix() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// A [`SessionStore`] that persists sessions in `tab_session_store`.
#[derive(Debug, Clone)]
pub struct DbSessionStore {
    db: Db,
    /// Set once per store value (and shared by its clones) after the table has
    /// been ensured. The DDL itself is idempotent, so a second process racing
    /// this one is harmless.
    ready: Arc<OnceCell<()>>,
}

impl DbSessionStore {
    /// Build a store over `db`; the table is created on first use.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self {
            db,
            ready: Arc::new(OnceCell::new()),
        }
    }

    /// Create the table and its expiry index if absent.
    ///
    /// Called lazily by every operation; a boot sequence may call it eagerly so
    /// a permissions problem surfaces at startup instead of on the first
    /// request.
    ///
    /// # Errors
    ///
    /// Database errors from the DDL.
    pub async fn ensure_table(&self) -> session_store::Result<()> {
        self.ready
            .get_or_try_init(|| async {
                self.db
                    .ensure_table(SESSION_TABLE, &columns())
                    .await
                    .map_err(|error| backend(&error))?;
                // A deployment created before the user index has the table
                // without `user_id`; add it idempotently so "sign out
                // everywhere" works after an upgrade.
                self.db
                    .ensure_column(SESSION_TABLE, &Column::new("user_id", "VARCHAR(255)"))
                    .await
                    .map_err(|error| backend(&error))?;
                // The `Security` screen's metadata arrived after the first
                // deployments; add each column idempotently so an upgraded
                // database can list sessions without a rebuild.
                for column in [
                    Column::new("created_at", "BIGINT"),
                    Column::new("last_seen_at", "BIGINT"),
                    Column::new("ip", "VARCHAR(255)"),
                    Column::new("user_agent", "VARCHAR(512)"),
                ] {
                    self.db
                        .ensure_column(SESSION_TABLE, &column)
                        .await
                        .map_err(|error| backend(&error))?;
                }
                // The sweeper filters on `expiry`; without the index it scans
                // the whole table. Idempotent, and tolerant of the duplicate
                // index error on MySQL.
                self.db
                    .ensure_index(
                        "idx_session_store_expiry",
                        SESSION_TABLE,
                        &["expiry"],
                        false,
                    )
                    .await
                    .map_err(|error| backend(&error))?;
                // "Sign out everywhere" deletes by user; the realtime check
                // also reads it.
                self.db
                    .ensure_index("idx_session_store_user", SESSION_TABLE, &["user_id"], false)
                    .await
                    .map_err(|error| backend(&error))
            })
            .await?;
        Ok(())
    }

    /// Every session of `user_id` is deleted, answering how many rows went.
    ///
    /// This is the storage half of "sign out everywhere". The caller fires the
    /// revocation hook so realtime sockets close; this method only removes the
    /// records, and the indexed `DELETE` is why the table carries `user_id`.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn delete_user_sessions(&self, user_id: &str) -> session_store::Result<u64> {
        self.ensure_table().await?;
        let stmt = Stmt::new(
            format!("DELETE FROM {} WHERE user_id = ?", self.table()?),
            vec![Value::from(user_id)],
        );
        self.db
            .execute(&stmt)
            .await
            .map(|affected| affected.rows())
            .map_err(|error| backend(&error))
    }

    /// The account stored on session `id`, when the record exists and is live.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn session_user_id(&self, id: &str) -> session_store::Result<Option<String>> {
        let id = id
            .parse::<Id>()
            .map_err(|error| session_store::Error::Decode(error.to_string()))?;
        Ok(self
            .load(&id)
            .await?
            .as_ref()
            .and_then(record_user_id)
            .map(str::to_string))
    }

    /// The full identity a live session carries, for the realtime handshake.
    ///
    /// The socket upgrade is handled before the HTTP auth layers, so it reads
    /// the record directly rather than an `AuthSession`. The values were
    /// stamped at login; the maintenance task revalidates them against the
    /// account row, so a role change or a disabled account still closes the
    /// socket.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn session_identity(
        &self,
        id: &str,
    ) -> session_store::Result<Option<SessionIdentity>> {
        let id = id
            .parse::<Id>()
            .map_err(|error| session_store::Error::Decode(error.to_string()))?;
        let Some(record) = self.load(&id).await? else {
            return Ok(None);
        };
        let Some(user_id) = record_user_id(&record) else {
            return Ok(None);
        };
        let email = record
            .data
            .get(super::keys::EMAIL_KEY)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let roles = record
            .data
            .get(super::keys::ROLES_KEY)
            .cloned()
            .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
            .unwrap_or_default();
        Ok(Some(SessionIdentity {
            user_id: user_id.to_string(),
            email,
            roles,
            session_id: id.to_string(),
        }))
    }

    /// The CSRF token stored on session `id`, when the record is live.
    ///
    /// Used by surfaces that hold only a cookie header (the plugin app
    /// dispatcher); the REST gate reads the same value from the `Session`
    /// extension.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn session_csrf(&self, id: &str) -> session_store::Result<Option<String>> {
        let id = id
            .parse::<Id>()
            .map_err(|error| session_store::Error::Decode(error.to_string()))?;
        Ok(self.load(&id).await?.and_then(|record| {
            record
                .data
                .get(super::keys::CSRF_TOKEN_KEY)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        }))
    }

    /// Number of live sessions `user_id` currently holds.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn count_user_sessions(&self, user_id: &str) -> session_store::Result<u64> {
        self.ensure_table().await?;
        let stmt = Stmt::new(
            format!(
                "SELECT COUNT(*) AS sessions FROM {} WHERE user_id = ? AND expiry > ?",
                self.table()?
            ),
            vec![Value::from(user_id), Value::from(now_unix())],
        );
        let row = self
            .db
            .fetch_optional(&stmt)
            .await
            .map_err(|error| backend(&error))?;
        Ok(row
            .and_then(|row| row.opt_i64("sessions"))
            .unwrap_or(0)
            .max(0)
            .unsigned_abs())
    }

    /// The live sessions `user_id` holds, most recently written first.
    ///
    /// This is the read half of the account's `Security` screen. It never
    /// returns the `tower-sessions` id (the cookie value); each row carries the
    /// opaque [`session_handle`] instead. A row created before the metadata
    /// columns existed reports `None` for the values that were never recorded.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn list_user_sessions(
        &self,
        user_id: &str,
    ) -> session_store::Result<Vec<SessionSummary>> {
        self.ensure_table().await?;
        let stmt = Stmt::new(
            format!(
                "SELECT id, created_at, last_seen_at, ip, user_agent FROM {} \
                 WHERE user_id = ? AND expiry > ? \
                 ORDER BY COALESCE(last_seen_at, 0) DESC, id",
                self.table()?
            ),
            vec![Value::from(user_id), Value::from(now_unix())],
        );
        let rows = self
            .db
            .fetch_all(&stmt)
            .await
            .map_err(|error| backend(&error))?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = row.opt_str("id")?;
                Some(SessionSummary {
                    handle: session_handle(&id),
                    created_at: row.opt_i64("created_at"),
                    last_seen_at: row.opt_i64("last_seen_at"),
                    ip: row.opt_str("ip"),
                    user_agent: row.opt_str("user_agent"),
                })
            })
            .collect())
    }

    /// Delete the caller's own session addressed by `handle`.
    ///
    /// Answers the real `tower-sessions` id when a row was removed (so the
    /// caller can tell the realtime listener which socket to close) and `None`
    /// when the handle matches nothing **of that user** — the answer for an
    /// unknown handle and for another account's session alike.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn delete_user_session(
        &self,
        user_id: &str,
        handle: &str,
    ) -> session_store::Result<Option<String>> {
        self.ensure_table().await?;
        let stmt = Stmt::new(
            format!(
                "SELECT id FROM {} WHERE user_id = ? AND expiry > ?",
                self.table()?
            ),
            vec![Value::from(user_id), Value::from(now_unix())],
        );
        let rows = self
            .db
            .fetch_all(&stmt)
            .await
            .map_err(|error| backend(&error))?;
        let Some(id) = rows
            .into_iter()
            .filter_map(|row| row.opt_str("id"))
            .find(|id| session_handle(id) == handle)
        else {
            return Ok(None);
        };
        let stmt = Stmt::new(
            format!("DELETE FROM {} WHERE id = ? AND user_id = ?", self.table()?),
            vec![Value::from(id.as_str()), Value::from(user_id)],
        );
        let affected = self
            .db
            .execute(&stmt)
            .await
            .map_err(|error| backend(&error))?;
        Ok((affected.rows() > 0).then_some(id))
    }

    /// Delete every session of `user_id` except `keep`, answering the ids that
    /// went.
    ///
    /// Used after a password change: the credential fingerprint changes, so every
    /// other session would be refused on its next request anyway; deleting the
    /// rows makes that immediate and gives the caller the ids the realtime
    /// listener must close. `keep` is `None` for a caller with no cookie session
    /// (an API key), where "every other session" means all of them.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn delete_other_user_sessions(
        &self,
        user_id: &str,
        keep: Option<&str>,
    ) -> session_store::Result<Vec<String>> {
        self.ensure_table().await?;
        let (select, delete, params) = match keep {
            Some(keep) => (
                format!(
                    "SELECT id FROM {} WHERE user_id = ? AND id <> ? AND expiry > ?",
                    self.table()?
                ),
                format!(
                    "DELETE FROM {} WHERE user_id = ? AND id <> ?",
                    self.table()?
                ),
                vec![
                    Value::from(user_id),
                    Value::from(keep),
                    Value::from(now_unix()),
                ],
            ),
            None => (
                format!(
                    "SELECT id FROM {} WHERE user_id = ? AND expiry > ?",
                    self.table()?
                ),
                format!("DELETE FROM {} WHERE user_id = ?", self.table()?),
                vec![Value::from(user_id), Value::from(now_unix())],
            ),
        };
        let rows = self
            .db
            .fetch_all(&Stmt::new(select, params))
            .await
            .map_err(|error| backend(&error))?;
        let ids: Vec<String> = rows
            .into_iter()
            .filter_map(|row| row.opt_str("id"))
            .collect();
        let delete_params = keep.map_or_else(
            || vec![Value::from(user_id)],
            |keep| vec![Value::from(user_id), Value::from(keep)],
        );
        self.db
            .execute(&Stmt::new(delete, delete_params))
            .await
            .map_err(|error| backend(&error))?;
        Ok(ids)
    }

    /// Whether session `id` exists, is unexpired and belongs to `user_id`.
    ///
    /// Used by the realtime engine's revalidation: the socket recorded whose
    /// session opened it at the handshake, and a deleted or reassigned session
    /// must close the socket even though the browser cookie is still present.
    #[must_use]
    pub async fn is_active(&self, id: &str, user_id: &str) -> bool {
        matches!(self.session_user_id(id).await, Ok(Some(owner)) if owner == user_id)
    }

    /// The quoted table name for this connection's dialect.
    fn table(&self) -> session_store::Result<String> {
        Ident::new(SESSION_TABLE)
            .map(|table| table.quote(self.db.dialect()))
            .map_err(|error| backend(&error))
    }

    /// Whether `id` already has a row (expired or not).
    async fn exists(&self, id: &Id) -> session_store::Result<bool> {
        let stmt = Stmt::new(
            format!("SELECT 1 AS present FROM {} WHERE id = ?", self.table()?),
            vec![Value::from(id.to_string())],
        );
        self.db
            .fetch_optional(&stmt)
            .await
            .map(|row| row.is_some())
            .map_err(|error| backend(&error))
    }

    /// Delete every expired row now.
    ///
    /// The [`ExpiredDeletion`] trait method; exposed as an inherent alias so a
    /// caller can sweep without importing the trait.
    ///
    /// # Errors
    ///
    /// Database errors, or a table that cannot be created.
    pub async fn cleanup_expired(&self) -> session_store::Result<()> {
        self.delete_expired().await
    }

    /// Sweep expired rows every `interval`, on the current Tokio runtime.
    ///
    /// Returns `false` when there is no runtime to attach the task to. The
    /// first tick fires immediately, so the sweep also runs at boot. A failure
    /// is logged and the loop continues: a transient database error must not
    /// stop expiry cleanup for the life of the process.
    #[must_use]
    pub fn spawn_cleanup_task(&self, interval: std::time::Duration) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let store = self.clone();
        handle.spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Err(error) = store.delete_expired().await {
                    tracing::warn!(%error, "session store cleanup failed");
                }
            }
        });
        true
    }
}

#[async_trait]
impl SessionStore for DbSessionStore {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        self.ensure_table().await?;
        // A 128-bit random id colliding is astronomically unlikely; the trait
        // still asks the store to resolve it rather than silently overwrite an
        // existing session. Four attempts is generous.
        for _ in 0..4 {
            if !self.exists(&record.id).await? {
                return self.save(record).await;
            }
            record.id = Id::default();
        }
        Err(session_store::Error::Backend(
            "could not allocate a unique session id".to_string(),
        ))
    }

    async fn save(&self, record: &Record) -> session_store::Result<()> {
        self.ensure_table().await?;
        let data = serde_json::to_string(&record.data)
            .map_err(|error| session_store::Error::Encode(error.to_string()))?;
        let user_id = record_user_id(record).map_or(Value::Null, Value::from);
        let now = now_unix();
        // Keep the write inside the column on every dialect: MySQL rejects an
        // oversized `VARCHAR` instead of truncating it.
        let ip = record_string(record, super::keys::CLIENT_IP_KEY)
            .map(|value| value.chars().take(255).collect::<String>())
            .map_or(Value::Null, Value::from);
        let user_agent = record_string(record, super::keys::USER_AGENT_KEY)
            .map(|value| value.chars().take(512).collect::<String>())
            .map_or(Value::Null, Value::from);
        let upsert = UpsertBuilder::new(self.db.dialect(), SESSION_TABLE)
            .values([
                ("id", Value::from(record.id.to_string())),
                ("user_id", user_id),
                ("data", Value::from(data)),
                ("expiry", Value::from(record.expiry_date.unix_timestamp())),
                // `created_at` is written only by the insert: the update half
                // below deliberately leaves it alone, so it keeps the instant
                // the record was first saved.
                ("created_at", Value::from(now)),
                ("last_seen_at", Value::from(now)),
                ("ip", ip),
                ("user_agent", user_agent),
            ])
            .conflict_on(["id"])
            .on_update("user_id", UpsertSet::FromExcluded("user_id".to_string()))
            .on_update("data", UpsertSet::FromExcluded("data".to_string()))
            .on_update("expiry", UpsertSet::FromExcluded("expiry".to_string()))
            .on_update(
                "last_seen_at",
                UpsertSet::FromExcluded("last_seen_at".to_string()),
            )
            .on_update("ip", UpsertSet::FromExcluded("ip".to_string()))
            .on_update(
                "user_agent",
                UpsertSet::FromExcluded("user_agent".to_string()),
            )
            .build()
            .map_err(|error| backend(&error))?;
        self.db
            .upsert(upsert)
            .await
            .map(|_| ())
            .map_err(|error| backend(&error))
    }

    async fn load(&self, session_id: &Id) -> session_store::Result<Option<Record>> {
        self.ensure_table().await?;
        let stmt = Stmt::new(
            format!("SELECT data, expiry FROM {} WHERE id = ?", self.table()?),
            vec![Value::from(session_id.to_string())],
        );
        let Some(row) = self
            .db
            .fetch_optional(&stmt)
            .await
            .map_err(|error| backend(&error))?
        else {
            return Ok(None);
        };
        let expiry = row.opt_i64("expiry").ok_or_else(|| {
            session_store::Error::Decode("session row has no integer expiry".to_string())
        })?;
        if expiry <= now_unix() {
            return Ok(None);
        }
        let data = row
            .str("data")
            .map_err(|error| session_store::Error::Decode(error.to_string()))?;
        let data = serde_json::from_str(&data)
            .map_err(|error| session_store::Error::Decode(error.to_string()))?;
        let expiry_date = OffsetDateTime::from_unix_timestamp(expiry)
            .map_err(|error| session_store::Error::Decode(error.to_string()))?;
        Ok(Some(Record {
            id: *session_id,
            data,
            expiry_date,
        }))
    }

    async fn delete(&self, session_id: &Id) -> session_store::Result<()> {
        self.ensure_table().await?;
        let stmt = Stmt::new(
            format!("DELETE FROM {} WHERE id = ?", self.table()?),
            vec![Value::from(session_id.to_string())],
        );
        self.db
            .execute(&stmt)
            .await
            .map(|_| ())
            .map_err(|error| backend(&error))
    }
}

#[async_trait]
impl ExpiredDeletion for DbSessionStore {
    async fn delete_expired(&self) -> session_store::Result<()> {
        self.ensure_table().await?;
        let stmt = Stmt::new(
            format!("DELETE FROM {} WHERE expiry <= ?", self.table()?),
            vec![Value::from(now_unix())],
        );
        self.db
            .execute(&stmt)
            .await
            .map(|_| ())
            .map_err(|error| backend(&error))
    }
}

/// Map a database failure onto the store error type.
///
/// The message is the driver's, which names the statement shape but not the
/// bound values, so no session content can leak through it.
fn backend(error: &ferris_core::Error) -> session_store::Error {
    session_store::Error::Backend(error.to_string())
}

//! Idempotent `data.apply`: the portable `app_command` ledger.
//!
//! A guest command may carry an idempotency key. The key is scoped to the
//! calling app, and the row records the hash of the whole op list together
//! with the result the batch produced. Replaying the same key **and** hash
//! returns the saved result without running any write; a different hash is a
//! conflict. The row is inserted at the end of the batch transaction, so the
//! command and its ledger entry commit together and a crashed retry finds the
//! key already recorded.
//!
//! The table is deliberately not a DocType: the engine is its only writer and
//! its columns are the ledger itself, not user data.

use crate::engine::support::rfc3339;
use ferris_core::{DocumentError, Error, Result, Value};
use ferris_db::sql::Column;
use ferris_db::{Db, Stmt, Tx};

/// The portable command ledger.
pub(in crate::engine) const APP_COMMAND_TABLE: &str = "app_command";

/// Default lifetime of a recorded command: one week.
///
/// A host may override it per call through [`AppCommandScope::ttl_seconds`];
/// the engine only stores the computed `expires_at`.
pub const DEFAULT_APP_COMMAND_TTL_SECONDS: i64 = 7 * 24 * 60 * 60;

const APP_COMMAND_COLUMNS: [&str; 7] = [
    "app",
    "command_key",
    "payload_hash",
    "status",
    "result_json",
    "created_at",
    "expires_at",
];

/// The scope of one idempotent batch: who sent it, the caller's key, the hash
/// of the ops and how long the record survives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppCommandScope {
    /// The calling app; a key is only unique inside this namespace.
    pub app: String,
    /// The caller's idempotency key.
    pub key: String,
    /// Hash of the canonical op payload, so a reused key with a different
    /// command is rejected instead of replaying the wrong result.
    pub payload_hash: String,
    /// Row lifetime in seconds. A non-positive value is a validation error.
    pub ttl_seconds: i64,
}

/// One already-recorded command, read inside the batch transaction.
pub(super) struct StoredCommand {
    pub(super) payload_hash: String,
    pub(super) result_json: String,
}

/// Create the ledger table on first use. `ensure_table` is `IF NOT EXISTS`, so
/// the caller caches it per database like the other runtime tables.
pub(in crate::engine) async fn ensure_app_command_table(db: &Db) -> Result<()> {
    db.ensure_table(
        APP_COMMAND_TABLE,
        &[
            Column::new("app", "VARCHAR(255)").not_null().primary_key(),
            Column::new("command_key", "VARCHAR(255)")
                .not_null()
                .primary_key(),
            Column::new("payload_hash", "VARCHAR(64)").not_null(),
            Column::new("status", "VARCHAR(32)").not_null(),
            Column::new("result_json", "TEXT").not_null(),
            Column::new("created_at", "VARCHAR(64)").not_null(),
            Column::new("expires_at", "VARCHAR(64)").not_null(),
        ],
    )
    .await?;
    db.ensure_index(
        "idx_app_command_expires",
        APP_COMMAND_TABLE,
        &["expires_at"],
        false,
    )
    .await
}

/// Read the row for `scope`, if the key was already recorded.
pub(super) async fn load(tx: &mut Tx, scope: &AppCommandScope) -> Result<Option<StoredCommand>> {
    let row = tx
        .fetch_optional(&Stmt::new(
            format!(
                "SELECT payload_hash, result_json FROM {APP_COMMAND_TABLE} \
                 WHERE app = ? AND command_key = ?"
            ),
            vec![
                Value::from(scope.app.clone()),
                Value::from(scope.key.clone()),
            ],
        ))
        .await?;
    row.map(|row| {
        Ok(StoredCommand {
            payload_hash: row.str("payload_hash")?,
            result_json: row.str("result_json")?,
        })
    })
    .transpose()
}

/// Read the row through the pool, after a concurrent writer won the insert.
pub(super) async fn load_from_db(
    db: &Db,
    scope: &AppCommandScope,
) -> Result<Option<StoredCommand>> {
    let row = db
        .fetch_optional(&Stmt::new(
            format!(
                "SELECT payload_hash, result_json FROM {APP_COMMAND_TABLE} \
                 WHERE app = ? AND command_key = ?"
            ),
            vec![
                Value::from(scope.app.clone()),
                Value::from(scope.key.clone()),
            ],
        ))
        .await?;
    row.map(|row| {
        Ok(StoredCommand {
            payload_hash: row.str("payload_hash")?,
            result_json: row.str("result_json")?,
        })
    })
    .transpose()
}

/// Record the command and its result inside the batch transaction.
pub(super) async fn insert(tx: &mut Tx, scope: &AppCommandScope, result_json: &str) -> Result<()> {
    if scope.ttl_seconds <= 0 {
        return Err(Error::Validation(ferris_core::ValidationError::Invalid(
            "an idempotency key must have a positive TTL".to_string(),
        )));
    }
    let now = chrono::Utc::now().timestamp();
    let created_at = rfc3339(now)?;
    let expires_at = rfc3339(now.saturating_add(scope.ttl_seconds))?;
    tx.execute(&Stmt::new(
        format!(
            "INSERT INTO {APP_COMMAND_TABLE} ({}) VALUES (?, ?, ?, ?, ?, ?, ?)",
            APP_COMMAND_COLUMNS.join(", ")
        ),
        vec![
            Value::from(scope.app.clone()),
            Value::from(scope.key.clone()),
            Value::from(scope.payload_hash.clone()),
            Value::from("completed".to_string()),
            Value::from(result_json.to_string()),
            Value::from(created_at),
            Value::from(expires_at),
        ],
    ))
    .await?;
    Ok(())
}

/// Turn a stored row into the batch result, rejecting a hash mismatch.
pub(super) fn replay(scope: &AppCommandScope, stored: StoredCommand) -> Result<Vec<Value>> {
    if stored.payload_hash != scope.payload_hash {
        return Err(Error::Document(DocumentError::IdempotencyConflict {
            app: scope.app.clone(),
            key: scope.key.clone(),
        }));
    }
    serde_json::from_str(&stored.result_json).map_err(Error::from)
}

/// Whether `error` is a unique-key conflict, the shape a concurrent first
/// writer produces when our insert loses the race.
pub(super) fn is_constraint_violation(error: &Error) -> bool {
    matches!(
        error,
        Error::Database(ferris_core::DatabaseError::Constraint(_))
    )
}

/// Remove expired command records. The job wiring is optional: this is the
/// function a scheduler task calls, not a task the engine starts by itself.
///
/// # Errors
///
/// Returns a validation error if the table cannot be created and the storage
/// error of the delete.
pub async fn purge_expired_app_commands(db: &Db) -> Result<u64> {
    ensure_app_command_table(db).await?;
    let now = rfc3339(chrono::Utc::now().timestamp())?;
    let affected = db
        .execute(&Stmt::new(
            format!("DELETE FROM {APP_COMMAND_TABLE} WHERE expires_at < ?"),
            vec![Value::from(now)],
        ))
        .await?;
    Ok(affected.rows())
}

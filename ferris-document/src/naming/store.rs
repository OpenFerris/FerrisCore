//! The persistent, atomic naming counter (`tab_series`).

use super::pattern::format_series;
use crate::engine::support::WriteSink;
use ferris_core::{Error, Result, Value};
use ferris_db::{Db, Dialect, Stmt, sql::Column};
use std::collections::HashSet;
use std::sync::{LazyLock, RwLock};

const TAB_SERIES: &str = "tab_series";

/// Databases whose `tab_series` has already been created in this process.
///
/// `bump_via` used to call `Db::ensure_table` on every standalone mint, which
/// takes the global DDL lock and executes `CREATE TABLE IF NOT EXISTS`. The
/// table is created once per database; the readiness check is a read lock.
static READY: LazyLock<RwLock<HashSet<u64>>> = LazyLock::new(|| RwLock::new(HashSet::new()));

fn ready(db: &Db) -> bool {
    READY
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&db.id())
}

fn mark_ready(db: &Db) {
    READY
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(db.id());
}

/// Persistent, atomic naming series backed by the `tab_series` table.
///
/// Frappe parity: the counter lives in the database and the read-modify-write
/// happens inside a transaction, so names never collide across restarts or
/// multiple instances.
pub struct NamingSeriesStore;

impl NamingSeriesStore {
    /// The backing table.
    pub fn table() -> Vec<Column> {
        vec![
            Column::new("name", "VARCHAR(255)").not_null().primary_key(),
            Column::new("current", "BIGINT").not_null().default("0"),
        ]
    }

    /// Create the backing table if it does not exist.
    ///
    /// The readiness is cached per database handle: a standalone create used
    /// to execute the DDL on every mint, under the process-wide DDL lock.
    pub async fn ensure_table(db: &Db) -> Result<()> {
        if ready(db) {
            return Ok(());
        }
        db.ensure_table(TAB_SERIES, &Self::table()).await?;
        mark_ready(db);
        Ok(())
    }

    /// Atomically increment and format the next value for `series`.
    pub async fn next(db: &Db, series: &str) -> Result<String> {
        let current = Self::bump(db, series).await?;
        Ok(format_series(series, current))
    }

    /// Atomically increment and return the next **plain numeric** value for the
    /// auto-increment sequence `key` (`"1"`, `"2"`, …, no prefix, no padding).
    ///
    /// It shares `tab_series` with the naming series but is addressed under a
    /// distinct key (`autoincrement:<doctype>`), so a doctype that declares
    /// both cannot collide the two counters.
    pub async fn next_auto(db: &Db, key: &str) -> Result<String> {
        Ok(Self::bump(db, key).await?.to_string())
    }

    /// [`Self::next`] on an explicit sink, so the counter can be minted inside a
    /// transaction the caller already holds.
    ///
    /// This is what lets a naming series be minted inside
    /// `DocumentEngine::apply`'s batch transaction: a *fresh* `db.begin()` there
    /// would need a second connection (deadlock on a one-connection pool) and
    /// would also escape the batch's rollback, so a rolled-back batch still
    /// burned a series number. The caller must have ensured [`Self::ensure_table`]
    /// before opening the transaction — DDL must never run inside one.
    pub(crate) async fn next_via(sink: &mut WriteSink<'_>, series: &str) -> Result<String> {
        let current = Self::bump_via(sink, series).await?;
        Ok(format_series(series, current))
    }

    /// [`Self::next_auto`] on an explicit sink. See [`Self::next_via`].
    pub(crate) async fn next_auto_via(sink: &mut WriteSink<'_>, key: &str) -> Result<String> {
        Ok(Self::bump_via(sink, key).await?.to_string())
    }

    /// The atomic read-modify-write both counters share: ensure the row, bump
    /// it, read it back — all inside one transaction — and reject an exhausted
    /// (negative) counter before committing.
    async fn bump(db: &Db, key: &str) -> Result<u64> {
        Self::bump_via(&mut WriteSink::Db(db), key).await
    }

    /// The body of [`Self::bump`] against an explicit sink.
    ///
    /// A `Tx` sink leaves commit/rollback to the caller, so a naming mint inside
    /// a larger batch participates in that batch's atomicity instead of
    /// committing on its own.
    ///
    /// A `Db` sink gets its own transaction here. The mint is a single
    /// statement, but MySQL reads the value back with a second one
    /// (`LAST_INSERT_ID()`), and that read has to land on the same connection;
    /// the transaction pins it. The transaction is also the atomicity boundary
    /// for a caller that passes a `Db` sink; a later document failure still
    /// burns the number, which is the accepted trade-off (a gap is harmless, a
    /// duplicate is not).
    ///
    /// The table is ensured only for the `Db` sink. A caller that passes a
    /// transaction (i.e. `DocumentEngine::apply`) guarantees [`Self::ensure_table`]
    /// ran before it opened the transaction, because DDL inside a transaction is
    /// exactly what this split exists to avoid — `apply` does that.
    async fn bump_via(sink: &mut WriteSink<'_>, key: &str) -> Result<u64> {
        if let WriteSink::Db(db) = &*sink {
            // Clone the pool handle so the immutable borrow of `sink` ends
            // before the transaction below is driven.
            let db = (**db).clone();
            Self::ensure_table(&db).await?;
            let mut tx = db.begin().await?;
            let current = Self::bump_row(&mut WriteSink::Tx(&mut tx), key).await?;
            tx.commit().await?;
            return Ok(current);
        }
        Self::bump_row(sink, key).await
    }

    /// The row-level half of [`Self::bump_via`], run on the caller's sink.
    ///
    /// One statement does the whole read-modify-write. The earlier shape
    /// (upsert, then `UPDATE`, then `SELECT`) was correct inside a transaction
    /// but held three separate locks on the same row; on InnoDB concurrent
    /// `INSERT … ON DUPLICATE KEY UPDATE` sequences deadlocked under load.
    /// SQLite/PostgreSQL return the new counter from `RETURNING`; MySQL has no
    /// `RETURNING`, so `LAST_INSERT_ID(expr)` carries the value on the same
    /// connection and the next statement reads it back. Both branches must run
    /// on one connection, which the `Db` sink's transaction guarantees.
    async fn bump_row(sink: &mut WriteSink<'_>, key: &str) -> Result<u64> {
        let current = match sink.dialect() {
            Dialect::SQLite | Dialect::Postgres => {
                let row = sink
                    .fetch_one(&Stmt::new(
                        format!(
                            "INSERT INTO {TAB_SERIES} (name, current) VALUES (?, 1) \
                             ON CONFLICT (name) DO UPDATE SET current = {TAB_SERIES}.current + 1 \
                             RETURNING current"
                        ),
                        vec![Value::from(key)],
                    ))
                    .await?;
                row.i64("current")?
            }
            Dialect::MySQL => {
                // `LAST_INSERT_ID(1)` on the insert branch and
                // `LAST_INSERT_ID(current + 1)` on the update branch make the
                // following read answer the minted value in both cases.
                sink.execute(&Stmt::new(
                    format!(
                        "INSERT INTO {TAB_SERIES} (name, current) VALUES (?, LAST_INSERT_ID(1)) \
                         ON DUPLICATE KEY UPDATE current = LAST_INSERT_ID(current + 1)"
                    ),
                    vec![Value::from(key)],
                ))
                .await?;
                let row = sink
                    .fetch_one(&Stmt::new(
                        "SELECT LAST_INSERT_ID() AS current".to_string(),
                        Vec::new(),
                    ))
                    .await?;
                row.i64("current")?
            }
        };

        if current < 0 {
            return Err(Error::Document(
                ferris_core::DocumentError::NamingSeriesExhausted(key.to_string()),
            ));
        }
        Ok(current as u64)
    }

    /// Current counter value for a series (0 if it has never been used).
    pub async fn current(db: &Db, series: &str) -> Result<u64> {
        Self::ensure_table(db).await?;
        let row = db
            .fetch_optional(&Stmt::new(
                format!("SELECT current FROM {TAB_SERIES} WHERE name = ?"),
                vec![Value::from(series)],
            ))
            .await?;
        Ok(row
            .map(|r| r.i64("current"))
            .transpose()?
            .unwrap_or(0)
            .max(0) as u64)
    }
}

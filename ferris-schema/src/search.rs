//! Per-engine full-text index behind `ListQuery::search`.
//!
//! A document is stored as columns plus real child tables, so a search would be
//! a full table scan projected and decoded in Rust. This module is the index
//! that answers it instead: one global table, `_ferris_search`, with a
//! `(doctype, name)` key and the document's text in `body`, indexed by whatever
//! the backend offers natively.
//!
//! | Dialect | Table | Index | Match |
//! |---|---|---|---|
//! | SQLite | FTS5 virtual table (`unicode61`) | built in | `MATCH` |
//! | Postgres | ordinary table | GIN over `to_tsvector('simple', body)` | `@@ plainto_tsquery` |
//! | MySQL | ordinary table | `FULLTEXT(body)` | `MATCH … AGAINST … IN BOOLEAN MODE` |
//!
//! The prefix is reserved: `_ferris_search` is not a `DocType` and no `tab…`
//! naming rule can produce it. The statements here are only *built*; running
//! them is the document engine's business, because it owns the failure policy
//! (an unavailable index means the Rust scan remains, never a failed write).
//!
//! **SQLite's delete path is indexed.** FTS5 has no secondary index: a
//! `DELETE … WHERE doctype = ? AND name = ?` scans every indexed row, which on
//! a real installation is hundreds of thousands of rows and takes seconds
//! while holding the database write lock. `_ferris_search_key` mirrors the
//! `(doctype, name) → rowid` mapping in an ordinary table with a primary key,
//! so an upsert/delete resolves one rowid and removes it in place. The other
//! backends already have the primary key and keep their native upsert.
//!
//! **Semantics.** Native full-text matches *tokens*, not substrings: a search
//! for `alpha` finds a document containing the word `alpha`, not one containing
//! `alphabet`. SQLite and MySQL are given the term as a quoted phrase so a value
//! like `p-1` (several tokens) still matches the name `P-1` and punctuation
//! cannot turn into query syntax. Postgres takes the raw term through
//! `plainto_tsquery`, which already treats it as plain text and ANDs its lexemes.

use ferris_core::Value;
use ferris_db::{Dialect, Stmt};

/// The global search table. Reserved: not a `DocType`, never `tab`-prefixed.
pub const TABLE: &str = "_ferris_search";

/// SQLite's `(doctype, name) → rowid` mirror, so a delete never scans the FTS.
pub const KEY_TABLE: &str = "_ferris_search_key";

/// DDL that creates the table and its text index, for `dialect`.
///
/// Each string is one script; SQLite and Postgres need two statements (the FTS
/// table and its rowid mirror; the table and its GIN index), MySQL needs one.
/// Every statement is idempotent, so running the whole list on a migrated
/// database is a no-op.
#[must_use]
pub fn ensure_statements(dialect: Dialect) -> Vec<String> {
    match dialect {
        Dialect::SQLite => vec![
            format!(
                "CREATE VIRTUAL TABLE IF NOT EXISTS {TABLE} \
                 USING fts5(doctype, name, body, tokenize='unicode61')"
            ),
            format!(
                "CREATE TABLE IF NOT EXISTS {KEY_TABLE} (\
                 doctype VARCHAR(255) NOT NULL, \
                 name VARCHAR(255) NOT NULL, \
                 rowid INTEGER NOT NULL, \
                 PRIMARY KEY (doctype, name))"
            ),
        ],
        Dialect::Postgres => vec![
            format!(
                "CREATE TABLE IF NOT EXISTS {TABLE} (\
                 doctype VARCHAR(255) NOT NULL, \
                 name VARCHAR(255) NOT NULL, \
                 body TEXT NOT NULL, \
                 PRIMARY KEY (doctype, name))"
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS {TABLE}_ft \
                 ON {TABLE} USING GIN (to_tsvector('simple', body))"
            ),
        ],
        Dialect::MySQL => vec![format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (\
             doctype VARCHAR(255) NOT NULL, \
             name VARCHAR(255) NOT NULL, \
             body LONGTEXT NOT NULL, \
             PRIMARY KEY (doctype, name), \
             FULLTEXT KEY {TABLE}_ft (body)) ENGINE=InnoDB"
        )],
    }
}

/// Statements that replace `(doctype, name)`'s body with `body`.
///
/// SQLite answers with four statements: FTS5 can be deleted from by rowid but
/// not upserted, so the key row resolves the old rowid, the FTS row is removed,
/// the new body is inserted and the new rowid is recorded. The other backends
/// have a native upsert. The caller runs them in order on the same connection;
/// `last_insert_rowid()` is therefore the rowid of the insert just above.
#[must_use]
pub fn upsert(dialect: Dialect, doctype: &str, name: &str, body: &str) -> Vec<Stmt> {
    let doc = || Value::from(doctype);
    let doc_name = || Value::from(name);
    match dialect {
        Dialect::SQLite => vec![
            Stmt::new(
                format!(
                    "DELETE FROM {TABLE} WHERE rowid IN \
                     (SELECT rowid FROM {KEY_TABLE} WHERE doctype = ? AND name = ?)"
                ),
                vec![doc(), doc_name()],
            ),
            Stmt::new(
                format!("DELETE FROM {KEY_TABLE} WHERE doctype = ? AND name = ?"),
                vec![doc(), doc_name()],
            ),
            Stmt::new(
                format!("INSERT INTO {TABLE} (doctype, name, body) VALUES (?, ?, ?)"),
                vec![doc(), doc_name(), Value::from(body)],
            ),
            Stmt::new(
                format!(
                    "INSERT INTO {KEY_TABLE} (doctype, name, rowid) \
                     VALUES (?, ?, last_insert_rowid())"
                ),
                vec![doc(), doc_name()],
            ),
        ],
        Dialect::Postgres => vec![Stmt::new(
            format!(
                "INSERT INTO {TABLE} (doctype, name, body) VALUES (?, ?, ?) \
                 ON CONFLICT (doctype, name) DO UPDATE SET body = EXCLUDED.body"
            ),
            vec![doc(), doc_name(), Value::from(body)],
        )],
        Dialect::MySQL => vec![Stmt::new(
            format!(
                "INSERT INTO {TABLE} (doctype, name, body) VALUES (?, ?, ?) \
                 ON DUPLICATE KEY UPDATE body = VALUES(body)"
            ),
            vec![doc(), doc_name(), Value::from(body)],
        )],
    }
}

/// Statements that drop `(doctype, name)` from the index.
///
/// SQLite removes the FTS row by the rowid the key table holds, then the key
/// row itself. The other backends keep their single primary-keyed delete.
#[must_use]
pub fn remove(dialect: Dialect, doctype: &str, name: &str) -> Vec<Stmt> {
    let doc = || Value::from(doctype);
    let doc_name = || Value::from(name);
    match dialect {
        Dialect::SQLite => vec![
            Stmt::new(
                format!(
                    "DELETE FROM {TABLE} WHERE rowid IN \
                     (SELECT rowid FROM {KEY_TABLE} WHERE doctype = ? AND name = ?)"
                ),
                vec![doc(), doc_name()],
            ),
            Stmt::new(
                format!("DELETE FROM {KEY_TABLE} WHERE doctype = ? AND name = ?"),
                vec![doc(), doc_name()],
            ),
        ],
        Dialect::Postgres | Dialect::MySQL => vec![Stmt::new(
            format!("DELETE FROM {TABLE} WHERE doctype = ? AND name = ?"),
            vec![doc(), doc_name()],
        )],
    }
}

/// The one-time backfill of SQLite's key table from the FTS rows it mirrors.
///
/// `None` for the backends that need no mirror. `OR IGNORE` makes the statement
/// idempotent, and the caller runs it only when the key table is empty, so a
/// normal boot never scans the index.
#[must_use]
pub fn backfill_keys(dialect: Dialect) -> Option<Stmt> {
    (dialect == Dialect::SQLite).then(|| {
        Stmt::raw(format!(
            "INSERT OR IGNORE INTO {KEY_TABLE} (doctype, name, rowid) \
             SELECT doctype, name, rowid FROM {TABLE}"
        ))
    })
}

/// Statements that drop every row of `doctypes` from the SQLite index.
///
/// Used once, when a build starts excluding the framework's log DocTypes: their
/// rows are history, not document text, and keeping them would leave a large
/// index that every write has to maintain. `None` for the other backends, whose
/// keyed delete is already cheap.
#[must_use]
pub fn purge(dialect: Dialect, doctypes: &[&str]) -> Option<Stmt> {
    if dialect != Dialect::SQLite || doctypes.is_empty() {
        return None;
    }
    let placeholders = vec!["?"; doctypes.len()].join(", ");
    Some(Stmt::new(
        format!("DELETE FROM {TABLE} WHERE doctype IN ({placeholders})"),
        doctypes
            .iter()
            .map(|doctype| Value::from(*doctype))
            .collect(),
    ))
}

/// SQLite's `optimize` command: merge the FTS segments after a bulk purge.
///
/// `None` for the other backends. The caller treats a failure as best effort:
/// the index still answers, it only keeps the tombstones.
#[must_use]
pub fn optimize(dialect: Dialect) -> Option<Stmt> {
    (dialect == Dialect::SQLite)
        .then(|| Stmt::raw(format!("INSERT INTO {TABLE}({TABLE}) VALUES('optimize')")))
}

/// Statement selecting the `name` column of every matching document.
///
/// The term is bound, never interpolated. A malformed term that the backend
/// still rejects is an error the caller turns into the Rust scan fallback.
#[must_use]
pub fn search(dialect: Dialect, doctype: &str, term: &str) -> Stmt {
    match dialect {
        Dialect::SQLite => Stmt::new(
            format!("SELECT name FROM {TABLE} WHERE doctype = ? AND {TABLE} MATCH ?"),
            vec![Value::from(doctype), Value::from(phrase(term))],
        ),
        Dialect::Postgres => Stmt::new(
            format!(
                "SELECT name FROM {TABLE} WHERE doctype = ? \
                 AND to_tsvector('simple', body) @@ plainto_tsquery('simple', ?)"
            ),
            vec![Value::from(doctype), Value::from(term)],
        ),
        Dialect::MySQL => Stmt::new(
            format!(
                "SELECT name FROM {TABLE} WHERE doctype = ? \
                 AND MATCH(body) AGAINST (? IN BOOLEAN MODE)"
            ),
            vec![Value::from(doctype), Value::from(phrase(term))],
        ),
    }
}

/// A double-quoted match phrase with the characters that would end it removed.
///
/// SQLite (`FTS5`) and MySQL (boolean mode) parse the match string as a query
/// language, so a raw term such as `p-1` would be read as `p` minus `1` and a
/// stray quote would be a syntax error. Quoting keeps a multi-token value
/// together as an adjacent phrase; dropping quotes and backslashes keeps the
/// phrase well formed.
fn phrase(term: &str) -> String {
    let cleaned: String = term.chars().filter(|c| *c != '"' && *c != '\\').collect();
    format!("\"{cleaned}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_dialect_gets_its_own_table_and_upsert() {
        let sqlite = ensure_statements(Dialect::SQLite);
        assert_eq!(sqlite.len(), 2, "FTS table and its key mirror");
        assert!(sqlite[0].contains("USING fts5"));
        assert!(sqlite[0].contains("tokenize='unicode61'"));
        assert!(sqlite[1].contains(KEY_TABLE));
        assert!(sqlite[1].contains("PRIMARY KEY (doctype, name)"));

        let pg = ensure_statements(Dialect::Postgres);
        assert_eq!(pg.len(), 2, "table and GIN index are separate statements");
        assert!(pg[0].contains("PRIMARY KEY (doctype, name)"));
        assert!(pg[1].contains("USING GIN (to_tsvector('simple', body))"));

        let mysql = ensure_statements(Dialect::MySQL);
        assert_eq!(mysql.len(), 1);
        assert!(mysql[0].contains("FULLTEXT KEY"));
        assert!(mysql[0].contains("ENGINE=InnoDB"));

        let sqlite_upsert = upsert(Dialect::SQLite, "T", "n", "b");
        assert_eq!(sqlite_upsert.len(), 4, "delete by rowid, key, insert, key");
        assert!(sqlite_upsert[0].sql().contains(KEY_TABLE));
        assert!(sqlite_upsert[3].sql().contains("last_insert_rowid()"));
        assert_eq!(upsert(Dialect::Postgres, "T", "n", "b").len(), 1);
        assert_eq!(upsert(Dialect::MySQL, "T", "n", "b").len(), 1);
        assert!(
            upsert(Dialect::MySQL, "T", "n", "b")[0]
                .sql()
                .contains("ON DUPLICATE KEY UPDATE")
        );
        assert!(
            upsert(Dialect::Postgres, "T", "n", "b")[0]
                .sql()
                .contains("ON CONFLICT")
        );
    }

    #[test]
    fn sqlite_removes_by_rowid_and_the_other_backends_by_key() {
        let sqlite = remove(Dialect::SQLite, "T", "n");
        assert_eq!(sqlite.len(), 2);
        assert!(sqlite[0].sql().contains("rowid IN"));
        assert!(sqlite[0].sql().contains(KEY_TABLE));
        assert!(
            sqlite[1]
                .sql()
                .starts_with("DELETE FROM _ferris_search_key")
        );

        let pg = remove(Dialect::Postgres, "T", "n");
        assert_eq!(pg.len(), 1);
        assert!(pg[0].sql().contains("WHERE doctype = ? AND name = ?"));
        assert_eq!(remove(Dialect::MySQL, "T", "n").len(), 1);
    }

    #[test]
    fn the_key_migration_purges_logs_and_backfills_once() {
        let backfill = backfill_keys(Dialect::SQLite).expect("SQLite mirrors its rowids");
        assert!(backfill.sql().contains("INSERT OR IGNORE"));
        assert!(backfill.sql().contains(KEY_TABLE));
        assert!(backfill_keys(Dialect::Postgres).is_none());

        let purge_stmt =
            purge(Dialect::SQLite, &["Audit Event", "Path Log"]).expect("SQLite purges");
        assert!(purge_stmt.sql().contains("doctype IN (?, ?)"));
        assert_eq!(purge_stmt.params().len(), 2);
        assert!(purge(Dialect::SQLite, &[]).is_none());
        assert!(purge(Dialect::Postgres, &["Audit Event"]).is_none());

        assert!(optimize(Dialect::SQLite).is_some());
        assert!(optimize(Dialect::MySQL).is_none());
    }

    #[test]
    fn search_binds_the_term_and_keeps_punctuation_inside_a_phrase() {
        let sqlite = search(Dialect::SQLite, "T", "p-1");
        assert!(sqlite.sql().contains("MATCH ?"));
        assert_eq!(sqlite.params().len(), 2);
        assert!(matches!(&sqlite.params()[1], Value::String(s) if s == "\"p-1\""));

        let pg = search(Dialect::Postgres, "T", "p-1");
        assert!(pg.sql().contains("plainto_tsquery('simple', ?)"));

        let mysql = search(Dialect::MySQL, "T", "p-1");
        assert!(mysql.sql().contains("IN BOOLEAN MODE"));
        assert!(matches!(&mysql.params()[1], Value::String(s) if s == "\"p-1\""));
    }

    #[test]
    fn a_quote_cannot_break_out_of_the_phrase() {
        let stmt = search(Dialect::SQLite, "T", "a\" b\\c");
        assert!(matches!(&stmt.params()[1], Value::String(s) if s == "\"a bc\""));
    }
}

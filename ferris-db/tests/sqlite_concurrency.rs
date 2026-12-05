//! File-backed SQLite concurrency check.
//!
//! SQLite used to be held to a single pooled connection, so every read queued
//! behind every write. With WAL and a `busy_timeout` the file can serve many
//! readers alongside one writer; this test opens an eight-connection pool,
//! starts eight writers and eight readers at once, and asserts that every
//! statement succeeds with no `database is locked`.
//!
//! It needs a real file rather than `:memory:`: a second in-memory connection
//! would see a different, empty database.

// The crate's remaining dependencies are used by the library, not this binary.
#![allow(unused_crate_dependencies)]

use ferris_core::{DatabaseConfig, DatabaseType, SslMode, Value};
use ferris_db::Stmt;
use std::path::{Path, PathBuf};

fn temp_database() -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferris-sqlite-concurrency-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |value| value.as_nanos())
    ))
}

fn config(path: &Path) -> DatabaseConfig {
    DatabaseConfig {
        r#type: DatabaseType::SQLite,
        name: path.to_string_lossy().into_owned(),
        max_connections: 8,
        min_connections: 0,
        connect_timeout_secs: 10,
        idle_timeout_secs: 30,
        max_lifetime_secs: 300,
        slow_query_ms: 0,
        ssl_mode: SslMode::Disable,
        schema: None,
        ..DatabaseConfig::default()
    }
}

fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("db-wal"));
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
}

/// Readers and writers share the file without one starving the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_concurrency_readers_and_writers_do_not_lock_each_other() {
    const WRITERS: i64 = 8;
    const READERS: i64 = 8;
    const ROWS_PER_WRITER: i64 = 25;
    const READS_PER_READER: i64 = 40;

    let path = temp_database();
    let db = ferris_db::open_unmanaged(&config(&path))
        .await
        .expect("the file opens with an eight-connection pool");

    db.execute_script(
        "CREATE TABLE tab_concurrency (\
         id VARCHAR(64) PRIMARY KEY, \
         worker INTEGER NOT NULL, \
         seq INTEGER NOT NULL)",
    )
    .await
    .expect("create the probe table");

    let mut tasks = Vec::new();

    for worker in 0..WRITERS {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            for seq in 0..ROWS_PER_WRITER {
                let id = format!("w{worker}-{seq}");
                db.execute(&Stmt::new(
                    "INSERT INTO tab_concurrency (id, worker, seq) VALUES (?, ?, ?)",
                    vec![Value::from(id), Value::from(worker), Value::from(seq)],
                ))
                .await
                .unwrap_or_else(|error| panic!("writer {worker} insert {seq} failed: {error}"));
            }
        }));
    }

    for reader in 0..READERS {
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            for _ in 0..READS_PER_READER {
                let row = db
                    .fetch_one(&Stmt::raw("SELECT COUNT(*) AS count FROM tab_concurrency"))
                    .await
                    .unwrap_or_else(|error| panic!("reader {reader} select failed: {error}"));
                let count = row.i64("count").expect("count decodes");
                assert!(
                    count <= WRITERS * ROWS_PER_WRITER,
                    "reader {reader} saw more rows than were written: {count}"
                );
            }
        }));
    }

    for task in tasks {
        task.await.expect("a reader or writer task panicked");
    }

    let row = db
        .fetch_one(&Stmt::raw("SELECT COUNT(*) AS count FROM tab_concurrency"))
        .await
        .expect("count the committed rows");
    assert_eq!(
        row.i64("count").unwrap(),
        WRITERS * ROWS_PER_WRITER,
        "every insert must be committed"
    );

    db.close().await;
    cleanup(&path);
}

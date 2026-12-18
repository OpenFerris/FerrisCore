//! Reproducible database benchmark for the document engine.
//!
//! Ignored by default; run it explicitly:
//!
//! ```sh
//! distrobox enter rust_env -- bash -lc 'cd FerrisCore && \
//!   cargo test -p ferris-document --test bench_db --release -- --ignored --nocapture'
//! ```
//!
//! SQLite is the default (a temporary file, `max_connections = 8`). For a live
//! server set `FERRIS_BENCH_DB=postgres` or `mysql` and the usual
//! `FERRIS_BENCH_{PG,MYSQL}_*` variables. The output is one JSON object per
//! case, so two runs can be compared mechanically.
//!
//! The benchmark measures the engine boundary, not the HTTP stack: create,
//! list, get and update at 1/8/32 concurrent tasks. It intentionally does not
//! install audit/integration/tag hooks; those are measured by the server
//! benchmark. This keeps the engine number attributable.
#![allow(unused_crate_dependencies)]

use ferris_core::Value;
use ferris_core::config::{DatabaseConfig, DatabaseType, SslMode};
use ferris_db::Db;
use ferris_document::{DocumentEngine, EngineContext, ListQuery};
use std::sync::Arc;
use std::time::Instant;

const CREATE_ITERS: usize = 100;
const READ_ITERS: usize = 300;
const CONCURRENCY: [usize; 3] = [1, 8, 32];

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn database() -> (DatabaseConfig, bool) {
    match std::env::var("FERRIS_BENCH_DB").as_deref() {
        Ok("postgres") | Ok("postgresql") => (
            DatabaseConfig {
                r#type: DatabaseType::Postgres,
                host: env("FERRIS_BENCH_PG_HOST", "127.0.0.1"),
                port: env("FERRIS_BENCH_PG_PORT", "5432").parse().unwrap_or(5432),
                name: env("FERRIS_BENCH_PG_DB", "ferris_test"),
                user: env("FERRIS_BENCH_PG_USER", "test"),
                password: env("FERRIS_BENCH_PG_PASSWORD", "test"),
                max_connections: 32,
                min_connections: 0,
                ssl_mode: SslMode::Disable,
                schema: None,
                ..DatabaseConfig::default()
            },
            false,
        ),
        Ok("mysql") | Ok("mariadb") => (
            DatabaseConfig {
                r#type: DatabaseType::MySQL,
                host: env("FERRIS_BENCH_MYSQL_HOST", "127.0.0.1"),
                port: env("FERRIS_BENCH_MYSQL_PORT", "3306")
                    .parse()
                    .unwrap_or(3306),
                name: env("FERRIS_BENCH_MYSQL_DB", "ferris_test"),
                user: env("FERRIS_BENCH_MYSQL_USER", "root"),
                password: env("FERRIS_BENCH_MYSQL_PASSWORD", "test"),
                max_connections: 32,
                min_connections: 0,
                ssl_mode: SslMode::Disable,
                schema: None,
                ..DatabaseConfig::default()
            },
            false,
        ),
        _ => {
            let path = std::env::temp_dir().join(format!(
                "ferris-bench-{}-{}.db",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |value| value.as_nanos())
            ));
            (
                DatabaseConfig {
                    r#type: DatabaseType::SQLite,
                    name: path.to_string_lossy().into_owned(),
                    max_connections: 8,
                    min_connections: 0,
                    ..DatabaseConfig::default()
                },
                true,
            )
        }
    }
}

struct Samples(Vec<u64>);

impl Samples {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn record(&mut self, elapsed: std::time::Duration) {
        self.0
            .push(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
    }

    fn report(&self, case: &str, op: &str, concurrency: usize, errors: usize) {
        if self.0.is_empty() {
            return;
        }
        let mut values = self.0.clone();
        values.sort_unstable();
        let p = |q: f64| values[((values.len() as f64 * q) as usize).min(values.len() - 1)];
        let mean = values.iter().map(|value| *value as u128).sum::<u128>() / values.len() as u128;
        println!(
            "{{\"case\":\"{case}\",\"op\":\"{op}\",\"concurrency\":{concurrency},\
             \"iters\":{},\"min_ns\":{},\"p50_ns\":{},\"p95_ns\":{},\"mean_ns\":{},\
             \"errors\":{errors}}}",
            values.len(),
            values[0],
            p(0.50),
            p(0.95),
            mean
        );
    }
}

async fn measure<F, Fut>(case: &str, op: &str, concurrency: usize, iterations: usize, make: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    let make = Arc::new(make);
    let mut samples = Samples::new();
    let mut errors = 0usize;
    let per_task = iterations.div_ceil(concurrency);
    let mut tasks = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let make = Arc::clone(&make);
        tasks.push(tokio::spawn(async move {
            let mut local = Vec::with_capacity(per_task);
            let mut local_errors = 0usize;
            for _ in 0..per_task {
                let started = Instant::now();
                if make().await {
                    local.push(started.elapsed());
                } else {
                    local_errors += 1;
                }
            }
            (local, local_errors)
        }));
    }
    for task in tasks {
        let (local, local_errors) = task.await.expect("benchmark task");
        for elapsed in local {
            samples.record(elapsed);
        }
        errors += local_errors;
    }
    samples.report(case, op, concurrency, errors);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "benchmark; run explicitly with --ignored --nocapture"]
async fn database_benchmark() {
    let (config, sqlite) = database();
    let db = ferris_db::create_pool(&config).await.expect("database");
    println!(
        "{{\"case\":\"meta\",\"op\":\"start\",\"backend\":\"{:?}\",\"max_connections\":{},\
         \"effective_connections\":{}}}",
        config.r#type,
        config.max_connections,
        ferris_db::effective_max_connections(&config)
    );

    // Create.
    for concurrency in CONCURRENCY {
        let doctype = format!("BenchCreate{concurrency}");
        let series = format!("BC{concurrency}-.#####");
        let engine = Arc::new(DocumentEngine::new(db.clone()));
        let iters = CREATE_ITERS;
        let make = {
            let engine = Arc::clone(&engine);
            let doctype = doctype.clone();
            let series = series.clone();
            move || {
                let engine = Arc::clone(&engine);
                let doctype = doctype.clone();
                let series = series.clone();
                async move {
                    let ctx = EngineContext::new(doctype, series).allow_anonymous(true);
                    match engine
                        .create(&ctx, ferris_core::value!({ "title": "bench" }))
                        .await
                    {
                        Ok(_) => true,
                        Err(error) => {
                            use std::sync::atomic::{AtomicUsize, Ordering};
                            static SHOWN: AtomicUsize = AtomicUsize::new(0);
                            if SHOWN.fetch_add(1, Ordering::Relaxed) < 8 {
                                eprintln!("bench create error: {error}");
                            }
                            false
                        }
                    }
                }
            }
        };
        measure("create", "create", concurrency, iters, make).await;
        cleanup(&db, &doctype).await;
    }

    // Seed one table for the read cases.
    let doctype = "BenchRead".to_string();
    let engine = Arc::new(DocumentEngine::new(db.clone()));
    let ctx = EngineContext::new(doctype.clone(), "BR-.#####").allow_anonymous(true);
    let mut names = Vec::new();
    for _ in 0..100 {
        let document = engine
            .create(&ctx, ferris_core::value!({ "title": "bench" }))
            .await
            .expect("seed");
        names.push(
            document
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
    }
    let names = Arc::new(names);

    for concurrency in CONCURRENCY {
        let engine = Arc::clone(&engine);
        let make = {
            let engine = Arc::clone(&engine);
            move || {
                let engine = Arc::clone(&engine);
                async move {
                    let ctx = EngineContext::new("BenchRead", "BR-.#####").allow_anonymous(true);
                    let query = ListQuery {
                        limit: Some(20),
                        ..Default::default()
                    };
                    engine.list(&ctx, &query).await.is_ok()
                }
            }
        };
        measure("list", "list_page_20", concurrency, READ_ITERS, make).await;
    }

    for concurrency in CONCURRENCY {
        let engine = Arc::clone(&engine);
        let names = Arc::clone(&names);
        let make = {
            let engine = Arc::clone(&engine);
            let names = Arc::clone(&names);
            move || {
                let engine = Arc::clone(&engine);
                let names = Arc::clone(&names);
                async move {
                    let ctx = EngineContext::new("BenchRead", "BR-.#####").allow_anonymous(true);
                    let index = fastrand(names.len());
                    engine.get(&ctx, &names[index]).await.is_ok()
                }
            }
        };
        measure("get", "get", concurrency, READ_ITERS, make).await;
    }

    for concurrency in CONCURRENCY {
        let engine = Arc::clone(&engine);
        let names = Arc::clone(&names);
        let make = {
            let engine = Arc::clone(&engine);
            let names = Arc::clone(&names);
            move || {
                let engine = Arc::clone(&engine);
                let names = Arc::clone(&names);
                async move {
                    let ctx = EngineContext::new("BenchRead", "BR-.#####").allow_anonymous(true);
                    let index = fastrand(names.len());
                    match engine
                        .update(
                            &ctx,
                            &names[index],
                            ferris_core::value!({ "title": "bench-updated" }),
                        )
                        .await
                    {
                        Ok(_) => true,
                        Err(error) => {
                            use std::sync::atomic::{AtomicUsize, Ordering};
                            static SHOWN: AtomicUsize = AtomicUsize::new(0);
                            if SHOWN.fetch_add(1, Ordering::Relaxed) < 8 {
                                eprintln!("bench update error: {error}");
                            }
                            false
                        }
                    }
                }
            }
        };
        measure("update", "update", concurrency, READ_ITERS, make).await;
    }

    cleanup(&db, "BenchRead").await;
    if sqlite {
        let path = config.name.clone();
        db.close().await;
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{path}-wal"));
        let _ = std::fs::remove_file(format!("{path}-shm"));
    }
}

/// A cheap per-process pseudo-random index; the benchmark does not need a
/// cryptographic source.
fn fastrand(len: usize) -> usize {
    use std::cell::Cell;
    thread_local! {
        static STATE: Cell<u64> = const { Cell::new(0x9e37_79b9_7f4a_7c15) };
    }
    STATE.with(|state| {
        let mut value = state.get();
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        state.set(value);
        (value as usize) % len.max(1)
    })
}

async fn cleanup(db: &Db, doctype: &str) {
    if let Ok(table) = ferris_schema::migration::document_table(doctype) {
        let _ = db.drop_table(&table).await;
    }
}

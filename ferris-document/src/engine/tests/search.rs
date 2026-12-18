use super::*;
use std::collections::HashSet;

/// A `DocType` with metadata, because the search index is ensured by
/// `ensure_table` only for `DocType`s the registry knows: an ad-hoc test name
/// would keep the Rust scan and prove nothing.
const DOCTYPE: &str = "FtsSearchProbe";

fn register() {
    ferris_schema::register_doctype(DoctypeMeta {
        name: DOCTYPE.to_string(),
        fields: vec![field("title", "Data", 0)],
        ..Default::default()
    });
}

async fn create(engine: &DocumentEngine, ctx: &EngineContext<'_>, title: &str) -> String {
    let document = engine
        .create(ctx, ferris_core::value!({ "title": title }))
        .await
        .unwrap();
    document
        .get("name")
        .and_then(Value::as_str)
        .expect("created document has a name")
        .to_string()
}

async fn search_names(engine: &DocumentEngine, term: &str) -> HashSet<String> {
    crate::engine::search::names(engine.db(), DOCTYPE, term)
        .await
        .unwrap()
}

/// The end-to-end contract of the index: writes populate it, an update moves
/// the hit, a delete removes it, and `list` uses it instead of the blob scan.
///
/// A build without FTS5 takes the other branch: `ensure` fails, and the same
/// `list` search must still answer, through the Rust scan.
#[tokio::test]
async fn full_text_index_answers_search_and_tracks_writes() {
    register();
    let engine = engine().await;
    let ctx = EngineContext::new(DOCTYPE, "").allow_anonymous(true);
    // Exercises the integration point: metadata exists, so `ensure_table` runs
    // the search DDL itself.
    engine.ensure_table(DOCTYPE).await.unwrap();

    if let Err(error) = crate::engine::search::ensure(engine.db()).await {
        eprintln!("FTS5 unavailable ({error}); asserting the Rust scan fallback");
        assert!(!crate::engine::search::ready(engine.db()));
        let name = create(&engine, &ctx, "needle in a haystack").await;
        let params = crate::ListQuery {
            search: Some("needle".to_string()),
            ..Default::default()
        };
        let (documents, total) = engine.list(&ctx, &params).await.unwrap();
        assert_eq!(total, 1, "the scan fallback must still find the document");
        assert_eq!(
            documents[0].get("name").and_then(Value::as_str),
            Some(name.as_str())
        );
        return;
    }
    assert!(crate::engine::search::ready(engine.db()));

    let alpha = create(&engine, &ctx, "needle alpha").await;
    let beta = create(&engine, &ctx, "nothing here").await;
    assert_eq!(
        search_names(&engine, "needle").await,
        HashSet::from([alpha.clone()]),
        "only the document containing the token is indexed"
    );

    // Proof that `list` no longer scans in Rust: a row written around the
    // engine is absent from the index, so the scan would find it and the index
    // path must not. `name` and `title` are the only columns that have to be
    // right.
    let table = ferris_schema::migration::document_table(DOCTYPE).unwrap();
    engine
        .db()
        .execute(&Stmt::new(
            format!(
                "INSERT INTO {table} \
                 (name, owner, docstatus, creation, modified, title) \
                 VALUES (?, ?, ?, ?, ?, ?)"
            ),
            vec![
                Value::from("unindexed"),
                Value::Null,
                Value::from(0_i64),
                Value::from(1_i64),
                Value::from(1_i64),
                Value::from("needle phantom"),
            ],
        ))
        .await
        .unwrap();

    let params = crate::ListQuery {
        search: Some("needle".to_string()),
        ..Default::default()
    };
    let (documents, total) = engine.list(&ctx, &params).await.unwrap();
    assert_eq!(total, 1, "the index answered; the Rust scan did not run");

    assert_eq!(
        documents[0].get("name").and_then(Value::as_str),
        Some(alpha.as_str())
    );

    // Intersection with an existing `only_names`: the search may only narrow.
    let params = crate::ListQuery {
        search: Some("needle".to_string()),
        only_names: Some(HashSet::from([beta.clone()])),
        ..Default::default()
    };
    let (documents, total) = engine.list(&ctx, &params).await.unwrap();
    assert_eq!(total, 0);
    assert!(documents.is_empty());

    let params = crate::ListQuery {
        search: Some("needle".to_string()),
        only_names: Some(HashSet::from([alpha.clone()])),
        ..Default::default()
    };
    let (_, total) = engine.list(&ctx, &params).await.unwrap();
    assert_eq!(total, 1);

    // An update replaces the indexed body instead of appending to it.
    engine
        .update(
            &ctx,
            &alpha,
            ferris_core::value!({ "title": "haystack only" }),
        )
        .await
        .unwrap();
    assert!(
        search_names(&engine, "needle").await.is_empty(),
        "the old token must be gone after the update"
    );
    assert_eq!(
        search_names(&engine, "haystack").await,
        HashSet::from([alpha.clone()])
    );

    // A delete takes the name out of the index.
    engine.delete(&ctx, &alpha).await.unwrap();
    assert!(search_names(&engine, "haystack").await.is_empty());

    // Token semantics, not substring: `alphabet` is a different token.
    create(&engine, &ctx, "alphabet soup").await;
    assert!(
        search_names(&engine, "alpha").await.is_empty(),
        "the index matches whole tokens, not substrings"
    );

    // `ferris migrate` calls this after the schema backfill: a row written
    // around the engine becomes searchable without a rewrite through it.
    let rebuilt = engine.reindex_search(DOCTYPE).await.unwrap();
    assert!(rebuilt >= 1, "reindexed {rebuilt} rows");
    let names = search_names(&engine, "needle").await;
    assert!(names.contains("unindexed"), "{names:?}");
}

/// The full-text body must carry document text, never credentials.
///
/// The index is written from the same document the row is built from, so a
/// `Password` column (an Argon2 hash by then) and a `Secret` column (ciphertext)
/// would land in `_ferris_search` unless the engine filters them by fieldtype.
#[tokio::test]
async fn credential_columns_are_not_indexed() {
    const SECRET_DOCTYPE: &str = "FtsSecretProbe";
    install_test_hasher();
    install_test_keyring();
    ferris_schema::register_doctype(DoctypeMeta {
        name: SECRET_DOCTYPE.to_string(),
        fields: vec![
            field("title", "Data", 0),
            ferris_schema::FieldMeta::password("password"),
            ferris_schema::FieldMeta::secret("secret"),
        ],
        ..Default::default()
    });

    let engine = engine().await;
    engine.ensure_table(SECRET_DOCTYPE).await.unwrap();
    if crate::engine::search::ensure(engine.db()).await.is_err() {
        eprintln!("FTS5 unavailable; nothing to assert");
        return;
    }
    let ctx = EngineContext::new(SECRET_DOCTYPE, "").allow_anonymous(true);
    let created = engine
        .create(
            &ctx,
            ferris_core::value!({
                "title": "visible needle",
                "password": "CorrectHorse1!",
                "secret": "top-secret-value"
            }),
        )
        .await
        .unwrap();
    let name = created
        .get("name")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();

    let hits = crate::engine::search::names(engine.db(), SECRET_DOCTYPE, "needle")
        .await
        .unwrap();
    assert!(hits.contains(&name), "the title is indexed");

    // The stored values are the hash and the ciphertext; a slice of either must
    // not be findable through the index.
    let table = crate::engine::table_name(SECRET_DOCTYPE).unwrap();
    let row = engine
        .db()
        .fetch_one(&Stmt::new(
            format!("SELECT password, secret FROM {table} WHERE name = ?"),
            vec![Value::from(name.as_str())],
        ))
        .await
        .unwrap();
    for column in ["password", "secret"] {
        let stored = row.opt_str(column).unwrap_or_default();
        assert!(!stored.is_empty(), "{column} was stored");
        let token = alphanumeric_slice(&stored).unwrap_or_else(|| panic!("{column} has text"));
        let hits = crate::engine::search::names(engine.db(), SECRET_DOCTYPE, &token)
            .await
            .unwrap();
        assert!(
            !hits.contains(&name),
            "{column} reached the full-text index"
        );
    }
    // The plaintext of neither value is searchable either.
    for term in ["CorrectHorse", "topsecretvalue"] {
        let hits = crate::engine::search::names(engine.db(), SECRET_DOCTYPE, term)
            .await
            .unwrap();
        assert!(!hits.contains(&name), "plaintext {term} reached the index");
    }
}

/// `ensure_table` creates the `creation` index the append-only log views sort
/// by, outside the checksummed `document_indexes` list.
#[tokio::test]
async fn ensure_table_indexes_the_log_sort_column() {
    register();
    let engine = engine().await;
    let table = engine.ensure_table(DOCTYPE).await.unwrap();
    let index = format!("idx_{table}_creation");
    let found = engine
        .db()
        .fetch_optional(&Stmt::new(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = ?",
            vec![Value::from(index.clone())],
        ))
        .await
        .unwrap();
    assert!(found.is_some(), "missing {index}");
}

/// The framework's append-only log tables are not document text: they stay out
/// of the index, and list search for one still answers through the Rust scan.
#[tokio::test]
async fn framework_logs_stay_out_of_the_index_and_use_the_scan() {
    const LOG: &str = "Path Log";
    ferris_schema::register_doctype(DoctypeMeta {
        name: LOG.to_string(),
        fields: vec![field("title", "Data", 0)],
        ..Default::default()
    });
    let engine = engine().await;
    let ctx = EngineContext::new(LOG, "").allow_anonymous(true);
    engine.ensure_table(LOG).await.unwrap();

    let name = create(&engine, &ctx, "needle in the log").await;
    let params = crate::ListQuery {
        search: Some("needle".to_string()),
        ..Default::default()
    };
    let (documents, total) = engine.list(&ctx, &params).await.unwrap();
    assert_eq!(total, 1, "the Rust scan must find the log row");
    assert_eq!(
        documents[0].get("name").and_then(Value::as_str),
        Some(name.as_str())
    );

    if crate::engine::search::ready(engine.db()) {
        let rows = engine
            .db()
            .fetch_all(&Stmt::new(
                "SELECT name FROM _ferris_search WHERE doctype = ?",
                vec![Value::from(LOG)],
            ))
            .await
            .unwrap();
        assert!(rows.is_empty(), "a log row reached the full-text index");
        assert_eq!(engine.reindex_search(LOG).await.unwrap(), 0);
    }
}

/// The longest run of alphanumerics in `text`, which a tokenizer keeps as one
/// token. The whole run, not a prefix: a full-text match is a token match, so a
/// prefix would be invisible even when the value *is* indexed.
fn alphanumeric_slice(text: &str) -> Option<String> {
    let mut best = String::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            current.push(ch);
        } else if current.len() > best.len() {
            best = std::mem::take(&mut current);
        } else {
            current.clear();
        }
    }
    if current.len() > best.len() {
        best = current;
    }
    (best.len() >= 12).then_some(best)
}

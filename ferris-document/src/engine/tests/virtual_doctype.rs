//! Virtual DocType providers (audit A9).
//!
//! The engine delegates every operation of a `DocType` declared `is_virtual` to
//! the provider registered for it. These tests pin the two halves that used to
//! be wrong or missing:
//!
//! * `list` reports the provider's [`VirtualDoctypeProvider::count`] as the
//!   total, never the page length — a paginating provider that answers 2 rows
//!   of 10 must say `10`;
//! * a provider that only implements the required methods keeps the historical
//!   behaviour (the default `count` counts what `list` returned);
//! * a virtual `DocType` with no provider is a typed error, not a panic.
//!
//! The registry is process-wide, so each test uses its own `DocType` name.

use super::*;
use crate::{VirtualDoctypeProvider, register_virtual_doctype};
use ferris_core::Result as CoreResult;
use std::sync::Arc;

/// Ten documents, each `{ name, title, idx }`.
fn rows() -> Vec<Value> {
    (0..10)
        .map(|i| {
            let mut row = HashMap::new();
            row.insert("name".to_string(), Value::from(format!("row-{i}")));
            row.insert("title".to_string(), Value::from(format!("Row {i}")));
            row.insert("idx".to_string(), Value::from(i));
            Value::Object(row)
        })
        .collect()
}

fn virtual_meta(name: &str) -> DoctypeMeta {
    DoctypeMeta {
        name: name.to_string(),
        is_virtual: true,
        fields: vec![field("title", "Data", 0), field("idx", "Int", 0)],
        ..Default::default()
    }
}

/// A provider that honours `limit`/`offset` in `list` and answers the real
/// total in `count` — the shape a remote/WASM data source has.
struct PaginatingProvider {
    rows: Vec<Value>,
}

impl VirtualDoctypeProvider for PaginatingProvider {
    fn list(&self, _ctx: &EngineContext<'_>, query: &crate::ListQuery) -> CoreResult<Vec<Value>> {
        let offset = query.offset.unwrap_or(0) as usize;
        let limit = query.limit.unwrap_or(20) as usize;
        Ok(self.rows.iter().skip(offset).take(limit).cloned().collect())
    }

    fn get(&self, _ctx: &EngineContext<'_>, name: &str) -> CoreResult<Value> {
        self.rows
            .iter()
            .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
            .cloned()
            .ok_or_else(|| {
                Error::Document(DocumentError::NotFound {
                    doctype: "VirtualPaged".to_string(),
                    name: name.to_string(),
                })
            })
    }

    fn create(&self, _ctx: &EngineContext<'_>, data: Value) -> CoreResult<Value> {
        let mut stored = data;
        let name = stored
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("created")
            .to_string();
        stored.set("name".to_string(), Value::from(name));
        Ok(stored)
    }

    fn update(&self, _ctx: &EngineContext<'_>, name: &str, data: Value) -> CoreResult<Value> {
        let mut stored = data;
        stored.set("name".to_string(), Value::from(name));
        Ok(stored)
    }

    fn delete(&self, _ctx: &EngineContext<'_>, _name: &str) -> CoreResult<()> {
        Ok(())
    }

    /// The total ignores the page the query asks for.
    fn count(&self, _ctx: &EngineContext<'_>, _query: &crate::ListQuery) -> CoreResult<u64> {
        Ok(self.rows.len() as u64)
    }
}

/// A provider that only implements the required methods (no `count`): the
/// default total is what `list` returned, which is right when `list` ignores
/// pagination.
struct WholeSetProvider {
    rows: Vec<Value>,
}

impl VirtualDoctypeProvider for WholeSetProvider {
    fn list(&self, _ctx: &EngineContext<'_>, _query: &crate::ListQuery) -> CoreResult<Vec<Value>> {
        Ok(self.rows.clone())
    }

    fn get(&self, _ctx: &EngineContext<'_>, name: &str) -> CoreResult<Value> {
        self.rows
            .iter()
            .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
            .cloned()
            .ok_or_else(|| {
                Error::Document(DocumentError::NotFound {
                    doctype: "VirtualWhole".to_string(),
                    name: name.to_string(),
                })
            })
    }

    fn create(&self, _ctx: &EngineContext<'_>, data: Value) -> CoreResult<Value> {
        Ok(data)
    }

    fn update(&self, _ctx: &EngineContext<'_>, _name: &str, data: Value) -> CoreResult<Value> {
        Ok(data)
    }

    fn delete(&self, _ctx: &EngineContext<'_>, _name: &str) -> CoreResult<()> {
        Ok(())
    }
}

/// A9: `limit=2` on a 10-row source returns 2 rows and `total = 10`.
#[tokio::test]
async fn list_reports_the_provider_count_not_the_page_length() {
    register_virtual_doctype(
        "VirtualPaged",
        Arc::new(PaginatingProvider { rows: rows() }),
    );
    let engine = engine().await;
    let meta = virtual_meta("VirtualPaged");
    let ctx = EngineContext::new("VirtualPaged", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let first = crate::ListQuery {
        limit: Some(2),
        ..Default::default()
    };
    let (documents, total) = engine.list(&ctx, &first).await.unwrap();
    assert_eq!(documents.len(), 2, "the page carries two rows");
    assert_eq!(total, 10, "the total is the provider's count, not the page");

    let second = crate::ListQuery {
        limit: Some(2),
        offset: Some(2),
        ..Default::default()
    };
    let (documents, total) = engine.list(&ctx, &second).await.unwrap();
    assert_eq!(
        documents
            .iter()
            .map(|row| row.get("name").and_then(Value::as_str).unwrap_or(""))
            .collect::<Vec<_>>(),
        vec!["row-2", "row-3"]
    );
    assert_eq!(total, 10, "the total does not move with the page");
}

/// The default `count` keeps the historical contract: `list`'s length.
#[tokio::test]
async fn the_default_count_is_the_list_length() {
    register_virtual_doctype("VirtualWhole", Arc::new(WholeSetProvider { rows: rows() }));
    let engine = engine().await;
    let meta = virtual_meta("VirtualWhole");
    let ctx = EngineContext::new("VirtualWhole", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let (documents, total) = engine
        .list(&ctx, &crate::ListQuery::default())
        .await
        .unwrap();
    assert_eq!(documents.len(), 10);
    assert_eq!(total, 10);
}

/// A virtual `DocType` whose app registered no provider is a typed error: the
/// engine never falls back to an empty `tab…` table.
#[tokio::test]
async fn a_missing_provider_is_a_typed_error() {
    let engine = engine().await;
    let meta = virtual_meta("VirtualNobody");
    let ctx = EngineContext::new("VirtualNobody", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let error = engine
        .list(&ctx, &crate::ListQuery::default())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Document(DocumentError::VirtualDoctypeProviderMissing { ref doctype })
            if doctype == "VirtualNobody"
    ));

    let error = engine.get(&ctx, "any").await.unwrap_err();
    assert!(matches!(
        error,
        Error::Document(DocumentError::VirtualDoctypeProviderMissing { ref doctype })
            if doctype == "VirtualNobody"
    ));
}

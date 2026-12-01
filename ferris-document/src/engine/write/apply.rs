use super::super::support::*;
use super::super::*;
use super::update::{UpdatedDocument, run_update_after_hooks};
use ferris_core::hooks::HookPoint;
use ferris_core::{DocumentError, Error, Result, Value};
use ferris_db::Tx;

impl DocumentEngine {
    /// Apply a batch of writes across DocTypes as **one** transaction.
    ///
    /// Every op runs against a single open transaction: the first failure
    /// (validation, permission, name conflict, missing row) aborts the batch
    /// and rolls the whole thing back, so a multi-DocType hook cannot leave a
    /// half-written page behind. Per-document before-hooks run as usual; the
    /// after-hooks (`AfterInsert`/`AfterSave`/`OnUpdate`/…) are **collected**
    /// inside the transaction and **delivered** once the whole batch has
    /// committed, in op order. A reverted batch therefore announces nothing,
    /// and a hook that re-reads the row sees the committed state. `Delete` ops
    /// behave the same way (`OnTrash`/`AfterDelete` after the commit).
    /// Returns the documents written by `Upsert`/`Update` ops, in op order
    /// (`Delete` contributes none).
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError::Invalid`] for an unknown op kind or a
    /// Single-DocType `Upsert` (a Single is materialised through `save_single`),
    /// and whatever the failing op itself returns. An after-hook error surfaces
    /// after the commit, the same contract as a single `create`/`update`.
    pub async fn apply(&self, ops: Vec<ApplyOp<'_>>) -> Result<Vec<Value>> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        // A Virtual DocType has no shared SQL transaction: its provider owns
        // storage and may not be re-entrant. Delegating the batch one call at a
        // time would silently lose the atomicity `apply` promises, so refuse it
        // and send the caller to `create`/`update`/`delete`.
        if let Some(op) = ops.iter().find(|op| is_virtual(&op.ctx)) {
            return Err(Error::Validation(ValidationError::Invalid(format!(
                "`{}` is a Virtual DocType; `apply` cannot batch it because its provider owns storage",
                op.ctx.doctype
            ))));
        }
        // Ensure every table and resolve the shared cascade set *before*
        // opening the transaction: a DDL statement must never run inside it.
        for op in &ops {
            self.ensure_table_with(&op.ctx.doctype, op.ctx.meta).await?;
        }
        // `tab_series` too: an `Upsert` that lands as an insert mints a name
        // inside the transaction (see `prepare_insert_checked`), and the naming
        // counter's table must already exist because `bump_via` deliberately
        // runs no DDL.
        crate::naming::NamingSeriesStore::ensure_table(&self.db).await?;
        // `tab_version` as well, when history is recorded: created here so it is
        // seen by `existing_side_tables` (a delete op then cascades it) and so
        // the in-transaction recording runs no DDL (DOC7).
        self.ensure_runtime_tables().await?;
        let side_tables = self.existing_side_tables().await?;

        let mut tx = self.db.begin().await?;
        let mut out = Vec::with_capacity(ops.len());
        let mut deleted: Vec<Option<Value>> = Vec::with_capacity(ops.len());
        let mut deferred: Vec<DeferredWrite<'_, '_>> = Vec::with_capacity(ops.len());
        let result = self
            .apply_all(
                &mut tx,
                &ops,
                &side_tables,
                &mut out,
                &mut deleted,
                &mut deferred,
            )
            .await;
        match result {
            Ok(()) => {
                tx.commit().await?;
                // The row is committed: the collected after-hooks and the final
                // projection run now, once, in op order. `deferred` is dropped
                // unused on the error path, so a reverted batch is silent.
                run_deferred_hooks(&mut out, deferred).await?;
                run_deleted_hooks(&ops, &mut deleted).await?;
                Ok(out)
            }
            Err(e) => {
                // The whole batch rolls back: nothing an op wrote survives.
                tx.rollback().await.ok();
                Err(e)
            }
        }
    }

    /// The write loop of [`Self::apply`], split out so the transaction stays
    /// borrowed for the whole batch and is unwound exactly once.
    ///
    /// Every successful non-delete op pushes its raw row to `out` and records
    /// the after-work in `deferred`; neither the after-hooks nor the virtual
    /// projection run here.
    pub(super) async fn apply_all<'a, 'm>(
        &self,
        tx: &mut Tx,
        ops: &'a [ApplyOp<'m>],
        side_tables: &[String],
        out: &mut Vec<Value>,
        deleted: &mut Vec<Option<Value>>,
        deferred: &mut Vec<DeferredWrite<'a, 'm>>,
    ) -> Result<()> {
        for op in ops {
            let mut sink = WriteSink::Tx(&mut *tx);
            match &op.op {
                ApplyKind::Upsert(data) => {
                    let (document, kind) =
                        self.apply_upsert(&mut sink, &op.ctx, data.clone()).await?;
                    let name = document
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    // The raw row travels with the deferred work; `out` only
                    // reserves its slot until the projection is delivered.
                    deferred.push(DeferredWrite {
                        ctx: &op.ctx,
                        out_index: out.len(),
                        name,
                        document,
                        kind,
                    });
                    out.push(Value::Null);
                    deleted.push(None);
                }
                ApplyKind::Update { name, data } => {
                    let table = table_name(&op.ctx.doctype)?;
                    let updated = self
                        .update_via(&mut sink, &table, &op.ctx, name, data.clone())
                        .await?;
                    deferred.push(DeferredWrite {
                        ctx: &op.ctx,
                        out_index: out.len(),
                        name: name.clone(),
                        document: updated.document,
                        kind: DeferredKind::Update {
                            submitted: updated.submitted,
                            changed: updated.changed,
                        },
                    });
                    out.push(Value::Null);
                    deleted.push(None);
                }
                ApplyKind::Delete { name } => {
                    let table = table_name(&op.ctx.doctype)?;
                    let removed = self
                        .delete_via(&mut sink, &table, &op.ctx, name, side_tables)
                        .await?;
                    deleted.push(Some(removed));
                }
            }
        }
        Ok(())
    }

    /// The `upsert` body of an [`ApplyKind::Upsert`] op, inside `sink`.
    ///
    /// Reads first (inside the transaction): an existing row updates, a missing
    /// one inserts — the same create-or-update contract as `docstore::upsert`.
    /// The returned kind tells the batch which after-points the row needs; both
    /// are delivered only once the batch commits.
    pub(super) async fn apply_upsert(
        &self,
        sink: &mut WriteSink<'_>,
        ctx: &EngineContext<'_>,
        data: Value,
    ) -> Result<(Value, DeferredKind)> {
        if is_single(ctx) {
            return Err(Error::Document(
                ferris_core::DocumentError::SingleNotCreatable {
                    doctype: ctx.doctype.clone(),
                },
            ));
        }
        let name = data
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        match read_row_via(sink, &self.db, &ctx.doctype, &name, ctx.meta).await {
            Ok(_) => {
                let table = table_name(&ctx.doctype)?;
                let UpdatedDocument {
                    document,
                    submitted,
                    changed,
                } = self.update_via(sink, &table, ctx, &name, data).await?;
                Ok((document, DeferredKind::Update { submitted, changed }))
            }
            Err(Error::Document(DocumentError::NotFound { .. })) => {
                let prepared = self
                    .prepare_insert_checked(ctx, None, data, true, sink)
                    .await?;
                let document = insert_row(sink, &prepared, ctx).await?;
                let name = document
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                self.record_version(
                    sink,
                    ctx,
                    &name,
                    &document,
                    crate::versioning::ChangeType::Create,
                )
                .await?;
                Ok((document, DeferredKind::Insert))
            }
            Err(e) => Err(e),
        }
    }
}

/// What one committed row still owes: its after-points and virtual projection.
pub(super) struct DeferredWrite<'a, 'm> {
    ctx: &'a EngineContext<'m>,
    /// The slot in `apply`'s output this row projects into.
    out_index: usize,
    name: String,
    document: Value,
    kind: DeferredKind,
}

/// Which after-points a committed batch row needs, captured inside the
/// transaction (the `submitted`/`changed` flags describe the persisted state).
pub(super) enum DeferredKind {
    /// An `Upsert` that landed as an insert: `AfterInsert` then `OnUpdate`.
    Insert,
    /// An update (or an `Upsert` that found a row): the after-save points.
    Update { submitted: bool, changed: bool },
}

/// Deliver the collected after-hooks for every committed row, in op order.
///
/// Each document runs the exact point sequence its single-call counterpart
/// uses (`run_after_insert_hooks` / `run_update_after_hooks`), then its virtual
/// projection is recomputed from the post-hook document — the same value the
/// single-call paths return.
async fn run_deferred_hooks(out: &mut [Value], deferred: Vec<DeferredWrite<'_, '_>>) -> Result<()> {
    for mut write in deferred {
        match write.kind {
            DeferredKind::Insert => {
                run_after_insert_hooks(write.ctx, &write.name, &mut write.document).await?;
            }
            DeferredKind::Update { submitted, changed } => {
                run_update_after_hooks(
                    write.ctx,
                    &write.name,
                    &mut write.document,
                    submitted,
                    changed,
                )
                .await?;
            }
        }
        out[write.out_index] = virtual_read(write.ctx, write.document)?;
    }
    Ok(())
}

/// Run the post-delete lifecycle for every `Delete` op, **after** the batch
/// committed.
///
/// `OnTrash` first (the historical Ferris point), then `AfterDelete` (Frappe's
/// `after_delete`). Each op keeps its own context, so `write-disposition.silent`
/// on a delete suppresses only the plugin forwarder of that op; the other global
/// hooks still observe the removal. A hook error surfaces after the commit, the
/// same contract as a single [`DocumentEngine::delete`].
async fn run_deleted_hooks(ops: &[ApplyOp<'_>], deleted: &mut [Option<Value>]) -> Result<()> {
    for (op, document) in ops.iter().zip(deleted.iter_mut()) {
        let ApplyKind::Delete { name } = &op.op else {
            continue;
        };
        let Some(document) = document.as_mut() else {
            continue;
        };
        run_hooks(&op.ctx, name, document, false, HookPoint::OnTrash).await?;
        run_hooks(&op.ctx, name, document, false, HookPoint::AfterDelete).await?;
    }
    Ok(())
}

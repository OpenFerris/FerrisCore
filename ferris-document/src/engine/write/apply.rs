use super::super::support::*;
use super::super::*;
use super::docstatus::after_docstatus_points;
use super::idempotency::{self, AppCommandScope};
use super::update::{UpdatedDocument, run_update_after_hooks};
use ferris_core::hooks::{DocStatus, HookPoint};
use ferris_core::{DocumentError, Error, Result, ValidationError, Value};
use ferris_db::Tx;
use std::collections::HashMap;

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
    ///
    /// [`ApplyKind::Submit`] and [`ApplyKind::Cancel`] are lifecycle ops that
    /// run **inside the same batch transaction** (`set_docstatus_in_tx`): the
    /// before-points and the persisted transition are part of the batch, so a
    /// single `apply` can create a document and submit it, and a failure rolls
    /// the transition back with everything else. Its after-points
    /// (`OnSubmit`/`OnCancel`/`OnUpdate`/`OnChange`) are delivered after the
    /// commit with the rest of the batch.
    ///
    /// ## Batch references
    ///
    /// [`ApplyOp::reference`] names a row whose real `name` the caller cannot
    /// know yet — a document a `create`/`upsert` mints from a naming series.
    /// The op registers `handle -> name` once its row is written (inside the
    /// transaction), and a later `update`/`delete`/`submit`/`cancel` addresses
    /// the same row by passing `reference` instead of `name`. A handle must be
    /// unique in the batch (a duplicate is a
    /// [`ValidationError::Invalid`]) and only resolves to a row written
    /// **earlier**, so the result never depends on a forward reference.
    ///
    /// A document body may use `{"$ref": "<handle>"}` as a field value; the
    /// engine replaces it with the resolved name before validation and writing.
    /// The substitution is recursive through objects and arrays, so a child
    /// table row can link to a document created earlier in the batch. An
    /// unknown handle, a `$ref` object with extra keys, or a non-string `$ref`
    /// value is [`ValidationError::Invalid`]. A plain string is never treated
    /// as a reference.
    ///
    /// Returns the documents written by every non-delete op, in op order
    /// (`Create`/`Upsert`/`Update`/`Submit`/`Cancel` contribute the row as
    /// persisted; `Delete` contributes none).
    ///
    /// # Errors
    ///
    /// Returns [`ValidationError::Invalid`] for an unknown op kind or a
    /// Single-DocType `Create`/`Upsert` (a Single is materialised through
    /// `save_single`), [`DocumentError::InvalidTransition`] for a submit of an
    /// already-submitted document or a cancel of a draft, and whatever the
    /// failing op itself returns. An after-hook error surfaces after the commit,
    /// the same contract as a single `create`/`update`.
    pub async fn apply(&self, ops: Vec<ApplyOp<'_>>) -> Result<Vec<Value>> {
        self.apply_inner(ops, None).await
    }

    /// Apply a batch idempotently, scoped to `(app, key)`.
    ///
    /// The command row is written in the **same transaction** as the ops, at
    /// the end, so the ledger and the writes commit together. A replay with the
    /// same key and payload hash returns the saved result without re-running;
    /// the same key with a different hash is
    /// [`DocumentError::IdempotencyConflict`]. The first caller to commit a key
    /// wins: a concurrent second writer observes the unique conflict, rolls
    /// back and replays the winner's result.
    pub async fn apply_idempotent(
        &self,
        ops: Vec<ApplyOp<'_>>,
        scope: AppCommandScope,
    ) -> Result<Vec<Value>> {
        self.apply_inner(ops, Some(scope)).await
    }

    async fn apply_inner(
        &self,
        ops: Vec<ApplyOp<'_>>,
        command: Option<AppCommandScope>,
    ) -> Result<Vec<Value>> {
        if ops.is_empty() && command.is_none() {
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
            super::fetch::warm(self, op.ctx.meta).await?;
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
        // A transition resolves its physical shape before the transaction, like
        // `set_docstatus` does: resolving it may query metadata on a second
        // connection, which a one-connection pool cannot serve while the
        // transaction holds the only one. The table-ensure loop above warms the
        // cache for a stored DocType, but a transition does not go through
        // `update_via`, so resolve explicitly.
        let mut transition_shapes: Vec<Option<DocShape>> = Vec::with_capacity(ops.len());
        for op in &ops {
            transition_shapes.push(match &op.op {
                ApplyKind::Submit { .. } | ApplyKind::Cancel { .. } => Some(
                    DocShape::resolve(&self.db, &op.ctx.doctype, self.db.dialect(), op.ctx.meta)
                        .await?,
                ),
                _ => None,
            });
        }

        let mut tx = self.db.begin().await?;
        // A key that is already recorded never re-enters the write path: the
        // same payload replays the committed result, a different one is a
        // conflict. This read is inside the batch transaction, on the same
        // connection the insert will use.
        if let Some(scope) = command.as_ref()
            && let Some(stored) = idempotency::load(&mut tx, scope).await?
        {
            tx.rollback().await.ok();
            return idempotency::replay(scope, stored);
        }
        let mut batch: BatchWrites<'_, '_> = BatchWrites {
            out: Vec::with_capacity(ops.len()),
            deleted: Vec::with_capacity(ops.len()),
            deferred: Vec::with_capacity(ops.len()),
            references: HashMap::new(),
        };
        let result = self
            .apply_all(&mut tx, &ops, &side_tables, &transition_shapes, &mut batch)
            .await;
        match result {
            Ok(()) => {
                if let Some(scope) = command.as_ref() {
                    let result_json = serde_json::to_string(&batch_result(&batch))?;
                    if let Err(error) = idempotency::insert(&mut tx, scope, &result_json).await {
                        // A concurrent caller committed the same (app, key)
                        // between our lookup and this insert. Roll our writes
                        // back and answer the winner's saved result.
                        if idempotency::is_constraint_violation(&error) {
                            tx.rollback().await.ok();
                            let stored = idempotency::load_from_db(&self.db, scope)
                                .await?
                                .ok_or_else(|| {
                                    Error::Database(ferris_core::DatabaseError::Transaction(
                                        "an idempotency key vanished after a concurrent insert"
                                            .to_string(),
                                    ))
                                })?;
                            return idempotency::replay(scope, stored);
                        }
                        tx.rollback().await.ok();
                        return Err(error);
                    }
                }
                tx.commit().await?;
                // The row is committed: the collected after-hooks and the final
                // projection run now, once, in op order. The buffers are dropped
                // unused on the error path, so a reverted batch is silent.
                let BatchWrites {
                    mut out,
                    mut deleted,
                    deferred,
                    references: _,
                } = batch;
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
    /// Every successful non-delete op pushes its raw row to `batch.out` and
    /// records the after-work in `batch.deferred`; neither the after-hooks nor
    /// the virtual projection run here.
    async fn apply_all<'a, 'm>(
        &self,
        tx: &mut Tx,
        ops: &'a [ApplyOp<'m>],
        side_tables: &[String],
        transition_shapes: &[Option<DocShape>],
        batch: &mut BatchWrites<'a, 'm>,
    ) -> Result<()> {
        for (index, op) in ops.iter().enumerate() {
            match &op.op {
                ApplyKind::Create(data) => {
                    // Same rule as `apply_upsert`: a Single is materialised
                    // through `save_single`, never minted as a batch row.
                    if is_single(&op.ctx) {
                        return Err(Error::Document(DocumentError::SingleNotCreatable {
                            doctype: op.ctx.doctype.clone(),
                        }));
                    }
                    check_new_reference(op.reference.as_deref(), &batch.references)?;
                    let data = resolve_body_refs(data.clone(), &batch.references)?;
                    let mut sink = WriteSink::Tx(&mut *tx);
                    let prepared = self
                        .prepare_insert_checked(&op.ctx, None, data, true, &mut sink)
                        .await?;
                    let document = insert_row(&mut sink, &prepared, &op.ctx).await?;
                    let name = document
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    register_reference(op.reference.as_deref(), &name, &mut batch.references);
                    self.record_version(
                        &mut sink,
                        &op.ctx,
                        &name,
                        &document,
                        crate::versioning::ChangeType::Create,
                    )
                    .await?;
                    batch.deferred.push(DeferredWrite {
                        ctx: &op.ctx,
                        out_index: batch.out.len(),
                        name,
                        document,
                        kind: DeferredKind::Insert,
                    });
                    batch.out.push(Value::Null);
                    batch.deleted.push(None);
                }
                ApplyKind::Upsert(data) => {
                    check_new_reference(op.reference.as_deref(), &batch.references)?;
                    let data = resolve_body_refs(data.clone(), &batch.references)?;
                    let mut sink = WriteSink::Tx(&mut *tx);
                    let (document, kind) = self.apply_upsert(&mut sink, &op.ctx, data).await?;
                    let name = document
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    register_reference(op.reference.as_deref(), &name, &mut batch.references);
                    // The raw row travels with the deferred work; `out` only
                    // reserves its slot until the projection is delivered.
                    batch.deferred.push(DeferredWrite {
                        ctx: &op.ctx,
                        out_index: batch.out.len(),
                        name,
                        document,
                        kind,
                    });
                    batch.out.push(Value::Null);
                    batch.deleted.push(None);
                }
                ApplyKind::Update { name, data } => {
                    let name = resolve_reference(name, op.reference.as_deref(), &batch.references)?;
                    let data = resolve_body_refs(data.clone(), &batch.references)?;
                    let mut sink = WriteSink::Tx(&mut *tx);
                    let table = table_name(&op.ctx.doctype)?;
                    let updated = self
                        .update_via(&mut sink, &table, &op.ctx, &name, data)
                        .await?;
                    batch.deferred.push(DeferredWrite {
                        ctx: &op.ctx,
                        out_index: batch.out.len(),
                        name: name.clone(),
                        document: updated.document,
                        kind: DeferredKind::Update {
                            submitted: updated.submitted,
                            changed: updated.changed,
                        },
                    });
                    batch.out.push(Value::Null);
                    batch.deleted.push(None);
                }
                ApplyKind::Delete { name } => {
                    let name = resolve_reference(name, op.reference.as_deref(), &batch.references)?;
                    let mut sink = WriteSink::Tx(&mut *tx);
                    let table = table_name(&op.ctx.doctype)?;
                    let removed = self
                        .delete_via(&mut sink, &table, &op.ctx, &name, side_tables)
                        .await?;
                    batch.deleted.push(Some(removed));
                }
                ApplyKind::Submit { .. } | ApplyKind::Cancel { .. } => {
                    self.apply_transition(tx, op, transition_shapes[index].as_ref(), batch)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// One lifecycle op of [`Self::apply_all`], inside the batch transaction.
    ///
    /// `shape` was resolved before the transaction opened (see [`Self::apply`]);
    /// the transition's row write and before-hooks are part of the batch, and
    /// its after-points travel in `batch.deferred` for delivery after the
    /// commit.
    async fn apply_transition<'a, 'm>(
        &self,
        tx: &mut Tx,
        op: &'a ApplyOp<'m>,
        shape: Option<&DocShape>,
        batch: &mut BatchWrites<'a, 'm>,
    ) -> Result<()> {
        let (name_field, target) = match &op.op {
            ApplyKind::Submit { name } => (name, DocStatus::Submitted),
            ApplyKind::Cancel { name } => (name, DocStatus::Cancelled),
            _ => {
                return Err(invalid(
                    "a lifecycle helper was called for a non-lifecycle op",
                ));
            }
        };
        let name = resolve_reference(name_field, op.reference.as_deref(), &batch.references)?;
        let table = table_name(&op.ctx.doctype)?;
        let Some(shape) = shape else {
            // The pre-transaction pass fills one shape per transition; a
            // `None` here is a caller bug, reported instead of panicking on a
            // request path.
            return Err(invalid("a lifecycle op is missing its resolved shape"));
        };
        let document = self
            .set_docstatus_in_tx(tx, &op.ctx, &table, &name, target, shape)
            .await?;
        batch.deferred.push(DeferredWrite {
            ctx: &op.ctx,
            out_index: batch.out.len(),
            name,
            document,
            kind: DeferredKind::Transition(target),
        });
        batch.out.push(Value::Null);
        batch.deleted.push(None);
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

/// A [`ValidationError::Invalid`] for a malformed batch reference.
fn invalid(message: impl Into<String>) -> Error {
    Error::Validation(ValidationError::Invalid(message.into()))
}

/// Reject an empty or already-taken handle **before** the op writes its row.
fn check_new_reference(
    reference: Option<&str>,
    references: &HashMap<String, String>,
) -> Result<()> {
    let Some(handle) = reference else {
        return Ok(());
    };
    if handle.is_empty() {
        return Err(invalid("a batch reference must not be empty"));
    }
    if references.contains_key(handle) {
        return Err(invalid(format!("duplicate batch reference `{handle}`")));
    }
    Ok(())
}

/// Remember the name a `create`/`upsert` actually wrote (including one the
/// naming series minted) under its batch handle.
fn register_reference(handle: Option<&str>, name: &str, references: &mut HashMap<String, String>) {
    if let Some(handle) = handle {
        references.insert(handle.to_string(), name.to_string());
    }
}

/// Resolve the target row of an existing-row op from `name` **or** its batch
/// handle, exactly one of which must be set.
fn resolve_reference(
    name: &str,
    reference: Option<&str>,
    references: &HashMap<String, String>,
) -> Result<String> {
    if let Some(handle) = reference {
        if handle.is_empty() {
            return Err(invalid("a batch reference must not be empty"));
        }
        if !name.is_empty() {
            return Err(invalid(format!(
                "the op sets both `name` (`{name}`) and batch reference `{handle}`; use exactly one"
            )));
        }
        return references.get(handle).cloned().ok_or_else(|| {
            invalid(format!(
                "unknown batch reference `{handle}` (the handle must name a create/upsert earlier in this batch)"
            ))
        });
    }
    if name.is_empty() {
        return Err(invalid("the op requires `name` or a batch reference"));
    }
    Ok(name.to_string())
}

/// Replace every `{"$ref": "<handle>"}` directive in a document body with the
/// resolved row name.
///
/// The walk is recursive through objects and arrays (so it reaches child-table
/// rows too). Only an object with exactly one `$ref` string member is a
/// directive; plain strings are never interpreted as references, and a
/// malformed directive or an unknown handle is a typed validation error.
fn resolve_body_refs(value: Value, references: &HashMap<String, String>) -> Result<Value> {
    match value {
        Value::Object(map) => {
            if let Some(raw) = map.get("$ref") {
                if map.len() != 1 {
                    return Err(invalid(
                        "a `$ref` directive must be exactly {\"$ref\": \"<handle>\"}",
                    ));
                }
                let handle = raw
                    .as_str()
                    .ok_or_else(|| invalid("a `$ref` handle must be a string"))?;
                let name = references.get(handle).cloned().ok_or_else(|| {
                    invalid(format!(
                        "unknown batch reference `{handle}` (the handle must name a create/upsert earlier in this batch)"
                    ))
                })?;
                return Ok(Value::String(name));
            }
            let mut resolved = HashMap::with_capacity(map.len());
            for (key, item) in map {
                resolved.insert(key, resolve_body_refs(item, references)?);
            }
            Ok(Value::Object(resolved))
        }
        Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                resolved.push(resolve_body_refs(item, references)?);
            }
            Ok(Value::Array(resolved))
        }
        other => Ok(other),
    }
}

/// The buffers one [`DocumentEngine::apply`] batch fills inside its transaction.
///
/// Bundled so the write loop keeps a readable arity as ops gained lifecycle
/// forms; consumed only after the commit.
struct BatchWrites<'a, 'm> {
    out: Vec<Value>,
    deleted: Vec<Option<Value>>,
    deferred: Vec<DeferredWrite<'a, 'm>>,
    /// `handle -> row name` for every `create`/`upsert` that set
    /// [`ApplyOp::reference`]. Populated as the ops run, so a handle only
    /// resolves to a row written earlier in the same batch.
    references: HashMap<String, String>,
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
    /// A `Create`, or an `Upsert` that landed as an insert: `AfterInsert` then
    /// `OnUpdate`.
    Insert,
    /// An update (or an `Upsert` that found a row): the after-save points.
    Update { submitted: bool, changed: bool },
    /// A committed lifecycle transition: the submit/cancel point sequence the
    /// single `set_docstatus` path emits after its own commit.
    Transition(DocStatus),
}

/// The documents a batch wrote, in result order, **before** the after-hooks and
/// the virtual projection run.
///
/// This is what the idempotency ledger stores: a later replay returns the same
/// rows without re-running a write or a hook. A `delete` contributes no slot,
/// exactly like [`Self::apply`]'s return value.
fn batch_result(batch: &BatchWrites<'_, '_>) -> Vec<Value> {
    let mut values = vec![Value::Null; batch.out.len()];
    for write in &batch.deferred {
        values[write.out_index] = write.document.clone();
    }
    values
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
            DeferredKind::Transition(target) => {
                // The same sequence `set_docstatus` runs after its own commit,
                // delivered here after the batch commit. `run_hooks` honours the
                // op's `suppress_events`, so `write-disposition.silent` keeps
                // the plugin forwarder out of the transition too.
                for point in after_docstatus_points(target) {
                    run_hooks(write.ctx, &write.name, &mut write.document, false, *point).await?;
                }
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

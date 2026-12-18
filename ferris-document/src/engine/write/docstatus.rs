use super::super::support::*;
use super::super::*;
use super::enforce_workflow;
use ferris_core::hooks::{DocStatus, HookPoint};
use ferris_core::permissions::Permission;
use ferris_core::{DocumentError, Error, Result, ValidationError, Value};
use ferris_db::Tx;

impl DocumentEngine {
    /// Transition a document's docstatus.
    ///
    /// DOC4: this used to read the row through `self.read_row` (one pool
    /// connection) and write it back through `persist_data` (a *different* one)
    /// with no transaction, so a concurrent write landing between the two was
    /// silently lost — the stale read overwrote the whole row. It also skipped
    /// the `modified`/`modified_by` stamp `update_via` applies on every save
    /// (Frappe's `set_user_and_timestamp`). The read-modify-write now happens in
    /// one transaction, on that transaction's connection, with the timestamp
    /// stamped like any other save.
    pub async fn set_docstatus(
        &self,
        ctx: &EngineContext<'_>,
        name: &str,
        target: DocStatus,
    ) -> Result<Value> {
        let table = self.ensure_table_with(&ctx.doctype, ctx.meta).await?;
        self.ensure_runtime_tables().await?;
        // Before the transaction: the row read, the child rewrite and the
        // projection of the row all use this one shape, and no metadata query
        // may need a second connection while this one is checked out.
        let shape = DocShape::resolve(&self.db, &ctx.doctype, self.db.dialect(), ctx.meta).await?;
        let mut tx = self.db.begin().await?;
        match self
            .set_docstatus_in_tx(&mut tx, ctx, &table, name, target, &shape)
            .await
        {
            Ok(mut document) => {
                tx.commit().await?;
                // The after-points of a transition observe the committed row: a
                // handler that re-reads the document sees the new `docstatus`,
                // and a rolled-back transition announces nothing. The sequence
                // itself is unchanged (see `after_docstatus_points`).
                for point in after_docstatus_points(target) {
                    run_hooks(ctx, name, &mut document, false, *point).await?;
                }
                Ok(redact_read(ctx, document))
            }
            Err(e) => {
                tx.rollback().await.ok();
                Err(e)
            }
        }
    }

    /// The body of [`Self::set_docstatus`], inside `tx`. Split out so the single
    /// transaction is either committed or unwound exactly once.
    ///
    /// [`DocumentEngine::apply`](crate::engine::DocumentEngine::apply) calls
    /// this from its own transaction, so a batch can create the document and
    /// submit it atomically. The caller owns the commit **and** the
    /// after-points: this function runs only the before-hooks and the persisted
    /// write, and returns the row as written.
    pub(in crate::engine) async fn set_docstatus_in_tx(
        &self,
        tx: &mut Tx,
        ctx: &EngineContext<'_>,
        table: &str,
        name: &str,
        target: DocStatus,
        shape: &DocShape,
    ) -> Result<Value> {
        let effective;
        let ctx = match shape.meta.as_ref() {
            Some(meta) => {
                effective = effective_context(ctx, meta);
                &effective
            }
            None => ctx,
        };
        let (current, owner_column) =
            read_row_with_shape_via(&mut WriteSink::Tx(&mut *tx), shape, &ctx.doctype, name)
                .await?;
        let current_status = current
            .get("docstatus")
            .and_then(|v| v.as_str())
            .map(docstatus_from_str)
            .unwrap_or(DocStatus::Draft);
        // A cancelled document is not reopened in place: the auditable flow is
        // `amend` (a new copy with `amended_from`), never `Cancelled → Draft`.
        // `DocStatus::can_transition_to` still lists that pair, so the engine
        // refuses it here as well (DOC-02).
        if current_status == DocStatus::Cancelled && target == DocStatus::Draft {
            return Err(Error::Validation(ValidationError::Invalid(
                "a cancelled document cannot be reopened in place; amend it into a new draft"
                    .to_string(),
            )));
        }
        // `is_submittable` is the DocType's declaration, not a permission
        // affordance: a role that may submit (System Manager skips the
        // translated rule) must still not submit a doctype that never declared
        // the lifecycle. An unregistered doctype has no declaration to consult,
        // so the historical behaviour is kept for it.
        if matches!(target, DocStatus::Submitted | DocStatus::Cancelled)
            && let Some(meta) = ctx.meta
            && !meta.is_submittable
        {
            return Err(Error::Validation(ValidationError::Invalid(format!(
                "`{}` is not a submittable DocType; submit/cancel is not available",
                ctx.doctype
            ))));
        }
        if !current_status.can_transition_to(target) {
            // A well-formed lifecycle request that disagrees with the stored
            // state is a conflict, not a malformed payload: submitting an
            // already-submitted row or cancelling a draft must surface as a
            // `409` so a caller knows to re-read before acting.
            return Err(Error::Document(DocumentError::InvalidTransition {
                doctype: ctx.doctype.clone(),
                name: name.to_string(),
                from: status_name(current_status).to_string(),
                to: status_name(target).to_string(),
            }));
        }
        let workflow_state =
            enforce_workflow(ctx, &current, current_status, target)?.map(|outcome| outcome.state);
        let action = match target {
            DocStatus::Submitted => Permission::Submit,
            DocStatus::Cancelled => Permission::Cancel,
            DocStatus::Draft => Permission::Amend,
        };
        self.authorize_via(
            &mut WriteSink::Tx(&mut *tx),
            ctx,
            name,
            authz_owner(ctx, owner_column.as_deref()),
            action,
        )
        .await?;
        // A transition is a save of the row the caller read, so a stale
        // `modified` must be refused before the lifecycle hooks run.
        super::check_expected_version(ctx, &ctx.doctype, name, &current)?;

        let mut document = set_docstatus_value(current, target);
        if let Some(state) = workflow_state {
            // The transition's destination state is part of the persisted row;
            // dropping it left the workflow stuck on the source state (DOC-09).
            document.set("workflow_state".to_string(), Value::from(state));
        }
        // Frappe's submit is a save: the controller validates again before the
        // transition, so a document that would fail `save` cannot be submitted.
        // `BeforeValidate` may compute fields, schema validation checks them,
        // `Validate` applies business rules and `BeforeSubmit` runs last,
        // immediately before the write.
        if target == DocStatus::Submitted {
            run_hooks(ctx, name, &mut document, false, HookPoint::BeforeValidate).await?;
            validate(ctx.meta, &document)?;
            run_hooks(ctx, name, &mut document, false, HookPoint::Validate).await?;
            run_hooks(ctx, name, &mut document, false, HookPoint::BeforeSubmit).await?;
            // A submit is a save: the same Link existence rule the create and
            // update paths apply runs on the transaction's connection.
            validate_links(&mut WriteSink::Tx(&mut *tx), &ctx.doctype, shape, &document).await?;
        } else {
            let point = match target {
                DocStatus::Cancelled => HookPoint::BeforeCancel,
                DocStatus::Draft => HookPoint::BeforeSave,
                // Handled by the branch above.
                DocStatus::Submitted => unreachable!(),
            };
            run_hooks(ctx, name, &mut document, false, point).await?;
        }

        // Stamp the write like `update_via` does, so a transition is not the one
        // save that leaves `modified` stale (DOC4; Frappe's
        // `set_user_and_timestamp` runs on every transition too).
        let now = chrono::Utc::now().timestamp();
        if let Value::Object(ref mut map) = document {
            map.insert("modified".to_string(), Value::from(rfc3339(now)?));
            if let Some(user) = ctx.user.as_ref() {
                map.insert("modified_by".to_string(), Value::from(user.id.clone()));
            }
        }
        persist_written(
            &mut WriteSink::Tx(&mut *tx),
            table,
            &ctx.doctype,
            name,
            &document,
            shape,
            search::ready_for(&self.db, &ctx.doctype),
        )
        .await?;
        let change_type = match target {
            DocStatus::Submitted => crate::versioning::ChangeType::Submit,
            DocStatus::Cancelled => crate::versioning::ChangeType::Cancel,
            DocStatus::Draft => crate::versioning::ChangeType::Update,
        };
        self.record_version(
            &mut WriteSink::Tx(&mut *tx),
            ctx,
            name,
            &document,
            change_type,
        )
        .await?;

        // The points themselves belong to the committed row: `set_docstatus`
        // runs them after `COMMIT`, so a handler re-reading the document sees
        // the transition instead of the stale in-memory copy.
        Ok(document)
    }
}

/// The wire spelling of a [`DocStatus`], for error messages. The stored value
/// is the lowercase word (`draft`, `submitted`, `cancelled`).
fn status_name(status: DocStatus) -> &'static str {
    match status {
        DocStatus::Draft => "draft",
        DocStatus::Submitted => "submitted",
        DocStatus::Cancelled => "cancelled",
    }
}

/// The after-points a committed transition emits, in order.
///
/// A submit is a save, so the update and change listeners see it too; this is
/// what makes a listener registered for `OnUpdate`/`OnChange` observe the
/// transition instead of only the edits around it. Cancel changes `docstatus`,
/// so `OnChange` observes it as well. `Draft` is a plain save.
pub(super) fn after_docstatus_points(target: DocStatus) -> &'static [HookPoint] {
    match target {
        DocStatus::Submitted => &[
            HookPoint::OnSubmit,
            HookPoint::OnUpdate,
            HookPoint::OnChange,
        ],
        DocStatus::Cancelled => &[HookPoint::OnCancel, HookPoint::OnChange],
        DocStatus::Draft => &[HookPoint::AfterSave],
    }
}

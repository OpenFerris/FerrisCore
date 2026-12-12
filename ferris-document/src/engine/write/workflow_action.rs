use super::super::support::*;
use super::super::*;
use crate::workflow::global_workflow_engine;
use ferris_core::hooks::{DocStatus, HookPoint};
use ferris_core::permissions::Permission;
use ferris_core::{Error, Result, ValidationError, Value, WorkflowError};
use ferris_db::Tx;
use std::collections::HashMap;

impl DocumentEngine {
    /// Apply one declared workflow transition to a stored document.
    ///
    /// The transition's roles, condition, required fields and capability are
    /// validated against the stored state. A target that changes the base
    /// `docstatus` is gated by the corresponding `DocStatus` edge and DocPerm.
    ///
    /// # Errors
    ///
    /// [`ferris_core::WorkflowError`] when no workflow/transition exists,
    /// [`ferris_core::Error::Validation`] when a role/condition/required field
    /// or capability refuses it, or the engine's authorization/version errors.
    pub async fn apply_workflow_action(
        &self,
        ctx: &EngineContext<'_>,
        name: &str,
        action: &str,
    ) -> Result<Value> {
        let table = self.ensure_table_with(&ctx.doctype, ctx.meta).await?;
        self.ensure_runtime_tables().await?;
        let shape = DocShape::resolve(&self.db, &ctx.doctype, self.db.dialect(), ctx.meta).await?;
        let effective;
        let ctx = match shape.meta.as_ref() {
            Some(meta) => {
                effective = effective_context(ctx, meta);
                &effective
            }
            None => ctx,
        };
        let mut tx = self.db.begin().await?;
        match self
            .apply_workflow_action_in_tx(&mut tx, ctx, &table, name, action, &shape)
            .await
        {
            Ok((mut document, from_state, outcome)) => {
                tx.commit().await?;
                let target = outcome.doc_status;
                for point in after_docstatus_points(target) {
                    run_hooks(ctx, name, &mut document, false, *point).await?;
                }
                global_workflow_engine().emit(&ctx.doctype, &from_state, &outcome);
                Ok(redact_read(ctx, document))
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    pub(in crate::engine) async fn apply_workflow_action_in_tx(
        &self,
        tx: &mut Tx,
        ctx: &EngineContext<'_>,
        table: &str,
        name: &str,
        action: &str,
        shape: &DocShape,
    ) -> Result<(Value, String, crate::workflow::TransitionOutcome)> {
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
        let stored: HashMap<String, Value> = to_fields(&current)?;

        let Some(workflow) = global_workflow_engine().get(&ctx.doctype) else {
            return Err(Error::Workflow(WorkflowError::NotFound(
                ctx.doctype.clone(),
            )));
        };
        let from_state_name = stored
            .get("workflow_state")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(workflow.initial_state.as_str())
            .to_string();

        let roles = caller_roles(ctx);
        let context_map = stored.clone();

        let outcome = workflow.apply(&from_state_name, action, &roles, &context_map)?;

        let transition = workflow.transitions.iter().find(|t| {
            t.from_state == from_state_name
                && t.action == action
                && (t.allowed_roles.is_empty()
                    || t.allowed_roles
                        .iter()
                        .any(|r| roles.iter().any(|ur| ur == r)))
                && t.condition
                    .as_ref()
                    .map_or(true, |c| c.matches(&context_map))
        });
        let capability = transition
            .and_then(|t| t.capability.clone())
            .unwrap_or_else(|| action.to_ascii_lowercase());
        if !workflow.allows(&from_state_name, &capability) {
            return Err(Error::Validation(ValidationError::Invalid(format!(
                "`{}` is not {capability}able from workflow state `{from_state_name}`",
                ctx.doctype
            ))));
        }

        let target_status = outcome.doc_status;
        let current_status = current
            .get("docstatus")
            .and_then(|v| v.as_str())
            .map(docstatus_from_str)
            .unwrap_or(DocStatus::Draft);

        if target_status == current_status {
            // A workflow may declare a transition between two states that
            // share the same docstatus (Submitted -> Approved, Approved ->
            // Paid). The workflow's roles, condition and capability already
            // authorized the move; there is no DocStatus edge to walk. The
            // caller still needs Write, the permission the row's data moves
            // under, and the workflow state's `write` capability is checked
            // separately by the update path when fields change.
            self.authorize_via(
                &mut WriteSink::Tx(&mut *tx),
                ctx,
                name,
                authz_owner(ctx, owner_column.as_deref()),
                Permission::Write,
            )
            .await?;
        } else {
            match target_status {
                DocStatus::Submitted => {
                    if !current_status.can_transition_to(DocStatus::Submitted) {
                        return Err(Error::Document(
                            ferris_core::DocumentError::InvalidTransition {
                                doctype: ctx.doctype.clone(),
                                name: name.to_string(),
                                from: status_name(current_status).to_string(),
                                to: "submitted".to_string(),
                            },
                        ));
                    }
                    if let Some(meta) = ctx.meta
                        && !meta.is_submittable
                    {
                        return Err(Error::Validation(ValidationError::Invalid(format!(
                            "`{}` is not a submittable DocType; submit/cancel is not available",
                            ctx.doctype
                        ))));
                    }
                    self.authorize_via(
                        &mut WriteSink::Tx(&mut *tx),
                        ctx,
                        name,
                        authz_owner(ctx, owner_column.as_deref()),
                        Permission::Submit,
                    )
                    .await?;
                }
                DocStatus::Cancelled => {
                    if !current_status.can_transition_to(DocStatus::Cancelled) {
                        return Err(Error::Document(
                            ferris_core::DocumentError::InvalidTransition {
                                doctype: ctx.doctype.clone(),
                                name: name.to_string(),
                                from: status_name(current_status).to_string(),
                                to: "cancelled".to_string(),
                            },
                        ));
                    }
                    if let Some(meta) = ctx.meta
                        && !meta.is_submittable
                    {
                        return Err(Error::Validation(ValidationError::Invalid(format!(
                            "`{}` is not a submittable DocType; submit/cancel is not available",
                            ctx.doctype
                        ))));
                    }
                    self.authorize_via(
                        &mut WriteSink::Tx(&mut *tx),
                        ctx,
                        name,
                        authz_owner(ctx, owner_column.as_deref()),
                        Permission::Cancel,
                    )
                    .await?;
                }
                DocStatus::Draft => {
                    if current_status == DocStatus::Submitted
                        || current_status == DocStatus::Cancelled
                    {
                        return Err(Error::Validation(ValidationError::Invalid(
                            "a submitted or cancelled document cannot be moved to draft in place; amend it into a new draft"
                                .to_string(),
                        )));
                    }
                    if current_status == DocStatus::Draft {
                        self.authorize_via(
                            &mut WriteSink::Tx(&mut *tx),
                            ctx,
                            name,
                            authz_owner(ctx, owner_column.as_deref()),
                            Permission::Write,
                        )
                        .await?;
                    }
                }
            }
        }

        super::check_expected_version(ctx, &ctx.doctype, name, &current)?;

        let mut document = current.clone();
        if let Value::Object(ref mut map) = document {
            map.insert(
                "workflow_state".to_string(),
                Value::from(outcome.state.clone()),
            );
        }
        if target_status != current_status {
            document = set_docstatus_value(document, target_status);
        }

        if target_status == DocStatus::Submitted {
            run_hooks(ctx, name, &mut document, false, HookPoint::BeforeValidate).await?;
            validate(ctx.meta, &document)?;
            run_hooks(ctx, name, &mut document, false, HookPoint::Validate).await?;
            run_hooks(ctx, name, &mut document, false, HookPoint::BeforeSubmit).await?;
            validate_links(&mut WriteSink::Tx(&mut *tx), &ctx.doctype, shape, &document).await?;
        } else if target_status == DocStatus::Cancelled {
            run_hooks(ctx, name, &mut document, false, HookPoint::BeforeCancel).await?;
        } else {
            run_hooks(ctx, name, &mut document, false, HookPoint::BeforeSave).await?;
        }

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

        let change_type = match target_status {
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

        Ok((document, from_state_name, outcome))
    }
}

fn caller_roles(ctx: &EngineContext<'_>) -> Vec<String> {
    ctx.user
        .as_ref()
        .map(|user| user.roles.clone())
        .unwrap_or_default()
}

fn status_name(status: DocStatus) -> &'static str {
    match status {
        DocStatus::Draft => "draft",
        DocStatus::Submitted => "submitted",
        DocStatus::Cancelled => "cancelled",
    }
}

fn after_docstatus_points(target: DocStatus) -> &'static [HookPoint] {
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

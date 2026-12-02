//! Lifecycle dispatch for the engine.
//!
//! The engine has one write path for both the typed `#[doctype]` CRUD and the
//! dynamic REST/Desk path, so the controller order lives here instead of in each
//! caller. That is the same reason Frappe keeps it in `Document.run_method`:
//! two copies of the order would disagree the first time a point is added.
//!
//! The order, once, for every write:
//!
//! * **Insert**: [`HookPoint::BeforeNaming`] → [`HookPoint::BeforeValidate`] →
//!   [`HookPoint::BeforeInsert`] → schema validation → [`HookPoint::Validate`]
//!   → row write → [`HookPoint::AfterInsert`] → [`HookPoint::OnUpdate`].
//! * **Update**: [`HookPoint::BeforeValidate`] → schema validation →
//!   [`HookPoint::Validate`] → [`HookPoint::BeforeSave`] →
//!   [`HookPoint::BeforeUpdateAfterSubmit`] (only for a submitted row whose
//!   non-engine fields changed) → row write → [`HookPoint::AfterSave`] →
//!   [`HookPoint::OnUpdate`] →
//!   [`HookPoint::OnUpdateAfterSubmit`] (same submitted/changed condition) →
//!   [`HookPoint::OnChange`] (any non-engine change).
//! * **Submit**: [`HookPoint::BeforeValidate`] → schema validation →
//!   [`HookPoint::Validate`] → [`HookPoint::BeforeSubmit`] → row write →
//!   [`HookPoint::OnSubmit`] → [`HookPoint::OnUpdate`] →
//!   [`HookPoint::OnChange`].
//! * **Cancel**: [`HookPoint::BeforeCancel`] → row write →
//!   [`HookPoint::OnCancel`] → [`HookPoint::OnChange`].
//! * **Delete**: [`HookPoint::BeforeDelete`] → row delete → commit →
//!   [`HookPoint::OnTrash`] → [`HookPoint::AfterDelete`]. The batch path
//!   (`DocumentEngine::apply`) runs the same two post-delete points after its
//!   transaction commits, so a batched delete is not silent.
//! * **Batch** (`DocumentEngine::apply`, `DocumentEngine::create_bulk`): the
//!   same per-document sequence, but every `after_*` point is collected inside
//!   the batch transaction and delivered once it commits, in document/op order.
//!   A reverted batch announces nothing. A `Submit`/`Cancel` op in the batch
//!   runs its **before** points inside that transaction and defers
//!   `OnSubmit`/`OnCancel`/`OnUpdate`/`OnChange` to the same post-commit
//!   delivery.
//! * **Rename**: [`HookPoint::BeforeRename`] → rename → [`HookPoint::AfterRename`].
//!
//! `BeforeInsert` deliberately runs **before** schema validation, as Frappe's
//! `before_insert` is documented to; a controller may fill or rewrite a field
//! the validator would otherwise reject, and the value it leaves is the one
//! validated and persisted. `Validate` still runs after the schema check, so a
//! `Validate` hook never masks an undeclared/ill-typed field.
//!
//! Frappe's `autoname`, `db_insert` and `db_update` have **no** hook here:
//! naming is driven by the declared `NamingType` (`ferris-schema` metadata) and
//! the physical insert/update is the engine's own. When a data source lives
//! outside the document tables, the equivalent extension point is
//! [`VirtualDoctypeProvider`](crate::VirtualDoctypeProvider), whose
//! `create`/`update` methods own that storage. Empty controller hooks are
//! deliberately not declared.
//!
//! `OnChange` is **not** emitted by an insert: a create has no previous state
//! to diff. Frappe fires the field-change event on the initial assignment; the
//! divergence is documented and the persisted write is the authoritative state.
//! An update and a submit (which changes `docstatus`) do emit it once.
//!
//! [`run_hooks_with_metadata`] is the metadata-carrying form. Rename needs the
//! old and new names in `HookContext.metadata`; every existing call site keeps
//! using [`run_hooks`], whose semantics are unchanged.

use super::super::*;
use ferris_core::Result;
use ferris_core::Value;
use ferris_core::hooks::{HookContext, HookPoint, HookRegistry};

pub(in crate::engine) async fn run_hooks(
    ctx: &EngineContext<'_>,
    name: &str,
    document: &mut Value,
    is_new: bool,
    point: HookPoint,
) -> Result<()> {
    run_hooks_with_metadata(ctx, name, document, is_new, point, &[]).await
}

/// [`run_hooks`] with extra `HookContext` metadata.
///
/// The metadata is only visible to the hooks of *this* point; it is not written
/// to the document. `BeforeRename`/`AfterRename` use it for `old_name` and
/// `new_name` because the document itself can only carry one of them.
pub(in crate::engine) async fn run_hooks_with_metadata(
    ctx: &EngineContext<'_>,
    name: &str,
    document: &mut Value,
    is_new: bool,
    point: HookPoint,
    metadata: &[(&str, Value)],
) -> Result<()> {
    let fields = to_fields(document)?;
    let mut map_doc = MapDocument {
        doctype: ctx.doctype.clone(),
        name: name.to_string(),
        fields,
        is_new,
    };
    let mut hook_ctx = HookContext::new(
        ctx.doctype.clone(),
        name.to_string(),
        // An anonymous save has *no* acting identity, so the context carries an
        // empty one. It used to claim `"Administrator"`, which handed every
        // global hook a privileged author for a request nobody made — the same
        // default-privileged-value mistake C1 was about, in the one place a hook
        // could act on it.
        ctx.user.as_ref().map(|u| u.id.clone()).unwrap_or_default(),
    );
    for (key, value) in metadata {
        hook_ctx = hook_ctx.with_metadata((*key).to_string(), value.clone());
    }
    if ctx.suppress_events {
        // A `write-no-events` write: the plugin-event forwarder stays silent so
        // the guest never re-enters on its own row. Every other global hook
        // still runs.
        hook_ctx.set_suppress_events();
    }
    HookRegistry::execute_global(&ctx.doctype, point, &mut hook_ctx, &mut map_doc).await?;
    *document = fields_to_value(map_doc.fields);
    Ok(())
}

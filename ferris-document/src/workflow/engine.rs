use super::*;

/// One workflow plus the app that owns it, when it came from a bundle.
///
/// Native registrations (`#[workflow]` or a direct `register`) have no owner and
/// win over an app: a bundle cannot replace a workflow the Rust host installed.
#[derive(Debug, Clone)]
struct RegisteredWorkflow {
    workflow: Workflow,
    owner: Option<String>,
}

/// Registry of workflows keyed by doctype.
pub struct WorkflowEngine {
    workflows: RwLock<HashMap<String, RegisteredWorkflow>>,
    listeners: RwLock<Vec<std::sync::Arc<WorkflowListener>>>,
}

impl WorkflowEngine {
    pub fn new() -> Self {
        Self {
            workflows: RwLock::new(HashMap::new()),
            listeners: RwLock::new(Vec::new()),
        }
    }

    /// Register a listener invoked after every successful transition.
    pub fn on_transition(&self, listener: std::sync::Arc<WorkflowListener>) {
        self.listeners.write().push(listener);
    }

    /// Whether `roles` may trigger `action` from `from_state`.
    pub fn can_transition(
        &self,
        doctype: &str,
        from_state: &str,
        action: &str,
        roles: &[String],
        context: &HashMap<String, Value>,
    ) -> bool {
        self.get(doctype).is_some_and(|workflow| {
            workflow
                .find_transition(from_state, action, roles, context)
                .is_some()
        })
    }

    /// Apply a transition and emit a [`WorkflowEvent`] to registered listeners.
    pub fn transition(
        &self,
        doctype: &str,
        from_state: &str,
        action: &str,
        roles: &[String],
        context: &HashMap<String, Value>,
    ) -> Result<TransitionOutcome> {
        let workflow = self.get(doctype).ok_or_else(|| {
            Error::Workflow(ferris_core::WorkflowError::NotFound(doctype.to_string()))
        })?;
        let outcome = workflow.apply(from_state, action, roles, context)?;

        let notify = workflow
            .find_transition(from_state, action, roles, context)
            .map(|t| t.notify)
            .unwrap_or(false);
        let event = WorkflowEvent {
            // DOC15: `workflow` is owned here, so move the name instead of
            // cloning it; `workflow` is not used again after this.
            workflow: workflow.name,
            doctype: doctype.to_string(),
            action: action.to_string(),
            from_state: from_state.to_string(),
            to_state: outcome.state.clone(),
            notify,
            timestamp: chrono::Utc::now(),
        };
        self.dispatch(&event);
        Ok(outcome)
    }

    /// Emit the event for a transition the document engine already validated
    /// and persisted.
    ///
    /// [`Self::transition`] validates *and* notifies in one call, which is the
    /// right shape for a caller that owns the whole move. An update validates
    /// `workflow_state` before the write and must not announce the change until
    /// it commits, so the notification half is reachable on its own (DOC-09).
    /// A doctype whose workflow was never registered, or an edge the workflow
    /// no longer declares, emits nothing rather than inventing an event.
    pub fn emit(&self, doctype: &str, from_state: &str, outcome: &TransitionOutcome) {
        let Some(workflow) = self.get(doctype) else {
            return;
        };
        let Some(transition) = workflow
            .transitions
            .iter()
            .find(|t| t.from_state == from_state && t.to_state == outcome.state)
        else {
            return;
        };
        let event = WorkflowEvent {
            workflow: workflow.name.clone(),
            doctype: doctype.to_string(),
            action: transition.action.clone(),
            from_state: from_state.to_string(),
            to_state: outcome.state.clone(),
            notify: transition.notify,
            timestamp: chrono::Utc::now(),
        };
        self.dispatch(&event);
    }

    /// Hand an event to every registered listener.
    fn dispatch(&self, event: &WorkflowEvent) {
        let listeners = self.listeners.read().clone();
        for listener in listeners {
            listener(event);
        }
    }

    /// Install one workflow in a test or standalone engine.
    ///
    /// Production code writes the `Workflow` DocType and reloads the cache;
    /// this first-wins helper is kept for the unit tests that drive a local
    /// [`WorkflowEngine`] without a database.
    ///
    /// # Errors
    ///
    /// [`ferris_core::WorkflowError::InvalidDefinition`] for a malformed
    /// definition, or `AlreadyExists` when the DocType already has one.
    #[cfg(test)]
    pub fn register(&self, workflow: Workflow) -> Result<()> {
        workflow.validate()?;
        // DOC15: the check and the insert happen under **one** write guard, via
        // `entry`. A read-guard `contains_key` followed by a write-guard
        // `insert` would let two concurrent registrations of the same doctype
        // both pass the check; and `insert`-then-check would replace the
        // incumbent (first registration must win).
        let doctype = workflow.doctype.clone();
        let mut workflows = self.workflows.write();
        match workflows.entry(doctype.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => {
                return Err(Error::Workflow(ferris_core::WorkflowError::AlreadyExists(
                    doctype,
                )));
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(RegisteredWorkflow {
                    workflow,
                    owner: None,
                });
            }
        }
        drop(workflows);
        Ok(())
    }

    /// Install or replace the complete workflow set of one app.
    ///
    /// An app bundle is applied at boot and on every `ferris migrate`; a
    /// re-apply must update the app's own workflows and remove the ones the
    /// bundle no longer declares. A workflow owned by another app, or a native
    /// registration, is never replaced: the conflict is returned before any
    /// entry changes.
    ///
    /// Returns how many workflows the bundle installed.
    ///
    /// Test-only: production uses [`Self::replace_all`] after loading the
    /// `Workflow` DocType rows.
    ///
    /// # Errors
    ///
    /// [`ferris_core::WorkflowError::InvalidDefinition`] when the owner is
    /// empty, a definition is malformed or two files target the same DocType;
    /// `AlreadyExists` when a DocType is owned by another app or by native code.
    #[cfg(test)]
    pub fn replace_owner(&self, owner: &str, workflows: Vec<Workflow>) -> Result<usize> {
        let owner = owner.trim();
        if owner.is_empty() {
            return Err(Error::Workflow(
                ferris_core::WorkflowError::InvalidDefinition(
                    "an app workflow needs a non-empty owner".to_string(),
                ),
            ));
        }

        // Validate and index first: a bad file must not leave half the set
        // installed, and two files cannot target the same doctype.
        let mut next: HashMap<String, Workflow> = HashMap::with_capacity(workflows.len());
        for workflow in workflows {
            workflow.validate()?;
            let doctype = workflow.doctype.clone();
            if next.insert(doctype.clone(), workflow).is_some() {
                return Err(Error::Workflow(
                    ferris_core::WorkflowError::InvalidDefinition(format!(
                        "workflow for `{doctype}` is declared twice in app `{owner}`"
                    )),
                ));
            }
        }

        let mut registered = self.workflows.write();
        for (doctype, _) in &next {
            if let Some(existing) = registered.get(doctype)
                && existing.owner.as_deref() != Some(owner)
            {
                return Err(Error::Workflow(ferris_core::WorkflowError::AlreadyExists(
                    doctype.clone(),
                )));
            }
        }

        registered.retain(|doctype, registered| {
            registered.owner.as_deref() != Some(owner) || next.contains_key(doctype)
        });
        let installed = next.len();
        for (doctype, workflow) in next {
            registered.insert(
                doctype,
                RegisteredWorkflow {
                    workflow,
                    owner: Some(owner.to_string()),
                },
            );
        }
        Ok(installed)
    }

    /// The app that owns `doctype`'s workflow, or `None` for a native one.
    #[cfg(test)]
    #[must_use]
    pub fn owner_of(&self, doctype: &str) -> Option<String> {
        self.workflows
            .read()
            .get(doctype)
            .and_then(|registered| registered.owner.clone())
    }

    /// Replace the entire workflow registry with `workflows`.
    ///
    /// Every entry is validated before the map is touched; the replacement is
    /// performed under a single write guard.
    pub fn replace_all(&self, workflows: Vec<Workflow>) -> Result<usize> {
        // Validate first, so a bad definition never partially replaces the map.
        let mut next: HashMap<String, Workflow> = HashMap::with_capacity(workflows.len());
        for workflow in workflows {
            workflow.validate()?;
            let doctype = workflow.doctype.clone();
            if next.insert(doctype.clone(), workflow).is_some() {
                return Err(Error::Workflow(
                    ferris_core::WorkflowError::InvalidDefinition(format!(
                        "workflow for `{doctype}` is declared twice"
                    )),
                ));
            }
        }
        let count = next.len();
        let mut registered = self.workflows.write();
        registered.clear();
        for (doctype, workflow) in next {
            registered.insert(
                doctype,
                RegisteredWorkflow {
                    workflow,
                    owner: None,
                },
            );
        }
        drop(registered);
        Ok(count)
    }

    pub fn get(&self, doctype: &str) -> Option<Workflow> {
        self.workflows
            .read()
            .get(doctype)
            .map(|registered| registered.workflow.clone())
    }

    pub fn list(&self) -> Vec<Workflow> {
        self.workflows
            .read()
            .values()
            .map(|registered| registered.workflow.clone())
            .collect()
    }

    /// Apply an action to a doctype's workflow.
    pub fn apply(
        &self,
        doctype: &str,
        from_state: &str,
        action: &str,
        roles: &[String],
        context: &HashMap<String, Value>,
    ) -> Result<TransitionOutcome> {
        let workflow = self.get(doctype).ok_or_else(|| {
            Error::Workflow(ferris_core::WorkflowError::NotFound(doctype.to_string()))
        })?;
        workflow.apply(from_state, action, roles, context)
    }
}

impl Default for WorkflowEngine {
    fn default() -> Self {
        Self::new()
    }
}

static GLOBAL_ENGINE: LazyLock<WorkflowEngine> = LazyLock::new(WorkflowEngine::new);

/// Process-wide workflow registry.
pub fn global_workflow_engine() -> &'static WorkflowEngine {
    &GLOBAL_ENGINE
}

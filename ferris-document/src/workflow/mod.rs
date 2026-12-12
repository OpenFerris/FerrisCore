//! Workflow state machine (Frappe parity).
//!
//! A [`Workflow`] declares the states a doctype can be in and the transitions
//! between them, gated by roles and (optionally) a safe equality condition.
//! Conditions are data, never evaluated code — no `eval`.

use ferris_core::{DocStatus, Error, Result, Value};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;

/// Visual style of a workflow state (for the Desk UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StateStyle {
    #[default]
    Default,
    Primary,
    Info,
    Success,
    Warning,
    Danger,
    Inverse,
}

/// A workflow state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkflowState {
    pub state: String,
    /// Human label; falls back to `state` when not set.
    pub label: Option<String>,
    #[serde(default)]
    pub style: StateStyle,
    pub doc_status: DocStatus,
    /// Roles allowed to edit the document while it is in this state.
    pub allow_edit: Vec<String>,
    /// Actions the state advertises in the UI (informational; enforcement comes
    /// from the transitions themselves).
    #[serde(default)]
    pub allowed_actions: Vec<String>,
    /// Role or user field to assign the document to when entering this state.
    pub auto_assign: Option<String>,
    /// Capabilities this state advertises (used by the Desk/capability checks).
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Visual colour override (CSS colour), if any.
    #[serde(default)]
    pub color: Option<String>,
}

impl WorkflowState {
    pub fn label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.state)
    }
}

/// A safe equality condition (`field == equals`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowCondition {
    pub field: String,
    pub equals: Value,
}

impl WorkflowCondition {
    pub fn matches(&self, context: &HashMap<String, Value>) -> bool {
        context
            .get(&self.field)
            .map(|v| v == &self.equals)
            .unwrap_or(false)
    }
}

/// A transition between two states.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkflowTransition {
    /// Optional transition name (defaults to `action`).
    pub name: Option<String>,
    pub action: String,
    pub from_state: String,
    pub to_state: String,
    /// Roles allowed to trigger this action (empty = any role).
    pub allowed_roles: Vec<String>,
    pub condition: Option<WorkflowCondition>,
    /// Fields that must be present (non-null) before the transition is allowed.
    #[serde(default)]
    pub required_fields: Vec<String>,
    /// Whether a notification should be emitted for this transition.
    #[serde(default)]
    pub notify: bool,
    /// Human label for the transition action.
    #[serde(default)]
    pub label: Option<String>,
    /// Capability required to trigger this transition, if any.
    #[serde(default)]
    pub capability: Option<String>,
}

/// The result of applying a transition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransitionOutcome {
    pub state: String,
    pub doc_status: DocStatus,
}

/// Emitted after a successful transition; listeners can send notifications or
/// run side effects.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowEvent {
    pub workflow: String,
    pub doctype: String,
    pub action: String,
    pub from_state: String,
    pub to_state: String,
    /// Whether the transition opted into notifications (`notify = true`).
    pub notify: bool,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

/// A workflow definition.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Workflow {
    pub name: String,
    pub doctype: String,
    pub initial_state: String,
    pub states: Vec<WorkflowState>,
    pub transitions: Vec<WorkflowTransition>,
}

impl Workflow {
    /// Check the definition before it reaches the process-wide registry.
    ///
    /// A workflow is authored in Rust (`#[workflow]`) or in an app's
    /// `workflows/*.json`; both paths go through this check, so a typo cannot
    /// install a state machine with unreachable states or an entry state that
    /// contradicts the draft a document is created in.
    ///
    /// # Errors
    ///
    /// [`ferris_core::WorkflowError::InvalidDefinition`] when a name is empty,
    /// a state or transition is missing, a state is declared twice, the entry
    /// state is not a draft, or a transition names an undeclared state.
    pub fn validate(&self) -> Result<()> {
        let fail = |message: String| {
            Err(Error::Workflow(
                ferris_core::WorkflowError::InvalidDefinition(message),
            ))
        };
        if self.name.trim().is_empty() {
            return fail("`name` is empty".to_string());
        }
        if self.doctype.trim().is_empty() {
            return fail("`doctype` is empty".to_string());
        }
        if self.initial_state.trim().is_empty() {
            return fail("`initial_state` is empty".to_string());
        }
        if self.states.is_empty() {
            return fail("`states` is empty".to_string());
        }

        let mut states = std::collections::HashSet::new();
        for state in &self.states {
            if state.state.trim().is_empty() {
                return fail("a state has an empty `state`".to_string());
            }
            if !states.insert(state.state.as_str()) {
                return fail(format!("state `{}` is declared twice", state.state));
            }
            // doc_status known
            match state.doc_status {
                DocStatus::Draft | DocStatus::Submitted | DocStatus::Cancelled => {}
            }
            // style known is enforced by the enum; color non-empty if present
            if let Some(color) = &state.color
                && color.trim().is_empty()
            {
                return fail(format!("state `{}` has an empty `color`", state.state));
            }
            // capabilities entries non-empty
            if state.capabilities.iter().any(|c| c.trim().is_empty()) {
                return fail(format!("state `{}` has an empty capability", state.state));
            }
        }
        let Some(initial) = self.state(&self.initial_state) else {
            return fail(format!(
                "initial state `{}` is not in `states`",
                self.initial_state
            ));
        };
        if initial.doc_status != DocStatus::Draft {
            return fail(format!(
                "initial state `{}` is {:?}; a document is created as a draft",
                self.initial_state, initial.doc_status
            ));
        }

        for transition in &self.transitions {
            if transition.action.trim().is_empty() {
                return fail("a transition has an empty `action`".to_string());
            }
            if !states.contains(transition.from_state.as_str()) {
                return fail(format!(
                    "transition `{}` starts at undeclared state `{}`",
                    transition.action, transition.from_state
                ));
            }
            if !states.contains(transition.to_state.as_str()) {
                return fail(format!(
                    "transition `{}` lands on undeclared state `{}`",
                    transition.action, transition.to_state
                ));
            }
            if let Some(condition) = &transition.condition
                && condition.field.trim().is_empty()
            {
                return fail(format!(
                    "transition `{}` has an empty condition field",
                    transition.action
                ));
            }
            if transition
                .required_fields
                .iter()
                .any(|field| field.trim().is_empty())
            {
                return fail(format!(
                    "transition `{}` has an empty required field",
                    transition.action
                ));
            }
            if let Some(capability) = &transition.capability
                && capability.trim().is_empty()
            {
                return fail(format!(
                    "transition `{}` has an empty capability",
                    transition.action
                ));
            }
        }
        Ok(())
    }

    pub fn state(&self, name: &str) -> Option<&WorkflowState> {
        self.states.iter().find(|s| s.state == name)
    }

    pub fn capabilities_for(&self, state: &str) -> Vec<String> {
        self.state(state)
            .map(|s| s.capabilities.clone())
            .unwrap_or_default()
    }

    pub fn allows(&self, state: &str, capability: &str) -> bool {
        self.capabilities_for(state).iter().any(|c| c == capability)
    }

    pub fn to_spec(&self) -> ferris_schema::contract::workflow::WorkflowSpec {
        use ferris_schema::contract::workflow::{
            WorkflowSpec, WorkflowStateSpec, WorkflowTransitionSpec,
        };
        WorkflowSpec {
            name: self.name.clone(),
            doctype: self.doctype.clone(),
            initial_state: self.initial_state.clone(),
            states: self
                .states
                .iter()
                .map(|s| WorkflowStateSpec {
                    state: s.state.clone(),
                    label: s.label.clone().unwrap_or_else(|| s.state.clone()),
                    doc_status: match s.doc_status {
                        DocStatus::Draft => "draft".to_string(),
                        DocStatus::Submitted => "submitted".to_string(),
                        DocStatus::Cancelled => "cancelled".to_string(),
                    },
                    style: match s.style {
                        StateStyle::Default => "default",
                        StateStyle::Primary => "primary",
                        StateStyle::Info => "info",
                        StateStyle::Success => "success",
                        StateStyle::Warning => "warning",
                        StateStyle::Danger => "danger",
                        StateStyle::Inverse => "inverse",
                    }
                    .to_string(),
                    color: s.color.clone(),
                    allow_edit: s.allow_edit.clone(),
                    capabilities: s.capabilities.clone(),
                })
                .collect(),
            transitions: self
                .transitions
                .iter()
                .map(|t| WorkflowTransitionSpec {
                    action: t.action.clone(),
                    label: t.label.clone(),
                    from_state: t.from_state.clone(),
                    to_state: t.to_state.clone(),
                    allowed_roles: t.allowed_roles.clone(),
                    capability: t.capability.clone(),
                    condition: t
                        .condition
                        .as_ref()
                        .map(|c| format!("{} == {}", c.field, c.equals)),
                    required_fields: t.required_fields.clone(),
                    notify: t.notify,
                })
                .collect(),
        }
    }

    /// Build the engine model from the wire specification.
    ///
    /// # Errors
    ///
    /// [`ferris_core::WorkflowError::InvalidDefinition`] for an unknown
    /// `doc_status`/style, an empty colour or an empty capability.
    pub fn from_spec(spec: &ferris_schema::contract::workflow::WorkflowSpec) -> Result<Self> {
        let mut states = Vec::with_capacity(spec.states.len());
        for s in &spec.states {
            let doc_status = match s.doc_status.as_str() {
                "draft" => DocStatus::Draft,
                "submitted" => DocStatus::Submitted,
                "cancelled" => DocStatus::Cancelled,
                other => {
                    return Err(Error::Workflow(
                        ferris_core::WorkflowError::InvalidDefinition(format!(
                            "unknown doc_status `{other}`"
                        )),
                    ));
                }
            };
            let style = match s.style.as_str() {
                "default" => StateStyle::Default,
                "primary" => StateStyle::Primary,
                "info" => StateStyle::Info,
                "success" => StateStyle::Success,
                "warning" => StateStyle::Warning,
                "danger" => StateStyle::Danger,
                "inverse" => StateStyle::Inverse,
                other => {
                    return Err(Error::Workflow(
                        ferris_core::WorkflowError::InvalidDefinition(format!(
                            "unknown style `{other}`"
                        )),
                    ));
                }
            };
            if let Some(color) = &s.color
                && color.trim().is_empty()
            {
                return Err(Error::Workflow(
                    ferris_core::WorkflowError::InvalidDefinition("empty color".to_string()),
                ));
            }
            if s.capabilities.iter().any(|c| c.trim().is_empty()) {
                return Err(Error::Workflow(
                    ferris_core::WorkflowError::InvalidDefinition("empty capability".to_string()),
                ));
            }
            states.push(WorkflowState {
                state: s.state.clone(),
                label: Some(s.label.clone()),
                style,
                doc_status,
                allow_edit: s.allow_edit.clone(),
                allowed_actions: Vec::new(),
                auto_assign: None,
                capabilities: s.capabilities.clone(),
                color: s.color.clone(),
            });
        }
        let mut transitions = Vec::with_capacity(spec.transitions.len());
        for t in &spec.transitions {
            if let Some(capability) = &t.capability
                && capability.trim().is_empty()
            {
                return Err(Error::Workflow(
                    ferris_core::WorkflowError::InvalidDefinition("empty capability".to_string()),
                ));
            }
            let condition = match &t.condition {
                Some(text) if !text.trim().is_empty() => {
                    let (field, raw) = text.split_once("==").ok_or_else(|| {
                        Error::Workflow(ferris_core::WorkflowError::InvalidDefinition(
                            "invalid condition".to_string(),
                        ))
                    })?;
                    let field = field.trim();
                    if field.is_empty() {
                        return Err(Error::Workflow(
                            ferris_core::WorkflowError::InvalidDefinition(
                                "empty condition field".to_string(),
                            ),
                        ));
                    }
                    let raw = raw.trim();
                    let equals = if raw.starts_with('"') {
                        let parsed: String = serde_json::from_str(raw).map_err(|_| {
                            Error::Workflow(ferris_core::WorkflowError::InvalidDefinition(
                                "invalid condition value".to_string(),
                            ))
                        })?;
                        Value::from(parsed)
                    } else if raw == "true" {
                        Value::from(true)
                    } else if raw == "false" {
                        Value::from(false)
                    } else if let Ok(n) = raw.parse::<i64>() {
                        Value::from(n)
                    } else if let Ok(n) = raw.parse::<f64>() {
                        Value::from(n)
                    } else {
                        Value::from(raw)
                    };
                    Some(WorkflowCondition {
                        field: field.to_string(),
                        equals,
                    })
                }
                _ => None,
            };
            transitions.push(WorkflowTransition {
                name: None,
                action: t.action.clone(),
                from_state: t.from_state.clone(),
                to_state: t.to_state.clone(),
                allowed_roles: t.allowed_roles.clone(),
                condition,
                required_fields: t.required_fields.clone(),
                notify: t.notify,
                label: t.label.clone(),
                capability: t.capability.clone(),
            });
        }
        let workflow = Self {
            name: spec.name.clone(),
            doctype: spec.doctype.clone(),
            initial_state: spec.initial_state.clone(),
            states,
            transitions,
        };
        workflow.validate()?;
        Ok(workflow)
    }

    fn role_allowed(transition: &WorkflowTransition, roles: &[String]) -> bool {
        transition.allowed_roles.is_empty()
            || transition
                .allowed_roles
                .iter()
                .any(|r| roles.iter().any(|ur| ur == r))
    }

    /// Find a transition matching state, action, roles and condition.
    pub fn find_transition(
        &self,
        from_state: &str,
        action: &str,
        roles: &[String],
        context: &HashMap<String, Value>,
    ) -> Option<&WorkflowTransition> {
        self.transitions.iter().find(|t| {
            t.from_state == from_state
                && t.action == action
                && Self::role_allowed(t, roles)
                && t.condition.as_ref().map_or(true, |c| c.matches(context))
        })
    }

    /// Actions available to `roles` from `from_state`.
    pub fn allowed_actions(&self, from_state: &str, roles: &[String]) -> Vec<String> {
        self.transitions
            .iter()
            .filter(|t| t.from_state == from_state && Self::role_allowed(t, roles))
            .map(|t| t.action.clone())
            .collect()
    }

    /// Apply an action, returning the resulting state and docstatus.
    pub fn apply(
        &self,
        from_state: &str,
        action: &str,
        roles: &[String],
        context: &HashMap<String, Value>,
    ) -> Result<TransitionOutcome> {
        self.apply_matching(from_state, roles, context, action, |transition| {
            transition.action == action
        })
    }

    /// Apply the transition from `from_state` to `to_state`.
    ///
    /// An update body names the state it wants (`workflow_state`), not the
    /// action that reaches it, so the validation keyed on the target state needs
    /// its own entry point. Role, condition, required-field and target-state
    /// checks are the same ones [`Self::apply`] runs — both go through
    /// [`Self::apply_matching`] — so an update can never reach a state a
    /// workflow action could not.
    pub fn apply_to(
        &self,
        from_state: &str,
        to_state: &str,
        roles: &[String],
        context: &HashMap<String, Value>,
    ) -> Result<TransitionOutcome> {
        self.apply_matching(from_state, roles, context, to_state, |transition| {
            transition.to_state == to_state
        })
    }

    /// The one transition evaluator: match, then condition, then required
    /// fields, then the target state's `doc_status`.
    fn apply_matching(
        &self,
        from_state: &str,
        roles: &[String],
        context: &HashMap<String, Value>,
        action: &str,
        matches: impl Fn(&WorkflowTransition) -> bool,
    ) -> Result<TransitionOutcome> {
        // A transition may exist but be blocked by its condition.
        let mut blocked_by_condition = false;
        for t in &self.transitions {
            if t.from_state != from_state || !matches(t) || !Self::role_allowed(t, roles) {
                continue;
            }
            if !t.condition.as_ref().map_or(true, |c| c.matches(context)) {
                blocked_by_condition = true;
                continue;
            }
            // Mandatory fields must be present before the transition runs.
            for field in &t.required_fields {
                let present = context.get(field).map(|v| !v.is_null()).unwrap_or(false);
                if !present {
                    return Err(Error::Workflow(ferris_core::WorkflowError::RequiredField(
                        field.clone(),
                    )));
                }
            }
            let state = self.state(&t.to_state).ok_or_else(|| {
                Error::Workflow(ferris_core::WorkflowError::NotFound(t.to_state.clone()))
            })?;
            return Ok(TransitionOutcome {
                state: state.state.clone(),
                doc_status: state.doc_status,
            });
        }

        if blocked_by_condition {
            Err(Error::Workflow(
                ferris_core::WorkflowError::ConditionNotMet(format!(
                    "condition not met for action {action}"
                )),
            ))
        } else {
            Err(Error::Workflow(
                ferris_core::WorkflowError::InvalidTransition {
                    from: from_state.to_string(),
                    to: action.to_string(),
                    action: action.to_string(),
                },
            ))
        }
    }
}

/// Native three-state workflow used by submittable `DocType`s without their own
/// workflow declaration.
#[must_use]
pub fn base_workflow(doctype: &str) -> Workflow {
    Workflow {
        name: format!("{doctype} Workflow"),
        doctype: doctype.to_string(),
        initial_state: "Draft".to_string(),
        states: vec![
            WorkflowState {
                state: "Draft".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Draft,
                allow_edit: Vec::new(),
                allowed_actions: Vec::new(),
                auto_assign: None,
                capabilities: vec![
                    "write".to_string(),
                    "delete".to_string(),
                    "rename".to_string(),
                    "submit".to_string(),
                    "print".to_string(),
                    "email".to_string(),
                    "share".to_string(),
                    "import".to_string(),
                    "export".to_string(),
                    "assign".to_string(),
                ],
                color: None,
            },
            WorkflowState {
                state: "Submitted".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Submitted,
                allow_edit: Vec::new(),
                allowed_actions: Vec::new(),
                auto_assign: None,
                capabilities: vec![
                    "cancel".to_string(),
                    "print".to_string(),
                    "email".to_string(),
                    "share".to_string(),
                    "export".to_string(),
                    "assign".to_string(),
                ],
                color: None,
            },
            WorkflowState {
                state: "Cancelled".to_string(),
                label: None,
                style: StateStyle::Default,
                doc_status: DocStatus::Cancelled,
                allow_edit: Vec::new(),
                allowed_actions: Vec::new(),
                auto_assign: None,
                capabilities: vec![
                    "amend".to_string(),
                    "delete".to_string(),
                    "print".to_string(),
                    "email".to_string(),
                    "share".to_string(),
                    "export".to_string(),
                    "assign".to_string(),
                ],
                color: None,
            },
        ],
        transitions: vec![
            WorkflowTransition {
                name: None,
                action: "Submit".to_string(),
                from_state: "Draft".to_string(),
                to_state: "Submitted".to_string(),
                allowed_roles: Vec::new(),
                condition: None,
                required_fields: Vec::new(),
                notify: false,
                label: Some("Submit".to_string()),
                capability: Some("submit".to_string()),
            },
            WorkflowTransition {
                name: None,
                action: "Cancel".to_string(),
                from_state: "Submitted".to_string(),
                to_state: "Cancelled".to_string(),
                allowed_roles: Vec::new(),
                condition: None,
                required_fields: Vec::new(),
                notify: false,
                label: Some("Cancel".to_string()),
                capability: Some("cancel".to_string()),
            },
        ],
    }
}

type WorkflowListener = dyn Fn(&WorkflowEvent) + Send + Sync;

mod engine;
pub mod store;

#[cfg(test)]
mod tests;

pub use engine::{WorkflowEngine, global_workflow_engine};
pub use store::{WorkflowStore, ensure_base_capabilities, reload, save};

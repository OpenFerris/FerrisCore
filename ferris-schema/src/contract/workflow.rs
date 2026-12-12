//! Workflow contract (effective definition for the Desk).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WorkflowSpec {
    pub name: String,
    pub doctype: String,
    pub initial_state: String,
    pub states: Vec<WorkflowStateSpec>,
    pub transitions: Vec<WorkflowTransitionSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WorkflowStateSpec {
    pub state: String,
    pub label: String,
    pub doc_status: String,
    pub style: String,
    pub color: Option<String>,
    pub allow_edit: Vec<String>,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WorkflowTransitionSpec {
    pub action: String,
    pub label: Option<String>,
    pub from_state: String,
    pub to_state: String,
    pub allowed_roles: Vec<String>,
    pub capability: Option<String>,
    pub condition: Option<String>,
    pub required_fields: Vec<String>,
    pub notify: bool,
}

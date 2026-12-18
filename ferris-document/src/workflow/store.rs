//! Persistence of [`Workflow`] definitions in `tabWorkflow` and friends.
//!
//! Reads the stored rows back into the process-wide [`WorkflowEngine`] and
//! writes a [`Workflow`] through the document engine.

use std::collections::HashSet;

use ferris_core::{Result, User, Value};
use ferris_db::Db;
use ferris_schema::migration;

use crate::engine::{DocumentEngine, EngineContext, ListQuery};
use crate::workflow::{
    Workflow, WorkflowState, WorkflowTransition, base_workflow, global_workflow_engine,
};

/// Thin handle over a database, mirroring [`ferris_document::DoctypeStore`].
pub struct WorkflowStore<'a> {
    db: &'a Db,
}

impl<'a> WorkflowStore<'a> {
    #[must_use]
    pub const fn new(db: &'a Db) -> Self {
        Self { db }
    }

    pub async fn reload(&self) -> Result<usize> {
        reload(self.db).await
    }

    pub async fn save(&self, workflow: &Workflow) -> Result<()> {
        save(self.db, workflow).await
    }

    pub async fn ensure_base_capabilities(&self) -> Result<usize> {
        ensure_base_capabilities(self.db).await
    }
}

fn system_user() -> User {
    let mut user = User::system_user("system@ferris.local".to_string(), "System".to_string());
    user.id = "system@ferris.local".to_string();
    user.roles = vec!["System Manager".to_string(), "Administrator".to_string()];
    user
}

fn is_active_value(value: Option<&Value>) -> bool {
    match value {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => {
            let trimmed = s.trim().to_ascii_lowercase();
            matches!(trimmed.as_str(), "1" | "true" | "yes" | "y")
        }
        _ => true,
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Vec::new();
            }
            if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) {
                return items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            text.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        }
        _ => Vec::new(),
    }
}

fn opt_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_condition(text: &str) -> Option<crate::workflow::WorkflowCondition> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (field, raw) = text.split_once("==")?;
    let field = field.trim();
    if field.is_empty() {
        return None;
    }
    let raw = raw.trim();
    let equals = if raw.starts_with('"') {
        serde_json::from_str::<String>(raw)
            .map(Value::from)
            .unwrap_or_else(|_| Value::from(raw))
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
    Some(crate::workflow::WorkflowCondition {
        field: field.to_string(),
        equals,
    })
}

fn state_style_from_str(s: &str) -> crate::workflow::StateStyle {
    match s.trim().to_ascii_lowercase().as_str() {
        "primary" => crate::workflow::StateStyle::Primary,
        "info" => crate::workflow::StateStyle::Info,
        "success" => crate::workflow::StateStyle::Success,
        "warning" => crate::workflow::StateStyle::Warning,
        "danger" => crate::workflow::StateStyle::Danger,
        "inverse" => crate::workflow::StateStyle::Inverse,
        _ => crate::workflow::StateStyle::Default,
    }
}

fn doc_status_from_str(s: &str) -> ferris_core::DocStatus {
    match s.trim().to_ascii_lowercase().as_str() {
        "submitted" => ferris_core::DocStatus::Submitted,
        "cancelled" => ferris_core::DocStatus::Cancelled,
        _ => ferris_core::DocStatus::Draft,
    }
}

fn workflow_from_document(doc: &Value) -> Result<Workflow> {
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let doctype = doc
        .get("doctype")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let initial_state = doc
        .get("initial_state")
        .and_then(Value::as_str)
        .unwrap_or("Draft")
        .to_string();

    let states = doc
        .get("states")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|row| WorkflowState {
                    state: row
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    label: opt_string(row.get("label")),
                    style: state_style_from_str(
                        row.get("style")
                            .and_then(Value::as_str)
                            .unwrap_or("default"),
                    ),
                    doc_status: doc_status_from_str(
                        row.get("doc_status")
                            .and_then(Value::as_str)
                            .unwrap_or("draft"),
                    ),
                    allow_edit: string_list(row.get("allow_edit")),
                    allowed_actions: Vec::new(),
                    auto_assign: opt_string(row.get("auto_assign")),
                    capabilities: string_list(row.get("capabilities")),
                    color: opt_string(row.get("color")),
                })
                .collect()
        })
        .unwrap_or_default();

    let transitions = doc
        .get("transitions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|row| WorkflowTransition {
                    name: None,
                    action: row
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    from_state: row
                        .get("from_state")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    to_state: row
                        .get("to_state")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    allowed_roles: string_list(row.get("allowed_roles")),
                    condition: row
                        .get("condition")
                        .and_then(Value::as_str)
                        .and_then(parse_condition),
                    required_fields: string_list(row.get("required_fields")),
                    notify: row.get("notify").and_then(Value::as_bool).unwrap_or(false),
                    label: opt_string(row.get("label")),
                    capability: opt_string(row.get("capability")),
                })
                .collect()
        })
        .unwrap_or_default();

    let workflow = Workflow {
        name,
        doctype,
        initial_state,
        states,
        transitions,
    };
    workflow.validate()?;
    Ok(workflow)
}

pub async fn reload(db: &Db) -> Result<usize> {
    let wf_table = migration::document_table("Workflow")?;

    // Collect workflows to register.
    let mut workflows: Vec<Workflow> = Vec::new();

    if !db.table_exists(&wf_table).await? {
        // Only base workflows for submittable doctypes.
        for meta in ferris_schema::list_doctypes_metas() {
            if meta.is_submittable {
                workflows.push(base_workflow(&meta.name));
            }
        }
        return global_workflow_engine().replace_all(workflows);
    }

    let engine = DocumentEngine::new(db.clone());
    let user = system_user();
    let ctx = EngineContext::new("Workflow", "").with_user(&user);
    let query = ListQuery {
        limit: Some(u32::MAX),
        ..ListQuery::default()
    };
    let (documents, _) = engine.list(&ctx, &query).await.unwrap_or_default();

    let mut covered: HashSet<String> = HashSet::new();
    for doc in documents {
        if !is_active_value(doc.get("is_active")) {
            continue;
        }
        let wf = workflow_from_document(&doc)?;
        if !wf.doctype.is_empty() {
            covered.insert(wf.doctype.clone());
            workflows.push(wf);
        }
    }

    // Base workflows for submittable doctypes without their own.
    for meta in ferris_schema::list_doctypes_metas() {
        if meta.is_submittable && !covered.contains(&meta.name) {
            workflows.push(base_workflow(&meta.name));
        }
    }

    global_workflow_engine().replace_all(workflows)
}

pub async fn save(db: &Db, workflow: &Workflow) -> Result<()> {
    workflow.validate()?;
    let engine = DocumentEngine::new(db.clone());
    let user = system_user();
    let ctx = EngineContext::new("Workflow", "")
        .allow_anonymous(true)
        .with_user(&user);

    // Ensure tables exist.
    let _ = engine.ensure_table("Workflow").await;

    let states: Vec<Value> = workflow
        .states
        .iter()
        .map(|s| {
            let mut obj = ferris_core::Map::new();
            obj.insert("state".to_string(), Value::from(s.state.clone()));
            obj.insert(
                "label".to_string(),
                Value::from(s.label.clone().unwrap_or_default()),
            );
            obj.insert(
                "doc_status".to_string(),
                Value::from(match s.doc_status {
                    ferris_core::DocStatus::Draft => "draft",
                    ferris_core::DocStatus::Submitted => "submitted",
                    ferris_core::DocStatus::Cancelled => "cancelled",
                }),
            );
            let style_str = match s.style {
                crate::workflow::StateStyle::Default => "default",
                crate::workflow::StateStyle::Primary => "primary",
                crate::workflow::StateStyle::Info => "info",
                crate::workflow::StateStyle::Success => "success",
                crate::workflow::StateStyle::Warning => "warning",
                crate::workflow::StateStyle::Danger => "danger",
                crate::workflow::StateStyle::Inverse => "inverse",
            };
            obj.insert("style".to_string(), Value::from(style_str));
            obj.insert(
                "color".to_string(),
                Value::from(s.color.clone().unwrap_or_default()),
            );
            obj.insert(
                "allow_edit".to_string(),
                Value::Array(
                    s.allow_edit
                        .iter()
                        .map(|r| Value::from(r.clone()))
                        .collect(),
                ),
            );
            obj.insert(
                "auto_assign".to_string(),
                Value::from(s.auto_assign.clone().unwrap_or_default()),
            );
            obj.insert(
                "capabilities".to_string(),
                Value::Array(
                    s.capabilities
                        .iter()
                        .map(|c| Value::from(c.clone()))
                        .collect(),
                ),
            );
            Value::Object(obj)
        })
        .collect();

    let transitions: Vec<Value> = workflow
        .transitions
        .iter()
        .map(|t| {
            let mut obj = ferris_core::Map::new();
            obj.insert("action".to_string(), Value::from(t.action.clone()));
            obj.insert(
                "label".to_string(),
                Value::from(t.label.clone().unwrap_or_default()),
            );
            obj.insert("from_state".to_string(), Value::from(t.from_state.clone()));
            obj.insert("to_state".to_string(), Value::from(t.to_state.clone()));
            obj.insert(
                "allowed_roles".to_string(),
                Value::Array(
                    t.allowed_roles
                        .iter()
                        .map(|r| Value::from(r.clone()))
                        .collect(),
                ),
            );
            obj.insert(
                "capability".to_string(),
                Value::from(t.capability.clone().unwrap_or_default()),
            );
            obj.insert(
                "condition".to_string(),
                Value::from(
                    t.condition
                        .as_ref()
                        .map(|c| format!("{} == {}", c.field, c.equals))
                        .unwrap_or_default(),
                ),
            );
            obj.insert(
                "required_fields".to_string(),
                Value::from(t.required_fields.join(",")),
            );
            obj.insert("notify".to_string(), Value::from(t.notify));
            Value::Object(obj)
        })
        .collect();

    let mut body = ferris_core::Map::new();
    body.insert("name".to_string(), Value::from(workflow.name.clone()));
    body.insert("doctype".to_string(), Value::from(workflow.doctype.clone()));
    body.insert("is_active".to_string(), Value::from(true));
    body.insert(
        "initial_state".to_string(),
        Value::from(workflow.initial_state.clone()),
    );
    body.insert("description".to_string(), Value::from(String::new()));
    body.insert("states".to_string(), Value::Array(states));
    body.insert("transitions".to_string(), Value::Array(transitions));

    let body = Value::Object(body);

    if engine.get(&ctx, &workflow.name).await.is_ok() {
        engine.update(&ctx, &workflow.name, body).await?;
    } else {
        engine.create(&ctx, body).await?;
    }

    reload(db).await?;
    Ok(())
}

pub async fn ensure_base_capabilities(db: &Db) -> Result<usize> {
    let engine = DocumentEngine::new(db.clone());
    let user = system_user();
    let ctx = EngineContext::new("Workflow Capability", "")
        .allow_anonymous(true)
        .with_user(&user);

    let _ = engine.ensure_table("Workflow Capability").await;

    let (existing, _) = engine
        .list(
            &ctx,
            &ListQuery {
                limit: Some(u32::MAX),
                ..ListQuery::default()
            },
        )
        .await
        .unwrap_or_default();
    let mut existing_names: HashSet<String> = HashSet::new();
    for doc in existing {
        if let Some(name) = doc.get("name").and_then(Value::as_str) {
            existing_names.insert(name.to_string());
        }
    }

    let caps: Vec<(&str, &str, &str)> = vec![
        ("write", "Write", "write"),
        ("delete", "Delete", "write"),
        ("rename", "Rename", "write"),
        ("create", "Create", "write"),
        ("submit", "Submit", "lifecycle"),
        ("cancel", "Cancel", "lifecycle"),
        ("amend", "Amend", "lifecycle"),
        ("print", "Print", "action"),
        ("email", "Email", "action"),
        ("share", "Share", "action"),
        ("import", "Import", "action"),
        ("export", "Export", "action"),
        ("assign", "Assign", "action"),
    ];

    let mut created = 0usize;
    for (name, label, kind) in caps {
        if existing_names.contains(name) {
            continue;
        }
        let mut obj = ferris_core::Map::new();
        obj.insert("name".to_string(), Value::from(name));
        obj.insert("label".to_string(), Value::from(label));
        obj.insert("kind".to_string(), Value::from(kind));
        obj.insert("description".to_string(), Value::from(String::new()));
        if engine.create(&ctx, Value::Object(obj)).await.is_ok() {
            created += 1;
        }
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn store_round_trip() {
        let _lock = crate::test_scope::lock();
        ferris_schema::doctypes::register_doctypes();
        let db = ferris_db::memory_db().await.unwrap();
        let _ = ensure_base_capabilities(&db).await.unwrap();

        let wf = Workflow {
            name: "Approval".to_string(),
            doctype: "Sales Order".to_string(),
            initial_state: "Draft".to_string(),
            states: vec![
                WorkflowState {
                    state: "Draft".to_string(),
                    label: None,
                    style: crate::workflow::StateStyle::Default,
                    doc_status: ferris_core::DocStatus::Draft,
                    allow_edit: vec![],
                    allowed_actions: vec![],
                    auto_assign: None,
                    capabilities: vec!["write".to_string()],
                    color: None,
                },
                WorkflowState {
                    state: "Approved".to_string(),
                    label: None,
                    style: crate::workflow::StateStyle::Success,
                    doc_status: ferris_core::DocStatus::Submitted,
                    allow_edit: vec![],
                    allowed_actions: vec![],
                    auto_assign: None,
                    capabilities: vec![],
                    color: None,
                },
            ],
            transitions: vec![crate::workflow::WorkflowTransition {
                name: None,
                action: "Approve".to_string(),
                from_state: "Draft".to_string(),
                to_state: "Approved".to_string(),
                allowed_roles: vec![],
                condition: None,
                required_fields: vec![],
                notify: false,
                label: None,
                capability: None,
            }],
        };

        save(&db, &wf).await.unwrap();
        let got = global_workflow_engine().get("Sales Order").unwrap();
        assert_eq!(got.name, "Approval");
    }

    #[tokio::test]
    async fn reload_rejects_invalid_workflow() {
        let _lock = crate::test_scope::lock();
        ferris_schema::doctypes::register_doctypes();
        let db = ferris_db::memory_db().await.unwrap();
        let _ = ensure_base_capabilities(&db).await.unwrap();

        // Insert an invalid Workflow row by hand: initial state points at a
        // state that is not declared.
        let engine = DocumentEngine::new(db.clone());
        let user = system_user();
        let ctx = EngineContext::new("Workflow", "")
            .allow_anonymous(true)
            .with_user(&user);

        let mut state_row = ferris_core::Map::new();
        state_row.insert("state".to_string(), Value::from("Draft"));
        state_row.insert("label".to_string(), Value::from("Draft"));
        state_row.insert("doc_status".to_string(), Value::from("draft"));
        state_row.insert("style".to_string(), Value::from("default"));

        let mut body = ferris_core::Map::new();
        body.insert("name".to_string(), Value::from("Bad"));
        body.insert("doctype".to_string(), Value::from("BadDoc"));
        body.insert("is_active".to_string(), Value::from(true));
        body.insert("initial_state".to_string(), Value::from("Missing"));
        body.insert(
            "states".to_string(),
            Value::Array(vec![Value::Object(state_row)]),
        );
        body.insert("transitions".to_string(), Value::Array(vec![]));

        engine.create(&ctx, Value::Object(body)).await.unwrap();

        let result = reload(&db).await;
        assert!(
            result.is_err(),
            "invalid Workflow row must make reload fail"
        );
    }

    #[tokio::test]
    async fn save_rejects_invalid_workflow() {
        let _lock = crate::test_scope::lock();
        ferris_schema::doctypes::register_doctypes();
        let db = ferris_db::memory_db().await.unwrap();
        let _ = ensure_base_capabilities(&db).await.unwrap();

        let wf = Workflow {
            name: "Bad".to_string(),
            doctype: "BadDoc".to_string(),
            initial_state: "Missing".to_string(),
            states: vec![WorkflowState {
                state: "Draft".to_string(),
                label: None,
                style: crate::workflow::StateStyle::Default,
                doc_status: ferris_core::DocStatus::Draft,
                allow_edit: vec![],
                allowed_actions: vec![],
                auto_assign: None,
                capabilities: vec![],
                color: None,
            }],
            transitions: vec![],
        };
        assert!(save(&db, &wf).await.is_err());
    }
}

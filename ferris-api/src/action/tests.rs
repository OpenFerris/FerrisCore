//! Focused tests for the pure half of action execution: parameter validation,
//! rule facts, context resolution and outcome normalization. The HTTP handler
//! test lives in `router/tests/action.rs`.

use super::*;
use ferris_core::i18n::{Catalog, I18n, Locale};
use ferris_schema::contract::WidgetParam;

fn admin() -> ferris_core::User {
    let mut user = ferris_core::User::system_user("admin@local".to_string(), "Admin".to_string());
    user.id = "admin@local".to_string();
    user.roles = vec!["System Manager".to_string()];
    user
}

fn param(name: &str, value_type: &str, required: bool) -> WidgetParam {
    WidgetParam {
        name: name.to_string(),
        value_type: value_type.to_string(),
        required,
        ..WidgetParam::default()
    }
}

fn args(pairs: &[(&str, Value)]) -> Map {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), value.clone()))
        .collect()
}

fn document(pairs: &[(&str, &str)]) -> Value {
    Value::Object(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), Value::from(*value)))
            .collect(),
    )
}

fn action(context: &str, target: &str) -> DynDocAction {
    DynDocAction {
        name: "probe.action".to_string(),
        document_type: "Probe".to_string(),
        label: "Probe Action".to_string(),
        action_type: "Server Action".to_string(),
        action: "probe.run".to_string(),
        context: context.to_string(),
        target: target.to_string(),
        refresh: "Auto".to_string(),
        ..DynDocAction::default()
    }
}

// --- parameters -----------------------------------------------------------

#[test]
fn args_are_validated_against_the_parameter_schema() {
    let mut mode = param("mode", "string", true);
    mode.options = vec!["simple".to_string(), "custom".to_string()];
    let mut detail = param("detail", "string", true);
    detail.depends_on = Some("mode == 'custom'".to_string());
    let params = vec![
        param("note", "string", true),
        param("count", "number", false),
        param("flag", "bool", false),
        mode,
        detail,
    ];
    let doc = document(&[("status", "draft")]);

    // The active required parameter is present and the conditional one is off.
    validate_args(
        &params,
        &args(&[
            ("note", Value::from("hello")),
            ("count", Value::from("3")),
            ("flag", Value::from("true")),
            ("mode", Value::from("simple")),
        ]),
        &doc,
    )
    .expect("a complete, well-typed argument set passes");

    // A conditional parameter becomes required once its expression is true.
    let error = validate_args(
        &params,
        &args(&[
            ("note", Value::from("hello")),
            ("mode", Value::from("custom")),
        ]),
        &doc,
    )
    .expect_err("the conditional parameter is missing");
    assert!(matches!(
        error,
        Error::Validation(ValidationError::Required(_))
    ));

    validate_args(
        &params,
        &args(&[
            ("note", Value::from("hello")),
            ("mode", Value::from("custom")),
            ("detail", Value::from("why")),
        ]),
        &doc,
    )
    .expect("the conditional parameter satisfied the rule");

    // Unknown keys, wrong types, select membership and a missing required key.
    for (bad, label) in [
        (
            args(&[("note", Value::from("x")), ("typo", Value::from("1"))]),
            "an unknown key",
        ),
        (args(&[]), "a missing required key"),
        (
            args(&[("note", Value::from("x")), ("count", Value::from("many"))]),
            "a non-numeric number",
        ),
        (
            args(&[("note", Value::from("x")), ("flag", Value::from("yes"))]),
            "a non-boolean bool",
        ),
        (
            args(&[("note", Value::from("x")), ("mode", Value::from("other"))]),
            "an option outside the declared list",
        ),
    ] {
        assert!(
            validate_args(&params, &bad, &doc).is_err(),
            "{label} must be refused"
        );
    }
}

#[test]
fn param_depends_on_sees_the_document() {
    let mut reason = param("reason", "string", true);
    reason.depends_on = Some("doc.status == 'active'".to_string());
    let params = vec![reason];

    validate_args(&params, &Map::new(), &document(&[("status", "draft")]))
        .expect("an inactive parameter is not required");
    let error = validate_args(&params, &Map::new(), &document(&[("status", "active")]))
        .expect_err("an active parameter is required");
    assert!(matches!(
        error,
        Error::Validation(ValidationError::Required(_))
    ));
    validate_args(
        &params,
        &args(&[("reason", Value::from("because"))]),
        &document(&[("status", "active")]),
    )
    .expect("the supplied value satisfies the active parameter");
}

#[test]
fn a_malformed_depends_on_is_refused() {
    let mut broken = param("reason", "string", false);
    broken.depends_on = Some("status ==".to_string());
    let error = validate_args(&[broken], &Map::new(), &document(&[]))
        .expect_err("the metadata expression does not parse");
    assert!(matches!(
        error,
        Error::Validation(ValidationError::Invalid(_))
    ));
}

// --- facts and rule expressions -------------------------------------------

#[test]
fn facts_expose_permissions_roles_and_document_fields() {
    let facts = ActionFacts::new(
        &admin(),
        Some("Probe"),
        "approve,verify".to_string(),
        3,
        "list",
    );
    let doc = document(&[("status", "active"), ("qty", "2")]);

    for expression in [
        "doc.status == 'active'",
        "status == 'active'",
        "doc.qty == 2",
        "can_write",
        "can_read && can_delete",
        // `.includes(...)` is only defined on `doc.`/`parent.`, so the fact is
        // reached through `doc.` (the lookup resolves the synthetic name first).
        "doc.roles.includes('System Manager')",
        "doc.custom_permissions.includes('approve')",
        "selection_count > 2",
        "page == 'list'",
        "user == 'admin@local'",
        "is_new == false",
        "is_dirty == false",
    ] {
        assert!(
            facts.allows(Some(expression), &doc),
            "`{expression}` must hold"
        );
    }

    // Fail-closed: an unparseable or unsupported expression is a denial. The
    // grammar only takes `.includes(...)` on `doc.`/`parent.`, so the bare form
    // is refused rather than silently accepted.
    for expression in [
        "doc.status ==",
        "doc.status.unknown_member",
        "page.unknown",
        "roles.includes('System Manager')",
    ] {
        assert!(
            !facts.allows(Some(expression), &doc),
            "`{expression}` must deny"
        );
    }
    // A missing field is the empty string, which is falsy, not an error.
    assert!(!facts.allows(Some("missing"), &doc));
    assert!(facts.allows(None, &doc));
    assert!(facts.allows(Some("   "), &doc));
}

#[test]
fn global_facts_have_no_doctype_rights() {
    let facts = ActionFacts::new(&admin(), None, String::new(), 0, "global");
    assert!(!facts.can_read);
    assert!(!facts.can_write);
    assert!(facts.custom_permissions.is_empty());
    assert!(facts.allows(Some("page == 'global'"), &Value::Null));
    // No document means `doc.status` resolves through the empty document.
    assert!(!facts.allows(Some("doc.status == 'active'"), &Value::Null));
}

// --- context and target ---------------------------------------------------

#[test]
fn stored_context_and_target_choose_the_request_kind() {
    let document_only = action("Document", "");
    assert_eq!(effective_target(&document_only), "Document");
    assert!(accepts(&document_only, RequestContext::Document));
    assert!(!accepts(&document_only, RequestContext::Collection));
    assert!(!accepts(&document_only, RequestContext::Global));

    let selection = action("Document + Collection", "Selection");
    assert!(accepts(&selection, RequestContext::Collection));
    assert!(!accepts(&selection, RequestContext::Document));

    let query = action("Collection", "Query");
    assert!(accepts(&query, RequestContext::Collection));

    let derived = action("Collection", "");
    assert_eq!(effective_target(&derived), "Selection");
    assert!(accepts(&derived, RequestContext::Collection));

    let bare = DynDocAction::default();
    assert_eq!(effective_context(&bare), "Document");
    assert_eq!(effective_target(&bare), "Document");

    let global = action("Global", "None");
    assert!(accepts(&global, RequestContext::Global));
    let derived_global = action("Global", "");
    assert_eq!(effective_target(&derived_global), "None");
    assert!(accepts(&derived_global, RequestContext::Global));
}

#[test]
fn request_context_is_inferred_and_validated() {
    assert_eq!(
        request_context(None, true, RequestContext::Document).unwrap(),
        RequestContext::Collection
    );
    assert_eq!(
        request_context(None, false, RequestContext::Document).unwrap(),
        RequestContext::Document
    );
    assert_eq!(
        request_context(Some("GLOBAL"), false, RequestContext::Document).unwrap(),
        RequestContext::Global
    );
    assert!(request_context(Some("sideways"), false, RequestContext::Document).is_err());
    assert!(is_reserved_doctype("global"));
    assert!(is_reserved_doctype(" Global "));
    assert!(!is_reserved_doctype("Global Settings"));
}

// --- outcome normalization ------------------------------------------------

#[test]
fn a_plain_value_is_wrapped_as_data() {
    let row = DynDocAction {
        label: "Acknowledge".to_string(),
        refresh: "Document".to_string(),
        ..DynDocAction::default()
    };
    let outcome = normalize_outcome(Value::from(42), &row);
    assert!(outcome.ok);
    assert_eq!(outcome.message.as_deref(), Some("Acknowledge"));
    assert_eq!(outcome.refresh, "document");
    assert_eq!(outcome.data, Value::from(42));
    assert_eq!(outcome.redirect, None);
    assert!(!outcome.close);
}

#[test]
fn an_ok_envelope_keeps_its_fields_and_normalizes_refresh() {
    let row = DynDocAction {
        label: "Acknowledge".to_string(),
        refresh: "Auto".to_string(),
        ..DynDocAction::default()
    };
    let outcome = normalize_outcome(
        serde_json::json!({
            "ok": true,
            "message": "done",
            "refresh": "LIST",
            "redirect": "/desk/Probe/1",
            "data": { "answer": 1 },
            "close": true,
        })
        .into(),
        &row,
    );
    assert!(outcome.ok);
    assert_eq!(outcome.message.as_deref(), Some("done"));
    assert_eq!(outcome.refresh, "list");
    assert_eq!(outcome.redirect.as_deref(), Some("/desk/Probe/1"));
    assert_eq!(outcome.data, serde_json::json!({ "answer": 1 }).into());
    assert!(outcome.close);

    let failed = normalize_outcome(
        serde_json::json!({ "ok": false, "message": "nope" }).into(),
        &row,
    );
    assert!(!failed.ok);
    assert_eq!(failed.refresh, "auto");

    // An unknown refresh falls back to the row instead of reaching the Desk.
    let unknown = normalize_outcome(
        serde_json::json!({ "ok": true, "refresh": "sometimes" }).into(),
        &row,
    );
    assert_eq!(unknown.refresh, "auto");
}

#[test]
fn an_object_without_a_boolean_ok_is_data() {
    let row = DynDocAction {
        label: "Run".to_string(),
        ..DynDocAction::default()
    };
    let outcome = normalize_outcome(serde_json::json!({ "ok": "yes", "value": 1 }).into(), &row);
    assert!(outcome.ok);
    assert_eq!(
        outcome.data,
        serde_json::json!({ "ok": "yes", "value": 1 }).into()
    );
    assert_eq!(outcome.refresh, "auto");
}

#[test]
fn args_normalize_to_an_object() {
    assert!(normalize_args(None).unwrap().is_empty());
    assert!(normalize_args(Some(Value::Null)).unwrap().is_empty());
    let object = normalize_args(Some(serde_json::json!({ "note": "x" }).into())).unwrap();
    assert_eq!(object.get("note"), Some(&Value::from("x")));
    assert!(normalize_args(Some(Value::from("text"))).is_err());
}

// --- localization ---------------------------------------------------------

#[test]
fn action_localization_touches_only_display_strings() {
    let spanish = Locale::parse("es").expect("es parses");
    let catalog = Catalog::from_toml(
        spanish.clone(),
        "\"Acknowledge\" = \"Reconocer\"\n\
         \"Help text\" = \"Texto de ayuda\"\n\
         \"Note\" = \"Nota\"\n",
    )
    .expect("the catalogue parses");
    let i18n = I18n::new(spanish.clone(), Vec::new()).with_catalog(catalog);
    let mut actions = vec![DynDocAction {
        name: "probe.ack".to_string(),
        label: "Acknowledge".to_string(),
        description: Some("Help text".to_string()),
        action: "probe.run".to_string(),
        action_type: "Server Action".to_string(),
        params: vec![WidgetParam {
            name: "note".to_string(),
            label: Some("Note".to_string()),
            ..WidgetParam::default()
        }],
        ..DynDocAction::default()
    }];

    localize_actions(&mut actions, &i18n, &spanish);

    assert_eq!(actions[0].label, "Reconocer");
    assert_eq!(actions[0].description.as_deref(), Some("Texto de ayuda"));
    assert_eq!(actions[0].name, "probe.ack");
    assert_eq!(actions[0].action, "probe.run");
    assert_eq!(actions[0].params[0].name, "note");
    assert_eq!(actions[0].params[0].label.as_deref(), Some("Nota"));
}

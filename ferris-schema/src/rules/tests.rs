//! Rule-language tests: grammar, fail modes and the `in` operator.

use super::*;

fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<RuleValue> + 'a {
    move |name| {
        pairs
            .iter()
            .find(|(field, _)| *field == name)
            .map(|(_, value)| RuleValue::Text((*value).to_string()))
    }
}

fn eval(expression: &str, pairs: &[(&str, &str)]) -> RuleResult<bool> {
    evaluate(expression, &lookup(pairs))
}

#[test]
fn empty_expression_is_true() {
    assert!(eval("", &[]).unwrap());
    assert!(eval("   ", &[]).unwrap());
    assert!(eval("eval:", &[]).unwrap());
}

#[test]
fn comparisons_and_boolean_operators_compose() {
    let fields = [("kind", "invoice"), ("amount", "10")];
    assert!(eval("doc.kind == 'invoice'", &fields).unwrap());
    assert!(eval("kind == \"invoice\"", &fields).unwrap());
    assert!(!eval("kind != 'invoice'", &fields).unwrap());
    assert!(eval("kind == 'invoice' && amount > 3", &fields).unwrap());
    assert!(!eval("kind == 'invoice' && amount < 3", &fields).unwrap());
    assert!(eval("(kind == 'x' || amount >= 10)", &fields).unwrap());
    assert!(eval("!(kind == 'x')", &fields).unwrap());
    assert!(eval("kind == 'invoice' and amount > 3", &fields).unwrap());
    assert!(eval("not (kind == 'x')", &fields).unwrap());
}

#[test]
fn membership_supports_lists_and_text() {
    let fields = [("kind", "invoice")];
    assert!(eval("kind in ('invoice', 'credit_note')", &fields).unwrap());
    assert!(eval("kind in ['invoice', 'credit_note']", &fields).unwrap());
    assert!(!eval("kind in ('credit_note',)", &fields).unwrap());
    assert!(eval("kind not in ('credit_note', 'quote')", &fields).unwrap());
    assert!(eval("kind in 'invoice,credit_note'", &fields).unwrap());
    assert!(!eval("kind not in 'invoice,credit_note'", &fields).unwrap());
}

#[test]
fn unknown_fields_are_empty_and_malformed_expressions_error() {
    assert!(!eval("doc.missing", &[]).unwrap());
    assert!(eval("!doc.missing", &[]).unwrap());

    let error = eval("doc.kind ===", &[("kind", "invoice")]).unwrap_err();
    assert!(error.position > 0, "{error}");
    let error = eval("doc.kind == 'unterminated", &[("kind", "invoice")]).unwrap_err();
    assert!(error.to_string().contains("unterminated"), "{error}");
    let error = eval("doc.kind @ 'invoice'", &[("kind", "invoice")]).unwrap_err();
    assert!(error.to_string().contains("unsupported"), "{error}");
}

#[test]
fn numbers_and_negative_literals() {
    let fields = [("amount", "-5")];
    assert!(eval("amount < 0", &fields).unwrap());
    assert!(eval("amount == -5", &fields).unwrap());
    assert!(eval("amount > -10", &fields).unwrap());
}

/// `===`/`!==` are exact aliases of `==`/`!=`. They used to be a syntax error,
/// and the Desk's fail-open policy turned that error into "the rule holds".
#[test]
fn strict_equality_is_an_exact_alias_of_loose_equality() {
    let fields = [("kind", "invoice")];
    assert!(eval("doc.kind === 'invoice'", &fields).unwrap());
    assert!(!eval("doc.kind === 'quote'", &fields).unwrap());
    assert!(eval("doc.kind !== 'quote'", &fields).unwrap());
    assert!(!eval("doc.kind !== 'invoice'", &fields).unwrap());
    assert_eq!(
        eval("doc.kind === 'invoice'", &fields).unwrap(),
        eval("doc.kind == 'invoice'", &fields).unwrap()
    );
    assert_eq!(
        eval("doc.kind !== 'invoice'", &fields).unwrap(),
        eval("doc.kind != 'invoice'", &fields).unwrap()
    );
    // The alias is a token, not text replacement: `!==` still needs a right
    // operand.
    assert!(eval("doc.kind !==", &fields).is_err());
}

/// `__islocal`/`__unsaved` are answered by the context. Omitting the fact is a
/// typed error, never "false".
#[test]
fn the_new_and_dirty_flags_come_from_the_context() {
    let fields = lookup(&[]);
    let new_and_dirty = RuleContext {
        is_new: Some(true),
        is_dirty: Some(true),
        ..RuleContext::default()
    };
    assert!(evaluate_with("__islocal", &fields, &new_and_dirty).unwrap());
    assert!(evaluate_with("__islocal && __unsaved", &fields, &new_and_dirty).unwrap());
    // Frappe also writes the `doc.` prefix.
    assert!(evaluate_with("doc.__islocal", &fields, &new_and_dirty).unwrap());
    assert!(evaluate_with("doc.__unsaved", &fields, &new_and_dirty).unwrap());

    let saved = RuleContext {
        is_new: Some(false),
        is_dirty: Some(false),
        ..RuleContext::default()
    };
    assert!(!evaluate_with("__islocal", &fields, &saved).unwrap());
    assert!(evaluate_with("!__islocal", &fields, &saved).unwrap());

    for expression in ["__islocal", "__unsaved"] {
        let error = evaluate_with(expression, &fields, &RuleContext::default()).unwrap_err();
        assert_eq!(error.kind, RuleErrorKind::Unsupported, "{error}");
        assert!(error.message.contains(expression), "{error}");
    }

    // A member on a special variable is not part of the grammar.
    let error = evaluate_with("__islocal.length", &fields, &new_and_dirty).unwrap_err();
    assert_eq!(error.kind, RuleErrorKind::Unsupported, "{error}");
    let error = evaluate_with("doc.__islocal.length", &fields, &new_and_dirty).unwrap_err();
    assert_eq!(error.kind, RuleErrorKind::Unsupported, "{error}");
}

/// `.length` and `.includes(...)` read a resolved list or text.
#[test]
fn member_access_reads_list_and_text_length_and_membership() {
    let fields = |name: &str| match name {
        "items" => Some(RuleValue::List(vec![
            RuleValue::Text("a".to_string()),
            RuleValue::Text("b".to_string()),
        ])),
        "tags" => Some(RuleValue::Text("alpha,beta".to_string())),
        "flag" => Some(RuleValue::Bool(true)),
        _ => None,
    };

    assert!(evaluate("doc.items.length == 2", &fields).unwrap());
    assert!(!evaluate("doc.items.length == 0", &fields).unwrap());
    assert!(evaluate("doc.items.length > 1", &fields).unwrap());
    assert!(evaluate("doc.items.includes('a')", &fields).unwrap());
    assert!(!evaluate("doc.items.includes('z')", &fields).unwrap());
    assert!(evaluate("doc.tags.length == 10", &fields).unwrap());
    assert!(evaluate("doc.tags.includes('beta')", &fields).unwrap());
    assert!(!evaluate("doc.tags.includes('gamma')", &fields).unwrap());
    assert!(evaluate("!doc.items.includes('z')", &fields).unwrap());

    let error = evaluate("doc.flag.length == 1", &fields).unwrap_err();
    assert_eq!(error.kind, RuleErrorKind::Unsupported, "{error}");
    let error = evaluate("doc.flag.includes('true')", &fields).unwrap_err();
    assert_eq!(error.kind, RuleErrorKind::Unsupported, "{error}");
    let error = evaluate("doc.items.includes", &fields).unwrap_err();
    assert_eq!(error.kind, RuleErrorKind::Unsupported, "{error}");
    let error = evaluate("doc.items.includes('a', 'b')", &fields).unwrap_err();
    assert_eq!(error.kind, RuleErrorKind::Syntax, "{error}");

    // `.length` on a field is a member, not part of the field name.
    assert!(evaluate("doc.tags.length", &fields).unwrap());
}

/// `parent.<field>` resolves against the parent document only when the context
/// provides one; otherwise it is an explicit error naming the expression.
#[test]
fn parent_fields_need_a_parent_context() {
    let child = lookup(&[]);
    let error = evaluate("parent.status == 'Open'", &child).unwrap_err();
    assert_eq!(error.kind, RuleErrorKind::Unsupported, "{error}");
    assert!(error.message.contains("parent.status"), "{error}");

    let error = evaluate("parent", &child).unwrap_err();
    assert_eq!(error.kind, RuleErrorKind::Unsupported, "{error}");

    let parent = lookup(&[("status", "Open")]);
    let context = RuleContext {
        parent: Some(&parent),
        ..RuleContext::default()
    };
    assert!(evaluate_with("parent.status == 'Open'", &child, &context).unwrap());
    assert!(!evaluate_with("parent.status == 'Closed'", &child, &context).unwrap());

    // The child's own fields are a different document.
    let child = lookup(&[("status", "Open")]);
    assert!(!evaluate_with("parent.status == 'Closed'", &child, &context).unwrap());
}

/// A dotted identifier that is not `doc.`/`parent.`/a supported member is an
/// error. It used to become a lookup of the whole string, which every caller
/// answered with the empty value.
#[test]
fn unknown_dotted_identifiers_fail_instead_of_becoming_empty() {
    let items = |name: &str| match name {
        "items" => Some(RuleValue::List(vec![RuleValue::Text("a".to_string())])),
        _ => None,
    };
    for expression in ["items.length == 1", "foo.bar == 1", "doc.items.size == 1"] {
        let error = evaluate(expression, &items).unwrap_err();
        assert_eq!(
            error.kind,
            RuleErrorKind::Unsupported,
            "{expression}: {error}"
        );
    }
    let error = evaluate("doc.items.size == 1", &items).unwrap_err();
    assert!(error.message.contains(".size"), "{error}");
}

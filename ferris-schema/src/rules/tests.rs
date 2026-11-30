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

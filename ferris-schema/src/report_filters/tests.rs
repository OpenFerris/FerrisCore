use super::*;
use ferris_core::Value;
use serde_json::json;

fn raw(value: serde_json::Value) -> Value {
    Value::from_json(value)
}

fn parse(value: serde_json::Value) -> Result<Vec<DeclarativeFilter>> {
    parse_declarative_filters(&raw(value))
}

fn message(error: &Error) -> String {
    error.to_string()
}

#[test]
fn a_declaration_round_trips_with_its_types_and_defaults() {
    let filters = parse(json!([
        { "fieldname": "status", "label": "Status", "fieldtype": "Select",
          "options": "open\nclosed", "default": "open", "reqd": true },
        { "fieldname": "from_date", "fieldtype": "Date", "default": "2026-01-01" },
        { "fieldname": "min_amount", "label": "Minimum", "fieldtype": "Float",
          "default": "12.5" },
        { "fieldname": "paid", "fieldtype": "Check", "default": false },
        { "fieldname": "customer", "fieldtype": "Link", "options": "Customer" }
    ]))
    .expect("a valid declaration parses");

    assert_eq!(filters.len(), 5);
    assert_eq!(filters[0].fieldname, "status");
    assert_eq!(filters[0].label, "Status");
    assert_eq!(filters[0].options.as_deref(), Some("open\nclosed"));
    assert_eq!(filters[0].default, Some(Value::string("open")));
    assert!(filters[0].reqd);
    // A numeric default normalizes to the value the control would send.
    assert_eq!(filters[2].default, Some(Value::from(12.5)));
    assert_eq!(filters[3].default, Some(Value::Bool(false)));
    // A label that is not declared falls back to the fieldname.
    assert_eq!(filters[1].label, "from_date");
}

#[test]
fn an_empty_value_declares_no_filters() {
    assert!(parse(json!(null)).unwrap().is_empty());
    assert!(parse(json!([])).unwrap().is_empty());
    assert!(parse(json!("")).unwrap().is_empty());
    assert!(parse(json!("   ")).unwrap().is_empty());
    assert!(
        parse_declarative_filters(&Value::Null).unwrap().is_empty(),
        "an absent field reads as no filters"
    );
}

#[test]
fn a_json_string_is_accepted_as_well_as_an_array() {
    let filters = parse(json!(
        "[{\"fieldname\":\"status\",\"fieldtype\":\"Data\",\"default\":\"open\"}]"
    ))
    .expect("the text form parses");
    assert_eq!(filters.len(), 1);
    assert_eq!(filters[0].default, Some(Value::string("open")));
}

#[test]
fn broken_json_names_the_field() {
    let error = parse_declarative_filters(&Value::string("[{not json"))
        .expect_err("malformed JSON is refused");
    let text = message(&error);
    assert!(text.contains("Report.filters"), "{text}");
    assert!(text.contains("not valid JSON"), "{text}");
}

#[test]
fn a_non_array_declaration_is_refused() {
    let error = parse(json!({ "fieldname": "status" })).expect_err("an object is not a list");
    assert!(message(&error).contains("must be a JSON array"), "{error}");
}

#[test]
fn an_unknown_fieldtype_names_the_index_and_field() {
    let error = parse(json!([
        { "fieldname": "status", "fieldtype": "Wat" }
    ]))
    .expect_err("an unknown fieldtype is refused");
    let text = message(&error);
    assert!(text.contains("Report.filters[0].fieldtype"), "{text}");
    assert!(text.contains("unknown fieldtype `Wat`"), "{text}");
    assert!(text.contains("Data"), "{text}");
}

#[test]
fn a_link_without_a_target_is_refused() {
    let error = parse(json!([
        { "fieldname": "customer", "fieldtype": "Link" }
    ]))
    .expect_err("Link needs options");
    let text = message(&error);
    assert!(text.contains("Report.filters[0].options"), "{text}");
    assert!(text.contains("target DocType"), "{text}");
}

#[test]
fn a_select_without_choices_is_refused() {
    let error = parse(json!([
        { "fieldname": "status", "fieldtype": "Select", "options": "  " }
    ]))
    .expect_err("Select needs options");
    let text = message(&error);
    assert!(text.contains("Report.filters[0].options"), "{text}");
    assert!(text.contains("choices"), "{text}");
}

#[test]
fn a_duplicate_fieldname_names_the_second_entry() {
    let error = parse(json!([
        { "fieldname": "status", "fieldtype": "Data" },
        { "fieldname": "status", "fieldtype": "Data" }
    ]))
    .expect_err("duplicates are refused");
    let text = message(&error);
    assert!(text.contains("Report.filters[1].fieldname"), "{text}");
    assert!(text.contains("duplicate"), "{text}");
}

#[test]
fn an_incompatible_default_names_the_entry() {
    let check = parse(json!([
        { "fieldname": "paid", "fieldtype": "Check", "default": "yes" }
    ]))
    .expect_err("a Check default is boolean");
    assert!(
        message(&check).contains("Report.filters[0].default"),
        "{check}"
    );

    let integer = parse(json!([
        { "fieldname": "qty", "fieldtype": "Int", "default": 1.5 }
    ]))
    .expect_err("an Int default is integral");
    assert!(
        message(&integer).contains("must be an integer"),
        "{integer}"
    );

    let select = parse(json!([
        { "fieldname": "status", "fieldtype": "Select",
          "options": "open\nclosed", "default": "archived" }
    ]))
    .expect_err("a Select default must be a choice");
    assert!(
        message(&select).contains("declared choices (open, closed)"),
        "{select}"
    );
}

#[test]
fn a_fieldname_that_is_not_an_identifier_is_refused() {
    let error = parse(json!([
        { "fieldname": "due date", "fieldtype": "Date" }
    ]))
    .expect_err("a filter name is a key");
    let text = message(&error);
    assert!(text.contains("Report.filters[0].fieldname"), "{text}");
    assert!(text.contains("not a valid filter name"), "{text}");
}

#[test]
fn values_fill_defaults_and_coerce_to_the_declared_type() {
    let filters = parse(json!([
        { "fieldname": "status", "fieldtype": "Select",
          "options": "open\nclosed", "default": "open" },
        { "fieldname": "qty", "fieldtype": "Int" },
        { "fieldname": "paid", "fieldtype": "Check" },
        { "fieldname": "customer", "fieldtype": "Link", "options": "Customer" }
    ]))
    .unwrap();

    let resolved = validate_filter_values(
        &filters,
        &raw(json!({
            "qty": "3",
            "paid": true,
            "customer": "CUST-1"
        })),
    )
    .expect("the values are valid");

    assert_eq!(resolved.get("status"), Some(&Value::string("open")));
    assert_eq!(resolved.get("qty"), Some(&Value::from(3)));
    assert_eq!(resolved.get("paid"), Some(&Value::Bool(true)));
    assert_eq!(resolved.get("customer"), Some(&Value::string("CUST-1")));
}

#[test]
fn a_missing_required_filter_names_the_field() {
    let filters = parse(json!([
        { "fieldname": "from_date", "label": "From", "fieldtype": "Date", "reqd": true }
    ]))
    .unwrap();
    let error =
        validate_filter_values(&filters, &raw(json!({}))).expect_err("required is enforced");
    match &error {
        Error::Validation(ValidationError::InvalidValue { field, .. }) => {
            assert_eq!(field, "from_date");
        }
        other => panic!("expected InvalidValue, got {other:?}"),
    }
    assert!(message(&error).contains("is required"), "{error}");
}

#[test]
fn a_blank_required_value_is_absent() {
    let filters = parse(json!([
        { "fieldname": "from_date", "fieldtype": "Date", "reqd": true }
    ]))
    .unwrap();
    let error = validate_filter_values(&filters, &raw(json!({ "from_date": "  " })))
        .expect_err("blank is absent");
    assert!(message(&error).contains("is required"), "{error}");
}

#[test]
fn an_undeclared_key_is_refused_by_name() {
    let filters = parse(json!([])).unwrap();
    let error = validate_filter_values(&filters, &raw(json!({ "status": "open" })))
        .expect_err("undeclared keys are refused");
    match &error {
        Error::Validation(ValidationError::InvalidValue { field, .. }) => {
            assert_eq!(field, "status");
        }
        other => panic!("expected InvalidValue, got {other:?}"),
    }
}

#[test]
fn a_value_of_the_wrong_type_is_refused() {
    let filters = parse(json!([
        { "fieldname": "qty", "fieldtype": "Int" },
        { "fieldname": "customer", "fieldtype": "Link", "options": "Customer" },
        { "fieldname": "status", "fieldtype": "Select", "options": "open\nclosed" }
    ]))
    .unwrap();

    for (values, field) in [
        (json!({ "qty": "many" }), "qty"),
        (json!({ "customer": { "name": "CUST-1" } }), "customer"),
        (json!({ "status": "archived" }), "status"),
    ] {
        let error = validate_filter_values(&filters, &raw(values.clone()))
            .expect_err("a wrong type is refused");
        match &error {
            Error::Validation(ValidationError::InvalidValue { field: named, .. }) => {
                assert_eq!(named, field);
            }
            other => panic!("expected InvalidValue for {values}, got {other:?}"),
        }
    }
}

#[test]
fn values_must_be_an_object() {
    let filters = parse(json!([])).unwrap();
    let error = validate_filter_values(&filters, &raw(json!(["open"])))
        .expect_err("an array is not a filter map");
    assert!(message(&error).contains("must be an object"), "{error}");
}

use super::*;

#[test]
fn test_is_valid_email() {
    assert!(is_valid_email("test@example.com"));
    assert!(!is_valid_email("invalid"));
    assert!(!is_valid_email("@example.com"));
    // Private installs use dotless domains; the rest of the shape is checked.
    assert!(is_valid_email("admin@local"));
    assert!(!is_valid_email("a@.local"));
    assert!(!is_valid_email("a@local."));
}

#[test]
fn test_is_valid_phone() {
    assert!(is_valid_phone("+1-555-123-4567"));
    assert!(!is_valid_phone("123"));
}

/// DOC12: `is_valid_phone` used to strip every non-digit, so letters and other
/// garbage were ignored as long as ten digits remained.
#[test]
fn test_phone_rejects_letters_and_short_digit_runs() {
    assert!(!is_valid_phone("abcdefghij0123456789"));
    assert!(!is_valid_phone("call me on 555 123 4567 maybe"));
    assert!(!is_valid_phone("12345"));
    // Formats that are genuinely phone numbers still pass.
    assert!(is_valid_phone("+34 600 123 456"));
    assert!(is_valid_phone("(555) 123-4567"));
}

#[test]
fn test_is_valid_url() {
    assert!(is_valid_url("https://example.com"));
    assert!(!is_valid_url("not-a-url"));
}

fn meta(fieldtype: &str) -> ferris_schema::registry::FieldMeta {
    ferris_schema::registry::FieldMeta {
        fieldname: "amount".to_string(),
        fieldtype: fieldtype.to_string(),
        ..Default::default()
    }
}

/// A7: `min_value` was a no-op for `Float`/`Currency`, so a field with
/// `min_value: "0"` accepted -999999.
#[test]
fn test_number_min_value_is_enforced() {
    let mut m = meta("Float");
    m.min_value = Some("0".to_string());
    let err = validate_field("amount", &Value::from(-999_999), &m).unwrap_err();
    assert!(err.to_string().contains(">= 0"), "{err}");
    validate_field("amount", &Value::from(0), &m).unwrap();
}

#[test]
fn test_number_max_value_is_enforced() {
    let mut m = meta("Currency");
    m.max_value = Some("1000".to_string());
    let err = validate_field("amount", &Value::from(1500), &m).unwrap_err();
    assert!(err.to_string().contains("<= 1000"), "{err}");
}

/// A7: `precision` was read nowhere, so `precision: 2` stored 1.239.
#[test]
fn test_currency_precision_is_enforced() {
    let mut m = meta("Currency");
    m.precision = Some(2);
    let err = validate_field("amount", &Value::from(1.239), &m).unwrap_err();
    assert!(err.to_string().contains("2 decimal places"), "{err}");
    validate_field("amount", &Value::from(1.24), &m).unwrap();
}

/// `Currency`/`Percent` validation uses exact decimals: `0.1 + 0.2` is `0.3`,
/// and an object is not a number even if it has numeric fields.
#[test]
fn test_currency_validation_is_decimal_exact() {
    use std::str::FromStr;

    let mut m = meta("Currency");
    m.precision = Some(2);
    let a = rust_decimal::Decimal::from_str("0.1").unwrap();
    let b = rust_decimal::Decimal::from_str("0.2").unwrap();
    validate_field("amount", &Value::from(a), &m).unwrap();
    validate_field("amount", &Value::from(b), &m).unwrap();
    validate_field("amount", &Value::from(a + b), &m).unwrap();

    let object = ferris_core::value!({ "a": 1 });
    let err = validate_field("amount", &object, &m).unwrap_err();
    assert!(err.to_string().contains("exact decimal"), "{err}");
}

/// A7: Float/Currency values that parse as no number at all are refused.
#[test]
fn test_non_numeric_values_are_rejected_for_numbers() {
    let m = meta("Float");
    let err = validate_field("amount", &ferris_core::value!({ "a": 1 }), &m).unwrap_err();
    assert!(err.to_string().contains("must be a number"), "{err}");
    validate_field("amount", &Value::from("42.5"), &m).unwrap();
}

/// A7: a `Date` field used to accept `12345`, `{"a":1}` and garbage text.
#[test]
fn test_date_field_rejects_non_dates() {
    let m = meta("Date");
    let err = validate_field("when", &Value::from(12345), &m).unwrap_err();
    assert!(err.to_string().contains("must be a string"), "{err}");
    let err = validate_field("when", &ferris_core::value!({ "a": 1 }), &m).unwrap_err();
    assert!(err.to_string().contains("must be a string"), "{err}");
    let err = validate_field("when", &Value::from("no-es-una-fecha"), &m).unwrap_err();
    assert!(err.to_string().contains("Invalid Date"), "{err}");
    validate_field("when", &Value::from("2026-10-08"), &m).unwrap();
}

#[test]
fn test_datetime_field_accepts_iso8601() {
    let m = meta("Datetime");
    validate_field("when", &Value::from("2026-10-08T10:30:00Z"), &m).unwrap();
    validate_field("when", &Value::from("2026-10-08 10:30:00"), &m).unwrap();
    let err = validate_field("when", &Value::from("2026/10/08"), &m).unwrap_err();
    assert!(err.to_string().contains("Invalid Datetime"), "{err}");
}

/// A7: `max_length` compared `len()` (bytes), rejecting multibyte strings
/// that fit — 10 characters of 日本語 occupy 30 bytes.
#[test]
fn test_max_length_counts_characters_not_bytes() {
    let mut m = meta("Data");
    m.fieldname = "title".to_string();
    m.max_length = Some(10);
    // 6 characters / 18 bytes at max_length 10 — byte counting would
    // reject it, character counting admits it.
    validate_field("title", &Value::from("日本語日本語"), &m).unwrap();
    // 12 characters / 36 bytes — over the limit either way.
    let err = validate_field("title", &Value::from("日本語日本語日本語日本語"), &m).unwrap_err();
    assert!(
        err.to_string().contains("Maximum length is 10 characters"),
        "{err}"
    );
}

/// DOC3: an `Int` field used to accept anything `Value::as_i64` could not read
/// (`"abc"`, `true`, `1.5`, `[]`, `{}`) because the range check was the whole
/// body and was entered only for an `i64`. Every one of those is refused now,
/// while a real integer (and a numeric string) still passes.
#[test]
fn test_int_field_rejects_non_integers() {
    let m = meta("Int");
    for bad in [
        Value::from("abc"),
        Value::from(true),
        Value::from(1.5),
        Value::from((Vec::<Value>::new())),
        ferris_core::value!({ "a": 1 }),
    ] {
        let err = validate_field("amount", &bad, &m).unwrap_err();
        assert!(
            err.to_string().contains("must be an integer"),
            "{bad:?} -> {err}"
        );
    }
    validate_field("amount", &Value::from(7), &m).unwrap();
    validate_field("amount", &Value::from("42"), &m).unwrap();
}

/// DOC3: the min/max range still applies to an `Int`, and the value that fails
/// the range is an integer (not a shape failure).
#[test]
fn test_int_field_still_enforces_range() {
    let mut m = meta("Int");
    m.min_value = Some("1".to_string());
    m.max_value = Some("10".to_string());
    let err = validate_field("amount", &Value::from(0), &m).unwrap_err();
    assert!(err.to_string().contains(">= 1"), "{err}");
    let err = validate_field("amount", &Value::from(11), &m).unwrap_err();
    assert!(err.to_string().contains("<= 10"), "{err}");
    validate_field("amount", &Value::from(5), &m).unwrap();
}

// ---- the typed fieldtypes that used to fall through the catch-all ----

/// `Percent` is a number whose only bounds are the metadata's: -5% refunds
/// and 150% bonuses are legal values Frappe stores without complaint.
#[test]
fn percent_is_a_number_with_metadata_as_the_only_bound() {
    let m = meta("Percent");
    validate_field("amount", &Value::from(0), &m).unwrap();
    validate_field("amount", &Value::from(-5), &m).unwrap();
    validate_field("amount", &Value::from(150), &m).unwrap();
    validate_field("amount", &Value::from("87.5"), &m).unwrap();
    let err = validate_field("amount", &Value::from("no-es-un-numero"), &m).unwrap_err();
    assert!(err.to_string().contains("must be a number"), "{err}");

    let mut ranged = meta("Percent");
    ranged.min_value = Some("0".to_string());
    let err = validate_field("amount", &Value::from(-1), &ranged).unwrap_err();
    assert!(err.to_string().contains(">= 0"), "{err}");
}

/// `Rating` defaults to the 0..=5 star range, and a declared `max_value`
/// *replaces* the default instead of narrowing it.
#[test]
fn rating_defaults_to_the_star_range_unless_metadata_says_otherwise() {
    let m = meta("Rating");
    validate_field("amount", &Value::from(0), &m).unwrap();
    validate_field("amount", &Value::from(4.5), &m).unwrap();
    validate_field("amount", &Value::from("5"), &m).unwrap();
    let err = validate_field("amount", &Value::from(5.5), &m).unwrap_err();
    assert!(err.to_string().contains("<= 5"), "{err}");
    let err = validate_field("amount", &Value::from(-1), &m).unwrap_err();
    assert!(err.to_string().contains(">= 0"), "{err}");

    let mut widened = meta("Rating");
    widened.max_value = Some("10".to_string());
    validate_field("amount", &Value::from(7), &widened).unwrap();
}

/// `Duration` stores whole elapsed seconds: an integer, non-negative by
/// default.
#[test]
fn duration_is_whole_non_negative_seconds() {
    let m = meta("Duration");
    validate_field("amount", &Value::from(0), &m).unwrap();
    validate_field("amount", &Value::from(3661), &m).unwrap();
    validate_field("amount", &Value::from("90"), &m).unwrap();
    let err = validate_field("amount", &Value::from(-5), &m).unwrap_err();
    assert!(err.to_string().contains(">= 0"), "{err}");
    let err = validate_field("amount", &Value::from(1.5), &m).unwrap_err();
    assert!(err.to_string().contains("must be an integer"), "{err}");
    let err = validate_field("amount", &Value::from("abc"), &m).unwrap_err();
    assert!(err.to_string().contains("must be an integer"), "{err}");
}

/// `Geolocation` accepts the three shapes the Desk can produce — GeoJSON
/// text, the parsed object and the legacy `"lat,lon"` pair — plus the
/// cleared field.
#[test]
fn geolocation_accepts_geojson_and_the_legacy_latlon_pair() {
    let m = meta("Geolocation");
    validate_field(
        "amount",
        &Value::from(r#"{"type":"Point","coordinates":[-3.7038,40.4168]}"#),
        &m,
    )
    .unwrap();
    validate_field(
        "amount",
        &Value::from(r#"{"type":"FeatureCollection","features":[]}"#),
        &m,
    )
    .unwrap();
    validate_field("amount", &Value::from("40.4168, -3.7038"), &m).unwrap();
    let point = serde_json::from_str::<Value>(r#"{"type":"Point","coordinates":[0,0]}"#).unwrap();
    validate_field("amount", &point, &m).unwrap();
    validate_field("amount", &Value::from(""), &m).unwrap();
    // The empty Feature Frappe leaves behind: a null geometry is legal.
    validate_field(
        "amount",
        &Value::from(r#"{"type":"Feature","geometry":null}"#),
        &m,
    )
    .unwrap();
}

/// Anything that is not a location is refused at the store, even though the
/// map widget degrades gracefully on the client.
#[test]
fn geolocation_refuses_shapes_that_are_not_a_location() {
    let m = meta("Geolocation");
    for bad in [
        "91,0",  // latitude out of range
        "0,181", // longitude out of range
        "solo texto",
        r#"{"type":"Blob","coordinates":[0,0]}"#, // unknown type
        r#"{"type":"Point"}"#,                    // missing coordinates
        r#"{"type":"FeatureCollection"}"#,        // missing features
        r#"{"type":"Feature","geometry":{"type":"Feature"}}"#, // geometry must be a geometry
    ] {
        let err = validate_field("amount", &Value::from(bad), &m).unwrap_err();
        assert!(
            err.to_string().contains("Geolocation") || err.to_string().contains("GeoJSON"),
            "{bad}: {err}"
        );
    }
    let err = validate_field("amount", &Value::from(42), &m).unwrap_err();
    assert!(err.to_string().contains("must be a GeoJSON"), "{err}");
}

/// `Signature` is the canvas' base64 data URL — the same shape Frappe
/// stores — or the empty string for "cleared".
#[test]
fn signature_is_the_canvas_data_url_or_nothing() {
    let m = meta("Signature");
    validate_field(
        "amount",
        &Value::from("data:image/png;base64,iVBORw0KGgo="),
        &m,
    )
    .unwrap();
    validate_field("amount", &Value::from(""), &m).unwrap();
    for bad in [
        "firma.png",              // not a data URL
        "data:image/png;base64,", // empty payload
        "data:image/png,raw",     // declared but not base64
    ] {
        let err = validate_field("amount", &Value::from(bad), &m).unwrap_err();
        assert!(err.to_string().contains("data URL"), "{bad}: {err}");
    }
    let err = validate_field("amount", &ferris_core::value!({ "png": true }), &m).unwrap_err();
    assert!(err.to_string().contains("data URL"), "{err}");
}

/// `Attach`/`Attach Image` store the file's served path as a string; any
/// other storage shape would never reach the gallery or the `<img>`.
#[test]
fn attach_stores_a_path_string() {
    for fieldtype in ["Attach", "Attach Image"] {
        let m = meta(fieldtype);
        validate_field("amount", &Value::from("/files/informe.pdf"), &m).unwrap();
        validate_field("amount", &Value::from(""), &m).unwrap();
        let err = validate_field("amount", &ferris_core::value!({ "url": "x" }), &m).unwrap_err();
        assert!(err.to_string().contains("file path string"), "{err}");
        let err = validate_field("amount", &Value::from(7), &m).unwrap_err();
        assert!(err.to_string().contains("file path string"), "{err}");
    }
}

#[test]
fn a_required_field_rejects_an_empty_string() {
    let mut field = meta("Data");
    field.reqd = true;
    assert!(validate_field("title", &Value::Null, &field).is_err());
    assert!(validate_field("title", &Value::string(""), &field).is_err());
    assert!(validate_field("title", &Value::string("x"), &field).is_ok());
}

/// A15/H3: `non_negative` is an independent lower bound for the numeric
/// fieldtypes Frappe documents it on.
#[test]
fn non_negative_refuses_negative_numbers() {
    for fieldtype in ["Currency", "Float", "Int", "Percent"] {
        let mut field = meta(fieldtype);
        field.non_negative = true;
        let err = validate_field("amount", &Value::from(-1), &field).unwrap_err();
        assert!(
            err.to_string().contains(">= 0"),
            "{fieldtype} accepted a negative value: {err}"
        );
        validate_field("amount", &Value::from(0), &field).unwrap();
        validate_field("amount", &Value::from(3), &field).unwrap();
    }
}

fn conditional_meta(mandatory: Option<&str>, read_only: Option<&str>) -> DoctypeMeta {
    DoctypeMeta {
        name: "RuleProbe".to_string(),
        fields: vec![
            ferris_schema::FieldMeta::data("kind"),
            ferris_schema::FieldMeta::data("amount_type"),
            ferris_schema::FieldMeta {
                fieldname: "amount".to_string(),
                fieldtype: "Currency".to_string(),
                mandatory_depends_on: mandatory.map(str::to_string),
                ..Default::default()
            },
            ferris_schema::FieldMeta::check("locked"),
            ferris_schema::FieldMeta {
                fieldname: "note".to_string(),
                fieldtype: "Data".to_string(),
                read_only_depends_on: read_only.map(str::to_string),
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "code".to_string(),
                fieldtype: "Data".to_string(),
                set_only_once: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

/// A4/H2: the server applies `mandatory_depends_on`, including `&&` and `in`.
#[test]
fn mandatory_depends_on_is_evaluated_on_the_server() {
    let meta = conditional_meta(
        Some("doc.kind == 'invoice' && doc.amount_type in ('gross', 'net')"),
        None,
    );
    let err = validate_mandatory_conditions(
        &meta,
        &ferris_core::value!({ "kind": "invoice", "amount_type": "gross" }),
    )
    .unwrap_err();
    assert!(err.to_string().contains("required"), "{err}");

    validate_mandatory_conditions(
        &meta,
        &ferris_core::value!({ "kind": "invoice", "amount_type": "gross", "amount": 10 }),
    )
    .unwrap();
    // The condition is false for another kind: the field may stay empty.
    validate_mandatory_conditions(
        &meta,
        &ferris_core::value!({ "kind": "quote", "amount_type": "gross" }),
    )
    .unwrap();
}

/// A4/H2: an expression the parser cannot understand is a validation error, not
/// a silently disabled rule.
#[test]
fn an_unparsable_condition_fails_closed() {
    let meta = conditional_meta(Some("doc.kind ==="), None);
    let err = validate_mandatory_conditions(&meta, &ferris_core::value!({ "kind": "invoice" }))
        .unwrap_err();
    assert!(err.to_string().contains("invalid condition"), "{err}");
}

/// The JavaScript habits an author brings to metadata: `===` and `.length` used
/// to be a parse error (fail-closed here, silently false in the Desk). Both are
/// part of the language now and the server evaluates them.
#[test]
fn mandatory_conditions_accept_strict_equality_and_member_access() {
    let meta = conditional_meta(
        Some("doc.kind === 'invoice' && doc.items.length == 0"),
        None,
    );

    // Active condition, empty required field.
    let err = validate_mandatory_conditions(
        &meta,
        &ferris_core::value!({ "kind": "invoice", "items": (Vec::<Value>::new()) }),
    )
    .unwrap_err();
    assert!(err.to_string().contains("required"), "{err}");

    // One child row makes the condition false.
    validate_mandatory_conditions(
        &meta,
        &ferris_core::value!({ "kind": "invoice", "items": [{ "item": "a" }] }),
    )
    .unwrap();
    // Another kind makes it false too.
    validate_mandatory_conditions(
        &meta,
        &ferris_core::value!({ "kind": "quote", "items": (Vec::<Value>::new()) }),
    )
    .unwrap();
}

/// `.includes(...)` is the other member a real ERP expression uses; it reads the
/// same list and text shapes the rule language already supports.
#[test]
fn mandatory_conditions_accept_includes_on_lists_and_text() {
    let meta = conditional_meta(Some("doc.tags.includes('urgent')"), None);

    // List membership.
    let err = validate_mandatory_conditions(&meta, &ferris_core::value!({ "tags": ["urgent"] }))
        .unwrap_err();
    assert!(err.to_string().contains("required"), "{err}");
    validate_mandatory_conditions(&meta, &ferris_core::value!({ "tags": ["normal"] })).unwrap();

    // A text field works the same way (substring).
    let err =
        validate_mandatory_conditions(&meta, &ferris_core::value!({ "tags": "urgent,draft" }))
            .unwrap_err();
    assert!(err.to_string().contains("required"), "{err}");
    validate_mandatory_conditions(&meta, &ferris_core::value!({ "tags": "normal" })).unwrap();
}

/// The engine has no parent document and no unsaved flag, so those constructs
/// are refused as an invalid condition instead of silently switching the rule
/// off. An unknown member and an unknown dotted root behave the same way.
#[test]
fn context_only_or_unknown_constructs_fail_closed() {
    for expression in [
        "__islocal",
        "doc.__islocal",
        "__unsaved",
        "parent.status == 'Open'",
        "doc.items.size == 0",
        "items.length == 0",
    ] {
        let meta = conditional_meta(Some(expression), None);
        let err = validate_mandatory_conditions(
            &meta,
            &ferris_core::value!({ "kind": "invoice", "items": (Vec::<Value>::new()) }),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("invalid condition"),
            "{expression}: {err}"
        );
    }
}

/// A15: `set_only_once` and `read_only_depends_on` compare against the stored
/// row, so an unchanged value round-trips and a changed one is refused.
#[test]
fn update_rules_compare_changes_with_the_stored_row() {
    let meta = conditional_meta(None, Some("doc.locked"));
    let stored: HashMap<String, Value> = [
        ("code".to_string(), Value::from("A")),
        ("note".to_string(), Value::from("first")),
        ("locked".to_string(), Value::Bool(true)),
        ("amount".to_string(), Value::from(0)),
    ]
    .into_iter()
    .collect();

    // Unchanged values are always fine.
    validate_update_rules(
        &meta,
        &stored,
        &ferris_core::value!({ "code": "A", "note": "first", "locked": true, "amount": 0 }),
    )
    .unwrap();

    let err = validate_update_rules(
        &meta,
        &stored,
        &ferris_core::value!({ "code": "B", "note": "first", "locked": true, "amount": 0 }),
    )
    .unwrap_err();
    assert!(err.to_string().contains("set only once"), "{err}");

    let err = validate_update_rules(
        &meta,
        &stored,
        &ferris_core::value!({ "code": "A", "note": "second", "locked": true, "amount": 0 }),
    )
    .unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");

    // The condition no longer holds: the same change is accepted.
    validate_update_rules(
        &meta,
        &stored,
        &ferris_core::value!({ "code": "A", "note": "second", "locked": false, "amount": 0 }),
    )
    .unwrap();

    // A write-once field may be set by the first save (stored empty).
    let empty: HashMap<String, Value> = [("code".to_string(), Value::string(""))]
        .into_iter()
        .collect();
    validate_update_rules(
        &meta,
        &empty,
        &ferris_core::value!({ "code": "A", "locked": false }),
    )
    .unwrap();
}

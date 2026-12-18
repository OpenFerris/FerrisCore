//! Tests for the file-based app metadata loader, validator and applier.

use std::path::PathBuf;

use ferris_core::Value;
use ferris_db::{Db, Stmt};
use ferris_document::{DocumentEngine, EngineContext};
use ferris_schema::DoctypeMeta;
use uuid::Uuid;

use super::*;

/// A throw-away app world under the system temporary directory.
struct TempWorld {
    root: PathBuf,
}

impl TempWorld {
    fn new(tag: &str) -> Self {
        let suffix = Uuid::new_v4().simple().to_string();
        let root = std::env::temp_dir().join(format!("ferris-meta-{tag}-{}", &suffix[..8]));
        std::fs::create_dir_all(&root).expect("create the test world");
        Self { root }
    }

    fn app(&self) -> String {
        self.root
            .file_name()
            .expect("the temp directory has a name")
            .to_string_lossy()
            .into_owned()
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the metadata directory");
        }
        std::fs::write(&path, contents).expect("write the metadata file");
    }
}

impl Drop for TempWorld {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn unique(prefix: &str) -> String {
    format!("{prefix} {}", Uuid::new_v4().simple())
}

fn doctype_json(name: &str, extra: &str) -> String {
    format!(
        r#"{{"name": "{name}", "module": "ignored", "fields": [
            {{"fieldname": "title", "fieldtype": "Data"}},
            {{"fieldname": "qty", "fieldtype": "Int"}}
        ]{extra}}}"#
    )
}

/// Register the framework `DocType`s the metadata targets live in.
///
/// `Print Format` belongs to the Print vertical (Framework); the Core test
/// binary has no declaration for it, so the test installs the minimal one.
fn register_framework_doctypes() {
    ferris_schema::doctypes::register_doctypes();
    if ferris_schema::get_doctype("Print Format").is_none() {
        ferris_schema::register_doctype(DoctypeMeta::new("Print Format", "Framework Test"));
    }
}

/// The stored document, read without a caller identity.
async fn read_row(db: &Db, doctype: &str, name: &str) -> Value {
    let meta = crate::effective_meta(db, doctype)
        .await
        .expect("read the effective metadata")
        .expect("the DocType is registered");
    let mut context = EngineContext::new(doctype, "");
    context.meta = Some(&meta);
    let context = context.allow_anonymous(true);
    DocumentEngine::new(db.clone())
        .get(&context, name)
        .await
        .expect("the row exists")
}

async fn row_count(db: &Db, doctype: &str) -> i64 {
    let table = ferris_schema::migration::document_table(doctype).expect("a valid table name");
    db.fetch_scalar::<i64>(&Stmt::raw(format!("SELECT COUNT(*) FROM \"{table}\"")))
        .await
        .expect("count the rows")
        .expect("one row with one value")
}

fn kinds(errors: &[MetadataError]) -> Vec<MetadataErrorKind> {
    errors.iter().map(|error| error.kind).collect()
}

#[tokio::test]
async fn a_complete_tree_loads_and_applies_idempotently() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("complete");
    let widget = unique("Meta Probe Widget");
    let report = unique("Meta Probe Report");
    let print_format = unique("Meta Probe Print");
    let server_script = unique("Meta Probe Script");
    let client_script = unique("Meta Probe Client");

    world.write(
        "doctypes/widget.json",
        &format!("[{}]", doctype_json(&widget, "")),
    );
    world.write(
        "fixtures/widgets.json",
        &format!(
            r#"[{{"doctype": "{widget}", "name": "widget-1", "title": "first", "qty": 1, "owner": "ignored@example", "docstatus": 1}}]"#
        ),
    );
    world.write(
        "fixtures/more.json",
        &format!(
            r#"{{"doctype": "{widget}", "records": [{{"name": "widget-2", "title": "second", "qty": 2}}]}}"#
        ),
    );
    world.write(
        "reports/query.json",
        &format!(
            r#"{{"name": "{report}", "report_name": "{report}", "report_type": "Query Report", "query": "select 1"}}"#
        ),
    );
    world.write(
        "print_formats/format.json",
        &format!(r#"{{"name": "{print_format}"}}"#),
    );
    world.write(
        "server_scripts/hook.json",
        &format!(
            r#"{{"name": "{server_script}", "script_name": "{server_script}", "script_type": "API", "script": "1"}}"#
        ),
    );
    world.write(
        "client_scripts/client.json",
        &format!(
            r#"{{"name": "{client_script}", "dt": "{widget}", "enabled": 1, "script": "console.log(1);"}}"#
        ),
    );
    world.write(
        "hooks.json",
        &format!(
            r#"{{"doc_events": {{"{widget}": {{"validate": ["meta_probe.widget.validate"], "on_submit": ["server_script:{server_script}"]}}}}, "scheduler": {{"daily": ["meta_probe.tasks.cleanup"]}}}}"#
        ),
    );

    let bundle = load(&world.root).expect("the tree loads");
    assert_eq!(bundle.app, world.app());
    assert_eq!(bundle.doctypes.len(), 1);
    assert_eq!(bundle.fixtures.len(), 2, "both fixture forms are accepted");
    assert_eq!(bundle.reports.len(), 1);
    assert_eq!(bundle.print_formats.len(), 1);
    assert_eq!(bundle.server_scripts.len(), 1);
    assert_eq!(bundle.client_scripts.len(), 1);
    assert!(bundle.hooks.is_some());
    validate(&bundle).expect("the bundle is valid");

    let db = ferris_db::memory_db().await.expect("open the database");
    let first = apply(&db, &bundle).await.expect("the bundle applies");
    assert_eq!(first.doctypes.created, 1, "{first:?}");
    assert_eq!(first.fixtures.created, 2, "{first:?}");
    assert_eq!(first.reports.created, 1, "{first:?}");
    assert_eq!(first.print_formats.created, 1, "{first:?}");
    assert_eq!(first.server_scripts.created, 1, "{first:?}");
    assert_eq!(first.client_scripts.created, 1, "{first:?}");
    assert_eq!(row_count(&db, &widget).await, 2);

    let stored = read_row(&db, &widget, "widget-1").await;
    assert_eq!(stored.get("title").and_then(Value::as_str), Some("first"));
    assert_eq!(stored.get("qty").and_then(Value::as_i64), Some(1));
    assert_ne!(
        stored.get("owner").and_then(Value::as_str),
        Some("ignored@example"),
        "the fixture's system fields are ignored"
    );

    let second = apply(&db, &bundle)
        .await
        .expect("a second apply is a no-op");
    assert_eq!(second.doctypes.skipped, 1, "{second:?}");
    assert_eq!(second.fixtures.skipped, 2, "{second:?}");
    assert_eq!(second.reports.skipped, 1, "{second:?}");
    assert_eq!(second.print_formats.skipped, 1, "{second:?}");
    assert_eq!(second.server_scripts.skipped, 1, "{second:?}");
    assert_eq!(second.client_scripts.skipped, 1, "{second:?}");
    assert_eq!(second.fixtures.created, 0);
    assert_eq!(second.fixtures.updated, 0);
    assert_eq!(row_count(&db, &widget).await, 2, "nothing is duplicated");
}

#[tokio::test]
async fn a_duplicate_doctype_names_the_second_file() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("duplicate");
    let widget = unique("Meta Probe Dup");
    let declaration = doctype_json(&widget, "");
    world.write("doctypes/first.json", &declaration);
    world.write("doctypes/second.json", &declaration);

    let bundle = load(&world.root).expect("the tree loads");
    let errors = validate(&bundle).expect_err("the duplicate is rejected");
    let duplicate = errors
        .iter()
        .find(|error| error.kind == MetadataErrorKind::Duplicate)
        .expect("a duplicate error");
    assert_eq!(duplicate.path, world.path("doctypes/second.json"));
    assert!(duplicate.message.contains("first.json"), "{duplicate}");
}

#[tokio::test]
async fn a_reserved_doctype_is_rejected() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("reserved");
    world.write("doctypes/user.json", &doctype_json("User", ""));

    let bundle = load(&world.root).expect("the tree loads");
    let errors = validate(&bundle).expect_err("a framework name is refused");
    assert!(
        errors
            .iter()
            .any(|error| error.kind == MetadataErrorKind::ReservedDoctype),
        "{errors:?}"
    );
}

#[tokio::test]
async fn an_unknown_fixture_doctype_fails_before_anything_is_written() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("unknown-fixture");
    let widget = unique("Meta Probe Fixture Target");
    let missing = unique("Meta Probe Missing");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "fixtures/rows.json",
        &format!(r#"[{{"doctype": "{missing}", "name": "row-1"}}]"#),
    );

    let bundle = load(&world.root).expect("the tree loads");
    let db = ferris_db::memory_db().await.expect("open the database");
    let error = apply(&db, &bundle)
        .await
        .expect_err("an unknown fixture target aborts the apply");

    assert_eq!(error.kind, MetadataErrorKind::UnknownDoctype, "{error}");
    assert_eq!(error.path, world.path("fixtures/rows.json"));
    assert!(
        ferris_schema::get_doctype(&widget).is_none(),
        "validation runs before the doctype is registered"
    );
    assert!(
        !db.table_exists(
            &ferris_schema::migration::document_table(&widget).expect("a valid table")
        )
        .await
        .expect("check the table"),
        "no table is created"
    );
}

#[tokio::test]
async fn invalid_json_reports_the_file() {
    let _lock = crate::test_support::process_lock();

    let world = TempWorld::new("invalid-json");
    world.write("doctypes/broken.json", "{ not json");
    let error = load(&world.root).expect_err("malformed JSON is refused");
    assert_eq!(error.kind, MetadataErrorKind::InvalidJson);
    assert_eq!(error.path, world.path("doctypes/broken.json"));
}

#[tokio::test]
async fn hooks_with_an_unknown_event_or_bad_handler_are_rejected() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("hooks");
    let widget = unique("Meta Probe Hook Target");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "hooks.json",
        &format!(
            r#"{{"doc_events": {{"{widget}": {{"not_an_event": ["meta_probe.widget.validate"], "validate": ["not-a-method"]}}}}, "scheduler": {{"daily": ["server_script:Cleanup"]}}}}"#
        ),
    );

    let bundle = load(&world.root).expect("the tree loads");
    let errors = validate(&bundle).expect_err("the hooks are rejected");
    let found = kinds(&errors);
    assert!(
        found.contains(&MetadataErrorKind::InvalidHook),
        "{errors:?}"
    );
    assert!(
        found.contains(&MetadataErrorKind::InvalidHandler),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("not_an_event")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("not-a-method")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("server_script:Cleanup")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn applying_a_changed_upsert_fixture_updates_the_existing_row() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("fixture-update");
    let widget = unique("Meta Probe Update");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "fixtures/row.json",
        &format!(
            r#"{{"doctype": "{widget}", "mode": "upsert", "records": [{{"name": "row-1", "title": "first", "qty": 1}}]}}"#
        ),
    );

    let mut bundle = load(&world.root).expect("the tree loads");
    assert_eq!(bundle.fixtures[0].mode, FixtureMode::Upsert);
    let db = ferris_db::memory_db().await.expect("open the database");
    apply(&db, &bundle).await.expect("the first apply");
    assert_eq!(row_count(&db, &widget).await, 1);

    bundle.fixtures[0]
        .value
        .set("title".to_string(), Value::from("second"));
    let report = apply(&db, &bundle).await.expect("the second apply");

    assert_eq!(report.fixtures.updated, 1, "{report:?}");
    assert_eq!(report.fixtures.created, 0, "{report:?}");
    assert_eq!(report.fixtures.skipped, 0, "{report:?}");
    let stored = read_row(&db, &widget, "row-1").await;
    assert_eq!(stored.get("title").and_then(Value::as_str), Some("second"));
    assert_eq!(
        row_count(&db, &widget).await,
        1,
        "the row is not duplicated"
    );
}

/// The default is `create`: a re-applied bundle must not overwrite a row the
/// operator edited. This is the regression behind "fixtures pisan datos vivos".
#[tokio::test]
async fn a_create_fixture_never_overwrites_a_live_row() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("fixture-create");
    let widget = unique("Meta Probe Create");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "fixtures/row.json",
        &format!(r#"[{{"doctype": "{widget}", "name": "row-1", "title": "from-file", "qty": 1}}]"#),
    );

    let mut bundle = load(&world.root).expect("the tree loads");
    assert_eq!(
        bundle.fixtures[0].mode,
        FixtureMode::Create,
        "a flat array keeps the safe default"
    );
    let db = ferris_db::memory_db().await.expect("open the database");
    apply(&db, &bundle).await.expect("the first apply");

    bundle.fixtures[0]
        .value
        .set("title".to_string(), Value::from("changed-in-file"));
    let report = apply(&db, &bundle).await.expect("the second apply");

    assert_eq!(report.fixtures.skipped, 1, "{report:?}");
    assert_eq!(report.fixtures.updated, 0, "{report:?}");
    assert_eq!(report.fixtures.created, 0, "{report:?}");
    let stored = read_row(&db, &widget, "row-1").await;
    assert_eq!(
        stored.get("title").and_then(Value::as_str),
        Some("from-file"),
        "create leaves the existing row alone"
    );
}

/// A grouped file that omits `mode` behaves like the array form.
#[tokio::test]
async fn a_grouped_fixture_without_a_mode_defaults_to_create() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("fixture-default");
    let widget = unique("Meta Probe Default");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "fixtures/row.json",
        &format!(
            r#"{{"doctype": "{widget}", "records": [{{"name": "row-1", "title": "first"}}]}}"#
        ),
    );

    let bundle = load(&world.root).expect("the tree loads");
    assert_eq!(bundle.fixtures[0].mode, FixtureMode::Create);
    assert_eq!(bundle.fixtures[0].name, "row-1");
}

#[tokio::test]
async fn an_unknown_fixture_mode_names_the_file() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("fixture-mode");
    let widget = unique("Meta Probe Mode");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "fixtures/row.json",
        &format!(
            r#"{{"doctype": "{widget}", "mode": "replace", "records": [{{"name": "row-1"}}]}}"#
        ),
    );

    let error = load(&world.root).expect_err("an unknown mode is refused");
    assert_eq!(error.path, world.path("fixtures/row.json"));
    assert_eq!(error.kind, MetadataErrorKind::InvalidFormat);
    assert!(error.message.contains("replace"), "{error}");
    assert!(error.message.contains("create"), "{error}");
    assert!(error.message.contains("upsert"), "{error}");
}

/// `load` rejects a root that is not a directory instead of returning an empty
/// bundle that would look like a valid, empty app.
#[tokio::test]
async fn a_missing_root_is_an_error() {
    let missing = std::env::temp_dir().join(format!(
        "ferris-app-metadata-missing-{}",
        Uuid::new_v4().simple()
    ));
    let error = load(&missing).expect_err("a missing root is refused");
    assert_eq!(error.kind, MetadataErrorKind::Io);
    assert_eq!(error.path, missing);
}

/// `actions/*.json` writes managed `DocType Action` rows: the app and the
/// managed flag are injected, `params` lands in the shared child table, and a
/// second pass converges instead of duplicating.
#[tokio::test]
async fn actions_are_managed_rows_with_params_and_reapply_idempotently() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("actions-apply");
    let widget = unique("Meta Probe Action Target");
    let action = unique("Meta Probe Approve");
    let global = unique("Meta Probe Global");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "actions/probe.json",
        &format!(
            r#"[
                {{
                    "name": "{action}",
                    "document_type": "{widget}",
                    "label": "Approve",
                    "action": "meta_probe.review.approve",
                    "context": "Document",
                    "target": "Document",
                    "placement": "Primary",
                    "variant": "Primary",
                    "requires": "doc.status == 'open'",
                    "visible_if": "can_write && doc.status != 'resolved'",
                    "enabled_if": "roles.includes('System Manager')",
                    "params": [
                        {{"param_name": "note", "label": "Note", "value_type": "string", "required": 1}},
                        {{"param_name": "notify", "label": "Notify", "value_type": "bool"}}
                    ]
                }},
                {{
                    "name": "{global}",
                    "label": "Open console",
                    "action_type": "Route",
                    "action": "/desk/console",
                    "context": "Global",
                    "placement": "Primary"
                }}
            ]"#
        ),
    );

    let bundle = load(&world.root).expect("the tree loads");
    assert_eq!(bundle.actions.len(), 2);
    validate(&bundle).expect("a global action needs no document_type");

    let db = ferris_db::memory_db().await.expect("open the database");
    let app = world.app();
    let first = apply(&db, &bundle).await.expect("the actions apply");
    assert_eq!(first.actions.created, 2, "{first:?}");

    let stored = read_row(&db, "DocType Action", &action).await;
    assert_eq!(
        stored.get("app").and_then(Value::as_str),
        Some(app.as_str())
    );
    assert_eq!(stored.get("managed").and_then(Value::as_bool), Some(true));
    assert_eq!(
        stored.get("placement").and_then(Value::as_str),
        Some("Primary")
    );
    let params = stored
        .get("params")
        .and_then(Value::as_array)
        .expect("the params were written");
    assert_eq!(params.len(), 2);
    assert_eq!(
        params[0].get("param_name").and_then(Value::as_str),
        Some("note")
    );
    assert_eq!(action_param_count(&db, &action).await, 2);

    let global = read_row(&db, "DocType Action", &global).await;
    assert_eq!(
        global.get("document_type").and_then(Value::as_str),
        None,
        "a global action has no target DocType"
    );

    let second = apply(&db, &bundle).await.expect("a second apply converges");
    assert_eq!(second.actions.created, 0, "{second:?}");
    assert_eq!(second.actions.updated, 0, "{second:?}");
    assert_eq!(second.actions.skipped, 2, "{second:?}");
    assert_eq!(row_count(&db, "DocType Action").await, 2);
    assert_eq!(
        action_param_count(&db, &action).await,
        2,
        "the params are replaced, not duplicated"
    );
}

/// The file is the source of truth: dropping an action deletes its managed row
/// and its `Widget Param` children, while a site-owned row with the same
/// `DocType` is left alone.
#[tokio::test]
async fn dropping_an_action_deletes_it_but_never_a_site_owned_row() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("actions-reconcile");
    let widget = unique("Meta Probe Reconcile Target");
    let keep = unique("Meta Probe Keep");
    let drop = unique("Meta Probe Drop");
    let site = unique("Meta Probe Site");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "actions/probe.json",
        &format!(
            r#"[
                {{"name": "{keep}", "document_type": "{widget}", "label": "Keep",
                  "action": "meta_probe.review.keep"}},
                {{"name": "{drop}", "document_type": "{widget}", "label": "Drop",
                  "action": "meta_probe.review.drop",
                  "params": [{{"param_name": "reason", "label": "Reason"}}]}}
            ]"#
        ),
    );

    let db = ferris_db::memory_db().await.expect("open the database");
    apply(&db, &load(&world.root).expect("the tree loads"))
        .await
        .expect("the first apply");
    assert_eq!(action_param_count(&db, &drop).await, 1);

    create_site_action(&db, &site, &widget).await;

    // The file no longer declares `drop`.
    world.write(
        "actions/probe.json",
        &format!(
            r#"[{{"name": "{keep}", "document_type": "{widget}", "label": "Keep",
                  "action": "meta_probe.review.keep"}}]"#
        ),
    );
    let report = apply(&db, &load(&world.root).expect("the tree loads"))
        .await
        .expect("the reconciled apply");
    assert_eq!(report.actions.deleted, 1, "{report:?}");
    assert_eq!(report.actions.skipped, 1, "{report:?}");
    assert_eq!(action_param_count(&db, &drop).await, 0);
    assert_eq!(row_count(&db, "DocType Action").await, 2, "keep + site");

    // The site-owned row still answers, and a second pass leaves it alone.
    let persisted = read_row(&db, "DocType Action", &site).await;
    assert_eq!(persisted.get("app").and_then(Value::as_str), Some(""));
    assert_eq!(
        persisted.get("managed").and_then(Value::as_bool),
        Some(false)
    );
    let changed = apply(&db, &load(&world.root).expect("the tree loads"))
        .await
        .expect("a second reconciled apply");
    assert_eq!(changed.actions.deleted, 0, "{changed:?}");
    assert_eq!(row_count(&db, "DocType Action").await, 2);
}

/// An invalid enum, a duplicated name and a malformed rule each fail with the
/// file that carries them, before anything is written.
#[tokio::test]
async fn invalid_action_fields_name_their_file() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("actions-invalid");
    let widget = unique("Meta Probe Invalid Target");
    let duplicated = unique("Meta Probe Duplicated");
    world.write("doctypes/widget.json", &doctype_json(&widget, ""));
    world.write(
        "actions/bad.json",
        &format!(
            r#"[
                {{"name": "bad-enum", "document_type": "{widget}", "label": "Bad",
                  "action": "meta_probe.review.bad", "action_type": "URL"}},
                {{"name": "bad-context", "document_type": "{widget}", "label": "Bad",
                  "action": "meta_probe.review.bad", "context": "Everywhere"}},
                {{"name": "bad-rule", "document_type": "{widget}", "label": "Bad",
                  "action": "meta_probe.review.bad", "requires": "doc.status =="}},
                {{"name": "missing-doctype", "label": "Bad",
                  "action": "meta_probe.review.bad"}},
                {{"name": "{duplicated}", "document_type": "{widget}", "label": "One",
                  "action": "meta_probe.review.one"}},
                {{"name": "{duplicated}", "document_type": "{widget}", "label": "Two",
                  "action": "meta_probe.review.two",
                  "params": [{{"param_name": "x"}}, {{"param_name": "x"}}]}}
            ]"#
        ),
    );

    let bundle = load(&world.root).expect("the tree loads");
    let errors = validate(&bundle).expect_err("the rows are refused");
    let bad = world.path("actions/bad.json");
    assert!(
        errors
            .iter()
            .any(|error| error.kind == MetadataErrorKind::InvalidFormat
                && error.path == bad
                && error.message.contains("URL")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.kind == MetadataErrorKind::InvalidFormat
                && error.path == bad
                && error.message.contains("Everywhere")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.kind == MetadataErrorKind::InvalidFormat
                && error.path == bad
                && error.message.contains("requires")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.kind == MetadataErrorKind::MissingField
                && error.path == bad
                && error.message.contains("document_type")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.kind == MetadataErrorKind::Duplicate
                && error.path == bad
                && error.message.contains(&duplicated)),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.kind == MetadataErrorKind::Duplicate
                && error.path == bad
                && error.message.contains("`x`")),
        "{errors:?}"
    );

    let db = ferris_db::memory_db().await.expect("open the database");
    let error = apply(&db, &bundle).await.expect_err("nothing is written");
    assert_eq!(error.path, bad);
}

/// The number of `Widget Param` child rows an action owns.
async fn action_param_count(db: &Db, action: &str) -> i64 {
    let table =
        ferris_schema::migration::document_table("Widget Param").expect("a valid child table");
    db.fetch_scalar::<i64>(&Stmt::new(
        format!(r#"SELECT COUNT(*) FROM "{table}" WHERE parent = ? AND parenttype = ?"#),
        vec![Value::from(action), Value::from("DocType Action")],
    ))
    .await
    .expect("count the child rows")
    .expect("one row with one value")
}

/// Insert an operator-owned (`app = ""`, `managed = false`) action row.
async fn create_site_action(db: &Db, name: &str, doctype: &str) {
    let meta = crate::effective_meta(db, "DocType Action")
        .await
        .expect("read the effective metadata")
        .expect("the DocType is registered");
    let mut user = ferris_core::User::system_user("site@local".to_string(), "Site".to_string());
    user.roles = vec![ferris_core::permissions::SYSTEM_MANAGER_ROLE.to_string()];
    let mut context = EngineContext::new("DocType Action", "");
    context.meta = Some(&meta);
    context.user = Some(user);
    context.allow_explicit_name = true;
    DocumentEngine::new(db.clone())
        .create(
            &context,
            ferris_core::value!({
                "name": name,
                "document_type": doctype,
                "label": "Site action",
                "action_type": "Route",
                "action": "/desk/site",
                "app": "",
                "managed": false
            }),
        )
        .await
        .expect("the site action is inserted");
}

#[tokio::test]
async fn a_workflow_fixture_registers_after_apply() {
    let _lock = crate::test_support::process_lock();
    register_framework_doctypes();

    let world = TempWorld::new("workflow-fixture");
    let doctype = unique("Workflow Probe");
    world.write("doctypes/probe.json", &doctype_json(&doctype, ""));
    world.write(
        "fixtures/workflows.json",
        &format!(
            r#"{{
                "doctype": "Workflow",
                "records": [
                    {{
                        "name": "Probe Flow",
                        "doctype": "{doctype}",
                        "initial_state": "Draft",
                        "is_active": 1,
                        "states": [
                            {{ "state": "Draft", "doc_status": "draft",
                               "capabilities": ["write", "submit"] }},
                            {{ "state": "Approved", "doc_status": "submitted" }}
                        ],
                        "transitions": [
                            {{ "action": "Approve", "from_state": "Draft", "to_state": "Approved" }}
                        ]
                    }}
                ]
            }}"#
        ),
    );

    let db = ferris_db::memory_db().await.expect("open the database");
    let bundle = load(&world.root).expect("the workflow fixture tree loads");
    validate(&bundle).expect("the bundle is valid");
    apply(&db, &bundle)
        .await
        .expect("the workflow fixture applies");

    let registered = ferris_document::global_workflow_engine()
        .get(&doctype)
        .expect("the workflow is registered after apply");
    assert_eq!(registered.name, "Probe Flow");

    let meta = crate::doc_meta::effective_dyn_meta(&db, &doctype)
        .await
        .expect("the metadata reads")
        .expect("the doctype is registered");
    assert_eq!(
        meta.workflow_spec
            .expect("the Desk receives the workflow")
            .name,
        "Probe Flow"
    );
}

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

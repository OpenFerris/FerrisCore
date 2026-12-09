//! Versioning policy: `track_changes` and no-op updates.
//!
//! A DocType opts out of history with `track_changes = false`, and an `Update`
//! that moves nothing but the volatile stamps must not append a row.

use super::*;

fn meta(name: &str, track_changes: Option<bool>) -> DoctypeMeta {
    DoctypeMeta {
        name: name.to_string(),
        fields: vec![field_meta("title", "Data", 0)],
        track_changes,
        ..Default::default()
    }
}

#[tokio::test]
async fn track_changes_false_writes_no_version_on_create_or_update() {
    let m = meta("TC Off Doc", Some(false));
    ferris_schema::register_doctype(m.clone());
    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    let engine = DocumentEngine::new(db.clone());
    let ctx = EngineContext::new(m.name.clone(), "")
        .allow_anonymous(true)
        .with_meta(&m);

    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "first" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    let n = db
        .fetch_one(&Stmt::new(
            format!(
                "SELECT COUNT(*) AS n FROM {} WHERE doctype = ?",
                crate::versioning::TAB_VERSION
            ),
            vec![Value::from(m.name.clone())],
        ))
        .await
        .unwrap()
        .count("n");
    assert_eq!(n, 0, "track_changes=false must not record a create version");

    engine
        .update(&ctx, &name, ferris_core::value!({ "title": "second" }))
        .await
        .unwrap();
    let n2 = db
        .fetch_one(&Stmt::new(
            format!(
                "SELECT COUNT(*) AS n FROM {} WHERE doctype = ?",
                crate::versioning::TAB_VERSION
            ),
            vec![Value::from(m.name.clone())],
        ))
        .await
        .unwrap()
        .count("n");
    assert_eq!(
        n2, 0,
        "track_changes=false must not record an update version"
    );
}

#[tokio::test]
async fn track_changes_absent_writes_a_create_version() {
    let m = meta("TC Default Doc", None);
    ferris_schema::register_doctype(m.clone());
    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    let engine = DocumentEngine::new(db.clone());
    let ctx = EngineContext::new(m.name.clone(), "")
        .allow_anonymous(true)
        .with_meta(&m);

    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "first" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    use crate::versioning::{ChangeType, VersionManager};
    let manager = VersionManager::with_db(db);
    let versions = manager.get_versions(&m.name, &name).await.unwrap();
    assert_eq!(versions.len(), 1, "absent track_changes defaults to true");
    assert_eq!(versions[0].change_type, ChangeType::Create);
}

#[tokio::test]
async fn a_noop_update_does_not_add_a_version() {
    let m = meta("TC Noop Doc", None);
    ferris_schema::register_doctype(m.clone());
    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    let engine = DocumentEngine::new(db.clone());
    let ctx = EngineContext::new(m.name.clone(), "")
        .allow_anonymous(true)
        .with_meta(&m);

    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "first" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    // An update that changes no business field (only modified/modified_by
    // get restamped) must not append a version.
    engine
        .update(
            &ctx,
            &name,
            ferris_core::Value::Object(ferris_core::Map::new()),
        )
        .await
        .unwrap();

    use crate::versioning::VersionManager;
    let manager = VersionManager::with_db(db.clone());
    let versions = manager.get_versions(&m.name, &name).await.unwrap();
    assert_eq!(
        versions.len(),
        1,
        "a no-op update must not append a version row"
    );

    // A business-field change does append one.
    engine
        .update(&ctx, &name, ferris_core::value!({ "title": "second" }))
        .await
        .unwrap();
    let versions = manager.get_versions(&m.name, &name).await.unwrap();
    assert_eq!(versions.len(), 2, "a real change appends a version row");
}

#[tokio::test]
async fn a_submittable_doctype_is_audited_even_with_track_changes_false() {
    let m = DoctypeMeta {
        name: "TC Submittable Doc".to_string(),
        fields: vec![field_meta("title", "Data", 0)],
        is_submittable: true,
        track_changes: Some(false),
        ..Default::default()
    };
    ferris_schema::register_doctype(m.clone());
    let db = ferris_db::memory_db().await.unwrap();
    crate::naming::NamingSeriesStore::ensure_table(&db)
        .await
        .unwrap();
    let engine = DocumentEngine::new(db.clone());
    let ctx = EngineContext::new(m.name.clone(), "")
        .allow_anonymous(true)
        .with_meta(&m);

    let created = engine
        .create(&ctx, ferris_core::value!({ "title": "first" }))
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    use crate::versioning::VersionManager;
    let manager = VersionManager::with_db(db);
    let versions = manager.get_versions(&m.name, &name).await.unwrap();
    assert_eq!(
        versions.len(),
        1,
        "a submittable DocType keeps its history even with track_changes=false"
    );
}

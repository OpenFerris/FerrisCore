use super::*;

const MASK: &str = ferris_core::password::PASSWORD_MASK;

/// A DocType with one computed field
/// (<https://docs.frappe.io/framework/user/en/basics/virtual_docfield>).
fn virtual_meta() -> DoctypeMeta {
    DoctypeMeta {
        name: "PersonV".to_string(),
        fields: vec![
            field("first", "Data", 0),
            field("last", "Data", 0),
            ferris_schema::FieldMeta {
                fieldname: "full_name".to_string(),
                fieldtype: "Data".to_string(),
                r#virtual: true,
                ..Default::default()
            },
            ferris_schema::FieldMeta {
                fieldname: "virtual_lines".to_string(),
                fieldtype: "Table".to_string(),
                r#virtual: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

/// A virtual child table is the same provider contract: an array of rows.
fn virtual_lines(_document: &Value) -> ferris_core::Result<Value> {
    Ok(Value::Array(vec![ferris_core::value!({
        "label": "computed",
        "amount": 2
    })]))
}

fn full_name(document: &Value) -> ferris_core::Result<Value> {
    let first = document
        .get("first")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let last = document
        .get("last")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(Value::from(format!("{first} {last}").trim().to_string()))
}

/// A Virtual DocField is computed on read and refused on write: persisting it
/// would be silently overwritten by the next read, which is exactly the
/// "silent success" the engine must not allow.
#[tokio::test]
async fn a_virtual_field_is_computed_on_read_and_read_only_on_write() {
    crate::register_virtual_field("PersonV", "full_name", full_name);
    crate::register_virtual_field("PersonV", "virtual_lines", virtual_lines);
    let engine = engine().await;
    let meta = virtual_meta();
    let ctx = EngineContext::new("PersonV", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let error = engine
        .create(
            &ctx,
            ferris_core::value!({ "first": "Ada", "last": "Lovelace", "full_name": "nope" }),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Document(DocumentError::VirtualFieldReadOnly { ref field, .. }) if field == "full_name"
    ));

    let created = engine
        .create(
            &ctx,
            ferris_core::value!({ "first": "Ada", "last": "Lovelace" }),
        )
        .await
        .unwrap();
    let name = created
        .get("name")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    let read = engine.get(&ctx, &name).await.unwrap();
    assert_eq!(
        read.get("full_name").and_then(Value::as_str),
        Some("Ada Lovelace")
    );
    // The write response is a document read like any other, so it carries the
    // computed value too (Frappe's `get_valid_dict` does the same); what must
    // never happen is *persisting* it.
    assert_eq!(
        created.get("full_name").and_then(Value::as_str),
        Some("Ada Lovelace")
    );
    // A virtual child table is an array computed at read time, with no stored
    // child rows.
    let lines = read
        .get("virtual_lines")
        .and_then(Value::as_array)
        .expect("the virtual child table is computed on read");
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0].get("label").and_then(Value::as_str),
        Some("computed")
    );
}

/// A context-aware provider records which `(doctype, field)` it answered, which
/// is the seam a WASM host uses to route a declaration to one guest instance.
#[derive(Default)]
struct ContextProbe {
    seen: std::sync::Mutex<Option<(String, String)>>,
}

impl crate::VirtualFieldContextProvider for ContextProbe {
    fn compute(
        &self,
        ctx: &EngineContext<'_>,
        field: &str,
        _document: &Value,
    ) -> ferris_core::Result<Value> {
        *self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((ctx.doctype.clone(), field.to_string()));
        Ok(Value::from(format!("{}.{field}", ctx.doctype)))
    }
}

fn context_meta(doctype: &str, fieldname: &str) -> DoctypeMeta {
    DoctypeMeta {
        name: doctype.to_string(),
        fields: vec![
            field("first", "Data", 0),
            ferris_schema::FieldMeta {
                fieldname: fieldname.to_string(),
                fieldtype: "Data".to_string(),
                r#virtual: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

/// The context-aware registry receives the `DocType`, the field name and the
/// reading context, and the original `fn` form keeps working through the same
/// registry.
#[tokio::test]
async fn a_context_provider_receives_the_doctype_and_field() {
    let probe = std::sync::Arc::new(ContextProbe::default());
    crate::register_virtual_field_with_context("PersonCtx", "ctx_value", probe.clone());
    let engine = engine().await;
    let meta = context_meta("PersonCtx", "ctx_value");
    let ctx = EngineContext::new("PersonCtx", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let created = engine
        .create(&ctx, ferris_core::value!({ "first": "Ada" }))
        .await
        .expect("create");
    assert_eq!(
        created.get("ctx_value").and_then(Value::as_str),
        Some("PersonCtx.ctx_value")
    );
    assert_eq!(
        probe
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
        Some(("PersonCtx".to_string(), "ctx_value".to_string())),
        "the provider is bound to the declared pair"
    );
}

/// A declared virtual field with no registered provider is a typed error, not
/// an empty value.
#[tokio::test]
async fn a_virtual_field_without_a_provider_is_typed() {
    let engine = engine().await;
    let meta = context_meta("PersonCtxMissing", "nobody");
    let ctx = EngineContext::new("PersonCtxMissing", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let error = engine
        .create(&ctx, ferris_core::value!({ "first": "Ada" }))
        .await
        .expect_err("the field has no provider");
    assert!(
        matches!(
            error,
            Error::Document(DocumentError::VirtualFieldProviderMissing { ref doctype, ref field })
                if doctype == "PersonCtxMissing" && field == "nobody"
        ),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn field_permissions_hide_admin_fields_and_mask_passwords() {
    install_test_hasher();
    let engine = engine().await;
    let meta = vault_meta();
    let ctx = EngineContext::new("Vault", "VAULT-.#####")
        .with_meta(&meta)
        .allow_anonymous(true);

    let created = engine
        .create(
            &ctx,
            ferris_core::value!({
                "title": "t",
                "admin_note": "secret",
                "password": "hunter2"
            }),
        )
        .await
        .unwrap();

    // The caller could not write the level-1 field, so it was dropped...
    assert!(
        created.get("admin_note").is_none(),
        "a level-1 field must not be writable by a caller with no field rule"
    );
    // ...and the password never leaves the engine in clear.
    assert_eq!(created.get("password").and_then(|v| v.as_str()), Some(MASK));

    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    // The stored blob holds only the hash, and never received the admin note.
    let (stored, _owner) = engine.read_row(&ctx, &name).await.unwrap();
    assert!(stored.get("admin_note").is_none());
    assert_eq!(
        stored.get("password").and_then(|v| v.as_str()),
        Some("hashed:hunter2")
    );

    // A plain read redacts the same way.
    let fetched = engine.get(&ctx, &name).await.unwrap();
    assert!(fetched.get("admin_note").is_none());
    assert_eq!(fetched.get("password").and_then(|v| v.as_str()), Some(MASK));
}

#[tokio::test]
async fn system_manager_sees_admin_fields_but_never_the_password_hash() {
    install_test_hasher();
    let engine = engine().await;
    let meta = vault_meta();
    let admin = sysadmin();
    let ctx = EngineContext::new("Vault", "VAULT-.#####")
        .with_meta(&meta)
        .with_user(&admin);

    let created = engine
        .create(
            &ctx,
            ferris_core::value!({
                "title": "t",
                "admin_note": "n",
                "password": "hunter2"
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        created.get("admin_note").and_then(|v| v.as_str()),
        Some("n")
    );
    // A role must not turn into a hash oracle: the API read path masks the
    // field for System Manager too.
    assert_eq!(created.get("password").and_then(|v| v.as_str()), Some(MASK));

    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    let (stored, _) = engine.read_row(&ctx, &name).await.unwrap();
    assert_eq!(
        stored.get("password").and_then(|v| v.as_str()),
        Some("hashed:hunter2")
    );

    let fetched = engine.get(&ctx, &name).await.unwrap();
    assert_eq!(
        fetched.get("admin_note").and_then(|v| v.as_str()),
        Some("n")
    );
    assert_eq!(fetched.get("password").and_then(|v| v.as_str()), Some(MASK));

    // Only the authentication store, which opts in explicitly, may read the
    // stored hash through the engine.
    let trusted = EngineContext::new("Vault", "VAULT-.#####")
        .with_meta(&meta)
        .with_user(&admin)
        .reveal_password_hash();
    let raw = engine.get(&trusted, &name).await.unwrap();
    assert_eq!(
        raw.get("password").and_then(|v| v.as_str()),
        Some("hashed:hunter2")
    );
}

#[tokio::test]
async fn update_cannot_move_a_field_beyond_the_callers_level() {
    install_test_hasher();
    let engine = engine().await;
    let meta = vault_meta();
    let admin = sysadmin();
    let admin_ctx = EngineContext::new("Vault", "VAULT-.#####")
        .with_meta(&meta)
        .with_user(&admin);

    let created = engine
        .create(
            &admin_ctx,
            ferris_core::value!({ "title": "t", "admin_note": "n1" }),
        )
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    // An anonymous writer may edit the level-0 field but not the level-1 one.
    let open = EngineContext::new("Vault", "VAULT-.#####")
        .with_meta(&meta)
        .allow_anonymous(true);
    let updated = engine
        .update(
            &open,
            &name,
            ferris_core::value!({ "title": "t2", "admin_note": "n2" }),
        )
        .await
        .unwrap();
    assert_eq!(updated.get("title").and_then(|v| v.as_str()), Some("t2"));
    assert!(updated.get("admin_note").is_none());

    // The stored admin note is untouched.
    let (stored, _owner) = engine.read_row(&open, &name).await.unwrap();
    assert_eq!(
        stored.get("admin_note").and_then(|v| v.as_str()),
        Some("n1")
    );
}

/// A `Password` write that echoes the read mask means "unchanged": the stored
/// hash survives rather than being replaced by the mask.
#[tokio::test]
async fn a_password_mask_on_write_keeps_the_stored_hash() {
    install_test_hasher();
    let engine = engine().await;
    let meta = vault_meta();
    let admin = sysadmin();
    let ctx = EngineContext::new("Vault", "VAULT-.#####")
        .with_meta(&meta)
        .with_user(&admin);

    let created = engine
        .create(
            &ctx,
            ferris_core::value!({ "title": "t", "password": "hunter2" }),
        )
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    // Echo back the mask the read handed out.
    engine
        .update(&ctx, &name, ferris_core::value!({ "password": MASK }))
        .await
        .unwrap();

    let (stored, _owner) = engine.read_row(&ctx, &name).await.unwrap();
    assert_eq!(
        stored.get("password").and_then(|v| v.as_str()),
        Some("hashed:hunter2"),
        "a masked password must not overwrite the stored hash"
    );
}

// ---------------------------------------------------------------------------
// Recoverable `Secret` fields (H3)
//
// A `Secret` is the *recoverable* counterpart of `Password`: encrypted at rest
// so a connector can use it, masked on every ordinary read, and decrypted only
// by `read_secret` on a context that opted in. The fail-closed branch with no
// keyring installed is covered deterministically in
// `ferris_core::secret::tests` (`encrypt_with(None, …)`); the keyring here is
// process-wide and cannot be reset, so these tests assert the observable
// contract instead.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_secret_round_trips_only_through_the_revealed_reader() {
    install_test_hasher();
    install_test_keyring();
    let engine = engine().await;
    let meta = secret_meta();
    let ctx = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let created = engine
        .create(
            &ctx,
            ferris_core::value!({
                "title": "t",
                "password": "hunter2",
                "client_secret": "s3cret"
            }),
        )
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    // The write response is a read: the secret is masked, never echoed.
    assert_eq!(
        created.get("client_secret").and_then(Value::as_str),
        Some(MASK)
    );

    // Stored: an envelope, and the plaintext is not in it.
    let (stored, _owner) = engine.read_row(&ctx, &name).await.unwrap();
    let envelope = stored
        .get("client_secret")
        .and_then(Value::as_str)
        .expect("stored envelope");
    assert!(envelope.starts_with("ferris:v1:"), "{envelope}");
    assert!(!envelope.contains("s3cret"), "{envelope}");

    // An ordinary read masks it, including for a System Manager.
    let admin = sysadmin();
    let admin_ctx = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .with_user(&admin);
    let fetched = engine.get(&admin_ctx, &name).await.unwrap();
    assert_eq!(
        fetched.get("client_secret").and_then(Value::as_str),
        Some(MASK)
    );

    // Without the explicit opt-in the plaintext is not reachable at all.
    let error = engine
        .read_secret(&admin_ctx, &name, "client_secret")
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Secret(SecretError::RevealNotPermitted)),
        "{error:?}"
    );

    // With it, the caller gets a SecretValue — and the *document* still masks.
    let trusted = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .with_user(&admin)
        .reveal_secrets();
    let secret = engine
        .read_secret(&trusted, &name, "client_secret")
        .await
        .expect("decrypts")
        .expect("the field is set");
    assert_eq!(secret.expose(), "s3cret");
    assert!(!format!("{secret:?}").contains("s3cret"));
    let revealed_document = engine.get(&trusted, &name).await.unwrap();
    assert_eq!(
        revealed_document
            .get("client_secret")
            .and_then(Value::as_str),
        Some(MASK),
        "reveal_secrets unlocks read_secret, never the document"
    );

    // `Password` keeps its own contract: still hashed, still masked.
    assert_eq!(
        stored.get("password").and_then(Value::as_str),
        Some("hashed:hunter2")
    );
}

#[tokio::test]
async fn a_secret_mask_on_write_keeps_the_stored_value() {
    install_test_hasher();
    install_test_keyring();
    let engine = engine().await;
    let meta = secret_meta();
    let ctx = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let created = engine
        .create(
            &ctx,
            ferris_core::value!({ "title": "t", "client_secret": "s3cret" }),
        )
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();
    let (before, _) = engine.read_row(&ctx, &name).await.unwrap();
    let envelope_before = before
        .get("client_secret")
        .and_then(Value::as_str)
        .expect("envelope")
        .to_string();

    engine
        .update(
            &ctx,
            &name,
            ferris_core::value!({ "title": "t2", "client_secret": MASK }),
        )
        .await
        .unwrap();
    let (after, _) = engine.read_row(&ctx, &name).await.unwrap();
    assert_eq!(
        after.get("client_secret").and_then(Value::as_str),
        Some(envelope_before.as_str()),
        "a masked secret must not overwrite the stored value"
    );

    engine
        .update(
            &ctx,
            &name,
            ferris_core::value!({ "client_secret": "rotated" }),
        )
        .await
        .unwrap();
    let (rotated, _) = engine.read_row(&ctx, &name).await.unwrap();
    assert_ne!(
        rotated.get("client_secret").and_then(Value::as_str),
        Some(envelope_before.as_str())
    );
    let trusted = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .allow_anonymous(true)
        .reveal_secrets();
    assert_eq!(
        engine
            .read_secret(&trusted, &name, "client_secret")
            .await
            .expect("decrypts")
            .expect("set")
            .expose(),
        "rotated"
    );
}

#[tokio::test]
async fn a_hashed_legacy_value_is_reported_not_returned() {
    install_test_hasher();
    install_test_keyring();
    let engine = engine().await;

    let meta = secret_meta();
    // The column exists (the DocType declares the field), but the value is a
    // legacy Argon2 hash from a row written before the field was a `Secret`.
    // Insert it around the engine so no hook encrypts it.
    engine
        .ensure_table_with("VaultS", Some(&meta))
        .await
        .unwrap();
    engine
        .db()
        .execute(&Stmt::new(
            "INSERT INTO tabVaultS \
             (name, owner, docstatus, creation, modified, title, client_secret) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                Value::from("VAULTS-LEGACY"),
                Value::Null,
                Value::from(0_i64),
                Value::from(1_i64),
                Value::from(1_i64),
                Value::from("legacy"),
                Value::from("$argon2id$v=19$m=65536,t=3,p=4$c2FsdA$aGFzaA"),
            ],
        ))
        .await
        .unwrap();
    let name = "VAULTS-LEGACY".to_string();

    let reader = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .allow_anonymous(true);
    // A normal read still masks: no hash leaks, no error either.
    let fetched = engine.get(&reader, &name).await.unwrap();
    assert_eq!(
        fetched.get("client_secret").and_then(Value::as_str),
        Some(MASK)
    );

    // A reveal is where the failure is actionable.
    let trusted = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .allow_anonymous(true)
        .reveal_secrets();
    let error = engine
        .read_secret(&trusted, &name, "client_secret")
        .await
        .unwrap_err();
    match error {
        Error::Secret(SecretError::NotRecoverable { doctype, field }) => {
            assert_eq!(doctype, "VaultS");
            assert_eq!(field, "client_secret");
        }
        other => panic!("expected NotRecoverable, got {other:?}"),
    }
}

#[tokio::test]
async fn writing_an_envelope_is_rejected() {
    install_test_hasher();
    install_test_keyring();
    let engine = engine().await;
    let meta = secret_meta();
    let ctx = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .allow_anonymous(true);

    let error = engine
        .create(
            &ctx,
            ferris_core::value!({
                "title": "t",
                "client_secret": "ferris:v1:00000000:AAAA"
            }),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Validation(ValidationError::Invalid(ref msg)) if msg.contains("envelope")),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_secret_at_a_higher_permlevel_is_not_revealed_to_an_unprivileged_caller() {
    install_test_hasher();
    install_test_keyring();
    let engine = engine().await;
    let meta = secret_meta();
    let admin = sysadmin();
    let admin_ctx = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .with_user(&admin);
    let created = engine
        .create(
            &admin_ctx,
            ferris_core::value!({ "title": "t", "admin_secret": "top" }),
        )
        .await
        .unwrap();
    let name = created.get("name").unwrap().as_str().unwrap().to_string();

    // A plain user cannot read the document's level-1 field, and the revealed
    // reader refuses it for the same reason — being allowed to decrypt is not a
    // substitute for the permlevel check.
    let alice = EngineContext::new("VaultS", "")
        .with_meta(&meta)
        .with_user(&plain_user())
        .reveal_secrets();
    let error = engine
        .read_secret(&alice, &name, "admin_secret")
        .await
        .unwrap_err();
    assert!(denied(&error), "{error:?}");

    // The admin can.
    let value = engine
        .read_secret(
            &EngineContext::new("VaultS", "")
                .with_meta(&meta)
                .with_user(&admin)
                .reveal_secrets(),
            &name,
            "admin_secret",
        )
        .await
        .expect("admin decrypts")
        .expect("set");
    assert_eq!(value.expose(), "top");
}

/// Data Masking: a `mask` field is projected masked unless the caller's role
/// carries the `mask` right at the field's `permlevel`. The projection is the
/// same one `Password`/`Secret` use, and the stored value is untouched.
#[test]
fn a_masked_field_is_projected_masked_without_the_mask_right() {
    let mut viewer = plain_user();
    viewer.roles = vec![ferris_core::permissions::ALL_USER_ROLE.to_string()];

    let mut meta = DoctypeMeta {
        name: "Masked".to_string(),
        fields: vec![field("title", "Data", 0), masked_field("phone", "Phone", 0)],
        permissions: vec![ferris_core::PermissionRule {
            role: ferris_core::permissions::ALL_USER_ROLE.to_string(),
            read: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let ctx = EngineContext::new("Masked", "MASKED-.#####")
        .with_meta(&meta)
        .with_user(&viewer);
    let doc = ferris_core::value!({
        "name": "MASKED-1",
        "title": "t",
        "phone": "555-0100"
    });

    let redacted = crate::engine::support::redact_read(&ctx, doc.clone());
    assert_eq!(
        redacted.get("phone").and_then(Value::as_str),
        Some("********"),
        "a viewer without the mask right sees the placeholder"
    );
    assert_eq!(
        doc.get("phone").and_then(Value::as_str),
        Some("555-0100"),
        "masking is a read projection, never a mutation of the source"
    );

    // Granting `mask` on the same level reveals the real value.
    meta.permissions[0]
        .custom_permissions
        .push("mask".to_string());
    let granted_ctx = EngineContext::new("Masked", "MASKED-.#####")
        .with_meta(&meta)
        .with_user(&viewer);
    let read = crate::engine::support::redact_read(&granted_ctx, doc);
    assert_eq!(read.get("phone").and_then(Value::as_str), Some("555-0100"));
}

fn masked_field(fieldname: &str, fieldtype: &str, permlevel: u8) -> ferris_schema::FieldMeta {
    ferris_schema::FieldMeta {
        fieldname: fieldname.to_string(),
        fieldtype: fieldtype.to_string(),
        permlevel,
        mask: true,
        ..Default::default()
    }
}

/// A provider that records how many times the engine called it and how many
/// documents each call carried. `compute` is a bug: the engine must use the
/// batch hook for a list.
#[derive(Default)]
struct BatchProbe {
    calls: std::sync::Mutex<Vec<(String, usize)>>,
}

impl crate::VirtualFieldContextProvider for BatchProbe {
    fn compute(
        &self,
        _ctx: &EngineContext<'_>,
        field: &str,
        _document: &Value,
    ) -> ferris_core::Result<Value> {
        panic!("the engine must batch `{field}` instead of calling compute per row")
    }

    fn compute_many(
        &self,
        _ctx: &EngineContext<'_>,
        field: &str,
        documents: &[Value],
    ) -> ferris_core::Result<Vec<Value>> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((field.to_string(), documents.len()));
        Ok(documents
            .iter()
            .map(|document| {
                Value::from(format!(
                    "{field}:{}",
                    document
                        .get("first")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                ))
            })
            .collect())
    }

    fn cacheable(&self) -> bool {
        true
    }
}

fn batch_meta(doctype: &str, virtuals: &[&str]) -> DoctypeMeta {
    let mut fields = vec![field("first", "Data", 0), field("last", "Data", 0)];
    fields.extend(virtuals.iter().map(|name| ferris_schema::FieldMeta {
        fieldname: (*name).to_string(),
        fieldtype: "Data".to_string(),
        r#virtual: true,
        ..Default::default()
    }));
    DoctypeMeta {
        name: doctype.to_string(),
        fields,
        ..Default::default()
    }
}

/// The same stored columns without the virtual declarations, so the fixture can
/// create rows before the provider is registered (the create response reads the
/// document and would otherwise demand one).
fn stored_meta(doctype: &str) -> DoctypeMeta {
    DoctypeMeta {
        name: doctype.to_string(),
        fields: vec![field("first", "Data", 0), field("last", "Data", 0)],
        ..Default::default()
    }
}

fn projected(fields: &[&str]) -> crate::ListQuery {
    crate::ListQuery {
        fields: Some(fields.iter().map(|name| (*name).to_string()).collect()),
        ..Default::default()
    }
}

/// Point 1: a list that does not project a virtual field never computes it.
#[tokio::test]
async fn a_list_skips_virtual_fields_it_did_not_project() {
    let engine = engine().await;
    let meta = batch_meta("PersonProjection", &["computed"]);
    let ctx = EngineContext::new("PersonProjection", "")
        .with_meta(&meta)
        .allow_anonymous(true);
    let stored = stored_meta("PersonProjection");
    let create_ctx = EngineContext::new("PersonProjection", "")
        .with_meta(&stored)
        .allow_anonymous(true);
    for first in ["Ada", "Grace", "Alan"] {
        engine
            .create(
                &create_ctx,
                ferris_core::value!({ "first": first, "last": "L" }),
            )
            .await
            .expect("create");
    }
    let probe = std::sync::Arc::new(BatchProbe::default());
    crate::register_virtual_field_with_context("PersonProjection", "computed", probe.clone());

    let (documents, total) = engine
        .list(&ctx, &projected(&["first"]))
        .await
        .expect("list without the virtual");
    assert_eq!(total, 3);
    assert!(documents.iter().all(|doc| doc.get("computed").is_none()));
    assert!(
        probe
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "a projection without the virtual must not call the provider"
    );

    let (documents, _) = engine
        .list(&ctx, &projected(&["computed"]))
        .await
        .expect("list with the virtual");
    assert!(documents.iter().all(|doc| doc.get("computed").is_some()));
}

/// Point 2: one page with two virtual fields makes one call per field, not one
/// per row and field.
#[tokio::test]
async fn a_page_batches_each_virtual_field_once() {
    let engine = engine().await;
    let meta = batch_meta("PersonBatchPage", &["left", "right"]);
    let ctx = EngineContext::new("PersonBatchPage", "")
        .with_meta(&meta)
        .allow_anonymous(true);
    let stored = stored_meta("PersonBatchPage");
    let create_ctx = EngineContext::new("PersonBatchPage", "")
        .with_meta(&stored)
        .allow_anonymous(true);
    for first in ["Ada", "Grace", "Alan"] {
        engine
            .create(
                &create_ctx,
                ferris_core::value!({ "first": first, "last": "L" }),
            )
            .await
            .expect("create");
    }
    let left = std::sync::Arc::new(BatchProbe::default());
    let right = std::sync::Arc::new(BatchProbe::default());
    crate::register_virtual_field_with_context("PersonBatchPage", "left", left.clone());
    crate::register_virtual_field_with_context("PersonBatchPage", "right", right.clone());

    let (documents, _) = engine
        .list(&ctx, &projected(&["left", "right"]))
        .await
        .expect("list");
    assert_eq!(documents.len(), 3);
    let left_calls = left
        .calls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let right_calls = right
        .calls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        left_calls,
        vec![("left".to_string(), 3)],
        "the left field is computed once for the page"
    );
    assert_eq!(
        right_calls,
        vec![("right".to_string(), 3)],
        "the right field is computed once for the page"
    );
}

/// Point 4: two reads of the same row in one request reuse a cacheable value.
#[tokio::test]
async fn a_cacheable_provider_is_memoized_within_one_request() {
    let engine = engine().await;
    let meta = batch_meta("PersonMemo", &["computed"]);
    let ctx = EngineContext::new("PersonMemo", "")
        .with_meta(&meta)
        .allow_anonymous(true);
    let stored = stored_meta("PersonMemo");
    let create_ctx = EngineContext::new("PersonMemo", "")
        .with_meta(&stored)
        .allow_anonymous(true);
    let created = engine
        .create(
            &create_ctx,
            ferris_core::value!({ "first": "Ada", "last": "L" }),
        )
        .await
        .expect("create");
    let name = created
        .get("name")
        .and_then(Value::as_str)
        .expect("name")
        .to_string();
    let probe = std::sync::Arc::new(BatchProbe::default());
    crate::register_virtual_field_with_context("PersonMemo", "computed", probe.clone());

    crate::with_user(None, async {
        engine.get(&ctx, &name).await.expect("first read");
        engine.get(&ctx, &name).await.expect("second read");
    })
    .await;
    assert_eq!(
        probe
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        1,
        "the second read of the same row must hit the request memo"
    );
}

/// Point 5: a SQL-backed virtual is projected and read without a provider.
#[tokio::test]
async fn a_sql_virtual_is_projected_without_calling_a_provider() {
    let engine = engine().await;
    let meta = batch_meta("PersonSql", &["full_name"]);
    let ctx = EngineContext::new("PersonSql", "")
        .with_meta(&meta)
        .allow_anonymous(true);
    crate::register_virtual_field_sql("PersonSql", "full_name", "first || ' ' || last");
    let created = engine
        .create(
            &ctx,
            ferris_core::value!({ "first": "Ada", "last": "Lovelace" }),
        )
        .await
        .expect("create");
    let name = created
        .get("name")
        .and_then(Value::as_str)
        .expect("name")
        .to_string();
    let probe = std::sync::Arc::new(BatchProbe::default());
    crate::register_virtual_field_with_context("PersonSql", "full_name", probe.clone());

    let read = engine.get(&ctx, &name).await.expect("get");
    assert_eq!(
        read.get("full_name").and_then(Value::as_str),
        Some("Ada Lovelace"),
        "the detail SELECT computes the expression"
    );
    let (documents, _) = engine
        .list(&ctx, &projected(&["full_name"]))
        .await
        .expect("list");
    assert_eq!(
        documents[0].get("full_name").and_then(Value::as_str),
        Some("Ada Lovelace"),
        "the list SELECT computes the expression"
    );
    assert!(
        probe
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "a SQL-backed virtual must not reach the provider"
    );
}

/// A filter on a SQL-backed virtual stays in Rust (the planner records
/// `NotAColumn`), so the expression must travel with the row even when the
/// caller did not project it.
#[tokio::test]
async fn a_filter_on_a_sql_virtual_is_evaluated_in_rust() {
    let engine = engine().await;
    let meta = batch_meta("PersonSqlFilter", &["full_name"]);
    let ctx = EngineContext::new("PersonSqlFilter", "")
        .with_meta(&meta)
        .allow_anonymous(true);
    let stored = stored_meta("PersonSqlFilter");
    let create_ctx = EngineContext::new("PersonSqlFilter", "")
        .with_meta(&stored)
        .allow_anonymous(true);
    for (first, last) in [("Ada", "Lovelace"), ("Grace", "Hopper")] {
        engine
            .create(
                &create_ctx,
                ferris_core::value!({ "first": first, "last": last }),
            )
            .await
            .expect("create");
    }
    crate::register_virtual_field_sql("PersonSqlFilter", "full_name", "first || ' ' || last");

    let query = crate::ListQuery {
        filter_ops: vec![crate::ListFilter {
            field: "full_name".to_string(),
            op: crate::FilterOp::Equals,
            value: Value::from("Ada Lovelace"),
            or: false,
        }],
        fields: Some(vec!["first".to_string()]),
        ..Default::default()
    };
    let (documents, total) = engine.list(&ctx, &query).await.expect("list");
    assert_eq!(total, 1);
    assert_eq!(documents.len(), 1);
    assert_eq!(
        documents[0].get("first").and_then(Value::as_str),
        Some("Ada"),
        "the SQL virtual was available to the Rust filter"
    );
}

/// The list fills the request memo; the detail that follows it reuses the
/// value instead of calling the provider again.
#[tokio::test]
async fn a_list_fills_the_memo_for_the_detail() {
    let engine = engine().await;
    let meta = batch_meta("PersonMemoPage", &["computed"]);
    let ctx = EngineContext::new("PersonMemoPage", "")
        .with_meta(&meta)
        .allow_anonymous(true);
    let stored = stored_meta("PersonMemoPage");
    let create_ctx = EngineContext::new("PersonMemoPage", "")
        .with_meta(&stored)
        .allow_anonymous(true);
    let mut names = Vec::new();
    for first in ["Ada", "Grace"] {
        let created = engine
            .create(
                &create_ctx,
                ferris_core::value!({ "first": first, "last": "L" }),
            )
            .await
            .expect("create");
        names.push(
            created
                .get("name")
                .and_then(Value::as_str)
                .expect("name")
                .to_string(),
        );
    }
    let probe = std::sync::Arc::new(BatchProbe::default());
    crate::register_virtual_field_with_context("PersonMemoPage", "computed", probe.clone());

    crate::with_user(None, async {
        let (documents, _) = engine
            .list(&ctx, &projected(&["computed"]))
            .await
            .expect("list");
        assert_eq!(documents.len(), 2);
        let detail = engine.get(&ctx, &names[0]).await.expect("detail");
        assert_eq!(
            detail.get("computed").and_then(Value::as_str),
            Some("computed:Ada")
        );
    })
    .await;
    assert_eq!(
        probe
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        1,
        "the list computed the page once and the detail hit the memo"
    );
}

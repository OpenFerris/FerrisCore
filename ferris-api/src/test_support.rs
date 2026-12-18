//! Fixtures shared by the API crate's unit tests.
//!
//! Columns are the only document storage (ADR 0001), so a test that writes a
//! declared field has to register the `DocType` first: an unregistered name
//! only has the system columns. `Probe` is the fixture the store, activity and
//! data tests drive through `DocStore` and the engine; this is its single
//! definition, so the suites cannot disagree about its fields.

use std::sync::{Mutex, MutexGuard, PoisonError};

use ferris_core::permissions::{PermissionEngine, global_engine_ref, set_global_engine};
use ferris_schema::{DoctypeMeta, FieldMeta};

/// The engine, the DocType registry and the `User Permission` snapshot are
/// process-wide: a test binary that installs them from two threads reads the
/// other test's state. Every test that mutates them takes this one lock for the
/// whole body (including across `.await`), so the suite no longer depends on
/// execution order. Tests that touch no process-wide state still run in
/// parallel.
static PROCESS: Mutex<()> = Mutex::new(());

thread_local! {
    /// How many scopes this thread holds. A test that nests two fixtures (a
    /// policy engine and a `User Permission` source, say) takes the process
    /// lock once instead of deadlocking on a non-reentrant mutex.
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A held scope; the outermost `process_lock()` owns the real mutex.
pub(crate) struct ScopeGuard {
    // Held for its `Drop`; never read.
    _guard: Option<MutexGuard<'static, ()>>,
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Hold the process-wide test lock until the returned guard is dropped.
pub(crate) fn process_lock() -> ScopeGuard {
    let depth = DEPTH.with(|depth| {
        let current = depth.get();
        depth.set(current + 1);
        current
    });
    let guard = (depth == 0).then(|| PROCESS.lock().unwrap_or_else(PoisonError::into_inner));
    ScopeGuard { _guard: guard }
}

/// Serialise a test that swaps the global engine, and undo the swap on drop.
///
/// Besides the engine, an install publishes the `User Permission` snapshot and
/// starts its refresh task against the test's database. Both are process-wide,
/// so they are cleared here too: leaving them behind would filter a later
/// test's writes through a dead pool.
pub(crate) struct EngineScope {
    _guard: ScopeGuard,
    previous: PermissionEngine,
}

impl Drop for EngineScope {
    fn drop(&mut self) {
        ferris_auth::user_permission::clear();
        set_global_engine(self.previous.clone());
    }
}

/// Take the process lock and snapshot the engine it is about to replace.
pub(crate) fn engine_scope() -> EngineScope {
    let guard = process_lock();
    let previous = global_engine_ref()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    EngineScope {
        _guard: guard,
        previous,
    }
}

/// Register the `Probe` fixture used by the API tests.
///
/// Idempotent: the registry replaces by name, and every caller installs the
/// same definition, so parallel tests cannot race into a different shape.
pub(crate) fn register_probe() {
    ferris_schema::register_doctype(DoctypeMeta {
        name: "Probe".to_string(),
        module: "test".to_string(),
        // The access tests drive submit/cancel/amend on `Probe`; a doctype
        // without the lifecycle is refused by the engine before the permission
        // gate they are asserting on.
        is_submittable: true,
        fields: vec![
            FieldMeta::data("title"),
            FieldMeta {
                fieldname: "qty".to_string(),
                fieldtype: "Int".to_string(),
                ..Default::default()
            },
            // Exact money: the export tests assert the API keeps the decimal
            // string instead of re-reading it as an `f64`.
            FieldMeta {
                fieldname: "amount".to_string(),
                fieldtype: "Currency".to_string(),
                precision: Some(2),
                ..Default::default()
            },
            FieldMeta::data("status"),
        ],
        ..Default::default()
    });
    // The registration is the base metadata `effective_meta` merges over. A
    // pool that already cached the old shape must reload it.
    ferris_schema::CustomizationStore::invalidate_meta("Probe");
}

/// Install the fixed AEAD keyring the MFA tests seal `User.mfa_secret` with.
///
/// `mfa_secret` is a `Secret` field, so writing one needs a keyring; without it
/// every write fails closed with `SecretError::KeyMissing`. `install_keyring`
/// treats a re-install of the same material as a no-op, so every test module
/// can call this. The same fixed key is used in `ferris-auth`'s own tests; it is
/// test material and must never reach a deployment.
pub(crate) fn install_test_keyring() {
    const TEST_SECRET_KEY: &str =
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    let key = ferris_core::secret::SecretKey::parse(TEST_SECRET_KEY)
        .expect("the test key is 32 bytes of hex");
    let _ = ferris_core::secret::install_keyring(ferris_core::secret::SecretKeyring::new(
        key,
        Vec::new(),
    ));
}

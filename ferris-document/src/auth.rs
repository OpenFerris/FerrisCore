//! Ambient (task-scoped) operation context.
//!
//! REST handlers, realtime connectors and job workers run their futures under
//! [`with_user`] so the metadata engine and the typed CRUD can authorise the
//! operation as the actual caller. The WASM host additionally scopes
//! [`with_app`] around a guest call and the job worker scopes [`with_job`]:
//! both feed the append-only document audit, which records who wrote, for which
//! app and under which request/job.
//!
//! The engine is **default-deny**: without an ambient user (or an explicit
//! `allow_anonymous` context) every write operation fails closed. The typed
//! CRUD helpers in [`crate::crud`] read the ambient user synchronously before
//! the first `await`, so the macro-generated `Document::insert/save/delete/...`
//! API keeps its signature while still being authorised.

use ferris_core::{User, Value};
use std::cell::RefCell;
use std::collections::HashMap;

tokio::task_local! {
    /// User currently executing the task, set by framework entry points.
    pub static CURRENT_USER: User;
    /// Plugin whose dispatch is currently executing on this task.
    ///
    /// Set by the WASM host around a guest call (and only there): a write that
    /// a plugin triggered must record which app caused it, while a framework
    /// request or a host boot task has no app. `None` outside a plugin dispatch.
    pub static CURRENT_APP: String;
    /// Claimed job id when the task is executing a background job.
    ///
    /// Set by the job worker before it dispatches: a job is not an HTTP request,
    /// so the audit trail records the job row instead of a correlation header.
    pub static CURRENT_JOB: String;
    /// Per-request memo for pure virtual fields.
    ///
    /// The list and the detail of one request often compute the same field over
    /// the same row; the key includes the caller, the field and a hash of the
    /// redacted input, so an impure provider is never reused. `with_user` scopes
    /// one map per request and the map is dropped with it.
    pub static VIRTUAL_FIELD_MEMO: RefCell<HashMap<VirtualFieldMemoKey, Value>>;
}

/// Identity of one memoized virtual-field value.
///
/// `(doctype, field, user, input-hash)`: two callers with different redactions
/// or different users get separate entries, and a row whose stored columns
/// changed gets a new hash.
pub type VirtualFieldMemoKey = (String, String, String, u64);

/// A bounded memo: a request that reads many distinct rows must not grow it
/// without limit. The map is dropped when the scope ends, so clearing on
/// overflow is cheaper than an LRU and never leaks across requests.
const VIRTUAL_FIELD_MEMO_CAPACITY: usize = 1024;

/// Read a memoized value for `key`, if the task has a memo scope.
#[must_use]
pub fn virtual_field_memo_get(key: &VirtualFieldMemoKey) -> Option<Value> {
    VIRTUAL_FIELD_MEMO
        .try_with(|memo| memo.borrow().get(key).cloned())
        .ok()
        .flatten()
}

/// Store `value` under `key` when the task has a memo scope.
pub fn virtual_field_memo_put(key: VirtualFieldMemoKey, value: Value) {
    let _ = VIRTUAL_FIELD_MEMO.try_with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.len() >= VIRTUAL_FIELD_MEMO_CAPACITY {
            memo.clear();
        }
        memo.insert(key, value);
    });
}

/// Run `fut` with `user` as the ambient task user.
///
/// `None` means anonymous — engine operations will be denied (fails closed).
pub async fn with_user<T, F>(user: Option<User>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    // One memo per request: a list and the detail it opens share it, and an
    // impure field is protected by the input hash and the caller in the key.
    let fut = VIRTUAL_FIELD_MEMO.scope(RefCell::new(HashMap::new()), fut);
    if let Some(user) = user {
        CURRENT_USER.scope(user, fut).await
    } else {
        fut.await
    }
}

/// Run `fut` as the dispatch of plugin `app`.
///
/// A `None` app runs the future without an app scope (a host write). The value
/// is read back by the document-audit hook, which never trusts the request body
/// for it.
pub async fn with_app<T, F>(app: Option<String>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    if let Some(app) = app {
        CURRENT_APP.scope(app, fut).await
    } else {
        fut.await
    }
}

/// Run `fut` as the execution of job `job_id`.
///
/// `None` leaves the task without a job scope (an HTTP request or a boot task).
pub async fn with_job<T, F>(job_id: Option<String>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    if let Some(job_id) = job_id {
        CURRENT_JOB.scope(job_id, fut).await
    } else {
        fut.await
    }
}

/// Synchronous read of the current ambient user.
///
/// Safe to call between `await` points (it does not touch the task-local after
/// returning an owned value). Returns `None` when no user is scoped.
pub fn current_user() -> Option<User> {
    CURRENT_USER.try_with(|u| u.clone()).ok()
}

/// The plugin whose dispatch is executing on this task, if any.
#[must_use]
pub fn current_app() -> Option<String> {
    CURRENT_APP.try_with(Clone::clone).ok()
}

/// The claimed job id executing on this task, if any.
#[must_use]
pub fn current_job() -> Option<String> {
    CURRENT_JOB.try_with(Clone::clone).ok()
}

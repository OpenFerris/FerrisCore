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

use ferris_core::User;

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
}

/// Run `fut` with `user` as the ambient task user.
///
/// `None` means anonymous — engine operations will be denied (fails closed).
pub async fn with_user<T, F>(user: Option<User>, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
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

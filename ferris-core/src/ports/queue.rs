//! The job-queue port.

use chrono::{DateTime, Utc};

use crate::{Result, Value};

use super::jobs::JobPriority;

/// One job a module wants the host to enqueue.
///
/// The shape is intentionally transport-neutral: the host's queue adapter maps
/// it onto `ferris_jobs::Job`, while a test can implement [`QueuePort`] without
/// pulling the Redis/SQL queue.
#[derive(Debug, Clone, PartialEq)]
pub struct JobRequest {
    /// The job type routed to `handle-job` (or a host worker).
    pub job_type: String,
    /// The job's JSON payload.
    pub payload: Value,
    /// Queue name; `None` means the host's default queue.
    pub queue: Option<String>,
    /// Scheduling weight; the host maps it onto the stored row's priority.
    pub priority: JobPriority,
    /// Retry ceiling for this job; `None` keeps the host's default.
    pub max_retries: Option<u32>,
    /// Execution deadline for this job; `None` keeps the host's default.
    pub timeout: Option<std::time::Duration>,
    /// Run no earlier than this instant; `None` means "as soon as a worker
    /// claims it".
    pub scheduled_at: Option<DateTime<Utc>>,
    /// Who enqueued it (an app service identity, a user, the scheduler).
    pub created_by: Option<String>,
    /// Free-form labels the store keeps alongside the job.
    pub tags: Vec<String>,
    /// Extra metadata the row carries and a handler can read back.
    pub metadata: std::collections::HashMap<String, Value>,
}

impl JobRequest {
    #[must_use]
    pub fn new(job_type: impl Into<String>, payload: Value) -> Self {
        Self {
            job_type: job_type.into(),
            payload,
            queue: None,
            priority: JobPriority::default(),
            max_retries: None,
            timeout: None,
            scheduled_at: None,
            created_by: None,
            tags: Vec::new(),
            metadata: std::collections::HashMap::new(),
        }
    }

    #[must_use]
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = Some(queue.into());
        self
    }

    #[must_use]
    pub fn with_priority(mut self, priority: JobPriority) -> Self {
        self.priority = priority;
        self
    }

    /// Cap the retries for this job.
    #[must_use]
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = Some(max_retries);
        self
    }

    /// Set the execution deadline.
    #[must_use]
    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Run no earlier than `instant`.
    #[must_use]
    pub fn scheduled_at(mut self, instant: DateTime<Utc>) -> Self {
        self.scheduled_at = Some(instant);
        self
    }

    /// Record who enqueued the job.
    #[must_use]
    pub fn created_by(mut self, who: impl Into<String>) -> Self {
        self.created_by = Some(who.into());
        self
    }

    /// Attach one tag.
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Attach one metadata entry.
    #[must_use]
    pub fn metadata(mut self, key: impl Into<String>, value: Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }
}

/// Enqueue a job without owning the queue implementation.
// `ferris_core::Error` is the shared taxonomy; boxing it here would make every
// module match on a Box it never inspects.
#[allow(clippy::result_large_err)]
pub trait QueuePort: Send + Sync {
    /// Accept `request` for delivery.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the host cannot accept the job (a closed queue, a
    /// serialization failure, or no runtime to hand it to). A module must not
    /// retry blindly: the error is the host's classification.
    fn enqueue(&self, request: &JobRequest) -> Result<()>;
}

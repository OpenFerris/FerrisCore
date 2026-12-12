//! The runtime ports a vertical consumes instead of reaching for another crate.
//!
//! Each trait mirrors a capability that already exists in a concrete crate
//! (`ferris-jobs`, `ferris-scheduler`, `ferris-server`). The host installs an
//! implementation into [`ServiceHandles`](super::ServiceHandles); a module then
//! calls the trait object and never names the implementing crate. That is what
//! lets a vertical stop depending on another vertical.

use std::future::Future;
use std::pin::Pin;

use crate::{Result, Value};

use super::{JobPriority, JobRequest};

/// A boxed future, so the traits stay object-safe (`Arc<dyn JobRuntime>`).
pub type BoxResultFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// One queue's counters, in the shape the host already computes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueSnapshot {
    /// The queue these counters describe.
    pub queue: String,
    /// Accepted, not yet claimed.
    pub queued: usize,
    /// Claimed and running.
    pub processing: usize,
    /// Finished successfully.
    pub completed: usize,
    /// Finished with an error.
    pub failed: usize,
    /// Moved to the dead-letter queue.
    pub dead_letter: usize,
}

/// Enqueue and observe jobs.
///
/// `enqueue` returns the job id the durable store assigned, which is what an
/// operator-facing endpoint reports. [`super::QueuePort`] remains the
/// fire-and-forget seam a module uses when it does not need the id.
pub trait JobRuntime: Send + Sync {
    /// Accept `request` and return the stored job's id.
    ///
    /// # Errors
    ///
    /// The host's classification when it cannot persist or publish the job.
    fn enqueue<'a>(&'a self, request: &'a JobRequest) -> BoxResultFuture<'a, String>;

    /// The counters for `queue`.
    ///
    /// # Errors
    ///
    /// The host's classification when the counters cannot be read.
    fn snapshot<'a>(&'a self, queue: &'a str) -> BoxResultFuture<'a, QueueSnapshot>;

    /// The queue a request without an explicit one lands on.
    fn default_queue(&self) -> &str;

    /// Delete the terminal (`success`/`failed`/`dead`) jobs finished before
    /// `before`, returning how many rows were removed.
    ///
    /// Retention is a platform duty the cron crate already schedules; the port
    /// exposes it so that crate does not have to know the job store.
    ///
    /// # Errors
    ///
    /// The host's classification when the store cannot be pruned.
    fn purge_terminal<'a>(
        &'a self,
        before: chrono::DateTime<chrono::Utc>,
    ) -> BoxResultFuture<'a, usize>;
}

/// A schedule to register, in the neutral terms a guest can express.
///
/// The fields mirror the persistable `Schedule` model without naming it: the
/// cron runtime owns the concrete row (ids, counters, deadlines, timezone).
/// `queue` is the deployment's default when absent, and `tags` carry ownership
/// metadata (the app tag) so the host can scope list/cancel.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleSpec {
    /// Human name of the schedule.
    pub name: String,
    /// Cron expression, in the same 5- or 6/7-field shape the engine accepts.
    pub cron: String,
    /// Job type enqueued when the schedule fires.
    pub job_type: String,
    /// Payload handed to the job.
    pub payload: Value,
    /// Priority of the enqueued job.
    pub priority: JobPriority,
    /// Queue to enqueue on; `None` uses the runtime's default queue.
    pub queue: Option<String>,
    /// Tags persisted with the schedule (ownership and operator metadata).
    pub tags: Vec<String>,
}

/// One registered schedule as the host lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSummary {
    /// Runtime-assigned schedule id.
    pub id: String,
    /// The schedule's name.
    pub name: String,
    /// Its cron expression, as persisted.
    pub cron: String,
    /// Whether the schedule will fire.
    pub enabled: bool,
    /// Tags persisted with the schedule (the host filters ownership by these).
    pub tags: Vec<String>,
}

/// Register, trigger and inspect the cron runtime.
///
/// The host owns the one scheduler runtime for the process; a guest registers
/// through this neutral DTO so it never names the crate that implements it.
pub trait SchedulerRuntime: Send + Sync {
    /// Persist `spec` and return the schedule id the runtime assigned.
    ///
    /// # Errors
    ///
    /// The scheduler's classification when the cron is invalid, a duplicate is
    /// rejected, or the row cannot be persisted.
    fn add_schedule<'a>(&'a self, spec: &'a ScheduleSpec) -> BoxResultFuture<'a, String>;

    /// Remove `schedule_id`. Removing an unknown id is not an error.
    ///
    /// # Errors
    ///
    /// The scheduler's classification when the row cannot be deleted.
    fn remove_schedule<'a>(&'a self, schedule_id: &'a str) -> BoxResultFuture<'a, ()>;

    /// Every registered schedule.
    ///
    /// # Errors
    ///
    /// The scheduler's classification when the read model cannot be read.
    fn list_schedules(&self) -> BoxResultFuture<'_, Vec<ScheduleSummary>>;

    /// Run `schedule_id` now, outside its cadence.
    ///
    /// # Errors
    ///
    /// The scheduler's classification when the schedule is unknown or the
    /// enqueue fails.
    fn trigger<'a>(&'a self, schedule_id: &'a str) -> BoxResultFuture<'a, ()>;

    /// Whether this process currently holds the scheduler lease.
    fn is_leader(&self) -> bool;
}

/// The one source of "now".
///
/// Tests install a fixed clock; production installs [`SystemClock`]. Nothing
/// else in a module may call `Utc::now()` directly if it decides expiries.
pub trait Clock: Send + Sync {
    /// The current instant, in UTC.
    fn now(&self) -> chrono::DateTime<chrono::Utc>;
}

/// The wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }
}

/// One payload's JSON view, re-exported so a handler signature does not need
/// `serde_json` to name it.
pub type Payload = Value;

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    impl Clock for Fixed {
        fn now(&self) -> chrono::DateTime<chrono::Utc> {
            chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap()
        }
    }

    #[test]
    fn a_test_clock_replaces_the_wall_clock() {
        let fixed: &dyn Clock = &Fixed;
        assert_eq!(fixed.now().timestamp(), 1_700_000_000);
        let system: &dyn Clock = &SystemClock;
        assert!(system.now().timestamp() > 1_700_000_000);
    }
}

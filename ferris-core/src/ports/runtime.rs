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

use super::JobRequest;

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

/// Trigger and inspect the cron runtime.
///
/// Registering a schedule stays with the crate that owns the `Schedule` model:
/// a neutral DTO here would be a second definition of the same row.
pub trait SchedulerRuntime: Send + Sync {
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

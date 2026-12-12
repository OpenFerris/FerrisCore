//! The job *vocabulary*: the priority ladder, the handler trait and the
//! execution context a worker hands to a handler.
//!
//! These three items live here, not in `ferris-jobs`, because a vertical must
//! be able to implement or enqueue a job without depending on another vertical.
//! `ferris-jobs` keeps the queue, worker, store and `Job` row and re-exports
//! these names at their historical paths, so existing callers are unaffected.

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{Result, Value};

/// Job priority levels
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPriority {
    Low = -10,
    Normal = 0,
    High = 10,
    Critical = 20,
}

impl Default for JobPriority {
    fn default() -> Self {
        JobPriority::Normal
    }
}

/// Job handler trait
///
/// The trait is object safe on purpose: `ferris-jobs` stores handlers as
/// `Arc<dyn JobHandler<Payload = Value, Output = Value>>` in its dispatcher, so
/// `handle` is expressed through `async_trait`'s boxed future rather than a
/// native `async fn` (which is not dyn-compatible).
#[async_trait::async_trait]
pub trait JobHandler: Send + Sync {
    type Payload: Serialize + for<'de> Deserialize<'de> + Send + Sync;
    type Output: Serialize + Send + Sync;

    fn job_name(&self) -> &'static str;
    fn queue(&self) -> &str {
        "default"
    }
    fn priority(&self) -> JobPriority {
        JobPriority::Normal
    }
    fn max_retries(&self) -> u32 {
        3
    }
    fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(300)
    }

    async fn handle(&self, payload: Self::Payload, ctx: JobContext) -> Result<Self::Output>;
}

/// Job execution context
#[derive(Debug, Clone)]
pub struct JobContext {
    pub job_id: String,
    pub job_name: String,
    pub queue: String,
    pub attempt: u32,
    pub tenant_id: Option<String>,
    pub user_id: Option<String>,
    /// The job row's own timeout, so a handler can narrow its guest budget to
    /// it. `None` means the handler's configured ceiling.
    pub timeout: Option<Duration>,
    pub metadata: std::collections::HashMap<String, Value>,
}

impl JobContext {
    pub fn new(job_id: String, job_name: String, queue: String) -> Self {
        Self {
            job_id,
            job_name,
            queue,
            attempt: 1,
            tenant_id: None,
            user_id: None,
            timeout: None,
            metadata: HashMap::new(),
        }
    }

    pub fn with_attempt(mut self, attempt: u32) -> Self {
        self.attempt = attempt;
        self
    }

    pub fn with_tenant(mut self, tenant_id: String) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn with_user(mut self, user_id: String) -> Self {
        self.user_id = Some(user_id);
        self
    }

    /// Carry the row's timeout to the handler, which narrows its guest budget
    /// with it.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_metadata(mut self, key: String, value: Value) -> Self {
        self.metadata.insert(key, value);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_priority_ladder_and_its_spelling_are_stable() {
        assert_eq!(JobPriority::Low as i32, -10);
        assert_eq!(JobPriority::Normal as i32, 0);
        assert_eq!(JobPriority::High as i32, 10);
        assert_eq!(JobPriority::Critical as i32, 20);
        assert_eq!(JobPriority::default(), JobPriority::Normal);

        assert_eq!(
            serde_json::to_string(&JobPriority::Critical).unwrap(),
            "\"critical\""
        );
        let decoded: JobPriority = serde_json::from_str("\"low\"").unwrap();
        assert_eq!(decoded, JobPriority::Low);
    }

    #[test]
    fn a_context_defaults_to_the_first_attempt_and_no_principal() {
        let ctx = JobContext::new("1".into(), "send".into(), "email".into());
        assert_eq!(ctx.attempt, 1);
        assert!(ctx.timeout.is_none());
        assert!(ctx.user_id.is_none());
        assert!(ctx.metadata.is_empty());
    }
}

/// A handler whose payload and output are the neutral [`Value`].
///
/// Every dispatcher in the host normalises to this shape, so one registry can
/// hold the handlers of every vertical without a generic parameter.
pub type ValueHandler =
    std::sync::Arc<dyn JobHandler<Payload = Value, Output = Value> + Send + Sync>;

/// Where a vertical registers the job types it owns.
///
/// The composition root installs one registry in `ServiceHandles`, boots the
/// modules and only then starts the worker, so a module never has to know the
/// concrete dispatcher (or the crate that defines it).
pub trait JobRegistry: Send + Sync {
    /// Register `handler` under [`JobHandler::job_name`]. A later registration
    /// of the same name replaces the earlier one.
    fn register(&self, handler: ValueHandler);

    /// Install the handler tried when no exact name matches. There is one per
    /// process; the composition root is its only writer.
    fn set_fallback(&self, handler: ValueHandler);
}

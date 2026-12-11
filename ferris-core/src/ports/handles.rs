//! The typed handle bag the composition root installs for modules.

use std::fmt;
use std::sync::{Arc, OnceLock};

use super::{
    Clock, EgressPolicy, JobRegistry, JobRuntime, MailerPort, Notifier, QueuePort, SchedulerRuntime,
};

/// Services a module may consume without knowing which crate implements them.
///
/// Each slot is installed once by the host; a second installation is ignored
/// (and reported by the caller). Cloning the bag shares the same slots.
#[derive(Clone, Default)]
pub struct ServiceHandles {
    queue: Arc<OnceLock<Arc<dyn QueuePort>>>,
    mailer: Arc<OnceLock<Arc<dyn MailerPort>>>,
    jobs: Arc<OnceLock<Arc<dyn JobRuntime>>>,
    scheduler: Arc<OnceLock<Arc<dyn SchedulerRuntime>>>,
    notifier: Arc<OnceLock<Arc<dyn Notifier>>>,
    egress: Arc<OnceLock<Arc<dyn EgressPolicy>>>,
    clock: Arc<OnceLock<Arc<dyn Clock>>>,
    registry: Arc<OnceLock<Arc<dyn JobRegistry>>>,
}

macro_rules! slot {
    ($install:ident, $get:ident, $has:ident, $field:ident, $ty:ty) => {
        /// Install the service. First installation wins.
        pub fn $install(&self, service: Arc<$ty>) -> bool {
            self.$field.set(service).is_ok()
        }

        /// The installed service, if boot has installed one.
        #[must_use]
        pub fn $get(&self) -> Option<Arc<$ty>> {
            self.$field.get().cloned()
        }

        /// Whether the slot is filled.
        #[must_use]
        pub fn $has(&self) -> bool {
            self.$field.get().is_some()
        }
    };
}

impl ServiceHandles {
    /// An empty bag: every slot is filled by the host, never by a module.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    slot!(install_queue, queue, has_queue, queue, dyn QueuePort);
    slot!(install_mailer, mailer, has_mailer, mailer, dyn MailerPort);
    slot!(install_jobs, jobs, has_jobs, jobs, dyn JobRuntime);
    slot!(
        install_scheduler,
        scheduler,
        has_scheduler,
        scheduler,
        dyn SchedulerRuntime
    );
    slot!(
        install_notifier,
        notifier,
        has_notifier,
        notifier,
        dyn Notifier
    );
    slot!(install_egress, egress, has_egress, egress, dyn EgressPolicy);
    slot!(install_clock, clock, has_clock, clock, dyn Clock);
    slot!(
        install_job_registry,
        job_registry,
        has_job_registry,
        registry,
        dyn JobRegistry
    );
}

impl fmt::Debug for ServiceHandles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceHandles")
            .field("queue", &self.has_queue())
            .field("mailer", &self.has_mailer())
            .field("jobs", &self.has_jobs())
            .field("scheduler", &self.has_scheduler())
            .field("notifier", &self.has_notifier())
            .field("egress", &self.has_egress())
            .field("clock", &self.has_clock())
            .field("job_registry", &self.has_job_registry())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_keeps_the_first_installation() {
        let handles = ServiceHandles::new();
        assert!(!handles.has_clock());
        assert!(handles.install_clock(Arc::new(super::super::SystemClock)));
        assert!(handles.has_clock());
        assert!(
            !handles.install_clock(Arc::new(super::super::SystemClock)),
            "a second installation is refused, so a hot reload cannot replace a live service"
        );
        assert!(handles.clock().is_some());
    }
}

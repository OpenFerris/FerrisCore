//! Ports between the host and the optional service verticals.
//!
//! The composition root owns the concrete queue, scheduler, mailer, notifier,
//! egress policy and clock, but a module must be able to use them without
//! depending on `ferris-jobs`, `ferris-scheduler`, `ferris-email` or
//! `ferris-server` (that would invert the dependency direction). These traits
//! are the seam: they live in `ferris-core`, the bottom of the graph, and each
//! vertical implements them in its own crate.
//!
//! [`ServiceHandles`] is the typed bag the host installs once and hands to a
//! module through `ServiceContext`. It uses `OnceLock` (first installation wins)
//! so a second boot or a hot reload cannot replace the live service.

mod egress;
mod handles;
mod jobs;
mod mailer;
mod notify;
mod queue;
mod runtime;

pub use egress::EgressPolicy;
pub use handles::ServiceHandles;
pub use jobs::{JobContext, JobHandler, JobPriority, JobRegistry, ValueHandler};
pub use mailer::{EmailMessage, MailerPort};
pub use notify::{NoopNotifier, Notifier};
pub use queue::{JobRequest, QueuePort};
pub use runtime::{
    BoxResultFuture, Clock, JobRuntime, Payload, QueueSnapshot, ScheduleSpec, ScheduleSummary,
    SchedulerRuntime, SystemClock,
};

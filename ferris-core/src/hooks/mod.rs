mod point;
mod registry;
#[cfg(test)]
mod tests;

pub use point::{DocStatus, HookPoint};
pub use registry::{
    ALL_DOCTYPES, DocumentHook, Hook, HookContext, HookFn, HookRegistry, JUST_INSERTED_KEY,
    SUPPRESS_EVENTS_KEY,
};

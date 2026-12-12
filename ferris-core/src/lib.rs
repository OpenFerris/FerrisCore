//! Core types, traits and errors for Ferris — the bottom crate of the graph.
//!
//! # The one piece of I/O
//!
//! Everything here is pure: values, permissions, hooks, themes, the error
//! taxonomy. The single exception is reading the *bootstrap* files, which cannot
//! live anywhere else because every layer above needs them first:
//!
//! * [`Config::load`] / [`Config::load_from`] merge `ferris.toml`/`ferris.yaml`
//!   plus `FERRIS_*` env;
//! * [`TenantManager`] lists `<root>/<id>.json` tenant configs.
//!
//! Both are synchronous `std::fs`, so callers must not run them from an async
//! request path; the tenant registry caches parsed files by signature (mtime +
//! length) so a host lookup does not re-read every file.

pub mod audit;
pub mod config;
pub mod crypto;
pub mod error;
pub mod hooks;
pub mod host_features;
pub mod html;
pub mod i18n;
pub mod identity;
pub mod markdown;
pub mod net;
pub mod notifications;
pub mod password;
pub mod permissions;
pub mod plugins;
pub mod ports;
mod registry;
pub mod retry;
pub mod secret;
pub mod site;
pub mod tenant;
pub mod themes;
pub mod ui_extensions;
pub mod user;
pub mod value;
pub mod workspaces;

pub use config::{
    AppsConfig, AuthConfig, AzureConfig, Config, DatabaseConfig, DatabaseType, EmailAccountConfig,
    EmailConfig, FeatureFlags, FilesConfig, GcsConfig, JobsConfig, LogFileConfig, LogFormat,
    LogOutput, LoggingConfig, OAuthConfig, OAuthProvider, PkiConfig, QueueConfig, RealtimeConfig,
    RedisConfig, S3Config, SchedulerConfig, SearchConfig, SecretsConfig, ServerConfig, SslMode,
    StorageBackend, TelemetryConfig, TlsConfig, TlsMinVersion,
};
pub use error::{
    AuthError, AuthzError, ConfigError, DatabaseError, DocumentError, EmailError, Error, FileError,
    JobError, MigrationError, RealtimeError, Result, SchemaError, SearchError, SecretError,
    SerializationError, ValidationError, WorkflowError,
};
pub use hooks::{DocStatus, DocumentHook, Hook, HookContext, HookPoint, HookRegistry};
pub use i18n::{Catalog, I18n, Locale, negotiate};
pub use identity::ClientIdentity;
pub use permissions::{
    ParsePermissionError, Permission, PermissionEngine, PermissionRule, Resource,
    caller_principals, principals_for,
};
pub use site::{AppManifest, SiteConfig, SiteManager, is_valid_site_name};
pub use tenant::{SkippedTenant, TenantConfig, TenantLoad, TenantManager, WasmAppConfig};
pub use user::{CreateUserInput, UpdateUserInput, User, UserFilters, UserRole, UserType};
pub use value::{Map, Value, canonical_decimal};

// The `value!` macro is exported via #[macro_export] and available as
// crate::value!; users can import it with `use ferris_core::value;`.

/// One process-wide lock for the tests that mutate process-wide registries.
///
/// The workspace and UI-extension registries are globals with no full reset
/// between tests; separate module-local mutexes cannot see each other, so a
/// test binary reads another module's registrations. Every test that mutates
/// them takes this lock instead.
#[cfg(test)]
pub(crate) mod test_scope {
    use std::cell::Cell;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    static PROCESS: Mutex<()> = Mutex::new(());

    thread_local! {
        /// How many scopes this thread holds. A test that nests two fixtures
        /// takes the process lock once instead of deadlocking on a
        /// non-reentrant mutex.
        static DEPTH: Cell<usize> = const { Cell::new(0) };
    }

    /// A held scope; the outermost `lock()` owns the real mutex.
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
    pub(crate) fn lock() -> ScopeGuard {
        let depth = DEPTH.with(|depth| {
            let current = depth.get();
            depth.set(current + 1);
            current
        });
        let guard = (depth == 0).then(|| PROCESS.lock().unwrap_or_else(PoisonError::into_inner));
        ScopeGuard { _guard: guard }
    }
}

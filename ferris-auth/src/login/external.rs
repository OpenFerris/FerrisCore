//! External login providers (LDAP and any other directory the host installs).
//!
//! The session endpoint owns the order in which credentials are proven, but it
//! must not depend on a concrete directory transport: the LDAP client lives in
//! the framework's integrations crate, not in Core. This module is the seam:
//! the host installs an [`ExternalLoginProvider`] on the [`SessionHandlers`]
//! (the type lives in `ferris-api`), and the login handler asks it before the
//! local password.
//!
//! # Policy
//!
//! An installed provider is **authoritative**: a successful bind opens the
//! session even when the local account has no password (directory-provisioned
//! users). A rejected bind refuses the login unless the provider explicitly
//! allows local fallback (`allow_local_fallback`). The default is fail-closed:
//! a host must opt in to keeping local passwords usable while a directory is
//! enabled.
//!
//! The provider may create or update the local `User`, but it must never grant
//! roles from directory data on an existing account. `User.roles` remains the
//! local source of truth (the provider's creation path may apply the configured
//! default role, and nothing else).

use ferris_core::Result;

use crate::user_store::StoredUser;

/// The outcome of one external authentication attempt.
///
/// The authenticated variant is deliberately inline: one value per login does
/// not justify an allocation, and the enum is never stored in bulk.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum ExternalLogin {
    /// The directory accepted the credentials and the local account was
    /// resolved (created or refreshed) by the provider.
    Authenticated(StoredUser),
    /// The directory refused the credentials, the account is disabled, or the
    /// provider could not map it. This is not an infrastructure failure: the
    /// login handler answers one generic refusal.
    Rejected,
}

/// A host-installed external credential checker.
#[async_trait::async_trait]
pub trait ExternalLoginProvider: Send + Sync {
    /// Prove `username`/`password` against the external directory and return
    /// the local account that should own the session.
    ///
    /// The provider receives the plaintext password exactly once and must not
    /// store, log or serialize it.
    ///
    /// # Errors
    ///
    /// Returns `Err` only for infrastructure failures (the directory is
    /// unreachable, the local database cannot be read or written). Wrong
    /// credentials are [`ExternalLogin::Rejected`].
    async fn authenticate(&self, username: &str, password: &str) -> Result<ExternalLogin>;

    /// Whether a failed external attempt may still try the local password.
    ///
    /// `false` is the secure default: when a directory is enabled, a rejected
    /// bind does not silently fall back to a local password.
    fn allow_local_fallback(&self) -> bool;
}

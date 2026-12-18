//! Shared cryptographic primitives for the auth surface.
//!
//! The implementations live in [`ferris_core::crypto`], the base crate every
//! layer already depends on. This module keeps the `crate::crypto::{…}` import
//! path the auth code uses while delegating to that one implementation: a fix
//! (or a subtle change to how the comparison short-circuits) reaches every
//! caller instead of silently missing a copy.

pub use ferris_core::crypto::{constant_time_eq, sha256_hex};

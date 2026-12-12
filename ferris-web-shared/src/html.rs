//! HTML escaping and sanitizing.
//!
//! The implementation is owned by `ferris_core::html` (the leaf crate both the
//! server and the browser compile against); this module keeps the historical
//! `ferris_web_shared::html` path working for the Desk crates.

pub use ferris_core::html::*;

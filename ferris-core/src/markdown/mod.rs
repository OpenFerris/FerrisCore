//! Front matter parsing, shared by the renderer and the website routes.
//!
//! Pure text: no I/O, no platform types, so the server and an app can both
//! depend on it.

pub mod front_matter;

pub use front_matter::{FrontMatter, parse_front_matter};

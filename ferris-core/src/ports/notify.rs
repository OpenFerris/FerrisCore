//! The document-event notifier port.
//!
//! The shape is the one `ferris-api` published; it moves here so a vertical
//! that raises a notification does not have to depend on the REST crate.

use crate::Value;

/// A sink for document lifecycle events.
///
/// Implementations must not block the write path; the realtime adapter only
/// fans out to already-connected sessions and logs a delivery failure instead
/// of failing the request.
pub trait Notifier: Send + Sync {
    /// A document was created.
    fn doc_inserted(&self, _doctype: &str, _name: &str, _doc: &Value) {}

    /// A document changed; `changes` is the patch, `previous` the row before it.
    fn doc_updated(
        &self,
        _doctype: &str,
        _name: &str,
        _doc: &Value,
        _changes: &Value,
        _previous: &Value,
    ) {
    }

    /// A document was deleted.
    fn doc_deleted(&self, _doctype: &str, _name: &str, _previous: Option<&Value>) {}

    /// A document moved to `docstatus = 1`.
    fn doc_submitted(&self, _doctype: &str, _name: &str, _doc: &Value) {}

    /// A document moved to `docstatus = 2`.
    fn doc_cancelled(&self, _doctype: &str, _name: &str, _doc: &Value) {}
}

/// The default sink: no realtime engine is compiled or configured.
pub struct NoopNotifier;

impl Notifier for NoopNotifier {}

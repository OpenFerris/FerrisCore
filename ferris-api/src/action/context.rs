//! The request kind and the stored row's accepted scope.
//!
//! A row declares `context` (`Document`, `Collection`, `Document + Collection`,
//! `Global`) and `target` (`Document`, `Selection`, `Query`, `None`). The
//! endpoint infers the request kind from its payload (or takes it explicitly)
//! and refuses anything the row does not accept, before a document is loaded.

use ferris_core::Result;
use ferris_schema::contract::DynDocAction;

use super::{RESERVED_DOCTYPE, field_error, same};

/// What a request is asking the row to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestContext {
    Document,
    Collection,
    Global,
}

/// Resolve the request context, validating an explicit value.
///
/// When `raw` is absent the `default` wins, except that a payload carrying a
/// selection on the document endpoint is read as a collection request. An
/// explicit value is always authoritative and must be one of `document`,
/// `collection` or `global`.
///
/// # Errors
///
/// A `context` that is not one of `document`, `collection` or `global`.
pub fn request_context(
    raw: Option<&str>,
    has_selection: bool,
    default: RequestContext,
) -> Result<RequestContext> {
    let Some(raw) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(if has_selection && default == RequestContext::Document {
            RequestContext::Collection
        } else {
            default
        });
    };
    match raw.to_ascii_lowercase().as_str() {
        "document" => Ok(RequestContext::Document),
        "collection" => Ok(RequestContext::Collection),
        "global" => Ok(RequestContext::Global),
        other => Err(field_error(
            "context",
            format!("unknown context `{other}`; expected `document`, `collection` or `global`"),
        )),
    }
}

/// Whether `doctype` is the reserved `global` segment.
#[must_use]
pub fn is_reserved_doctype(doctype: &str) -> bool {
    doctype.trim().eq_ignore_ascii_case(RESERVED_DOCTYPE)
}

/// The `target` of `action`, deriving it from `context` when the row omits it.
#[must_use]
pub fn effective_target(action: &DynDocAction) -> &str {
    let target = action.target.trim();
    if !target.is_empty() {
        return target;
    }
    let context = action.context.trim();
    if context.eq_ignore_ascii_case("Global") {
        "None"
    } else if context.eq_ignore_ascii_case("Collection") {
        "Selection"
    } else {
        "Document"
    }
}

/// The `context` of `action`, defaulting to `Document`.
#[must_use]
pub fn effective_context(action: &DynDocAction) -> &str {
    let context = action.context.trim();
    if context.is_empty() {
        "Document"
    } else {
        context
    }
}

/// Whether the stored row accepts a request of kind `requested`.
#[must_use]
pub fn accepts(action: &DynDocAction, requested: RequestContext) -> bool {
    let context = effective_context(action);
    let target = effective_target(action);
    match requested {
        RequestContext::Global => same(context, "Global") && same(target, "None"),
        RequestContext::Document => {
            same(target, "Document")
                && (same(context, "Document") || same(context, "Document + Collection"))
        }
        RequestContext::Collection => {
            (same(target, "Selection") || same(target, "Query"))
                && (same(context, "Collection") || same(context, "Document + Collection"))
        }
    }
}

//! Opaque keyset cursors for list pagination.
//!
//! A cursor names the last row a page returned: the value of the request's
//! ordering key plus the document `name` that breaks ties. The engine turns it
//! into a keyset predicate (`(key, name) > (?, ?)`), which pages without
//! `OFFSET` and therefore without the skip/duplicate drift an offset has when
//! rows are written while a migration walks the table.
//!
//! The wire form is deliberately opaque: base64url of a small JSON object. A
//! caller must not build one by hand, and [`ListCursor::identify`] rejects one
//! that belongs to a different `DocType`, ordering field or direction instead
//! of silently paging the wrong set.
// `ferris_core::Error` is the shared taxonomy; boxing it would make every caller
// match on a `Box` it never inspects.
#![allow(clippy::result_large_err)]

use ferris_core::{Error, Result, ValidationError, Value};
use serde::{Deserialize, Serialize};

/// The only cursor layout this build understands.
const CURSOR_VERSION: u8 = 1;

/// The last row of a keyset page.
#[derive(Debug, Clone, PartialEq)]
pub struct ListCursor {
    /// The `DocType` the cursor belongs to.
    pub doctype: String,
    /// The ordering field the page was sorted by (`name` when none was given).
    pub field: String,
    /// Whether the ordering field was descending.
    pub desc: bool,
    /// The ordering field's value on the last row.
    pub value: Value,
    /// The `name` of the last row, the tiebreaker of the total order.
    pub name: String,
}

/// The JSON body a cursor carries. Field names are short because the cursor
/// travels in every response of a large migration.
#[derive(Serialize, Deserialize)]
struct CursorWire {
    v: u8,
    d: String,
    f: String,
    s: bool,
    k: Value,
    n: String,
}

impl ListCursor {
    /// Encode the cursor as the opaque token a request body carries.
    #[must_use]
    pub fn encode(&self) -> String {
        use base64::Engine as _;
        let wire = CursorWire {
            v: CURSOR_VERSION,
            d: self.doctype.clone(),
            f: self.field.clone(),
            s: self.desc,
            k: self.value.clone(),
            n: self.name.clone(),
        };
        let json = serde_json::to_vec(&wire).unwrap_or_default();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
    }

    /// Decode a request token.
    ///
    /// # Errors
    ///
    /// Returns a `ValidationError::InvalidValue` naming the `cursor` field for
    /// anything that is not a cursor this build wrote: bad base64, bad JSON, a
    /// future version, or an empty name.
    pub fn decode(raw: &str) -> Result<Self> {
        use base64::Engine as _;
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw.trim())
            .map_err(|_| invalid("not a cursor this server issued"))?;
        let wire: CursorWire = serde_json::from_slice(&json)
            .map_err(|_| invalid("not a cursor this server issued"))?;
        if wire.v != CURSOR_VERSION {
            return Err(invalid("cursor version is not supported"));
        }
        if wire.n.is_empty() {
            return Err(invalid("cursor names no document"));
        }
        Ok(Self {
            doctype: wire.d,
            field: wire.f,
            desc: wire.s,
            value: wire.k,
            name: wire.n,
        })
    }

    /// Refuse a cursor issued for another `DocType` or ordering.
    ///
    /// A client that changes the sort or the table must start from the first
    /// page: reusing the cursor would page a set ordered by a different key and
    /// silently skip rows. That is a typed error, never an empty page.
    ///
    /// # Errors
    ///
    /// Returns the same `cursor` validation error [`Self::decode`] uses.
    pub fn identify(&self, doctype: &str, field: &str, desc: bool) -> Result<()> {
        if self.doctype != doctype {
            return Err(invalid("cursor belongs to another DocType"));
        }
        if self.field != field || self.desc != desc {
            return Err(invalid(
                "cursor belongs to another ordering; start from the first page",
            ));
        }
        Ok(())
    }
}

fn invalid(message: &str) -> Error {
    Error::Validation(ValidationError::InvalidValue {
        field: "cursor".to_string(),
        message: message.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor() -> ListCursor {
        ListCursor {
            doctype: "ToDo".to_string(),
            field: "modified".to_string(),
            desc: true,
            value: Value::from(1_700_000_000i64),
            name: "TODO-7".to_string(),
        }
    }

    #[test]
    fn a_cursor_round_trips_through_its_opaque_token() {
        let original = cursor();
        let decoded = ListCursor::decode(&original.encode()).expect("decodes");
        assert_eq!(decoded, original);
    }

    #[test]
    fn a_cursor_from_another_order_or_table_is_refused() {
        let cursor = cursor();
        cursor
            .identify("ToDo", "modified", true)
            .expect("same order");
        assert!(cursor.identify("ToDo", "creation", true).is_err());
        assert!(cursor.identify("ToDo", "modified", false).is_err());
        assert!(cursor.identify("Note", "modified", true).is_err());
    }

    #[test]
    fn garbage_is_a_typed_error_not_an_empty_page() {
        for raw in ["", "%%%", "bm90IGpzb24", &"a".repeat(64)] {
            let error = ListCursor::decode(raw).expect_err("rejected");
            assert!(matches!(
                error,
                Error::Validation(ValidationError::InvalidValue { ref field, .. }) if field == "cursor"
            ));
        }
    }
}

//! `POST /api/resource/{doctype}/aggregate` — count/sum/avg/min/max over a
//! filtered list.
//!
//! The Desk's number cards and chart totals need one number over a filter, and
//! looping the whole list in the browser is both slow and a permission hole: the
//! loop would stop at the page size and quietly sum a subset. This endpoint runs
//! the same `DocumentEngine::list` the list view uses, so `Read` permission,
//! `User Permission` narrowing and the operator filters are exactly the list's —
//! no raw SQL and no second filtering policy.
//!
//! The scan is bounded ([`MAX_AGGREGATE_SCAN`]). A result over the bound is
//! marked `truncated` with the engine's own `total`, so a caller can ask for a
//! narrower filter instead of receiving a confidently wrong number.
#![allow(clippy::result_large_err)] // `Error` is the crate-wide error type; boxing it would leak into every caller.
#![allow(clippy::cast_precision_loss)] // The public answer is a JSON number (`f64`); counts beyond 2^53 are not a card.

use axum::{
    Json,
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::{Error, ValidationError, Value};
use ferris_document::{DocumentEngine, EngineContext, ListFilter, ListQuery, parse_list_filters};
use serde::{Deserialize, Serialize};

use crate::router::{ApiState, error_response};
use crate::store::{effective_meta, validate_doctype};

/// Rows one aggregate may scan.
pub const MAX_AGGREGATE_SCAN: u32 = 10_000;

/// Field types `sum`/`avg`/`min`/`max` accept.
const NUMERIC_FIELDTYPES: &[&str] = &["Int", "Float", "Currency", "Percent"];

/// Body of `POST /api/resource/{doctype}/aggregate`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AggregateRequest {
    /// `count`, `sum`, `avg`, `min` or `max` (case-insensitive).
    #[serde(default)]
    pub operation: String,
    /// Column to aggregate. Required for everything but `count`.
    #[serde(default)]
    pub field: Option<String>,
    /// The Desk's structural filter string, a structural array, or a simple
    /// `{field: value}` equality map.
    #[serde(default)]
    pub filters: Option<serde_json::Value>,
    /// Case-insensitive text match, as in the list view.
    #[serde(default)]
    pub search: Option<String>,
    /// Rows to scan; clamped to `1..=MAX_AGGREGATE_SCAN`.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// The aggregate and the bounds it was computed under.
#[derive(Debug, Clone, Serialize)]
pub struct AggregateResponse {
    pub doctype: String,
    pub operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub value: Option<f64>,
    /// Rows that contributed a numeric value (or, for `count`, matching rows).
    pub count: u64,
    /// Rows this request scanned.
    pub scanned: u64,
    /// Matching rows, from the engine's own count.
    pub total: u64,
    /// `total` exceeded the scan bound; `value` covers `scanned` rows only.
    pub truncated: bool,
}

/// The operation parsed from the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl Operation {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "count" => Some(Self::Count),
            "sum" => Some(Self::Sum),
            "avg" | "average" => Some(Self::Avg),
            "min" => Some(Self::Min),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Avg => "avg",
            Self::Min => "min",
            Self::Max => "max",
        }
    }
}

/// `POST /api/resource/{doctype}/aggregate`.
pub async fn aggregate<S>(
    State(state): State<std::sync::Arc<ApiState>>,
    user: AuthenticatedUser,
    Path(doctype): Path<String>,
    Json(request): Json<AggregateRequest>,
) -> Response
where
    std::sync::Arc<ApiState>: axum::extract::FromRef<S>,
    ferris_auth::AuthState: axum::extract::FromRef<S>,
    S: Send + Sync,
{
    match run(&state, &user.0, &doctype, &request).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => error_response(error),
    }
}

async fn run(
    state: &ApiState,
    user: &ferris_auth::User,
    doctype: &str,
    request: &AggregateRequest,
) -> ferris_core::Result<AggregateResponse> {
    validate_doctype(doctype)?;
    let operation = Operation::parse(&request.operation).ok_or_else(|| {
        Error::Validation(ValidationError::InvalidValue {
            field: "operation".to_string(),
            message: format!(
                "expected count, sum, avg, min or max, got {:?}",
                request.operation
            ),
        })
    })?;
    let limit = request
        .limit
        .unwrap_or(MAX_AGGREGATE_SCAN)
        .clamp(1, MAX_AGGREGATE_SCAN);

    let meta = effective_meta(&state.pool, doctype).await?;
    let field = request
        .field
        .as_deref()
        .map(str::trim)
        .filter(|field| !field.is_empty());

    if operation != Operation::Count {
        let field = field.ok_or_else(|| {
            Error::Validation(ValidationError::Invalid(
                "an aggregate other than count requires `field`".to_string(),
            ))
        })?;
        validate_numeric_field(doctype, meta.as_ref(), field)?;
    } else if let Some(field) = field {
        validate_field(doctype, meta.as_ref(), field)?;
    }

    let filters = parse_filters(request.filters.as_ref())?;
    let mut ctx = EngineContext::new(doctype, "");
    if let Some(meta) = meta.as_ref() {
        ctx.meta = Some(meta);
    }
    ctx.user = Some(user.clone());

    // `count` needs no row: the engine's `total` is the answer, so ask for one
    // row and keep the query cheap even on a huge table.
    let page = match operation {
        Operation::Count => 1,
        _ => limit,
    };
    let query = ListQuery {
        filter_ops: filters,
        fields: field.map(|field| vec![field.to_string()]),
        limit: Some(page),
        search: request.search.clone(),
        ..Default::default()
    };
    let (documents, total) = DocumentEngine::new(state.pool.clone())
        .list(&ctx, &query)
        .await?;

    let field = field.map(str::to_string);
    if operation == Operation::Count {
        return Ok(AggregateResponse {
            doctype: doctype.to_string(),
            operation: operation.as_str().to_string(),
            field,
            value: Some(total as f64),
            count: total,
            scanned: documents.len() as u64,
            total,
            truncated: false,
        });
    }

    let field = field.unwrap_or_default();
    let mut sum = 0.0_f64;
    let mut count: u64 = 0;
    let mut min: Option<f64> = None;
    let mut max: Option<f64> = None;
    for document in &documents {
        let Some(value) = document.get(&field).and_then(numeric) else {
            continue;
        };
        count += 1;
        sum += value;
        min = Some(min.map_or(value, |current| current.min(value)));
        max = Some(max.map_or(value, |current| current.max(value)));
    }
    let value = match operation {
        Operation::Count => Some(total as f64),
        Operation::Sum => Some(sum),
        Operation::Avg => (count > 0).then(|| sum / count as f64),
        Operation::Min => min,
        Operation::Max => max,
    };
    Ok(AggregateResponse {
        doctype: doctype.to_string(),
        operation: operation.as_str().to_string(),
        field: Some(field),
        value,
        count,
        scanned: documents.len() as u64,
        total,
        truncated: total > documents.len() as u64,
    })
}

/// The field must exist and not be a child table.
fn validate_field(
    doctype: &str,
    meta: Option<&ferris_schema::DoctypeMeta>,
    field: &str,
) -> ferris_core::Result<()> {
    let Some(meta) = meta else {
        return Err(Error::Schema(ferris_core::SchemaError::DocTypeNotFound(
            doctype.to_string(),
        )));
    };
    let Some(declared) = meta
        .fields
        .iter()
        .find(|declared| declared.fieldname == field)
    else {
        return Err(Error::Schema(ferris_core::SchemaError::FieldNotFound {
            doctype: doctype.to_string(),
            field: field.to_string(),
        }));
    };
    if declared.fieldtype == "Table" {
        return Err(Error::Validation(ValidationError::InvalidValue {
            field: field.to_string(),
            message: "a child table cannot be aggregated; aggregate its parent".to_string(),
        }));
    }
    Ok(())
}

/// The field must exist and hold a number.
fn validate_numeric_field(
    doctype: &str,
    meta: Option<&ferris_schema::DoctypeMeta>,
    field: &str,
) -> ferris_core::Result<()> {
    validate_field(doctype, meta, field)?;
    let fieldtype = meta
        .and_then(|meta| {
            meta.fields
                .iter()
                .find(|declared| declared.fieldname == field)
        })
        .map(|declared| declared.fieldtype.as_str())
        .unwrap_or_default();
    if !NUMERIC_FIELDTYPES.contains(&fieldtype) {
        return Err(Error::Validation(ValidationError::InvalidValue {
            field: field.to_string(),
            message: format!(
                "field type {fieldtype:?} is not numeric; expected one of {NUMERIC_FIELDTYPES:?}"
            ),
        }));
    }
    Ok(())
}

/// Parse the three filter shapes the Desk can send.
fn parse_filters(filters: Option<&serde_json::Value>) -> ferris_core::Result<Vec<ListFilter>> {
    match filters {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::String(raw)) => Ok(parse_list_filters(raw)),
        Some(serde_json::Value::Array(rows)) => {
            let raw = serde_json::to_string(rows).unwrap_or_else(|_| "[]".to_string());
            Ok(parse_list_filters(&raw))
        }
        Some(serde_json::Value::Object(map)) => Ok(map
            .iter()
            .map(|(field, value)| ListFilter {
                field: field.clone(),
                op: ferris_document::FilterOp::Equals,
                value: Value::from_json(value.clone()),
                or: false,
            })
            .collect()),
        Some(other) => Err(Error::Validation(ValidationError::InvalidValue {
            field: "filters".to_string(),
            message: format!("expected a structural filter string, array or object, got {other}"),
        })),
    }
}

/// A document cell as a number, tolerating numeric strings and checks.
fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Bool(value) => Some(f64::from(u8::from(*value))),
        Value::String(raw) => raw.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_operation_parses_case_insensitively() {
        assert_eq!(Operation::parse("count"), Some(Operation::Count));
        assert_eq!(Operation::parse("SUM"), Some(Operation::Sum));
        assert_eq!(Operation::parse("Average"), Some(Operation::Avg));
        assert_eq!(Operation::parse(" min "), Some(Operation::Min));
        assert_eq!(Operation::parse("max"), Some(Operation::Max));
        assert_eq!(Operation::parse("median"), None);
    }

    #[test]
    fn the_three_filter_shapes_parse() {
        let structural =
            parse_filters(Some(&serde_json::json!(r#"[["status","equals","Open"]]"#))).unwrap();
        assert_eq!(structural.len(), 1);
        assert_eq!(structural[0].field, "status");

        let array = parse_filters(Some(&serde_json::json!([["qty", "gt", 2]]))).unwrap();
        assert_eq!(array.len(), 1);
        assert_eq!(array[0].field, "qty");

        let object = parse_filters(Some(&serde_json::json!({ "status": "Open" }))).unwrap();
        assert_eq!(object.len(), 1);
        assert_eq!(object[0].op, ferris_document::FilterOp::Equals);

        assert!(parse_filters(None).unwrap().is_empty());
        assert!(parse_filters(Some(&serde_json::json!(3))).is_err());
    }

    #[test]
    fn a_numeric_string_and_a_check_count_as_numbers() {
        assert_eq!(numeric(&Value::from(3_i64)), Some(3.0));
        assert_eq!(numeric(&Value::from("2.5")), Some(2.5));
        assert_eq!(numeric(&Value::from(true)), Some(1.0));
        assert_eq!(numeric(&Value::from("n/a")), None);
    }
}

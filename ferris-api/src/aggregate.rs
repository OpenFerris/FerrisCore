//! `POST /api/resource/{doctype}/aggregate` — count/sum/avg/min/max over a
//! filtered list, optionally grouped by one or more fields.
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
//!
//! ## Grouping
//!
//! A request may add `group_by` (one field or a list) and `aggregates` (one or
//! more `{func, field?, alias?}` specs). The response then carries `columns`,
//! grouped `rows` and `totals`, in the same shape the WIT `data.aggregate-docs`
//! host interface already publishes. `limit` caps the number of groups returned;
//! the scan itself stays bounded by [`MAX_AGGREGATE_SCAN`]. Group keys are
//! validated against the effective `DocType` metadata; numeric aggregates reject
//! a non-numeric or unknown field before the query runs.
#![allow(clippy::result_large_err)] // `Error` is the crate-wide error type; boxing it would leak into every caller.
#![allow(clippy::cast_precision_loss)] // The public answer is a JSON number (`f64`); counts beyond 2^53 are not a card.

use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use ferris_auth::middleware::AuthenticatedUser;
use ferris_core::{Error, ValidationError, Value};
use ferris_document::{DocumentEngine, EngineContext, ListFilter, ListQuery, parse_list_filters};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::router::{ApiState, error_response};
use crate::store::{effective_meta, validate_doctype};

/// Rows one aggregate may scan.
pub const MAX_AGGREGATE_SCAN: u32 = 10_000;

/// Field types `sum`/`avg`/`min`/`max` accept.
const NUMERIC_FIELDTYPES: &[&str] = &["Int", "Float", "Currency", "Percent"];

/// Engine-stamped columns a report may group by even though they are not
/// declared in the `DocType`'s field list.
const ENGINE_GROUP_FIELDS: &[&str] = &[
    "name",
    "owner",
    "docstatus",
    "creation",
    "modified",
    "modified_by",
    "amended_from",
    "workflow_state",
    "idx",
];

/// One aggregation a grouped request asks for.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AggregateSpec {
    /// `count`, `sum`, `avg`, `min` or `max` (case-insensitive).
    #[serde(default)]
    pub func: String,
    /// Column to aggregate. Required for everything but `count`.
    #[serde(default)]
    pub field: Option<String>,
    /// Result key. Absent defaults to `count` or `<func>_<field>`.
    #[serde(default)]
    pub alias: Option<String>,
}

/// `group_by` accepts one field or a list, the two shapes a caller writes by
/// hand; the Desk always sends the list.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum GroupByInput {
    One(String),
    Many(Vec<String>),
}

impl Default for GroupByInput {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl GroupByInput {
    /// Trimmed, non-empty, de-duplicated fields in request order.
    fn fields(self) -> Vec<String> {
        let raw = match self {
            Self::One(field) => vec![field],
            Self::Many(fields) => fields,
        };
        let mut out = Vec::with_capacity(raw.len());
        for field in raw {
            let field = field.trim().to_string();
            if field.is_empty() || out.contains(&field) {
                continue;
            }
            out.push(field);
        }
        out
    }
}

/// Body of `POST /api/resource/{doctype}/aggregate`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AggregateRequest {
    /// Legacy single aggregate: `count`, `sum`, `avg`, `min` or `max`
    /// (case-insensitive). Ignored when `aggregates` is present.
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
    /// For the legacy single aggregate: rows to scan (clamped to
    /// `1..=MAX_AGGREGATE_SCAN`). For a grouped request: the maximum number of
    /// groups returned.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Fields to group by. One string or a list.
    #[serde(default)]
    pub group_by: GroupByInput,
    /// Aggregates computed per group. Empty means one `count`.
    #[serde(default)]
    pub aggregates: Vec<AggregateSpec>,
}

/// One column of a grouped result.
#[derive(Debug, Clone, Serialize)]
pub struct AggregateColumn {
    /// The row's JSON key.
    pub fieldname: String,
    pub label: String,
    pub fieldtype: String,
    /// `group` for a grouping key, `aggregate` for a computed column.
    pub kind: String,
}

/// The aggregate and the bounds it was computed under.
#[derive(Debug, Clone, Serialize)]
pub struct AggregateResponse {
    pub doctype: String,
    /// `count`/`sum`/… for the legacy shape, `group` for a grouped answer.
    pub operation: String,
    pub field: Option<String>,
    /// A JSON number for `Int`/`Float` aggregates, or the canonical decimal
    /// **string** for `Currency`/`Percent` (so a client cannot re-read the
    /// answer as an `f64` and lose cents).
    pub value: Option<serde_json::Value>,
    /// Rows that contributed a numeric value (or, for `count`, matching rows).
    pub count: u64,
    /// Rows this request scanned.
    pub scanned: u64,
    /// Matching rows, from the engine's own count.
    pub total: u64,
    /// `total` exceeded the scan bound, or `groups` exceeded the group `limit`;
    /// `value`/`rows` cover the scanned/returned set only.
    pub truncated: bool,
    /// The grouping fields, in request order (grouped answers only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_by: Option<Vec<String>>,
    /// The result's columns (grouped answers only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<AggregateColumn>>,
    /// One object per group, keyed by group field and aggregate alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<serde_json::Value>>,
    /// Aggregates over the whole scanned set, keyed by aggregate alias.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub totals: Option<serde_json::Value>,
    /// Distinct groups found in the scan (which may exceed the returned rows).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<u64>,
    /// The group cap this answer was computed under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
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

/// One validated aggregate spec.
struct ResolvedSpec {
    func: Operation,
    field: Option<String>,
    alias: String,
    /// `Currency`/`Percent`: accumulate with `Decimal`, not `f64`.
    decimal: bool,
}

/// One group: its key values plus one accumulator per aggregate spec.
type GroupState = (Vec<(String, serde_json::Value)>, Vec<Accumulator>);

/// Running accumulator for one aggregate over one group.
///
/// A decimal field keeps two exact accumulators (`Decimal`); a `Float`/`Int`
/// field keeps the historical `f64` ones. They never mix within a spec.
#[derive(Default)]
struct Accumulator {
    count: u64,
    numeric: u64,
    /// Exact accumulator for `Currency`/`Percent`.
    sum_decimal: Decimal,
    min_decimal: Option<Decimal>,
    max_decimal: Option<Decimal>,
    /// Approximate accumulator for `Float`/`Int`.
    sum: f64,
    min: Option<f64>,
    max: Option<f64>,
}

impl Accumulator {
    /// Fold one document in. `count` counts every row; the numeric aggregates
    /// parse the field and skip rows that are absent or non-numeric (an honest
    /// partial sum, never a fabricated zero).
    fn observe(&mut self, spec: &ResolvedSpec, doc: &Value) {
        self.count += 1;
        if spec.func == Operation::Count {
            return;
        }
        let Some(raw) = spec.field.as_deref().and_then(|field| doc.get(field)) else {
            return;
        };
        if spec.decimal {
            let Some(value) = raw.as_decimal() else {
                return;
            };
            self.numeric += 1;
            self.sum_decimal += value;
            self.min_decimal = Some(self.min_decimal.map_or(value, |current| current.min(value)));
            self.max_decimal = Some(self.max_decimal.map_or(value, |current| current.max(value)));
            return;
        }
        let Some(value) = numeric(raw) else {
            return;
        };
        self.numeric += 1;
        self.sum += value;
        self.min = Some(self.min.map_or(value, |current| current.min(value)));
        self.max = Some(self.max.map_or(value, |current| current.max(value)));
    }

    fn render(&self, spec: &ResolvedSpec) -> serde_json::Value {
        if spec.decimal {
            return match spec.func {
                Operation::Count => serde_json::Value::from(self.count),
                Operation::Sum => decimal_json(self.sum_decimal),
                Operation::Avg => {
                    if self.numeric == 0 {
                        serde_json::Value::Null
                    } else {
                        // `Decimal` division is exact to 28 digits; the stored
                        // column is scale 9, so round once at the boundary.
                        decimal_json((self.sum_decimal / Decimal::from(self.numeric)).round_dp(9))
                    }
                }
                Operation::Min => self
                    .min_decimal
                    .map_or(serde_json::Value::Null, decimal_json),
                Operation::Max => self
                    .max_decimal
                    .map_or(serde_json::Value::Null, decimal_json),
            };
        }
        match spec.func {
            Operation::Count => serde_json::Value::from(self.count),
            Operation::Sum => number_json(self.sum),
            Operation::Avg => {
                if self.numeric == 0 {
                    serde_json::Value::Null
                } else {
                    number_json(self.sum / self.numeric as f64)
                }
            }
            Operation::Min => self.min.map_or(serde_json::Value::Null, number_json),
            Operation::Max => self.max.map_or(serde_json::Value::Null, number_json),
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

#[allow(clippy::too_many_lines)] // the legacy path stays one readable function
async fn run(
    state: &ApiState,
    user: &ferris_auth::User,
    doctype: &str,
    request: &AggregateRequest,
) -> ferris_core::Result<AggregateResponse> {
    validate_doctype(doctype)?;
    let meta = effective_meta(&state.pool, doctype).await?;
    let group_fields = request.group_by.clone().fields();

    if !group_fields.is_empty() || !request.aggregates.is_empty() {
        return run_grouped(state, user, doctype, meta.as_ref(), request, group_fields).await;
    }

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
            // Legacy shape: the answer is a JSON number (historically `2.0`),
            // while the `count` field stays an integer.
            value: Some(serde_json::Value::from(total as f64)),
            count: total,
            scanned: documents.len() as u64,
            total,
            truncated: false,
            group_by: None,
            columns: None,
            rows: None,
            totals: None,
            groups: None,
            limit: None,
        });
    }

    let field = field.unwrap_or_default();
    let spec = ResolvedSpec {
        func: operation,
        field: Some(field.clone()),
        alias: field.clone(),
        decimal: is_decimal_field(meta.as_ref(), &field),
    };
    let mut accumulator = Accumulator::default();
    for document in &documents {
        accumulator.observe(&spec, document);
    }
    let value = match operation {
        Operation::Count => Some(serde_json::Value::from(total as f64)),
        // The legacy single-value answer is a JSON number for approximate
        // fields, preserving the historical `5.0` spelling.
        _ if !spec.decimal => Some(match operation {
            Operation::Sum => serde_json::Value::from(accumulator.sum),
            Operation::Avg if accumulator.numeric == 0 => serde_json::Value::Null,
            Operation::Avg => serde_json::Value::from(accumulator.sum / accumulator.numeric as f64),
            Operation::Min => accumulator
                .min
                .map_or(serde_json::Value::Null, serde_json::Value::from),
            Operation::Max => accumulator
                .max
                .map_or(serde_json::Value::Null, serde_json::Value::from),
            Operation::Count => unreachable!("handled above"),
        }),
        _ => Some(accumulator.render(&spec)),
    };
    Ok(AggregateResponse {
        doctype: doctype.to_string(),
        operation: operation.as_str().to_string(),
        field: Some(field),
        value,
        count: accumulator.numeric,
        scanned: documents.len() as u64,
        total,
        truncated: total > documents.len() as u64,
        group_by: None,
        columns: None,
        rows: None,
        totals: None,
        groups: None,
        limit: None,
    })
}

/// Grouped aggregation over the same engine scan the list endpoint uses.
#[allow(clippy::too_many_lines)] // one row plan, grouped scan and render
async fn run_grouped(
    state: &ApiState,
    user: &ferris_auth::User,
    doctype: &str,
    meta: Option<&ferris_schema::DoctypeMeta>,
    request: &AggregateRequest,
    group_fields: Vec<String>,
) -> ferris_core::Result<AggregateResponse> {
    let specs = if request.aggregates.is_empty() {
        vec![AggregateSpec {
            func: "count".to_string(),
            field: None,
            alias: None,
        }]
    } else {
        request.aggregates.clone()
    };

    let mut seen_aliases: HashSet<String> = HashSet::new();
    let mut resolved: Vec<ResolvedSpec> = Vec::with_capacity(specs.len());
    for spec in &specs {
        let func = Operation::parse(&spec.func).ok_or_else(|| {
            Error::Validation(ValidationError::InvalidValue {
                field: "func".to_string(),
                message: format!("expected count, sum, avg, min or max, got {:?}", spec.func),
            })
        })?;
        let field = spec
            .field
            .as_deref()
            .map(str::trim)
            .filter(|field| !field.is_empty());
        if func == Operation::Count {
            if let Some(field) = field {
                validate_field(doctype, meta, field)?;
            }
        } else {
            let field = field.ok_or_else(|| {
                Error::Validation(ValidationError::Invalid(format!(
                    "the {} aggregate requires `field`",
                    func.as_str()
                )))
            })?;
            validate_numeric_field(doctype, meta, field)?;
        }
        let alias = spec
            .alias
            .as_deref()
            .map(str::trim)
            .filter(|alias| !alias.is_empty())
            .map_or_else(|| default_alias(func, field), str::to_string);
        if !is_field_name(&alias) {
            return Err(Error::Validation(ValidationError::InvalidValue {
                field: "alias".to_string(),
                message: format!("invalid aggregate alias {alias:?}; use letters, digits and _"),
            }));
        }
        if !seen_aliases.insert(alias.clone()) {
            return Err(Error::Validation(ValidationError::InvalidValue {
                field: "alias".to_string(),
                message: format!("duplicate aggregate alias {alias:?}"),
            }));
        }
        resolved.push(ResolvedSpec {
            func,
            field: field.map(str::to_string),
            alias,
            decimal: field.is_some_and(|field| is_decimal_field(meta, field)),
        });
    }

    for field in &group_fields {
        validate_group_field(doctype, meta, field)?;
    }

    let limit = request
        .limit
        .unwrap_or(MAX_AGGREGATE_SCAN)
        .clamp(1, MAX_AGGREGATE_SCAN);
    let filters = parse_filters(request.filters.as_ref())?;
    let mut ctx = EngineContext::new(doctype, "");
    if let Some(meta) = meta {
        ctx.meta = Some(meta);
    }
    ctx.user = Some(user.clone());

    let mut projection: Vec<String> = group_fields.clone();
    for spec in &resolved {
        if let Some(field) = &spec.field
            && !projection.contains(field)
        {
            projection.push(field.clone());
        }
    }
    if projection.is_empty() {
        // A grand-total count needs no column; one engine field keeps the rows
        // non-empty and the read-permission check meaningful.
        projection.push("name".to_string());
    }

    let query = ListQuery {
        filter_ops: filters,
        fields: Some(projection),
        limit: Some(MAX_AGGREGATE_SCAN),
        search: request.search.clone(),
        ..Default::default()
    };
    let (documents, total) = DocumentEngine::new(state.pool.clone())
        .list(&ctx, &query)
        .await?;

    // Accumulate per distinct group key, preserving first-seen order so the
    // result is deterministic even when the database order is not.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, GroupState> = HashMap::new();
    let mut totals: Vec<Accumulator> = resolved.iter().map(|_| Accumulator::default()).collect();

    for document in &documents {
        let key_values: Vec<(String, serde_json::Value)> = group_fields
            .iter()
            .map(|field| {
                (
                    field.clone(),
                    document
                        .get(field)
                        .map_or(serde_json::Value::Null, Value::to_json),
                )
            })
            .collect();
        let key = serde_json::to_string(
            &key_values
                .iter()
                .map(|(_, value)| value.clone())
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default();
        if !groups.contains_key(&key) {
            order.push(key.clone());
            groups.insert(
                key.clone(),
                (
                    key_values,
                    resolved.iter().map(|_| Accumulator::default()).collect(),
                ),
            );
        }
        let (_, accumulators) = groups.get_mut(&key).expect("group was just inserted");
        for (accumulator, spec) in accumulators.iter_mut().zip(&resolved) {
            accumulator.observe(spec, document);
        }
        for (accumulator, spec) in totals.iter_mut().zip(&resolved) {
            accumulator.observe(spec, document);
        }
    }

    let group_count = order.len() as u64;
    let mut columns = Vec::with_capacity(group_fields.len() + resolved.len());
    for field in &group_fields {
        let (label, fieldtype) = group_field_info(meta, field);
        columns.push(AggregateColumn {
            fieldname: field.clone(),
            label,
            fieldtype,
            kind: "group".to_string(),
        });
    }
    for spec in &resolved {
        let (label, fieldtype) = aggregate_info(meta, spec);
        columns.push(AggregateColumn {
            fieldname: spec.alias.clone(),
            label,
            fieldtype,
            kind: "aggregate".to_string(),
        });
    }

    let mut rows = Vec::with_capacity(order.len().min(limit as usize));
    for key in order.iter().take(limit as usize) {
        let (key_values, accumulators) = groups.get(key).expect("group was inserted in order");
        let mut row = serde_json::Map::new();
        for (field, value) in key_values {
            row.insert(field.clone(), value.clone());
        }
        for (accumulator, spec) in accumulators.iter().zip(&resolved) {
            row.insert(spec.alias.clone(), accumulator.render(spec));
        }
        rows.push(serde_json::Value::Object(row));
    }

    let mut total_values = serde_json::Map::new();
    for (accumulator, spec) in totals.iter().zip(&resolved) {
        total_values.insert(spec.alias.clone(), accumulator.render(spec));
    }

    Ok(AggregateResponse {
        doctype: doctype.to_string(),
        operation: "group".to_string(),
        field: None,
        value: None,
        count: total,
        scanned: documents.len() as u64,
        total,
        truncated: total > documents.len() as u64 || group_count > u64::from(limit),
        group_by: Some(group_fields),
        columns: Some(columns),
        rows: Some(rows),
        totals: Some(serde_json::Value::Object(total_values)),
        groups: Some(group_count),
        limit: Some(limit),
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
        return Err(Error::Validation(ValidationError::InvalidValue {
            field: field.to_string(),
            message: format!("field {field:?} does not exist on {doctype}"),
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

/// A grouping key: a declared value field or one of the engine's own columns.
fn validate_group_field(
    doctype: &str,
    meta: Option<&ferris_schema::DoctypeMeta>,
    field: &str,
) -> ferris_core::Result<()> {
    if ENGINE_GROUP_FIELDS.contains(&field) {
        return Ok(());
    }
    validate_field(doctype, meta, field)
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

/// The label and type of a grouping column, from the `DocType` meta or the
/// engine's own field vocabulary.
fn group_field_info(meta: Option<&ferris_schema::DoctypeMeta>, field: &str) -> (String, String) {
    if let Some(declared) = meta.and_then(|meta| {
        meta.fields
            .iter()
            .find(|declared| declared.fieldname == field)
    }) {
        return (
            declared.label.clone().unwrap_or_else(|| field.to_string()),
            declared.fieldtype.clone(),
        );
    }
    let fieldtype = match field {
        "creation" | "modified" => "Datetime",
        "docstatus" => "Select",
        _ => "Data",
    };
    (field.to_string(), fieldtype.to_string())
}

/// The label and type of an aggregate column.
fn aggregate_info(
    meta: Option<&ferris_schema::DoctypeMeta>,
    spec: &ResolvedSpec,
) -> (String, String) {
    if spec.func == Operation::Count {
        return ("Count".to_string(), "Int".to_string());
    }
    let field = spec.field.as_deref().unwrap_or_default();
    let (label, fieldtype) = group_field_info(meta, field);
    let title = match spec.func {
        Operation::Sum => "Sum",
        Operation::Avg => "Average",
        Operation::Min => "Min",
        Operation::Max => "Max",
        Operation::Count => "Count",
    };
    (format!("{title} of {label}"), fieldtype)
}

/// The result key an aggregate gets when the caller supplies no alias.
fn default_alias(func: Operation, field: Option<&str>) -> String {
    if func == Operation::Count {
        return "count".to_string();
    }
    field.map_or_else(
        || func.as_str().to_string(),
        |field| format!("{}_{}", func.as_str(), field),
    )
}

/// Alias shape the Desk can turn into a table column without quoting surprises.
fn is_field_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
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

/// Whether `field` is an exact-decimal column.
fn is_decimal_field(meta: Option<&ferris_schema::DoctypeMeta>, field: &str) -> bool {
    meta.and_then(|meta| {
        meta.fields
            .iter()
            .find(|declared| declared.fieldname == field)
    })
    .is_some_and(|declared| {
        matches!(
            ferris_schema::fieldtype::canonical(&declared.fieldtype)
                .unwrap_or_else(|| declared.fieldtype.trim()),
            "Currency" | "Percent"
        )
    })
}

/// A document cell as an approximate number, tolerating numeric strings and
/// checks. Decimal fields never reach this path; they use `as_decimal`.
fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Decimal(_) => value.as_f64(),
        Value::Bool(value) => Some(f64::from(u8::from(*value))),
        Value::String(raw) => raw.trim().parse().ok(),
        _ => None,
    }
}

/// Canonical JSON number: whole numbers without a trailing `.0`.
#[allow(clippy::cast_possible_truncation)] // guarded by `abs() < 1e15` above
fn number_json(value: f64) -> serde_json::Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15 {
        return serde_json::Value::from(value as i64);
    }
    serde_json::Number::from_f64(value).map_or(serde_json::Value::Null, serde_json::Value::Number)
}

/// An exact answer travels as its canonical decimal string.
fn decimal_json(value: Decimal) -> serde_json::Value {
    serde_json::Value::String(ferris_core::canonical_decimal(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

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

    fn decimal_spec(func: Operation) -> ResolvedSpec {
        ResolvedSpec {
            func,
            field: Some("amount".to_string()),
            alias: "amount".to_string(),
            decimal: true,
        }
    }

    fn decimal_doc(text: &str) -> Value {
        let amount = Decimal::from_str(text).unwrap();
        ferris_core::value!({ "amount": amount })
    }

    /// 10,000 × `0.01` is exactly `100.00`, never `99.999…`.
    #[test]
    fn decimal_sum_is_exact_over_many_rows() {
        let spec = decimal_spec(Operation::Sum);
        let mut accumulator = Accumulator::default();
        for _ in 0..10_000 {
            accumulator.observe(&spec, &decimal_doc("0.01"));
        }
        let rendered = accumulator.render(&spec);
        assert_eq!(rendered, serde_json::json!("100"));
        assert_eq!(
            rendered.as_str().unwrap().parse::<Decimal>().unwrap(),
            Decimal::from_str("100.00").unwrap()
        );
        assert_eq!(accumulator.numeric, 10_000);
    }

    #[test]
    fn decimal_sum_and_average_keep_tenths() {
        let sum = decimal_spec(Operation::Sum);
        let mut accumulator = Accumulator::default();
        accumulator.observe(&sum, &decimal_doc("0.1"));
        accumulator.observe(&sum, &decimal_doc("0.2"));
        assert_eq!(accumulator.render(&sum), serde_json::json!("0.3"));

        let avg = decimal_spec(Operation::Avg);
        let mut accumulator = Accumulator::default();
        for value in ["0.1", "0.2", "0.3"] {
            accumulator.observe(&avg, &decimal_doc(value));
        }
        assert_eq!(accumulator.render(&avg), serde_json::json!("0.2"));
    }

    #[test]
    fn decimal_min_and_max_are_exact() {
        let min = decimal_spec(Operation::Min);
        let max = decimal_spec(Operation::Max);
        let (mut min_acc, mut max_acc) = (Accumulator::default(), Accumulator::default());
        for value in ["0.1", "0.2", "0.3"] {
            min_acc.observe(&min, &decimal_doc(value));
            max_acc.observe(&max, &decimal_doc(value));
        }
        assert_eq!(min_acc.render(&min), serde_json::json!("0.1"));
        assert_eq!(max_acc.render(&max), serde_json::json!("0.3"));

        let count = decimal_spec(Operation::Count);
        assert_eq!(min_acc.render(&count), serde_json::json!(3));
    }

    #[test]
    fn a_float_aggregate_stays_a_json_number() {
        let spec = ResolvedSpec {
            func: Operation::Sum,
            field: Some("amount".to_string()),
            alias: "amount".to_string(),
            decimal: false,
        };
        let mut accumulator = Accumulator::default();
        accumulator.observe(&spec, &decimal_doc("0.1"));
        accumulator.observe(&spec, &decimal_doc("0.2"));
        assert!(accumulator.render(&spec).is_number());
    }

    #[test]
    fn group_by_accepts_one_field_or_a_list_and_drops_noise() {
        let one: AggregateRequest = serde_json::from_value(serde_json::json!({
            "group_by": " status "
        }))
        .unwrap();
        assert_eq!(one.group_by.fields(), vec!["status"]);

        let many: AggregateRequest = serde_json::from_value(serde_json::json!({
            "group_by": ["status", " ", "status", "region"]
        }))
        .unwrap();
        assert_eq!(many.group_by.fields(), vec!["status", "region"]);
    }

    #[test]
    fn an_absent_group_by_is_empty_and_defaults_to_the_legacy_path() {
        let request: AggregateRequest = serde_json::from_value(serde_json::json!({
            "operation": "count"
        }))
        .unwrap();
        assert!(request.group_by.fields().is_empty());
        assert!(request.aggregates.is_empty());
    }

    #[test]
    fn aggregate_aliases_are_stable_and_valid() {
        assert_eq!(default_alias(Operation::Count, None), "count");
        assert_eq!(default_alias(Operation::Sum, Some("amount")), "sum_amount");
        assert!(is_field_name("sum_amount"));
        assert!(!is_field_name("sum amount"));
        assert!(!is_field_name(""));
    }

    #[test]
    fn numbers_render_without_a_trailing_zero() {
        assert_eq!(number_json(5.0), serde_json::json!(5));
        assert_eq!(number_json(2.5), serde_json::json!(2.5));
        assert_eq!(number_json(f64::NAN), serde_json::Value::Null);
    }
}

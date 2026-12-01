use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_core::{DocumentError, Error, ValidationError, Value};
use serde::Deserialize;

use crate::rpc::{JsonRpcRequest, MAX_BATCH_SIZE, batch_too_large, dispatch, dispatch_batch};
use crate::store::DocStore;

use super::{ApiState, error_response};

pub(super) async fn call_method(
    State(state): State<Arc<ApiState>>,
    Path(method): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    match state.methods.call(&method, body).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

/// The body of `POST /api/method/run_doc_method`.
#[derive(Debug, Deserialize)]
pub(super) struct RunDocMethodRequest {
    /// The document's `DocType`.
    doctype: String,
    /// The document's primary key.
    name: String,
    /// A registered API method, either its exact name or the short name that
    /// resolves to `{doctype}.{method}`.
    method: String,
    /// Extra arguments handed to the method; absent means `null`.
    #[serde(default = "Value::null")]
    args: Value,
}

/// `POST /api/method/run_doc_method` — invoke a registered method **on one
/// document**, the functional equivalent of Frappe's `doc.run_method`.
///
/// Ferris has no Python controller class; the callable is a
/// [`MethodRegistry`](crate::method::MethodRegistry) entry. The document is
/// loaded through [`DocStore::get`] first, so `Read` is enforced by the same
/// engine policy as `GET /api/resource/{doctype}/{name}`: a missing row is
/// `404` and a denied caller is `403`, before any method runs.
///
/// The method receives
/// `{ "doc": <document>, "doctype": ..., "name": ..., "args": ... }` as
/// `params`. `method` resolves to `"{doctype}.{method}"` when that entry is
/// registered, and to the exact name otherwise, so both a per-DocType method
/// (`Invoice.recalculate`) and a shared one (`files.list`) can be invoked.
pub(super) async fn run_doc_method(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<RunDocMethodRequest>,
) -> Response {
    if request.method.trim().is_empty() {
        return error_response(Error::Validation(ValidationError::Required(
            "method".to_string(),
        )));
    }
    let document = match DocStore::get(&state.pool, &request.doctype, &request.name).await {
        Ok(document) => document,
        Err(e) => return error_response(e),
    };

    // Per-DocType first (`DocType.method`), then the exact registered name.
    let qualified = format!("{}.{}", request.doctype, request.method);
    let target = if state.methods.contains(&qualified) {
        qualified
    } else {
        request.method
    };
    if !state.methods.contains(&target) {
        return error_response(Error::Document(DocumentError::NotFound {
            doctype: "method".to_string(),
            name: target,
        }));
    }

    let mut params = ferris_core::Map::new();
    params.insert("doc".to_string(), document);
    params.insert("doctype".to_string(), Value::from(request.doctype));
    params.insert("name".to_string(), Value::from(request.name));
    params.insert("args".to_string(), request.args);

    match state.methods.call(&target, Value::Object(params)).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn jsonrpc(
    State(state): State<Arc<ApiState>>,
    Json(request): Json<JsonRpcRequest>,
) -> Response {
    Json(dispatch(&state.methods, request).await).into_response()
}

/// `POST /api/batch` — up to [`MAX_BATCH_SIZE`] JSON-RPC calls in one request.
///
/// An oversized batch is refused **before** any entry runs: a `400` whose body
/// is a JSON-RPC `-32600` error. Return a partial answer instead and the caller
/// cannot tell which entries ran, and a failed envelope must not have side
/// effects.
pub(super) async fn batch(
    State(state): State<Arc<ApiState>>,
    Json(requests): Json<Vec<JsonRpcRequest>>,
) -> Response {
    if requests.len() > MAX_BATCH_SIZE {
        tracing::warn!(
            size = requests.len(),
            limit = MAX_BATCH_SIZE,
            "refused an oversized batch"
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(batch_too_large(requests.len())),
        )
            .into_response();
    }
    Json(dispatch_batch(&state.methods, requests).await).into_response()
}

pub(super) async fn openapi(State(state): State<Arc<ApiState>>) -> Response {
    let mut spec = crate::openapi::openapi_spec(
        "Ferris API",
        env!("CARGO_PKG_VERSION"),
        &state.methods.names(),
    );
    crate::openapi::merge_fragments(&mut spec, &state.openapi_fragments);
    Json(spec).into_response()
}

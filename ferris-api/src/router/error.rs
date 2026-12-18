use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ferris_core::Error;

use crate::types::ApiError;

pub fn error_response(e: Error) -> Response {
    let status = match e {
        Error::Document(ferris_core::DocumentError::NotFound { .. })
        | Error::Schema(ferris_core::SchemaError::DocTypeNotFound(_))
        | Error::Auth(ferris_core::AuthError::NotFound(_))
        | Error::File(ferris_core::FileError::NotFound(_))
        | Error::Job(
            ferris_core::JobError::NotFound(_) | ferris_core::JobError::QueueNotFound(_),
        )
        | Error::Search(ferris_core::SearchError::IndexNotFound(_))
        | Error::Workflow(ferris_core::WorkflowError::NotFound(_))
        | Error::Email(ferris_core::EmailError::NotFound(_))
        | Error::Tenant(ferris_core::error::TenantError::NotFound(_)) => StatusCode::NOT_FOUND,
        Error::Validation(ferris_core::ValidationError::LinkNotFound { .. }) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        Error::Validation(_) | Error::Authz(ferris_core::AuthzError::InvalidPolicy(_)) => {
            StatusCode::BAD_REQUEST
        }
        Error::Document(
            ferris_core::DocumentError::AlreadyExists { .. }
            | ferris_core::DocumentError::InvalidTransition { .. }
            | ferris_core::DocumentError::VersionConflict { .. }
            | ferris_core::DocumentError::IdempotencyConflict { .. },
        )
        | Error::Workflow(ferris_core::WorkflowError::AlreadyExists(_))
        | Error::Tenant(ferris_core::error::TenantError::AlreadyExists(_))
        | Error::Schema(ferris_core::SchemaError::DuplicateField { .. }) => StatusCode::CONFLICT,
        Error::Auth(ferris_core::AuthError::TooManySessions(_)) => StatusCode::TOO_MANY_REQUESTS,
        Error::Auth(_) => StatusCode::UNAUTHORIZED,
        Error::Authz(_) => StatusCode::FORBIDDEN,
        // A secret that cannot be recovered is a configuration conflict the
        // operator has to resolve (re-enter the value, install the retired key),
        // not an internal fault — but it is also never silently retried.
        Error::Secret(
            ferris_core::SecretError::NotRecoverable { .. }
            | ferris_core::SecretError::UnknownKeyId { .. },
        ) => StatusCode::CONFLICT,
        // A Single DocType has no separate documents: `POST`/`DELETE` on its
        // resource route is a method that does not apply, not a server fault.
        Error::Document(
            ferris_core::DocumentError::SingleNotCreatable { .. }
            | ferris_core::DocumentError::SingleNotDeletable { .. },
        ) => StatusCode::METHOD_NOT_ALLOWED,
        // A Virtual DocType provider is an upstream: one that fails is a bad
        // gateway, and one that outlived its call deadline is a gateway timeout.
        // Either way the caller may retry, and the guest never blocks the
        // server.
        Error::Document(
            ferris_core::DocumentError::VirtualDoctypeProviderFailed { .. }
            | ferris_core::DocumentError::VirtualFieldProviderFailed { .. },
        ) => StatusCode::BAD_GATEWAY,
        Error::Document(ferris_core::DocumentError::VirtualDoctypeProviderTimeout { .. }) => {
            StatusCode::GATEWAY_TIMEOUT
        }
        // A call that ran out of time (a plugin method that hit its WASM
        // deadline, a job timeout surfaced through an RPC) is a gateway
        // timeout, not a defect in the request: the caller may retry it.
        Error::Job(ferris_core::JobError::Timeout) => StatusCode::GATEWAY_TIMEOUT,
        // A resource that is momentarily occupied (a plugin re-entering its own
        // busy instance) is retryable, but not a bad gateway: the service is
        // unavailable for this call right now.
        Error::Job(ferris_core::JobError::Busy(_)) => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let label = status
        .canonical_reason()
        .unwrap_or("error")
        .to_lowercase()
        .replace(' ', "_");
    // A 5xx means *we* broke: the error's text carries SQL, paths, table names,
    // pool state or a stack of wrapped causes, and none of that is the caller's
    // business. It goes to the log, and the response says only that something
    // failed. 4xx keeps its message: it describes the caller's own input, and a
    // client needs it to fix the request.
    let (label, message) = if status.is_server_error() {
        tracing::error!(
            status = status.as_u16(),
            error = %e,
            "request failed with a server error"
        );
        ("internal_error".to_string(), "internal error".to_string())
    } else {
        (label, e.to_string())
    };
    let mut response = (status, Json(ApiError::new(label, message))).into_response();

    // A 401 is per-request: never let a proxy or the browser cache it. There is
    // no `WWW-Authenticate` challenge: the browser credential is a session
    // cookie and the API credential is the `token` scheme, neither of which is
    // an HTTP authentication scheme a client can negotiate from this response.
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferris_core::ValidationError;

    /// A body that names a document which does not exist is syntactically fine
    /// but unprocessable: it maps to 422, while the generic validation family
    /// stays 400.
    #[test]
    fn a_missing_link_is_unprocessable_entity() {
        let response = error_response(Error::Validation(ValidationError::LinkNotFound {
            doctype: "Order".into(),
            field: "customer".into(),
            target: "Customer".into(),
            value: "MISSING".into(),
        }));
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let response = error_response(Error::Validation(ValidationError::Field {
            field: "qty".into(),
            message: "bad".into(),
        }));
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// A momentarily occupied resource is retryable: `503`, never a `500` or a
    /// misleading `404`.
    #[test]
    fn a_busy_resource_is_retryable_service_unavailable() {
        let response = error_response(Error::Job(ferris_core::JobError::Busy(
            "plugin re-entered its own instance".into(),
        )));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

//! Refusals for the import routes, rendered as the shared `ErrorResponse` with
//! `details.reason` from the contract's closed `request_rejection_reasons` set.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::error::ErrorResponse;

pub const LOCATION_NOT_ALLOWED: &str = "location_not_allowed";
pub const UNSAFE_PATH: &str = "unsafe_path";
pub const PATH_TOO_LONG: &str = "path_too_long";
pub const CURSOR_MISMATCH: &str = "cursor_mismatch";
pub const UNKNOWN_SOURCE_TYPE: &str = "unknown_source_type";
pub const INVALID_NAMESPACE: &str = "invalid_namespace";
pub const LIMIT_EXCEEDED: &str = "limit_exceeded";
pub const IMPORT_NOT_CONFIGURED: &str = "import_not_configured";
pub const INVALID_TENANT: &str = "invalid_tenant";

/// An import route refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub reason: Option<&'static str>,
}

impl ImportError {
    /// 400 `BAD_REQUEST` with a `details.reason`.
    pub fn bad_request(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "BAD_REQUEST",
            message: message.into(),
            reason: Some(reason),
        }
    }

    /// 400 `BAD_REQUEST` for a malformed body (no reason in the closed set fits).
    pub fn malformed(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "BAD_REQUEST",
            message: message.into(),
            reason: None,
        }
    }

    /// 404 with a JSON body: import is not configured on this environment. The UI tells
    /// this apart from an absent route (empty-bodied 404/405) by the body.
    pub fn not_configured() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "NOT_FOUND",
            message: "import is not configured on this environment".to_string(),
            reason: Some(IMPORT_NOT_CONFIGURED),
        }
    }

    pub fn location_not_allowed() -> Self {
        Self::bad_request(LOCATION_NOT_ALLOWED, "import location not allowed")
    }

    pub fn invalid_tenant() -> Self {
        Self::bad_request(INVALID_TENANT, "tenant could not be resolved")
    }

    /// 429 for S3 `SlowDown`; the UI backs off.
    pub fn slow_down() -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "RATE_LIMITED",
            message: "S3 asked to slow down; retry shortly".to_string(),
            reason: None,
        }
    }

    /// 500 carrying the S3 error code or a short description.
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "INTERNAL_ERROR",
            message: message.into(),
            reason: None,
        }
    }
}

impl IntoResponse for ImportError {
    fn into_response(self) -> Response {
        let mut body = ErrorResponse::new(self.code, self.message);
        if let Some(reason) = self.reason {
            body = body.with_details(json!({ "reason": reason }));
        }
        (self.status, Json(body)).into_response()
    }
}

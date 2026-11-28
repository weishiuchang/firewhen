//! JSON error bodies `{"error", "errors"?, "current_hash"?}` (SPEC.md §10).

use axum::Json;
use axum::response::{IntoResponse, Response};
use fw_core::control::ControlError;
use fw_core::history::StoreError;
use http::StatusCode;
use serde_json::{Value, json};

#[derive(Debug)]
pub(crate) struct ApiError {
    pub status: StatusCode,
    pub body: Value,
}

impl ApiError {
    pub fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        ApiError { status, body: json!({ "error": msg.into() }) }
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, msg)
    }
}

/// HTTP status and JSON body for a control error; shared by REST and MCP.
pub(crate) fn control_error(e: &ControlError) -> (StatusCode, Value) {
    match e {
        ControlError::NotFound(_) => (StatusCode::NOT_FOUND, json!({ "error": e.to_string() })),
        ControlError::Conflict { current_hash } => (
            StatusCode::CONFLICT,
            json!({
                "error": "conflict: the file changed since it was read",
                "current_hash": current_hash,
            }),
        ),
        ControlError::Invalid(errors) => {
            (StatusCode::UNPROCESSABLE_ENTITY, json!({ "error": e.to_string(), "errors": errors }))
        }
        ControlError::BadRequest(_) => (StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })),
        ControlError::Internal(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e.to_string() }))
        }
    }
}

impl From<ControlError> for ApiError {
    fn from(e: ControlError) -> Self {
        let (status, body) = control_error(&e);
        ApiError { status, body }
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        ApiError::internal(e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

/// Run a synchronous `Control`/`HistoryQuery` call off the async workers.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| ApiError::internal(format!("internal: {e}")))
}

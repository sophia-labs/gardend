//! The pieces of the loopback HTTP layer that the engine itself names. `loopback_http` (garden-app after S5) re-exports
//! them, so its callers are unchanged (S5 cut-prep).
//!
//! - the REST error body (`loopback_error`, `loopback_error_coded`): `cell_graph_boundary::CellGraphBoundaryError`
//!   answers with it.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};

/// The REST error body, with an optional machine-readable taxonomy code
/// (`app_error_codes`). `code` is absent, never null, when unclassified — so
/// `'code' in body` is a sound support probe on the client.
pub fn loopback_error_coded(
    status: StatusCode,
    message: &str,
    code: Option<&'static str>,
) -> Response {
    let mut body = serde_json::json!({ "ok": false, "error": message });
    if let Some(code) = code {
        body["code"] = serde_json::Value::String(code.to_string());
    }
    (status, Json(body)).into_response()
}

pub fn loopback_error(status: StatusCode, message: &str) -> Response {
    if message.starts_with("source_body_unavailable:") {
        return loopback_error_coded(
            StatusCode::CONFLICT,
            message,
            Some(crate::app_error_codes::SOURCE_BODY_UNAVAILABLE),
        );
    }
    loopback_error_coded(status, message, None)
}

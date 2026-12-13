//! The pieces of the loopback HTTP layer that the engine itself names. `loopback_http` (garden-app after S5) re-exports
//! them, so its callers are unchanged (S5 cut-prep).
//!
//! - the REST error body (`loopback_error`, `loopback_error_coded`): `cell_graph_boundary::CellGraphBoundaryError`
//!   answers with it;
//! - [`LoopbackPrincipal`], who a request speaks for: `visitor_fence::VisitorAccount::of` reads it.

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

/// Who a loopback request speaks for, as its credential proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopbackPrincipal {
    /// The master key (`state.token`; under `gardend serve`, the profile's key).
    Owner,
    /// A client token from the profile's token store (`gardend token create`).
    ClientToken { token_id: String },
    /// A local service gardend supervises, with the MCP token gardend minted
    /// for that process (`local_service_host`).
    LocalService { service_id: String },
    /// A person Cloudflare Access admitted (self-host).
    AccessPerson { email: String },
    /// A Cloudflare Access service token (self-host).
    AccessService { client_id: String },
    /// A caller with no credential, on a gardend in public mode: `anon:<hash>`
    /// (`public_mode::visitor_id`). A viewer of the public graphs only.
    Visitor { id: String },
    /// A person signed in with a Sophia account (a Cognito ID token), on a
    /// gardend in public mode. A viewer of the public graphs only.
    Account {
        sub: String,
        email: Option<String>,
        email_verified: bool,
    },
}

impl LoopbackPrincipal {
    /// The user id a local service is told the caller is (`X-User-ID`):
    /// `owner`, `token:<id>`, `service:<id>`, the Access email, or
    /// `access-service:<client id>`. Kept to the characters Choreograph
    /// accepts in a `user:` principal (`[A-Za-z0-9_.@:-]`, at most 192).
    pub fn user_id(&self) -> String {
        let raw = match self {
            Self::Owner => "owner".to_string(),
            Self::ClientToken { token_id } => format!("token:{token_id}"),
            Self::LocalService { service_id } => format!("service:{service_id}"),
            Self::AccessPerson { email } => email.to_ascii_lowercase(),
            Self::AccessService { client_id } => format!("access-service:{client_id}"),
            Self::Visitor { id } => id.clone(),
            Self::Account { sub, .. } => format!("cognito:{sub}"),
        };
        let mut id: String = raw
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '@' | ':' | '-') {
                    ch
                } else {
                    '_'
                }
            })
            .take(192)
            .collect();
        if id.is_empty() {
            id.push_str("unknown");
        }
        id
    }
}

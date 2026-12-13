//! The public caller of the request a task serves (public mode, `public_mode`): who it is and the SPARQL ceilings it
//! gets. A task-local, set by `public_mode::public_mode_middleware` (and by `as_public_request` for a service's MCP call
//! made for a public caller); read by `sparql_admission` and the loopback auth.
//!
//! Moved down from `public_mode` (S5 cut-prep) so the engine's SPARQL admission can read it while public mode itself
//! lives in garden-app. `public_mode` re-exports every item, so its callers are unchanged.

use std::net::IpAddr;
use std::time::Duration;

/// The SPARQL ceilings a public caller's queries get (lower than the
/// server's; `sparql_admission::effective_query_limits` takes the smaller).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SparqlCeiling {
    pub timeout: Duration,
    pub max_rows: usize,
}

/// Who a public request is from, set by `public_mode::public_mode_middleware` for the
/// handler it runs (a task-local: what the handler awaits sees it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicRequest {
    /// `anon:<hash>`: the visitor, when the request carries no account token.
    pub visitor_id: String,
    pub ip: IpAddr,
    /// True when it carries a (JWT-shaped) account token instead.
    pub account_token: bool,
    pub sparql: SparqlCeiling,
}

tokio::task_local! {
    pub static PUBLIC_REQUEST: PublicRequest;
}

/// The public caller of the request this task serves, if it is one.
pub fn current_public_request() -> Option<PublicRequest> {
    PUBLIC_REQUEST.try_with(Clone::clone).ok()
}

/// The lower SPARQL ceiling of a public caller (`None` for everyone else).
pub fn current_sparql_ceiling() -> Option<SparqlCeiling> {
    PUBLIC_REQUEST.try_with(|request| request.sparql).ok()
}

/// Run `future` as a public request (a service's MCP call made for a public
/// caller through a delegation token gets the same SPARQL ceilings).
pub async fn as_public_request<F: std::future::Future>(
    request: PublicRequest,
    future: F,
) -> F::Output {
    PUBLIC_REQUEST.scope(request, future).await
}

//! SPIKE (local door): a local gardend answers the hosted address shapes, so a
//! client needs only a base address and a credential.
//!
//!   /o/{owner}/g/{graph}/{rest}   `{rest}` as served today, bound to `{graph}`
//!   POST /o/{owner}/g/{graph}/activate   200 `ready:true` for a graph that exists
//!   POST /control/mcp             `list_graphs` in the hosted control shape
//!   GET  /me/capabilities         what a local engine is
//!
//! A prefixed request is authenticated first (the same credentials as
//! everywhere: header bearer, `bearer.<token>` subprotocol, Access login),
//! then a wrong owner (the only owner is [`LOCAL_OWNER`]) or a graph that does
//! not exist is 404. Each handler still checks its own scopes. Never in a
//! hosted cell ([`door_enabled`]): there [`door_prefix`] passes every request
//! through and the routes are not mounted.
//! `/graphs` (loopback_graph_routes) is the older hosted-shape REST family: it
//! lists and creates graphs at the root and is reachable here unprefixed, as
//! before; under a prefix it is a profile-wide route and refused.

use crate::{
    loopback_http::{authorized_loopback_caller, loopback_error, LoopbackPrincipal},
    loopback_state::LoopbackState,
    mcp_rpc_protocol::{mcp_error, mcp_success, McpRpcRequest},
};
use axum::{
    extract::{Extension, MatchedPath, Request, State},
    http::{HeaderMap, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;

/// The one owner of every graph on a local gardend.
pub(crate) const LOCAL_OWNER: &str = "user:owner";

/// The door is for a local gardend only: never in a hosted cell, bound
/// (registry-verified owner graph) or legacy (`GARDEN_CELL_GRAPH_ID` /
/// `GARDEN_CELL_ID` without a binding). Behind a gateway the prefix is the
/// gateway's, and these routes must not appear.
pub(crate) fn door_enabled(state: &LoopbackState) -> bool {
    !state.cell_graph.is_enabled()
        && std::env::var_os("GARDEN_CELL_GRAPH_ID").is_none()
        && std::env::var_os("GARDEN_CELL_ID").is_none()
}

/// The graph a request's `/o/{owner}/g/{graph}` prefix named.
#[derive(Clone, Debug)]
pub(crate) struct DoorGraph(pub(crate) String);

pub(super) fn door_router() -> Router<Arc<LoopbackState>> {
    Router::new()
        .route("/activate", post(activate))
        .route("/control/mcp", post(control_mcp))
        .route("/me/capabilities", get(me_capabilities))
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "ok": false, "code": "graph_not_found", "error": "graph not found" })),
    )
        .into_response()
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `/o/{owner}/g/{graph}/{rest}` → (owner, graph, `/{rest}`).
fn split_prefix(path: &str) -> Option<(String, String, String)> {
    let rest = path.strip_prefix("/o/")?;
    let (owner, rest) = rest.split_once('/')?;
    let rest = rest.strip_prefix("g/")?;
    let (graph, rest) = match rest.split_once('/') {
        Some((graph, rest)) => (graph, format!("/{rest}")),
        None => (rest, "/".to_string()),
    };
    let graph = percent_decode(graph)?;
    if graph.is_empty() {
        return None;
    }
    Some((percent_decode(owner)?, graph, rest))
}

/// The request's credential as a loopback route would see it: the header
/// bearer, else a WebSocket's `bearer.<token>` subprotocol moved into an
/// `Authorization` header (the socket routes accept it there too).
fn authenticate(headers: &HeaderMap, state: &LoopbackState) -> Result<(), Response> {
    if crate::loopback_http::bearer_token(headers).is_none() {
        let offered = headers
            .get("sec-websocket-protocol")
            .and_then(|value| value.to_str().ok())
            .and_then(|protocols| {
                protocols
                    .split(',')
                    .map(str::trim)
                    .find_map(|entry| entry.strip_prefix("bearer."))
            });
        if let Some(token) = offered {
            let mut with_bearer = headers.clone();
            if let Ok(value) = axum::http::HeaderValue::from_str(&format!("Bearer {token}")) {
                with_bearer.insert(axum::http::header::AUTHORIZATION, value);
                return authorized_loopback_caller(&with_bearer, state, &[]).map(|_| ());
            }
        }
    }
    authorized_loopback_caller(headers, state, &[]).map(|_| ())
}

/// Outside the router (it must run before route matching): authenticate,
/// refuse a wrong owner or a missing graph, strip the prefix, remember the
/// graph for the request.
pub(crate) async fn door_prefix(
    State((enabled, state)): State<(bool, Arc<LoopbackState>)>,
    mut request: Request,
    next: Next,
) -> Response {
    if !enabled || !request.uri().path().starts_with("/o/") {
        return next.run(request).await;
    }
    if let Err(response) = authenticate(request.headers(), &state) {
        return response;
    }
    let Some((owner, graph, rest)) = split_prefix(request.uri().path()) else {
        return not_found();
    };
    if owner != LOCAL_OWNER {
        return not_found();
    }
    match local_graph_ids(&state) {
        Ok(graphs) if graphs.iter().any(|(id, _)| *id == graph) => {}
        Ok(_) => return not_found(),
        Err(error) => return loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
    let path_and_query = match request.uri().query() {
        Some(query) => format!("{rest}?{query}"),
        None => rest,
    };
    let Ok(uri) = Uri::builder().path_and_query(path_and_query).build() else {
        return not_found();
    };
    *request.uri_mut() = uri;
    request.extensions_mut().insert(DoorGraph(graph));
    next.run(request).await
}

/// Inside the router (after matching): a prefixed REST request reaches only
/// its graph (`CellGraphBoundary::authorize_door_rest`).
pub(crate) async fn door_bound_rest(
    State(state): State<Arc<LoopbackState>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(DoorGraph(graph)) = request.extensions().get::<DoorGraph>().cloned() else {
        return next.run(request).await;
    };
    let Some(matched) = request.extensions().get::<MatchedPath>().cloned() else {
        return next.run(request).await;
    };
    if matched.as_str() == "/activate" {
        return next.run(request).await;
    }
    if matched.as_str() == "/control/mcp" || matched.as_str() == "/me/capabilities" {
        return not_found();
    }
    // A local service under a bound address: profile-wide in a cell (and
    // still refused there), but on a local gardend the proxy binds a
    // `/g/{graph}/...` service path to that graph itself
    // (`loopback_service_routes::graph_scoped_path`), so the door lets it
    // through when that graph is the address's, with the bare route's own
    // scopes checked by its handler.
    if matches!(
        matched.as_str(),
        "/services/{service_id}" | "/services/{service_id}/{*path}"
    ) {
        return match service_path_graph(request.uri().path()) {
            Some(inner) if inner == graph => next.run(request).await,
            Some(_) => loopback_error(
                StatusCode::FORBIDDEN,
                &format!(
                    "this address is bound to the graph \"{graph}\"; the service path names another graph"
                ),
            ),
            None => loopback_error(
                StatusCode::FORBIDDEN,
                &format!(
                    "under an address bound to the graph \"{graph}\" the service path must name it: /services/{{service}}/g/{graph}/..."
                ),
            ),
        };
    }
    match state.cell_graph.authorize_door_rest(
        &graph,
        request.method(),
        matched.as_str(),
        request.uri().path(),
    ) {
        Ok(()) => next.run(request).await,
        Err(error) => error.http_response(),
    }
}

/// The graph a service path names: `/services/{id}/g/{graph}[/...]`.
fn service_path_graph(path: &str) -> Option<String> {
    let mut segments = path.trim_start_matches('/').split('/');
    if segments.next() != Some("services") {
        return None;
    }
    segments.next()?;
    if segments.next() != Some("g") {
        return None;
    }
    segments
        .next()
        .and_then(percent_decode)
        .filter(|graph| !graph.is_empty())
}

fn local_graph_ids(state: &LoopbackState) -> Result<Vec<(String, String)>, String> {
    crate::graph_service::list_graphs_service(&state.app)
        .map(|graphs| {
            graphs
                .into_iter()
                .map(|graph| (graph.graph_id, graph.title))
                .collect()
        })
        .map_err(|error| error.to_string())
}

async fn activate(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    door: Option<Extension<DoorGraph>>,
) -> Response {
    let Some(Extension(DoorGraph(graph))) = door else {
        return not_found();
    };
    if let Err(response) = authorized_loopback_caller(&headers, &state, &["graphs.read"]) {
        return response;
    }
    match local_graph_ids(&state) {
        Ok(graphs) if graphs.iter().any(|(id, _)| *id == graph) => Json(json!({
            "ready": true,
            "status": "ready",
            "phase": "ready",
            "owner": LOCAL_OWNER,
            "graphId": graph,
        }))
        .into_response(),
        Ok(_) => not_found(),
        Err(error) => loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

/// The hosted control plane's `list_graphs`, for this profile: one row per
/// graph, all owned by [`LOCAL_OWNER`], all active.
async fn control_mcp(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Json(request): Json<McpRpcRequest>,
) -> Response {
    let caller = match authorized_loopback_caller(&headers, &state, &["mcp.tools.read"]) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The control plane lists the whole profile: never for a public visitor
    // or a local service (whose tokens are bound to one graph).
    if caller.is_public() || matches!(caller.principal, LoopbackPrincipal::LocalService { .. }) {
        return loopback_error(StatusCode::FORBIDDEN, "the control plane is the owner's");
    }
    let id = request.id.clone();
    let response = match request.method.as_str() {
        "initialize" => mcp_success(
            id,
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "sophia-local-control", "version": env!("CARGO_PKG_VERSION") },
            }),
        ),
        "tools/list" => mcp_success(
            id,
            json!({ "tools": [{
                "name": "list_graphs",
                "description": "List the graphs on this Sophia (all owned by user:owner, all active).",
                "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            }] }),
        ),
        "tools/call" => match request.params.get("name").and_then(Value::as_str) {
            Some("list_graphs") if !caller.holds("graphs.read") => {
                mcp_error(id, -32003, "list_graphs needs the graphs.read scope")
            }
            Some("list_graphs") => match local_graph_ids(&state) {
                Ok(graphs) => {
                    let rows: Vec<Value> = graphs
                        .into_iter()
                        .map(|(graph_id, title)| {
                            json!({
                                "owner": LOCAL_OWNER,
                                "ownerPrincipal": LOCAL_OWNER,
                                "graphId": graph_id,
                                "title": title,
                                "role": "owner",
                                "lifecycleState": "active",
                            })
                        })
                        .collect();
                    let rows = Value::Array(rows);
                    mcp_success(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": rows.to_string() }],
                            "structuredContent": rows,
                            "isError": false,
                        }),
                    )
                }
                Err(error) => mcp_error(id, -32000, error),
            },
            other => mcp_error(
                id,
                -32601,
                format!(
                    "unknown control tool {}: a local Sophia has list_graphs only",
                    other.unwrap_or("(none)")
                ),
            ),
        },
        other => mcp_error(id, -32601, format!("unknown MCP method {other}")),
    };
    Json(response).into_response()
}

async fn me_capabilities(State(state): State<Arc<LoopbackState>>, headers: HeaderMap) -> Response {
    if let Err(response) = authorized_loopback_caller(&headers, &state, &[]) {
        return response;
    }
    (
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(json!({
            "schema": "sophia.me.capabilities.v1",
            "subject": LOCAL_OWNER,
            "capabilities": { "phanesControl": false },
            "engine": {
                "kind": "local",
                "version": env!("CARGO_PKG_VERSION"),
                "owners": [LOCAL_OWNER],
                "wakes": false,
                "tiers": false,
                "login": "Authorization: Bearer <the profile key (gardend url) or a token from gardend token create>",
            },
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::split_prefix;

    #[test]
    fn the_prefix_splits_and_decodes() {
        assert_eq!(
            split_prefix("/o/user%3Aowner/g/notes/mcp"),
            Some(("user:owner".into(), "notes".into(), "/mcp".into()))
        );
        assert_eq!(
            split_prefix("/o/user:owner/g/notes/hocuspocus/workspace/notes"),
            Some((
                "user:owner".into(),
                "notes".into(),
                "/hocuspocus/workspace/notes".into()
            ))
        );
        assert_eq!(
            split_prefix("/o/user:owner/g/notes"),
            Some(("user:owner".into(), "notes".into(), "/".into()))
        );
        assert_eq!(split_prefix("/o/user:owner/g/"), None);
        assert_eq!(split_prefix("/o/user:owner/x/notes/mcp"), None);
        assert_eq!(split_prefix("/o/user%zz/g/notes/mcp"), None);
    }

    #[test]
    fn a_service_path_names_its_graph() {
        use super::service_path_graph;
        assert_eq!(
            service_path_graph("/services/vehicle/g/notes/sessions").as_deref(),
            Some("notes")
        );
        assert_eq!(
            service_path_graph("/services/vehicle/g/notes").as_deref(),
            Some("notes")
        );
        assert_eq!(service_path_graph("/services/vehicle/sessions"), None);
        assert_eq!(service_path_graph("/services/vehicle"), None);
        assert_eq!(service_path_graph("/services/vehicle/g/"), None);
    }

    #[test]
    fn a_prefixed_rest_request_reaches_only_its_graph() {
        use axum::http::Method;
        let local = crate::cell_graph_boundary::CellGraphBoundary::for_test(None);
        let check = |method: Method, matched: &str, actual: &str| {
            local
                .authorize_door_rest("notes", &method, matched, actual)
                .is_ok()
        };
        assert!(check(Method::POST, "/mcp", "/mcp"));
        assert!(check(
            Method::GET,
            "/documents/{graph_id}/{document_id}",
            "/documents/notes/d1"
        ));
        assert!(!check(
            Method::GET,
            "/documents/{graph_id}/{document_id}",
            "/documents/other/d1"
        ));
        assert!(check(
            Method::GET,
            "/hocuspocus/workspace/{graph_id}",
            "/hocuspocus/workspace/notes"
        ));
        assert!(!check(
            Method::GET,
            "/hocuspocus/workspace/{graph_id}",
            "/hocuspocus/workspace/other"
        ));
        assert!(!check(Method::GET, "/graphs", "/graphs"), "profile-wide");
        assert!(!check(Method::GET, "/no/such/route", "/no/such/route"));
    }
}

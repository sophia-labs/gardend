//! The session door: a chat thread as one agent session in Sophia Compute,
//! reached under a graph address (Compute's `docs/agent-session-contract.md`,
//! sections 9 and 10).
//!
//! A closed list of bare routes, each bound to the graph its path names (the
//! door maps `/o/{owner}/g/{graph}/agent-sessions...` onto them):
//!
//! | route | Compute |
//! |---|---|
//! | `POST /g/{graph}/agent-sessions` | `POST /api/agent-sessions` (create or continue) |
//! | `GET /g/{graph}/agent-sessions/thread` | `GET /api/agent-sessions/thread` (the lookup) |
//! | `GET /g/{graph}/agent-sessions/{id}` | `GET /api/agent-sessions/{id}` |
//! | `GET /g/{graph}/agent-sessions/{id}/events` | the event stream (JSON or SSE) |
//! | `GET, POST /g/{graph}/agent-sessions/{id}/commands` | its commands |
//! | `POST /g/{graph}/agent-sessions/{id}/commands/{command}/cancel` | one queued command's cancel |
//!
//! Only the profile owner, or a caller holding `sessions.drive` whose graphs
//! include the route's, may use them. The engine pins who calls and where:
//! the acting user is the owner (a consented service acts for the owner), the
//! graph is the route's, the role is `owner`, and the proof of the owner
//! (`x-sophia-human-delegation`, the secret gardend gave this Compute spawn)
//! goes with every request. It never sends a trigger adapter or a delegation
//! token for `/mcp`, and a caller's own copies of every identity header are
//! dropped. A body or query naming another graph is refused. What passes
//! through: the JSON body, the query, `Accept`, `Content-Type`,
//! `Last-Event-ID` and `Prefer`; the answer streams back as it arrives.

use crate::{
    local_service_host::CHOREOGRAPH_SERVICE_ID,
    loopback_http::{
        authorized_loopback_caller, loopback_error, loopback_error_coded, LoopbackCaller,
        LoopbackPrincipal,
    },
    loopback_service_routes::{
        local_service_client, service_not_ready, service_transport_failure, service_unreachable,
        upstream_response, GRAPH_OWNER,
    },
    loopback_state::LoopbackState,
    loopback_token_grants::SESSIONS_DRIVE_SCOPE,
};
use axum::{
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
    routing::{get, post},
    Router,
};
use serde_json::Value;
use std::sync::Arc;

/// The bare routes (also the door's list of graph-in-path routes).
pub(crate) const SESSION_ROUTES: [&str; 5] = [
    "/g/{graph_id}/agent-sessions",
    "/g/{graph_id}/agent-sessions/thread",
    "/g/{graph_id}/agent-sessions/{session_id}",
    "/g/{graph_id}/agent-sessions/{session_id}/events",
    "/g/{graph_id}/agent-sessions/{session_id}/commands",
];
pub(crate) const SESSION_COMMAND_CANCEL_ROUTE: &str =
    "/g/{graph_id}/agent-sessions/{session_id}/commands/{command_id}/cancel";

/// Whether a matched route is one of the session door's.
pub(crate) fn is_session_route(matched: &str) -> bool {
    SESSION_ROUTES.contains(&matched) || matched == SESSION_COMMAND_CANCEL_ROUTE
}

/// The request headers the door passes on; every other header is dropped.
const PASSED_HEADERS: [&str; 4] = ["accept", "content-type", "last-event-id", "prefer"];

pub(crate) const HUMAN_DELEGATION_HEADER: &str = "x-sophia-human-delegation";

/// The door's own refusal codes, none of them a code Compute's session
/// routes use. Compute's own answers pass through unchanged.
/// 403: the caller is not the owner and holds no `sessions.drive` for the graph.
pub(crate) const SESSIONS_GRANT_REQUIRED_CODE: &str = "sessions_grant_required";
/// 403: the body or query names a graph other than the route's.
pub(crate) const DOOR_GRAPH_MISMATCH_CODE: &str = "door_graph_mismatch";
/// 400: a session or command id the door does not forward, or a body that is not JSON.
pub(crate) const DOOR_REQUEST_INVALID_CODE: &str = "door_request_invalid";

pub(crate) fn loopback_session_door_router() -> Router<Arc<LoopbackState>> {
    Router::new()
        .route(SESSION_ROUTES[0], post(create_or_continue))
        .route(SESSION_ROUTES[1], get(thread_lookup))
        .route(SESSION_ROUTES[2], get(session_read))
        .route(SESSION_ROUTES[3], get(session_events))
        .route(
            SESSION_ROUTES[4],
            get(session_commands).post(session_commands),
        )
        .route(SESSION_COMMAND_CANCEL_ROUTE, post(command_cancel))
}

async fn create_or_continue(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path(graph_id): Path<String>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    forward(
        state,
        headers,
        Method::POST,
        graph_id,
        "/api/agent-sessions".into(),
        query,
        body,
    )
    .await
}

async fn thread_lookup(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path(graph_id): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let path = "/api/agent-sessions/thread".to_string();
    forward(
        state,
        headers,
        Method::GET,
        graph_id,
        path,
        query,
        Bytes::new(),
    )
    .await
}

async fn session_read(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path((graph_id, session_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(session) = session_segment(&session_id) else {
        return bad_id("session");
    };
    let path = format!("/api/agent-sessions/{session}");
    forward(
        state,
        headers,
        Method::GET,
        graph_id,
        path,
        query,
        Bytes::new(),
    )
    .await
}

async fn session_events(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path((graph_id, session_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(session) = session_segment(&session_id) else {
        return bad_id("session");
    };
    let path = format!("/api/agent-sessions/{session}/events");
    forward(
        state,
        headers,
        Method::GET,
        graph_id,
        path,
        query,
        Bytes::new(),
    )
    .await
}

async fn session_commands(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    Path((graph_id, session_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    let Some(session) = session_segment(&session_id) else {
        return bad_id("session");
    };
    let path = format!("/api/agent-sessions/{session}/commands");
    forward(state, headers, method, graph_id, path, query, body).await
}

async fn command_cancel(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path((graph_id, session_id, command_id)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    let Some(session) = session_segment(&session_id) else {
        return bad_id("session");
    };
    let Some(command) = caller_id_segment(&command_id) else {
        return bad_id("command");
    };
    let path = format!("/api/agent-sessions/{session}/commands/{command}/cancel");
    forward(state, headers, Method::POST, graph_id, path, query, body).await
}

fn bad_id(what: &str) -> Response {
    loopback_error_coded(
        StatusCode::BAD_REQUEST,
        &format!("the {what} id is not one Compute mints or accepts"),
        Some(DOOR_REQUEST_INVALID_CODE),
    )
}

/// A session id as Compute mints them (`ags_` and hex), or any id of the same
/// alphabet: letters, digits, `_` and `-`, at most 128.
fn session_segment(id: &str) -> Option<String> {
    (!id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')))
    .then(|| id.to_string())
}

/// A caller-minted id (contract section 1: 1 to 256 characters, no
/// whitespace or control characters), percent-encoded as one path segment.
fn caller_id_segment(id: &str) -> Option<String> {
    if id.is_empty()
        || id.chars().count() > 256
        || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let mut out = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(out)
}

/// Who may use the door: the profile owner, or a caller holding
/// `sessions.drive` whose token reaches the graph.
fn admits(caller: &LoopbackCaller, graph_id: &str) -> Result<(), Response> {
    if matches!(caller.principal, LoopbackPrincipal::Owner)
        || (caller.holds(SESSIONS_DRIVE_SCOPE) && caller.reaches_graph(graph_id))
    {
        return Ok(());
    }
    Err(sessions_grant_required(graph_id))
}

/// The door's refusal of a caller that may not drive sessions on this graph:
/// not the owner, and no `sessions.drive` for it.
pub(crate) fn sessions_grant_required(graph_id: &str) -> Response {
    loopback_error_coded(
        StatusCode::FORBIDDEN,
        &format!("driving agent sessions on the graph {graph_id} needs the owner, or a token holding sessions.drive for it (the grapevine-sessions grant)"),
        Some(SESSIONS_GRANT_REQUIRED_CODE),
    )
}

/// A query naming a graph other than the route's is refused; anything else
/// passes as sent.
fn query_names_other_graph(query: Option<&str>, graph_id: &str) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(key, value)| key == "graphId" && value != graph_id)
    })
}

/// A JSON body naming a graph other than the route's is refused.
fn body_names_other_graph(body: &[u8], graph_id: &str) -> Result<bool, &'static str> {
    if body.is_empty() {
        return Ok(false);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| "the request body must be JSON")?;
    Ok(match value.get("graphId") {
        None | Some(Value::Null) => false,
        Some(Value::String(named)) => named != graph_id,
        Some(_) => true,
    })
}

fn graph_binding_mismatch(graph_id: &str) -> Response {
    loopback_error_coded(
        StatusCode::FORBIDDEN,
        &format!(
            "this address is bound to the graph \"{graph_id}\"; the request names another graph"
        ),
        Some(DOOR_GRAPH_MISMATCH_CODE),
    )
}

async fn forward(
    state: Arc<LoopbackState>,
    headers: HeaderMap,
    method: Method,
    graph_id: String,
    upstream_path: String,
    query: Option<String>,
    body: Bytes,
) -> Response {
    let caller = match authorized_loopback_caller(&headers, &state, &[]) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(response) = admits(&caller, &graph_id) {
        return response;
    }
    match crate::graph_service::list_graphs_service(&state.app) {
        Ok(graphs) if graphs.iter().any(|graph| graph.graph_id == graph_id) => {}
        Ok(_) => {
            return loopback_error_coded(
                StatusCode::NOT_FOUND,
                "graph not found",
                Some("graph_not_found"),
            )
        }
        Err(error) => return loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
    if query_names_other_graph(query.as_deref(), &graph_id) {
        return graph_binding_mismatch(&graph_id);
    }
    match body_names_other_graph(&body, &graph_id) {
        Ok(false) => {}
        Ok(true) => return graph_binding_mismatch(&graph_id),
        Err(why) => {
            return loopback_error_coded(
                StatusCode::BAD_REQUEST,
                why,
                Some(DOOR_REQUEST_INVALID_CODE),
            )
        }
    }
    let Ok(target) = state.services.target(CHOREOGRAPH_SERVICE_ID) else {
        return service_unreachable(&state, CHOREOGRAPH_SERVICE_ID);
    };
    let Some(human_delegation) = target.human_delegation.clone() else {
        return service_not_ready(CHOREOGRAPH_SERVICE_ID);
    };
    let base = target.base_url.trim_end_matches('/');
    let url = match query.as_deref().filter(|query| !query.is_empty()) {
        Some(query) => format!("{base}{upstream_path}?{query}"),
        None => format!("{base}{upstream_path}"),
    };
    let client = match local_service_client() {
        Ok(client) => client,
        Err(error) => return loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    };
    let mut request = client.request(method, &url);
    for (name, value) in headers.iter() {
        if PASSED_HEADERS.contains(&name.as_str()) {
            request = request.header(name, value);
        }
    }
    request = request
        .header("X-Internal-Service", target.internal_secret)
        .header("X-User-ID", "owner")
        .header("x-sophia-caller-role", "owner")
        .header("x-graph-id", &graph_id)
        .header("x-graph-owner", GRAPH_OWNER)
        .header("x-sophia-graph-role", "owner")
        .header(HUMAN_DELEGATION_HEADER, human_delegation);
    match request.body(body).send().await {
        Ok(response) => upstream_response(response),
        Err(error) => service_transport_failure(&state, CHOREOGRAPH_SERVICE_ID, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_graph_names_are_checked() {
        assert_eq!(
            session_segment("ags_0123abcd").as_deref(),
            Some("ags_0123abcd")
        );
        for bad in ["", "a/b", "..", "a b", "a%2f", "ags?x"] {
            assert!(session_segment(bad).is_none(), "{bad}");
        }
        assert_eq!(
            caller_id_segment("$ev:1/x").as_deref(),
            Some("%24ev%3A1%2Fx")
        );
        assert!(caller_id_segment("a b").is_none());
        assert!(query_names_other_graph(
            Some("threadKey=t&graphId=other"),
            "g"
        ));
        assert!(!query_names_other_graph(Some("threadKey=t&graphId=g"), "g"));
        assert!(!query_names_other_graph(None, "g"));
        assert_eq!(body_names_other_graph(br#"{"graphId":"x"}"#, "g"), Ok(true));
        assert_eq!(
            body_names_other_graph(br#"{"graphId":"g"}"#, "g"),
            Ok(false)
        );
        assert_eq!(body_names_other_graph(br#"{"graphId":7}"#, "g"), Ok(true));
        assert_eq!(body_names_other_graph(b"", "g"), Ok(false));
        assert!(body_names_other_graph(b"not json", "g").is_err());
        for route in SESSION_ROUTES {
            assert!(is_session_route(route));
        }
        assert!(is_session_route(SESSION_COMMAND_CANCEL_ROUTE));
        assert!(!is_session_route(
            "/g/{graph_id}/agent-sessions/{session_id}/document-ops"
        ));
    }
}

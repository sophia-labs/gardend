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
    loopback_http::{
        authorized_loopback_caller, loopback_error, LoopbackCaller, LoopbackPrincipal,
    },
    loopback_state::LoopbackState,
    mcp_rpc_protocol::{mcp_error, mcp_error_with_data, mcp_success, McpRpcRequest},
};
use axum::{
    extract::{Extension, MatchedPath, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;

/// The one owner of every graph on a local gardend.
pub const LOCAL_OWNER: &str = "user:owner";

/// The door is for a local gardend only: never in a hosted cell, bound
/// (registry-verified owner graph) or legacy (`GARDEN_CELL_GRAPH_ID` /
/// `GARDEN_CELL_ID` without a binding). Behind a gateway the prefix is the
/// gateway's, and these routes must not appear.
pub fn door_enabled(state: &LoopbackState) -> bool {
    !state.cell_graph.is_enabled()
        && std::env::var_os("GARDEN_CELL_GRAPH_ID").is_none()
        && std::env::var_os("GARDEN_CELL_ID").is_none()
}

/// The graph a request's `/o/{owner}/g/{graph}` prefix named.
#[derive(Clone, Debug)]
pub struct DoorGraph(pub String);

pub fn door_router() -> Router<Arc<LoopbackState>> {
    Router::new()
        .route("/activate", post(activate))
        .route("/control/mcp", post(control_mcp))
        .route("/me/capabilities", get(me_capabilities))
        .route("/me/conversations", get(old_conversations))
        .route("/me/conversations/{conversation_id}", get(old_conversation))
        .route(
            "/me/conversations/{conversation_id}/revisions/{revision_id}/messages",
            get(old_conversation_messages),
        )
        .route("/me/api-keys", get(list_api_keys).post(mint_api_key))
        .route(
            "/me/api-keys/{key_id}",
            axum::routing::delete(revoke_api_key),
        )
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
/// The bare route a bound address stands for when the bare one names its
/// graph in the path rather than taking it from the prefix: a graph
/// operation, `/operations/{id}/invoke` under `/o/{owner}/g/{graph}`, is the
/// bare `/g/{graph}/operations/{id}/invoke`. (A hosted gateway forwards the
/// prefix's rest to the cell as is, and a cell serves no such route: this is
/// a local gardend's.)
fn graph_route_under_door(path: &str, rest: String) -> String {
    let is_invoke = rest
        .strip_prefix("/operations/")
        .and_then(|tail| tail.strip_suffix("/invoke"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'));
    // The session door (`loopback_session_door`): `/agent-sessions...` under
    // `/o/{owner}/g/{graph}` is the bare `/g/{graph}/agent-sessions...`.
    let is_session = rest == "/agent-sessions" || rest.starts_with("/agent-sessions/");
    if !is_invoke && !is_session {
        return rest;
    }
    // The graph segment as it arrived (still encoded), so the bare route
    // decodes it exactly as the prefix did.
    let raw_graph = path
        .strip_prefix("/o/")
        .and_then(|tail| tail.split_once('/'))
        .and_then(|(_, tail)| tail.strip_prefix("g/"))
        .and_then(|tail| tail.split('/').next())
        .unwrap_or_default();
    format!("/g/{raw_graph}{rest}")
}

use crate::loopback_session_door::is_session_route;

const GRAPH_OPERATION_ROUTE: &str = "/g/{graph_id}/operations/{operation_id}/invoke";

/// These routes bind their graph in the path and have no hosted grant.
/// The local door enforces graph equality and the token's graph set. Each
/// handler also authenticates the required capability.
fn is_local_graph_path(matched: &str) -> bool {
    matched == GRAPH_OPERATION_ROUTE
        || matched == crate::loopback_sparql_protocol::ROUTE
        || matched == crate::loopback_sparql_protocol::DATA_ROUTE
        || is_session_route(matched)
}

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
pub fn authenticate(
    headers: &HeaderMap,
    state: &LoopbackState,
) -> Result<LoopbackCaller, Response> {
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
                return authorized_loopback_caller(&with_bearer, state, &[]);
            }
        }
    }
    authorized_loopback_caller(headers, state, &[])
}

/// The 403 for a token limited to some graphs that names another.
pub fn beyond_token_graphs(graphs: &[String], what: &str) -> Response {
    loopback_error(
        StatusCode::FORBIDDEN,
        &format!(
            "this token is limited to the graphs {}; {what}",
            graphs.join(", ")
        ),
    )
}

/// Outside the router (it must run before route matching): authenticate,
/// refuse a wrong owner or a missing graph, strip the prefix, remember the
/// graph for the request.
pub async fn door_prefix(
    State((enabled, state)): State<(bool, Arc<LoopbackState>)>,
    mut request: Request,
    next: Next,
) -> Response {
    if !enabled || !request.uri().path().starts_with("/o/") {
        return next.run(request).await;
    }
    let caller = match authenticate(request.headers(), &state) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Some((owner, graph, rest)) = split_prefix(request.uri().path()) else {
        return not_found();
    };
    let rest = graph_route_under_door(request.uri().path(), rest);
    if owner != LOCAL_OWNER {
        return not_found();
    }
    if let Some(graphs) = caller.graphs.as_deref() {
        if !caller.reaches_graph(&graph) {
            // The session door names its own refusal, so a chat edge can tell
            // it from Compute's (`loopback_session_door`).
            if rest.contains("/agent-sessions") && rest.starts_with("/g/") {
                return crate::loopback_session_door::sessions_grant_required(&graph);
            }
            return beyond_token_graphs(graphs, &format!("it may not reach \"{graph}\""));
        }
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

/// Inside the router (after matching), on a local gardend: a prefixed REST
/// request reaches only its graph (`CellGraphBoundary::authorize_door_rest`),
/// and a token limited to some graphs (`gardend token create --graph`)
/// reaches only those, on a prefixed or a bare route alike.
pub async fn door_bound_rest(
    State(state): State<Arc<LoopbackState>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(matched) = request.extensions().get::<MatchedPath>().cloned() else {
        return next.run(request).await;
    };
    let matched = matched.as_str();
    if let Some(DoorGraph(graph)) = request.extensions().get::<DoorGraph>().cloned() {
        if let Err(response) = door_rest(&state, &graph, &request, matched) {
            return response;
        }
    }
    // Only a credential that resolves can carry a graph list; anything else
    // is the handler's to refuse, as before.
    let limited = authenticate(request.headers(), &state)
        .ok()
        .and_then(|caller| caller.graphs);
    if let Some(graphs) = limited {
        if let Err(response) = token_graphs_rest(&state, &graphs, &request, matched) {
            return response;
        }
    }
    next.run(request).await
}

/// The routes that answer for a caller's own reach rather than one graph:
/// MCP and the control plane bind or filter by the token's graphs themselves.
const SELF_LIMITING_ROUTES: [&str; 5] = [
    "/mcp",
    "/control/mcp",
    "/me/capabilities",
    "/me/api-keys",
    "/me/api-keys/{key_id}",
];

fn is_service_route(matched: &str) -> bool {
    matches!(
        matched,
        "/services/{service_id}" | "/services/{service_id}/{*path}"
    )
}

fn door_rest(
    state: &LoopbackState,
    graph: &str,
    request: &Request,
    matched: &str,
) -> Result<(), Response> {
    if matched == "/activate" {
        return Ok(());
    }
    if matches!(
        matched,
        "/control/mcp"
            | "/me/capabilities"
            | "/me/api-keys"
            | "/me/api-keys/{key_id}"
            | "/me/conversations"
            | "/me/conversations/{conversation_id}"
            | "/me/conversations/{conversation_id}/revisions/{revision_id}/messages"
    ) {
        return Err(not_found());
    }
    // A local service under a bound address: profile-wide in a cell (and
    // still refused there), but on a local gardend the proxy binds a
    // `/g/{graph}/...` service path to that graph itself
    // (`loopback_service_routes::graph_scoped_path`), so the door lets it
    // through when that graph is the address's, with the bare route's own
    // scopes checked by its handler.
    if is_service_route(matched) {
        return match service_path_graph(request.uri().path()) {
            Some(inner) if inner == graph => Ok(()),
            Some(_) => Err(loopback_error(
                StatusCode::FORBIDDEN,
                &format!(
                    "this address is bound to the graph \"{graph}\"; the service path names another graph"
                ),
            )),
            None => Err(loopback_error(
                StatusCode::FORBIDDEN,
                &format!(
                    "under an address bound to the graph \"{graph}\" the service path must name it: /services/{{service}}/g/{graph}/..."
                ),
            )),
        };
    }
    if is_local_graph_path(matched) {
        let named =
            crate::cell_graph_boundary::path_parameter(matched, request.uri().path(), "{graph_id}");
        return match named {
            Some(named) if percent_decode(named).as_deref() == Some(graph) => Ok(()),
            _ => Err(loopback_error(
                StatusCode::FORBIDDEN,
                &format!(
                    "this address is bound to the graph \"{graph}\"; the route names another graph"
                ),
            )),
        };
    }
    // A route whose graph is in its body (SPARQL, RDF load/dump, search):
    // `CellGraphJson` binds the body to this graph and refuses one naming
    // another; the bare route's scopes are checked by its handler.
    if state
        .cell_graph
        .is_body_graph_route(request.method(), matched)
    {
        return Ok(());
    }
    state
        .cell_graph
        .authorize_door_rest(graph, request.method(), matched, request.uri().path())
        .map_err(|error| error.http_response())
}

/// A limited token on any route: the graph the route names must be one of
/// its graphs, through the same policy the door uses for one graph.
fn token_graphs_rest(
    state: &LoopbackState,
    graphs: &[String],
    request: &Request,
    matched: &str,
) -> Result<(), Response> {
    if SELF_LIMITING_ROUTES.contains(&matched) || matched == "/activate" || matched == "/health" {
        return Ok(());
    }
    let path = request.uri().path();
    if is_service_route(matched) {
        return match service_path_graph(path) {
            Some(graph) if graphs.contains(&graph) => Ok(()),
            Some(graph) => Err(beyond_token_graphs(
                graphs,
                &format!("it may not reach \"{graph}\""),
            )),
            None => Err(beyond_token_graphs(
                graphs,
                "a service path must name one of them: /services/{service}/g/{graph}/...",
            )),
        };
    }
    // Under an address the door already held the graph to the token's
    // graphs, and `CellGraphJson` binds a body route's graph to it.
    if request.extensions().get::<DoorGraph>().is_some()
        && state
            .cell_graph
            .is_body_graph_route(request.method(), matched)
    {
        return Ok(());
    }
    let named = crate::cell_graph_boundary::path_parameter(matched, path, "{graph_id}");
    if let Some(graph) = named {
        if !graphs.iter().any(|allowed| allowed == graph) {
            if is_session_route(matched) {
                return Err(crate::loopback_session_door::sessions_grant_required(graph));
            }
            return Err(beyond_token_graphs(
                graphs,
                &format!("it may not reach \"{graph}\""),
            ));
        }
        if is_local_graph_path(matched) {
            return Ok(());
        }
    }
    let bound = named
        .map(str::to_string)
        .unwrap_or_else(|| graphs[0].clone());
    state
        .cell_graph
        .authorize_door_rest(&bound, request.method(), matched, path)
        .map_err(|_| {
            beyond_token_graphs(
                graphs,
                &format!("{} {matched} reaches beyond them", request.method()),
            )
        })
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

/// A local caller's role on a graph, in the hosted words.
fn caller_role(caller: &LoopbackCaller) -> &'static str {
    if matches!(caller.principal, LoopbackPrincipal::Owner) || caller.holds("graphs.write") {
        "owner"
    } else if caller.holds("documents.write.crdt") {
        "editor"
    } else {
        "viewer"
    }
}

/// What a caller holds, beside its role (which says only what it may do to
/// documents): the grant profile its scopes are exactly (`grapevine`:
/// RDF updates and Operations, no document writes; `member`; ...), `owner`
/// for the profile's own key, else `custom`.
fn caller_grant(caller: &LoopbackCaller) -> String {
    if matches!(caller.principal, LoopbackPrincipal::Owner) {
        return "owner".to_string();
    }
    let held: std::collections::BTreeSet<&str> = caller.scopes.iter().map(String::as_str).collect();
    crate::loopback_token_grants::session_all_token_grant()
        .grant_profiles
        .into_iter()
        .find(|profile| {
            profile
                .scopes
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                == held
        })
        .map(|profile| profile.id.to_string())
        .unwrap_or_else(|| "custom".to_string())
}

/// One control-plane row: the hosted `list_graphs` shape, plus the graph's
/// bound address on this engine.
fn control_row(caller: &LoopbackCaller, graph_id: &str, title: &str) -> Value {
    json!({
        "owner": LOCAL_OWNER,
        "ownerPrincipal": LOCAL_OWNER,
        "graphId": graph_id,
        "title": title,
        "role": caller_role(caller),
        "grant": caller_grant(caller),
        "lifecycleState": "active",
        "address": format!("/o/{LOCAL_OWNER}/g/{graph_id}"),
    })
}

fn tool_result(value: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": value.to_string() }],
        "structuredContent": value,
        "isError": false,
    })
}

fn control_tools() -> Value {
    let mut tools = json!({ "tools": [
        {
            "name": "list_graphs",
            "description": "List the graphs on this Sophia that this credential reaches (all owned by user:owner, all active).",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
        },
        {
            "name": "create_graph",
            "description": "Create a graph on this Sophia (needs graphs.write). Answers its row, with its bound address.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "graphId": { "type": "string" },
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                },
                "required": ["title"],
                "additionalProperties": false,
            },
        },
        {
            "name": "backup_graph",
            "description": "Owner only: write a consistent copy of one graph's folder while the engine runs (writes to that graph wait meanwhile). Placed under its id in a home's graphs/, the copy is that graph. Default place: <profile>/backups/<graphId>/<time>/<graphId>; `dir` names a new folder instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "graphId": { "type": "string" },
                    "dir": { "type": "string", "description": "An absolute path that does not exist yet." },
                },
                "required": ["graphId"],
                "additionalProperties": false,
            },
        },
        {
            "name": "duplicate_graph_from_folder",
            "description": "Owner only: a new graph in this home from a graph folder that is not one of its graphs (a backup_graph copy, an archive), so a backup can be restored beside the live graph it came from. The folder is only read. Carries every document and the restore points (restorable in the new graph); preserveCreatedAt keeps the folder's creation time. Refuses a relative path, a folder without graph.json or without its store, a folder under this home's graphs/, and an id that exists here.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder": { "type": "string", "description": "An absolute path to a graph folder (holding graph.json and store.oxigraph)." },
                    "newGraphId": { "type": "string" },
                    "title": { "type": "string", "description": "Default: \"Copy of\" the folder's title." },
                    "preserveCreatedAt": { "type": "boolean" },
                },
                "required": ["folder", "newGraphId"],
                "additionalProperties": false,
            },
        },
        {
            "name": "graph_info",
            "description": "One graph: owner, this credential's role, state and bound address.",
            "inputSchema": {
                "type": "object",
                "properties": { "graphId": { "type": "string" } },
                "required": ["graphId"],
                "additionalProperties": false,
            },
        },
    ] });
    #[cfg(not(feature = "desktop"))]
    if let Some(Value::Array(list)) = tools.get_mut("tools") {
        list.extend(crate::loopback_service_settings::tool_schemas());
        list.extend(crate::model_keys_tools::tool_schemas());
        list.push(crate::example_graph::tool_schema());
        list.push(json!({
            "name": "edit_picture",
            "description": "Redraw a picture as `prompt` asks, with this Sophia's own model key, which is not answered (needs artifacts.write). Takes and answers a data URL; nothing is saved.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "imageDataUrl": { "type": "string" },
                    "prompt": { "type": "string" },
                },
                "required": ["imageDataUrl", "prompt"],
                "additionalProperties": false,
            },
        }));
    }
    tools
}

/// The hosted control plane, for this profile: `list_graphs`, `create_graph`
/// and `graph_info`, in the hosted shapes (`structuredContent` rows with
/// `owner`, `graphId`, `lifecycleState`, and the bound `address`). No delete.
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
    // or a local service, unless the service's token is limited to named
    // graphs (a consented grant), when it sees only those, as any
    // graph-limited token does.
    if caller.is_public()
        || (matches!(caller.principal, LoopbackPrincipal::LocalService { .. })
            && caller.graphs.is_none())
    {
        return loopback_error(StatusCode::FORBIDDEN, "the control plane is the owner's");
    }
    let id = request.id.clone();
    let arguments = request
        .params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let response = match request.method.as_str() {
        "initialize" => mcp_success(
            id,
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "sophia-local-control", "version": env!("CARGO_PKG_VERSION") },
            }),
        ),
        "tools/list" => mcp_success(id, control_tools()),
        "tools/call" => match request.params.get("name").and_then(Value::as_str) {
            Some("list_graphs" | "graph_info") if !caller.holds("graphs.read") => {
                mcp_error(id, -32003, "this needs the graphs.read scope")
            }
            Some("list_graphs") => match local_graph_ids(&state) {
                Ok(graphs) => {
                    let rows: Vec<Value> = graphs
                        .into_iter()
                        .filter(|(graph_id, _)| caller.reaches_graph(graph_id))
                        .map(|(graph_id, title)| control_row(&caller, &graph_id, &title))
                        .collect();
                    mcp_success(id, tool_result(Value::Array(rows)))
                }
                Err(error) => mcp_error(id, -32000, error),
            },
            Some("graph_info") => {
                let graph_id = arguments
                    .get("graphId")
                    .or_else(|| arguments.get("graph_id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match local_graph_ids(&state) {
                    Ok(graphs) => match graphs
                        .iter()
                        .find(|(id, _)| id == graph_id && caller.reaches_graph(id))
                    {
                        Some((graph_id, title)) => {
                            mcp_success(id, tool_result(control_row(&caller, graph_id, title)))
                        }
                        None => mcp_error(id, -32004, format!("no graph {graph_id:?} here")),
                    },
                    Err(error) => mcp_error(id, -32000, error),
                }
            }
            Some("backup_graph") if !matches!(caller.principal, LoopbackPrincipal::Owner) => {
                mcp_error(id, -32003, "backup_graph is the owner's (the profile key)")
            }
            Some("backup_graph") => {
                let graph_id = arguments
                    .get("graphId")
                    .or_else(|| arguments.get("graph_id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let dir = arguments.get("dir").and_then(Value::as_str).map(std::path::PathBuf::from);
                match dir {
                    Some(dir) if !dir.is_absolute() => {
                        mcp_error(id, -32602, "backup_graph: dir must be an absolute path")
                    }
                    dir => match crate::graph_backup::backup_graph_running(&state.app, &graph_id, dir)
                        .await
                    {
                        Ok(result) => mcp_success(id, tool_result(result)),
                        Err(error) => mcp_error(id, -32000, error),
                    },
                }
            }
            Some("duplicate_graph_from_folder")
                if !matches!(caller.principal, LoopbackPrincipal::Owner) =>
            {
                mcp_error_with_data(
                    id,
                    -32003,
                    "duplicate_graph_from_folder is the owner's (the profile key)",
                    Some(json!({ "reason": "not_owner" })),
                )
            }
            Some("duplicate_graph_from_folder") => {
                let text = |key: &str| {
                    arguments
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::to_string)
                };
                let options = crate::graph_duplicate_service::DuplicateOptions {
                    preserve_created_at: arguments
                        .get("preserveCreatedAt")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                match crate::graph_duplicate_service::duplicate_graph_from_folder(
                    state.app.clone(),
                    std::path::PathBuf::from(text("folder").unwrap_or_default()),
                    text("newGraphId").unwrap_or_default(),
                    text("title"),
                    options,
                )
                .await
                {
                    Ok(result) => mcp_success(id, tool_result(result)),
                    Err(error) => mcp_error_with_data(
                        id,
                        if error.reason == "failed" { -32000 } else { -32602 },
                        format!("duplicate_graph_from_folder: {}", error.message),
                        Some(json!({ "reason": error.reason })),
                    ),
                }
            }
            #[cfg(not(feature = "desktop"))]
            Some(name)
                if (crate::loopback_service_settings::TOOL_NAMES.contains(&name)
                    || crate::model_keys_tools::TOOL_NAMES.contains(&name)
                    || name == "create_example_graph")
                    && !matches!(caller.principal, LoopbackPrincipal::Owner) =>
            {
                mcp_error_with_data(
                    id,
                    -32003,
                    format!("{name} is the owner's (the profile key)"),
                    Some(json!({ "reason": "not_owner" })),
                )
            }
            #[cfg(not(feature = "desktop"))]
            Some(name) if crate::loopback_service_settings::TOOL_NAMES.contains(&name) => {
                match crate::loopback_service_settings::call(&state, name, &arguments) {
                    Ok(result) => mcp_success(id, tool_result(result)),
                    Err(error) => mcp_error_with_data(
                        id,
                        error.code,
                        format!("{name}: {}", error.message),
                        Some(json!({ "reason": error.reason })),
                    ),
                }
            }
            #[cfg(not(feature = "desktop"))]
            Some(name) if crate::model_keys_tools::TOOL_NAMES.contains(&name) => {
                match crate::model_keys_tools::call(&state, name, &arguments) {
                    Ok(result) => mcp_success(id, tool_result(result)),
                    Err(error) => mcp_error_with_data(
                        id,
                        error.code,
                        format!("{name}: {}", error.message),
                        Some(json!({ "reason": error.reason })),
                    ),
                }
            }
            #[cfg(not(feature = "desktop"))]
            Some("create_example_graph") => {
                match crate::example_graph::create(&state).await {
                    Ok((graph_id, title)) => {
                        mcp_success(id, tool_result(control_row(&caller, &graph_id, &title)))
                    }
                    Err(error) => mcp_error_with_data(
                        id,
                        error.code,
                        format!("create_example_graph: {}", error.message),
                        Some(json!({ "reason": error.reason })),
                    ),
                }
            }
            // What `edit_artifact_image` asks of a caller, for the picture on the page rather than the stored one.
            Some("edit_picture") if !caller.holds("artifacts.write") => {
                mcp_error(id, -32003, "edit_picture needs the artifacts.write scope")
            }
            Some("edit_picture") => {
                let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or_default();
                match crate::artifact_mcp_service::edit_picture(
                    &state.app,
                    text("imageDataUrl"),
                    text("prompt"),
                )
                .await
                {
                    Ok(image) => mcp_success(id, tool_result(json!({ "imageDataUrl": image }))),
                    Err(error) => {
                        let reason = error.code().unwrap_or("failed");
                        mcp_error_with_data(
                            id,
                            -32000,
                            error.message(),
                            Some(json!({ "reason": reason })),
                        )
                    }
                }
            }
            Some("create_graph") if !caller.holds("graphs.write") => {
                mcp_error(id, -32003, "create_graph needs the graphs.write scope")
            }
            Some("create_graph") if caller.graphs.is_some() => mcp_error(
                id,
                -32003,
                "a token limited to some graphs cannot create graphs",
            ),
            Some("create_graph") => {
                match serde_json::from_value::<crate::graph_service::CreateGraphInput>(arguments) {
                    Err(error) => mcp_error(id, -32602, format!("create_graph arguments: {error}")),
                    Ok(input) => {
                        match crate::graph_service::create_graph_service_async(&state.app, input)
                            .await
                        {
                            Ok(graph) => mcp_success(
                                id,
                                tool_result(control_row(&caller, &graph.graph_id, &graph.title)),
                            ),
                            Err(error) => mcp_error(id, -32000, error.message()),
                        }
                    }
                }
            }
            other => mcp_error(
                id,
                -32601,
                format!(
                    "unknown control tool {}: a local Sophia has list_graphs, create_graph, graph_info, backup_graph, duplicate_graph_from_folder, edit_picture, create_example_graph, the model_key tools and the service_* settings tools",
                    other.unwrap_or("(none)")
                ),
            ),
        },
        other => mcp_error(id, -32601, format!("unknown MCP method {other}")),
    };
    Json(response).into_response()
}

async fn me_capabilities(State(state): State<Arc<LoopbackState>>, headers: HeaderMap) -> Response {
    let caller = match authorized_loopback_caller(&headers, &state, &[]) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let graphs: Vec<String> = local_graph_ids(&state)
        .unwrap_or_default()
        .into_iter()
        .map(|(graph_id, _)| graph_id)
        .filter(|graph_id| caller.reaches_graph(graph_id))
        .collect();
    (
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(json!({
            "schema": "sophia.me.capabilities.v1",
            "subject": LOCAL_OWNER,
            "capabilities": { "phanesControl": false },
            "role": caller_role(&caller),
            "grant": caller_grant(&caller),
            "graphs": graphs,
            "graphsLimited": caller.graphs.is_some(),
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

/// `/me/conversations`: the old desktop app's chats, to read, for the owner's key alone (`old_chats`).
fn old_chat_folders(
    headers: &HeaderMap,
    state: &LoopbackState,
) -> Result<Vec<std::path::PathBuf>, Response> {
    let caller = authorized_loopback_caller(headers, state, &[])?;
    if !matches!(caller.principal, LoopbackPrincipal::Owner) {
        return Err(loopback_error(
            StatusCode::FORBIDDEN,
            "the older app's chats are the owner's (the profile key)",
        ));
    }
    crate::profile_paths::profile_dir(&state.app)
        .map(|dir| crate::old_chats::folders(&dir))
        .map_err(|error| loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error))
}

fn private_json(value: Value) -> Response {
    (
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(value),
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct OldChatPage {
    after: Option<String>,
    cursor: Option<usize>,
    limit: Option<usize>,
}

async fn old_conversations(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Query(page): Query<OldChatPage>,
) -> Response {
    let folders = match old_chat_folders(&headers, &state) {
        Ok(folders) => folders,
        Err(response) => return response,
    };
    let limit = page.limit.unwrap_or(crate::old_chats::MAX_PAGE);
    match crate::old_chats::catalogue(&folders, page.after.as_deref(), limit) {
        Ok(list) => private_json(list),
        // What the gateway says of a cursor that no longer stands, which the page answers by starting again.
        Err(error) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": error, "code": "conversation_archive_cursor_expired" })),
        )
            .into_response(),
    }
}

async fn old_conversation(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path(conversation_id): Path<String>,
) -> Response {
    match old_chat_folders(&headers, &state) {
        Ok(folders) => {
            match crate::old_chats::conversation(&folders, &conversation_id, LOCAL_OWNER) {
                Some(found) => private_json(found),
                None => not_found(),
            }
        }
        Err(response) => response,
    }
}

async fn old_conversation_messages(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path((conversation_id, revision_id)): Path<(String, String)>,
    Query(page): Query<OldChatPage>,
) -> Response {
    match old_chat_folders(&headers, &state) {
        Ok(folders) => match crate::old_chats::messages(
            &folders,
            &conversation_id,
            &revision_id,
            page.cursor.unwrap_or(0),
            page.limit.unwrap_or(crate::old_chats::MAX_PAGE),
        ) {
            Some(found) => private_json(found),
            None => not_found(),
        },
        Err(response) => response,
    }
}

/// `/me/api-keys`: the profile's client tokens (the store `gardend token`
/// uses), for the owner key or a token holding the token scopes.
fn api_keys_caller(
    headers: &HeaderMap,
    state: &LoopbackState,
    scope: &str,
) -> Result<LoopbackCaller, Response> {
    let caller = authorized_loopback_caller(headers, state, &[])?;
    if matches!(caller.principal, LoopbackPrincipal::Owner)
        || (matches!(caller.principal, LoopbackPrincipal::ClientToken { .. })
            && caller.holds("loopback.tokens.write")
            && caller.holds(scope))
    {
        Ok(caller)
    } else {
        Err(loopback_error(
            StatusCode::FORBIDDEN,
            &format!(
                "api keys are the owner's: this needs the owner key, or a token holding {}",
                if scope == "loopback.tokens.write" {
                    scope.to_string()
                } else {
                    format!("loopback.tokens.write and {scope}")
                }
            ),
        ))
    }
}

fn token_store_dir(state: &LoopbackState) -> Result<std::path::PathBuf, Response> {
    crate::profile_paths::profile_dir(&state.app)
        .map_err(|error| loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error))
}

fn api_key_row(summary: &crate::loopback_client_token_types::LoopbackClientTokenSummary) -> Value {
    json!({
        "id": summary.token_id,
        "label": summary.label,
        "grant": summary.grant_profile_id,
        "graphs": summary.graphs,
        "expiresAt": summary.expires_at,
        "createdAt": summary.created_at,
        "revokedAt": summary.revoked_at,
        "active": summary.active,
    })
}

async fn list_api_keys(State(state): State<Arc<LoopbackState>>, headers: HeaderMap) -> Response {
    if let Err(response) = api_keys_caller(&headers, &state, "loopback.tokens.read") {
        return response;
    }
    let dir = match token_store_dir(&state) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    match crate::loopback_client_token_service::list_client_tokens_in(&dir) {
        Ok(tokens) => Json(json!({ "keys": tokens.iter().map(api_key_row).collect::<Vec<_>>() }))
            .into_response(),
        Err(error) => loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MintApiKey {
    label: Option<String>,
    grant: Option<String>,
    graphs: Option<Vec<String>>,
    /// A duration: `90s`, `10m`, `12h`, `30d`.
    expires: Option<String>,
}

async fn mint_api_key(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Json(body): Json<MintApiKey>,
) -> Response {
    let caller = match api_keys_caller(&headers, &state, "loopback.tokens.write") {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let grant = body.grant.unwrap_or_else(|| "read-only".to_string());
    // A key never reaches further than the credential that mints it.
    let scopes = crate::loopback_token_grants::grant_profile_scopes(&grant);
    if scopes.is_empty() {
        return loopback_error(StatusCode::BAD_REQUEST, &format!("unknown grant {grant:?}"));
    }
    if let Some(missing) = scopes.iter().find(|scope| !caller.holds(scope)) {
        return loopback_error(
            StatusCode::FORBIDDEN,
            &format!("the grant {grant} holds {missing}, which this credential does not"),
        );
    }
    let graphs = match (&caller.graphs, body.graphs) {
        (None, graphs) => graphs,
        (Some(own), None) => Some(own.clone()),
        (Some(own), Some(asked)) => {
            if let Some(beyond) = asked.iter().find(|graph| !own.contains(graph)) {
                return beyond_token_graphs(
                    own,
                    &format!("a key for \"{beyond}\" would reach beyond them"),
                );
            }
            Some(asked)
        }
    };
    let expires_in_seconds = match body
        .expires
        .as_deref()
        .map(crate::duration_text::parse_duration_seconds)
        .transpose()
    {
        Ok(seconds) => seconds,
        Err(error) => return loopback_error(StatusCode::BAD_REQUEST, &error),
    };
    let dir = match token_store_dir(&state) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    match crate::loopback_client_token_service::create_limited_client_token_in(
        &dir,
        crate::loopback_client_token_types::CreateLoopbackClientTokenInput {
            label: body.label,
            grant_profile_id: Some(grant),
            scopes: None,
            expires_in_days: None,
        },
        crate::loopback_client_token_service::TokenLimits {
            graphs,
            expires_in_seconds,
        },
        "me-api-keys",
    ) {
        Ok(created) => {
            let mut row = api_key_row(&created.record);
            row["secret"] = json!(created.token);
            (StatusCode::CREATED, Json(row)).into_response()
        }
        Err(error) => loopback_error(StatusCode::BAD_REQUEST, &error),
    }
}

async fn revoke_api_key(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    axum::extract::Path(key_id): axum::extract::Path<String>,
) -> Response {
    if let Err(response) = api_keys_caller(&headers, &state, "loopback.tokens.delete") {
        return response;
    }
    let dir = match token_store_dir(&state) {
        Ok(dir) => dir,
        Err(response) => return response,
    };
    match crate::loopback_client_token_service::revoke_client_token_in(
        &dir,
        crate::loopback_client_token_types::RevokeLoopbackClientTokenInput { token_id: key_id },
        "me-api-keys",
    ) {
        Ok(summary) => Json(api_key_row(&summary)).into_response(),
        Err(error) if error.contains("not found") => {
            loopback_error(StatusCode::NOT_FOUND, "no such api key")
        }
        Err(error) => loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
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
        // Body routes are bound by `CellGraphJson`, not refused, under the door;
        // the CRDT operation route keeps its refusal.
        for route in ["/api/sparql/query", "/api/sparql/update", "/api/rdf/dump"] {
            assert!(local.is_body_graph_route(&Method::POST, route), "{route}");
        }
        assert!(!local.is_body_graph_route(&Method::POST, "/api/crdt/operations"));
        assert!(!local.is_body_graph_route(&Method::POST, "/mcp"));
    }

    #[test]
    fn a_graph_operation_under_an_address_is_the_bare_route_for_its_graph() {
        use super::graph_route_under_door;
        let rest = |path: &str| {
            let (_, _, rest) = split_prefix(path).unwrap();
            graph_route_under_door(path, rest)
        };
        assert_eq!(
            rest("/o/user:owner/g/grapevine/operations/grapevine.respond/invoke"),
            "/g/grapevine/operations/grapevine.respond/invoke"
        );
        assert_eq!(
            rest("/o/user%3Aowner/g/my%2Dgraph/operations/op/invoke"),
            "/g/my%2Dgraph/operations/op/invoke"
        );
        // Anything else is left as it was.
        assert_eq!(rest("/o/user:owner/g/notes/mcp"), "/mcp");
        assert_eq!(
            rest("/o/user:owner/g/notes/operations//invoke"),
            "/operations//invoke"
        );
        assert_eq!(
            rest("/o/user:owner/g/notes/operations/a/b/invoke"),
            "/operations/a/b/invoke"
        );
        assert_eq!(
            rest("/o/user:owner/g/notes/g/notes/operations/op/invoke"),
            "/g/notes/operations/op/invoke"
        );
    }
}

use crate::{
    emporium::openapi_emit::{open_api_store, read_api_operation},
    local_service_host::{
        Delegation, LocalServiceHealth, LocalServiceHost, LocalServiceState, LocalServiceStatus,
        MemberAccess, CHOREOGRAPH_SERVICE_ID, DELEGATED_TOKEN_HEADER, KG_ULTRA_SERVICE_ID,
    },
    loopback_http::{
        authorized_loopback_caller, loopback_caller, loopback_error, loopback_error_coded,
        loopback_result, require_loopback_scope, LoopbackCaller, LoopbackPrincipal,
    },
    loopback_state::LoopbackState,
    loopback_token_grants::{grant_profile_scopes, MEMBER_GRANT_PROFILE},
    workflow_run_mcp::resolve_executable_workflow,
};
use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, Path, Query, State},
    http::{header, HeaderMap, HeaderName, Method, StatusCode},
    response::Response,
    routing::{any, get, post},
    Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

const SERVICES_READ_SCOPE: &str = "services.read";
const SERVICES_MANAGE_SCOPE: &str = "services.manage";
const SERVICES_PROXY_SCOPE: &str = "services.proxy";
const OPERATIONS_INVOKE_SCOPE: &str = "operations.invoke";
/// The proxy's 503 when a service cannot start on this computer (it lacks
/// what the service's `service.json` requires); its message is the reason.
pub const SERVICE_UNAVAILABLE_CODE: &str = "service_unavailable";

/// Choreograph's canonical invocation face (`choreograph.invocation-envelope.v1`).
const CHOREOGRAPH_INVOCATIONS_PATH: &str = "/api/invocations";
pub const INVOCATION_ENVELOPE_SCHEMA: &str = "choreograph.invocation-envelope.v1";
/// The one workflow a member may start through the proxy: the workspace chat.
pub const WORKSPACE_CHAT_WORKFLOW: &str = "workspace-chat-v1";
/// The headers gardend mints on every request it proxies to a local service,
/// which the service may believe together with its per-spawn secret (and
/// only then); a caller's own copies never pass:
/// - `x-internal-service`: the per-spawn secret (`MNEMOSYNE_INTERNAL_SERVICE_SECRET`);
/// - `x-user-id`: who calls (`LoopbackPrincipal::user_id`);
/// - `x-sophia-caller-role`: `owner`, `editor` or `viewer`, from the caller's grant;
/// - `x-graph-id`, `x-graph-owner` and `x-sophia-graph-role`: the graph a
///   request names, its owner ([`GRAPH_OWNER`]) and the caller's role on it,
///   where gardend knows the graph: a Choreograph invocation, and for any
///   other service a graph-scoped path ([`graph_scoped_path`]). Choreograph
///   refuses a role without its graph.
/// - `x-sophia-delegated-token`: with the graph, to a service whose manifest
///   says `"delegateCaller": true`, a token for gardend's `/mcp` that acts for
///   this caller on this graph only ([`delegated_scopes`]).
const CALLER_ROLE_HEADER: &str = "x-sophia-caller-role";
const GRAPH_ID_HEADER: &str = "x-graph-id";
const GRAPH_OWNER_HEADER: &str = "x-graph-owner";
const GRAPH_ROLE_HEADER: &str = "x-sophia-graph-role";
/// Public mode: `anonymous` (a visitor) or `account` (a Sophia account); absent
/// for every other caller.
const CALLER_KIND_HEADER: &str = "x-sophia-caller-kind";
const ACCOUNT_EMAIL_HEADER: &str = "x-sophia-account-email";
const ACCOUNT_EMAIL_VERIFIED_HEADER: &str = "x-sophia-account-email-verified";
/// Public mode: every public graph, a comma list (a public caller's delegation
/// reads them all).
const PUBLIC_GRAPHS_HEADER: &str = "x-sophia-public-graphs";
/// W6: `<graph>/<folder>`, where a signed-in account may write (its fence).
const WRITE_FENCE_HEADER: &str = "x-sophia-write-fence";
/// W6: the account's public id (`acct-…`), what its documents carry.
const VISITOR_ACCOUNT_HEADER: &str = "x-sophia-visitor-account";
/// Who owns every graph of a gardend: the profile's owner, the identity the
/// master key is minted as (`X-User-ID: owner`). A member or an Access login
/// acts on the owner's graph with its own `actorRef`, as an editor acts on a
/// hosted owner's graph.
pub const GRAPH_OWNER: &str = "user:owner";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalServiceLogsQuery {
    tail: Option<usize>,
}

pub fn loopback_service_router() -> Router<Arc<LoopbackState>> {
    Router::new()
        .route(
            "/api/services/{service_id}/status",
            get(loopback_local_service_status),
        )
        .route(
            "/api/services/{service_id}/start",
            post(loopback_local_service_start),
        )
        .route(
            "/api/services/{service_id}/stop",
            post(loopback_local_service_stop),
        )
        .route(
            "/api/services/{service_id}/logs",
            get(loopback_local_service_logs),
        )
        .route("/api/choreograph/status", get(loopback_choreograph_status))
        .route("/api/choreograph/start", post(loopback_choreograph_start))
        .route("/api/choreograph/stop", post(loopback_choreograph_stop))
        .route("/api/choreograph/logs", get(loopback_choreograph_logs))
        .route("/api/kg-ultra/status", get(loopback_kg_ultra_status))
        .route("/api/kg-ultra/start", post(loopback_kg_ultra_start))
        .route("/api/kg-ultra/stop", post(loopback_kg_ultra_stop))
        .route("/api/kg-ultra/logs", get(loopback_kg_ultra_logs))
        .route(
            "/services/{service_id}",
            any(loopback_local_service_proxy_root),
        )
        .route(
            "/services/{service_id}/{*path}",
            any(loopback_local_service_proxy),
        )
        .route(
            "/workflows/runs",
            get(loopback_choreograph_workflow_list).post(loopback_choreograph_workflow_run),
        )
        .route(
            "/workflows/runs/{run_id}",
            get(loopback_choreograph_workflow_detail),
        )
        .route(
            "/workflows/runs/{run_id}/events",
            get(loopback_choreograph_workflow_events),
        )
        .route(
            "/g/{graph_id}/operations/{operation_id}/invoke",
            post(loopback_invoke_graph_operation),
        )
        .merge(crate::loopback_session_door::loopback_session_door_router())
        .route("/api/kg-ultra/intuition", post(loopback_kg_ultra_intuition))
        .route(
            "/api/kg-ultra/graph-intuition",
            post(loopback_kg_ultra_intuition),
        )
        .route(
            "/api/kg-ultra/link-predictions",
            post(loopback_kg_ultra_link_predictions),
        )
        .route(
            "/api/kg-ultra/graphs/{graph_id}/refresh",
            post(loopback_kg_ultra_graph_refresh),
        )
        .route(
            "/api/kg-ultra/graphs/{graph_id}/status",
            get(loopback_kg_ultra_graph_status),
        )
}

async fn loopback_local_service_status(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path(service_id): Path<String>,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_READ_SCOPE) {
        return response;
    }
    let mut status = state.services.status(&service_id, &state.app);
    attach_health(&state, &service_id, &mut status).await;
    loopback_result(Ok(status))
}

async fn loopback_choreograph_status(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_READ_SCOPE) {
        return response;
    }
    let mut status = state.services.status(CHOREOGRAPH_SERVICE_ID, &state.app);
    attach_health(&state, CHOREOGRAPH_SERVICE_ID, &mut status).await;
    loopback_result(Ok(status))
}

async fn loopback_kg_ultra_status(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_READ_SCOPE) {
        return response;
    }
    let mut status = state.services.status(KG_ULTRA_SERVICE_ID, &state.app);
    attach_health(&state, KG_ULTRA_SERVICE_ID, &mut status).await;
    loopback_result(Ok(status))
}

async fn loopback_local_service_start(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path(service_id): Path<String>,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_MANAGE_SCOPE) {
        return response;
    }
    start_service(&state.services, &state, &service_id)
}

async fn loopback_choreograph_start(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_MANAGE_SCOPE) {
        return response;
    }
    start_service(&state.services, &state, CHOREOGRAPH_SERVICE_ID)
}

async fn loopback_kg_ultra_start(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_MANAGE_SCOPE) {
        return response;
    }
    start_service(&state.services, &state, KG_ULTRA_SERVICE_ID)
}

async fn loopback_local_service_stop(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path(service_id): Path<String>,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_MANAGE_SCOPE) {
        return response;
    }
    loopback_result(state.services.stop(&service_id, &state.app))
}

async fn loopback_choreograph_stop(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_MANAGE_SCOPE) {
        return response;
    }
    loopback_result(state.services.stop(CHOREOGRAPH_SERVICE_ID, &state.app))
}

async fn loopback_kg_ultra_stop(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_MANAGE_SCOPE) {
        return response;
    }
    loopback_result(state.services.stop(KG_ULTRA_SERVICE_ID, &state.app))
}

async fn loopback_local_service_logs(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path(service_id): Path<String>,
    Query(query): Query<LocalServiceLogsQuery>,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_READ_SCOPE) {
        return response;
    }
    loopback_result(state.services.logs(&service_id, query.tail))
}

async fn loopback_choreograph_logs(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Query(query): Query<LocalServiceLogsQuery>,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_READ_SCOPE) {
        return response;
    }
    loopback_result(state.services.logs(CHOREOGRAPH_SERVICE_ID, query.tail))
}

async fn loopback_kg_ultra_logs(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Query(query): Query<LocalServiceLogsQuery>,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_READ_SCOPE) {
        return response;
    }
    loopback_result(state.services.logs(KG_ULTRA_SERVICE_ID, query.tail))
}

async fn loopback_local_service_proxy_root(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(service_id): Path<String>,
    body: Bytes,
) -> Response {
    proxy_service_path(state, headers, method, uri.query(), &service_id, "/", body).await
}

async fn loopback_local_service_proxy(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path((service_id, path)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let upstream_path = format!("/{path}");
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        &service_id,
        &upstream_path,
        body,
    )
    .await
}

async fn loopback_choreograph_workflow_run(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        CHOREOGRAPH_SERVICE_ID,
        "/api/workflows/run",
        body,
    )
    .await
}

async fn loopback_choreograph_workflow_list(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        CHOREOGRAPH_SERVICE_ID,
        "/api/workflows/runs",
        body,
    )
    .await
}

async fn loopback_choreograph_workflow_detail(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(run_id): Path<String>,
    body: Bytes,
) -> Response {
    let upstream_path = format!("/api/workflows/runs/{run_id}");
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        CHOREOGRAPH_SERVICE_ID,
        &upstream_path,
        body,
    )
    .await
}

async fn loopback_choreograph_workflow_events(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(run_id): Path<String>,
    body: Bytes,
) -> Response {
    let upstream_path = format!("/api/workflows/runs/{run_id}/events");
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        CHOREOGRAPH_SERVICE_ID,
        &upstream_path,
        body,
    )
    .await
}

/// Execute the graph-authored Meaningful Object behind one published Operation.
/// Resolution is exact and digest-pinned; `read_api_operation` fails closed on
/// duplicate operation/binding subjects before any sandbox is launched.
async fn loopback_invoke_graph_operation(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    Path((graph_id, operation_id)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, "rdf.query") {
        return response;
    }
    let caller = match loopback_caller(&headers, &state) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // A graph operation runs a workflow; with no sandbox around a local
    // Choreograph that is an admin's act, not a member's (members chat):
    // `services.manage` with `services.proxy`, as before, or
    // `operations.invoke` alone, which runs a graph's Operations without
    // being able to start or stop a service.
    if !caller.holds(OPERATIONS_INVOKE_SCOPE) {
        if let Err(response) = require_loopback_scope(&headers, &state, SERVICES_PROXY_SCOPE) {
            return response;
        }
        if !caller.holds(SERVICES_MANAGE_SCOPE) {
            return operation_error(
                StatusCode::FORBIDDEN,
                "admin_required",
                "running a graph operation needs an admin (services.manage) or operations.invoke; members may use chat",
            );
        }
    }
    let input = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(input) => input,
            Err(error) => {
                return operation_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    &format!("request body must be JSON: {error}"),
                )
            }
        }
    };
    let store = match open_api_store(&state.app, &graph_id) {
        Ok(store) => store,
        Err(error) => {
            return operation_error(
                StatusCode::NOT_FOUND,
                "graph_not_found",
                &format!("graph '{graph_id}': {error}"),
            )
        }
    };
    let operation = match read_api_operation(&store, &graph_id, &operation_id) {
        Ok(operation) => operation,
        Err(error) if error.starts_with("operation_not_found:") => {
            return operation_error(StatusCode::NOT_FOUND, "operation_not_found", &error)
        }
        Err(error) if error.contains("contested") => {
            return operation_error(StatusCode::CONFLICT, "contested_executable_binding", &error)
        }
        Err(error) => {
            return operation_error(StatusCode::CONFLICT, "operation_resolution_failed", &error)
        }
    };
    if operation.deprecated {
        return operation_error(
            StatusCode::GONE,
            "operation_deprecated",
            &format!("operation '{operation_id}' is deprecated"),
        );
    }
    let Some(binding) = operation.binding else {
        return operation_error(
            StatusCode::CONFLICT,
            "workflow_binding_incomplete",
            &format!("operation '{operation_id}' has no WorkflowBinding"),
        );
    };
    let Some(workflow_uri) = binding.workflow_uri.clone() else {
        return operation_error(
            StatusCode::CONFLICT,
            "workflow_binding_incomplete",
            "live invocation requires wf:bindsWorkflow",
        );
    };
    let Some(definition_digest) = binding.definition_digest.clone() else {
        return operation_error(
            StatusCode::CONFLICT,
            "workflow_binding_incomplete",
            "live invocation requires wf:definitionDigest",
        );
    };
    let definition = match resolve_executable_workflow(
        state.app.clone(),
        &graph_id,
        &workflow_uri,
        &binding.workflow_name,
        &definition_digest,
    )
    .await
    {
        Ok(definition) => definition,
        Err(error) => {
            let status = if error.code == "definition_digest_mismatch"
                || error.code == "contested_executable_binding"
            {
                StatusCode::CONFLICT
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            return operation_error(status, error.code, &error.message);
        }
    };

    let invocation_id = format!("inv-{}", Uuid::new_v4().simple());
    let user_id = caller.principal.user_id();
    let envelope = operation_invocation_envelope(
        &graph_id,
        &operation_id,
        &invocation_id,
        &binding,
        &definition,
        input,
        &user_id,
    );
    invoke_operation_upstream(&state, &headers, &envelope, &caller, &graph_id).await
}

/// Pure contract join between Garden's published executable face and
/// Choreograph's canonical ingress. Keeping this construction testable makes
/// the two independently-owned implementations disagree loudly at review time.
fn operation_invocation_envelope(
    graph_id: &str,
    operation_id: &str,
    invocation_id: &str,
    binding: &crate::emporium::openapi_emit::ApiBinding,
    definition: &crate::workflow_run_mcp::ExecutableWorkflowDefinition,
    input: Value,
    user_id: &str,
) -> Value {
    let execution = binding.execution_extension();
    let mut envelope = json!({
        "schema": "choreograph.invocation-envelope.v1",
        "invocationId": invocation_id,
        "target": {
            "workflowName": definition.workflow_name,
            "workflowUri": definition.workflow_uri,
            "definitionDigest": definition.definition_digest,
        },
        "input": input,
        "actorRef": actor_ref(user_id),
        "graph": { "ownerPrincipal": GRAPH_OWNER, "graphId": graph_id },
        "cause": {
            "kind": "http",
            "ref": format!("garden-operation:{operation_id}"),
        },
        // Transport extension: Choreograph verifies the source bytes against the
        // target digest. Program-controlled source executes only in its sandbox.
        "workflow_binding": {
            "name": binding.workflow_name,
            "workflowUri": definition.workflow_uri,
            "scriptSha256": definition.definition_digest,
            "executor": binding.executor,
            "execution": execution,
            "source": definition.source,
        },
    });
    if let Some(schema) = &binding.input_schema {
        envelope["workflow_binding"]["inputSchema"] = json!(schema);
    }
    if let Some(schema) = &binding.output_schema {
        envelope["workflow_binding"]["outputSchema"] = json!(schema);
    }
    envelope
}

async fn invoke_operation_upstream(
    state: &Arc<LoopbackState>,
    headers: &HeaderMap,
    envelope: &Value,
    caller: &LoopbackCaller,
    graph_id: &str,
) -> Response {
    let client = match local_service_client() {
        Ok(client) => client,
        Err(error) => {
            return operation_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "service_client_failed",
                &error,
            )
        }
    };
    let running = || {
        state
            .services
            .status(CHOREOGRAPH_SERVICE_ID, &state.app)
            .state
            == LocalServiceState::Running
    };
    // A refused connection never delivered the invocation, so it is sent
    // once more, a second later, when the supervisor still has Compute
    // running (it may have just restarted on a new port). Any other failure
    // is not retried here.
    let mut retried = false;
    let upstream = loop {
        let target = match state.services.target(CHOREOGRAPH_SERVICE_ID) {
            Ok(target) => target,
            Err(_) => return operation_unreachable(state, CHOREOGRAPH_SERVICE_ID),
        };
        let url = build_upstream_url(&target.base_url, "/api/invocations", None);
        let mut request = client
            .post(url)
            .header("Accept", "application/json")
            .header("X-Internal-Service", target.internal_secret)
            .header("X-User-ID", caller.principal.user_id())
            .header(CALLER_ROLE_HEADER, operation_role(caller))
            .header(GRAPH_ID_HEADER, graph_id)
            .header(GRAPH_OWNER_HEADER, GRAPH_OWNER)
            .header(GRAPH_ROLE_HEADER, operation_role(caller))
            .json(envelope);
        if let Some(prefer) = headers.get("prefer") {
            request = request.header("prefer", prefer);
        }
        match request.send().await {
            Ok(upstream) => break upstream,
            Err(error) if error.is_connect() && !retried && running() => {
                retried = true;
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(error) if error.is_connect() || !running() => {
                return operation_not_ready(CHOREOGRAPH_SERVICE_ID)
            }
            Err(error) => {
                return operation_error(
                    StatusCode::BAD_GATEWAY,
                    "invocation_transport_failed",
                    &format!("Sophia Compute did not answer: {}", error.without_url()),
                )
            }
        }
    };
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let bytes = match upstream.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            return operation_error(
                StatusCode::BAD_GATEWAY,
                "invocation_transport_failed",
                &format!("read Choreograph response: {}", error.without_url()),
            )
        }
    };
    if status != StatusCode::OK {
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| {
                operation_error(
                    StatusCode::BAD_GATEWAY,
                    "invocation_transport_failed",
                    "build upstream response",
                )
            });
    }
    let response = match serde_json::from_slice::<Value>(&bytes) {
        Ok(response) => response,
        Err(error) => {
            return operation_error(
                StatusCode::BAD_GATEWAY,
                "invalid_invocation_receipt",
                &format!("Choreograph returned invalid JSON: {error}"),
            )
        }
    };
    if response.pointer("/receipt/status").and_then(Value::as_str) == Some("failed") {
        // The receipt says only that a node failed; the run's own result
        // (`result`: the workflow's output, or the last step's) and `note`
        // say why. Passed on, bounded, as `error.cause`.
        let body = failure_body(&response);
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap_or_else(|_| {
                operation_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "execution_error",
                    "workflow execution failed",
                )
            });
    }
    let Some(result) = response.get("result") else {
        return operation_error(
            StatusCode::BAD_GATEWAY,
            "invalid_invocation_receipt",
            "synchronous Choreograph response omitted result",
        );
    };
    let serialized = match serde_json::to_vec(result) {
        Ok(serialized) => serialized,
        Err(error) => {
            return operation_error(
                StatusCode::BAD_GATEWAY,
                "invalid_invocation_receipt",
                &format!("serialize operation result: {error}"),
            )
        }
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(run_id) = response.get("runId").and_then(Value::as_str) {
        builder = builder.header("x-sophia-run-id", run_id);
    }
    if let Some(invocation_id) = response
        .pointer("/receipt/invocationId")
        .and_then(Value::as_str)
    {
        builder = builder.header("x-sophia-invocation-id", invocation_id);
    }
    builder.body(Body::from(serialized)).unwrap_or_else(|_| {
        operation_error(
            StatusCode::BAD_GATEWAY,
            "invalid_invocation_receipt",
            "build operation response",
        )
    })
}

/// The error body for a run Compute reports failed: the receipt's code, the
/// first line of its message, the run's cause and its id.
fn failure_body(response: &Value) -> Value {
    let message = response
        .pointer("/receipt/error/message")
        .and_then(Value::as_str)
        .and_then(first_line)
        .unwrap_or_else(|| "workflow execution failed".to_string());
    let mut body = json!({ "error": {
        "code": response
            .pointer("/receipt/error/code")
            .and_then(Value::as_str)
            .unwrap_or("execution_error"),
        "message": message,
    } });
    if let Some(cause) = failure_cause(response) {
        body["error"]["cause"] = cause;
    }
    if let Some(run_id) = response.get("runId").and_then(Value::as_str) {
        body["error"]["runId"] = json!(run_id);
    }
    body
}

/// The first non-empty line of a message, trimmed and bounded: the reason a
/// person can act on. What follows it (a stack trace, with the paths of the
/// machine the run happened on) is not passed on.
fn first_line(text: &str) -> Option<String> {
    const MAX_CHARS: usize = 500;
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(if line.chars().count() > MAX_CHARS {
        format!(
            "{}… (cut)",
            line.chars().take(MAX_CHARS).collect::<String>()
        )
    } else {
        line.to_string()
    })
}

/// What a failed run says about why, bounded: its `result`, the first line
/// of its `note`, and each step's state. A string longer than the bound is
/// cut, marked.
fn failure_cause(response: &Value) -> Option<Value> {
    const MAX_CHARS: usize = 2000;
    fn bounded(value: &Value) -> Value {
        match value {
            Value::String(text) if text.chars().count() > MAX_CHARS => Value::String(format!(
                "{}… (cut)",
                text.chars().take(MAX_CHARS).collect::<String>()
            )),
            Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
            other => {
                let text = other.to_string();
                if text.chars().count() > MAX_CHARS {
                    Value::String(format!(
                        "{}… (cut)",
                        text.chars().take(MAX_CHARS).collect::<String>()
                    ))
                } else {
                    other.clone()
                }
            }
        }
    }
    let mut cause = serde_json::Map::new();
    if let Some(value) = response.get("result").filter(|value| !value.is_null()) {
        cause.insert("result".to_string(), bounded(value));
    }
    match response.get("note") {
        Some(Value::String(note)) => {
            if let Some(line) = first_line(note) {
                cause.insert("note".to_string(), Value::String(line));
            }
        }
        Some(value) if !value.is_null() => {
            cause.insert("note".to_string(), bounded(value));
        }
        _ => {}
    }
    if let Some(agents) = response.get("agents").and_then(Value::as_array) {
        let steps: Vec<Value> = agents
            .iter()
            .take(20)
            .map(|agent| json!({ "label": agent.get("label"), "state": agent.get("state") }))
            .collect();
        if !steps.is_empty() {
            cause.insert("steps".to_string(), Value::Array(steps));
        }
    }
    (!cause.is_empty()).then_some(Value::Object(cause))
}

/// The invoke route's answer for a Compute gardend could not reach, in its
/// own error shape (`{"error": {"code", "message"}}`): not installed, not
/// runnable here, or not ready (503 with `Retry-After`).
fn operation_unreachable(state: &LoopbackState, service_id: &str) -> Response {
    if let Some(reason) = state.services.unavailable_reason(service_id) {
        return operation_error(
            StatusCode::SERVICE_UNAVAILABLE,
            SERVICE_UNAVAILABLE_CODE,
            &reason,
        );
    }
    if !state.services.configured(service_id, &state.app) {
        return operation_error(
            StatusCode::SERVICE_UNAVAILABLE,
            SERVICE_NOT_INSTALLED_CODE,
            &format!("the service {service_id} is not installed here"),
        );
    }
    operation_not_ready(service_id)
}

fn operation_not_ready(service_id: &str) -> Response {
    let mut response = operation_error(
        StatusCode::SERVICE_UNAVAILABLE,
        SERVICE_NOT_READY_CODE,
        &format!(
            "the service {service_id} is not ready yet (starting or restarting); try again shortly"
        ),
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("2"),
    );
    response
}

fn operation_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({ "error": { "code": code, "message": message } });
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| loopback_error(StatusCode::INTERNAL_SERVER_ERROR, message))
}

async fn loopback_kg_ultra_intuition(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        KG_ULTRA_SERVICE_ID,
        "/api/intuition",
        body,
    )
    .await
}

async fn loopback_kg_ultra_link_predictions(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        KG_ULTRA_SERVICE_ID,
        "/api/rank/link-predictions",
        body,
    )
    .await
}

async fn loopback_kg_ultra_graph_refresh(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(graph_id): Path<String>,
    body: Bytes,
) -> Response {
    let upstream_path = format!("/api/graphs/{graph_id}/refresh");
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        KG_ULTRA_SERVICE_ID,
        &upstream_path,
        body,
    )
    .await
}

async fn loopback_kg_ultra_graph_status(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    Path(graph_id): Path<String>,
    body: Bytes,
) -> Response {
    let upstream_path = format!("/api/graphs/{graph_id}/status");
    proxy_service_path(
        state,
        headers,
        method,
        uri.query(),
        KG_ULTRA_SERVICE_ID,
        &upstream_path,
        body,
    )
    .await
}

fn start_service(
    services: &Arc<LocalServiceHost>,
    state: &Arc<LoopbackState>,
    service_id: &str,
) -> Response {
    match services.start(service_id, &state.app, &state.manifest) {
        Ok(status) => loopback_result(Ok(status)),
        Err(error) if error.contains("unsupported local service") => {
            loopback_error(StatusCode::NOT_FOUND, &error)
        }
        Err(error) => loopback_error(StatusCode::BAD_REQUEST, &error),
    }
}

async fn attach_health(
    state: &Arc<LoopbackState>,
    service_id: &str,
    status: &mut LocalServiceStatus,
) {
    if !matches!(status.state, LocalServiceState::Running) {
        return;
    }
    let target = match state.services.target(service_id) {
        Ok(target) => target,
        Err(error) => {
            status.health = Some(LocalServiceHealth {
                ok: false,
                status_code: None,
                error: Some(error),
            });
            return;
        }
    };
    let client = match local_service_client() {
        Ok(client) => client,
        Err(error) => {
            status.health = Some(LocalServiceHealth {
                ok: false,
                status_code: None,
                error: Some(error),
            });
            return;
        }
    };
    let url = build_upstream_url(&target.base_url, &status.health_path, None);
    status.health = Some(match client.get(url).send().await {
        Ok(response) => LocalServiceHealth {
            ok: response.status().is_success(),
            status_code: Some(response.status().as_u16()),
            error: None,
        },
        Err(error) => LocalServiceHealth {
            ok: false,
            status_code: None,
            error: Some(error.to_string()),
        },
    });
}

async fn proxy_service_path(
    state: Arc<LoopbackState>,
    headers: HeaderMap,
    method: Method,
    query: Option<&str>,
    service_id: &str,
    upstream_path: &str,
    body: Bytes,
) -> Response {
    let caller = match authorized_loopback_caller(&headers, &state, &[SERVICES_PROXY_SCOPE]) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if let Err(why) = check_upstream_path(upstream_path) {
        return loopback_error(StatusCode::BAD_REQUEST, why);
    }
    // A public-mode visitor or account reaches only the services public.json
    // lists, and on a graph-scoped path only a public graph.
    if caller.is_public() {
        let public = state.self_host.public();
        if !public.is_some_and(|public| public.is_public_service(service_id)) {
            return loopback_error_coded(
                StatusCode::FORBIDDEN,
                "this service is not open to visitors",
                Some("public_read_only"),
            );
        }
        if let Ok(Some((graph_id, _))) = graph_scoped_path(upstream_path) {
            if !public.is_some_and(|public| public.is_public_graph(&graph_id)) {
                return crate::public_mode::graph_not_public();
            }
        }
    }
    let admin = caller.holds(SERVICES_MANAGE_SCOPE);
    if !admin {
        let access = state.services.member_access(service_id, &state.app);
        if let Err(why) = member_door(service_id, access, &method, upstream_path) {
            return loopback_error(StatusCode::FORBIDDEN, why);
        }
    }
    let user_id = caller.principal.user_id();
    let (body, graph_id, upstream_path) = if service_id == CHOREOGRAPH_SERVICE_ID {
        if method == Method::POST && upstream_path == CHOREOGRAPH_INVOCATIONS_PATH {
            match bind_invocation(&body, &user_id, admin) {
                Ok((body, graph_id)) => (body, graph_id, upstream_path.to_string()),
                Err(response) => return response,
            }
        } else {
            (body, None, upstream_path.to_string())
        }
    } else {
        // Any other service learns its graph from the path, as the gateway
        // binds `/g/{graph_id}/{rest}` for a cell: gardend takes the graph off
        // the path, mints it, and forwards the rest.
        match graph_scoped_path(upstream_path) {
            Ok(Some((graph_id, rest))) => (body, Some(graph_id), rest),
            Ok(None) => (body, None, upstream_path.to_string()),
            Err(why) => return loopback_error(StatusCode::BAD_REQUEST, why),
        }
    };
    let upstream_path = upstream_path.as_str();
    // The computer lacks what the service needs (Node.js), it is not
    // installed, or it is not ready yet: each with a code a client can tell
    // apart (`service_unreachable`).
    let Ok(target) = state.services.target(service_id) else {
        return service_unreachable(&state, service_id);
    };
    let url = build_upstream_url(&target.base_url, upstream_path, query);
    let client = match local_service_client() {
        Ok(client) => client,
        Err(error) => return loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    };
    let mut request = client.request(method, &url);
    for (name, value) in headers.iter() {
        if should_forward_header(name) {
            request = request.header(name, value);
        }
    }
    request = request
        .header("X-Internal-Service", target.internal_secret)
        .header("X-User-ID", &user_id)
        .header(CALLER_ROLE_HEADER, graph_role(&caller));
    // What kind of public caller this is, and an account's email as its ID
    // token says it (a service grants an account's credit on a verified one).
    // A public caller reads every public graph: the service may let one
    // conversation read them all (its delegation does, `public_mode`).
    if caller.is_public() {
        if let Some(public) = state.self_host.public() {
            let graphs: Vec<&str> = public.graphs().iter().map(String::as_str).collect();
            request = request.header(PUBLIC_GRAPHS_HEADER, graphs.join(","));
        }
    }
    match &caller.principal {
        LoopbackPrincipal::Visitor { .. } => {
            request = request.header(CALLER_KIND_HEADER, "anonymous");
        }
        LoopbackPrincipal::Account {
            email,
            email_verified,
            ..
        } => {
            request = request.header(CALLER_KIND_HEADER, "account").header(
                ACCOUNT_EMAIL_VERIFIED_HEADER,
                if *email_verified { "true" } else { "false" },
            );
            if let Some(email) = email {
                request = request.header(ACCOUNT_EMAIL_HEADER, email);
            }
        }
        _ => {}
    }
    // The caller's own model key, to a service that takes one, and to no other.
    if let Some(key) = headers.get(crate::public_mode::MODEL_KEY_HEADER) {
        if state.services.accepts_model_key(service_id, &state.app) {
            request = request.header(crate::public_mode::MODEL_KEY_HEADER, key);
        }
    }
    // The graph and the caller's role on it, as gardend authenticated them:
    // minted only where the request names its graph (Choreograph refuses a
    // role without the graph it was minted for).
    if let Some(graph_id) = &graph_id {
        request = request
            .header(GRAPH_ID_HEADER, graph_id)
            .header(GRAPH_OWNER_HEADER, GRAPH_OWNER)
            .header(GRAPH_ROLE_HEADER, graph_role(&caller));
        // W6: where this account may write, if a visitor folder is open to it
        // in this graph: `<graph>/<folder>` (the delegation's `/mcp` admits
        // writes there and nowhere else).
        if let Some(public) = state.self_host.public() {
            let account = crate::visitor_fence::VisitorAccount::of(&caller.principal);
            if let Ok(fence) = crate::visitor_fence::fence_for(
                public.visitor_folders(),
                account.as_ref(),
                graph_id,
            ) {
                request = request
                    .header(
                        WRITE_FENCE_HEADER,
                        format!("{}/{}", fence.graph_id, fence.root_folder_id),
                    )
                    .header(VISITOR_ACCOUNT_HEADER, fence.account);
            }
        }
        // A service that asked for it (`"delegateCaller": true`) may act for
        // this caller on this graph, through gardend's `/mcp`, for an hour.
        if state.services.delegates_caller(service_id, &state.app) {
            let role = graph_role(&caller);
            let delegation = Delegation {
                service_id: service_id.to_string(),
                user_id: user_id.clone(),
                graph_id: graph_id.clone(),
                role: role.to_string(),
                scopes: delegated_scopes(&caller, role),
                public: caller.is_public(),
                visitor: crate::visitor_fence::VisitorAccount::of(&caller.principal),
            };
            if let Some(token) = state.services.delegate(delegation) {
                request = request.header(DELEGATED_TOKEN_HEADER, token);
            }
        }
    }
    match request.body(body).send().await {
        Ok(response) => upstream_response(response),
        Err(error) => service_transport_failure(&state, service_id, error),
    }
}

/// A supervised service that is starting, restarting or not running answers
/// 503 with this code and `Retry-After`: try again shortly.
pub const SERVICE_NOT_READY_CODE: &str = "service_not_ready";
/// No such service is installed here (503, not retryable by waiting).
pub const SERVICE_NOT_INSTALLED_CODE: &str = "service_not_installed";
/// The service is running and the request to it failed, or it answered with
/// something gardend could not pass on (502).
pub const SERVICE_TRANSPORT_FAILED_CODE: &str = "service_transport_failed";

/// The answer for a service gardend could not reach: not installed, not
/// runnable on this computer, or not ready (starting, restarting, exited).
pub fn service_unreachable(state: &LoopbackState, service_id: &str) -> Response {
    if let Some(reason) = state.services.unavailable_reason(service_id) {
        return loopback_error_coded(
            StatusCode::SERVICE_UNAVAILABLE,
            &reason,
            Some(SERVICE_UNAVAILABLE_CODE),
        );
    }
    if !state.services.configured(service_id, &state.app) {
        return loopback_error_coded(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("the service {service_id} is not installed here"),
            Some(SERVICE_NOT_INSTALLED_CODE),
        );
    }
    service_not_ready(service_id)
}

pub fn service_not_ready(service_id: &str) -> Response {
    let mut response = loopback_error_coded(
        StatusCode::SERVICE_UNAVAILABLE,
        &format!(
            "the service {service_id} is not ready yet (starting or restarting); try again shortly"
        ),
        Some(SERVICE_NOT_READY_CODE),
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("2"),
    );
    response
}

/// A request to a service that failed in transport: when the service could
/// not be connected to, or the supervisor no longer has it running, it is
/// not ready (503, retryable); otherwise 502. The message never names the
/// service's internal address.
pub fn service_transport_failure(
    state: &LoopbackState,
    service_id: &str,
    error: reqwest::Error,
) -> Response {
    let running = state.services.status(service_id, &state.app).state == LocalServiceState::Running;
    if error.is_connect() || !running {
        return service_not_ready(service_id);
    }
    loopback_error_coded(
        StatusCode::BAD_GATEWAY,
        &format!(
            "the service {service_id} did not answer: {}",
            error.without_url()
        ),
        Some(SERVICE_TRANSPORT_FAILED_CODE),
    )
}

/// The caller's role on a graph, from its grant, as Choreograph reads it
/// (`x-sophia-graph-role`): an admin (the master key, `session-all`, a listed
/// Access admin) is the owner; anyone who may write documents (a member) an
/// editor; anyone else a viewer.
/// The role Compute is told for a published Operation's invocation. As
/// [`graph_role`], except that a caller holding `operations.invoke` (and no
/// document writes) is admitted as an `editor`, never more: Compute uses the
/// role only to admit a run (a viewer may start the workspace chat and
/// nothing else), while what a run may do on the graph is the binding's
/// (`minimumRole`, capabilities), and a binding is published only by the
/// owner (`services.manage`, `emporium::ingest_routes`). So this lets such a
/// caller start what the owner published, as published, and nothing it could
/// not otherwise reach: it opens no other Compute route (no `services.proxy`).
fn operation_role(caller: &LoopbackCaller) -> &'static str {
    match graph_role(caller) {
        "viewer" if caller.holds(OPERATIONS_INVOKE_SCOPE) => "editor",
        role => role,
    }
}

fn graph_role(caller: &LoopbackCaller) -> &'static str {
    if caller.holds(SERVICES_MANAGE_SCOPE) {
        "owner"
    } else if caller.holds("documents.write.crdt") {
        "editor"
    } else {
        "viewer"
    }
}

/// What a delegation token may do for `caller` with `role` on its graph: a
/// reader's scopes for a viewer, a member's for an editor or owner (reads, the
/// authoring writes; no deletes, RDF loads or updates, administration), never
/// a scope the caller lacks and never the service proxy. The MCP entry scopes
/// (`mcp.tools.read`, `mcp.tools.call`) are always there: they open the door,
/// each tool still checks its own scopes, so a viewer's chat reads with the
/// viewer's read scopes and writes nothing.
fn delegated_scopes(caller: &LoopbackCaller, role: &str) -> Vec<String> {
    const MCP_ENTRY_SCOPES: [&str; 2] = ["mcp.tools.read", "mcp.tools.call"];
    let profile = if role == "viewer" {
        "read-only"
    } else {
        MEMBER_GRANT_PROFILE
    };
    let mut scopes: Vec<String> = grant_profile_scopes(profile)
        .into_iter()
        .filter(|scope| {
            !scope.starts_with("services.")
                && !MCP_ENTRY_SCOPES.contains(&scope.as_str())
                && caller.holds(scope)
        })
        .collect();
    scopes.extend(MCP_ENTRY_SCOPES.iter().map(|scope| scope.to_string()));
    scopes
}

/// A graph-scoped service path, `/g/{graph_id}/{rest...}`: the graph and the
/// path the service sees (`/{rest...}`, `/` when there is none). Any other path
/// is not graph-scoped (`None`). A path that starts with `/g` but names no
/// graph is refused. On a self-host every graph belongs to the profile owner
/// and the caller's own grant reaches every graph, so this binds a request to
/// a graph; it does not widen what the caller may reach. The service believes
/// the minted `x-graph-id`, never a graph in its request body.
fn graph_scoped_path(path: &str) -> Result<Option<(String, String)>, &'static str> {
    let mut segments = path.trim_start_matches('/').splitn(3, '/');
    if segments.next() != Some("g") {
        return Ok(None);
    }
    let graph_id = segments.next().unwrap_or_default();
    if !is_graph_id(graph_id) {
        return Err("a /g/ path must name a graph: /g/{graph_id}/...");
    }
    let rest = format!("/{}", segments.next().unwrap_or_default());
    Ok(Some((graph_id.to_string(), rest)))
}

fn actor_ref(user_id: &str) -> String {
    if user_id.starts_with("user:") {
        user_id.to_string()
    } else {
        format!("user:{user_id}")
    }
}

/// A path the proxy may send upstream: no dot segments and nothing a URL
/// parser would read as one, or as the start of a query or fragment, after
/// the router has percent-decoded it (so a door check and the request that
/// leaves agree on the path).
fn check_upstream_path(path: &str) -> Result<(), &'static str> {
    if path
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '%' | '?' | '#' | '\\'))
    {
        return Err("the service path holds a character the proxy does not forward");
    }
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err("the service path holds a dot segment");
    }
    Ok(())
}

/// What a member (a caller without `services.manage`) may do through the
/// proxy. Choreograph: its workspace chat, the same surface the hosted gateway
/// opens to a person in the chat panel; starting any other workflow,
/// notebooks, schedules, billing, kernels and the browser stay with admins,
/// because a local Choreograph runs bodies without a sandbox (local-native).
/// Any other service: everything when its `service.json` says
/// `"memberAccess": "all"` (it decides by the minted caller role), else
/// nothing.
fn member_door(
    service_id: &str,
    access: MemberAccess,
    method: &Method,
    path: &str,
) -> Result<(), &'static str> {
    const REFUSED: &str = "members may use chat only; this needs an admin (services.manage)";
    if service_id != CHOREOGRAPH_SERVICE_ID {
        return match access {
            MemberAccess::All => Ok(()),
            MemberAccess::None => Err("this service is for admins (services.manage)"),
        };
    }
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let allowed = match (method, segments.as_slice()) {
        (&Method::GET | &Method::HEAD, ["health"]) => true,
        (&Method::GET | &Method::HEAD, ["api", "workflows"]) => true,
        (&Method::GET | &Method::HEAD, ["api", "workflows", "runs"]) => true,
        (&Method::GET | &Method::HEAD, ["api", "workflows", "runs", run]) => !run.is_empty(),
        (&Method::GET | &Method::HEAD, ["api", "workflows", "runs", run, "events"]) => {
            !run.is_empty()
        }
        (&Method::POST, ["api", "invocations"]) => true,
        // A session's own routes, the ones the hosted gateway opens under a
        // graph (and the chat panel uses): never its schedules, headed close,
        // session cancel, the thread lookup or anything deeper.
        (_, ["api", "agent-sessions", session]) => is_member_session_id(session),
        (
            _,
            ["api", "agent-sessions", session, "events" | "document-ops" | "driver" | "steer" | "commands"],
        ) => is_member_session_id(session),
        (_, ["api", "agent-sessions", session, "commands", command, "cancel"]) => {
            is_member_session_id(session) && !command.is_empty()
        }
        (_, ["api", "chat-seeds", ..]) => true,
        _ => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(REFUSED)
    }
}

/// A session id a member may address through the proxy: not empty, and not
/// the thread lookup's own path segment.
fn is_member_session_id(session: &str) -> bool {
    !session.is_empty() && session != "thread"
}

/// Bind a canonical invocation as the gateway does
/// (`force_canonical_invocation_binding`): `actorRef` is the authenticated
/// caller, and `graph` is `{ownerPrincipal: GRAPH_OWNER, graphId}`, whatever
/// the page sent (Choreograph's workspace chat needs the owner scope). A
/// member may start the workspace chat and nothing else. Returns the body to
/// forward and the graph to mint for it.
fn bind_invocation(
    body: &[u8],
    user_id: &str,
    admin: bool,
) -> Result<(Bytes, Option<String>), Response> {
    let mut value: Value = serde_json::from_slice(body).map_err(|error| {
        loopback_error(
            StatusCode::BAD_REQUEST,
            &format!("invocation body must be JSON: {error}"),
        )
    })?;
    let Some(envelope) = value.as_object_mut() else {
        return Err(loopback_error(
            StatusCode::BAD_REQUEST,
            "invocation body must be a JSON object",
        ));
    };
    if !admin && !starts_only_workspace_chat(envelope) {
        return Err(loopback_error(
            StatusCode::FORBIDDEN,
            "members may start the workspace chat only; this invocation needs an admin (services.manage)",
        ));
    }
    let graph_id = match envelope.get("graph") {
        None | Some(Value::Null) => None,
        Some(Value::Object(graph)) => match graph.get("graphId").and_then(Value::as_str) {
            Some(graph_id) if is_graph_id(graph_id) => Some(graph_id.to_string()),
            _ => {
                return Err(loopback_error(
                    StatusCode::BAD_REQUEST,
                    "graph.graphId must name a graph",
                ))
            }
        },
        Some(_) => {
            return Err(loopback_error(
                StatusCode::BAD_REQUEST,
                "graph must be an object",
            ))
        }
    };
    envelope.insert("actorRef".to_string(), Value::String(actor_ref(user_id)));
    match &graph_id {
        Some(graph_id) => {
            envelope.insert(
                "graph".to_string(),
                json!({ "ownerPrincipal": GRAPH_OWNER, "graphId": graph_id }),
            );
        }
        None => {
            envelope.remove("graph");
        }
    }
    let bytes = serde_json::to_vec(&value).map_err(|error| {
        loopback_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("re-serialize the invocation: {error}"),
        )
    })?;
    Ok((Bytes::from(bytes), graph_id))
}

fn is_graph_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-'))
}

/// An envelope that starts `workspace-chat-v1` and carries nothing that could
/// make Choreograph run another program: only the keys the chat panel posts,
/// and a target that is only a workflow name, URI and digest (the gateway's
/// Viewer door, `starts_only_workspace_chat`).
fn starts_only_workspace_chat(envelope: &serde_json::Map<String, Value>) -> bool {
    const ENVELOPE_KEYS: [&str; 8] = [
        "schema",
        "invocationId",
        "target",
        "input",
        "actorRef",
        "graph",
        "cause",
        "idempotencyKey",
    ];
    if envelope
        .keys()
        .any(|key| !ENVELOPE_KEYS.contains(&key.as_str()))
    {
        return false;
    }
    if envelope.get("schema").and_then(Value::as_str) != Some(INVOCATION_ENVELOPE_SCHEMA) {
        return false;
    }
    let Some(target) = envelope.get("target").and_then(Value::as_object) else {
        return false;
    };
    if target.keys().any(|key| {
        !matches!(
            key.as_str(),
            "workflowName" | "workflowUri" | "definitionDigest"
        )
    }) {
        return false;
    }
    target.get("workflowName").and_then(Value::as_str) == Some(WORKSPACE_CHAT_WORKFLOW)
}

fn build_upstream_url(base_url: &str, path: &str, query: Option<&str>) -> String {
    let base = base_url.trim_end_matches('/');
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    match query {
        Some(query) if !query.is_empty() => format!("{base}{path}?{query}"),
        _ => format!("{base}{path}"),
    }
}

/// Request headers the proxy passes on. Never the caller's credentials (a
/// bearer, the Access token or cookie), hop-by-hop headers, the length (the
/// body may be rewritten), nor any header by which Choreograph learns who
/// calls or on which graph and with what role (`x-user-id`, `x-graph-*`,
/// `x-sophia-*`, `x-internal-*`, `x-pn-*`): gardend mints those itself. That
/// includes a delegation token (`x-sophia-delegated-token`): a caller cannot
/// hand a service one.
fn should_forward_header(name: &HeaderName) -> bool {
    let name = name.as_str();
    if [
        "x-graph-",
        "x-sophia-",
        "x-internal-",
        "x-user-",
        "x-pn-",
        "cf-access-",
        "proxy-",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
    {
        return false;
    }
    !matches!(
        name,
        "authorization"
            | "x-model-key"
            | "x-visitor-id"
            | "cookie"
            | "connection"
            | "content-length"
            | "host"
            | "keep-alive"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

pub fn local_service_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("build local service client: {error}"))
}

/// The service's answer, streamed through as it arrives (server-sent events
/// included): nothing is buffered, and a client that goes away closes the
/// upstream request.
pub fn upstream_response(upstream: reqwest::Response) -> Response {
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    for (name, value) in upstream.headers().iter() {
        if should_return_header(name) {
            builder = builder.header(name, value);
        }
    }
    let chunks = futures_util::stream::unfold(Some(upstream), |upstream| async move {
        let mut upstream = upstream?;
        match upstream.chunk().await {
            Ok(Some(bytes)) => Some((Ok::<Bytes, std::io::Error>(bytes), Some(upstream))),
            Ok(None) => None,
            Err(error) => Some((Err(std::io::Error::other(error.to_string())), None)),
        }
    });
    builder
        .body(Body::from_stream(chunks))
        .unwrap_or_else(|_| loopback_error(StatusCode::BAD_GATEWAY, "build proxy response"))
}

/// Response headers the proxy passes back: not hop-by-hop ones, and not the
/// service's own CORS answer (gardend's CORS layer answers for its origin; a
/// second `Access-Control-Allow-Origin` makes a browser refuse the response).
fn should_return_header(name: &HeaderName) -> bool {
    let name = name.as_str();
    !name.starts_with("access-control-")
        && !matches!(
            name,
            "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_run_answers_the_first_line_of_its_message_and_note_bounded() {
        let trace = "Error: a model provider key is required for this step\n    at evalmachine.<anonymous>:107:7\n    at Object.execute (file:///machine/path/services/choreograph/app/worker.mjs:237:60)";
        let long_result = "r".repeat(2500);
        let response = json!({
            "runId": "run-1",
            "receipt": { "status": "failed", "error": { "code": "execution_error", "message": trace } },
            "result": long_result,
            "note": trace,
            "agents": [{ "label": "reply", "state": "failed", "secret": "not passed on" }],
            "other": "not passed on",
        });
        let body = failure_body(&response);
        let error = &body["error"];
        assert_eq!(error["code"], "execution_error");
        assert_eq!(
            error["message"],
            "Error: a model provider key is required for this step"
        );
        assert_eq!(error["runId"], "run-1");
        assert_eq!(
            error["cause"]["note"],
            "Error: a model provider key is required for this step"
        );
        let result = error["cause"]["result"].as_str().unwrap();
        assert!(result.ends_with("… (cut)"));
        assert_eq!(result.chars().count(), 2000 + "… (cut)".chars().count());
        assert_eq!(
            error["cause"]["steps"],
            json!([{ "label": "reply", "state": "failed" }])
        );
        let text = body.to_string();
        assert!(
            !text.contains("file://"),
            "no machine path passes on: {text}"
        );
        assert!(!text.contains("not passed on"));
    }

    #[test]
    fn a_failed_run_without_detail_answers_the_generic_reason() {
        let body = failure_body(&json!({ "receipt": { "status": "failed" } }));
        assert_eq!(body["error"]["code"], "execution_error");
        assert_eq!(body["error"]["message"], "workflow execution failed");
        assert!(body["error"].get("cause").is_none());
        assert!(body["error"].get("runId").is_none());
        // A message that is only blank lines, and a note that leads with one.
        let body = failure_body(&json!({
            "receipt": { "status": "failed", "error": { "message": "\n  \n" } },
            "note": "\n  step reply failed: timeout\n    at x",
        }));
        assert_eq!(body["error"]["message"], "workflow execution failed");
        assert_eq!(body["error"]["cause"]["note"], "step reply failed: timeout");
        assert_eq!(
            first_line(&"x".repeat(600)).unwrap().chars().count(),
            500 + "… (cut)".chars().count()
        );
    }

    #[test]
    fn operation_face_builds_the_canonical_digest_pinned_invocation() {
        let binding = crate::emporium::openapi_emit::ApiBinding {
            workflow_name: "domain-agent-activity-loop-v1".to_string(),
            workflow_uri: Some("urn:sophia:wf:domain-agent-activity-loop-v1".to_string()),
            definition_digest: Some("abc123".to_string()),
            executor: "gated".to_string(),
            controller: Some("composite".to_string()),
            model_use: Some("agentic".to_string()),
            isolation: Some("sandbox".to_string()),
            effects: Some("capability-bound".to_string()),
            reproducibility: Some("nondeterministic".to_string()),
            runtime_kind: None,
            capabilities: vec!["choreograph.agent".to_string(), "garden.graph".to_string()],
            minimum_role: Some("editor".to_string()),
            dangerous_ops: Some(false),
            may_invoke_children: Some(true),
            input_schema: Some(r#"{"type":"object"}"#.to_string()),
            output_schema: Some(r#"{"type":"object"}"#.to_string()),
        };
        let definition = crate::workflow_run_mcp::ExecutableWorkflowDefinition {
            workflow_name: binding.workflow_name.clone(),
            workflow_uri: binding.workflow_uri.clone().unwrap(),
            definition_digest: binding.definition_digest.clone().unwrap(),
            source: "return { ok: true }".to_string(),
        };

        let envelope = operation_invocation_envelope(
            "phanes",
            "phanes.respond",
            "inv-proof",
            &binding,
            &definition,
            json!({"turn": "one"}),
            "owner",
        );

        assert_eq!(envelope["schema"], "choreograph.invocation-envelope.v1");
        assert_eq!(envelope["target"]["definitionDigest"], "abc123");
        assert_eq!(envelope["workflow_binding"]["scriptSha256"], "abc123");
        assert_eq!(
            envelope["workflow_binding"]["inputSchema"],
            r#"{"type":"object"}"#
        );
        assert_eq!(
            envelope["workflow_binding"]["execution"]["controller"],
            "composite"
        );
        assert_eq!(
            envelope["workflow_binding"]["execution"]["mayInvokeChildren"],
            true
        );
        assert_eq!(envelope["graph"]["graphId"], "phanes");
        assert_eq!(envelope["actorRef"], "user:owner");
        assert_eq!(envelope["graph"]["ownerPrincipal"], GRAPH_OWNER);
        assert_eq!(envelope["cause"]["ref"], "garden-operation:phanes.respond");
        assert!(envelope.get("apiToken").is_none());
    }

    #[test]
    fn workflow_facade_url_maps_to_service_target() {
        assert_eq!(
            build_upstream_url(
                "http://127.0.0.1:3456",
                "/api/workflows/runs",
                Some("since=2")
            ),
            "http://127.0.0.1:3456/api/workflows/runs?since=2"
        );
    }

    #[test]
    fn kg_ultra_facade_url_maps_to_service_target() {
        assert_eq!(
            build_upstream_url(
                "http://127.0.0.1:4567",
                "/api/rank/link-predictions",
                Some("limit=5")
            ),
            "http://127.0.0.1:4567/api/rank/link-predictions?limit=5"
        );
    }

    #[test]
    fn proxy_drops_boundary_auth_and_identity_headers() {
        for refused in [
            "authorization",
            "cookie",
            "x-internal-service",
            "x-user-id",
            "x-graph-id",
            "x-graph-owner",
            "x-sophia-graph-role",
            "x-sophia-human-delegation",
            "x-sophia-delegated-token",
            "x-sophia-trigger-adapter",
            "x-pn-on-behalf-of",
            "cf-access-jwt-assertion",
            "cf-access-authenticated-user-email",
            "content-length",
        ] {
            assert!(
                !should_forward_header(&HeaderName::from_static(refused)),
                "{refused} must not pass"
            );
        }
        for passed in ["accept", "content-type", "prefer", "last-event-id"] {
            assert!(
                should_forward_header(&HeaderName::from_static(passed)),
                "{passed}"
            );
        }
        assert!(!should_return_header(&HeaderName::from_static(
            "access-control-allow-origin"
        )));
        assert!(should_return_header(&HeaderName::from_static(
            "content-type"
        )));
    }

    #[test]
    fn a_graph_scoped_path_names_its_graph_and_keeps_the_rest() {
        let scoped = |path: &str| graph_scoped_path(path);
        assert_eq!(
            scoped("/g/atopile-led-badge/sessions/s-1/events"),
            Ok(Some((
                "atopile-led-badge".into(),
                "/sessions/s-1/events".into()
            )))
        );
        assert_eq!(
            scoped("/g/notes/sessions"),
            Ok(Some(("notes".into(), "/sessions".into())))
        );
        assert_eq!(scoped("/g/notes"), Ok(Some(("notes".into(), "/".into()))));
        assert_eq!(scoped("/g/notes/"), Ok(Some(("notes".into(), "/".into()))));
        assert_eq!(scoped("/sessions/s-1"), Ok(None));
        assert_eq!(scoped("/health"), Ok(None));
        assert_eq!(scoped("/"), Ok(None));
        assert_eq!(scoped("/graphs/notes"), Ok(None));
        for refused in ["/g", "/g/", "/g//sessions", "/g/not a graph/x", "/g/a$b/x"] {
            assert!(scoped(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn the_member_door_opens_chat_and_nothing_else() {
        let door = |method: Method, path: &str| {
            member_door(CHOREOGRAPH_SERVICE_ID, MemberAccess::All, &method, path)
        };
        for (method, path) in [
            (Method::GET, "/health"),
            (Method::GET, "/api/workflows"),
            (Method::GET, "/api/workflows/runs"),
            (Method::GET, "/api/workflows/runs/wfr-1"),
            (Method::GET, "/api/workflows/runs/wfr-1/events"),
            (Method::POST, "/api/invocations"),
            (Method::GET, "/api/agent-sessions/ags-1"),
            (Method::GET, "/api/agent-sessions/ags-1/events"),
            (Method::POST, "/api/agent-sessions/ags-1/driver"),
            (Method::POST, "/api/agent-sessions/ags-1/commands"),
            (Method::GET, "/api/agent-sessions/ags-1/commands"),
            (
                Method::POST,
                "/api/agent-sessions/ags-1/commands/c-1/cancel",
            ),
            (Method::POST, "/api/agent-sessions/ags-1/steer"),
            (Method::GET, "/api/agent-sessions/ags-1/document-ops"),
            (Method::POST, "/api/chat-seeds"),
        ] {
            assert!(door(method.clone(), path).is_ok(), "{method} {path}");
        }
        for (method, path) in [
            (Method::POST, "/api/workflows/run"),
            (Method::POST, "/api/workflows/runs/wfr-1/pause"),
            (Method::GET, "/api/notebooks"),
            (Method::POST, "/api/sandboxes"),
            (Method::GET, "/api/billing/balance"),
            (Method::GET, "/api/agent-sessions/"),
            (Method::POST, "/api/agent-sessions"),
            (Method::GET, "/api/agent-sessions/thread"),
            (Method::POST, "/api/agent-sessions/ags-1/schedules"),
            (Method::DELETE, "/api/agent-sessions/ags-1/schedules/s-1"),
            (Method::POST, "/api/agent-sessions/ags-1/headed-close"),
            (Method::POST, "/api/agent-sessions/ags-1/cancel"),
            (
                Method::POST,
                "/api/agent-sessions/ags-1/commands/c-1/cancel/x",
            ),
            (Method::DELETE, "/api/workflows"),
        ] {
            assert!(door(method.clone(), path).is_err(), "{method} {path}");
        }
        assert!(member_door(
            KG_ULTRA_SERVICE_ID,
            MemberAccess::None,
            &Method::GET,
            "/health"
        )
        .is_err());
        assert!(member_door("vehicle", MemberAccess::None, &Method::GET, "/health").is_err());
        assert!(member_door(
            "vehicle",
            MemberAccess::All,
            &Method::POST,
            "/sessions/s-1/commands"
        )
        .is_ok());
        assert!(check_upstream_path("/api/agent-sessions/x/../../admin").is_err());
        assert!(check_upstream_path("/api/agent-sessions/%2e%2e").is_err());
        assert!(check_upstream_path("/api/chat-seeds?x").is_err());
        assert!(check_upstream_path("/api/agent-sessions/ags-1/events").is_ok());
    }

    #[test]
    fn invocations_are_bound_to_the_caller_and_members_start_only_the_chat() {
        let chat = json!({
            "schema": INVOCATION_ENVELOPE_SCHEMA,
            "invocationId": "inv-1",
            "target": { "workflowName": WORKSPACE_CHAT_WORKFLOW, "definitionDigest": "abc" },
            "input": { "text": "hola" },
            "actorRef": "user:attacker",
            "graph": { "ownerPrincipal": "user:attacker", "graphId": "notes" },
        });
        let (bytes, graph) =
            bind_invocation(&serde_json::to_vec(&chat).unwrap(), "token:t-1", false).unwrap();
        let bound: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(graph.as_deref(), Some("notes"));
        assert_eq!(bound["actorRef"], "user:token:t-1");
        assert_eq!(
            bound["graph"]["ownerPrincipal"], "user:owner",
            "the profile owner owns the graph; the caller acts on it"
        );
        assert_eq!(bound["graph"]["graphId"], "notes");
        assert_eq!(bound["input"]["text"], "hola");

        let mut other = chat.clone();
        other["target"]["workflowName"] = json!("build-and-deploy");
        assert_eq!(
            bind_invocation(&serde_json::to_vec(&other).unwrap(), "token:t-1", false)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert!(bind_invocation(&serde_json::to_vec(&other).unwrap(), "owner", true).is_ok());
        let mut smuggled = chat.clone();
        smuggled["workflow_binding"] = json!({ "source": "process.exit(1)" });
        assert_eq!(
            bind_invocation(&serde_json::to_vec(&smuggled).unwrap(), "token:t-1", false)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
        let mut bad_graph = chat.clone();
        bad_graph["graph"]["graphId"] = json!("../etc");
        assert_eq!(
            bind_invocation(&serde_json::to_vec(&bad_graph).unwrap(), "owner", true)
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let mut no_graph = chat;
        no_graph.as_object_mut().unwrap().remove("graph");
        let (bytes, graph) =
            bind_invocation(&serde_json::to_vec(&no_graph).unwrap(), "owner", true).unwrap();
        assert_eq!(graph, None);
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["actorRef"],
            "user:owner"
        );
        assert_eq!(
            bind_invocation(b"[1]", "owner", true).unwrap_err().status(),
            StatusCode::BAD_REQUEST
        );
    }
}

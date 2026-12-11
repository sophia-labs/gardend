//! `loopback_service_routes` in the app: the engine's, plus the tests that reach the app, hosted here under the module path they had.

pub use garden_engine::loopback_service_routes::*;

// The module's own imports, which its tests reach through `use super::*`.
#[allow(unused_imports)]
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
#[allow(unused_imports)]
use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, Path, Query, State},
    http::{header, HeaderMap, HeaderName, Method, StatusCode},
    response::Response,
    routing::{any, get, post},
    Router,
};
#[allow(unused_imports)]
use serde::Deserialize;
#[allow(unused_imports)]
use serde_json::{json, Value};
#[allow(unused_imports)]
use std::sync::Arc;
#[allow(unused_imports)]
use uuid::Uuid;

/// The proxy end to end: the real router in front of a real child process
/// (the test binary re-run as a tiny service, `local_service_host::child`).
#[cfg(all(test, feature = "headless"))]
mod proxy_tests {
    use super::*;
    use crate::cell_graph_boundary::CellGraphBoundary;
    use crate::local_service_host::child::{
        fast_timing, wait_healthy, wait_service_healthy, write_manifest, write_service_manifest,
        RELEASE_ENV,
    };
    use crate::loopback_client_token_service::create_client_token;
    use crate::loopback_client_token_types::CreateLoopbackClientTokenInput;
    use crate::loopback_self_host::{test_support::*, SelfHost, SelfHostSettings};
    use crate::loopback_state::LoopbackManifest;
    use futures_util::StreamExt;
    use std::path::Path;
    use std::time::Duration;
    use tower::ServiceExt;

    const MASTER: &str = "proxy-test-master-token";
    const PUBLIC: &str = "https://sophia.example.com";

    fn state(
        app: crate::app_runtime::AppHandle,
        dir: &Path,
        self_host: SelfHost,
        cell_graph: CellGraphBoundary,
    ) -> Arc<LoopbackState> {
        let grant = crate::loopback_token_grants::session_all_token_grant();
        Arc::new(LoopbackState {
            app,
            token: MASTER.into(),
            manifest: LoopbackManifest {
                runtime_profile: "test",
                bind_host: "127.0.0.1",
                port: 0,
                api_url: PUBLIC.into(),
                mcp_url: format!("{PUBLIC}/mcp"),
                openapi_url: format!("{PUBLIC}/openapi.json"),
                token: MASTER.into(),
                pid: 0,
                started_at: String::new(),
                manifest_path: String::new(),
                auth_header: "Authorization: Bearer <token>",
                token_audience: "test",
                token_storage: "memory",
                security_warning: "synthetic test manifest",
                cell_graph_id: None,
                cell_owner: None,
                cell_generation: None,
                cell_registry_revision: None,
                capabilities: grant.scopes.clone(),
                token_scope_mode: grant.scope_mode,
                token_scopes: grant.scopes,
                scope_details: grant.scope_details,
                grant_profiles: grant.grant_profiles,
            },
            jobs: Arc::new(crate::local_jobs::LocalJobRegistry::new(dir.join("jobs")).unwrap()),
            services: Arc::new(LocalServiceHost::default()),
            lifecycle: Arc::new(crate::cell_lifecycle::CellLifecycle::new()),
            cell_graph: Arc::new(cell_graph),
            self_host: Arc::new(self_host),
        })
    }

    /// Start the child service behind `state` and wait until it answers.
    fn start_child(state: &Arc<LoopbackState>, root: &Path, env: &[(&str, String)]) {
        state.services.pin_manifest(
            CHOREOGRAPH_SERVICE_ID,
            write_manifest(&root.join("svc"), env),
        );
        state.services.set_timing(fast_timing());
        state
            .services
            .set_local_api_url("http://127.0.0.1:9".into());
        state
            .services
            .start(CHOREOGRAPH_SERVICE_ID, &state.app, &state.manifest)
            .unwrap();
        wait_healthy(&state.services);
    }

    fn with_profile(name: &str, test: impl FnOnce(&Path)) {
        let _serial = crate::test_support::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = std::env::temp_dir().join(format!("garden-proxy-{name}-{}", Uuid::new_v4()));
        let profile = root.join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let previous = std::env::var_os("GARDEN_PROFILE_DIR");
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&root)));
        match previous {
            Some(previous) => std::env::set_var("GARDEN_PROFILE_DIR", previous),
            None => std::env::remove_var("GARDEN_PROFILE_DIR"),
        }
        let _ = std::fs::remove_dir_all(&root);
        if let Err(error) = outcome {
            std::panic::resume_unwind(error);
        }
    }

    async fn call(
        state: &Arc<LoopbackState>,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: Body,
    ) -> Response {
        let mut request = axum::http::Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, value.as_str());
        }
        crate::loopback_router::loopback_router(state.clone())
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn json_of(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 10_000_000)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, value)
    }

    fn bearer(token: &str) -> (&'static str, String) {
        ("authorization", format!("Bearer {token}"))
    }

    /// What someone might send to pass as someone else: none of it may reach
    /// Choreograph.
    fn forged() -> Vec<(&'static str, String)> {
        vec![
            ("x-user-id", "mallory".into()),
            ("x-sophia-graph-role", "owner".into()),
            ("x-graph-id", "someone-elses-graph".into()),
            ("x-graph-owner", "user:mallory".into()),
            ("x-sophia-human-delegation", "guess".into()),
            ("cookie", "CF_Authorization=stolen".into()),
        ]
    }

    fn chat_envelope(workflow: &str) -> Value {
        json!({
            "schema": INVOCATION_ENVELOPE_SCHEMA,
            "invocationId": format!("inv-{}", Uuid::new_v4().simple()),
            "target": { "workflowName": workflow, "definitionDigest": "sha256:abc" },
            "input": { "text": "hola" },
            "actorRef": "user:mallory",
            "graph": { "ownerPrincipal": "user:mallory", "graphId": "notes" },
        })
    }

    /// A run gardend's own MCP starts (`workflow_run_start`, admins only) is
    /// the profile owner's: gardend calls Choreograph as the identity its
    /// proxy mints for the master key, so the owner reads that run through
    /// `/services/choreograph` (as `default` it was refused with 403).
    #[test]
    fn gardends_workflow_calls_and_the_owner_through_the_proxy_are_one_person() {
        with_profile("workflow-owner", |root| {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let state = state(
                app,
                root,
                SelfHost::default(),
                CellGraphBoundary::for_test(None),
            );
            start_child(&state, root, &[]);
            crate::app_runtime::async_runtime::block_on(async {
                let direct = crate::workflow_run_mcp::choreograph_json_request(
                    &state,
                    reqwest::Method::POST,
                    "/api/workflows/run",
                    None,
                    Some(json!({ "graph_id": "notes", "workflow_name": "w" })),
                )
                .await
                .unwrap();
                assert!(direct.status.is_success(), "{}", direct.body);
                assert_eq!(direct.body["path"], "/api/workflows/run");
                assert_eq!(direct.body["internalServiceOk"], true);
                let (status, proxied) = json_of(
                    call(
                        &state,
                        "GET",
                        "/services/choreograph/api/workflows/runs/wfr-1",
                        &[bearer(MASTER)],
                        Body::empty(),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{proxied}");
                assert_eq!(direct.body["userId"], "owner");
                assert_eq!(proxied["userId"], direct.body["userId"]);
            });
            state.services.shutdown();
        });
    }

    /// Server-sent events pass through as they come: the first event reaches
    /// the caller while the service still holds the second back.
    #[test]
    fn the_proxy_streams_server_sent_events_as_they_come() {
        with_profile("sse", |root| {
            let release = root.join("release");
            let app = crate::test_support::build_mock_app_for_tests(true);
            let state = state(
                app,
                root,
                SelfHost::default(),
                CellGraphBoundary::for_test(None),
            );
            start_child(
                &state,
                root,
                &[(RELEASE_ENV, release.display().to_string())],
            );
            crate::app_runtime::async_runtime::block_on(async {
                let response = tokio::time::timeout(
                    Duration::from_secs(10),
                    call(
                        &state,
                        "GET",
                        "/services/choreograph/api/agent-sessions/ags-1/events",
                        &[bearer(MASTER), ("accept", "text/event-stream".into())],
                        Body::empty(),
                    ),
                )
                .await
                .expect("the proxy answers before the stream ends: it does not buffer");
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response.headers().get(header::CONTENT_TYPE).unwrap(),
                    "text/event-stream"
                );
                assert!(
                    response
                        .headers()
                        .get("access-control-allow-origin")
                        .is_none(),
                    "the service's own CORS answer is not passed on"
                );
                let mut stream = response.into_body().into_data_stream();
                let first = tokio::time::timeout(Duration::from_secs(10), stream.next())
                    .await
                    .expect("the first event arrives while the second is held back")
                    .unwrap()
                    .unwrap();
                let first = String::from_utf8_lossy(&first).to_string();
                assert!(first.contains("data: one"), "{first}");
                assert!(!first.contains("data: two"), "{first}");
                std::fs::write(&release, b"go").unwrap();
                let mut rest = String::new();
                while let Some(chunk) = tokio::time::timeout(Duration::from_secs(10), stream.next())
                    .await
                    .expect("the stream ends after the second event")
                {
                    rest.push_str(&String::from_utf8_lossy(&chunk.unwrap()));
                }
                assert!(rest.contains("data: two"), "{rest}");
            });
            state.services.shutdown();
        });
    }

    /// Choreograph learns who calls from gardend alone: the master key is
    /// `owner`, a client token `token:<id>`, an Access login its email (or
    /// `access-service:<id>`); a caller's own identity, role, graph and
    /// cookie headers never pass. An invocation is bound to the caller and
    /// its graph, with the role from the caller's grant (a member sending
    /// `x-sophia-graph-role: owner` is an editor). Members chat and do
    /// nothing else; read-only tokens do not reach the service at all.
    #[test]
    fn choreograph_learns_the_caller_role_and_graph_from_gardend_only() {
        with_profile("identity", |root| {
            let key = TestKey::generate("k1");
            let self_host = SelfHost::from_settings(SelfHostSettings {
                cf_access_team_domain: Some(TEAM.into()),
                cf_access_aud: Some(AUD.into()),
                cf_access_admin_emails: Some("vera@example.com".into()),
                public_base_url: Some(PUBLIC.into()),
                ..SelfHostSettings::default()
            })
            .unwrap();
            self_host
                .access()
                .unwrap()
                .install_keys(jwks(&[&key]).as_bytes())
                .unwrap();
            let app = crate::test_support::build_mock_app_for_tests(true);
            let state = state(app, root, self_host, CellGraphBoundary::for_test(None));
            start_child(&state, root, &[]);
            let issue = |grant: &str| {
                create_client_token(
                    &state.app,
                    CreateLoopbackClientTokenInput {
                        label: Some(format!("{grant} test")),
                        grant_profile_id: Some(grant.into()),
                        scopes: None,
                        expires_in_days: None,
                    },
                )
                .unwrap()
            };
            let member = issue("member");
            let read_only = issue("read-only");
            let vera = key.sign(&person_claims("vera@example.com"));
            let cousin = key.sign(&person_claims("cousin@example.com"));
            let agent = key.sign(&service_claims("6fe0d2a1.access"));

            crate::app_runtime::async_runtime::block_on(async {
                let whoami = |credential: (&'static str, String)| {
                    let state = state.clone();
                    async move {
                        let mut headers = forged();
                        headers.push(credential);
                        json_of(
                            call(
                                &state,
                                "GET",
                                "/services/choreograph/api/workflows",
                                &headers,
                                Body::empty(),
                            )
                            .await,
                        )
                        .await
                    }
                };
                for (credential, user, role) in [
                    (bearer(MASTER), "owner".to_string(), "owner"),
                    (
                        bearer(&member.token),
                        format!("token:{}", member.record.token_id),
                        "editor",
                    ),
                    (
                        ("cf-access-jwt-assertion", vera.clone()),
                        "vera@example.com".into(),
                        "owner",
                    ),
                    (
                        ("cf-access-jwt-assertion", cousin.clone()),
                        "cousin@example.com".into(),
                        "editor",
                    ),
                    (
                        ("cf-access-jwt-assertion", agent.clone()),
                        "access-service:6fe0d2a1.access".into(),
                        "editor",
                    ),
                ] {
                    let (status, echoed) = whoami(credential).await;
                    assert_eq!(status, StatusCode::OK, "{echoed}");
                    assert_eq!(echoed["userId"], user);
                    assert_eq!(echoed["callerRole"], role, "{echoed}");
                    assert_eq!(echoed["internalServiceOk"], true);
                    for stripped in [
                        "graphRole",
                        "graphId",
                        "graphOwner",
                        "humanDelegation",
                        "cookie",
                        "authorization",
                        "cfAccess",
                    ] {
                        assert!(echoed[stripped].is_null(), "{stripped} passed: {echoed}");
                    }
                }
                let (status, _) = whoami(bearer(&read_only.token)).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "read-only cannot reach services"
                );

                let invoke = |credential: (&'static str, String), envelope: Value| {
                    let state = state.clone();
                    async move {
                        let mut headers = forged();
                        headers.push(credential);
                        headers.push(("content-type", "application/json".into()));
                        json_of(
                            call(
                                &state,
                                "POST",
                                "/services/choreograph/api/invocations",
                                &headers,
                                Body::from(serde_json::to_vec(&envelope).unwrap()),
                            )
                            .await,
                        )
                        .await
                    }
                };
                for (credential, actor, role) in [
                    (
                        bearer(&member.token),
                        format!("user:token:{}", member.record.token_id),
                        "editor",
                    ),
                    (
                        ("cf-access-jwt-assertion", cousin.clone()),
                        "user:cousin@example.com".to_string(),
                        "editor",
                    ),
                    (
                        ("cf-access-jwt-assertion", vera.clone()),
                        "user:vera@example.com".to_string(),
                        "owner",
                    ),
                    (bearer(MASTER), "user:owner".to_string(), "owner"),
                ] {
                    let (status, echoed) =
                        invoke(credential, chat_envelope(WORKSPACE_CHAT_WORKFLOW)).await;
                    assert_eq!(status, StatusCode::OK, "{echoed}");
                    assert_eq!(echoed["graphRole"], role, "{echoed}");
                    assert_eq!(echoed["graphId"], "notes");
                    assert_eq!(echoed["graphOwner"], "user:owner");
                    assert_eq!(echoed["body"]["actorRef"], actor);
                    assert_eq!(echoed["body"]["graph"]["ownerPrincipal"], "user:owner");
                    assert_eq!(echoed["body"]["graph"]["graphId"], "notes");
                    assert_eq!(echoed["body"]["input"]["text"], "hola");
                }

                // Members chat, and only chat.
                let (status, said) =
                    invoke(bearer(&member.token), chat_envelope("build-and-deploy")).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{said}");
                let (status, _) = invoke(bearer(MASTER), chat_envelope("build-and-deploy")).await;
                assert_eq!(status, StatusCode::OK, "an admin starts any workflow");
                for (method, path) in [
                    ("POST", "/services/choreograph/api/workflows/run"),
                    ("POST", "/workflows/runs"),
                    ("GET", "/services/choreograph/api/notebooks"),
                    ("GET", "/services/kg-ultra/health"),
                ] {
                    let response = call(
                        &state,
                        method,
                        path,
                        &[
                            bearer(&member.token),
                            ("content-type", "application/json".into()),
                        ],
                        Body::from("{}"),
                    )
                    .await;
                    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
                }
                let (status, echoed) = json_of(
                    call(
                        &state,
                        "GET",
                        "/services/choreograph/api/agent-sessions/ags-1",
                        &[
                            bearer(&member.token),
                            ("x-sophia-graph-role", "owner".into()),
                        ],
                        Body::empty(),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{echoed}");
                assert!(
                    echoed["graphRole"].is_null(),
                    "no graph named, no role minted"
                );
                let response = call(
                    &state,
                    "GET",
                    "/services/choreograph/api/agent-sessions/x/%2e%2e/%2e%2e/notebooks",
                    &[bearer(&member.token)],
                    Body::empty(),
                )
                .await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);

                // The child's own token is a member's, never the master key.
                let (_, echoed) = json_of(
                    call(
                        &state,
                        "GET",
                        "/services/choreograph/api/env",
                        &[bearer(MASTER)],
                        Body::empty(),
                    )
                    .await,
                )
                .await;
                let service_token = echoed["env"]["MNEMOSYNE_MCP_ACCESS_TOKEN"]
                    .as_str()
                    .unwrap()
                    .to_string();
                assert_ne!(service_token, MASTER);
                let mcp = |call_body: Value| {
                    let state = state.clone();
                    let token = service_token.clone();
                    async move {
                        json_of(
                            super::proxy_tests::call(
                                &state,
                                "POST",
                                "/mcp",
                                &[bearer(&token), ("content-type", "application/json".into())],
                                Body::from(serde_json::to_vec(&call_body).unwrap()),
                            )
                            .await,
                        )
                        .await
                    }
                };
                let (status, listed) =
                    mcp(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
                assert_eq!(status, StatusCode::OK, "{listed}");
                let (status, refused) = mcp(json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "sparql_update", "arguments": { "graph_id": "g", "query": "INSERT DATA {}" } },
                }))
                .await;
                assert_eq!(status, StatusCode::OK);
                assert!(
                    refused
                        .to_string()
                        .contains("missing required scope rdf.update"),
                    "{refused}"
                );

                // /self-host.json says chat is there.
                let (status, described) =
                    json_of(call(&state, "GET", "/self-host.json", &[], Body::empty()).await).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(
                    described["services"]["choreograph"],
                    json!({ "configured": true, "state": "running", "enabled": true })
                );
            });
            state.services.shutdown();
        });
    }

    /// A service whose `service.json` requires a Node.js this computer lacks
    /// is not started: `/self-host.json` says `unavailable` with the reason,
    /// and the proxy answers 503 `service_unavailable` with the same words
    /// (the chat panel shows them).
    #[cfg(unix)]
    #[test]
    fn a_service_without_its_node_is_unavailable_with_the_reason_everywhere() {
        with_profile("no-node", |root| {
            let ui = root.join("ui");
            std::fs::create_dir_all(&ui).unwrap();
            std::fs::write(ui.join("index.html"), "<!doctype html>").unwrap();
            let self_host = SelfHost::from_settings(SelfHostSettings {
                ui_dir: Some(ui.display().to_string()),
                ..SelfHostSettings::default()
            })
            .unwrap();
            let app = crate::test_support::build_mock_app_for_tests(true);
            let state = state(app, root, self_host, CellGraphBoundary::for_test(None));
            let bin = root.join("bin");
            crate::local_service_host::child::put_node_on(&bin, "18.20.4");
            let dir = root.join("services");
            write_service_manifest(
                &dir.join("vehicle"),
                "vehicle",
                &[("PATH", bin.display().to_string())],
                json!({ "memberAccess": "all", "requires": { "node": "22.19" }, "displayName": "Chat" }),
            );
            state.services.pin_services_dir(dir);
            state.services.set_timing(fast_timing());
            state
                .services
                .set_local_api_url("http://127.0.0.1:9".into());
            assert!(state
                .services
                .start("vehicle", &state.app, &state.manifest)
                .is_err());
            let reason = "Chat needs Node.js 22.19 or newer; the node on gardend's PATH is 18.20.4. Put Node.js 22.19 or newer first on gardend's PATH, then restart gardend.";
            crate::app_runtime::async_runtime::block_on(async {
                let (status, described) =
                    json_of(call(&state, "GET", "/self-host.json", &[], Body::empty()).await).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(
                    described["services"]["vehicle"],
                    json!({ "configured": true, "state": "unavailable", "enabled": true, "reason": reason })
                );
                let (status, said) = json_of(
                    call(
                        &state,
                        "POST",
                        "/services/vehicle/g/notes/sessions",
                        &[bearer(MASTER), ("content-type", "application/json".into())],
                        Body::from("{}"),
                    )
                    .await,
                )
                .await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{said}");
                assert_eq!(said["code"], SERVICE_UNAVAILABLE_CODE);
                assert_eq!(said["error"], reason);
            });
            state.services.shutdown();
        });
    }

    /// In a hosted cell the service routes stay denied, even for the master key.
    #[test]
    fn a_hosted_cell_denies_the_service_proxy() {
        with_profile("cell", |root| {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let state = state(
                app,
                root,
                SelfHost::default(),
                CellGraphBoundary::for_test(Some("notes")),
            );
            crate::app_runtime::async_runtime::block_on(async {
                for path in [
                    "/services/choreograph/health",
                    "/services/choreograph/api/invocations",
                ] {
                    let (status, said) =
                        json_of(call(&state, "GET", path, &[bearer(MASTER)], Body::empty()).await)
                            .await;
                    // Refused before any proxying: without the gateway's lease
                    // the cell answers 401; with one, the closed policy's 403
                    // (`restProfileDeniedAnyMethod`, checked by the policy tests).
                    assert!(
                        status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
                        "{path}: {status} {said}"
                    );
                    let said = said.to_string();
                    assert!(
                        said.contains("lease") || said.contains("single-graph"),
                        "{said}"
                    );
                }
            });
        });
    }

    /// Any local service, not only Choreograph: mounted at `/services/<id>`,
    /// told who calls and with what role by the same minted headers, and
    /// reachable by members only when its manifest says `"memberAccess": "all"`.
    #[test]
    fn any_service_gets_the_minted_headers_and_its_declared_member_access() {
        with_profile("generic", |root| {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let state = state(
                app,
                root,
                SelfHost::default(),
                CellGraphBoundary::for_test(None),
            );
            let dir = root.join("services");
            write_service_manifest(
                &dir.join("vehicle"),
                "vehicle",
                &[],
                json!({ "memberAccess": "all" }),
            );
            write_service_manifest(&dir.join("tools"), "tools", &[], json!({}));
            state.services.pin_services_dir(dir);
            state.services.set_timing(fast_timing());
            state
                .services
                .set_local_api_url("http://127.0.0.1:9".into());
            for service_id in ["vehicle", "tools"] {
                state
                    .services
                    .start(service_id, &state.app, &state.manifest)
                    .unwrap();
                wait_service_healthy(&state.services, service_id);
            }
            let member = create_client_token(
                &state.app,
                CreateLoopbackClientTokenInput {
                    label: Some("member".into()),
                    grant_profile_id: Some("member".into()),
                    scopes: None,
                    expires_in_days: None,
                },
            )
            .unwrap();
            crate::app_runtime::async_runtime::block_on(async {
                let get = |path: &'static str, credential: (&'static str, String)| {
                    let state = state.clone();
                    async move {
                        let mut headers = forged();
                        headers.push(credential);
                        json_of(call(&state, "GET", path, &headers, Body::empty()).await).await
                    }
                };
                let (status, echoed) =
                    get("/services/vehicle/sessions/s-1", bearer(&member.token)).await;
                assert_eq!(status, StatusCode::OK, "{echoed}");
                assert_eq!(echoed["path"], "/sessions/s-1");
                assert_eq!(
                    echoed["userId"],
                    format!("token:{}", member.record.token_id)
                );
                assert_eq!(echoed["callerRole"], "editor");
                assert_eq!(echoed["internalServiceOk"], true);
                for stripped in [
                    "graphRole",
                    "graphId",
                    "graphOwner",
                    "cookie",
                    "authorization",
                ] {
                    assert!(echoed[stripped].is_null(), "{stripped} passed: {echoed}");
                }
                let (status, echoed) = get("/services/vehicle/sessions", bearer(MASTER)).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(echoed["callerRole"], "owner");

                // A graph-scoped path: gardend takes the graph off the path and
                // mints it with the caller's role; the forged x-graph-id and
                // x-sophia-graph-role never pass.
                let (status, echoed) = get(
                    "/services/vehicle/g/atopile-led-badge/sessions/s-1",
                    bearer(&member.token),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{echoed}");
                assert_eq!(echoed["path"], "/sessions/s-1");
                assert_eq!(echoed["graphId"], "atopile-led-badge");
                assert_eq!(echoed["graphOwner"], GRAPH_OWNER);
                assert_eq!(echoed["graphRole"], "editor");
                assert_eq!(echoed["callerRole"], "editor");
                let (status, echoed) =
                    get("/services/vehicle/g/atopile-led-badge", bearer(MASTER)).await;
                assert_eq!(status, StatusCode::OK, "{echoed}");
                assert_eq!(echoed["path"], "/");
                assert_eq!(echoed["graphRole"], "owner");
                let (status, said) = get("/services/vehicle/g//sessions", bearer(MASTER)).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
                // An admin-only service is still closed to a member, graph or not.
                let (status, said) = get(
                    "/services/tools/g/atopile-led-badge/x",
                    bearer(&member.token),
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{said}");

                let (status, said) = get("/services/tools/anything", bearer(&member.token)).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{said}");
                let (status, echoed) = get("/services/tools/anything", bearer(MASTER)).await;
                assert_eq!(status, StatusCode::OK, "{echoed}");
                assert_eq!(echoed["userId"], "owner");
                let (status, _) = get("/services/nothing-here/x", bearer(MASTER)).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            });
            state.services.shutdown();
        });
    }

    /// The session door: the owner and a `grapevine-sessions` token reach
    /// Compute's session routes as the owner, on the route's graph, with the
    /// proof of the owner Compute was given; a caller's own identity headers
    /// never pass. A member, read-only, plain `grapevine` or `compute` token
    /// never causes the proof to be sent: refused on the door, and without it
    /// through the generic proxy.
    #[test]
    fn only_the_owner_and_sessions_drive_carry_the_owners_proof() {
        with_profile("session-door", |root| {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let state = state(
                app,
                root,
                SelfHost::from_settings(SelfHostSettings::default()).unwrap(),
                CellGraphBoundary::for_test(None),
            );
            for graph in ["sg", "other"] {
                crate::graph_service::create_graph_service(
                    &state.app,
                    crate::graph_service::CreateGraphInput {
                        graph_id: Some(graph.into()),
                        title: graph.into(),
                        description: None,
                        operation_id: None,
                    },
                )
                .unwrap();
            }
            start_child(&state, root, &[]);
            let issue = |grant: &str, graphs: Option<Vec<String>>| {
                crate::loopback_client_token_service::create_limited_client_token_in(
                    &root.join("profile"),
                    CreateLoopbackClientTokenInput {
                        label: Some(format!("{grant} test")),
                        grant_profile_id: Some(grant.into()),
                        scopes: None,
                        expires_in_days: None,
                    },
                    crate::loopback_client_token_service::TokenLimits {
                        graphs,
                        expires_in_seconds: None,
                    },
                    "test",
                )
                .unwrap()
                .token
            };
            let sg = Some(vec!["sg".to_string()]);
            let sessions = issue("grapevine-sessions", sg.clone());
            let refused = [
                ("member", issue("member", None)),
                ("read-only", issue("read-only", None)),
                ("grapevine", issue("grapevine", sg.clone())),
                ("compute", issue("compute", sg.clone())),
            ];
            crate::app_runtime::async_runtime::block_on(async {
                let send = |token: String, method: &'static str, path: &'static str| {
                    let state = state.clone();
                    async move {
                        let mut headers = forged();
                        headers.push(bearer(&token));
                        headers.push(("content-type", "application/json".into()));
                        let body = if method == "POST" {
                            Body::from(r#"{"threadKey":"t","text":"hi"}"#)
                        } else {
                            Body::empty()
                        };
                        json_of(call(&state, method, path, &headers, body).await).await
                    }
                };
                for token in [MASTER.to_string(), sessions.clone()] {
                    for (method, path, upstream) in [
                        ("POST", "/g/sg/agent-sessions", "/api/agent-sessions"),
                        (
                            "GET",
                            "/g/sg/agent-sessions/thread",
                            "/api/agent-sessions/thread",
                        ),
                        (
                            "GET",
                            "/g/sg/agent-sessions/ags_1",
                            "/api/agent-sessions/ags_1",
                        ),
                        (
                            "POST",
                            "/g/sg/agent-sessions/ags_1/commands",
                            "/api/agent-sessions/ags_1/commands",
                        ),
                    ] {
                        let (status, echoed) = send(token.clone(), method, path).await;
                        assert_eq!(status, StatusCode::OK, "{path}: {echoed}");
                        assert_eq!(echoed["path"], upstream, "{echoed}");
                        assert_eq!(echoed["humanDelegationOk"], true, "{echoed}");
                        assert_eq!(echoed["userId"], "owner");
                        assert_eq!(echoed["graphId"], "sg");
                        assert_eq!(echoed["graphOwner"], "user:owner");
                        assert_eq!(echoed["graphRole"], "owner");
                        assert!(echoed["delegatedToken"].is_null(), "{echoed}");
                        assert!(echoed["cookie"].is_null(), "{echoed}");
                        assert!(echoed["authorization"].is_null(), "{echoed}");
                    }
                }
                // The sessions token reaches its graphs only.
                let (status, _) =
                    send(sessions.clone(), "GET", "/g/other/agent-sessions/thread").await;
                assert_eq!(status, StatusCode::FORBIDDEN);
                for (grant, token) in &refused {
                    for (method, path) in [
                        ("POST", "/g/sg/agent-sessions"),
                        ("GET", "/g/sg/agent-sessions/ags_1/events"),
                        ("POST", "/g/sg/agent-sessions/ags_1/commands"),
                    ] {
                        let (status, echoed) = send(token.clone(), method, path).await;
                        assert_eq!(status, StatusCode::FORBIDDEN, "{grant} {path}: {echoed}");
                        assert!(echoed["humanDelegationOk"].is_null(), "{grant}: {echoed}");
                    }
                    // Through the generic proxy: refused, or without the proof.
                    let (status, echoed) = send(
                        token.clone(),
                        "GET",
                        "/services/choreograph/api/agent-sessions/ags_1/commands",
                    )
                    .await;
                    if status == StatusCode::OK {
                        assert_eq!(echoed["humanDelegationOk"], false, "{grant}: {echoed}");
                        assert!(echoed["humanDelegation"].is_null(), "{grant}: {echoed}");
                    } else {
                        assert_eq!(status, StatusCode::FORBIDDEN, "{grant}: {echoed}");
                    }
                }
                // Nor does the owner's own call through the generic proxy.
                let (status, echoed) = send(
                    MASTER.to_string(),
                    "GET",
                    "/services/choreograph/api/agent-sessions/ags_1/commands",
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert!(echoed["humanDelegation"].is_null(), "{echoed}");
            });
            state.services.shutdown();
        });
    }

    /// A service that asks for it (`"delegateCaller": true`) gets, on every
    /// graph-scoped request, a delegation token for gardend's `/mcp` that
    /// acts for the caller on that graph only: the caller's own copy of the
    /// header never passes; the token lists no graph argument and fills its
    /// graph in; another graph and profile-wide tools are refused; a viewer's
    /// token cannot write (gardend refuses it, whatever the service asks);
    /// the audit log names the person, through the service, where the
    /// service's own token names the service; it is no credential anywhere
    /// else, and it dies with the service.
    #[test]
    fn a_delegation_token_acts_for_the_caller_on_its_graph_only() {
        with_profile("delegation", |root| {
            let app = crate::test_support::build_mock_app_for_tests(true);
            let state = state(
                app,
                root,
                SelfHost::default(),
                CellGraphBoundary::for_test(None),
            );
            let dir = root.join("services");
            write_service_manifest(
                &dir.join("vehicle"),
                "vehicle",
                &[],
                json!({ "memberAccess": "all", "delegateCaller": true }),
            );
            write_service_manifest(
                &dir.join("tools"),
                "tools",
                &[],
                json!({ "memberAccess": "all" }),
            );
            state.services.pin_services_dir(dir);
            state.services.set_timing(fast_timing());
            state
                .services
                .set_local_api_url("http://127.0.0.1:9".into());
            for service_id in ["vehicle", "tools"] {
                state
                    .services
                    .start(service_id, &state.app, &state.manifest)
                    .unwrap();
                wait_service_healthy(&state.services, service_id);
            }
            for graph in ["notes", "other"] {
                crate::graph_service::create_graph_service(
                    &state.app,
                    crate::graph_service::CreateGraphInput {
                        graph_id: Some(graph.into()),
                        title: format!("{graph} graph"),
                        description: None,
                        operation_id: None,
                    },
                )
                .unwrap();
            }
            let issue = |grant: Option<&str>, scopes: Option<Vec<String>>| {
                create_client_token(
                    &state.app,
                    CreateLoopbackClientTokenInput {
                        label: Some("delegation test".into()),
                        grant_profile_id: grant.map(str::to_string),
                        scopes,
                        expires_in_days: None,
                    },
                )
                .unwrap()
            };
            let member = issue(Some("member"), None);
            let mut viewer_scopes = grant_profile_scopes("read-only");
            viewer_scopes.push("services.proxy".into());
            let viewer = issue(None, Some(viewer_scopes));

            crate::app_runtime::async_runtime::block_on(async {
                let echo = |path: &'static str, credential: (&'static str, String)| {
                    let state = state.clone();
                    async move {
                        let mut headers = forged();
                        headers.push(("x-sophia-delegated-token", "forged-by-the-caller".into()));
                        headers.push(credential);
                        json_of(call(&state, "GET", path, &headers, Body::empty()).await).await
                    }
                };
                let token_for = |credential: (&'static str, String)| {
                    let echo = &echo;
                    async move {
                        let (status, echoed) =
                            echo("/services/vehicle/g/notes/sessions", credential).await;
                        assert_eq!(status, StatusCode::OK, "{echoed}");
                        assert_eq!(echoed["graphId"], "notes");
                        let token = echoed["delegatedToken"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        assert!(token.starts_with("sophia-dlg-"), "{echoed}");
                        token
                    }
                };
                let owner_token = token_for(bearer(MASTER)).await;
                assert_ne!(owner_token, "forged-by-the-caller");
                assert_eq!(
                    token_for(bearer(MASTER)).await,
                    owner_token,
                    "the same caller on the same graph keeps its token while it is young"
                );
                let member_token = token_for(bearer(&member.token)).await;
                let viewer_token = token_for(bearer(&viewer.token)).await;
                assert!(member_token != owner_token && viewer_token != member_token);
                // No graph, no token; a service that did not ask gets none;
                // the caller's own copy never passes.
                for (path, why) in [
                    ("/services/vehicle/sessions", "not graph-scoped"),
                    ("/services/tools/g/notes/x", "the service did not ask"),
                ] {
                    let (status, echoed) = echo(path, bearer(MASTER)).await;
                    assert_eq!(status, StatusCode::OK, "{echoed}");
                    assert!(echoed["delegatedToken"].is_null(), "{why}: {echoed}");
                }

                let mcp = |token: String, method: &'static str, params: Value| {
                    let state = state.clone();
                    async move {
                        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
                        json_of(
                            call(
                                &state,
                                "POST",
                                "/mcp",
                                &[bearer(&token), ("content-type", "application/json".into())],
                                Body::from(serde_json::to_vec(&body).unwrap()),
                            )
                            .await,
                        )
                        .await
                    }
                };
                let tool = |token: &String, name: &'static str, arguments: Value| {
                    mcp(
                        token.clone(),
                        "tools/call",
                        json!({ "name": name, "arguments": arguments }),
                    )
                };
                let listed_names = |listed: &Value| {
                    listed["result"]["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|tool| tool["name"].as_str().unwrap().to_string())
                        .collect::<Vec<_>>()
                };

                // tools/list: no graph argument anywhere, nothing profile-wide,
                // and for the viewer no tool that writes.
                let (status, listed) = mcp(owner_token.clone(), "tools/list", json!({})).await;
                assert_eq!(status, StatusCode::OK, "{listed}");
                assert_eq!(listed["result"]["_meta"]["sophia.boundGraph"], "notes");
                let owner_tools = listed_names(&listed);
                for schema in listed["result"]["tools"].as_array().unwrap() {
                    let schema = schema["inputSchema"].to_string();
                    assert!(
                        !schema.contains("\"graphId\"") && !schema.contains("\"graph_id\""),
                        "{schema}"
                    );
                }
                assert!(owner_tools.iter().any(|name| name == "create_document"));
                assert!(owner_tools.iter().any(|name| name == "datasheet_facts"));
                assert!(!owner_tools.iter().any(|name| name == "list_graphs"));
                let (_, listed) = mcp(viewer_token.clone(), "tools/list", json!({})).await;
                let viewer_tools = listed_names(&listed);
                assert!(viewer_tools.iter().any(|name| name == "read_document"));
                for writer in [
                    "create_document",
                    "write_document",
                    "edit_comment",
                    "create_wires",
                ] {
                    assert!(!viewer_tools.iter().any(|name| name == writer), "{writer}");
                }

                // (i) a write through a delegation token is the caller's.
                for (token, title) in [
                    (&owner_token, "Written for the owner"),
                    (&member_token, "Written for the member"),
                ] {
                    let (status, created) =
                        tool(token, "create_document", json!({ "title": title })).await;
                    assert_eq!(status, StatusCode::OK);
                    assert!(created["error"].is_null(), "{created}");
                }
                // (ii) the viewer's token cannot write, whatever the service
                // asks: gardend refuses it.
                let (_, refused) = tool(
                    &viewer_token,
                    "create_document",
                    json!({ "title": "Not for a viewer" }),
                )
                .await;
                assert!(
                    refused["error"]["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("missing required scope")
                            && message.contains(".write.crdt")),
                    "{refused}"
                );
                // (iii) the graph is gardend's to fill in: none named, the
                // bound one read; another graph or every graph refused.
                let (_, listed) = tool(&viewer_token, "list_documents", json!({})).await;
                assert!(listed["error"].is_null(), "{listed}");
                let listed = listed.to_string();
                assert!(
                    listed.contains("Written for the owner")
                        && listed.contains("Written for the member"),
                    "{listed}"
                );
                assert!(!listed.contains("Not for a viewer"));
                for (name, arguments, said) in [
                    (
                        "list_documents",
                        json!({ "graphId": "other" }),
                        "bound to the graph \"notes\"",
                    ),
                    (
                        "read_document",
                        json!({ "graph_id": "other", "documentId": "x" }),
                        "bound to the graph \"notes\"",
                    ),
                    (
                        "list_graphs",
                        json!({}),
                        "reaches beyond the graph \"notes\"",
                    ),
                ] {
                    let (_, refused) = tool(&owner_token, name, arguments).await;
                    assert!(
                        refused["error"]["message"]
                            .as_str()
                            .is_some_and(|message| message.contains(said)),
                        "{name}: {refused}"
                    );
                }

                // The old way: the service's own process token, attributed to
                // the service.
                let (_, echoed) = echo("/services/vehicle/api/env", bearer(MASTER)).await;
                let service_token = echoed["env"]["MNEMOSYNE_MCP_ACCESS_TOKEN"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let (_, created) = tool(
                    &service_token,
                    "create_document",
                    json!({ "graphId": "notes", "title": "Written by the service" }),
                )
                .await;
                assert!(created["error"].is_null(), "{created}");

                // The audit log names who: every CRDT write and every write
                // tool call a delegation token made.
                let events = serde_json::to_value(
                    crate::loopback_audit_log::list_loopback_audit_events(state.app.clone(), None)
                        .unwrap(),
                )
                .unwrap();
                let rows = events.as_array().unwrap();
                let crdt_actors = rows
                    .iter()
                    .filter(|row| {
                        row["category"] == "crdt.operation" && row["outcome"] == "succeeded"
                    })
                    .map(|row| {
                        (
                            row["actor"].as_str().unwrap().to_string(),
                            row["details"]["via"].clone(),
                        )
                    })
                    .collect::<Vec<_>>();
                let member_id = format!("token:{}", member.record.token_id);
                for expected in [
                    ("owner".to_string(), json!("service:vehicle")),
                    (member_id.clone(), json!("service:vehicle")),
                    ("service:vehicle".to_string(), Value::Null),
                ] {
                    assert!(
                        crdt_actors.contains(&expected),
                        "{expected:?} in {crdt_actors:?}"
                    );
                }
                assert!(
                    !crdt_actors
                        .iter()
                        .any(|(actor, _)| actor == "local-runtime"),
                    "{crdt_actors:?}"
                );
                let calls = rows
                    .iter()
                    .filter(|row| row["category"] == "mcp.tools.call")
                    .map(|row| {
                        (
                            row["actor"].as_str().unwrap().to_string(),
                            row["action"].as_str().unwrap().to_string(),
                            row["outcome"].as_str().unwrap().to_string(),
                            row["targetId"].clone(),
                            row["details"]["via"].clone(),
                        )
                    })
                    .collect::<Vec<_>>();
                let viewer_id = format!("token:{}", viewer.record.token_id);
                for (actor, outcome) in [
                    ("owner".to_string(), "succeeded"),
                    (member_id.clone(), "succeeded"),
                    (viewer_id.clone(), "failed"),
                ] {
                    let expected = (
                        actor,
                        "create_document".to_string(),
                        outcome.to_string(),
                        json!("notes"),
                        json!("service:vehicle"),
                    );
                    assert!(calls.contains(&expected), "{expected:?} in {calls:?}");
                }
                assert!(
                    !calls.iter().any(|call| call.1 == "list_documents"),
                    "reads are not audited: {calls:?}"
                );

                // A delegation token is no credential anywhere but /mcp.
                for (method, path) in [
                    ("GET", "/services/vehicle/g/notes/sessions"),
                    ("GET", "/api/services/vehicle/status"),
                ] {
                    let response =
                        call(&state, method, path, &[bearer(&owner_token)], Body::empty()).await;
                    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
                }
                // A revoked client token takes its delegations with it.
                crate::loopback_client_token_service::revoke_client_token(
                    &state.app,
                    crate::loopback_client_token_types::RevokeLoopbackClientTokenInput {
                        token_id: member.record.token_id.clone(),
                    },
                )
                .unwrap();
                let (status, said) = mcp(member_token.clone(), "tools/list", json!({})).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{said}");
                let (status, _) = mcp(owner_token.clone(), "tools/list", json!({})).await;
                assert_eq!(status, StatusCode::OK);
                // It dies with the service process it was handed to.
                state.services.stop("vehicle", &state.app).unwrap();
                let (status, said) = mcp(owner_token.clone(), "tools/list", json!({})).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{said}");
            });
            state.services.shutdown();
        });
    }
}

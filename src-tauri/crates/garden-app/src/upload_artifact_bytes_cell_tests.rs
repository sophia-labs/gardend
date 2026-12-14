//! `upload_artifact_bytes` on a hosted cell, through the real router with a
//! gateway lease, the path a hosted agent's `tools/call` takes. Before this
//! tool a graph-bound caller had no way to store a file's original bytes over
//! MCP: `upload_artifact` names a path on the engine's machine and is refused
//! in cell mode, and `create_artifact_text` takes UTF-8 text only, so an
//! `.xlsx` or `.docx` could only go in as text (2026-12-14).
use super::*;
use axum::{body::Body, http::Request};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use tower::ServiceExt;

const GRAPH: &str = "upload-bytes-cell-fixture-20261214";
const OWNER: &str = "user:upload-bytes-cell-owner-20261214";
const SECRET: &[u8] = b"upload-bytes-cell-test-secret-at-least-32-bytes";
const TOKEN: &str = "upload-bytes-cell-disposable-token";
const ANSWER_WITHIN: std::time::Duration = std::time::Duration::from_secs(20);
const DOCX_MIME: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

fn lease() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let claims = json!({"iss":"pn-gateway","aud":"gardend-cell","sub":OWNER,"owner":OWNER,
        "graphId":GRAPH,"generation":1,"cellId":bound_cell_id(OWNER,GRAPH,1),"role":"editor",
        "policyRevision":1,"registryRevision":1,"sessionId":"upload-bytes-test","iat":now,"exp":now+600});
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
    let signed = format!("{header}.{payload}");
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET).unwrap();
    mac.update(signed.as_bytes());
    format!(
        "{signed}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}

fn state_for(profile: &std::path::Path) -> Arc<LoopbackState> {
    let app = crate::test_support::build_mock_cell_app_for_tests(GRAPH, OWNER, 1);
    let boundary = Arc::new(
        CellGraphBoundary::new_with_binding(
            Some(GRAPH.into()),
            Some(OWNER.into()),
            Some(1),
            Some(1),
            Some(SECRET.to_vec()),
        )
        .unwrap(),
    );
    let jobs = Arc::new(
        crate::local_jobs::LocalJobRegistry::new_bound(profile.join("jobs"), &boundary).unwrap(),
    );
    let grant = crate::loopback_token_grants::session_all_token_grant();
    let manifest = crate::loopback_state::LoopbackManifest {
        runtime_profile: "test",
        bind_host: "127.0.0.1",
        port: 0,
        api_url: "test".into(),
        mcp_url: "test".into(),
        openapi_url: "test".into(),
        token: TOKEN.into(),
        pid: 0,
        started_at: "test".into(),
        manifest_path: "test".into(),
        auth_header: "test",
        token_audience: "test",
        token_storage: "test",
        security_warning: "test",
        cell_graph_id: Some(GRAPH.into()),
        cell_owner: Some(OWNER.into()),
        cell_generation: Some(1),
        cell_registry_revision: Some(1),
        capabilities: grant.scopes.clone(),
        token_scope_mode: grant.scope_mode,
        token_scopes: grant.scopes,
        scope_details: grant.scope_details,
        grant_profiles: grant.grant_profiles,
    };
    Arc::new(LoopbackState {
        app,
        token: TOKEN.into(),
        manifest,
        jobs,
        services: Arc::new(crate::local_service_host::LocalServiceHost::default()),
        lifecycle: Arc::new(crate::cell_lifecycle::CellLifecycle::new()),
        cell_graph: boundary,
        self_host: Default::default(),
    })
}

/// One request through the real router, bounded; the raw answer.
async fn call_raw(
    state: &Arc<LoopbackState>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("x-sophia-cell-lease", lease());
    let body = match body {
        Some(value) => {
            request = request.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&value).unwrap())
        }
        None => Body::empty(),
    };
    let response = tokio::time::timeout(
        ANSWER_WITHIN,
        crate::loopback_router::loopback_router(state.clone()).oneshot(request.body(body).unwrap()),
    )
    .await
    .unwrap_or_else(|_| panic!("{method} {path} did not answer within {ANSWER_WITHIN:?}"))
    .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

/// A JSON-RPC call to /mcp; the whole reply (result or error).
async fn rpc(state: &Arc<LoopbackState>, method: &str, params: Value) -> Value {
    let (status, bytes) = call_raw(
        state,
        "POST",
        "/mcp",
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn tool(state: &Arc<LoopbackState>, name: &str, arguments: Value) -> Value {
    rpc(
        state,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await
}

/// Bytes no text path survives: every byte value, a zip's local-file header
/// in front (as an .xlsx or .docx starts), and a NUL-heavy tail.
fn binary_fixture(len: usize) -> Vec<u8> {
    let mut bytes = b"PK\x03\x04\x14\x00\x06\x00".to_vec();
    let mut x: u32 = 0x9e37_79b9;
    while bytes.len() < len {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        bytes.push((x >> 24) as u8);
    }
    bytes.extend((0u8..=255).collect::<Vec<_>>());
    bytes.extend(std::iter::repeat(0u8).take(64));
    bytes
}

/// Base64 the way a mail client wraps it: 76 characters a line, CRLF.
fn wrapped_base64(bytes: &[u8]) -> String {
    STANDARD
        .encode(bytes)
        .as_bytes()
        .chunks(76)
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn error_message(reply: &Value) -> String {
    reply["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error: {reply}"))
        .to_string()
}

async fn hosted_cell_case() {
    let app = crate::test_support::build_mock_cell_app_for_tests(GRAPH, OWNER, 1);
    crate::graph_service::create_graph_service(
        &app,
        crate::graph_service::CreateGraphInput {
            graph_id: Some(GRAPH.into()),
            title: "Upload bytes fixture".into(),
            description: None,
            operation_id: None,
        },
    )
    .unwrap();
    drop(app);
    let profile = std::path::PathBuf::from(std::env::var_os("GARDEN_PROFILE_DIR").unwrap());
    let state = state_for(&profile);

    // The cell offers the bytes tool and not the host-path one.
    let listed = rpc(&state, "tools/list", json!({})).await;
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("{listed}"))
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"upload_artifact_bytes"), "{names:?}");
    assert!(!names.contains(&"upload_artifact"), "{names:?}");

    // The cause, as it was: the host-path tool is refused and says to send bytes.
    let refused = tool(
        &state,
        "upload_artifact",
        json!({"graphId": GRAPH, "file_path": "/etc/hostname"}),
    )
    .await;
    assert!(
        error_message(&refused).contains("upload_artifact"),
        "{refused}"
    );

    // An .xlsx's bytes, wrapped base64, in one call: stored as they are.
    let xlsx = binary_fixture(300 * 1024);
    let stored = tool(
        &state,
        "upload_artifact_bytes",
        json!({"graph_id": GRAPH, "filename": "budget.xlsx", "label": "Budget",
            "content_base64": wrapped_base64(&xlsx)}),
    )
    .await;
    assert!(stored["error"].is_null(), "{stored}");
    let out = &stored["result"]["structuredContent"];
    let id = out["artifactId"]
        .as_str()
        .unwrap_or_else(|| panic!("{stored}"));
    assert!(id.starts_with("file-"), "{out}");
    assert!(out["issue"].as_str().unwrap().starts_with("rev-"), "{out}");
    assert_eq!(
        out["sha256"],
        format!("{:x}", Sha256::digest(&xlsx)),
        "{out}"
    );
    assert_eq!(out["sizeBytes"], xlsx.len(), "{out}");
    assert_eq!(out["filename"], "budget.xlsx");
    assert_eq!(out["label"], "Budget");
    assert!(out.get("ingest").is_none(), "{out}");

    // The original download gives back exactly those bytes.
    let (status, downloaded) = call_raw(
        &state,
        "GET",
        &format!("/artifacts/{GRAPH}/{id}/download"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        downloaded == xlsx,
        "downloaded bytes differ from the uploaded ones"
    );

    // A .docx keeps its type; the graph argument may be left to the binding.
    let docx = binary_fixture(40 * 1024);
    let stored = tool(
        &state,
        "upload_artifact_bytes",
        json!({"filename": "letter.docx", "content_base64": STANDARD.encode(&docx)}),
    )
    .await;
    let out = &stored["result"]["structuredContent"];
    assert_eq!(out["mimeType"], DOCX_MIME, "{stored}");
    let id = out["artifactId"].as_str().unwrap();
    let (_, downloaded) = call_raw(
        &state,
        "GET",
        &format!("/artifacts/{GRAPH}/{id}/download"),
        None,
    )
    .await;
    assert!(downloaded == docx);

    // Refusals: each names what was wrong, and nothing is stored.
    let too_big = STANDARD.encode(vec![
        7u8;
        crate::artifact_upload_service::MCP_UPLOAD_BYTES_MAX + 1
    ]);
    for (arguments, needle) in [
        (
            json!({"filename": "a.xlsx", "content_base64": "not*base64!"}),
            "not base64",
        ),
        (
            json!({"filename": "a.xlsx", "content_base64": ""}),
            "Empty file",
        ),
        (
            json!({"content_base64": STANDARD.encode(b"x")}),
            "filename is required",
        ),
        (json!({"filename": "a.xlsx"}), "content_base64 is required"),
        (
            json!({"filename": "a.xlsx", "content_base64": STANDARD.encode(b"x"), "ingest": "yes"}),
            "ingest",
        ),
        (
            json!({"filename": "a.xlsx", "content_base64": too_big}),
            "too large",
        ),
        (
            json!({"graphId": "some-other-graph", "filename": "a.xlsx",
                "content_base64": STANDARD.encode(b"x")}),
            "graph not found in this cell",
        ),
    ] {
        let reply = tool(&state, "upload_artifact_bytes", arguments.clone()).await;
        let message = error_message(&reply);
        assert!(message.contains(needle), "{needle}: {message}");
    }
    let workspace = tool(&state, "get_workspace", json!({"graphId": GRAPH})).await;
    let artifacts = workspace["result"]["structuredContent"]["artifacts"]
        .as_array()
        .map(Vec::len)
        .unwrap_or_else(|| panic!("{workspace}"));
    assert_eq!(
        artifacts, 2,
        "only the two good uploads are stored: {workspace}"
    );
}

#[test]
fn a_hosted_agent_stores_an_office_file_with_its_original_bytes() {
    let _serial = crate::test_support::profile_env_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = std::env::temp_dir().join(format!("garden-upload-bytes-{}", uuid::Uuid::new_v4()));
    let profile = root.join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    std::env::set_var("GARDEN_PROFILE_DIR", &profile);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(hosted_cell_case())
    }));
    std::env::remove_var("GARDEN_PROFILE_DIR");
    let _ = std::fs::remove_dir_all(&root);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

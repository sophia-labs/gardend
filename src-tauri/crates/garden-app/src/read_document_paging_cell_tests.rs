//! Paging a document through the real router and the real dispatcher (2026-12-11, W5 §7): `read_document` answers a
//! `nextCursor` (the envelope's name for the engine's `nextOffset`), and a client that passes it back as `cursor`
//! gets the next page, to the end, with every character once. Before the fix `cursor` meant a block offset for
//! `ids_only` only, so a client following `nextCursor` re-read the first page for ever.
use super::*;
use axum::{body::Body, http::Request};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use tower::ServiceExt;

const GRAPH: &str = "paging-cell-fixture-20261212";
const OWNER: &str = "user:paging-cell-owner-20261212";
const SECRET: &[u8] = b"paging-cell-test-secret-at-least-32-bytes";
const TOKEN: &str = "paging-cell-disposable-token";
const ANSWER_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// A gateway lease for `sub`, an editor of the owner's graph.
fn editor_lease_for(sub: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let claims = json!({"iss":"pn-gateway","aud":"gardend-cell","sub":sub,"owner":OWNER,
        "graphId":GRAPH,"generation":1,"cellId":bound_cell_id(OWNER,GRAPH,1),"role":"editor",
        "policyRevision":1,"registryRevision":1,"sessionId":"paging-test","iat":now,"exp":now+600});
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

/// One request through the real router; a reply that does not come within
/// `ANSWER_WITHIN` fails the test (the operation is parked for retry).
async fn send(state: &Arc<LoopbackState>, path: &str, body: Value) -> (StatusCode, Value) {
    send_as(state, OWNER, path, body).await
}

async fn send_as(
    state: &Arc<LoopbackState>,
    sub: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("x-sophia-cell-lease", editor_lease_for(sub))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = tokio::time::timeout(
        ANSWER_WITHIN,
        crate::loopback_router::loopback_router(state.clone()).oneshot(request),
    )
    .await
    .unwrap_or_else(|_| panic!("POST {path} did not answer within {ANSWER_WITHIN:?}: {body}"))
    .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn call_tool(state: &Arc<LoopbackState>, name: &str, arguments: Value) -> Value {
    let (status, reply) = send(
        state,
        "/mcp",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": name, "arguments": arguments}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{name}: {reply}");
    assert!(reply.get("error").is_none(), "{name}: {reply}");
    reply["result"]["structuredContent"].clone()
}

#[test]
fn a_paged_read_document_answers_a_next_cursor_the_client_can_page_on() {
    let _serial = crate::test_support::profile_env_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = std::env::temp_dir().join(format!("garden-paging-cell-{}", uuid::Uuid::new_v4()));
    let profile = root.join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    std::env::set_var("GARDEN_PROFILE_DIR", &profile);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::app_runtime::async_runtime::block_on(async {
            let app = crate::test_support::build_mock_cell_app_for_tests(GRAPH, OWNER, 1);
            crate::graph_service::create_graph_service(
                &app,
                crate::graph_service::CreateGraphInput {
                    graph_id: Some(GRAPH.into()),
                    title: "Paging fixture".into(),
                    description: None,
                    operation_id: None,
                },
            )
            .unwrap();
            drop(app);
            let state = state_for(&profile);
            paged_read(&state).await;
        })
    }));
    std::env::remove_var("GARDEN_PROFILE_DIR");
    let _ = std::fs::remove_dir_all(&root);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

async fn paged_read(state: &Arc<LoopbackState>) {
    call_tool(
        state,
        "create_document",
        json!({"documentId": "paged", "title": "Paged"}),
    )
    .await;
    let markdown: String = (0..40)
        .map(|n| {
            format!(
                "Paragraph {n}: the quick brown fox jumps over the lazy dog, again and again.\n\n"
            )
        })
        .collect();
    call_tool(
        state,
        "write_document",
        json!({"documentId": "paged", "content": markdown}),
    )
    .await;

    let whole = call_tool(
        state,
        "read_document",
        json!({"documentId": "paged", "format": "markdown"}),
    )
    .await;
    assert_eq!(
        whole["nextCursor"],
        Value::Null,
        "one page holds the document: {whole}"
    );
    let full = whole["content"].as_str().unwrap().to_string();
    assert!(
        full.chars().count() > 1_000,
        "the fixture must need several pages"
    );

    let mut assembled = String::new();
    let mut cursor: Option<Value> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        assert!(pages < 100, "paging does not end: {assembled:?}");
        let mut arguments = json!({"documentId": "paged", "format": "markdown", "maxChars": 400});
        if let Some(cursor) = &cursor {
            arguments["cursor"] = cursor.clone();
        }
        let page = call_tool(state, "read_document", arguments).await;
        assembled.push_str(page["content"].as_str().unwrap());
        match &page["nextCursor"] {
            Value::Null => break,
            next => {
                assert!(next.is_string(), "nextCursor is an opaque string: {page}");
                assert_ne!(
                    Some(next),
                    cursor.as_ref(),
                    "the cursor did not advance: {page}"
                );
                cursor = Some(next.clone());
            }
        }
    }
    assert!(
        pages > 2,
        "the document should have taken several pages, took {pages}"
    );
    assert_eq!(assembled, full, "the pages, joined, are the document");
}

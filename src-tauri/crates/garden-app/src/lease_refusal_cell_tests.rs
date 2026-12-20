//! A refused lease (2026-12-11): through the REAL router and the single-graph cell boundary, a request whose lease is
//! refused answers 401 with the body code `cell_lease_refused` and a coarse reason (no claim values), and it does not
//! move the cell's idle clock; a verified foreground request does. An engine on a VM whose clock runs a few seconds
//! behind the minting clock accepts leases (the allowance is 30 s). Same technique as `files_rudiments_tests.rs`.
use super::*;
use axum::{body::Body, http::Request};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use std::time::Duration;
use tower::ServiceExt;

const GRAPH: &str = "lease-refusal-fixture-20261211";
const OWNER: &str = "user:lease-refusal-owner-20261211";
const SECRET: &[u8] = b"lease-refusal-test-secret-at-least-32-bytes";
const TOKEN: &str = "lease-refusal-disposable-token";
const PAUSE: Duration = Duration::from_millis(400);

/// A lease signed with the cell's secret; `iat` and `exp` are offsets from now (seconds, may be negative).
fn lease_at(iat_offset: i64, exp_offset: i64, tweak: impl FnOnce(&mut Value)) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut claims = json!({"iss":"pn-gateway","aud":"gardend-cell","sub":OWNER,"owner":OWNER,
        "graphId":GRAPH,"generation":1,"cellId":bound_cell_id(OWNER,GRAPH,1),"role":"editor",
        "policyRevision":1,"registryRevision":1,"sessionId":"lease-refusal-test",
        "iat":now+iat_offset,"exp":now+exp_offset});
    tweak(&mut claims);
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

async fn get_with(state: &Arc<LoopbackState>, lease: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("GET")
        .uri("/api/capabilities")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("x-sophia-cell-lease", lease)
        .body(Body::empty())
        .unwrap();
    let response = crate::loopback_router::loopback_router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn idle_ms(state: &Arc<LoopbackState>) -> u128 {
    state.lifecycle.snapshot().idle_for.as_millis()
}

#[test]
fn a_refused_lease_answers_the_distinct_code_with_a_coarse_reason_and_no_claim_values() {
    let dir = std::env::temp_dir().join(format!("lease-refusal-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = state_for(&dir);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        for (what, reason, lease) in [
            (
                "a wrong graph",
                "binding",
                lease_at(0, 60, |c| c["graphId"] = json!("foreign")),
            ),
            (
                "a revision below the cell's",
                "revision",
                lease_at(0, 60, |c| c["registryRevision"] = json!(0)),
            ),
            (
                "another issuer",
                "issuer",
                lease_at(0, 60, |c| c["iss"] = json!("someone")),
            ),
            (
                "no principal",
                "principal",
                lease_at(0, 60, |c| c["sub"] = json!(" ")),
            ),
            (
                "an iat 90 s ahead",
                "clock_ahead",
                lease_at(90, 150, |_| {}),
            ),
            ("an exp 90 s behind", "expired", lease_at(-150, -90, |_| {})),
            ("not a token", "malformed", "garbage".to_string()),
        ] {
            let (status, body) = get_with(&state, &lease).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}");
            assert_eq!(body["code"], "cell_lease_refused", "{what}");
            assert_eq!(body["reason"], reason, "{what}");
            // the coarse reason only: no clock, no claim value
            let text = body.to_string();
            assert!(
                !text.contains(OWNER) && !text.contains(GRAPH) && !text.contains("iat"),
                "{what}: {text}"
            );
        }
    });
}

#[test]
fn a_clock_a_few_seconds_behind_the_minting_clock_is_accepted_and_a_refused_request_is_not_activity(
) {
    let dir = std::env::temp_dir().join(format!("lease-refusal-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = state_for(&dir);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        // the engine's clock 8 s behind the minting clock (the 2026-12-11 incident): iat is 8 s ahead; accepted
        let (status, _) = get_with(&state, &lease_at(8, 68, |_| {})).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a lease minted 8 s ahead of this clock verifies"
        );
        // refused requests are not activity: the idle clock keeps running through them
        tokio::time::sleep(PAUSE).await;
        let before = idle_ms(&state);
        assert!(
            before >= PAUSE.as_millis(),
            "the idle clock should have run: {before} ms"
        );
        for _ in 0..3 {
            let (status, _) = get_with(&state, &lease_at(90, 150, |_| {})).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        assert!(
            idle_ms(&state) >= before,
            "a refused request moved the idle clock"
        );
        // a verified request is
        let (status, _) = get_with(&state, &lease_at(0, 60, |_| {})).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            idle_ms(&state) < before,
            "a verified request did not move the idle clock"
        );
    });
}

#[test]
fn a_marked_poll_holds_its_response_lease_without_extending_the_idle_window() {
    let dir = std::env::temp_dir().join(format!("activity-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = state_for(&dir);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let router = crate::loopback_router::loopback_router(state.clone());
        let get = |lease: String, marks: &[&str]| {
            let mut request = Request::builder()
                .uri("/api/capabilities")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("x-sophia-cell-lease", lease);
            for value in marks {
                request = request.header("x-sophia-activity", *value);
            }
            router.clone().oneshot(request.body(Body::empty()).unwrap())
        };
        tokio::time::sleep(PAUSE).await;
        for (mark, bad_lease, cancel) in [
            ("background", false, false),
            ("  BaCkGrOuNd ", false, true),
            ("background", true, false),
        ] {
            let before = state.lifecycle.snapshot().idle_for;
            let begin = std::time::Instant::now();
            let lease = if bad_lease {
                lease_at(-120, -60, |_| {})
            } else {
                lease_at(0, 60, |_| {})
            };
            let result = get(lease, &[mark]).await.unwrap();
            assert_eq!(
                result.status(),
                if bad_lease {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::OK
                }
            );
            // Still serving a body. This admission still prevents a drain.
            let during = state.lifecycle.snapshot();
            assert_eq!(during.in_flight_requests, 1);
            assert!(during.idle_for >= before);
            if cancel {
                drop(result);
            } else {
                let bytes = axum::body::to_bytes(result.into_body(), 4 * 1024 * 1024)
                    .await
                    .unwrap();
                assert!(!bytes.is_empty());
            }
            let elapsed = begin.elapsed();
            let after = state.lifecycle.snapshot();
            assert_eq!(after.in_flight_requests, 0);
            assert!(after.idle_for >= before + elapsed, "poll changed the clock");
        }
        for marks in [
            vec![],
            vec!["backgrounded"],
            vec!["background", "foreground"],
            vec!["background, background"],
        ] {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let begin = std::time::Instant::now();
            let result = get(lease_at(0, 60, |_| {}), &marks).await.unwrap();
            assert_eq!(result.status(), StatusCode::OK);
            assert!(state.lifecycle.snapshot().idle_for <= begin.elapsed());
            tokio::time::sleep(Duration::from_millis(10)).await;
            let finish = std::time::Instant::now();
            drop(result);
            assert!(state.lifecycle.snapshot().idle_for <= finish.elapsed());
        }
    });
    drop(state);
    drop(runtime);
    std::fs::remove_dir_all(dir).unwrap();
}

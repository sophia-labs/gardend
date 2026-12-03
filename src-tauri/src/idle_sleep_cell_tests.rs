//! Sleep that sleeps: through the real router over real HTTP and WebSocket, a cell with an idle
//! time-to-live closes a socket that has carried no document edit for that period (close code
//! 4408, only awareness and protocol traffic do not count), does not let such a socket (or any
//! background work) postpone its idle exit, keeps a socket that edits, and reports what happened on
//! `GET /health`. With no idle time-to-live set (the desktop app, plain `gardend serve`) nothing
//! closes. The room helpers are the Viewer rooms tests'. No mocks.
use super::viewer_rooms_cell_tests::{
    block_on, connect, create_fixture_graph, fill, lease, paragraph, send_awareness, serve,
    state_for, sync, with_cell, Socket, DOC, GRAPH, OWNER, TOKEN,
};
use super::*;
use crate::crdt_engine::rooms::SOCKET_IDLE_CLOSE;
use axum::{body::Body, http::Request};
use futures_util::SinkExt;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message as Ws;
use tower::ServiceExt;
use yrs::{
    sync::{Message as YMessage, SyncMessage},
    updates::encoder::Encode,
    Doc, ReadTxn, Transact,
};

/// The idle period of these tests: long enough to be robust on a loaded machine, short enough
/// that each scenario ends in seconds.
const TTL: Duration = Duration::from_secs(2);

fn doc_path() -> String {
    format!("/hocuspocus/docs/{GRAPH}/{DOC}")
}

/// `GET /health` through the real router (it needs no credentials and is not activity).
async fn health(state: &Arc<LoopbackState>) -> Value {
    let request = Request::builder()
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    let response = crate::loopback_router::loopback_router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), 1_000_000)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Send one document edit without waiting for anything back.
async fn send_edit(socket: &mut Socket, doc: &Doc, text: &str) {
    let before = doc.transact().state_vector();
    paragraph(doc, text);
    let update = doc.transact().encode_state_as_update_v1(&before);
    let message = YMessage::Sync(SyncMessage::Update(update)).encode_v1();
    let _ = socket.send(Ws::Binary(message.into())).await;
}

/// Keep `socket` talking for up to `within`: an awareness frame every tick and, when `edit_every`
/// is set, a document edit at that interval. Returns the close code and reason the moment the
/// server closes the socket, or `None` when it is still open at the end.
async fn drive(
    socket: &mut Socket,
    doc: &Doc,
    within: Duration,
    edit_every: Option<Duration>,
) -> Option<(u16, String)> {
    let started = Instant::now();
    let mut last_edit = started;
    let mut clock: u32 = 1;
    while started.elapsed() < within {
        clock += 1;
        send_awareness(socket, 4242, clock, json!({"user": "idle-sleep-test"})).await;
        if let Some(every) = edit_every {
            if last_edit.elapsed() >= every {
                send_edit(socket, doc, &format!("edit at {clock}")).await;
                last_edit = Instant::now();
            }
        }
        match tokio::time::timeout(Duration::from_millis(150), socket.next()).await {
            Ok(Some(Ok(Ws::Close(Some(frame))))) => {
                return Some((u16::from(frame.code), String::from(&*frame.reason)));
            }
            Ok(Some(Ok(Ws::Close(None)))) | Ok(None) | Ok(Some(Err(_))) => {
                return Some((0, String::new()));
            }
            _ => {}
        }
    }
    None
}

/// Wait (up to `within`) until `condition` holds of `/health`'s `activity` object.
async fn health_activity_until(
    state: &Arc<LoopbackState>,
    within: Duration,
    condition: impl Fn(&Value) -> bool,
) -> Value {
    let started = Instant::now();
    loop {
        let activity = health(state).await["activity"].clone();
        if condition(&activity) || started.elapsed() >= within {
            return activity;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A socket that sends only awareness frames is closed by the server with 4408 once the idle
/// period passes, does not hold the cell awake, and the cell then idles out at once rather than
/// waiting a second period for the close.
#[test]
fn a_socket_with_only_awareness_traffic_is_closed_4408_and_does_not_postpone_the_idle_exit() {
    with_cell("quiet", |profile| {
        block_on(async {
            create_fixture_graph();
            let state = state_for(profile);
            fill(&state).await;
            state.lifecycle.set_idle_ttl(Some(TTL));
            let base = serve(&state).await;
            let mut socket = connect(&base, &doc_path(), (OWNER, "owner")).await.unwrap();
            let doc = Doc::new();
            sync(&mut socket, &doc).await;
            let opened = Instant::now();

            let before = health(&state).await["activity"].clone();
            assert_eq!(before["openWebsockets"], json!(1), "{before}");
            assert_eq!(before["idle"], json!(false), "{before}");
            assert_eq!(before["idleTtlSeconds"], json!(TTL.as_secs()), "{before}");

            let closed = drive(&mut socket, &doc, Duration::from_secs(10), None).await;
            let (code, reason) = closed.expect("a quiet socket is closed by the server");
            assert_eq!(code, SOCKET_IDLE_CLOSE, "close code");
            assert_eq!(reason, "idle");
            let open_for = opened.elapsed();
            assert!(
                open_for >= TTL - Duration::from_millis(300),
                "closed before the idle period: {open_for:?}"
            );
            let closed_at = Instant::now();

            // The health snapshot reports it: no socket, no edits, and the cell idle.
            let activity = health_activity_until(&state, Duration::from_secs(5), |a| {
                a["openWebsockets"] == json!(0) && a["idle"] == json!(true)
            })
            .await;
            assert_eq!(activity["openWebsockets"], json!(0), "{activity}");
            assert_eq!(activity["socketsWithEditsInWindow"], json!(0), "{activity}");
            assert_eq!(activity["idle"], json!(true), "{activity}");
            assert!(
                activity["lastExternalActivityAtMs"].as_u64().unwrap() > 0,
                "{activity}"
            );

            // And the idle exit does not wait another whole period for the close.
            tokio::time::timeout(
                Duration::from_secs(10),
                state.lifecycle.wait_until_idle(TTL),
            )
            .await
            .expect("the cell idles out");
            assert!(state.lifecycle.is_draining());
            assert!(
                closed_at.elapsed() < TTL - Duration::from_millis(500),
                "the close postponed the idle exit: {:?}",
                closed_at.elapsed()
            );
        });
    });
}

/// A socket that keeps editing is kept past the idle period, counts as a socket with edits in the
/// window, keeps the cell not idle; once it stops editing it is closed like any other.
#[test]
fn a_socket_that_edits_is_kept_until_it_goes_quiet() {
    with_cell("edits", |profile| {
        block_on(async {
            create_fixture_graph();
            let state = state_for(profile);
            fill(&state).await;
            state.lifecycle.set_idle_ttl(Some(TTL));
            let base = serve(&state).await;
            let mut socket = connect(&base, &doc_path(), (OWNER, "owner")).await.unwrap();
            let doc = Doc::new();
            sync(&mut socket, &doc).await;

            let closed = drive(
                &mut socket,
                &doc,
                TTL + Duration::from_millis(1_800),
                Some(Duration::from_millis(400)),
            )
            .await;
            assert_eq!(closed, None, "a socket that edits is kept");
            let activity = health(&state).await["activity"].clone();
            assert_eq!(activity["openWebsockets"], json!(1), "{activity}");
            assert_eq!(activity["socketsWithEditsInWindow"], json!(1), "{activity}");
            assert_eq!(activity["idle"], json!(false), "{activity}");
            assert!(
                activity["idleForMs"].as_u64().unwrap() < TTL.as_millis() as u64,
                "an edit is activity: {activity}"
            );

            let closed = drive(&mut socket, &doc, Duration::from_secs(10), None).await;
            assert_eq!(
                closed.map(|(code, _)| code),
                Some(SOCKET_IDLE_CLOSE),
                "once it stops editing it is closed"
            );
        });
    });
}

/// With no idle time-to-live (the desktop app, plain `gardend serve`) nothing closes: a socket
/// that carries only awareness traffic stays open past any period, and the snapshot says the cell
/// never idles out.
#[test]
fn with_no_idle_ttl_nothing_closes() {
    with_cell("unset", |profile| {
        block_on(async {
            create_fixture_graph();
            let state = state_for(profile);
            fill(&state).await;
            let base = serve(&state).await;
            let mut socket = connect(&base, &doc_path(), (OWNER, "owner")).await.unwrap();
            let doc = Doc::new();
            sync(&mut socket, &doc).await;

            let closed = drive(&mut socket, &doc, TTL + Duration::from_millis(1_500), None).await;
            assert_eq!(closed, None, "no idle TTL, no quiet-socket close");
            let activity = health(&state).await["activity"].clone();
            assert_eq!(activity["openWebsockets"], json!(1), "{activity}");
            assert_eq!(activity["idleTtlSeconds"], Value::Null, "{activity}");
            assert_eq!(activity["idle"], json!(false), "{activity}");
        });
    });
}

/// The health snapshot is additive (the existing fields stay) and a health probe is not activity:
/// the idle time keeps growing across two probes.
#[test]
fn the_health_snapshot_is_additive_and_a_probe_is_not_activity() {
    with_cell("health", |profile| {
        block_on(async {
            create_fixture_graph();
            let state = state_for(profile);
            state.lifecycle.set_idle_ttl(Some(Duration::from_secs(600)));
            let first = health(&state).await;
            assert_eq!(first["status"], "ok", "{first}");
            assert_eq!(first["capabilities"], json!(["viewer-rooms-v1"]), "{first}");
            for field in [
                "lastExternalActivityAtMs",
                "idleForMs",
                "idleTtlSeconds",
                "openWebsockets",
                "socketsWithEditsInWindow",
                "inFlightRequests",
                "backgroundJobs",
                "backgroundLeases",
                "idle",
            ] {
                assert!(first["activity"].get(field).is_some(), "{field}: {first}");
            }
            assert_eq!(first["activity"]["idleTtlSeconds"], json!(600));
            tokio::time::sleep(Duration::from_millis(400)).await;
            let second = health(&state).await;
            assert!(
                second["activity"]["idleForMs"].as_u64().unwrap()
                    >= first["activity"]["idleForMs"].as_u64().unwrap() + 350,
                "a health probe moved the idle clock: {first} then {second}"
            );
        });
    });
}

/// Poll the cell over real HTTP for `within`, every 300 ms: a document read and an MCP call, each
/// marked `x-sophia-activity: <mark>` when a mark is given (as the door passes it on). Every poll
/// must be served. Returns how many rounds were.
async fn poll(base: &str, mark: Option<&str>, within: Duration) -> usize {
    let client = reqwest::Client::new();
    let started = Instant::now();
    let mut rounds = 0;
    while started.elapsed() < within {
        let read = client.get(format!("{base}/documents/{GRAPH}/{DOC}"));
        let mcp = client
            .post(format!("{base}/mcp"))
            .json(&json!({"jsonrpc": "2.0", "id": rounds, "method": "tools/list"}));
        for request in [read, mcp] {
            let mut request = request
                .bearer_auth(TOKEN)
                .header("x-sophia-cell-lease", lease(OWNER, "owner"));
            if let Some(mark) = mark {
                request = request.header("x-sophia-activity", mark);
            }
            let response = request.send().await.expect("the cell answers");
            let status = response.status();
            // Read the whole body: the request's lease lives until its body ends.
            let body = response.text().await.expect("the whole reply");
            assert_eq!(status.as_u16(), 200, "{body}");
        }
        rounds += 1;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    rounds
}

/// A machine's requests marked `x-sophia-activity: background` (a poll, a mirror's re-read: no
/// person waits on them), HTTP and MCP alike, are served and do not move the idle clock: polled
/// every 300 ms for one and a half idle periods, the cell reports the whole time as idle
/// (`idleForMs`, the fact the door's idle verdict reads, and `idle`). The same requests unmarked are
/// a person's: the clock follows them and the cell is not idle.
#[test]
fn a_background_poller_does_not_move_the_idle_clock_and_a_person_does() {
    with_cell("background", |profile| {
        block_on(async {
            create_fixture_graph();
            let state = state_for(profile);
            fill(&state).await;
            state.lifecycle.set_idle_ttl(Some(TTL));
            let base = serve(&state).await.replacen("ws://", "http://", 1);
            let ttl_ms = TTL.as_millis() as u64;

            // The mark is read as the door writes it: trimmed, any case.
            let polling = TTL + TTL / 2;
            for mark in ["background", " Background "] {
                let rounds = poll(&base, Some(mark), polling).await;
                assert!(rounds >= 5, "{rounds} rounds");
                // (`idle` also waits for any internal lease a read started to end.)
                let activity = health_activity_until(&state, Duration::from_secs(5), |a| {
                    a["idle"] == json!(true)
                })
                .await;
                assert_eq!(activity["idle"], json!(true), "{activity}");
                // Had any poll moved the clock, it would be younger than the polling.
                assert!(
                    activity["idleForMs"].as_u64().unwrap() >= polling.as_millis() as u64,
                    "a background request moved the idle clock ({mark:?}): {activity}"
                );
                assert!(activity["idleForMs"].as_u64().unwrap() >= ttl_ms);
                assert_eq!(activity["inFlightRequests"], json!(0), "{activity}");
            }

            // A person polling the same way: never idle.
            poll(&base, None, TTL + TTL / 2).await;
            let activity = health(&state).await["activity"].clone();
            assert!(
                activity["idleForMs"].as_u64().unwrap() < 1_000,
                "a person's request is activity: {activity}"
            );
            assert_eq!(activity["idle"], json!(false), "{activity}");

            // Any other value of the header is not the mark.
            tokio::time::sleep(TTL).await;
            poll(&base, Some("foreground"), Duration::from_millis(1)).await;
            let activity = health(&state).await["activity"].clone();
            assert!(
                activity["idleForMs"].as_u64().unwrap() < 1_000,
                "{activity}"
            );
        });
    });
}

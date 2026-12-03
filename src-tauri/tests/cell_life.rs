//! A real gardend on the object plane (`GARDEN_STORAGE=object`, a directory object store, a
//! pointer file and a journal directory) as a cell that comes and goes: started on an empty
//! disk, checkpointed periodically, stopped by SIGTERM or by its own idle rule, and woken on
//! another empty disk (`docs/durable-plane.md`, "The cell's life on the object plane").
//!
//! Every test name starts with `cell_life_`, so `cargo test --lib --test cell_life cell_life_`
//! runs this file alone.

mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use support::gardend_process::{
    self as process, ChildGuard, GardendConfig, LoopbackEndpoint, ScratchDir,
};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as Ws;
use yrs::sync::{Message, SyncMessage};
use yrs::updates::encoder::Encode;
use yrs::{Doc, ReadTxn, StateVector, Text, Transact, XmlFragment, XmlTextPrelim};

const GRAPH: &str = "cell-life";

/// The cloud side of one graph: objects, pointer and journal, outliving every process.
fn object_env(cloud: &Path, extra: &[(&str, String)]) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = [
        ("GARDEN_STORAGE", "object".to_string()),
        // The harness sets a durable dir for the snapshot plane; the object plane refuses one.
        ("GARDEN_DURABLE_DIR", String::new()),
        (
            "GARDEN_OBJECT_STORE",
            cloud.join("objects").display().to_string(),
        ),
        (
            "GARDEN_CHECKPOINT_POINTER",
            cloud.join("pointer.json").display().to_string(),
        ),
        (
            "GARDEN_JOURNAL_SINK",
            cloud.join("journal").display().to_string(),
        ),
        ("GARDEN_NO_UPDATE_CHECK", "1".to_string()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    for (key, value) in extra {
        env.insert((*key).to_string(), value.clone());
    }
    env
}

/// A fresh, empty disk for `label`.
fn disk(root: &ScratchDir, label: &str) -> PathBuf {
    let profile = root.child(&format!("disk-{label}")).join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    profile
}

fn spawn(
    root: &ScratchDir,
    label: &str,
    profile: &Path,
    cloud: &Path,
    extra: &[(&str, String)],
) -> ChildGuard {
    process::spawn_gardend(GardendConfig {
        profile_dir: profile.to_path_buf(),
        durable_dir: root.child(&format!("unused-durable-{label}")),
        graph_id: GRAPH.into(),
        loopback_host: "127.0.0.1".into(),
        loopback_port: 0,
        extra_env: object_env(cloud, extra),
        log_dir: root.child("logs"),
        log_label: label.into(),
    })
    .0
}

fn logs(root: &ScratchDir, label: &str) -> String {
    process::read_log(&root.child("logs"), label, "stderr")
}

fn all_logs(root: &ScratchDir) -> String {
    std::fs::read_dir(root.child("logs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            std::fs::read_to_string(entry.path())
                .ok()
                .map(|body| format!("--- {} ---\n{body}", entry.path().display()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// This process's API, once it is ready (`/health` 200 with `ready: true`).
fn ready(root: &ScratchDir, profile: &Path, runtime: &tokio::runtime::Runtime) -> LoopbackEndpoint {
    let api = LoopbackEndpoint::from_profile(profile, Duration::from_secs(120))
        .unwrap_or_else(|| panic!("gardend did not come up:\n{}", all_logs(root)));
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let (status, body) = runtime.block_on(api.health());
        if status == StatusCode::OK && body["ready"] == true {
            return api;
        }
        assert!(
            Instant::now() < deadline,
            "never ready: {status} {body}\n{}",
            all_logs(root)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The exit code, waiting at most `timeout` (`None`: still running, or killed by a signal).
fn exit_code(guard: &mut ChildGuard, timeout: Duration) -> Option<Option<i32>> {
    process::wait_with_timeout(&mut guard.child, timeout).map(|status| status.code())
}

fn pointer(cloud: &Path) -> serde_json::Value {
    std::fs::read(cloud.join("pointer.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(serde_json::Value::Null)
}

fn content(document: &serde_json::Value) -> String {
    serde_json::to_string(&process::semantic_document(document)).unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Confirmed documents: id -> what a read returned right after the write was confirmed.
type Confirmed = Vec<(String, serde_json::Value)>;

fn write_some(
    runtime: &tokio::runtime::Runtime,
    api: &LoopbackEndpoint,
    prefix: &str,
    count: usize,
    body: &str,
) -> Confirmed {
    let mut confirmed = Vec::new();
    for index in 0..count {
        let id = format!("{prefix}-{index}");
        let (status, reply) = runtime.block_on(api.put_document(GRAPH, &id, &id, body));
        assert_eq!(status, StatusCode::OK, "{reply}");
        let (status, read) = runtime.block_on(api.get_document(GRAPH, &id));
        assert_eq!(status, StatusCode::OK, "{read}");
        confirmed.push((id, read));
    }
    confirmed
}

fn assert_recovered(
    runtime: &tokio::runtime::Runtime,
    api: &LoopbackEndpoint,
    confirmed: &Confirmed,
) {
    for (id, read) in confirmed {
        let (status, recovered) = runtime.block_on(api.get_document(GRAPH, id));
        assert_eq!(status, StatusCode::OK, "{id}: {recovered}");
        assert_eq!(content(&recovered), content(read), "{id}");
    }
}

/// The journal-replay line of a boot: (effect bytes, documents).
fn replayed(log: &str) -> Option<(u64, u64)> {
    let line = log.lines().find(|line| line.contains("journal replayed"))?;
    let tail = line.split(';').nth(1)?;
    let mut numbers = tail
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().unwrap());
    Some((numbers.next()?, numbers.next()?))
}

// ------------------------------------------------------------------ sockets

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open_room(api: &LoopbackEndpoint, document: &str) -> Socket {
    let mut request = format!(
        "ws://127.0.0.1:{}/hocuspocus/docs/{GRAPH}/{document}",
        api.port
    )
    .into_client_request()
    .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", api.token).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("open the room");
    let step1 = Message::Sync(SyncMessage::SyncStep1(StateVector::default())).encode_v1();
    socket.send(Ws::Binary(step1.into())).await.unwrap();
    socket
}

/// A person types: an update from their own Y.Doc, sent as a y-sync Update.
async fn type_into(socket: &mut Socket, person: &Doc, text: &str) {
    let before = person.transact().state_vector();
    {
        let fragment = person.get_or_insert_xml_fragment("content");
        let mut txn = person.transact_mut();
        let leaf = fragment.push_back(&mut txn, XmlTextPrelim::new(""));
        leaf.insert(&mut txn, 0, text);
    }
    let update = person.transact().encode_state_as_update_v1(&before);
    let frame = Message::Sync(SyncMessage::Update(update)).encode_v1();
    socket.send(Ws::Binary(frame.into())).await.unwrap();
}

/// The close code the socket receives within `within` (0: closed without a code).
async fn closed_with(socket: &mut Socket, within: Duration) -> Option<u16> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let left = deadline.checked_duration_since(tokio::time::Instant::now())?;
        match tokio::time::timeout(left, socket.next()).await {
            Ok(Some(Ok(Ws::Close(Some(frame))))) => return Some(u16::from(frame.code)),
            Ok(Some(Ok(Ws::Close(None)))) | Ok(None) | Ok(Some(Err(_))) => return Some(0),
            Ok(Some(Ok(_))) => {}
            Err(_) => return None,
        }
    }
}

// -------------------------------------------------------------------- tests

/// The size trigger: once the journal above the newest checkpoint passes
/// `GARDEN_CHECKPOINT_JOURNAL_BYTES`, the cell commits a checkpoint on its own, and `/health`
/// names it.
#[test]
fn cell_life_a_checkpoint_follows_the_journal_size() {
    let root = ScratchDir::new("cell-size");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let profile = disk(&root, "one");
    let mut one = spawn(
        &root,
        "one",
        &profile,
        &cloud,
        &[("GARDEN_CHECKPOINT_JOURNAL_BYTES", "200000".into())],
    );
    let api = ready(&root, &profile, &runtime);
    let body = "a paragraph of the size test ".repeat(200);
    let mut committed = false;
    for round in 0..80 {
        write_some(&runtime, &api, &format!("size-{round}"), 1, &body);
        if pointer(&cloud)["pointer"]["journal_watermark"].is_u64() {
            committed = true;
            break;
        }
    }
    if !committed {
        committed = process::wait_until(Duration::from_secs(10), || {
            pointer(&cloud)["pointer"]["journal_watermark"].is_u64()
        });
    }
    assert!(committed, "no checkpoint:\n{}", logs(&root, "one"));
    assert!(
        process::wait_for_log(
            &root.child("logs"),
            "one",
            "stderr",
            "periodic checkpoint (journal-bytes) committed",
            Duration::from_secs(10)
        ),
        "{}",
        logs(&root, "one")
    );
    let (_, health) = runtime.block_on(api.health());
    assert!(
        health["cell"]["checkpoint"]["lastSeq"].as_u64() >= Some(1),
        "{health}"
    );
    assert_eq!(
        health["cell"]["checkpoint"]["inProgress"], false,
        "{health}"
    );
    assert!(
        health["cell"]["journal"]["head"].as_u64() >= health["cell"]["journal"]["durable"].as_u64()
    );
    process::send_sigterm(&one.child);
    assert_eq!(exit_code(&mut one, Duration::from_secs(120)), Some(Some(0)));
}

/// The age trigger: a write whose record is older than `GARDEN_CHECKPOINT_MAX_AGE_SECONDS` with
/// no checkpoint holding it is checkpointed on its own.
#[test]
fn cell_life_a_checkpoint_follows_the_journal_age() {
    let root = ScratchDir::new("cell-age");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let profile = disk(&root, "one");
    let mut one = spawn(
        &root,
        "one",
        &profile,
        &cloud,
        &[("GARDEN_CHECKPOINT_MAX_AGE_SECONDS", "3".into())],
    );
    let api = ready(&root, &profile, &runtime);
    // Let any checkpoint the boot's own records owe go by first.
    std::thread::sleep(Duration::from_secs(5));
    let written_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let written = Instant::now();
    write_some(&runtime, &api, "aged", 1, "waits for the age trigger");
    assert!(
        process::wait_until(Duration::from_secs(30), || {
            pointer(&cloud)["pointer"]["committed_ms"]
                .as_u64()
                .is_some_and(|at| at > written_at_ms)
        }),
        "no checkpoint after the write:\n{}",
        logs(&root, "one")
    );
    // The age trigger, not the size one (the journal holds far less than 16 MiB), and within a
    // few polls of the record turning 3 s old.
    assert!(written.elapsed() < Duration::from_secs(25));
    let log = logs(&root, "one");
    assert!(
        log.contains("periodic checkpoint (journal-age) committed"),
        "{log}"
    );
    assert!(
        !log.contains("periodic checkpoint (journal-bytes)"),
        "{log}"
    );
    process::send_sigterm(&one.child);
    assert_eq!(exit_code(&mut one, Duration::from_secs(120)), Some(Some(0)));
}

/// SIGTERM while writes are coming in: the cell stops admitting, lets what it admitted finish,
/// seals and ships the journal, takes a final checkpoint and exits 0. A new cell on another
/// empty disk has every write that was confirmed, and replays nothing: the final checkpoint
/// covers it all.
#[test]
fn cell_life_sigterm_during_writes_sleeps_and_wakes_whole() {
    let root = ScratchDir::new("cell-sigterm");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let profile = disk(&root, "one");
    let mut one = spawn(&root, "one", &profile, &cloud, &[]);
    let api = ready(&root, &profile, &runtime);
    let mut confirmed = write_some(&runtime, &api, "before", 5, "written before the stop");

    // Its own endpoint, so its own HTTP client: a pooled connection belongs to the runtime that
    // opened it, and the main thread's runtime is not driven while it waits for this thread.
    let writer_profile = profile.clone();
    let writing = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = writing.clone();
    let writer = std::thread::spawn(move || {
        let runtime = runtime_for_thread();
        let writer_api = LoopbackEndpoint::from_profile(&writer_profile, Duration::from_secs(30))
            .expect("the writer's endpoint");
        let mut confirmed = Vec::new();
        let mut refusals = Vec::new();
        for index in 0..400 {
            let id = format!("during-{index}");
            match runtime.block_on(writer_api.try_put_document(GRAPH, &id, &id, "racing the stop"))
            {
                Ok((StatusCode::OK, _)) => {
                    confirmed.push(id);
                    counted.store(confirmed.len(), std::sync::atomic::Ordering::SeqCst);
                }
                other => {
                    refusals.push(format!("{id}: {other:?}"));
                    if refusals.len() > 3 {
                        break;
                    }
                }
            }
        }
        (confirmed, refusals)
    });
    // The signal arrives while the writer is going.
    assert!(
        process::wait_until(Duration::from_secs(60), || {
            writing.load(std::sync::atomic::Ordering::SeqCst) >= 3
        }),
        "the writer never got going:\n{}",
        logs(&root, "one")
    );
    process::send_sigterm(&one.child);
    let (during, refusals) = writer.join().unwrap();
    assert_eq!(
        exit_code(&mut one, Duration::from_secs(180)),
        Some(Some(0)),
        "{}",
        logs(&root, "one")
    );
    let log = logs(&root, "one");
    assert!(log.contains("journal sealed and shipped"), "{log}");
    assert!(
        log.contains("final checkpoint") && log.contains("committed"),
        "{log}"
    );
    assert!(
        during.len() >= 3,
        "some writes raced the stop: {refusals:?}"
    );

    let profile_two = disk(&root, "two");
    let mut two = spawn(&root, "two", &profile_two, &cloud, &[]);
    let api = ready(&root, &profile_two, &runtime);
    assert_eq!(
        replayed(&logs(&root, "two")),
        Some((0, 0)),
        "nothing to replay: {}",
        logs(&root, "two")
    );
    for id in during {
        let (status, read) = runtime.block_on(api.get_document(GRAPH, &id));
        assert_eq!(status, StatusCode::OK, "{id} was confirmed: {read}");
        confirmed.push((id, read));
    }
    assert_recovered(&runtime, &api, &confirmed);
    process::send_sigterm(&two.child);
    assert_eq!(exit_code(&mut two, Duration::from_secs(120)), Some(Some(0)));
}

fn runtime_for_thread() -> tokio::runtime::Runtime {
    runtime()
}

/// SIGTERM while the object store cannot be reached: the final checkpoint fails, the stop goes
/// on, and the cell exits 0 with the journal durable, saying so; the journal alone brings every
/// confirmed write back on another empty disk.
#[test]
fn cell_life_sigterm_with_the_object_store_down_exits_with_the_journal_durable() {
    let root = ScratchDir::new("cell-store-down");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let closed_port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let unreachable = format!("http://127.0.0.1:{closed_port}/objects");
    let profile = disk(&root, "one");
    let mut one = spawn(
        &root,
        "one",
        &profile,
        &cloud,
        &[
            ("GARDEN_OBJECT_STORE", unreachable),
            ("GARDEN_STOP_CHECKPOINT_SECONDS", "60".into()),
        ],
    );
    let api = ready(&root, &profile, &runtime);
    let confirmed = write_some(&runtime, &api, "kept", 6, "kept by the journal alone");
    let stopped = Instant::now();
    process::send_sigterm(&one.child);
    assert_eq!(
        exit_code(&mut one, Duration::from_secs(120)),
        Some(Some(0)),
        "{}",
        logs(&root, "one")
    );
    assert!(stopped.elapsed() < Duration::from_secs(100));
    let log = logs(&root, "one");
    assert!(log.contains("journal sealed and shipped"), "{log}");
    assert!(
        log.contains("the final checkpoint could not be taken"),
        "{log}"
    );
    assert!(
        pointer(&cloud)["pointer"].is_null(),
        "no checkpoint was committed"
    );

    let profile_two = disk(&root, "two");
    let mut two = spawn(&root, "two", &profile_two, &cloud, &[]);
    let api = ready(&root, &profile_two, &runtime);
    assert!(
        replayed(&logs(&root, "two")).is_some_and(|(bytes, documents)| bytes > 0 && documents > 0),
        "{}",
        logs(&root, "two")
    );
    assert_recovered(&runtime, &api, &confirmed);
    process::send_sigterm(&two.child);
    assert_eq!(exit_code(&mut two, Duration::from_secs(120)), Some(Some(0)));
}

/// The idle rule with a socket open that carries no edit: the socket is closed with 4408 once it
/// has been quiet for the idle period, and the cell then runs its stop sequence and exits 0.
#[test]
fn cell_life_an_idle_cell_sleeps_with_a_quiet_socket_open() {
    let root = ScratchDir::new("cell-idle");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let profile = disk(&root, "one");
    let mut one = spawn(
        &root,
        "one",
        &profile,
        &cloud,
        &[("GARDEN_IDLE_TTL_SECONDS", "3".into())],
    );
    let api = ready(&root, &profile, &runtime);
    let confirmed = write_some(
        &runtime,
        &api,
        "idle",
        1,
        "written before the cell went quiet",
    );
    let opened = Instant::now();
    let code = runtime.block_on(async {
        let mut socket = open_room(&api, "idle-0").await;
        closed_with(&mut socket, Duration::from_secs(20)).await
    });
    assert_eq!(code, Some(4408), "{}", logs(&root, "one"));
    assert!(opened.elapsed() >= Duration::from_millis(2500));
    assert_eq!(
        exit_code(&mut one, Duration::from_secs(60)),
        Some(Some(0)),
        "{}",
        logs(&root, "one")
    );
    let log = logs(&root, "one");
    assert!(log.contains("stop (idle)"), "{log}");

    let profile_two = disk(&root, "two");
    let mut two = spawn(&root, "two", &profile_two, &cloud, &[]);
    let api = ready(&root, &profile_two, &runtime);
    assert_recovered(&runtime, &api, &confirmed);
    process::send_sigterm(&two.child);
    assert_eq!(exit_code(&mut two, Duration::from_secs(120)), Some(Some(0)));
}

/// A socket that keeps editing is external activity: the cell stays up well past its idle
/// period, and goes to sleep once the editing stops.
#[test]
fn cell_life_a_socket_that_keeps_editing_keeps_the_cell_awake() {
    let root = ScratchDir::new("cell-editing");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let profile = disk(&root, "one");
    let mut one = spawn(
        &root,
        "one",
        &profile,
        &cloud,
        &[("GARDEN_IDLE_TTL_SECONDS", "3".into())],
    );
    let api = ready(&root, &profile, &runtime);
    write_some(&runtime, &api, "edited", 1, "edited over a socket");
    let closed = runtime.block_on(async {
        let mut socket = open_room(&api, "edited-0").await;
        let person = Doc::new();
        let until = tokio::time::Instant::now() + Duration::from_secs(9);
        let mut round = 0;
        while tokio::time::Instant::now() < until {
            type_into(&mut socket, &person, &format!("keystroke {round} ")).await;
            round += 1;
            if let Some(code) = closed_with(&mut socket, Duration::from_millis(700)).await {
                return Some(code);
            }
        }
        let _ = socket.close(None).await;
        None
    });
    assert_eq!(closed, None, "the editing socket was closed");
    assert!(one.is_running(), "the cell slept while a socket edited");
    assert_eq!(
        exit_code(&mut one, Duration::from_secs(60)),
        Some(Some(0)),
        "{}",
        logs(&root, "one")
    );
    assert!(logs(&root, "one").contains("stop (idle)"));
}

/// One request of a poller: a document read, or an MCP call, marked `x-sophia-activity: <mark>`
/// when a mark is given (as the door passes it on). `None` when the cell did not answer; else
/// the status and the body.
async fn poll_once(
    client: &reqwest::Client,
    api: &LoopbackEndpoint,
    mark: Option<&str>,
    mcp: bool,
) -> Option<(StatusCode, String)> {
    let base = format!("http://127.0.0.1:{}", api.port);
    let request = if mcp {
        client
            .post(format!("{base}/mcp"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
    } else {
        client.get(format!("{base}/documents/{GRAPH}/polled-0"))
    };
    let mut request = request.bearer_auth(&api.token);
    if let Some(mark) = mark {
        request = request.header("x-sophia-activity", mark);
    }
    let response = request.send().await.ok()?;
    let status = response.status();
    // The whole body: the request counts as in flight until its body ends.
    let body = response.text().await.ok()?;
    Some((status, body))
}

/// A machine's poll marked `x-sophia-activity: background` (Shrubbery's room mirror; a keepwarm
/// agent, once it marks itself) is served and does not keep the cell awake. With a 3 s idle period:
/// a person's requests every 500 ms for 6 s keep the cell up; then the same poller, marked (reads
/// and MCP calls alike), is served while the cell stops itself by its idle rule, still polling.
#[test]
fn cell_life_a_background_poller_does_not_keep_the_cell_awake() {
    let root = ScratchDir::new("cell-background");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let profile = disk(&root, "one");
    let mut one = spawn(
        &root,
        "one",
        &profile,
        &cloud,
        &[("GARDEN_IDLE_TTL_SECONDS", "3".into())],
    );
    let api = ready(&root, &profile, &runtime);
    write_some(&runtime, &api, "polled", 1, "read by a poller");
    let client = reqwest::Client::new();

    // A person, every 500 ms for twice the idle period: the cell stays up.
    let person_until = Instant::now() + Duration::from_secs(6);
    let mut round = 0;
    while Instant::now() < person_until {
        let reply = runtime.block_on(poll_once(&client, &api, None, round % 2 == 1));
        assert_eq!(
            reply.as_ref().map(|(status, _)| *status),
            Some(StatusCode::OK),
            "{reply:?}\n{}",
            logs(&root, "one")
        );
        let (_, health) = runtime.block_on(api.health());
        assert!(
            health["activity"]["idleForMs"].as_u64().unwrap() < 3_000,
            "{health}"
        );
        round += 1;
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(one.is_running(), "the cell slept while a person polled");

    // The same poller, marked background, until the process is gone. Every poll is served until
    // the stop begins (then admission is closed: 503 cell_draining, or no answer).
    let machine_from = Instant::now();
    let (mut served, mut refused, mut unanswered) = (0, 0, 0);
    let mut last_start: Option<Instant> = None;
    let mut widest_gap = Duration::ZERO;
    while one.is_running() {
        assert!(
            machine_from.elapsed() < Duration::from_secs(30),
            "a background poller kept the cell awake for {:?} ({served} polls served)\n{}",
            machine_from.elapsed(),
            logs(&root, "one")
        );
        let start = Instant::now();
        if let Some(last) = last_start {
            widest_gap = widest_gap.max(start - last);
        }
        last_start = Some(start);
        match runtime.block_on(poll_once(&client, &api, Some("background"), round % 2 == 1)) {
            Some((StatusCode::OK, body)) => {
                assert_eq!(refused, 0, "served after the stop began: {body}");
                served += 1
            }
            Some((StatusCode::SERVICE_UNAVAILABLE, body)) if body.contains("cell_draining") => {
                refused += 1
            }
            None => unanswered += 1,
            other => panic!(
                "unexpected reply to a background poll: {other:?}\n{}",
                logs(&root, "one")
            ),
        }
        round += 1;
        std::thread::sleep(Duration::from_millis(500));
    }
    let stopped_after = machine_from.elapsed();
    // The poller never left the cell alone for an idle period: the cell slept while it polled.
    assert!(
        widest_gap < Duration::from_millis(2_500),
        "the poller paused {widest_gap:?}; the run proves nothing"
    );
    assert!(
        served >= 3,
        "{served} background polls served, {refused} refused, {unanswered} unanswered"
    );
    eprintln!(
        "background poller: {served} served, {refused} refused while draining, {unanswered} \
         unanswered; the cell stopped {stopped_after:?} after the person's last request; widest \
         gap between polls {widest_gap:?}"
    );
    assert_eq!(
        exit_code(&mut one, Duration::from_secs(60)),
        Some(Some(0)),
        "{}",
        logs(&root, "one")
    );
    assert!(
        logs(&root, "one").contains("stop (idle)"),
        "{}",
        logs(&root, "one")
    );
}

/// A second SIGTERM during the stop sequence hurries it and harms nothing. The object store is
/// unreachable, so the final checkpoint would spend seconds retrying; the second signal arrives
/// once the journal is sealed and shipped, the stop stops waiting for the checkpoint, the cell
/// exits 0, and every confirmed write is on the next empty disk (from the journal).
#[test]
fn cell_life_a_second_sigterm_during_the_stop_harms_nothing() {
    let root = ScratchDir::new("cell-double");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let closed_port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let profile = disk(&root, "one");
    let mut one = spawn(
        &root,
        "one",
        &profile,
        &cloud,
        &[
            (
                "GARDEN_OBJECT_STORE",
                format!("http://127.0.0.1:{closed_port}/objects"),
            ),
            ("GARDEN_STOP_CHECKPOINT_SECONDS", "300".into()),
        ],
    );
    let api = ready(&root, &profile, &runtime);
    let confirmed = write_some(&runtime, &api, "double", 8, "survives two signals");
    process::send_sigterm(&one.child);
    assert!(
        process::wait_for_log(
            &root.child("logs"),
            "one",
            "stderr",
            "journal sealed and shipped",
            Duration::from_secs(60)
        ),
        "{}",
        logs(&root, "one")
    );
    let second = Instant::now();
    // The process may already be gone; a failed kill is then not an error here.
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &one.child.id().to_string()])
        .status();
    assert_eq!(
        exit_code(&mut one, Duration::from_secs(120)),
        Some(Some(0)),
        "{}",
        logs(&root, "one")
    );
    assert!(
        second.elapsed() < Duration::from_secs(60),
        "the second signal hurried the stop"
    );
    let log = logs(&root, "one");
    assert!(log.contains("a second stop signal"), "{log}");

    let profile_two = disk(&root, "two");
    let mut two = spawn(&root, "two", &profile_two, &cloud, &[]);
    let api = ready(&root, &profile_two, &runtime);
    assert_recovered(&runtime, &api, &confirmed);
    process::send_sigterm(&two.child);
    assert_eq!(exit_code(&mut two, Duration::from_secs(120)), Some(Some(0)));
}

/// Process up is not ready: through a slow replay `/health` answers 503 `starting` with the
/// phase and its progress (and every other route 503 `cell_starting`), on the port the API then
/// serves on; once replay is done and the engine serves, 200 with `ready: true`; and the boot
/// timings are in the log.
#[test]
fn cell_life_readiness_is_false_through_a_slow_replay() {
    let root = ScratchDir::new("cell-ready");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let profile = disk(&root, "one");
    let mut one = spawn(&root, "one", &profile, &cloud, &[]);
    let api = ready(&root, &profile, &runtime);
    let confirmed = write_some(&runtime, &api, "replayed", 12, "replayed slowly");
    one.child.kill().expect("SIGKILL");
    one.child.wait().unwrap();

    let profile_two = disk(&root, "two");
    let mut two = spawn(
        &root,
        "two",
        &profile_two,
        &cloud,
        &[("GARDEN_TEST_REPLAY_BATCH_DELAY_MS", "250".into())],
    );
    let logs_dir = root.child("logs");
    assert!(
        process::wait_for_log(
            &logs_dir,
            "two",
            "stderr",
            "boot status on http://",
            Duration::from_secs(60)
        ),
        "{}",
        logs(&root, "two")
    );
    let address = logs(&root, "two")
        .lines()
        .find_map(|line| {
            line.split("boot status on http://")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .map(str::to_string)
        })
        .expect("the boot status address");
    let client = reqwest::Client::new();
    let mut saw_replay = false;
    let mut saw_refusal = false;
    let deadline = Instant::now() + Duration::from_secs(120);
    let ready_body = loop {
        assert!(
            Instant::now() < deadline,
            "never ready:\n{}",
            logs(&root, "two")
        );
        let answer = runtime.block_on(async {
            let response = client
                .get(format!("http://{address}/health"))
                .send()
                .await
                .ok()?;
            let status = response.status();
            let body: serde_json::Value = response.json().await.ok()?;
            Some((status, body))
        });
        if let Some((status, body)) = answer {
            if status == StatusCode::OK {
                assert_eq!(body["ready"], true, "{body}");
                break body;
            }
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(body["ready"], false, "{body}");
            if body["cell"]["phase"] == "replay" {
                saw_replay = true;
                assert!(
                    body["cell"]["boot"]["replay"]["head"].as_u64().is_some(),
                    "{body}"
                );
                if !saw_refusal {
                    let refused = runtime.block_on(async {
                        client
                            .get(format!("http://{address}/documents/{GRAPH}/replayed-0"))
                            .send()
                            .await
                            .map(|response| response.status())
                    });
                    if let Ok(status) = refused {
                        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                        saw_refusal = true;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(saw_replay, "/health never reported the replay phase");
    assert!(saw_refusal, "no route was refused while starting");
    assert!(
        ready_body["cell"]["boot"]["replayMs"].as_u64() >= Some(250),
        "{ready_body}"
    );
    assert!(
        logs(&root, "two").contains("object cell ready: hydrate"),
        "{}",
        logs(&root, "two")
    );
    let api = LoopbackEndpoint::from_profile(&profile_two, Duration::from_secs(30)).unwrap();
    assert_eq!(
        format!("127.0.0.1:{}", api.port),
        address,
        "the API serves on the boot port"
    );
    assert_recovered(&runtime, &api, &confirmed);
    process::send_sigterm(&two.child);
    assert_eq!(exit_code(&mut two, Duration::from_secs(120)), Some(Some(0)));
}

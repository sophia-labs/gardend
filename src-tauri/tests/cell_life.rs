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
use yrs::{
    Any, Doc, Map, MapPrelim, ReadTxn, StateVector, Text, Transact, WriteTxn, Xml,
    XmlElementPrelim, XmlFragment, XmlTextPrelim,
};

const GRAPH: &str = "cell-life";
const INCARNATION: &str = "5c0f5b0e-3f0e-4c53-9a55-2f1d7a0c9b11";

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
    open_path(api, &format!("docs/{GRAPH}/{document}")).await
}

async fn open_path(api: &LoopbackEndpoint, room: &str) -> Socket {
    let mut request = format!("ws://127.0.0.1:{}/hocuspocus/{room}", api.port)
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

/// A person types a paragraph of their own, as the editor writes one.
async fn type_paragraph(socket: &mut Socket, id: &str, text: &str) {
    let person = Doc::new();
    {
        let fragment = person.get_or_insert_xml_fragment("content");
        let mut txn = person.transact_mut();
        let block = fragment.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
        block.insert_attribute(&mut txn, "data-block-id", id);
        let leaf = block.push_back(&mut txn, XmlTextPrelim::new(""));
        leaf.insert(&mut txn, 0, text);
    }
    let update = person
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let frame = Message::Sync(SyncMessage::Update(update)).encode_v1();
    socket.send(Ws::Binary(frame.into())).await.unwrap();
}

/// Whether the room's own state, as it sends it on opening, holds `text`.
async fn room_holds(socket: &mut Socket, text: &str) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while let Ok(Some(Ok(frame))) = tokio::time::timeout_at(deadline, socket.next()).await {
        if let Ws::Binary(data) = frame {
            if data.windows(text.len()).any(|part| part == text.as_bytes()) {
                return true;
            }
        }
    }
    false
}

/// A person adds a folder: a change to the workspace room, which owes an index pass afterwards.
async fn add_folder(socket: &mut Socket, name: &str) {
    let person = Doc::new();
    {
        let mut txn = person.transact_mut();
        let folders = txn.get_or_insert_map("folders");
        let row = folders.insert(&mut txn, name, MapPrelim::default());
        row.insert(&mut txn, "name", name);
        row.insert(&mut txn, "parentId", Any::Null);
        row.insert(&mut txn, "section", "documents");
        row.insert(&mut txn, "order", 1.0);
    }
    let update = person
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let frame = Message::Sync(SyncMessage::Update(update)).encode_v1();
    socket.send(Ws::Binary(frame.into())).await.unwrap();
}

/// The same without a durable plane, whose `/health` has no `ready` field: up is a 200.
fn ready_without_a_plane(
    root: &ScratchDir,
    profile: &Path,
    runtime: &tokio::runtime::Runtime,
) -> LoopbackEndpoint {
    let api = LoopbackEndpoint::from_profile(profile, Duration::from_secs(60))
        .unwrap_or_else(|| panic!("gardend did not come up:\n{}", all_logs(root)));
    let up = process::wait_until(Duration::from_secs(30), || {
        runtime.block_on(api.health()).0 == StatusCode::OK
    });
    assert!(up, "never up:\n{}", all_logs(root));
    api
}

/// Sophia.app on a Mac: no durable plane, and a window that is frozen from the moment it asks
/// gardend to stop, so its sockets never close from its side. The stop must not run out the
/// drain's 20 seconds, whether the last edits are this fresh or already settled, and both the
/// note and the workspace change are there at the next start.
#[test]
fn cell_life_a_desktop_quit_does_not_wait_for_its_own_window() {
    let root = ScratchDir::new("cell-desktop-quit");
    let cloud = root.child("cloud");
    let runtime = runtime();
    let profile = disk(&root, "mac");
    process::prime_graph(&profile, GRAPH);
    // The workspace room asks a window which life of the graph it means.
    let record = profile.join("graphs").join(GRAPH).join("graph.json");
    let mut graph: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    graph["incarnationId"] = INCARNATION.into();
    std::fs::write(&record, graph.to_string()).unwrap();
    let snapshot = profile
        .join("graphs")
        .join(GRAPH)
        .join("ydocs/workspace/workspace.json");
    let workspace_room = format!("workspace/{GRAPH}?graph_incarnation={INCARNATION}");
    let local = [("GARDEN_STORAGE", String::new())];
    // From "typed as it quit" to "typed a while ago": across the persist window and the
    // projection's debounce. In the last two rounds the window changes
    // the workspace and is gone before the stop begins: no socket is open when the workspace's
    // index pass comes due, so the draining cell refuses that pass, which must not be retried
    // until the drain runs out.
    let rounds = [
        (0_u64, false),
        (150, false),
        (400, false),
        (2500, false),
        (20, true),
        (20, true),
    ];
    for (round, (pause, parting)) in rounds.into_iter().enumerate() {
        let label = format!("quit-{round}");
        let mut cell = spawn(&root, &label, &profile, &cloud, &local);
        let api = ready_without_a_plane(&root, &profile, &runtime);
        if round == 0 {
            write_some(&runtime, &api, "note", 1, "The first line.");
        }
        let words = format!("typed before quit {round}");
        let shelf = format!("shelf-{round}");
        let windows = runtime.block_on(async {
            let mut note = open_room(&api, "note-0").await;
            let mut workspace = open_path(&api, &workspace_room).await;
            type_paragraph(&mut note, &format!("typed-{round}"), &words).await;
            if parting {
                // The note's own index pass is done, so only the workspace's is owed.
                tokio::time::sleep(Duration::from_millis(1500)).await;
                note.close(None).await.unwrap();
            }
            add_folder(&mut workspace, &shelf).await;
            if parting {
                workspace.close(None).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(pause)).await;
            (note, workspace)
        });
        let asked = Instant::now();
        process::send_sigterm(&cell.child);
        assert_eq!(
            exit_code(&mut cell, Duration::from_secs(60)),
            Some(Some(0)),
            "{}",
            logs(&root, &label)
        );
        let took = asked.elapsed();
        eprintln!("round {round}: the quit took {took:?}");
        drop(windows);
        assert!(
            took < Duration::from_secs(8),
            "round {round}: the quit took {took:?}\n{}",
            logs(&root, &label)
        );

        let label = format!("again-{round}");
        let mut next = spawn(&root, &label, &profile, &cloud, &local);
        let api = ready_without_a_plane(&root, &profile, &runtime);
        // Kept: both rooms hold what was sent before the quit.
        runtime.block_on(async {
            let mut note = open_room(&api, "note-0").await;
            assert!(
                room_holds(&mut note, &words).await,
                "round {round}: the text"
            );
            let mut workspace = open_path(&api, &workspace_room).await;
            assert!(
                room_holds(&mut workspace, &shelf).await,
                "round {round}: the folder"
            );
        });
        // And what was left unindexed is caught up: the page reads whole, the folder is listed.
        let mut read = serde_json::Value::Null;
        let caught_up = process::wait_until(Duration::from_secs(15), || {
            read = runtime.block_on(api.get_document(GRAPH, "note-0")).1;
            let listed = std::fs::read_to_string(&snapshot).unwrap_or_default();
            read.to_string().contains(&words) && listed.contains(&shelf)
        });
        assert!(
            caught_up,
            "round {round}: {read}\n{}",
            std::fs::read_to_string(&snapshot).unwrap_or_default()
        );
        process::send_sigterm(&next.child);
        assert_eq!(exit_code(&mut next, Duration::from_secs(60)), Some(Some(0)));
    }
}

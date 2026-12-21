//! gardend's own writes through the journal, end to end (the write-path lane, storage design
//! section 5 rows 5, 6, 7 and 10; section 6).
//!
//! Every write here goes through the engine's public surface: an MCP `write_document` on a real
//! app (the CRDT queue, the executor, the room, the projection flush), WebSocket frames over a
//! real socket into the real room loop (`serve_convergent`), a ledger room's append, the storage
//! helpers. The durable side is real too: the directory object store, the pointer file and the
//! file journal sink, behind the journal lane's fault-injecting hop where the sink must fail.
//!
//! **The kill** is the joined plane's (see `durable_plane::joined::tests`): the journal is shut
//! down at once, abandoning what it has not shipped, every room of the app is evicted so no
//! background task of the dead process writes on, and its disk is never read again. A fresh
//! process then hydrates an empty disk and replays, and what it holds is compared with what was
//! confirmed. The real process kill (SIGKILL of a gardend binary) is `tests/journal_process_kill.rs`.
//!
//! Groups (`cargo test --lib durable_plane::engine_tests::`): `mcp_*`, `socket_*`, `ledger_*`,
//! `files_*`, `hole_*`, `no_plane_*`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message as Ws;
use yrs::sync::{Message, SyncMessage};
use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Update, XmlFragment, XmlOut, XmlTextPrelim};

use super::hooks::{self, NOT_STORED, UNAVAILABLE};
use super::joined::{JoinedConfig, JoinedPlane};
use super::object::layout::Layout;
use super::object::manifest::GraphBinding;
use super::object::pointer::{CheckpointPointer, FilePointer};
use super::object::{Endpoint, ObjectPlaneConfig};
use super::{DurablePlane, JournalRecord, JournalSeq, PlaneSelection};
use crate::app_runtime::{AppHandle, Manager};
use crate::cell_durability::FlushAttemptOutcome;
use crate::cell_durability_trace::FlushTrigger;
use crate::crdt_engine::rooms::{Room, RoomAccess, RoomRegistry, JOURNAL_UNAVAILABLE_CLOSE};
use crate::document_mcp_write_payloads::WriteDurability;
use crate::journal::file_sink::FileSink;
use crate::journal::record::Record;
use crate::journal::sink::JournalSink;
use crate::journal::tests::FaultySink;
use crate::journal::JournalConfig;

mod projection_drain;

pub(super) const GRAPH: &str = "hooks-e2e";

// ------------------------------------------------------------------ helpers

/// The process-wide profile variable, then the durability serial (in that order everywhere here).
pub(super) fn serial() -> (MutexGuard<'static, ()>, MutexGuard<'static, ()>) {
    let env = crate::test_support::profile_env_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let durability = crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    (env, durability)
}

pub(super) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    crate::app_runtime::async_runtime::block_on(future)
}

pub(super) fn journal_config(lag_bound: Duration) -> JournalConfig {
    JournalConfig {
        waiter_delay: Duration::from_millis(1),
        frame_delay: Duration::from_millis(20),
        lag_bound,
        retry_initial: Duration::from_millis(5),
        retry_max: Duration::from_millis(50),
        ..JournalConfig::default()
    }
}

pub(super) fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The durable side of one graph: objects, pointer and journal, which outlive every process.
/// The journal sink is opened once and shared, as the graph's Durable Object is.
pub(super) struct Cloud {
    pub(super) root: PathBuf,
    pub(super) sink: Arc<FileSink>,
}

impl Cloud {
    pub(super) fn new(name: &str) -> Cloud {
        let root =
            std::env::temp_dir().join(format!("garden-hooks-{name}-{}", uuid::Uuid::new_v4()));
        let sink = Arc::new(FileSink::open(&root.join("journal")).expect("open the sink"));
        Cloud { root, sink }
    }

    pub(super) fn config(&self, epoch: u64) -> JoinedConfig {
        JoinedConfig {
            object: ObjectPlaneConfig {
                store: Endpoint::Local(self.root.join("objects")),
                store_token: None,
                pointer: Endpoint::Local(self.root.join("pointer.json")),
                pointer_token: None,
                graph: GraphBinding {
                    owner: "owner-test".into(),
                    graph_id: GRAPH.into(),
                    generation: 1,
                },
                epoch,
                holder: format!("holder-{epoch}"),
                state_dir: None,
                layout: Layout::default(),
                cold_hydrate: Default::default(),
            },
            sink: Endpoint::Local(self.root.join("journal")),
            sink_token: None,
        }
    }

    pub(super) fn disk(&self, name: &str) -> PathBuf {
        self.root.join(format!("disk-{name}")).join("profile")
    }

    fn pointer_watermark(&self) -> Option<u64> {
        FilePointer::new(self.root.join("pointer.json"))
            .read()
            .expect("read the pointer")
            .and_then(|record| record.journal_watermark)
    }

    fn sink_floor_head(&self) -> (u64, u64) {
        let page = self
            .sink
            .read_after(JournalSeq(0), 1)
            .expect("read the sink");
        (page.floor.0, page.head.0)
    }

    /// Every record the sink holds, in order.
    fn records(&self) -> Vec<(u64, Record<'static>)> {
        let mut out = Vec::new();
        let page = self
            .sink
            .read_after(JournalSeq(0), usize::MAX / 2)
            .expect("read the sink");
        for batch in &page.batches {
            for decoded in batch.records().expect("decode a batch") {
                out.push((decoded.seq, decoded.record));
            }
        }
        out
    }
}

impl Drop for Cloud {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// One process on one disk: its plane (hooks activated for its profile) and its app.
pub(super) struct Cell {
    pub(super) plane: JoinedPlane,
    pub(super) hop: Arc<FaultySink>,
    pub(super) app: AppHandle,
    pub(super) profile: PathBuf,
}

impl Cell {
    /// The graph's authority admits `epoch`, the plane opens over the shared sink (behind a
    /// pass-through hop), hydrates and replays `disk`, and the app starts on it, its rooms
    /// registered with the plane, as gardend boots.
    pub(super) fn boot(cloud: &Cloud, epoch: u64, disk: &str, journal: JournalConfig) -> Cell {
        cloud
            .sink
            .claim_epoch(epoch)
            .expect("admit the epoch in the journal");
        FilePointer::new(cloud.root.join("pointer.json"))
            .claim(epoch, &format!("holder-{epoch}"))
            .expect("admit the epoch in the pointer");
        let hop = FaultySink::new(cloud.sink.clone());
        let plane =
            JoinedPlane::assemble(cloud.config(epoch), hop.clone(), journal).expect("assemble");
        plane.set_reply_timeouts(Duration::from_secs(20), Duration::from_secs(60));
        let profile = cloud.disk(disk);
        let selection = PlaneSelection::Object(plane.clone())
            .with_document_finisher(crate::journal::derive::finish_document_record);
        selection
            .hydrate_and_replay(&profile)
            .expect("hydrate and replay");
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);
        let app = crate::test_support::build_mock_app_for_tests(true);
        crate::headless::register_rooms_with_plane(&selection, &app);
        Cell {
            plane,
            hop,
            app,
            profile,
        }
    }

    pub(super) fn create_graph(&self) {
        crate::graph_service::create_graph_service(
            &self.app,
            crate::graph_service::CreateGraphInput {
                graph_id: Some(GRAPH.into()),
                title: "Hooks specimen".into(),
                description: None,
                operation_id: None,
            },
        )
        .expect("create the graph");
    }

    pub(super) fn create_document(&self, document_id: &str) {
        block_on(
            crate::mcp_workspace_crdt_service::mcp_local_create_document(
                self.app.clone(),
                &json!({"graphId": GRAPH, "documentId": document_id, "title": document_id}),
            ),
        )
        .expect("create the document");
    }

    /// `write_document` through the real MCP handler.
    pub(super) fn write(&self, document_id: &str, markdown: &str) -> Result<Value, String> {
        block_on(crate::document_mutation_service::mcp_local_write_document(
            self.app.clone(),
            &json!({"graph_id": GRAPH, "document_id": document_id,
                    "content": markdown, "format": "markdown"}),
        ))
    }

    pub(super) fn read(&self, document_id: &str) -> String {
        crate::document_mcp_service::mcp_local_read_document(
            self.app.clone(),
            &json!({"graph_id": GRAPH, "document_id": document_id,
                    "format": "markdown", "maxChars": 1_000_000}),
        )
        .expect("read the document")["content"]
            .as_str()
            .expect("markdown content")
            .to_string()
    }

    pub(super) fn graph_dir(&self) -> PathBuf {
        self.profile.join("graphs").join(GRAPH)
    }

    fn room(&self, document_id: &str) -> Arc<Room> {
        let state_path = crate::paths::document_ydoc_state_path(&self.graph_dir(), document_id);
        block_on(
            self.app
                .state::<RoomRegistry>()
                .get_or_create(&format!("doc:{GRAPH}:{document_id}"), state_path),
        )
        .expect("open the room")
    }

    /// What a reply waits for: every record issued so far off the machine.
    pub(super) fn settle(&self) {
        assert_eq!(
            block_on(hooks::reply_wait(&self.profile)),
            Some(Ok(())),
            "the journal did not take everything written so far"
        );
    }

    pub(super) fn checkpoint(
        &self,
    ) -> Result<(crate::cell_durability::FlushOutcome, FlushAttemptOutcome), String> {
        crate::cell_durability::checkpoint_forced_through(
            &self.plane,
            &self.profile,
            FlushTrigger::ManualForced,
        )
    }

    /// See the module documentation, "The kill".
    pub(super) fn kill(self) {
        self.plane.journal_handle().shutdown();
        if let Some(registry) = self.app.try_state::<RoomRegistry>() {
            for key in registry.room_keys_for_test() {
                registry.evict_room(&key);
            }
        }
        self.plane.deactivate_hooks();
        drop(self);
        // Let the dead process's spawned tasks see their rooms evicted.
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A Y.Doc's content as one string (schema-agnostic: the XML of the `content` fragment).
fn doc_xml(doc: &Doc) -> String {
    let fragment = doc.get_or_insert_xml_fragment("content");
    let txn = doc.transact();
    yrs::GetString::get_string(&fragment, &txn)
}

/// The Y.Doc a sidecar holds.
fn sidecar(path: &Path) -> Option<Doc> {
    let bytes = std::fs::read(path).ok()?;
    let doc = Doc::new();
    doc.transact_mut()
        .apply_update(Update::decode_v1(&bytes).expect("the sidecar decodes"))
        .expect("the sidecar applies");
    Some(doc)
}

/// Whether `doc` already holds everything `update` carries.
fn holds(doc: &Doc, update: &[u8]) -> bool {
    let before = doc.transact().state_vector();
    let copy = Doc::new();
    copy.transact_mut()
        .apply_update(
            Update::decode_v1(
                &doc.transact()
                    .encode_state_as_update_v1(&StateVector::default()),
            )
            .unwrap(),
        )
        .unwrap();
    copy.transact_mut()
        .apply_update(Update::decode_v1(update).unwrap())
        .unwrap();
    let after = copy.transact().state_vector();
    after == before
}

/// A browser's Y.Doc holding what the room holds now.
fn person_synced(room: &Arc<Room>) -> Doc {
    let state = block_on(room.with_doc(|doc| {
        doc.transact()
            .encode_state_as_update_v1(&StateVector::default())
    }));
    let person = Doc::new();
    person
        .transact_mut()
        .apply_update(Update::decode_v1(&state).unwrap())
        .unwrap();
    person
}

/// The person types `text` at the end of the first block; returns the update her browser sends.
fn person_types(person: &Doc, text: &str) -> Vec<u8> {
    let before = person.transact().state_vector();
    let fragment = person.get_or_insert_xml_fragment("content");
    {
        let mut txn = person.transact_mut();
        match fragment.get(&txn, 0).and_then(XmlOut::into_xml_element) {
            Some(element) => {
                let leaf = element
                    .get(&txn, 0)
                    .and_then(XmlOut::into_xml_text)
                    .expect("the first block's text");
                let at = leaf.len(&txn);
                leaf.insert(&mut txn, at, text);
            }
            None => {
                fragment.push_back(&mut txn, XmlTextPrelim::new(text));
            }
        }
    }
    person.transact().encode_state_as_update_v1(&before)
}

fn y_update(update: &[u8]) -> Vec<u8> {
    Message::Sync(SyncMessage::Update(update.to_vec())).encode_v1()
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Serve `room` over a real socket through the room loop the routes use.
async fn serve(room: Arc<Room>, app: AppHandle) -> String {
    serve_with(
        room,
        app,
        Arc::new(crate::cell_lifecycle::CellLifecycle::new()),
    )
    .await
}

/// [`serve`], each socket holding a lease of `lifecycle` as the routes' sockets do (the room loop
/// takes the socket's activity handle since the idle-sleep work; a lifecycle with no idle period
/// that never drains closes nothing).
async fn serve_with(
    room: Arc<Room>,
    app: AppHandle,
    lifecycle: Arc<crate::cell_lifecycle::CellLifecycle>,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = axum::Router::new().route(
        "/ws",
        axum::routing::get(move |ws: axum::extract::ws::WebSocketUpgrade| {
            let (room, app, lifecycle) = (room.clone(), app.clone(), lifecycle.clone());
            async move {
                let lease = lifecycle
                    .open_websocket()
                    .expect("the cell admits the socket");
                ws.on_upgrade(move |socket| async move {
                    let activity = lease.activity();
                    let _lease = lease;
                    crate::crdt_engine::rooms::serve_convergent(
                        socket,
                        room,
                        app,
                        GRAPH.to_string(),
                        RoomAccess::ReadWrite,
                        activity,
                    )
                    .await
                })
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("ws://{address}/ws")
}

async fn connect(url: &str) -> Socket {
    tokio_tungstenite::connect_async(url)
        .await
        .expect("connect the websocket")
        .0
}

/// The next y-sync Update the socket receives within `within` (other messages skipped).
async fn next_update(socket: &mut Socket, within: Duration) -> Option<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        let left = deadline - tokio::time::Instant::now();
        match tokio::time::timeout(left, socket.next()).await {
            Ok(Some(Ok(Ws::Binary(data)))) => {
                if let Ok(Message::Sync(SyncMessage::Update(update))) = Message::decode_v1(&data) {
                    return Some(update);
                }
            }
            Ok(Some(Ok(_))) => {}
            _ => return None,
        }
    }
    None
}

/// The close the socket receives within `within`: (code, reason).
async fn next_close(socket: &mut Socket, within: Duration) -> Option<(u16, String)> {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        let left = deadline - tokio::time::Instant::now();
        match tokio::time::timeout(left, socket.next()).await {
            Ok(Some(Ok(Ws::Close(Some(frame))))) => {
                return Some((u16::from(frame.code), frame.reason.to_string()))
            }
            Ok(Some(Ok(Ws::Close(None)))) => return Some((0, "no code".into())),
            Ok(None) => return Some((0, "EOF".into())),
            Ok(Some(Err(err))) => return Some((0, format!("client error: {err:?}"))),
            Ok(Some(Ok(_))) => {}
            Err(_) => return None,
        }
    }
    None
}

/// The Y.Doc updates the sink holds for the room whose sidecar is `room` (profile-relative).
fn journaled_updates(cloud: &Cloud, room: &str) -> Vec<Vec<u8>> {
    cloud
        .records()
        .into_iter()
        .filter_map(|(_, record)| match record {
            Record::Ydoc { room: at, update } if at == room => Some(update.into_owned()),
            _ => None,
        })
        .collect()
}

fn relative(profile: &Path, path: &Path) -> String {
    path.strip_prefix(profile)
        .unwrap()
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

// ------------------------------------------------------------- MCP writes

/// An MCP `write_document` through the real queue, executor, room and projection flush: the
/// reply says `journaled` (checked), and only once every record the write produced is in the
/// sink. Killed with no checkpoint ever taken, a fresh disk holds the document exactly as read.
#[test]
fn mcp_a_confirmed_write_is_journaled_and_survives_a_kill() {
    let _serial = serial();
    let cloud = Cloud::new("mcp");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    let reply = one
        .write("d1", "# Kept\n\nA confirmed paragraph.")
        .expect("the write");
    assert_eq!(reply["durability"], json!("journaled"), "{reply}");
    assert_eq!(reply["durabilityChecked"], json!(true));
    // Confirmed means in the sink: the room's delta and the document record are there.
    let room = relative(
        &one.profile,
        &crate::paths::document_ydoc_state_path(&one.graph_dir(), "d1"),
    );
    assert!(!journaled_updates(&cloud, &room).is_empty());
    assert!(cloud.records().iter().any(|(_, record)| matches!(
        record,
        Record::File(crate::journal::record::FileOp::Put { path, .. })
            if path.ends_with("documents/d1/document.json")
    )));
    let confirmed = one.read("d1");
    assert!(confirmed.contains("A confirmed paragraph."), "{confirmed}");
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    assert!(
        cloud.pointer_watermark().is_none(),
        "no checkpoint was taken"
    );
    assert_eq!(
        two.read("d1"),
        confirmed,
        "the fresh disk holds what was confirmed"
    );
    two.kill();
}

/// While the journal's sink is unreachable a write is never confirmed: its reply waits out the
/// reply bound and is an error. Once the journal lags past its bound, a new write is refused
/// before it has any effect. Killed during the outage, a fresh disk holds every write confirmed
/// before it, and not the unconfirmed one.
#[test]
fn mcp_no_reply_while_the_sink_is_unreachable() {
    let _serial = serial();
    let cloud = Cloud::new("mcp-outage");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_millis(400)));
    one.plane
        .set_reply_timeouts(Duration::from_millis(700), Duration::from_millis(700));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Before the outage.")
        .expect("the first write");
    let confirmed = one.read("d1");

    one.hop.set_unreachable(true);
    let started = Instant::now();
    let error = one
        .write("d1", "During the outage.")
        .expect_err("a write the sink never took is not confirmed");
    assert!(
        started.elapsed() >= Duration::from_millis(700),
        "the reply waited out its bound ({:?})",
        started.elapsed()
    );
    assert!(error.contains(NOT_STORED), "{error}");
    assert!(one.plane.journal_handle().status().lagging);
    let refused_at = Instant::now();
    let refused = one
        .write("d1", "Refused at the door.")
        .expect_err("a lagging journal admits no write");
    assert!(refused.contains(UNAVAILABLE), "{refused}");
    assert!(refused_at.elapsed() < Duration::from_millis(500));
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let recovered = two.read("d1");
    assert_eq!(recovered, confirmed);
    assert!(!recovered.contains("During the outage."));
    two.kill();
}

// ------------------------------------------------------------ live typing

/// Typing over a real socket: another client sees a frame only once its record is in the sink
/// (journal, release the room's lock, wait for the commit, then broadcast). Killed before any
/// checkpoint and before the room's group commit could matter, a fresh disk holds the typing.
#[test]
fn socket_typing_is_broadcast_only_once_stored_and_survives_a_kill() {
    let _serial = serial();
    let cloud = Cloud::new("socket");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Typed into: ").expect("the seed write");
    let room = one.room("d1");
    let state_path = crate::paths::document_ydoc_state_path(&one.graph_dir(), "d1");
    let room_rel = relative(&one.profile, &state_path);
    let person = person_synced(&room);
    let frame = person_types(&person, "keystrokes over a real socket");

    block_on(async {
        let url = serve(room.clone(), one.app.clone()).await;
        let mut writer = connect(&url).await;
        let mut watcher = connect(&url).await;
        writer
            .send(Ws::Binary(y_update(&frame).into()))
            .await
            .unwrap();
        let seen = next_update(&mut watcher, Duration::from_secs(20))
            .await
            .expect("the other client sees the typing");
        assert_eq!(seen, frame);
        assert!(
            journaled_updates(&cloud, &room_rel)
                .iter()
                .any(|update| update == &frame),
            "the broadcast came after the frame's record was in the sink"
        );
    });
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let recovered = sidecar(&crate::paths::document_ydoc_state_path(
        &two.graph_dir(),
        "d1",
    ))
    .expect("the sidecar was replayed");
    assert!(holds(&recovered, &frame), "the typing survived the kill");
    assert!(doc_xml(&recovered).contains("keystrokes over a real socket"));
    two.kill();
}

/// Typing during a sink outage: the frame is applied and journaled but not broadcast, and once
/// the journal lags past its bound the room loop closes every socket with 4503. A new frame is
/// refused before it has any effect. Nothing that was stored is lost; the frame that never
/// reached the sink is not on the fresh disk, and the client's re-push on reconnect stores it.
#[test]
fn socket_typing_during_an_outage_closes_the_sockets() {
    let _serial = serial();
    let cloud = Cloud::new("socket-outage");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_millis(300)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Typed into: ").expect("the seed write");
    let room = one.room("d1");
    let person = person_synced(&room);
    let stored = person_types(&person, "stored");

    let unstored = block_on(async {
        let url = serve(room.clone(), one.app.clone()).await;
        let mut writer = connect(&url).await;
        let mut watcher = connect(&url).await;
        writer
            .send(Ws::Binary(y_update(&stored).into()))
            .await
            .unwrap();
        assert!(next_update(&mut watcher, Duration::from_secs(20))
            .await
            .is_some());

        one.hop.set_unreachable(true);
        let unstored = person_types(&person, " lost");
        writer
            .send(Ws::Binary(y_update(&unstored).into()))
            .await
            .unwrap();
        let (code, reason) = next_close(&mut writer, Duration::from_secs(10))
            .await
            .expect("the writer's socket is closed");
        assert_eq!(code, JOURNAL_UNAVAILABLE_CLOSE, "{reason}");
        let (code, reason) = next_close(&mut watcher, Duration::from_secs(10))
            .await
            .expect("the watcher's socket is closed too");
        assert_eq!(code, JOURNAL_UNAVAILABLE_CLOSE, "{reason}");
        // Retry the same change immediately on connection. It can arrive on
        // either side of the server sending Close. A TCP reset loses the code.
        let retry = y_update(&person_types(&person, "!"));
        for _ in 0..4 {
            let mut late = connect(&url).await;
            late.send(Ws::Binary(retry.clone().into())).await.unwrap();
            let (code, reason) = next_close(&mut late, Duration::from_secs(10))
                .await
                .expect("the late socket is closed");
            assert_eq!(code, JOURNAL_UNAVAILABLE_CLOSE, "{reason}");
            late.flush().await.expect("acknowledge the server close");
        }
        unstored
    });
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let state_path = crate::paths::document_ydoc_state_path(&two.graph_dir(), "d1");
    let recovered = sidecar(&state_path).expect("the sidecar was replayed");
    assert!(holds(&recovered, &stored), "what was stored survived");
    assert!(
        !holds(&recovered, &unstored),
        "what never reached the sink is not there"
    );
    // The client reconnects and re-sends its whole state (y-sync does); now it is stored.
    let room = two.room("d1");
    let full = person
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    block_on(async {
        let url = serve(room.clone(), two.app.clone()).await;
        let mut writer = connect(&url).await;
        writer
            .send(Ws::Binary(
                Message::Sync(SyncMessage::SyncStep2(full.clone()))
                    .encode_v1()
                    .into(),
            ))
            .await
            .unwrap();
    });
    assert!(wait_until(Duration::from_secs(20), || block_on(
        room.with_doc(|doc| holds(doc, &unstored))
    )));
    two.settle();
    two.kill();
    let three = Cell::boot(&cloud, 3, "three", journal_config(Duration::from_secs(30)));
    let recovered = sidecar(&crate::paths::document_ydoc_state_path(
        &three.graph_dir(),
        "d1",
    ))
    .expect("the sidecar was replayed");
    assert!(
        holds(&recovered, &unstored),
        "the re-pushed typing is stored now"
    );
    assert!(holds(&recovered, &full), "including the reconnected edit");
    three.kill();
}

// ----------------------------------------------------------------- ledgers

fn draft(tag: &str) -> garden_ledger::Draft {
    garden_ledger::Draft {
        witness: "https://example.org/witness".into(),
        vocab: "notes".into(),
        subjects: vec![garden_ledger::Subject {
            subject: format!("https://example.org/s/{tag}"),
            class: "https://example.org/C".into(),
            parents: vec![],
        }],
        mode: garden_ledger::Mode::Assert,
        payload: format!("{{\"tag\":\"{tag}\"}}").into_bytes(),
        txn: None,
        extra: Default::default(),
    }
}

/// Ledger appends through the registry's ledger room, a checkpoint after the third, two more,
/// a kill: the fresh disk hydrates three frames and replays the other two with `Ledger::apply`
/// (each record carries its stream's previous tip, the overlap `apply` needs). The stream file
/// and the writer id are byte for byte what the first process held, and the replayed ledger
/// appends on as the same writer.
#[test]
fn ledger_frames_replay_across_a_checkpoint() {
    let _serial = serial();
    let cloud = Cloud::new("ledger");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    let ledger_dir = one.graph_dir().join("ledger").join("notes");
    let registry = one.app.state::<RoomRegistry>();
    let room = block_on(
        registry.get_or_create_ledger(&format!("ledger:{GRAPH}:notes"), ledger_dir.clone()),
    )
    .expect("open the ledger room");
    for tag in ["a", "b", "c"] {
        block_on(room.append(draft(tag))).expect("append");
    }
    one.settle();
    let (_, attempt) = one.checkpoint().expect("checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    for tag in ["d", "e"] {
        block_on(room.append(draft(tag))).expect("append");
    }
    one.settle();
    let origin = std::fs::read_to_string(ledger_dir.join(garden_ledger::ORIGIN_FILE)).unwrap();
    let stream = ledger_dir.join(format!("{}.log", origin.trim()));
    let held = std::fs::read(&stream).unwrap();
    drop(room);
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let ledger_dir = two.graph_dir().join("ledger").join("notes");
    assert_eq!(
        std::fs::read_to_string(ledger_dir.join(garden_ledger::ORIGIN_FILE)).unwrap(),
        origin
    );
    assert_eq!(
        std::fs::read(ledger_dir.join(format!("{}.log", origin.trim()))).unwrap(),
        held,
        "the stream is the five frames, byte for byte"
    );
    let registry = two.app.state::<RoomRegistry>();
    let room =
        block_on(registry.get_or_create_ledger(&format!("ledger:{GRAPH}:notes"), ledger_dir))
            .expect("reopen the ledger room");
    let appended = block_on(room.append(draft("f"))).expect("append after replay");
    assert_eq!(appended.seq, 6, "the same writer, its next position");
    drop(room);
    two.kill();
}

// ------------------------------------------------------------------- files

/// The storage helpers on a journaled profile: puts, appends (at their offsets), copies, links,
/// removes and secrets replay to the same files on a fresh disk. A derived index is not
/// journaled; a file written inside a RocksDB store stands in a barrier, and the reply after it
/// waits for the checkpoint the barrier owes.
#[test]
fn files_helpers_replay_and_the_rules_for_what_is_left_out() {
    let _serial = serial();
    let cloud = Cloud::new("files");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    let g = one.graph_dir();
    crate::storage::write_bytes(&g.join("notes/a.json"), b"{\"a\":1}").unwrap();
    crate::storage::write_bytes(&g.join("notes/a.json"), b"{\"a\":2}").unwrap();
    crate::storage::append_secret_line_unsynced(
        &one.profile.join("worklog/hooks.jsonl"),
        "{\"n\":1}",
    )
    .unwrap();
    crate::storage::append_secret_line(&one.profile.join("worklog/hooks.jsonl"), "{\"n\":2}")
        .unwrap();
    crate::storage::copy_file_atomic(&g.join("notes/a.json"), &g.join("notes/copy.json")).unwrap();
    crate::storage_file_ops::link_or_copy_deferred_dir_sync(
        &g.join("notes/a.json"),
        &g.join("notes/link.json"),
    )
    .unwrap();
    crate::storage::write_bytes(&g.join("notes/gone.json"), b"x").unwrap();
    assert!(crate::storage::remove_file_if_exists(&g.join("notes/gone.json")).unwrap());
    crate::storage::write_bytes(&g.join("scratch/deep/b.json"), b"b").unwrap();
    crate::storage::remove_dir_all(&g.join("scratch")).unwrap();
    crate::storage_file_ops::write_secret_bytes(&g.join("keys/secret.key"), b"secret").unwrap();
    one.settle();
    assert!(one.plane.journal_handle().status().barrier.is_none());

    // A write inside a store's directory (a closed one, which a checkpoint copies as files): a
    // barrier, and the reply waits for the checkpoint it owes.
    crate::storage::write_bytes(&g.join("side.oxigraph/EXTRA"), b"outside the WAL").unwrap();
    assert!(one.plane.journal_handle().status().barrier.is_some());
    one.settle();
    assert!(
        cloud.pointer_watermark().is_some(),
        "the reply waited for a checkpoint"
    );
    assert!(wait_until(Duration::from_secs(20), || one
        .plane
        .journal_handle()
        .status()
        .barrier
        .is_none()));

    // After that checkpoint: an index is not journaled, a document is.
    let index = g.join("indexes/semantic/blocks.json");
    crate::storage::write_bytes(&index, b"{\"derived\":true}").unwrap();
    crate::storage::write_bytes(&g.join("notes/after.json"), b"after").unwrap();
    one.settle();
    let expected: Vec<(String, Vec<u8>)> = [
        "notes/a.json",
        "notes/copy.json",
        "notes/link.json",
        "notes/after.json",
        "keys/secret.key",
    ]
    .iter()
    .map(|rel| (rel.to_string(), std::fs::read(g.join(rel)).unwrap()))
    .collect();
    let worklog = std::fs::read(one.profile.join("worklog/hooks.jsonl")).unwrap();
    assert_eq!(worklog, b"{\"n\":1}\n{\"n\":2}\n");
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let g = two.graph_dir();
    for (rel, bytes) in &expected {
        assert_eq!(
            std::fs::read(g.join(rel)).ok().as_ref(),
            Some(bytes),
            "{rel}"
        );
    }
    assert_eq!(
        std::fs::read(two.profile.join("worklog/hooks.jsonl")).unwrap(),
        worklog
    );
    assert!(!g.join("notes/gone.json").exists());
    assert!(!g.join("scratch").exists());
    assert!(
        !g.join("indexes/semantic/blocks.json").exists(),
        "a derived index is not journaled"
    );
    assert_eq!(
        std::fs::read(g.join("side.oxigraph/EXTRA")).unwrap(),
        b"outside the WAL",
        "the checkpoint the barrier owed holds the store's file"
    );
    two.kill();
}

/// The writers origin/main gained on 11-28/29 that bypass the file helpers
/// (`docs/journal-row8-inventory.md`, the section on that merge): a backup under the profile
/// holds a RocksDB store, so a barrier stands in for it and its reply waits for the checkpoint
/// that carries it; after that checkpoint an adopted document identity (a put after its rename)
/// and a withdrawn service grant (a journaled removal) reach the fresh disk through the journal
/// only. Each fails without its hook: the backup is missing, or the old identity or the
/// withdrawn grant comes back.
#[test]
fn files_the_merged_writers_journal_or_stand_a_barrier() {
    let _serial = serial();
    let cloud = Cloud::new("merged-writers");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "# Kept\n\nwhat the backup carries")
        .expect("write d1");
    let g = one.graph_dir();
    // Before the checkpoint: a published identity and the owner's consent to a grant.
    let minted = crate::document_incarnation_store::ensure_document_incarnation_id(&g, "d1")
        .expect("publish an identity");
    let grant = crate::local_service_host::ServiceGrant {
        grant: crate::loopback_token_grants::COMPUTE_GRANT_PROFILE.to_string(),
        graphs: vec![GRAPH.to_string()],
    };
    crate::local_service_host::write_service_grant(&one.profile, "made-up-service", Some(&grant))
        .expect("record the consent");
    one.settle();
    assert!(one.plane.journal_handle().status().barrier.is_none());

    // A backup to its default place under the profile: a barrier, and a checkpoint before the
    // reply.
    let backup = block_on(crate::graph_backup::backup_graph_running(
        &one.app, GRAPH, None,
    ))
    .expect("back the graph up");
    let backup_dir = PathBuf::from(backup["path"].as_str().expect("the backup's path"));
    let backup_rel = backup_dir
        .strip_prefix(&one.profile)
        .expect("the default place is under the profile")
        .to_path_buf();
    let backup_record = std::fs::read(backup_dir.join("graph.json")).expect("the backup's record");
    assert!(
        one.plane.journal_handle().status().barrier.is_some(),
        "a barrier stands in for the backup"
    );
    one.settle();
    assert!(
        cloud.pointer_watermark().is_some(),
        "the reply waited for a checkpoint"
    );
    assert!(wait_until(Duration::from_secs(20), || one
        .plane
        .journal_handle()
        .status()
        .barrier
        .is_none()));

    // After it, in the journal only: a create's repair adopts the identity its client asked
    // for, and the owner withdraws the consent.
    let asked = uuid::Uuid::new_v4().to_string();
    crate::document_incarnation_store::adopt_document_incarnation(&g, "d1", &minted, &asked)
        .expect("adopt the asked identity");
    crate::local_service_host::write_service_grant(&one.profile, "made-up-service", None)
        .expect("withdraw the consent");
    one.settle();
    assert!(one.plane.journal_handle().status().barrier.is_none());
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let backup_dir = two.profile.join(&backup_rel);
    assert_eq!(
        std::fs::read(backup_dir.join("graph.json")).ok(),
        Some(backup_record),
        "the backup is not on the fresh disk"
    );
    assert!(
        backup_dir.join("store.oxigraph").join("CURRENT").is_file(),
        "the backup's store is not on the fresh disk"
    );
    assert_eq!(
        crate::document_incarnation_store::read_document_incarnation_id(&two.graph_dir(), "d1")
            .expect("read the identity"),
        Some(asked),
        "replay brought back the identity the repair replaced"
    );
    assert_eq!(
        crate::local_service_host::read_service_grant(&two.profile, "made-up-service")
            .expect("read the consent"),
        None,
        "replay brought back a withdrawn consent"
    );
    two.kill();
}

// --------------------------------------------------- the flush-failure hole

/// A deferred frame is journaled while it is in memory only. The checkpoint's room flush fails
/// (its sidecar cannot be written), the checkpoint fails, and the room is evicted with the frame
/// in no file. The next checkpoint succeeds, but claims the journal only below the frame's
/// record, so the sink keeps it, and a fresh disk replays the typing. Without the bound the
/// checkpoint would have claimed (and the sink dropped) the record: its cut is past it.
#[test]
fn hole_a_failed_room_flush_never_lets_a_checkpoint_drop_the_typing() {
    let _serial = serial();
    let cloud = Cloud::new("hole");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Typed into: ").expect("the seed write");
    let (_, attempt) = one.checkpoint().expect("a first checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let room = one.room("d1");
    let person = person_synced(&room);
    let frame = person_types(&person, "held in memory only");
    assert!(block_on(room.apply_frame_in_memory_for_test(&frame)).expect("apply the frame"));
    assert!(room.state_is_dirty_for_test());
    one.settle();
    let room_rel = relative(
        &one.profile,
        &crate::paths::document_ydoc_state_path(&one.graph_dir(), "d1"),
    );
    let frame_seq = JournalSeq(
        cloud
            .records()
            .into_iter()
            .find_map(|(seq, record)| match record {
                Record::Ydoc { room, update } if room == room_rel.as_str() && *update == *frame => {
                    Some(seq)
                }
                _ => None,
            })
            .expect("the frame's record is in the sink"),
    );

    // The disk refuses the sidecar's directory (the old sidecar stays, as a failing disk leaves
    // it): the room's flush cannot write it.
    let state_path = crate::paths::document_ydoc_state_path(&one.graph_dir(), "d1");
    let state_dir = state_path.parent().unwrap().to_path_buf();
    let permissions = |mode: u32| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    permissions(0o500);
    let failed = one.checkpoint();
    permissions(0o755);
    assert!(
        failed.is_err(),
        "the room flush failed, so did the checkpoint"
    );
    assert!(
        room.is_evicted_for_test(),
        "the room that could not be written was evicted"
    );

    let cut = one.plane.journal_handle().checkpoint_cut().unwrap();
    assert!(
        cut.sealed >= frame_seq,
        "an unbounded checkpoint would claim the frame"
    );
    let (_, attempt) = one.checkpoint().expect("the next checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let watermark = cloud.pointer_watermark().expect("a journaled checkpoint");
    assert!(
        watermark < frame_seq.0,
        "the checkpoint claims only below the lost frame ({watermark} < {})",
        frame_seq.0
    );
    one.settle();
    let (floor, _) = cloud.sink_floor_head();
    assert!(
        floor < frame_seq.0,
        "the sink still holds the frame's record"
    );
    drop(room);
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let recovered = sidecar(&crate::paths::document_ydoc_state_path(
        &two.graph_dir(),
        "d1",
    ))
    .expect("the sidecar was replayed");
    assert!(
        holds(&recovered, &frame),
        "the typing survived the failed flush"
    );
    two.kill();
}

// --------------------------------------------------------- no journaled plane

/// With no journaled plane over a profile, every hook does nothing observable: no ticket, no
/// admission refusal, no reply wait, the old verdict, a broadcast before the write returns, and
/// nothing left behind for an eviction to report.
#[test]
fn no_plane_the_hooks_do_nothing_observable() {
    let root = std::env::temp_dir().join(format!("garden-hooks-none-{}", uuid::Uuid::new_v4()));
    let path = root.join("graphs/g/documents/d/document.json");
    crate::storage::write_bytes(&path, b"{}").unwrap();
    assert!(hooks::plane_for(&path).is_none());
    for record in [
        JournalRecord::FilePut {
            path: &path,
            bytes: b"{}",
        },
        JournalRecord::FileAppend {
            path: &path,
            offset: 0,
            bytes: b"{}",
        },
        JournalRecord::FileRemove { path: &path },
        JournalRecord::Ydoc {
            room: &path,
            update: b"\x00\x00",
        },
        JournalRecord::Ledger {
            dir: &root,
            vocab: "v",
            origin: "cell-a",
            change: super::LedgerChange::Applied { frames: b"" },
        },
    ] {
        assert!(hooks::journal(record).is_none());
    }
    assert_eq!(hooks::admit_write(&path), Ok(()));
    assert!(hooks::journal_status_watch(&path).is_none());
    assert_eq!(block_on(hooks::reply_wait(&path)), None);
    let epoch = crate::cell_durability::current_write_epoch();
    assert_eq!(
        block_on(hooks::reply_durability_awaited(true, epoch, &path)),
        Ok(hooks::reply_durability(true, epoch))
    );
    assert_ne!(
        hooks::reply_durability(true, epoch),
        WriteDurability::Journaled
    );

    // A room write broadcasts before it returns, as it always did.
    block_on(async {
        use yrs::{Map, WriteTxn};
        let state_path = root.join("ydoc/update-v1.bin");
        let room = RoomRegistry::default()
            .get_or_create("doc:none:d", state_path)
            .await
            .unwrap();
        let mut rx = room.subscribe_updates_for_test();
        room.update_doc_classified(|_doc, txn| {
            txn.get_or_insert_map("metadata").insert(txn, "k", true);
            Ok(())
        })
        .await
        .unwrap();
        assert!(rx.try_recv().is_ok(), "broadcast before the write returned");
        assert!(room
            .apply_frame_in_memory_for_test(&{
                let person = Doc::new();
                person_types(&person, "x")
            })
            .await
            .unwrap());
        assert!(rx.try_recv().is_ok(), "a frame too");
        assert_eq!(room.journaled_in_memory_for_test(), 0);
    });
    let _ = std::fs::remove_dir_all(&root);
}

// ------------------------------------------------- lean: classes and derived state

/// Every regular file under `root` as (profile-relative path, bytes).
fn profile_files(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => walk(root, &path, out),
                Ok(kind) if kind.is_file() => {
                    out.insert(
                        relative(root, &path),
                        std::fs::read(&path).unwrap_or_default(),
                    );
                }
                _ => {}
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// What a person can observe of the graph: each document as markdown and as blocks, the
/// document list, and the RDF the document projection owns.
fn observed(cell: &Cell, documents: &[&str]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for document_id in documents {
        out.push((format!("markdown {document_id}"), cell.read(document_id)));
        let blocks = block_on(crate::document_mcp_blocks::mcp_local_read_blocks(
            cell.app.clone(),
            &json!({"graphId": GRAPH, "documentId": document_id, "limit": 5000}),
        ))
        .expect("read blocks");
        out.push((format!("blocks {document_id}"), blocks.to_string()));
    }
    let mut listed = crate::document_mcp_service::mcp_local_list_documents(
        cell.app.clone(),
        &json!({"graphId": GRAPH}),
    )
    .expect("list documents");
    // When the listing was produced is not graph state.
    if let Some(object) = listed.as_object_mut() {
        object.remove("generatedAt");
    }
    out.push(("list".to_string(), listed.to_string()));
    let rdf = block_on(crate::rdf_service::mcp_local_sparql_query(
        cell.app.clone(),
        &json!({"graphId": GRAPH, "query":
            "SELECT ?s ?p ?o WHERE { GRAPH ?g { ?s ?p ?o } \
             FILTER(STRSTARTS(STR(?s), \"urn:mnemosyne:local:document:\")) }"}),
    ))
    .expect("query the document projection's RDF");
    let mut rows: Vec<String> = rdf
        .pointer("/results/bindings")
        .or_else(|| rdf.get("rows"))
        .and_then(Value::as_array)
        .map(|rows| rows.iter().map(Value::to_string).collect())
        .unwrap_or_default();
    rows.sort();
    assert!(!rows.is_empty(), "the document projection owns RDF: {rdf}");
    out.push(("rdf".to_string(), rows.join("\n")));
    out
}

/// `observed` with every disk's profile path written `<profile>`: a record keeps the absolute
/// path it was written under, and a cold record's Y.Doc path is derived from where the profile
/// is now, so the same graph on a disk at another path differs only there.
fn without_profile_paths(
    observed: Vec<(String, String)>,
    profiles: &[&Path],
) -> Vec<(String, String)> {
    observed
        .into_iter()
        .map(|(what, mut seen)| {
            for profile in profiles {
                seen = seen.replace(&profile.display().to_string(), "<profile>");
            }
            (what, seen)
        })
        .collect()
}

/// A Y.Doc sidecar as a person sees it: its state vector and its projection (body, blocks and
/// TipTap JSON, object keys sorted: two encodings of one state need not be the same bytes, and
/// yrs iterates an element's attributes in an order two decodes need not share).
fn sidecar_state(bytes: &[u8]) -> (Vec<u8>, String) {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                Value::Object(
                    keys.into_iter()
                        .map(|key| (key.clone(), sorted(&map[key])))
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    let doc = Doc::new();
    doc.transact_mut()
        .apply_update(Update::decode_v1(bytes).expect("the sidecar decodes"))
        .expect("the sidecar applies");
    let vector = doc.transact().state_vector().encode_v1();
    let projection = crate::crdt_engine::projection::materialize_ydoc(&doc, "d");
    let content = json!([
        projection.body,
        sorted(&projection.blocks_json),
        sorted(&projection.tiptap_json)
    ]);
    (vector, content.to_string())
}

/// Write kinds through the real engine (create, write, an edit, a second document, a memory),
/// then "kill, empty disk, replay" against the same writes with no kill:
///
/// * every file the journal holds as authority is equal (Y.Doc sidecars as states; every other
///   file byte for byte, document records included, which the journal carries without their
///   projected fields), and every derived side file replay rebuilt is equal byte for byte;
/// * what a person reads is equal (markdown, blocks, the list, the document projection's RDF);
/// * no derived, process-local or secret file is in the journal, and each room projection's
///   record travels stripped;
/// * every file of the profile is classified (`durable_plane::classes`): a new writer that adds
///   a file no rule names fails here.
#[test]
fn lean_replay_rebuilds_derived_state_equal_to_no_kill() {
    let _serial = serial();
    let cloud = Cloud::new("lean");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    let reply = one
        .write("d1", "# Alpha\n\nfirst paragraph\n\nsecond paragraph")
        .expect("write d1");
    let block = reply["block_ids"][1]
        .as_str()
        .or_else(|| reply["blockIds"][1].as_str())
        .expect("a block id")
        .to_string();
    block_on(
        crate::mcp_block_mutation_service::mcp_local_edit_block_text(
            one.app.clone(),
            &json!({"graphId": GRAPH, "documentId": "d1", "blockId": block.clone(),
                "operations": [{"type": "insert", "offset": 5, "text": " EDITED"}]}),
        ),
    )
    .expect("edit a block");
    one.create_document("d2");
    one.write("d2", "beta body\n\nwith two blocks")
        .expect("write d2");
    block_on(crate::geist_memory_service::mcp_local_remember(
        one.app.clone(),
        &json!({"graphId": GRAPH, "content": "a lean fact", "scope": "graph",
                "documentId": "d1", "blockIds": [block]}),
    ))
    .expect("remember");
    // A process-local file and a secret, written through the same helpers their writers use.
    crate::storage::write_secret_json(
        &one.profile.join("loopback.json"),
        &json!({"token": "lean-master-token-0d5c", "pid": 1}),
    )
    .unwrap();
    crate::storage::append_secret_line(&one.profile.join("loopback-audit.jsonl"), "{\"e\":1}")
        .unwrap();
    crate::storage::write_secret_json(
        &one.profile.join("provider-keys.json"),
        &json!({"keys": {"openrouter": "lean-secret-key-77aa"}}),
    )
    .unwrap();
    one.settle();
    let before_reads = profile_files(&one.profile);

    // Every file is classified.
    let unknown: Vec<&String> = before_reads
        .keys()
        .filter(|rel| super::classes::classify(rel).is_none())
        .collect();
    assert!(unknown.is_empty(), "files no rule names: {unknown:?}");

    // What the journal holds.
    let records = cloud.records();
    let mut stripped = 0;
    for (_, record) in &records {
        let Record::File(op) = record else { continue };
        let path = op.path();
        assert!(
            super::classes::journaled(path),
            "{path} is journaled but is {:?}",
            super::classes::classify(path)
        );
        if path.ends_with("/document.json") {
            if let crate::journal::record::FileOp::Put { bytes, .. } = op {
                let record: Value = serde_json::from_slice(bytes).expect("a record");
                if record.get("journalDerive").is_some() {
                    stripped += 1;
                    for field in ["body", "tiptapXml", "tiptapJson", "tree", "blocks"] {
                        assert!(record.get(field).is_none(), "{field} travelled");
                    }
                }
            }
        }
    }
    assert!(
        stripped >= 3,
        "room projections' records travel stripped ({stripped})"
    );
    let sink_bytes: Vec<u8> = cloud
        .sink
        .read_after(JournalSeq(0), usize::MAX / 2)
        .expect("read the sink")
        .batches
        .into_iter()
        .flat_map(|batch| batch.bytes)
        .collect();
    for secret in ["lean-master-token-0d5c", "lean-secret-key-77aa"] {
        assert!(
            !sink_bytes
                .windows(secret.len())
                .any(|window| window == secret.as_bytes()),
            "{secret} reached the journal"
        );
    }

    let observed_one = observed(&one, &["d1", "d2"]);
    let profile_one = one.profile.clone();
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    // A lazy hydrate leaves the cold files remote: fetch them, to compare file for file.
    super::cold::materialize(&two.profile).expect("fetch the cold files");
    let replayed = profile_files(&two.profile);
    let graph_prefix = format!("graphs/{GRAPH}/");
    let mut compared = 0;
    for (rel, bytes) in &before_reads {
        let class = super::classes::classify(rel);
        let skip = !rel.starts_with(&graph_prefix)
            || rel.contains(".oxigraph/")
            || rel.contains("/indexes/")
            || rel.ends_with("tail-commit.json")
            || rel.ends_with("projection-stamp.json");
        if skip || class == Some(super::classes::PathClass::ProcessLocal) {
            continue;
        }
        let got = replayed
            .get(rel)
            .unwrap_or_else(|| panic!("{rel} is missing after the replay"));
        if rel.ends_with("update-v1.bin") {
            assert_eq!(sidecar_state(got), sidecar_state(bytes), "{rel}");
        } else if rel.ends_with("/document.json") || rel.ends_with("/tiptap.json") {
            // Equal as JSON: a TipTap node's attributes come out in the order yrs iterates
            // them, which two decodes of one Y.Doc state need not share (journal::derive).
            let parse = |raw: &[u8]| serde_json::from_slice::<Value>(raw).expect("json");
            assert_eq!(parse(got), parse(bytes), "{rel}");
            if rel.ends_with("/document.json") {
                // Everything but the projected fields is byte for byte what was written.
                let authority = |raw: &[u8]| {
                    let mut record = parse(raw);
                    for field in ["body", "tiptapXml", "tiptapJson", "tree", "blocks"] {
                        record.as_object_mut().expect("a record").remove(field);
                    }
                    serde_json::to_string(&record).expect("serialize")
                };
                assert_eq!(authority(got), authority(bytes), "{rel}");
            }
        } else {
            assert_eq!(
                String::from_utf8_lossy(got),
                String::from_utf8_lossy(bytes),
                "{rel}"
            );
        }
        compared += 1;
    }
    assert!(compared >= 20, "compared {compared} files");
    for rel in [
        "loopback.json",
        "loopback-audit.jsonl",
        "provider-keys.json",
    ] {
        assert!(!replayed.contains_key(rel), "{rel} came back");
    }
    // The tail markers vouched for RDF this replay did not rebuild: gone, so the next
    // projection repairs it.
    assert!(!replayed
        .keys()
        .any(|rel| rel.ends_with("tail-commit.json") || rel.ends_with("projection-stamp.json")));
    let profiles = [profile_one.as_path(), two.profile.as_path()];
    assert_eq!(
        without_profile_paths(observed(&two, &["d1", "d2"]), &profiles),
        without_profile_paths(observed_one, &profiles)
    );
    two.kill();
}

/// An object boot with no checkpoint and an empty journal comes up with the graph the cell was
/// started for; a boot that finds a journal does not create it again.
#[test]
fn lean_a_pristine_object_boot_creates_the_cell_graph() {
    let _serial = serial();
    let cloud = Cloud::new("pristine");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    let selection = PlaneSelection::Object(one.plane.clone());
    assert_eq!(selection.pristine_cell_graph().as_deref(), Some(GRAPH));
    let created = crate::headless::create_pristine_cell_graph(&selection, &one.app)
        .expect("create the cell graph");
    assert_eq!(created.as_deref(), Some(GRAPH));
    assert!(one.graph_dir().join("graph.json").is_file());
    one.create_document("d1");
    one.write("d1", "after the pristine boot").expect("write");
    one.settle();
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let selection = PlaneSelection::Object(two.plane.clone());
    assert_eq!(selection.pristine_cell_graph(), None);
    assert_eq!(
        crate::headless::create_pristine_cell_graph(&selection, &two.app).unwrap(),
        None
    );
    assert!(
        two.graph_dir().join("graph.json").is_file(),
        "the replayed graph"
    );
    assert!(two.read("d1").contains("after the pristine boot"));
    // The graph's publication was journaled at its final path, not its staging path.
    assert!(!cloud.records().iter().any(|(_, record)| matches!(
        record,
        Record::File(op) if op.path().starts_with(".graph-staging")
    )));
    two.kill();
}

/// A successor's epoch fences the running cell: its next write fails, and the plane reports
/// the journal stopped *fenced*, which gardend turns into exit code 4.
#[test]
fn lean_a_fenced_cell_learns_it_must_exit() {
    let _serial = serial();
    let cloud = Cloud::new("fenced-exit");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.settle();
    let selection = PlaneSelection::Object(one.plane.clone());
    cloud.sink.claim_epoch(2).expect("a successor's epoch");
    let refused = one.write("d1", "written after the takeover");
    assert!(refused.is_err(), "{refused:?}");
    let stop = block_on(async {
        tokio::time::timeout(Duration::from_secs(10), selection.journal_stopped())
            .await
            .expect("the journal stopped")
    });
    assert!(stop.fenced, "{stop:?}");
    one.kill();
}

/// A write in flight when a newer epoch fences the cell (host acceptance F, cloud-4 wave 4): it
/// passed admission while the journal was open, then its hot commit's RDF tail meets the store
/// tap after the journal has stopped for good, and the tap refuses it. The executor used to take
/// that refusal for a passing failure and retried it through the whole backoff (25 attempts,
/// about 20 s), so a fenced cell exited with the request still open and the client saw its
/// connection drop. Now the caller is answered at once, and the answer is not a success.
#[test]
fn lean_a_write_in_flight_when_the_cell_is_fenced_is_answered_at_once() {
    let _serial = serial();
    let cloud = Cloud::new("fenced-in-flight");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "# Before\n\nstored before the takeover")
        .expect("write before the takeover");
    one.settle();

    // Hold the graph's lifecycle lease: the next write passes admission (the journal is open)
    // and then waits for the lease, as a request in flight when the fence lands does.
    let coordinator =
        one.app
            .state::<crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator>();
    let lease = block_on(coordinator.acquire_lifecycle_exclusive(GRAPH)).expect("hold the lease");
    let app = one.app.clone();
    let writer = std::thread::spawn(move || {
        let reply = block_on(crate::document_mutation_service::mcp_local_write_document(
            app,
            &json!({"graph_id": GRAPH, "document_id": "d1",
                    "content": "written by a fenced cell", "format": "markdown"}),
        ));
        (reply, Instant::now())
    });
    // Time for the writer to pass admission and reach the lease (no hook reports the wait).
    std::thread::sleep(Duration::from_millis(500));

    // A newer epoch takes the graph; the next shipment tells this cell, and its journal stops.
    cloud.sink.claim_epoch(2).expect("a successor's epoch");
    crate::storage::write_bytes(&one.graph_dir().join("notes/fence.json"), b"{}").unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || matches!(
            one.plane.journal_handle().admission(),
            crate::journal::Admission::Failed(_)
        )),
        "the journal never learned of the fence"
    );
    let released = Instant::now();
    drop(lease);
    drop(coordinator);
    let (reply, answered) = writer.join().expect("the writer thread");
    let waited = answered.duration_since(released);
    let error = reply.expect_err("a fenced cell confirmed a write");
    assert!(error.contains(NOT_STORED), "{error}");
    assert!(
        waited < Duration::from_secs(5),
        "the fenced write was answered only after {waited:?}: {error}"
    );
    one.kill();
}

// -------------------------------------------- the boot lane: a cell that comes and goes

/// A hop in front of the real directory object store that holds every PUT while `hold` is on
/// (a checkpoint caught in its upload phase); everything else passes straight through.
struct StallingStore {
    inner: super::object::store::DirObjectStore,
    held: std::sync::Mutex<bool>,
    released: std::sync::Condvar,
    waiting: std::sync::atomic::AtomicUsize,
}

impl StallingStore {
    fn new(root: PathBuf) -> Arc<StallingStore> {
        Arc::new(StallingStore {
            inner: super::object::store::DirObjectStore::new(root),
            held: std::sync::Mutex::new(false),
            released: std::sync::Condvar::new(),
            waiting: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn hold(&self, on: bool) {
        *self.held.lock().unwrap() = on;
        self.released.notify_all();
    }

    /// PUTs held right now.
    fn waiting(&self) -> usize {
        self.waiting.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl super::object::store::ObjectStore for StallingStore {
    fn put_if_absent(
        &self,
        key: &str,
        body: &[u8],
    ) -> Result<super::object::store::PutOutcome, String> {
        {
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut held = self.held.lock().unwrap();
            if *held {
                self.waiting
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                while *held && Instant::now() < deadline {
                    held = self
                        .released
                        .wait_timeout(held, Duration::from_millis(50))
                        .unwrap()
                        .0;
                }
                self.waiting
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.inner.put_if_absent(key, body)
    }

    fn get(
        &self,
        key: &str,
        range: Option<super::object::store::ByteRange>,
        limit: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        self.inner.get(key, range, limit)
    }

    fn head(&self, key: &str) -> Result<Option<super::object::store::ObjectInfo>, String> {
        self.inner.head(key)
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        self.inner.delete(key)
    }

    fn list(
        &self,
        prefix: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<super::object::store::ListPage, String> {
        self.inner.list(prefix, cursor, limit)
    }

    fn describe(&self) -> String {
        format!("stalling hop over {}", self.inner.describe())
    }
}

impl Cell {
    /// [`Cell::boot`] with the object store behind `store`.
    fn boot_with_store(
        cloud: &Cloud,
        epoch: u64,
        disk: &str,
        journal: JournalConfig,
        store: Arc<StallingStore>,
    ) -> Cell {
        cloud
            .sink
            .claim_epoch(epoch)
            .expect("admit the epoch in the journal");
        FilePointer::new(cloud.root.join("pointer.json"))
            .claim(epoch, &format!("holder-{epoch}"))
            .expect("admit the epoch in the pointer");
        let hop = FaultySink::new(cloud.sink.clone());
        let plane = JoinedPlane::assemble_with_store(
            cloud.config(epoch),
            hop.clone(),
            journal,
            Box::new(store),
        )
        .expect("assemble");
        plane.set_reply_timeouts(Duration::from_secs(20), Duration::from_secs(60));
        let profile = cloud.disk(disk);
        let selection = PlaneSelection::Object(plane.clone())
            .with_document_finisher(crate::journal::derive::finish_document_record);
        selection
            .hydrate_and_replay(&profile)
            .expect("hydrate and replay");
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);
        let app = crate::test_support::build_mock_app_for_tests(true);
        crate::headless::register_rooms_with_plane(&selection, &app);
        Cell {
            plane,
            hop,
            app,
            profile,
        }
    }
}

/// The next SyncStep2 the socket receives within `within`.
async fn next_step2(socket: &mut Socket, within: Duration) -> Option<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        let left = deadline - tokio::time::Instant::now();
        match tokio::time::timeout(left, socket.next()).await {
            Ok(Some(Ok(Ws::Binary(data)))) => {
                if let Ok(Message::Sync(SyncMessage::SyncStep2(update))) = Message::decode_v1(&data)
                {
                    return Some(update);
                }
            }
            Ok(Some(Ok(_))) => {}
            _ => return None,
        }
    }
    None
}

/// The periodic checkpoint's triggers read the journal no committed checkpoint covers: it grows
/// with every write, a checkpoint drops what it holds (its own marker is never counted, so a
/// quiet cell owes nothing for its last commit), and a boot that replays an uncovered tail
/// counts it from the start, together with the documents the replay changed.
#[test]
fn boot_the_uncovered_journal_is_what_no_checkpoint_holds() {
    use super::cell::{CheckpointPolicy, CheckpointReason};
    let _serial = serial();
    let cloud = Cloud::new("uncovered");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Counted until a checkpoint holds it.")
        .expect("the write");
    one.settle();
    let before = one.plane.journal_handle().uncovered();
    assert!(before.bytes > 0, "{before:?}");
    assert!(before.oldest_age.is_some(), "{before:?}");
    let selection = PlaneSelection::Object(one.plane.clone());
    let by_size = CheckpointPolicy {
        journal_bytes: 1,
        max_age: Duration::from_secs(3600),
        ..CheckpointPolicy::default()
    };
    assert_eq!(
        selection.checkpoint_due(&by_size),
        Some(CheckpointReason::JournalBytes)
    );
    let cut_at = Instant::now();
    let (_, outcome) = one.checkpoint().expect("a checkpoint");
    assert_eq!(outcome, FlushAttemptOutcome::Published);
    let after = one.plane.journal_handle().uncovered();
    assert!(
        after.oldest_age.map_or(true, |age| age <= cut_at.elapsed()),
        "what the checkpoint holds is no longer counted: {after:?}"
    );
    assert!(after.bytes < before.bytes, "{after:?} vs {before:?}");

    one.write("d1", "Written after the checkpoint.")
        .expect("a second write");
    one.settle();
    std::thread::sleep(Duration::from_millis(20));
    let by_age = CheckpointPolicy {
        journal_bytes: u64::MAX,
        max_age: Duration::from_millis(10),
        ..CheckpointPolicy::default()
    };
    assert_eq!(
        selection.checkpoint_due(&by_age),
        Some(CheckpointReason::JournalAge)
    );
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let replayed = two.plane.journal_handle().uncovered();
    assert!(
        replayed.bytes > 0,
        "the replayed tail is counted: {replayed:?}"
    );
    assert!(
        two.plane
            .replayed_documents()
            .contains(&(GRAPH.to_string(), "d1".to_string())),
        "{:?}",
        two.plane.replayed_documents()
    );
    two.kill();
}

/// A checkpoint caught in its upload phase (every PUT held) stalls no reader: a document read,
/// the graph-wide read fence, a SPARQL query, and a write all finish while the upload is still
/// held, and `/health`'s ledger says a checkpoint is in progress. The object plane gives the
/// store lifecycle gate back before it hashes or sends a byte.
#[test]
fn boot_reads_proceed_while_a_checkpoint_uploads() {
    let _serial = serial();
    let cloud = Cloud::new("upload-stall");
    let store = StallingStore::new(cloud.root.join("objects"));
    let one = Cell::boot_with_store(
        &cloud,
        1,
        "one",
        journal_config(Duration::from_secs(30)),
        store.clone(),
    );
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Readable while the checkpoint uploads.")
        .expect("the write");
    one.settle();

    store.hold(true);
    let plane = one.plane.clone();
    let checkpoint = std::thread::spawn(move || {
        plane.run_checkpoint(
            super::cell::CheckpointReason::JournalBytes,
            FlushTrigger::RpoCeiling,
        )
    });
    assert!(
        wait_until(Duration::from_secs(60), || store.waiting() > 0),
        "the checkpoint reached its upload phase"
    );
    assert!(one.plane.checkpoint_ledger().in_progress());

    let started = Instant::now();
    assert!(one
        .read("d1")
        .contains("Readable while the checkpoint uploads."));
    block_on(crate::crdt_engine::flush_ops::await_document_projections(
        one.app.clone(),
        GRAPH.to_string(),
        None,
    ))
    .expect("the graph-wide read fence");
    block_on(crate::mcp_graph_service::mcp_local_query_graph(
        one.app.clone(),
        &json!({"graph_id": GRAPH,
                "query": "SELECT (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }"}),
    ))
    .expect("a SPARQL read");
    one.write("d1", "Written while the checkpoint uploads.")
        .expect("a write");
    let elapsed = started.elapsed();
    assert!(
        store.waiting() > 0,
        "the upload was held the whole time the reads ran"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "the reads waited for the upload: {elapsed:?}"
    );

    store.hold(false);
    let (_, outcome) = checkpoint
        .join()
        .expect("the checkpoint thread")
        .expect("the checkpoint");
    assert_eq!(outcome, FlushAttemptOutcome::Published);
    assert!(!one.plane.checkpoint_ledger().in_progress());
    one.kill();
}

/// The mid-commit hole: a socket that connects while another client's frame is applied but its
/// journal batch is not committed yet is not sent that frame in its sync reply until the batch
/// commits (the broadcast to sockets already connected waits for the same commit), so no
/// client can hold a change a crash then loses.
#[test]
fn boot_a_socket_that_joins_mid_commit_is_sent_only_stored_state() {
    let _serial = serial();
    let cloud = Cloud::new("join-mid-commit");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Typed into: ").expect("the seed write");
    let room = one.room("d1");
    let state_path = crate::paths::document_ydoc_state_path(&one.graph_dir(), "d1");
    let room_rel = relative(&one.profile, &state_path);
    let person = person_synced(&room);
    let frame = person_types(&person, "a frame the sink has not taken yet");

    block_on(async {
        let url = serve(room.clone(), one.app.clone()).await;
        let mut writer = connect(&url).await;
        one.hop.stall(true);
        writer
            .send(Ws::Binary(y_update(&frame).into()))
            .await
            .unwrap();
        let mut applied = false;
        for _ in 0..500 {
            if room
                .with_doc(|doc| doc_xml(doc).contains("a frame the sink has not taken yet"))
                .await
            {
                applied = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(applied, "the room applied the frame");

        let mut joiner = connect(&url).await;
        let step1 = Message::Sync(SyncMessage::SyncStep1(StateVector::default())).encode_v1();
        joiner.send(Ws::Binary(step1.into())).await.unwrap();
        let early = next_step2(&mut joiner, Duration::from_millis(1500)).await;
        if let Some(state) = &early {
            let seen = Doc::new();
            seen.transact_mut()
                .apply_update(Update::decode_v1(state).unwrap())
                .unwrap();
            assert!(
                !doc_xml(&seen).contains("a frame the sink has not taken yet"),
                "the joiner was sent a frame the sink had not taken"
            );
        }
        assert!(
            journaled_updates(&cloud, &room_rel)
                .iter()
                .all(|update| update != &frame),
            "the sink was still held"
        );
        one.hop.stall(false);
        let state = next_step2(&mut joiner, Duration::from_secs(10))
            .await
            .expect("the sync reply once the batch committed");
        let seen = Doc::new();
        seen.transact_mut()
            .apply_update(Update::decode_v1(&state).unwrap())
            .unwrap();
        assert!(doc_xml(&seen).contains("a frame the sink has not taken yet"));
        assert!(journaled_updates(&cloud, &room_rel)
            .iter()
            .any(|update| update == &frame));
    });
    one.kill();
}

/// The stop sequence's first step: once the plane is stopping a write is refused before any
/// effect with an explicit error, and once the cell drains every socket on a journaled room is
/// closed with 4503 ("the cell is stopping; reconnect"), so its client reconnects to the next.
#[test]
fn boot_a_stopping_cell_refuses_writes_and_closes_its_sockets() {
    use crate::crdt_engine::rooms::CELL_STOPPING_REASON;
    let _serial = serial();
    let cloud = Cloud::new("stopping");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Before the stop.").expect("the write");
    let room = one.room("d1");
    let lifecycle = Arc::new(crate::cell_lifecycle::CellLifecycle::new());
    block_on(async {
        let url = serve_with(room.clone(), one.app.clone(), lifecycle.clone()).await;
        let mut socket = connect(&url).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        one.plane.begin_stopping();
        assert!(lifecycle.begin_draining());
        let (code, reason) = next_close(&mut socket, Duration::from_secs(10))
            .await
            .expect("the socket was closed");
        assert_eq!(code, JOURNAL_UNAVAILABLE_CLOSE);
        assert_eq!(reason, CELL_STOPPING_REASON);
    });
    let refused = one
        .write("d1", "After the stop began.")
        .expect_err("a stopping cell admits no write");
    assert!(
        refused.contains(UNAVAILABLE) && refused.contains("stopping"),
        "{refused}"
    );
    one.kill();
}

/// After a replay, the documents it changed are re-projected in the background from boot; while
/// one is still pending, its read fence (and a graph-wide one) answers "projection pending"
/// within about two seconds instead of running the projection itself, and once the
/// re-projection is done reads answer at once.
#[test]
fn boot_replayed_documents_reproject_in_the_background_and_reads_answer_pending() {
    use crate::crdt_engine::flush_ops::{
        await_document_projections, boot_reprojection, hold_passes_for_test, is_projection_pending,
    };
    let _serial = serial();
    let cloud = Cloud::new("reproject");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("d1");
    one.write("d1", "Replayed, then re-projected.")
        .expect("the write");
    one.settle();
    one.kill();

    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let selection = PlaneSelection::Object(two.plane.clone());
    assert!(selection
        .replayed_documents()
        .contains(&(GRAPH.to_string(), "d1".to_string())));
    let lifecycle = Arc::new(crate::cell_lifecycle::CellLifecycle::new());
    hold_passes_for_test(Some(GRAPH));
    let pending = block_on(super::cell::reproject_replayed_documents(
        &selection,
        &two.app,
        &lifecycle,
        Duration::from_millis(200),
    ));
    assert!(pending >= 1, "the projection is held: {pending}");

    let started = Instant::now();
    let error = block_on(await_document_projections(
        two.app.clone(),
        GRAPH.to_string(),
        Some("d1".to_string()),
    ))
    .expect_err("a pending document answers pending");
    assert!(is_projection_pending(&error), "{error}");
    let graph_wide = block_on(await_document_projections(
        two.app.clone(),
        GRAPH.to_string(),
        None,
    ))
    .expect_err("so does a graph-wide read");
    assert!(is_projection_pending(&graph_wide), "{graph_wide}");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "pending was answered promptly: {:?}",
        started.elapsed()
    );

    hold_passes_for_test(None);
    assert!(
        wait_until(
            Duration::from_secs(60),
            || boot_reprojection::pending_count() == 0
        ),
        "the re-projection finished"
    );
    let at = Instant::now();
    block_on(await_document_projections(
        two.app.clone(),
        GRAPH.to_string(),
        Some("d1".to_string()),
    ))
    .expect("the re-projected document reads");
    assert!(at.elapsed() < Duration::from_secs(5));
    assert!(two.read("d1").contains("Replayed, then re-projected."));
    two.kill();
}

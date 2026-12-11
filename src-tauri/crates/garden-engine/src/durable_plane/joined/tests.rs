//! The joined plane, end to end: a write is journaled and confirmed, a
//! checkpoint is taken through the real flush funnel and capture, the process
//! is killed, a fresh disk is hydrated from the objects and the journal is
//! replayed, and the result equals what was confirmed.
//!
//! Everything is real: temporary profiles on disk, the directory object store,
//! the pointer file, the file journal sink (behind the journal lane's
//! fault-injecting hop where a sink must fail), real Y.Doc updates, a real
//! RocksDB store and a real websocket room. Nothing is mocked.
//!
//! **The kill.** Every kill here is simulated in-process, and faithfully: the
//! journal is shut down at once, abandoning everything it has not shipped
//! (its open batch, its sealed batches, a retry it was waiting on), every
//! handle of the process is dropped, and its disk is never read again. What
//! survives is exactly what a SIGKILL leaves behind: the sink file holds the
//! batches whose append returned, the pointer and the objects hold what was
//! committed and uploaded. A kill inside a checkpoint uses the object plane's
//! kill points, which stop the attempt at the named step with nothing after
//! it run. A torn tail inside the sink file (a kill in the middle of a write)
//! is the file sink's own business, tested by the journal lane byte by byte.
//! No case here needs a second OS process: fencing lives in the files (or, in
//! production, the Durable Object), not in process identity.
//!
//! Groups, for the validator (`cargo test --lib durable_plane::joined::`):
//! `e2e_a` to `e2e_g` (the proof), `order_*` (finding 3), `cache_disk_*`,
//! `wiring_*`.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use oxigraph::model::{GraphName, NamedNode, Quad};
use yrs::updates::decoder::Decode;
use yrs::{
    Doc, GetString, ReadTxn, StateVector, Transact, Update, XmlElementPrelim, XmlFragment,
    XmlTextPrelim,
};

// `use super::*` gives the joined plane's `pub` items. What these tests named through the
// parent's own imports is imported here: from another crate (the engine declares this module,
// S4) a glob of the parent brings only its `pub` items, and `DurablePlane` must be in scope for
// its methods.
use super::*;
use crate::cell_durability::{FlushAttemptOutcome, FlushOutcome, HydrateMode, HydrateOutcome};
use crate::cell_durability_trace::FlushTrigger;
use crate::durable_plane::object::layout::Layout;
use crate::durable_plane::object::manifest::GraphBinding;
use crate::durable_plane::object::pointer::{CheckpointPointer, FilePointer, PointerRecord};
use crate::durable_plane::object::{
    kill_at, Endpoint, KillPoint, ObjectPlane, ObjectPlaneConfig, EPOCH_ENV, HOLDER_ENV,
    OBJECT_STORE_ENV, OBJECT_TOKEN_ENV, POINTER_ENV,
};
use crate::durable_plane::{
    select_plane_with, DurableAck, DurablePlane, JournalRecord, JournalSeq, NoRooms, PlaneKind,
    PlaneSelection,
};
use crate::journal::file_sink::FileSink;
use crate::journal::record::Record;
use crate::journal::replay::{replay, Appliers};
use crate::journal::sink::{Fence, JournalSink};
use crate::journal::tests::FaultySink;
use crate::journal::{Admission, JournalConfig};

const ROOM: &str = "graphs/g1/ydocs/documents/d1/update-v1.bin";
const PAGE: usize = 8 * 1024 * 1024;

// ------------------------------------------------------------------ helpers

fn serial() -> MutexGuard<'static, ()> {
    crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Quick journal timers, so the tests do not wait on the production cadence.
fn journal_config() -> JournalConfig {
    JournalConfig {
        waiter_delay: Duration::from_millis(1),
        frame_delay: Duration::from_millis(20),
        lag_bound: Duration::from_secs(30),
        retry_initial: Duration::from_millis(5),
        retry_max: Duration::from_millis(50),
        ..JournalConfig::default()
    }
}

/// `future`'s output if it resolves within `timeout`.
fn wait<F: Future>(future: F, timeout: Duration) -> Option<F::Output> {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a test runtime")
        .block_on(async move { tokio::time::timeout(timeout, future).await.ok() })
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// Deterministic incompressible bytes.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// A paragraph typed into `doc`; returns the update it made.
fn paragraph(doc: &Doc, text: &str) -> Vec<u8> {
    let fragment = doc.get_or_insert_xml_fragment("content");
    let mut txn = doc.transact_mut();
    let element = fragment.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
    element.push_back(&mut txn, XmlTextPrelim::new(text));
    txn.encode_update_v1()
}

fn doc_text(doc: &Doc) -> String {
    let fragment = doc.get_or_insert_xml_fragment("content");
    let txn = doc.transact();
    fragment.get_string(&txn)
}

/// What the Y.Doc sidecar at `path` says, if there is one.
fn sidecar_text(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let doc = Doc::new();
    {
        let mut txn = doc.transact_mut();
        txn.apply_update(Update::decode_v1(&bytes).expect("the sidecar decodes"))
            .expect("the sidecar applies");
    }
    Some(doc_text(&doc))
}

/// The graph state a disk holds: every regular file under the profile as
/// (path, bytes). Y.Doc sidecars are left out and compared by what they say
/// ([`sidecar_text`]): a sidecar rebuilt from deltas is the same document, not
/// necessarily the same bytes. RocksDB stores are compared by opening them.
/// Cold files a lazy hydrate left remote are part of the state: they are
/// fetched first (`cold::materialize`), so the comparison is of what the
/// graph holds, wherever its bytes are.
fn files(profile: &Path) -> BTreeMap<String, Vec<u8>> {
    crate::durable_plane::cold::materialize(profile).expect("fetch the cold files");
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().unwrap().is_dir() {
                if name != "ydocs" && !name.ends_with(".oxigraph") {
                    walk(root, &path, out);
                }
            } else if name != ".lock" {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(profile, profile, &mut out);
    out
}

/// The durable side of one graph, which outlives every process and every
/// disk: the objects, the pointer and the journal sink, in one temporary
/// directory. Each disk is a fresh profile directory under it.
struct Cloud(PathBuf);

impl Cloud {
    fn new(name: &str) -> Cloud {
        Cloud(std::env::temp_dir().join(format!("garden-joined-{name}-{}", uuid::Uuid::new_v4())))
    }

    fn pointer_path(&self) -> PathBuf {
        self.0.join("pointer.json")
    }

    fn sink_dir(&self) -> PathBuf {
        self.0.join("journal")
    }

    /// One process's configuration: everything shared, its own epoch and
    /// holder.
    fn config(&self, epoch: u64) -> JoinedConfig {
        JoinedConfig {
            object: ObjectPlaneConfig {
                store: Endpoint::Local(self.0.join("objects")),
                store_token: None,
                pointer: Endpoint::Local(self.pointer_path()),
                pointer_token: None,
                graph: GraphBinding {
                    owner: "owner-test".into(),
                    graph_id: "g1".into(),
                    generation: 1,
                },
                epoch,
                holder: format!("holder-{epoch}"),
                state_dir: None,
                layout: Layout::default(),
                cold_hydrate: Default::default(),
            },
            sink: Endpoint::Local(self.sink_dir()),
            sink_token: None,
        }
    }

    /// A disk: a profile directory (fresh unless an earlier process used the
    /// same name).
    fn disk(&self, name: &str) -> PathBuf {
        self.0.join(format!("disk-{name}")).join("profile")
    }

    fn pointer(&self) -> Option<PointerRecord> {
        FilePointer::new(self.pointer_path())
            .read()
            .expect("read the pointer")
    }
}

impl Drop for Cloud {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The graph's Durable Object, as the tests stand it up for the cases where
/// two cells must talk to one authority at once: one journal sink both talk
/// to, the pointer file, and the act of starting a cell (admit its epoch and
/// holder in both, then hand it its configuration).
struct Authority {
    sink: Arc<FileSink>,
}

impl Authority {
    fn new(cloud: &Cloud) -> Authority {
        Authority {
            sink: Arc::new(FileSink::open(&cloud.sink_dir()).expect("open the sink")),
        }
    }

    fn start_cell(
        &self,
        cloud: &Cloud,
        epoch: u64,
        sink: Arc<dyn JournalSink>,
        journal: JournalConfig,
    ) -> JoinedPlane {
        self.sink
            .claim_epoch(epoch)
            .expect("admit the epoch in the journal");
        FilePointer::new(cloud.pointer_path())
            .claim(epoch, &format!("holder-{epoch}"))
            .expect("admit the epoch in the pointer");
        JoinedPlane::assemble(cloud.config(epoch), sink, journal).expect("assemble the plane")
    }
}

/// One process on one disk.
struct Process {
    plane: JoinedPlane,
    profile: PathBuf,
}

impl Process {
    /// Open the plane with the local wiring gardend uses (which admits this
    /// epoch in the sink and the pointer), then boot on `disk`.
    fn boot(cloud: &Cloud, epoch: u64, disk: &str) -> (Process, HydrateOutcome) {
        let plane = JoinedPlane::open_with(cloud.config(epoch), journal_config())
            .expect("open the joined plane");
        Process::start(plane, cloud.disk(disk))
    }

    /// Boot an opened plane: its rooms, then hydrate and replay through the
    /// plane selection, as gardend boots.
    fn start(plane: JoinedPlane, profile: PathBuf) -> (Process, HydrateOutcome) {
        plane.register_rooms(Arc::new(NoRooms));
        let outcome = PlaneSelection::Object(plane.clone())
            .with_document_finisher(crate::journal::derive::finish_document_record)
            .hydrate_and_replay(&profile)
            .expect("hydrate and replay");
        (Process { plane, profile }, outcome)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.profile.join(rel)
    }

    fn record(&self, records: &[JournalRecord<'_>]) -> JournalSeq {
        self.plane
            .journal(records)
            .expect("journal the write")
            .expect("a journaled plane gives a sequence")
    }

    /// A whole-file write: the effect, then its record (effect, then log).
    fn put(&self, rel: &str, bytes: &[u8]) -> JournalSeq {
        let path = self.path(rel);
        write(&path, bytes);
        self.record(&[JournalRecord::FilePut { path: &path, bytes }])
    }

    fn append(&self, rel: &str, bytes: &[u8]) -> JournalSeq {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let offset = fs::metadata(&path)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        self.record(&[JournalRecord::FileAppend {
            path: &path,
            offset,
            bytes,
        }])
    }

    fn copy(&self, from: &str, to: &str) -> JournalSeq {
        let (source, path) = (self.path(from), self.path(to));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(&source, &path).unwrap();
        self.record(&[JournalRecord::FileCopy {
            source: &source,
            path: &path,
        }])
    }

    fn remove(&self, rel: &str) -> JournalSeq {
        let path = self.path(rel);
        fs::remove_file(&path).unwrap();
        self.record(&[JournalRecord::FileRemove { path: &path }])
    }

    fn remove_tree(&self, rel: &str) -> JournalSeq {
        let path = self.path(rel);
        fs::remove_dir_all(&path).unwrap();
        self.record(&[JournalRecord::TreeRemove { path: &path }])
    }

    /// A put the journal holds as parts (`journal.put-part`). The seam splits
    /// only above 32 MiB; this goes to the journal directly with small parts,
    /// as the write path would for a large file.
    fn put_in_parts(&self, rel: &str, bytes: &[u8], part: usize) -> JournalSeq {
        write(&self.path(rel), bytes);
        self.plane
            .journal_handle()
            .append(&Record::put_with_part_size(Cow::Borrowed(rel), bytes, part))
            .expect("append the parts")
    }

    /// A room's ordinary (not deferred) edit: the update applied, the room's
    /// whole state written to its sidecar, then the delta journaled.
    fn type_text(&self, room: &str, doc: &Doc, text: &str) -> JournalSeq {
        let update = paragraph(doc, text);
        let state = doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        let path = self.path(room);
        write(&path, &state);
        self.record(&[JournalRecord::Ydoc {
            room: &path,
            update: &update,
        }])
    }

    /// What a reply does before it reports a write durable.
    fn confirm(&self, seq: JournalSeq) {
        assert_eq!(
            wait(self.plane.durable(seq), Duration::from_secs(20)),
            Some(DurableAck::Committed),
            "write {} was not confirmed",
            seq.0
        );
    }

    fn checkpoint(&self) -> Result<(FlushOutcome, FlushAttemptOutcome), String> {
        crate::cell_durability::checkpoint_forced_through(
            &self.plane,
            &self.profile,
            FlushTrigger::ManualForced,
        )
    }

    /// The sink's floor and head, as this process's sink answers.
    fn sink_floor_head(&self) -> (u64, u64) {
        let page = self
            .plane
            .sink()
            .read_after(JournalSeq(0), 1)
            .expect("read the sink");
        (page.floor.0, page.head.0)
    }

    /// See the module documentation, "The kill".
    fn kill(self) {
        self.plane.journal_handle().shutdown();
        drop(self);
    }
}

/// Writes of every kind the write path journals through the seam (put,
/// overwrite, append, copy, remove, tree remove, a Y.Doc delta) and the one
/// it reaches only directly (a put in parts), each confirmed as a reply would
/// confirm it. Returns the last sequence.
fn every_kind(process: &Process, doc: &Doc, round: &str) -> JournalSeq {
    let seqs = [
        process.put(
            "graphs/g1/graph.json",
            format!("{{\"round\":\"{round}\"}}").as_bytes(),
        ),
        process.put(
            &format!("graphs/g1/documents/{round}/document.json"),
            b"{\"title\":\"draft\"}",
        ),
        process.put(
            &format!("graphs/g1/documents/{round}/document.json"),
            format!("{{\"title\":\"{round}\"}}").as_bytes(),
        ),
        process.append(
            "worklog/operation-completion.jsonl",
            format!("{{\"op\":\"{round}-1\"}}\n").as_bytes(),
        ),
        process.append(
            "worklog/operation-completion.jsonl",
            format!("{{\"op\":\"{round}-2\"}}\n").as_bytes(),
        ),
        process.copy(
            &format!("graphs/g1/documents/{round}/document.json"),
            &format!("graphs/g1/restore-points/rp-{round}/documents/{round}.json"),
        ),
        process.put(
            &format!("graphs/g1/documents/gone-{round}/document.json"),
            b"{}",
        ),
        process.remove(&format!("graphs/g1/documents/gone-{round}/document.json")),
        process.put(&format!("graphs/g1/scratch-{round}/a.json"), b"a"),
        process.put(&format!("graphs/g1/scratch-{round}/deep/b.json"), b"b"),
        process.remove_tree(&format!("graphs/g1/scratch-{round}")),
        process.put_in_parts(
            &format!("graphs/g1/indexes/semantic/{round}.bin"),
            &noise(round.len() as u64 + 7, 10_000),
            4096,
        ),
        process.type_text(ROOM, doc, &format!("typed in {round}")),
    ];
    for seq in seqs {
        process.confirm(seq);
    }
    *seqs.iter().max().unwrap()
}

// ------------------------------------------------------------------ the proof

/// (a) Confirmed writes of every kind, then a kill with no checkpoint ever
/// taken. A fresh process hydrates an empty disk (there is no checkpoint, so
/// it stays empty) and replays the whole journal: the recovered profile is the
/// confirmed one, file for file, and the document says what was typed. The
/// journal then continues above what it replayed.
#[test]
fn e2e_a_confirmed_writes_survive_a_kill_without_any_checkpoint() {
    let _serial = serial();
    let cloud = Cloud::new("a");
    let (writer, booted) = Process::boot(&cloud, 1, "one");
    assert_eq!(booted.mode, HydrateMode::Fresh);
    let doc = Doc::new();
    let last = every_kind(&writer, &doc, "a1");
    let last = last.max(every_kind(&writer, &doc, "a2"));
    let confirmed = files(&writer.profile);
    assert!(confirmed.contains_key("graphs/g1/indexes/semantic/a2.bin"));
    assert!(!confirmed.keys().any(|path| path.contains("scratch-")));
    writer.kill();
    assert!(cloud.pointer().is_none(), "no checkpoint was ever taken");

    let (reader, woken) = Process::boot(&cloud, 2, "two");
    assert_eq!(woken.mode, HydrateMode::Fresh);
    assert_eq!(files(&reader.profile), confirmed);
    assert_eq!(sidecar_text(&reader.path(ROOM)), Some(doc_text(&doc)));
    let next = reader.put("graphs/g1/after.json", b"{}");
    assert!(next > last, "{} after {}", next.0, last.0);
    reader.confirm(next);
    reader.kill();
}

/// (b) As (a), with a checkpoint in the middle. The checkpoint commits with
/// `journal_watermark = H0` and the journal is truncated to it; a second
/// checkpoint with nothing new is `ConfirmedClean` (the checkpoint marker the
/// journal sequenced after the commit is not a change). Then more confirmed
/// writes of every kind, among them overwrites and removals of what the
/// checkpoint holds; kill; a fresh disk hydrates the checkpoint and replays
/// only what is above `H0`.
#[test]
fn e2e_b_a_checkpoint_in_the_middle_then_a_kill() {
    let _serial = serial();
    let cloud = Cloud::new("b");
    let (writer, _) = Process::boot(&cloud, 1, "one");
    let doc = Doc::new();
    let before = every_kind(&writer, &doc, "b1");
    writer.put("graphs/g1/documents/old/document.json", b"{\"old\":true}");
    let held = writer.put("graphs/g1/documents/kept/document.json", b"{\"kept\":1}");
    writer.confirm(held);

    let (outcome, attempt) = writer.checkpoint().expect("checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert_eq!(outcome.sequence, 1);
    let record = cloud.pointer().expect("committed");
    let watermark = record
        .journal_watermark
        .expect("a journaled checkpoint claims H0");
    assert!(watermark >= held.0.max(before.0), "{watermark}");
    assert!(
        wait_until(Duration::from_secs(10), || writer.sink_floor_head().0
            >= watermark),
        "the journal was truncated to the checkpoint: {:?}",
        writer.sink_floor_head()
    );
    let (_, again) = writer.checkpoint().expect("a second checkpoint");
    assert_eq!(again, FlushAttemptOutcome::ConfirmedClean);
    assert_eq!(cloud.pointer().unwrap().seq, 1);

    every_kind(&writer, &doc, "b2");
    let seqs = [
        writer.put("graphs/g1/documents/kept/document.json", b"{\"kept\":2}"),
        writer.remove("graphs/g1/documents/old/document.json"),
        writer.append("worklog/operation-completion.jsonl", b"{\"op\":\"late\"}\n"),
    ];
    for seq in seqs {
        writer.confirm(seq);
    }
    let confirmed = files(&writer.profile);
    writer.kill();

    let (reader, woken) = Process::boot(&cloud, 2, "two");
    assert_eq!(woken.mode, HydrateMode::Restored);
    assert_eq!(files(&reader.profile), confirmed);
    assert_eq!(sidecar_text(&reader.path(ROOM)), Some(doc_text(&doc)));
    reader.kill();
}

/// (c) A kill between the object upload and the pointer commit (after the
/// uploads, and after the manifest PUT): nothing commits, so the journal is
/// not truncated past the previous checkpoint. A fresh disk hydrates that
/// checkpoint and replays everything above it, which holds every confirmed
/// write, those the dead checkpoint would have covered included. The next
/// checkpoint commits past the orphans.
#[test]
fn e2e_c_a_kill_between_object_upload_and_pointer_commit() {
    let _serial = serial();
    for point in [KillPoint::AfterUploads, KillPoint::AfterManifestPut] {
        let cloud = Cloud::new(&format!("c-{point:?}").to_lowercase());
        let (writer, _) = Process::boot(&cloud, 1, "one");
        let doc = Doc::new();
        every_kind(&writer, &doc, "c1");
        writer.checkpoint().expect("checkpoint 1");
        let first = cloud.pointer().expect("checkpoint 1 committed");
        let w1 = first.journal_watermark.unwrap();
        assert!(wait_until(Duration::from_secs(10), || writer
            .sink_floor_head()
            .0
            >= w1));
        every_kind(&writer, &doc, "c2");

        kill_at(Some(point));
        let killed = writer.checkpoint();
        kill_at(None);
        let error = killed.expect_err("the checkpoint was killed");
        assert!(error.contains("killed at"), "{point:?}: {error}");
        assert_eq!(
            cloud.pointer(),
            Some(first.clone()),
            "{point:?}: nothing committed"
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            writer.sink_floor_head().0,
            w1,
            "{point:?}: the journal is not truncated without a commit"
        );
        let confirmed = files(&writer.profile);
        writer.kill();

        let (reader, woken) = Process::boot(&cloud, 2, "two");
        assert_eq!(woken.mode, HydrateMode::Restored, "{point:?}");
        assert_eq!(files(&reader.profile), confirmed, "{point:?}");
        assert_eq!(sidecar_text(&reader.path(ROOM)), Some(doc_text(&doc)));
        let (outcome, attempt) = reader.checkpoint().expect("after the kill");
        assert_eq!(attempt, FlushAttemptOutcome::Published, "{point:?}");
        assert_eq!(outcome.sequence, 2, "{point:?}");
        reader.kill();
    }
}

/// (d) A kill between the pointer commit and the journal's truncation: the
/// pointer names the new checkpoint (watermark `W`) while the sink still
/// holds every batch it covers. Replaying the whole journal from 0 onto a
/// fresh copy of that checkpoint gives exactly the confirmed profile (replay
/// over a checkpoint that already covers it is harmless); a fresh process
/// hydrates the checkpoint, replays from `W`, gives the same profile, and
/// truncates the sink to `W` itself.
#[test]
fn e2e_d_a_kill_between_pointer_commit_and_journal_truncation() {
    let _serial = serial();
    let cloud = Cloud::new("d");
    let (writer, _) = Process::boot(&cloud, 1, "one");
    let doc = Doc::new();
    every_kind(&writer, &doc, "d1");
    writer.put(
        "graphs/g1/documents/d1/document.json",
        b"{\"overwritten\":true}",
    );
    let last = every_kind(&writer, &doc, "d2");

    kill_at(Some(KillPoint::AfterCommit));
    let killed = writer.checkpoint();
    kill_at(None);
    assert!(
        killed.is_err(),
        "the checkpoint was killed after its commit"
    );
    let record = cloud.pointer().expect("the commit applied");
    let watermark = record.journal_watermark.unwrap();
    assert!(watermark >= last.0);
    let (floor, head) = writer.sink_floor_head();
    assert_eq!(floor, 0, "never truncated");
    assert!(
        head >= watermark,
        "the sink still holds what the checkpoint covers"
    );
    let confirmed = files(&writer.profile);
    writer.kill();

    // Over-replay, while the sink still holds everything: another fresh copy
    // of the checkpoint, the whole journal replayed onto it from 0.
    let copy = cloud.disk("copy");
    let reader_only = ObjectPlane::from_config(cloud.config(9).object).unwrap();
    assert_eq!(
        reader_only.hydrate(&copy).unwrap().mode,
        HydrateMode::Restored
    );
    let sink = FileSink::open(&cloud.sink_dir()).unwrap();
    let report = replay(&sink, JournalSeq(0), &Appliers::for_profile(&copy), PAGE)
        .expect("replay from 0 over the covering checkpoint");
    assert!(report.records > 0);
    drop(sink);
    assert_eq!(files(&copy), confirmed);
    assert_eq!(sidecar_text(&copy.join(ROOM)), Some(doc_text(&doc)));

    let (reader, woken) = Process::boot(&cloud, 2, "two");
    assert_eq!(woken.mode, HydrateMode::Restored);
    assert_eq!(files(&reader.profile), confirmed);
    assert_eq!(sidecar_text(&reader.path(ROOM)), Some(doc_text(&doc)));
    assert!(
        wait_until(Duration::from_secs(10), || reader.sink_floor_head().0
            >= watermark),
        "the new process truncates the sink to the checkpoint: {:?}",
        reader.sink_floor_head()
    );
    let next = reader.put("graphs/g1/after.json", b"{}");
    reader.confirm(next);
    reader.kill();
}

/// (e) A second process with a newer epoch takes over while the first still
/// runs (the 08-21 shape), both talking to one authority (the graph's Durable
/// Object in production; here the one sink and the pointer file). The old
/// process can neither commit (the pointer refuses its epoch: `Fenced`,
/// latched) nor append (the sink refuses its epoch: terminal, the write is
/// never confirmed, and every later write, seal, admission and checkpoint
/// says the journal stopped). Nothing it did after the takeover reaches the
/// sink or the pointer; everything it confirmed before survives.
#[test]
fn e2e_e_a_newer_epoch_takes_over_and_the_old_process_can_neither_append_nor_commit() {
    let _serial = serial();
    let cloud = Cloud::new("e");
    let authority = Authority::new(&cloud);
    let (old, _) = Process::start(
        authority.start_cell(&cloud, 1, authority.sink.clone(), journal_config()),
        cloud.disk("one"),
    );
    let doc = Doc::new();
    every_kind(&old, &doc, "e1");

    let (newer, woken) = Process::start(
        authority.start_cell(&cloud, 2, authority.sink.clone(), journal_config()),
        cloud.disk("two"),
    );
    assert_eq!(woken.mode, HydrateMode::Fresh);
    assert_eq!(files(&newer.profile), files(&old.profile));
    let head_at_takeover = authority.sink.head();

    // The old process's checkpoint, before its journal has met the new epoch:
    // captured, uploaded, its manifest stored, and refused at the pointer.
    write(&old.path("graphs/g1/documents/zombie/draft.json"), b"{}");
    let (outcome, attempt) = old.checkpoint().expect("a fence is an answer");
    assert_eq!(attempt, FlushAttemptOutcome::Fenced);
    assert!(!outcome.published);
    assert_eq!(cloud.pointer(), None, "nothing committed");
    let manifests = fs::read_dir(cloud.0.join("objects/m"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(
        manifests, 1,
        "the refusal came at the commit, after the manifest PUT"
    );
    assert!(old.plane.journal_handle().status().failure.is_none());
    // Its write: appended locally, refused by the sink, never confirmed.
    let zombie = old.put(
        "graphs/g1/documents/zombie/document.json",
        b"{\"zombie\":2}",
    );
    match wait(old.plane.durable(zombie), Duration::from_secs(20)) {
        Some(DurableAck::Failed(reason)) => assert!(reason.contains("fenced"), "{reason}"),
        other => panic!("the old process's write must fail terminally, got {other:?}"),
    }
    let failure = old
        .plane
        .journal_handle()
        .status()
        .failure
        .expect("terminal");
    assert!(failure.contains("fenced"), "{failure}");
    assert!(matches!(
        old.plane.journal_handle().admission(),
        Admission::Failed(_)
    ));
    let path = old.path("graphs/g1/documents/zombie/later.json");
    write(&path, b"{}");
    assert!(old
        .plane
        .journal(&[JournalRecord::FilePut {
            path: &path,
            bytes: b"{}",
        }])
        .is_err());
    assert!(old.plane.seal_and_ship().is_err());
    let (_, attempt) = old.checkpoint().expect("still an answer");
    assert_eq!(attempt, FlushAttemptOutcome::Fenced, "latched");
    assert_eq!(
        authority.sink.head(),
        head_at_takeover,
        "nothing reached the sink"
    );

    // The newer process carries on and commits.
    let seq = newer.put("graphs/g1/documents/newer/document.json", b"{\"newer\":1}");
    newer.confirm(seq);
    let (_, attempt) = newer.checkpoint().expect("the newer process checkpoints");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert_eq!(cloud.pointer().unwrap().epoch, 2);
    let confirmed = files(&newer.profile);
    old.kill();
    newer.kill();

    let (third, _) = Process::start(
        authority.start_cell(&cloud, 3, authority.sink.clone(), journal_config()),
        cloud.disk("three"),
    );
    assert_eq!(files(&third.profile), confirmed);
    assert!(!third.path("graphs/g1/documents/zombie").exists());
    assert_eq!(sidecar_text(&third.path(ROOM)), Some(doc_text(&doc)));
    third.kill();
}

fn quads(count: usize) -> impl Iterator<Item = Quad> {
    (0..count).map(|index| {
        Quad::new(
            NamedNode::new_unchecked(format!("http://example.com/s{index}")),
            NamedNode::new_unchecked("http://example.com/p"),
            NamedNode::new_unchecked("http://example.com/o"),
            GraphName::DefaultGraph,
        )
    })
}

/// A bulk load into the real store of `graphs/g1`, then the seam's barrier,
/// as the write path does (`datasheet_import::import_into_store`). The store
/// carries the write tap (`durable_plane::store_tap`), which raises a barrier
/// of its own at the ingest and requests the checkpoint it owes: the callers
/// here hold the plane's one checkpoint request first, so that they decide
/// when (and whether) the covering checkpoint runs.
fn bulk_load(process: &Process, count: usize) -> Arc<oxigraph::store::Store> {
    let graph_dir = process.path("graphs/g1");
    fs::create_dir_all(&graph_dir).unwrap();
    let store = crate::rdf_store_service::open_graph_store(&graph_dir).expect("open the store");
    let mut loader = store.bulk_loader();
    loader.load_quads(quads(count)).expect("bulk load");
    loader.commit().expect("commit the load");
    crate::cell_durability::mark_rdf_store_written(&store);
    process
        .plane
        .ingest_barrier(Some(&graph_dir.join("store.oxigraph")), None)
        .expect("the ingest barrier");
    store
}

fn evict_store(process: &Process, store: Arc<oxigraph::store::Store>) {
    crate::rdf_store_service::evict_graph_store(&process.path("graphs/g1")).expect("evict");
    drop(store);
}

/// (f) The ingest barrier. A bulk load into a real store bypasses RocksDB's
/// write-ahead log, so no record holds it; the barrier follows it. Later
/// writes are held: not shipped, not confirmed, and the strict operation's
/// wait does not resolve. Killed before a covering checkpoint, recovery holds
/// every write confirmed before the load and none after it: replay never
/// crosses the barrier. With the covering checkpoint, the load and the held
/// writes are confirmed together and survive, and what follows ships again.
#[test]
fn e2e_f_the_ingest_barrier_holds_later_writes_until_a_covering_checkpoint() {
    let _serial = serial();
    // Killed before the covering checkpoint.
    {
        let cloud = Cloud::new("f-killed");
        let (writer, _) = Process::boot(&cloud, 1, "one");
        let before = writer.put("graphs/g1/graph.json", b"{\"before\":true}");
        writer.confirm(before);
        assert!(writer.plane.claim_checkpoint_request());
        let store = bulk_load(&writer, 50);
        let barrier = writer
            .plane
            .journal_handle()
            .status()
            .barrier
            .expect("a checkpoint is owed");
        assert!(barrier > before.0);
        let mut strict = writer.plane.journal_handle().covered(JournalSeq(barrier));
        assert!(wait(&mut strict, Duration::from_millis(300)).is_none());
        let later = writer.put("graphs/g1/documents/later/document.json", b"{\"later\":1}");
        assert!(wait(writer.plane.durable(later), Duration::from_millis(500)).is_none());
        assert!(wait_until(Duration::from_secs(10), || writer
            .sink_floor_head()
            .1
            >= barrier));
        assert!(
            writer.sink_floor_head().1 < later.0,
            "held behind the barrier"
        );
        evict_store(&writer, store);
        writer.kill();

        let (reader, woken) = Process::boot(&cloud, 2, "two");
        assert_eq!(woken.mode, HydrateMode::Fresh);
        let recovered = files(&reader.profile);
        assert_eq!(
            recovered.get("graphs/g1/graph.json").map(Vec::as_slice),
            Some(&b"{\"before\":true}"[..])
        );
        assert!(!recovered.contains_key("graphs/g1/documents/later/document.json"));
        assert!(!reader.path("graphs/g1/store.oxigraph").exists());
        reader.kill();
    }
    // With the covering checkpoint.
    {
        let cloud = Cloud::new("f-covered");
        let (writer, _) = Process::boot(&cloud, 1, "one");
        let before = writer.put("graphs/g1/graph.json", b"{\"before\":true}");
        writer.confirm(before);
        assert!(writer.plane.claim_checkpoint_request());
        let store = bulk_load(&writer, 50);
        let barrier = writer.plane.journal_handle().status().barrier.unwrap();
        let mut strict = writer.plane.journal_handle().covered(JournalSeq(barrier));
        let later = writer.put("graphs/g1/documents/later/document.json", b"{\"later\":1}");
        let mut held = writer.plane.durable(later);
        assert!(wait(&mut held, Duration::from_millis(300)).is_none());

        let (outcome, attempt) = writer.checkpoint().expect("the covering checkpoint");
        assert_eq!(attempt, FlushAttemptOutcome::Published);
        assert!(outcome.stores_backed_up >= 1);
        assert!(cloud.pointer().unwrap().journal_watermark.unwrap() >= later.0);
        assert_eq!(
            wait(&mut strict, Duration::from_secs(10)),
            Some(DurableAck::Committed)
        );
        assert_eq!(
            wait(&mut held, Duration::from_secs(10)),
            Some(DurableAck::Committed)
        );
        assert_eq!(writer.plane.journal_handle().status().barrier, None);
        let after = writer.put("graphs/g1/documents/after/document.json", b"{\"after\":1}");
        writer.confirm(after);
        let confirmed = files(&writer.profile);
        evict_store(&writer, store);
        writer.kill();

        let (reader, woken) = Process::boot(&cloud, 2, "two");
        assert_eq!(woken.mode, HydrateMode::Restored);
        assert_eq!(files(&reader.profile), confirmed);
        let restored =
            oxigraph::store::Store::open_read_only(reader.path("graphs/g1/store.oxigraph"))
                .expect("open the hydrated store");
        assert_eq!(restored.len().expect("quad count"), 50);
        drop(restored);
        reader.kill();
    }
}

/// (g) October's lost edit (the pilot's `renew_outage`), end to end. With the
/// journal's authority unreachable, a document write is never reported
/// durable: its wait does not resolve, the journal says it lags and refuses
/// new writes, the sink holds nothing of it. Killed during the outage, a fresh
/// disk holds every write confirmed before it and not the unconfirmed one.
/// When the outage ends before the kill, the waiting write becomes durable
/// then, and survives.
#[test]
fn e2e_g_the_pilot_lost_edit_no_write_is_reported_durable_while_the_sink_is_unreachable() {
    let _serial = serial();
    let cloud = Cloud::new("g");
    let authority = Authority::new(&cloud);
    let lagging = JournalConfig {
        lag_bound: Duration::from_millis(300),
        ..journal_config()
    };
    let hop = FaultySink::new(authority.sink.clone());
    let (first, _) = Process::start(
        authority.start_cell(&cloud, 1, hop.clone(), lagging.clone()),
        cloud.disk("one"),
    );
    let doc = Doc::new();
    every_kind(&first, &doc, "g1");
    let mut confirmed = files(&first.profile);

    hop.set_unreachable(true);
    let lost = first.put(
        "graphs/g1/documents/lost/document.json",
        b"{\"edit\":\"lost?\"}",
    );
    assert!(wait(first.plane.durable(lost), Duration::from_millis(1500)).is_none());
    assert!(first.plane.journal_handle().status().lagging);
    assert!(matches!(
        first.plane.journal_handle().admission(),
        Admission::Lagging { .. }
    ));
    assert!(authority.sink.head() < lost);
    assert!(hop.attempts() > 1, "the shipper kept trying");
    first.kill();

    let hop = FaultySink::new(authority.sink.clone());
    let (second, _) = Process::start(
        authority.start_cell(&cloud, 2, hop.clone(), lagging.clone()),
        cloud.disk("two"),
    );
    let recovered = files(&second.profile);
    assert!(!recovered.contains_key("graphs/g1/documents/lost/document.json"));
    for (path, bytes) in &confirmed {
        assert_eq!(recovered.get(path), Some(bytes), "{path} was confirmed");
    }
    assert_eq!(recovered, confirmed);
    assert_eq!(sidecar_text(&second.path(ROOM)), Some(doc_text(&doc)));

    hop.set_unreachable(true);
    let waited = second.put("graphs/g1/documents/waited/document.json", b"{\"edit\":1}");
    let mut wait_for = second.plane.durable(waited);
    assert!(wait(&mut wait_for, Duration::from_millis(800)).is_none());
    hop.set_unreachable(false);
    assert_eq!(
        wait(&mut wait_for, Duration::from_secs(20)),
        Some(DurableAck::Committed)
    );
    confirmed = files(&second.profile);
    second.kill();

    let (third, _) = Process::start(
        authority.start_cell(&cloud, 3, authority.sink.clone(), journal_config()),
        cloud.disk("three"),
    );
    assert_eq!(files(&third.profile), confirmed);
    third.kill();
}

// ------------------------------------------------------- finding 3: the order

/// Typing applied in memory (a deferred websocket frame: journaled when it is
/// applied, its sidecar not yet written), then a checkpoint, a kill and a
/// fresh disk: the typing is there, because the checkpoint flushed the room
/// after the journal seal and before the capture. First the witness: the same
/// with a plane whose rooms are not flushed loses the typing, because the
/// checkpoint claims the frame's record and the journal is truncated past it.
/// That is the hazard the order closes, and what this test shows if the flush
/// is ever taken out of the checkpoint path.
#[test]
fn order_typing_held_in_memory_survives_a_checkpoint_and_a_kill() {
    let _serial = serial();
    for flush_rooms in [false, true] {
        let cloud = Cloud::new(&format!("order-{flush_rooms}"));
        let (writer, _) = Process::boot(&cloud, 1, "one");
        let graph = writer.put("graphs/g1/graph.json", b"{\"graph\":\"g1\"}");
        writer.confirm(graph);
        let registry = Arc::new(crate::crdt_engine::rooms::RoomRegistry::default());
        if flush_rooms {
            writer.plane.register_rooms(registry.clone());
        }
        let state_path = writer.path(ROOM);
        let room = crate::app_runtime::async_runtime::block_on(
            registry.get_or_create("doc:g1:d1", state_path.clone()),
        )
        .expect("open the room");
        let doc = Doc::new();
        let frame = paragraph(&doc, "typed, still in memory");
        assert!(crate::app_runtime::async_runtime::block_on(
            room.apply_frame_in_memory_for_test(&frame)
        )
        .expect("apply the frame"));
        assert!(room.state_is_dirty_for_test());
        assert!(!state_path.exists(), "the sidecar is not written yet");
        // What the room's journal hook will do (the write-path lane wires it):
        // the frame's record, after its in-memory effect.
        let seq = writer.record(&[JournalRecord::Ydoc {
            room: &state_path,
            update: &frame,
        }]);
        writer.confirm(seq);

        let (_, attempt) = writer.checkpoint().expect("checkpoint");
        assert_eq!(attempt, FlushAttemptOutcome::Published);
        let watermark = cloud.pointer().unwrap().journal_watermark.unwrap();
        assert!(
            watermark >= seq.0,
            "the checkpoint claims the frame's record"
        );
        assert!(
            wait_until(Duration::from_secs(10), || writer.sink_floor_head().0
                >= watermark),
            "the journal no longer holds the frame"
        );
        assert_eq!(
            state_path.exists(),
            flush_rooms,
            "the checkpoint flushed the room exactly when it knows the rooms"
        );
        drop(room);
        drop(registry);
        writer.kill();

        let (reader, woken) = Process::boot(&cloud, 2, "two");
        assert_eq!(woken.mode, HydrateMode::Restored);
        let recovered = sidecar_text(&reader.path(ROOM));
        if flush_rooms {
            assert_eq!(recovered, Some(doc_text(&doc)), "the typing survived");
        } else {
            assert_eq!(
                recovered, None,
                "witness: without the room flush the checkpoint loses the typing"
            );
        }
        reader.kill();
    }
}

// --------------------------------------------------------- the disk is a cache

fn displaced(disk_parent: &Path) -> Vec<PathBuf> {
    fs::read_dir(disk_parent)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("profile.displaced-"))
        })
        .collect()
}

/// A journaled plane never replays onto a profile an earlier process left:
/// that disk may hold effects the journal never received, and replaying older
/// records over them would mix the two. A same-disk restart over a checkpoint
/// moves the old profile aside (never deletes it) and rebuilds; so does one
/// with no checkpoint but a non-empty journal. A profile with neither a
/// checkpoint nor a journal behind it (the first boot of an imported profile)
/// is kept, and a barrier holds every later write until the first checkpoint
/// holds the profile.
#[test]
fn cache_disk_a_journaled_plane_never_replays_onto_an_old_disk() {
    let _serial = serial();
    // A same-disk restart over a checkpoint.
    {
        let cloud = Cloud::new("cache-restart");
        let (writer, _) = Process::boot(&cloud, 1, "one");
        let doc = Doc::new();
        every_kind(&writer, &doc, "r1");
        writer.checkpoint().expect("checkpoint");
        every_kind(&writer, &doc, "r2");
        let confirmed = files(&writer.profile);
        write(&writer.path("graphs/g1/never-journaled.json"), b"{}");
        let disk = writer.profile.clone();
        writer.kill();

        let (again, woken) = Process::boot(&cloud, 2, "one");
        assert_eq!(again.profile, disk);
        assert_eq!(woken.mode, HydrateMode::Restored, "not kept warm");
        assert_eq!(files(&again.profile), confirmed);
        let aside = displaced(disk.parent().unwrap());
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert!(aside[0].join("graphs/g1/never-journaled.json").is_file());
        again.kill();
    }
    // No checkpoint, a journal: the old disk is moved aside too.
    {
        let cloud = Cloud::new("cache-journal-only");
        let (writer, _) = Process::boot(&cloud, 1, "one");
        let seq = writer.put("graphs/g1/graph.json", b"{\"journaled\":true}");
        writer.confirm(seq);
        let confirmed = files(&writer.profile);
        write(&writer.path("graphs/g1/never-journaled.json"), b"{}");
        let disk = writer.profile.clone();
        writer.kill();

        let (again, woken) = Process::boot(&cloud, 2, "one");
        assert_eq!(woken.mode, HydrateMode::Fresh);
        assert_eq!(files(&again.profile), confirmed);
        assert_eq!(displaced(disk.parent().unwrap()).len(), 1);
        again.kill();
    }
    // Neither: an imported profile is kept and owed a checkpoint at once.
    {
        let cloud = Cloud::new("cache-imported");
        let seed = cloud.disk("seed");
        write(&seed.join("graphs/g1/graph.json"), b"{\"imported\":true}");
        write(
            &seed.join("graphs/g1/documents/i1/document.json"),
            b"{\"title\":\"imported\"}",
        );
        let (writer, booted) = Process::boot(&cloud, 1, "seed");
        assert_eq!(booted.mode, HydrateMode::WarmProfile);
        assert!(writer.plane.journal_handle().status().barrier.is_some());
        let edit = writer.put(
            "graphs/g1/documents/i1/document.json",
            b"{\"title\":\"edited\"}",
        );
        let mut held = writer.plane.durable(edit);
        assert!(wait(&mut held, Duration::from_millis(300)).is_none());
        let (_, attempt) = writer.checkpoint().expect("the first checkpoint");
        assert_eq!(attempt, FlushAttemptOutcome::Published);
        assert_eq!(
            wait(&mut held, Duration::from_secs(10)),
            Some(DurableAck::Committed)
        );
        let confirmed = files(&writer.profile);
        writer.kill();

        let (reader, woken) = Process::boot(&cloud, 2, "fresh");
        assert_eq!(woken.mode, HydrateMode::Restored);
        assert_eq!(files(&reader.profile), confirmed);
        reader.kill();
    }
}

// ------------------------------------------------------------------ wiring

fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    move |name: &str| map.get(name).cloned()
}

/// One configuration from the documented variables gives both halves the
/// same fence; the pointer and the sink must share an authority; tokens never
/// print; opening a local plane admits its epoch in the sink and the pointer,
/// holds the journal against a second live process, and refuses an epoch
/// older than one admitted; a journaled plane refuses to checkpoint until its
/// rooms are registered; and `GARDEN_STORAGE=object` selects the joined plane.
#[test]
fn wiring_one_configuration_one_fence_one_authority() {
    let _serial = serial();
    let local = [
        (OBJECT_STORE_ENV, "/srv/objects"),
        (POINTER_ENV, "/srv/pointer.json"),
        ("GARDEN_CELL_GRAPH_ID", "g1"),
    ];
    let error = JoinedConfig::from_lookup(lookup(&local)).unwrap_err();
    assert!(error.contains(JOURNAL_SINK_ENV), "{error}");
    let mut with_sink = local.to_vec();
    with_sink.push((JOURNAL_SINK_ENV, "/srv/journal"));
    let config = JoinedConfig::from_lookup(lookup(&with_sink)).unwrap();
    assert_eq!(config.sink, Endpoint::Local(PathBuf::from("/srv/journal")));
    assert_eq!(
        config.fence(),
        Fence::new(config.object.epoch, config.object.holder.clone())
    );

    let remote = [
        (
            OBJECT_STORE_ENV,
            "https://objects.example/o/owner/g/g1/gen-1",
        ),
        (POINTER_ENV, "https://graphs.example/g1/pointer"),
        (JOURNAL_SINK_ENV, "https://graphs.example/g1/journal"),
        ("GARDEN_CELL_GRAPH_ID", "g1"),
        (EPOCH_ENV, "12"),
        (HOLDER_ENV, "container-a"),
        (OBJECT_TOKEN_ENV, "secret-capability"),
    ];
    let config = JoinedConfig::from_lookup(lookup(&remote)).unwrap();
    assert_eq!(config.fence(), Fence::new(12, "container-a"));
    assert_eq!(
        (config.object.epoch, config.object.holder.as_str()),
        (12, "container-a")
    );
    assert_eq!(config.sink_token.as_deref(), Some("secret-capability"));
    assert!(!format!("{config:?}").contains("secret-capability"));
    let mut own_token = remote.to_vec();
    own_token.push((JOURNAL_TOKEN_ENV, "journal-capability"));
    assert_eq!(
        JoinedConfig::from_lookup(lookup(&own_token))
            .unwrap()
            .sink_token
            .as_deref(),
        Some("journal-capability")
    );
    for (pointer, sink) in [
        ("/srv/pointer.json", "https://graphs.example/g1/journal"),
        ("https://graphs.example/g1/pointer", "/srv/journal"),
    ] {
        let mut mixed: Vec<(&str, &str)> = remote
            .iter()
            .copied()
            .filter(|(name, _)| *name != POINTER_ENV && *name != JOURNAL_SINK_ENV)
            .collect();
        mixed.push((POINTER_ENV, pointer));
        mixed.push((JOURNAL_SINK_ENV, sink));
        let error = JoinedConfig::from_lookup(lookup(&mixed)).unwrap_err();
        assert!(
            error.contains(POINTER_ENV) && error.contains(JOURNAL_SINK_ENV),
            "{error}"
        );
    }

    let cloud = Cloud::new("wiring");
    let plane = JoinedPlane::open_with(cloud.config(5), journal_config()).unwrap();
    assert_eq!(plane.config(), &cloud.config(5));
    assert_eq!(plane.journal_handle().fence(), &cloud.config(5).fence());
    assert_eq!(
        plane.journal_handle().fence(),
        &Fence::new(
            plane.object().config().epoch,
            plane.object().config().holder.clone()
        )
    );
    let pointer: serde_json::Value =
        serde_json::from_slice(&fs::read(cloud.pointer_path()).unwrap()).unwrap();
    assert_eq!(pointer["epoch"], 5);
    assert_eq!(pointer["holder"], "holder-5");
    let error = JoinedPlane::open_with(cloud.config(6), journal_config()).unwrap_err();
    assert!(error.contains("another live process"), "{error}");

    let profile = cloud.disk("one");
    PlaneSelection::Object(plane.clone())
        .hydrate_and_replay(&profile)
        .unwrap();
    write(&profile.join("graphs/g1/graph.json"), b"{}");
    let error = crate::cell_durability::checkpoint_forced_through(
        &plane,
        &profile,
        FlushTrigger::ManualForced,
    )
    .unwrap_err();
    assert!(error.contains("no rooms registered"), "{error}");
    assert!(cloud.pointer().is_none());
    plane.journal_handle().shutdown();
    drop(plane);

    let newer = JoinedPlane::open_with(cloud.config(7), journal_config()).unwrap();
    newer.journal_handle().shutdown();
    drop(newer);
    let error = JoinedPlane::open_with(cloud.config(6), journal_config()).unwrap_err();
    assert!(error.contains("newer than this cell's"), "{error}");
    assert_eq!(FileSink::open(&cloud.sink_dir()).unwrap().epoch(), 7);

    let objects = cloud.0.join("objects").to_string_lossy().into_owned();
    let pointer_path = cloud.pointer_path().to_string_lossy().into_owned();
    let sink = cloud.sink_dir().to_string_lossy().into_owned();
    let environment = lookup(&[
        (OBJECT_STORE_ENV, objects.as_str()),
        (POINTER_ENV, pointer_path.as_str()),
        (JOURNAL_SINK_ENV, sink.as_str()),
        ("GARDEN_CELL_GRAPH_ID", "g1"),
        (EPOCH_ENV, "8"),
        (HOLDER_ENV, "holder-8"),
    ]);
    let selection = select_plane_with(Some("object"), None, environment).unwrap();
    assert_eq!(selection.kind(), PlaneKind::Object);
    assert_eq!(selection, selection.clone());
    match &selection {
        PlaneSelection::Object(plane) => {
            assert_eq!(plane.journal_handle().fence(), &Fence::new(8, "holder-8"));
            plane.journal_handle().shutdown();
        }
        other => panic!("GARDEN_STORAGE=object selected {other:?}"),
    }
}

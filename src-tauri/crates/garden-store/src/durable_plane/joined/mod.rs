//! The joined plane: the object plane's checkpoints and the write journal,
//! wired from one configuration (cloud-4 `design/storage.md` sections 3, 4 and
//! 5 rows 3 and 4; `docs/durable-plane.md`, "The joined plane").
//!
//! `GARDEN_STORAGE=object` selects it. One [`JoinedConfig`] names the epoch
//! and holder, the object store, the checkpoint pointer and the journal sink;
//! [`JoinedPlane::open`] builds both halves from it, so the fence every journal
//! append and truncation carries and the epoch and holder every checkpoint
//! commit carries are the same pair by construction ([`JoinedConfig::fence`]).
//!
//! The checkpoint order, the room flush and the hydrate policy are
//! `journal::plane::JournaledPlane`'s; this module only decides what to build.
//!
//! # The authority
//!
//! In production the graph's Durable Object is the authority: it mints the
//! epoch and holder when it starts a cell, and both the pointer and the
//! journal live in it, checked against the same row. With a local pointer
//! file and a local sink directory (a self-hosted cell, the tests), nobody
//! else admits the epoch, so opening the plane does what the Durable Object
//! would: it admits this process's epoch and holder in the sink ([`FileSink::claim`])
//! and in the pointer ([`FilePointer::claim`]), which fences every older
//! process at its next append or commit. A newer epoch already admitted
//! refuses the open. The two must have the same authority: a local pointer
//! with a remote sink (or the reverse) is refused.
//!
//! A local sink is one file that one process appends to ([`FileSink`] keeps
//! its head in memory), so the open also takes an exclusive lock on the sink
//! directory for the plane's life: a second live process on the same journal
//! is refused at open, and the lock is released when the first one dies.
//! Fencing a successor while the old cell still runs is the Durable Object's
//! (one authority both talk to), not a file's.

// The tests, and the next lanes (the write-path hooks, object boot and stop
// in gardend), are the only callers of the accessors and of `assemble` in a
// cell build today.
#![cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use fs4::fs_std::FileExt;

use super::hooks;
use super::object::pointer::{CheckpointPointer, FilePointer};
use super::object::{
    Endpoint, ObjectPlane, ObjectPlaneConfig, OBJECT_TOKEN_ENV, POINTER_ENV, POINTER_TOKEN_ENV,
};
use super::{
    CheckpointBase, CheckpointOutcome, CheckpointStart, ColdFetch, DirtyRooms, DurablePlane,
    DurableWait, JournalRecord, JournalSeq, PlaneKind,
};
use crate::cell_durability::{Capture, HydrateOutcome};
use crate::cell_durability_trace::FlushTrace;
use crate::journal::file_sink::FileSink;
use crate::journal::http_sink::{HttpSink, HttpSinkConfig};
use crate::journal::plane::JournaledPlane;
use crate::journal::sink::{Fence, JournalSink};
use crate::journal::{Journal, JournalConfig};

/// Where the journal's batches go: an absolute directory (or `file://` URL)
/// for a file sink, or the graph's journal `https://` URL (the Durable
/// Object's `/journal` route).
pub const JOURNAL_SINK_ENV: &str = "GARDEN_JOURNAL_SINK";
/// The bearer capability for the journal route (default:
/// `GARDEN_CHECKPOINT_TOKEN`, then `GARDEN_OBJECT_TOKEN`).
pub const JOURNAL_TOKEN_ENV: &str = "GARDEN_JOURNAL_TOKEN";

/// Everything the joined plane is configured with. The object half carries
/// the epoch and holder; the journal half takes its fence from the same
/// fields.
#[derive(Clone, PartialEq, Eq)]
pub struct JoinedConfig {
    pub object: ObjectPlaneConfig,
    pub sink: Endpoint,
    pub sink_token: Option<String>,
}

impl std::fmt::Debug for JoinedConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JoinedConfig")
            .field("object", &self.object)
            .field("sink", &self.sink)
            .field(
                "sink_token",
                &self.sink_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl JoinedConfig {
    /// The configuration `lookup` (an environment) describes: the object
    /// plane's variables (`docs/object-plane.md`), plus the journal sink.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let object = ObjectPlaneConfig::from_lookup(&lookup)?;
        let get = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let sink = get(JOURNAL_SINK_ENV).ok_or_else(|| {
            format!(
                "{JOURNAL_SINK_ENV} is not set (a directory or an https:// URL for the write \
                 journal: a confirmed write is stored there before it is confirmed)"
            )
        })?;
        let sink = Endpoint::parse(JOURNAL_SINK_ENV, &sink)?;
        match (&object.pointer, &sink) {
            (Endpoint::Local(_), Endpoint::Local(_)) | (Endpoint::Http(_), Endpoint::Http(_)) => {}
            _ => {
                return Err(format!(
                    "{POINTER_ENV} and {JOURNAL_SINK_ENV} must have the same authority (both \
                     local paths, or both the graph's Durable Object over https): one fence \
                     guards both"
                ))
            }
        }
        let sink_token = get(JOURNAL_TOKEN_ENV)
            .or_else(|| get(POINTER_TOKEN_ENV))
            .or_else(|| get(OBJECT_TOKEN_ENV));
        Ok(Self {
            object,
            sink,
            sink_token,
        })
    }

    /// The fence both halves carry: the journal's appends and truncations,
    /// and the object plane's commits.
    pub fn fence(&self) -> Fence {
        Fence::new(self.object.epoch, self.object.holder.clone())
    }
}

/// The authority's act for a local pointer and a local sink: admit this
/// process's epoch in both, which fences every older process.
fn claim_local(config: &JoinedConfig, sink: &FileSink, pointer: &Path) -> Result<(), String> {
    let fence = config.fence();
    let admitted = sink.epoch();
    if admitted > fence.epoch {
        return Err(format!(
            "the journal at {} already admits epoch {admitted}, newer than this cell's {}: \
             another process holds the graph",
            sink.path().display(),
            fence.epoch
        ));
    }
    if admitted < fence.epoch {
        sink.claim(fence.epoch, &fence.holder)
            .map_err(|error| format!("admit epoch {} in the journal: {error}", fence.epoch))?;
    } else if let Some(holder) = sink.holder().filter(|holder| *holder != fence.holder) {
        return Err(format!(
            "the journal at {} admits epoch {} for holder {holder}, not this cell's {}",
            sink.path().display(),
            fence.epoch,
            fence.holder
        ));
    }
    FilePointer::new(pointer)
        .claim(fence.epoch, &fence.holder)
        .map_err(|error| format!("admit epoch {} in the pointer: {error}", fence.epoch))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The lock file a local journal directory is held by.
const JOURNAL_LOCK_FILE: &str = ".journal.lock";

/// Hold the local journal at `dir` for this process, or refuse: another live
/// process appends to it.
fn lock_local_journal(dir: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    let path = dir.join(JOURNAL_LOCK_FILE);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("open {}: {error}", path.display()))?;
    match file.try_lock_exclusive() {
        Ok(true) => Ok(file),
        Ok(false) => Err(format!(
            "the journal at {} is held by another live process: a local journal serves one \
             process at a time",
            dir.display()
        )),
        Err(error) => Err(format!("lock {}: {error}", path.display())),
    }
}

struct Joined {
    config: JoinedConfig,
    plane: JournaledPlane<ObjectPlane>,
    /// The lock on a local journal directory, held for the plane's life.
    _journal_lock: Option<fs::File>,
    /// The write hooks' routing to this plane, once it has hydrated its profile
    /// (`hooks::activate`). Dropped with the plane.
    hooks: Mutex<Option<hooks::Activation>>,
    /// How long a reply waits for its write's journal records to commit before it
    /// answers with an error; and the same for a write behind an ingest barrier, which
    /// waits for a checkpoint.
    reply_timeout: Mutex<Duration>,
    strict_timeout: Mutex<Duration>,
    /// A checkpoint requested by a barrier is running (`hooks::request_checkpoint`).
    checkpoint_requested: AtomicBool,
    /// The stop sequence has begun: no new write is admitted (`hooks::admit_write`).
    stopping: AtomicBool,
    /// What the checkpoints of this process did, for `/health` and the periodic trigger.
    checkpoints: Mutex<super::checkpoint::CheckpointLedger>,
}

/// The cloud-4 durable plane: object checkpoints joined with the write
/// journal. Clones share one plane (one journal, one shipper).
#[derive(Clone)]
pub struct JoinedPlane {
    inner: Arc<Joined>,
}

/// A handle that does not keep the plane alive (the hooks' registry holds these).
#[derive(Clone)]
pub struct WeakJoinedPlane(Weak<Joined>);

impl WeakJoinedPlane {
    pub fn upgrade(&self) -> Option<JoinedPlane> {
        self.0.upgrade().map(|inner| JoinedPlane { inner })
    }
}

impl std::fmt::Debug for JoinedPlane {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JoinedPlane")
            .field("config", &self.inner.config)
            .finish()
    }
}

impl PartialEq for JoinedPlane {
    fn eq(&self, other: &Self) -> bool {
        self.inner.config == other.inner.config
    }
}

impl Eq for JoinedPlane {}

impl JoinedPlane {
    /// Open the plane `config` describes, with the design's journal cadence.
    /// Opens (or creates) a local sink and, for a local pointer and sink,
    /// admits this process's epoch in both (see the module documentation).
    pub fn open(config: JoinedConfig) -> Result<Self, String> {
        Self::open_with(config, JournalConfig::default())
    }

    /// [`JoinedPlane::open`] with a chosen journal cadence.
    pub fn open_with(config: JoinedConfig, journal_config: JournalConfig) -> Result<Self, String> {
        let (sink, lock): (Arc<dyn JournalSink>, Option<fs::File>) =
            match (&config.sink, &config.object.pointer) {
                (Endpoint::Local(dir), Endpoint::Local(pointer)) => {
                    let lock = lock_local_journal(dir)?;
                    // Truncations never pass the committed checkpoint's watermark, which the
                    // pointer beside this sink holds (the Durable Object's rule).
                    let pointer_path = pointer.clone();
                    let sink = FileSink::open(dir)
                        .map_err(|error| format!("open the journal at {}: {error}", dir.display()))?
                        .with_checkpoint_watermark(Box::new(move || {
                            FilePointer::new(&pointer_path)
                                .read()
                                .map(|record| record.and_then(|record| record.journal_watermark))
                                .map_err(|error| error.to_string())
                        }));
                    claim_local(&config, &sink, pointer)?;
                    (Arc::new(sink), Some(lock))
                }
                (Endpoint::Http(url), Endpoint::Http(_)) => (
                    Arc::new(HttpSink::new(HttpSinkConfig {
                        capability: config.sink_token.clone(),
                        ..HttpSinkConfig::new(url.clone())
                    })),
                    None,
                ),
                _ => {
                    return Err(format!(
                        "{POINTER_ENV} and {JOURNAL_SINK_ENV} must have the same authority"
                    ))
                }
            };
        Self::build(config, sink, journal_config, lock)
    }

    /// The plane over a given sink, with no authority act: for a host whose
    /// authority already admitted the fence, and for tests that put a
    /// fault-injecting hop in front of a real sink.
    pub fn assemble(
        config: JoinedConfig,
        sink: Arc<dyn JournalSink>,
        journal_config: JournalConfig,
    ) -> Result<Self, String> {
        Self::build(config, sink, journal_config, None)
    }

    /// [`JoinedPlane::assemble`] over a given object transport (the tests put a hop in front of
    /// a real directory store); the pointer is the configured one, which must be a local file.
    #[cfg(any(test, feature = "test-support"))]
    pub fn assemble_with_store(
        config: JoinedConfig,
        sink: Arc<dyn JournalSink>,
        journal_config: JournalConfig,
        store: Box<dyn super::object::store::ObjectStore>,
    ) -> Result<Self, String> {
        let Endpoint::Local(pointer) = &config.object.pointer else {
            return Err("assemble_with_store needs a local pointer".to_string());
        };
        let object = ObjectPlane::with_parts(
            config.object.clone(),
            store,
            Box::new(FilePointer::new(pointer.clone())),
        );
        Self::build_with(config, object, sink, journal_config, None)
    }

    fn build(
        config: JoinedConfig,
        sink: Arc<dyn JournalSink>,
        journal_config: JournalConfig,
        journal_lock: Option<fs::File>,
    ) -> Result<Self, String> {
        let object = ObjectPlane::from_config(config.object.clone())?;
        Self::build_with(config, object, sink, journal_config, journal_lock)
    }

    fn build_with(
        config: JoinedConfig,
        object: ObjectPlane,
        sink: Arc<dyn JournalSink>,
        journal_config: JournalConfig,
        journal_lock: Option<fs::File>,
    ) -> Result<Self, String> {
        let journal = Journal::start(sink.clone(), config.fence(), journal_config)
            .map_err(|error| format!("start the journal: {error}"))?;
        let plane = JournaledPlane::unbound(object, journal, sink);
        // From now on every RDF store this process opens carries the write tap, whose batches
        // reach this plane once it has hydrated (`durable_plane::store_tap`).
        super::store_tap::want_taps();
        let reply_timeout = hooks::default_reply_timeout();
        Ok(Self {
            inner: Arc::new(Joined {
                config,
                plane,
                _journal_lock: journal_lock,
                hooks: Mutex::new(None),
                reply_timeout: Mutex::new(reply_timeout),
                strict_timeout: Mutex::new(reply_timeout.max(Duration::from_secs(120))),
                checkpoint_requested: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                checkpoints: Mutex::new(super::checkpoint::CheckpointLedger::default()),
            }),
        })
    }

    /// The stop sequence has begun: from now on a write is refused at admission with an
    /// explicit error ("the cell is stopping"), before any effect; what was admitted finishes.
    pub fn begin_stopping(&self) {
        self.inner.stopping.store(true, Ordering::Release);
    }

    pub fn is_stopping(&self) -> bool {
        self.inner.stopping.load(Ordering::Acquire)
    }

    /// What the checkpoints of this process did.
    pub fn checkpoint_ledger(&self) -> MutexGuard<'_, super::checkpoint::CheckpointLedger> {
        lock(&self.inner.checkpoints)
    }

    /// The documents the boot's replay changed (graph id, document id).
    pub fn replayed_documents(&self) -> Vec<(String, String)> {
        self.inner.plane.replayed_documents()
    }

    /// One checkpoint of the hydrated profile now, forced (an import does not defer it),
    /// recorded in the ledger `/health` reads: in progress while it runs, then its outcome or
    /// its error. Serialized with every other checkpoint of the process (the flush funnel).
    /// A checkpoint the pointer refused on the epoch fences the journal too, so the process
    /// exits with its fence code whichever half learnt it first.
    pub fn run_checkpoint(
        &self,
        reason: super::checkpoint::CheckpointReason,
        trigger: crate::cell_durability_trace::FlushTrigger,
    ) -> Result<
        (
            crate::cell_durability::FlushOutcome,
            crate::cell_durability::FlushAttemptOutcome,
        ),
        String,
    > {
        let profile = self
            .profile_dir()
            .ok_or_else(|| "checkpoint: this plane has not hydrated a profile yet".to_string())?;
        self.checkpoint_ledger().started(reason);
        let result = crate::cell_durability::checkpoint_forced_through(self, &profile, trigger);
        let pointer = self.object().committed_pointer();
        self.checkpoint_ledger()
            .finished(reason, &result, pointer.as_ref());
        if let Ok((_, crate::cell_durability::FlushAttemptOutcome::Fenced)) = &result {
            if self.journal_handle().status().failure.is_none() {
                self.journal_handle().fenced_elsewhere(
                    "the checkpoint pointer refused this cell's epoch: a successor holds the graph"
                        .to_string(),
                );
            }
        }
        result
    }

    /// Route every write hook under `profile_dir` to this plane, for as long as the
    /// plane lives (`PlaneSelection::hydrate_and_replay` does this after replay).
    pub fn activate_hooks(&self, profile_dir: &Path) {
        let activation = hooks::activate(profile_dir, self);
        *lock(&self.inner.hooks) = Some(activation);
    }

    /// Stop routing the write hooks here (a test that hands its profile to another plane).
    pub fn deactivate_hooks(&self) {
        lock(&self.inner.hooks).take();
    }

    pub fn downgrade(&self) -> WeakJoinedPlane {
        WeakJoinedPlane(Arc::downgrade(&self.inner))
    }

    /// Whether this boot found nothing of the graph (no checkpoint, an empty journal).
    pub fn boot_was_pristine(&self) -> bool {
        self.inner.plane.boot_was_pristine()
    }

    /// The profile this plane hydrated, once it has.
    pub fn profile_dir(&self) -> Option<std::path::PathBuf> {
        self.inner.plane.profile_dir()
    }

    pub fn reply_timeout(&self) -> Duration {
        *lock(&self.inner.reply_timeout)
    }

    pub fn strict_timeout(&self) -> Duration {
        *lock(&self.inner.strict_timeout)
    }

    /// Set the reply bound (and the strict bound, a write behind an ingest barrier).
    pub fn set_reply_timeouts(&self, reply: Duration, strict: Duration) {
        *lock(&self.inner.reply_timeout) = reply;
        *lock(&self.inner.strict_timeout) = strict;
    }

    /// Claim the one checkpoint a barrier may request at a time.
    pub fn claim_checkpoint_request(&self) -> bool {
        !self.inner.checkpoint_requested.swap(true, Ordering::AcqRel)
    }

    pub fn release_checkpoint_request(&self) {
        self.inner
            .checkpoint_requested
            .store(false, Ordering::Release);
    }

    pub fn config(&self) -> &JoinedConfig {
        &self.inner.config
    }

    /// The rooms every checkpoint flushes between the journal seal and the
    /// capture. The plane refuses to checkpoint until they are registered.
    pub fn register_rooms(&self, rooms: Arc<dyn DirtyRooms>) {
        self.inner.plane.register_rooms(rooms);
    }

    /// What replay hands each document record it wrote to (the engine's
    /// `journal::derive::finish_document_record`). Set before boot; see
    /// `PlaneSelection::with_document_finisher`.
    pub fn set_document_finisher(&self, finisher: crate::journal::replay::DocumentFinisher) {
        self.inner.plane.set_document_finisher(finisher);
    }

    /// One event of the write tap of the store whose directory is `store` (from
    /// `hooks::store_tap_event`, under the store's tap lock): see
    /// `JournaledPlane::store_tap_event`. A barrier owes a checkpoint, requested here.
    pub fn store_tap_event(
        &self,
        store: &Path,
        event: oxigraph::store::WriteTapEvent<'_>,
    ) -> Result<(), String> {
        let outcome = self.inner.plane.store_tap_event(store, event)?;
        if outcome == crate::journal::plane::StoreTapOutcome::Barrier {
            hooks::request_checkpoint(self);
        }
        Ok(())
    }

    /// The largest RDF store batch the journal carries as a record; a larger one stands in a
    /// barrier (default `GARDEN_JOURNAL_STORE_BATCH_LIMIT`, 32 MiB).
    pub fn set_store_batch_limit(&self, limit: usize) {
        self.inner.plane.set_store_batch_limit(limit);
    }

    /// The journal itself (status, admission, waits). Not `journal`: that is
    /// the seam's `DurablePlane::journal(records)`.
    pub fn journal_handle(&self) -> &Arc<Journal> {
        self.inner.plane.journal_handle()
    }

    pub fn object(&self) -> &ObjectPlane {
        self.inner.plane.inner()
    }

    pub fn sink(&self) -> &Arc<dyn JournalSink> {
        self.inner.plane.sink()
    }
}

impl DurablePlane for JoinedPlane {
    fn kind(&self) -> PlaneKind {
        self.inner.plane.kind()
    }

    fn hydrate(&self, profile_dir: &Path) -> Result<HydrateOutcome, String> {
        self.inner.plane.hydrate(profile_dir)
    }

    fn replay(&self, profile_dir: &Path) -> Result<(), String> {
        self.inner.plane.replay(profile_dir)
    }

    fn begin_checkpoint(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
    ) -> Result<CheckpointStart, String> {
        self.inner.plane.begin_checkpoint(profile_dir, trace)
    }

    fn abandon_checkpoint(&self, base: CheckpointBase) -> Result<(), String> {
        self.inner.plane.abandon_checkpoint(base)
    }

    fn checkpoint(
        &self,
        base: CheckpointBase,
        capture: Capture,
        trace: &FlushTrace,
    ) -> Result<CheckpointOutcome, String> {
        self.inner.plane.checkpoint(base, capture, trace)
    }

    fn journal(&self, records: &[JournalRecord<'_>]) -> Result<Option<JournalSeq>, String> {
        self.inner.plane.journal(records)
    }

    fn durable(&self, seq: JournalSeq) -> DurableWait {
        self.inner.plane.durable(seq)
    }

    fn seal_and_ship(&self) -> Result<(), String> {
        self.inner.plane.seal_and_ship()
    }

    fn ingest_barrier(
        &self,
        store: Option<&Path>,
        ingest_epoch: Option<u64>,
    ) -> Result<Option<JournalSeq>, String> {
        self.inner.plane.ingest_barrier(store, ingest_epoch)
    }

    fn fetch_cold(&self, path: &Path) -> Result<ColdFetch, String> {
        self.inner.plane.fetch_cold(path)
    }

    fn cold_delete(&self, path: &Path) -> Result<(), String> {
        self.inner.plane.cold_delete(path)
    }

    fn materialize(&self, prefix: &Path) -> Result<(), String> {
        self.inner.plane.materialize(prefix)
    }
}

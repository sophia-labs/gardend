//! The hook sites in the engine's write paths, and where they lead.
//!
//! Each write path calls [`journal`] after its local effect ("effect, then
//! log", storage design section 3.1); each reply that reports durability goes
//! through [`reply_durability_awaited`] (or [`reply_wait`]); each bulk load
//! calls [`ingest_barrier`] after it commits. Boot and stop go through
//! `durable_plane::boot_sequence` and `stop_sequence`.
//!
//! | Hook | Called from | Storage design section 5 |
//! |---|---|---|
//! | `journal(Ydoc)` | `Room::update_doc_classified`, `Room::apply_client_update_inner` | row 5 |
//! | `journal(Ledger)` | `LedgerRoom::append`, `LedgerRoom::apply` | row 6 |
//! | `journal(File*)` | `storage_file_ops` write, copy, link, append and remove helpers | row 7 (row 8 audits the writers that bypass them) |
//! | `reply_wait`, `reply_durability_awaited` | the CRDT operation queue, `document_mutation_service`, `document_create_once_mcp` | row 10 |
//! | `admit_write`, `journal_status_watch` | the queue's admission, the websocket loop | row 10 |
//! | `ingest_barrier` | `datasheet_import::import_into_store`, `ledger_fold::tail` rebuild | rows 4 and 9 |
//! | boot: hydrate, replay | `PlaneSelection::hydrate_and_replay` (gardend boot) | rows 4 and 13 |
//! | stop: seal and ship | `PlaneSelection::final_checkpoint` (gardend stop) | rows 4 and 13 |
//!
//! # Where a hook leads
//!
//! A journaled plane (`GARDEN_STORAGE=object`) is **activated** for its
//! profile once it has hydrated and replayed it
//! (`PlaneSelection::hydrate_and_replay`): from then on every hook whose path
//! lies under that profile reaches the plane. Routing by path keeps two planes
//! in one process (the tests) apart. With no plane activated, which is the
//! desktop app, `gardend serve` and a cell on the snapshot plane, every hook
//! returns after one atomic load: nothing is allocated, looked up or awaited,
//! and a reply keeps exactly the verdict it computed before the seam.
//!
//! The registry holds planes weakly: a plane every handle has dropped (a
//! process "killed" in a test) is gone, and so is its activation.
//!
//! Under `cfg(test)` every hook also reports a [`HookEvent`] to a recorder
//! armed on the current thread (see [`recorder`]), which is how the tests pin
//! the order of these calls against the real writes around them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::Duration;

use super::joined::{JoinedPlane, WeakJoinedPlane};
use super::{DurableAck, DurablePlane, DurableWait, JournalRecord, JournalSeq};
use crate::document_mcp_write_payloads::{write_durability_verdict, WriteDurability};
use crate::journal::{Admission, Journal, JournalStatus};

/// How a reply that could not be confirmed starts its error: the write may
/// have happened here, but it is not stored away from this machine.
pub(crate) const NOT_STORED: &str = "not stored durably";

/// How a refusal starts when the journal cannot take writes now (it lags, is
/// full, or has stopped).
pub(crate) const UNAVAILABLE: &str = "storage unavailable";

// ----------------------------------------------------------------- activation

static ACTIVE_PLANES: AtomicUsize = AtomicUsize::new(0);
static NEXT_ACTIVATION: AtomicU64 = AtomicU64::new(1);
static PLANES: RwLock<Vec<Active>> = RwLock::new(Vec::new());

struct Active {
    id: u64,
    root: PathBuf,
    plane: WeakJoinedPlane,
}

/// A journaled plane's hold on the hooks for one profile. Dropping it (the
/// plane drops it with its last handle) ends the routing.
pub(crate) struct Activation {
    id: u64,
}

impl Drop for Activation {
    fn drop(&mut self) {
        let mut planes = PLANES
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = planes.len();
        planes.retain(|active| active.id != self.id);
        if planes.len() < before {
            ACTIVE_PLANES.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Route every hook under `root` to `plane` until the returned activation is
/// dropped.
pub(crate) fn activate(root: &Path, plane: &JoinedPlane) -> Activation {
    let id = NEXT_ACTIVATION.fetch_add(1, Ordering::Relaxed);
    let mut planes = PLANES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    planes.push(Active {
        id,
        root: root.to_path_buf(),
        plane: plane.downgrade(),
    });
    ACTIVE_PLANES.fetch_add(1, Ordering::AcqRel);
    Activation { id }
}

/// Whether any journaled plane is activated in this process. The one check a
/// hook makes when none is.
#[inline(always)]
pub(crate) fn active() -> bool {
    ACTIVE_PLANES.load(Ordering::Acquire) != 0
}

/// The activated plane whose profile holds `path` (the innermost one).
pub(crate) fn plane_for(path: &Path) -> Option<JoinedPlane> {
    if !active() {
        return None;
    }
    let weak = {
        let planes = PLANES
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        planes
            .iter()
            .filter(|active| path.starts_with(&active.root))
            .max_by_key(|active| active.root.as_os_str().len())
            .map(|active| active.plane.clone())
    };
    // Upgraded outside the registry lock: dropping the last handle of a plane
    // takes that lock to end its activation.
    weak?.upgrade()
}

// ---------------------------------------------------------------- the journal

/// What a journaled write holds: the journal its record went to and its
/// sequence (or why it has none).
pub(crate) struct JournalTicket {
    journal: std::sync::Arc<Journal>,
    seq: Result<JournalSeq, String>,
}

impl JournalTicket {
    pub(crate) fn seq(&self) -> Option<JournalSeq> {
        self.seq.as_ref().ok().copied()
    }

    /// Resolves once the record is off the machine (`Committed`), or never
    /// will be (`Failed`). Does not resolve while the sink is unreachable.
    pub(crate) fn durable(&self) -> DurableWait {
        match &self.seq {
            Ok(seq) => self.journal.durable(*seq),
            Err(reason) => Box::pin(std::future::ready(DurableAck::Failed(reason.clone()))),
        }
    }
}

/// A write's record, handed over after the write's local effect. Reaches the
/// plane activated for the record's path, and returns what the write may wait
/// on; `None` (at the cost of one atomic load) when no plane is activated or
/// the path is under none.
#[inline(always)]
pub(crate) fn journal(record: JournalRecord<'_>) -> Option<JournalTicket> {
    witness(|| HookEvent::journal(&record));
    // A removal also deletes the absent cold files at or under its path (the cold seam, storage
    // design section 2.2 row 5), on every plane that leaves cold files remote.
    if let JournalRecord::FileRemove { path } | JournalRecord::TreeRemove { path } = record {
        super::cold::removed(path);
    }
    if !active() {
        return None;
    }
    journal_routed(record)
}

#[inline(never)]
fn journal_routed(record: JournalRecord<'_>) -> Option<JournalTicket> {
    let plane = plane_for(record.path())?;
    let seq = match plane.journal(&[record]) {
        Ok(Some(seq)) => Ok(seq),
        Ok(None) => Err("the plane keeps no journal".to_string()),
        Err(reason) => {
            // The effect is on disk and its record is not in the journal: the
            // journal has stopped for good (or never started), and the process
            // must stop. Nothing waiting on this write is told it is stored.
            log::error!("journal hook: {reason}");
            Err(reason)
        }
    };
    // A record the journal could not hold stood in a barrier: the checkpoint it owes runs now.
    if plane.journal_handle().pending_barrier().is_some() {
        request_checkpoint(&plane);
    }
    Some(JournalTicket {
        journal: plane.journal_handle().clone(),
        seq,
    })
}

/// One event of the write tap of the RDF store whose directory is `store`
/// (`durable_plane::store_tap`), delivered under the store's tap lock. Reaches the plane activated
/// for the store's path (`JoinedPlane::store_tap_event`): a batch becomes a `journal.store`
/// record, a change the journal cannot carry a barrier. `Ok` at the cost of one atomic load when
/// no plane is activated or the store lies under none. An error (the journal stopped) is the
/// committer's: the write is on disk with no record, and the process is stopping.
#[inline(always)]
pub(crate) fn store_tap_event(
    store: &Path,
    event: oxigraph::store::WriteTapEvent<'_>,
) -> Result<(), String> {
    if !active() {
        return Ok(());
    }
    store_tap_event_routed(store, event)
}

#[inline(never)]
fn store_tap_event_routed(
    store: &Path,
    event: oxigraph::store::WriteTapEvent<'_>,
) -> Result<(), String> {
    let Some(plane) = plane_for(store) else {
        return Ok(());
    };
    plane.store_tap_event(store, event).map_err(|reason| {
        log::error!("journal store tap ({}): {reason}", store.display());
        format!("{NOT_STORED}: {reason}")
    })
}

// ------------------------------------------------- derived document records

thread_local! {
    /// Document records (`documents/{d}/document.json`) a room projection is writing on this
    /// thread: their projection fields are the projection of their own `ydocUpdateBase64`.
    static DERIVED_RECORDS: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// While it lives, a write of the document record at `record` on this thread is a room
/// projection: its `body`, `tiptapXml`, `tiptapJson`, `tree` and `blocks` are what
/// `projection::materialize_ydoc` and `ydoc_to_tiptap_xml` make of the record's own
/// `ydocUpdateBase64` (a text kind, through `materialize_room_document`). The journal then
/// carries the record without those fields, and replay derives them again
/// (`journal::derive`). `None`, at the cost of one atomic load, without a journaled plane.
pub(crate) struct DerivedRecordScope {
    record: PathBuf,
}

pub(crate) fn derived_record_scope(record: PathBuf) -> Option<DerivedRecordScope> {
    if !active() {
        return None;
    }
    DERIVED_RECORDS.with(|records| records.borrow_mut().push(record.clone()));
    Some(DerivedRecordScope { record })
}

impl Drop for DerivedRecordScope {
    fn drop(&mut self) {
        DERIVED_RECORDS.with(|records| {
            let mut records = records.borrow_mut();
            if let Some(index) = records.iter().rposition(|held| *held == self.record) {
                records.remove(index);
            }
        });
    }
}

/// Whether a [`DerivedRecordScope`] for `record` is open on this thread.
pub(crate) fn record_is_derived(record: &Path) -> bool {
    DERIVED_RECORDS.with(|records| records.borrow().iter().any(|held| held == record))
}

// ------------------------------------------------------- published trees

/// What a published tree's RocksDB store files are to the journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreeStores {
    /// The store holds only what the RDF seed walk rebuilds (a new graph's record triples):
    /// its files are not journaled.
    Derived,
    /// The store holds state no record describes (a duplicated graph's triples): an ingest
    /// barrier stands in for it, so the operation is durable once a checkpoint covers it.
    Barrier,
}

/// A directory tree appeared under a journaled profile in one rename (a staged graph
/// published into `graphs/`): journal a put of every file in it that the journal holds
/// (`durable_plane::classes`), and treat its RocksDB stores as `stores` says. Free without a
/// journaled plane.
pub(crate) fn journal_tree(dir: &Path, stores: TreeStores) {
    if !active() {
        return;
    }
    let Some(plane) = plane_for(dir) else {
        return;
    };
    let Some(profile) = plane.profile_dir() else {
        return;
    };
    let mut files = Vec::new();
    collect_files(dir, &mut files);
    files.sort();
    let mut store_seen = false;
    for path in files {
        let Some(rel) = crate::cell_durability::profile_rel(&profile, &path) else {
            continue;
        };
        if super::object::layout::store_root(&rel).is_some() {
            store_seen = true;
            continue;
        }
        journal(JournalRecord::FileCopy {
            source: &path,
            path: &path,
        });
    }
    if store_seen && stores == TreeStores::Barrier {
        write_without_record(dir, "a published tree holds a RocksDB store");
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => collect_files(&path, out),
            Ok(kind) if kind.is_file() => out.push(path),
            _ => {}
        }
    }
}

/// A write reached the disk under `path` and no record can describe it (a
/// ledger frame that could not be read back): an ingest barrier stands in for
/// it, so nothing after it is relied on until a checkpoint covers the disk.
pub(crate) fn write_without_record(path: &Path, reason: &str) {
    let Some(plane) = plane_for(path) else {
        return;
    };
    log::warn!(
        "journal: {} cannot be journaled ({reason}); an ingest barrier stands in for it",
        path.display()
    );
    if let Err(error) = plane.ingest_barrier(None, None) {
        log::error!("journal: the stand-in barrier failed: {error}");
    }
    request_checkpoint(&plane);
}

/// The effect of `seq` (a record journaled for the room at `path`) reached
/// no file and never will in this process: see `Journal::effect_lost`.
pub(crate) fn effect_lost(path: &Path, seq: JournalSeq) {
    if let Some(plane) = plane_for(path) {
        plane.journal_handle().effect_lost(seq);
    }
}

// ------------------------------------------------------------ admission, lag

/// Ask before a write's effect whether the journal under `path` takes writes
/// now. `Err` while it lags past its bound, holds too much, or has stopped.
pub(crate) fn admit_write(path: &Path) -> Result<(), String> {
    let Some(plane) = plane_for(path) else {
        return Ok(());
    };
    if plane.is_stopping() {
        // The stop sequence (`durable_plane::cell::stop_cell`): what was admitted finishes,
        // nothing new starts; the client retries against the graph's next cell.
        return Err(format!(
            "{UNAVAILABLE}: the cell is stopping; retry shortly"
        ));
    }
    match plane.journal_handle().admission() {
        Admission::Open => Ok(()),
        Admission::Lagging { oldest } => Err(format!(
            "{UNAVAILABLE}: changes are not reaching storage (the oldest has waited {} ms); \
             try again shortly",
            oldest.as_millis()
        )),
        Admission::Full { unshipped_bytes } => Err(format!(
            "{UNAVAILABLE}: {unshipped_bytes} bytes are waiting to be stored; try again shortly"
        )),
        Admission::Failed(reason) => Err(format!("{UNAVAILABLE}: {reason}")),
    }
}

/// Why the journal under `path` has stopped for good (fenced by a newer epoch,
/// or refused for good by its sink), or `None` while it still takes writes or
/// no journaled plane holds `path`. Once this is `Some`, a write whose effect
/// failed after its hot commit cannot be stored by any retry: the store tap
/// refuses every later batch.
pub(crate) fn journal_stopped(path: &Path) -> Option<String> {
    let plane = plane_for(path)?;
    match plane.journal_handle().admission() {
        Admission::Failed(reason) => Some(reason),
        _ => None,
    }
}

/// The status of the journal under `path`, to watch for lag and failure
/// (the websocket loop closes its socket on either).
pub(crate) fn journal_status_watch(
    path: &Path,
) -> Option<tokio::sync::watch::Receiver<JournalStatus>> {
    plane_for(path).map(|plane| plane.journal_handle().subscribe())
}

// -------------------------------------------------------------------- replies

/// What a reply for a write under `path` must wait for before it is sent:
/// `None` when no journaled plane holds `path` (the reply keeps its old
/// verdict); otherwise `Ok` once every record issued so far, the write's
/// among them, has committed off the machine, or an error once that cannot be
/// reached within the plane's reply bound. A write behind an ingest barrier
/// is strict: a checkpoint is requested and the bound is the strict one.
pub(crate) async fn reply_wait(path: &Path) -> Option<Result<(), String>> {
    if !active() {
        return None;
    }
    let plane = plane_for(path)?;
    Some(wait_for_plane(&plane).await)
}

async fn wait_for_plane(plane: &JoinedPlane) -> Result<(), String> {
    let journal = plane.journal_handle().clone();
    let seq = journal.last_issued();
    let started = tokio::time::Instant::now();
    let mut strict = false;
    let mut deadline = started + plane.reply_timeout();
    let timed_out = |strict: bool, bound: Duration| {
        format!(
            "{NOT_STORED}: the change was not confirmed by storage within {} ms{}; it may still \
             be stored, so read before retrying",
            bound.as_millis(),
            if strict {
                " (it follows a write the journal could not hold, such as a bulk load, which a \
                 checkpoint must cover)"
            } else {
                ""
            }
        )
    };
    // Strict: a barrier at or below the awaited sequence stands for a write with no record (a
    // bulk load, an imported profile): only a checkpoint that covers it makes it durable. Each
    // pending one is covered in turn; the checkpoint is requested here.
    while let Some(barrier) = journal
        .pending_barrier()
        .filter(|barrier| *barrier <= seq.0)
    {
        if !strict {
            strict = true;
            deadline = started + plane.strict_timeout();
        }
        request_checkpoint(plane);
        match tokio::time::timeout_at(deadline, journal.covered(JournalSeq(barrier))).await {
            Ok(DurableAck::Committed) | Ok(DurableAck::NoJournal) => {}
            Ok(DurableAck::Failed(reason)) => return Err(format!("{NOT_STORED}: {reason}")),
            Err(_) => return Err(timed_out(true, plane.strict_timeout())),
        }
    }
    match tokio::time::timeout_at(deadline, journal.durable(seq)).await {
        Ok(DurableAck::Committed) | Ok(DurableAck::NoJournal) => Ok(()),
        Ok(DurableAck::Failed(reason)) => Err(format!("{NOT_STORED}: {reason}")),
        Err(_) => Err(timed_out(
            strict,
            if strict {
                plane.strict_timeout()
            } else {
                plane.reply_timeout()
            },
        )),
    }
}

/// Before a room's state is sent to a socket (a sync reply): wait, at most `within`, until
/// every record issued so far under `path`'s journaled plane is committed off the machine, so
/// no client is shown a change that a crash could still lose. `Ok` at once without a journaled
/// plane, or when nothing is pending; an error starting with [`UNAVAILABLE`] otherwise.
pub(crate) async fn state_stored(path: &Path, within: Duration) -> Result<(), String> {
    if !active() {
        return Ok(());
    }
    let Some(plane) = plane_for(path) else {
        return Ok(());
    };
    let journal = plane.journal_handle().clone();
    let seq = journal.last_issued();
    match tokio::time::timeout(within, journal.durable(seq)).await {
        Ok(DurableAck::Committed) | Ok(DurableAck::NoJournal) => Ok(()),
        Ok(DurableAck::Failed(reason)) => Err(format!("{UNAVAILABLE}: {reason}")),
        Err(_) => Err(format!(
            "{UNAVAILABLE}: the room's state is not stored yet; reconnect to resend"
        )),
    }
}

/// The durability a reply reports, after it waited (row 10). With a journaled
/// plane under `path`: `journaled` once the write's records are off the
/// machine, an error otherwise (never a success). Without one: exactly the
/// verdict [`reply_durability`] computes.
pub(crate) async fn reply_durability_awaited(
    requested: bool,
    write_epoch: u64,
    path: &Path,
) -> Result<WriteDurability, String> {
    match reply_wait(path).await {
        None => Ok(reply_durability(requested, write_epoch)),
        Some(Ok(())) => {
            witness(|| HookEvent::ReplyDurable { write_epoch });
            Ok(if requested {
                WriteDurability::Journaled
            } else {
                WriteDurability::Unchecked
            })
        }
        Some(Err(reason)) => Err(reason),
    }
}

/// The durability a reply reports without a journal: the plane semantics,
/// then the three watermarks, read after the hook (the verdict the reply
/// sites computed before the seam).
pub(crate) fn reply_durability(requested: bool, write_epoch: u64) -> WriteDurability {
    witness(|| HookEvent::ReplyDurable { write_epoch });
    write_durability_verdict(
        requested,
        crate::cell_durability::durable_plane_semantics(),
        crate::cell_durability::durability_watermarks(),
        write_epoch,
    )
}

// ----------------------------------------------------------- ingest barriers

/// A bulk load into `store` has committed. Bulk loads ingest SST files and
/// bypass RocksDB's write-ahead log, so the journal holds every later batch
/// until a checkpoint covering the load commits (`oxigraph-wal.md` section
/// 3.3); one is requested at once. Call it after the load's commit and before
/// the next write to the store. The store is found by its path in the graph
/// store cache, which holds every graph store a write path opens; a store
/// outside it (an in-memory or test store) is no graph's state.
#[inline(always)]
pub(crate) fn ingest_barrier(store: &oxigraph::store::Store) -> Option<JournalTicket> {
    witness(|| HookEvent::IngestBarrier);
    if !active() {
        return None;
    }
    ingest_barrier_routed(store)
}

#[inline(never)]
fn ingest_barrier_routed(store: &oxigraph::store::Store) -> Option<JournalTicket> {
    let path = crate::rdf_store_service::cached_store_path(store)?;
    let plane = plane_for(&path)?;
    let seq = match plane.ingest_barrier(Some(&path), None) {
        Ok(Some(seq)) => Ok(seq),
        Ok(None) => Err("the plane keeps no journal".to_string()),
        Err(reason) => {
            log::error!("ingest barrier: {reason}");
            Err(reason)
        }
    };
    request_checkpoint(&plane);
    Some(JournalTicket {
        journal: plane.journal_handle().clone(),
        seq,
    })
}

/// Run a checkpoint of `plane` on its own thread, unless one requested this
/// way is already running (it runs again if a barrier is still owed when it
/// ends). What a barrier owes: nothing behind it ships until one commits.
pub(crate) fn request_checkpoint(plane: &JoinedPlane) {
    if !plane.claim_checkpoint_request() {
        return;
    }
    let releaser = plane.clone();
    let plane = plane.clone();
    let spawned = std::thread::Builder::new()
        .name("journal-checkpoint".to_string())
        .spawn(move || {
            let mut succeeded = false;
            for _ in 0..3 {
                if plane.profile_dir().is_none() {
                    break;
                }
                let result = plane.run_checkpoint(
                    super::cell::CheckpointReason::Barrier,
                    crate::cell_durability_trace::FlushTrigger::PostImport,
                );
                if let Err(error) = result {
                    log::warn!("journal: the checkpoint a barrier owes failed: {error}");
                    succeeded = false;
                    break;
                }
                succeeded = true;
                if plane.journal_handle().pending_barrier().is_none() {
                    break;
                }
            }
            plane.release_checkpoint_request();
            // A barrier raised while this thread was finishing found the request taken: run
            // again for it (not after a failure, which would only spin).
            if succeeded && plane.journal_handle().pending_barrier().is_some() {
                request_checkpoint(&plane);
            }
        });
    if let Err(error) = spawned {
        releaser.release_checkpoint_request();
        log::error!("journal: start the checkpoint a barrier owes: {error}");
    }
}

/// The default bound on a reply's wait for the journal (`GARDEN_JOURNAL_ACK_TIMEOUT_MS`).
pub(crate) fn default_reply_timeout() -> Duration {
    std::env::var("GARDEN_JOURNAL_ACK_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(10))
}

/// Report a seam point to the test recorder. Compiles to nothing outside
/// tests.
#[inline(always)]
pub(crate) fn witness(event: impl FnOnce() -> HookEvent) {
    #[cfg(test)]
    recorder::record(event);
    #[cfg(not(test))]
    let _ = event;
}

/// A seam point, as the test recorder sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // read only by the recorder's tests
pub(crate) enum HookEvent {
    Hydrate,
    Replay,
    SealJournal,
    /// A checkpoint attempt reached its plane.
    Checkpoint,
    Journal {
        kind: JournalKind,
        path: Option<std::path::PathBuf>,
    },
    ReplyDurable {
        write_epoch: u64,
    },
    IngestBarrier,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // read only by the recorder's tests
pub(crate) enum JournalKind {
    Ydoc,
    LedgerAppended,
    LedgerApplied,
    FilePut,
    FileCopy,
    FileAppend,
    FileRemove,
    TreeRemove,
}

impl HookEvent {
    fn journal(record: &JournalRecord<'_>) -> Self {
        use super::LedgerChange;
        let (kind, path): (JournalKind, Option<&Path>) = match record {
            JournalRecord::Ydoc { room, .. } => (JournalKind::Ydoc, Some(*room)),
            JournalRecord::Ledger {
                change: LedgerChange::Appended { .. },
                ..
            } => (JournalKind::LedgerAppended, None),
            JournalRecord::Ledger {
                change: LedgerChange::Applied { .. },
                ..
            } => (JournalKind::LedgerApplied, None),
            JournalRecord::FilePut { path, .. } => (JournalKind::FilePut, Some(*path)),
            JournalRecord::FileCopy { path, .. } => (JournalKind::FileCopy, Some(*path)),
            JournalRecord::FileAppend { path, .. } => (JournalKind::FileAppend, Some(*path)),
            JournalRecord::FileRemove { path } => (JournalKind::FileRemove, Some(*path)),
            JournalRecord::TreeRemove { path } => (JournalKind::TreeRemove, Some(*path)),
        };
        Self::Journal {
            kind,
            path: path.map(Path::to_path_buf),
        }
    }
}

/// The per-thread hook recorder (tests only). Arm it with [`Recorder::start`]
/// or [`Recorder::with_probe`]; it sees only hooks that run on the arming
/// thread, so tests running in parallel never see each other's writes.
#[cfg(test)]
pub(crate) mod recorder {
    use super::HookEvent;
    use std::cell::RefCell;
    use std::marker::PhantomData;
    use std::rc::Rc;

    type Probe = Box<dyn FnMut(&HookEvent)>;

    struct Recording {
        events: Vec<HookEvent>,
        probe: Option<Probe>,
    }

    thread_local! {
        static RECORDING: RefCell<Option<Recording>> = const { RefCell::new(None) };
    }

    pub(crate) fn record(event: impl FnOnce() -> HookEvent) {
        let armed = RECORDING.with(|slot| {
            let mut slot = slot.borrow_mut();
            let recording = slot.as_mut()?;
            let event = event();
            recording.events.push(event.clone());
            Some((recording.probe.take(), event))
        });
        // The probe runs outside the borrow: it may write, and so reach more
        // hooks, which are recorded without re-entering the probe.
        if let Some((Some(mut probe), event)) = armed {
            probe(&event);
            RECORDING.with(|slot| {
                if let Some(recording) = slot.borrow_mut().as_mut() {
                    recording.probe.get_or_insert(probe);
                }
            });
        }
    }

    /// Records the hooks that run on this thread while it lives.
    pub(crate) struct Recorder {
        _not_send: PhantomData<Rc<()>>,
    }

    impl Recorder {
        pub(crate) fn start() -> Self {
            Self::arm(None)
        }

        /// Also run `probe` at every hook, at the moment the hook is called:
        /// the probe sees the disk exactly as the hook's caller left it.
        pub(crate) fn with_probe(probe: impl FnMut(&HookEvent) + 'static) -> Self {
            Self::arm(Some(Box::new(probe)))
        }

        fn arm(probe: Option<Probe>) -> Self {
            RECORDING.with(|slot| {
                *slot.borrow_mut() = Some(Recording {
                    events: Vec::new(),
                    probe,
                })
            });
            Self {
                _not_send: PhantomData,
            }
        }

        pub(crate) fn events(&self) -> Vec<HookEvent> {
            RECORDING.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|recording| recording.events.clone())
                    .unwrap_or_default()
            })
        }
    }

    impl Drop for Recorder {
        fn drop(&mut self) {
            RECORDING.with(|slot| *slot.borrow_mut() = None);
        }
    }
}

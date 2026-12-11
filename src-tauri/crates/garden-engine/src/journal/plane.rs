//! The journal behind the `DurablePlane` seam: [`JournaledPlane`] wraps a plane that owns
//! hydration and checkpoints (the object plane) and answers the journal-facing operations
//! (`journal`, `durable`, `seal_and_ship`, `ingest_barrier`, `replay`) from a [`Journal`]
//! with a sink. `NoPlane` and `LocalSnapshotPlane` are untouched: neither keeps a journal.
//! `durable_plane::joined` builds the one instance gardend runs, over the object plane.
//!
//! # A checkpoint, in the only order that is safe (design section 4.2)
//!
//! [`JournaledPlane::begin_checkpoint`] and [`JournaledPlane::checkpoint`] own the order; no
//! caller can get it wrong:
//!
//! 1. `H0` and the effects mark from [`Journal::checkpoint_cut`] (seals the open batch);
//! 2. every dirty room flushed to its sidecar ([`DirtyRooms`]): a deferred websocket frame
//!    is journaled when it is applied in memory, so without this a checkpoint could claim
//!    a record whose effect is only in memory;
//! 3. the inner plane's base for the capture, which the flush funnel then takes;
//! 4. publication by the inner plane, whose commit claims `journal_watermark = H0`;
//! 5. only after the pointer commit succeeded, [`Journal::checkpoint_committed`]: those
//!    records are durable, the sink may drop them, barriers below them are released.
//!
//! A plane with a journal refuses to checkpoint until the process has registered its rooms
//! ([`JournaledPlane::register_rooms`]; [`crate::durable_plane::NoRooms`] where there are
//! none), so a missing registration fails loudly instead of losing typing.
//!
//! # The disk is a cache
//!
//! [`JournaledPlane::hydrate`] never replays onto a profile the inner plane could have kept
//! from an earlier process: such a disk may hold effects the journal never received, and
//! replaying older records over them would mix the two. It keeps a non-empty profile only
//! when neither a checkpoint nor a journal batch exists (the profile is then the graph's only
//! copy, as for the first boot of an imported profile), and sequences an ingest barrier for
//! it at resume: nothing after it is relied on until a checkpoint holds the profile.
//!
//! The seam's `JournalRecord`s are converted to journal [`Record`]s with paths relative
//! to the profile. What is left out, and what stands in a barrier:
//!
//! * what `durable_plane::classes` says is not journaled: process-local files (the loopback
//!   manifest and its token, the audit log, locks, temp and staging files), local secrets, and
//!   derived files (the per-document projection side files, the tail marker, the projection
//!   stamp, the indexes, the catalogue caches), which replay rebuilds from the records it
//!   applies (`journal::derive`);
//! * a file written inside a RocksDB store directory (`*.oxigraph/`, `omphalos/`) through a
//!   file helper: the store changed outside its write-ahead log, like a bulk load, so an
//!   ingest barrier stands in for it;
//! * a record the journal cannot hold (a path that is not UTF-8, a copy whose target cannot be
//!   read back): an ingest barrier stands in for it, so the write is durable only once a
//!   checkpoint covers the disk.
//!
//! # The RDF stores (storage change 9, `docs/rdf-journal.md`)
//!
//! Every store gardend opens carries the patched Oxigraph's write tap (`durable_plane::store_tap`),
//! which hands [`JournaledPlane::store_tap_event`] each batch the store commits, under the store's
//! own lock, so the journal holds a store's batches in its commit order. A batch becomes a
//! `journal.store` record; a batch larger than the store batch limit (32 MiB by default,
//! `GARDEN_JOURNAL_STORE_BATCH_LIMIT`) and a bulk load's ingest, which bypasses the write-ahead
//! log, become an ingest barrier, so the write is durable once a checkpoint covers it. Process-local
//! and derived stores (`durable_plane::classes`: staging, the profile catalogue) are not journaled.
//!
//! Replaying store batches over a checkpoint is sound only if no batch from before such a
//! barrier's change is replayed over a capture that holds the change (`oxigraph-tap-experiment.md`
//! case I). So the tap reports the change before it happens ([`JournaledPlane::store_tap_event`]
//! counts it), and [`JournaledPlane::checkpoint`] abandons an attempt (with
//! [`CHECKPOINT_RACED_STORE_REWRITE`]; the funnel takes it again) when one began after its cut, or
//! when a barrier no checkpoint covers lies above the watermark it would claim.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oxigraph::store::WriteTapEvent;

use super::record::{check_relative, Record, MAX_RECORD_PAYLOAD};
use super::replay::{self, Appliers, DocumentFinisher};
use super::sink::JournalSink;
use super::{Admission, Journal, JournalError, ResumePoint};
use crate::cell_durability::{Capture, HydrateMode, HydrateOutcome};
use crate::cell_durability_trace::FlushTrace;
use crate::durable_plane::{
    CheckpointBase, CheckpointOutcome, CheckpointStart, ColdFetch, DirtyRooms, DurablePlane,
    DurableWait, JournalCut, JournalRecord, JournalSeq, LedgerChange, PlaneKind,
};

/// How an abandoned checkpoint attempt's error starts when a store changed outside its
/// write-ahead log (a bulk load, an oversized batch) during the capture, or such a change no
/// checkpoint covers lies above the watermark the attempt would claim. The forced checkpoint
/// funnel takes the attempt again (`cell_durability::checkpoint_forced_through`).
pub const CHECKPOINT_RACED_STORE_REWRITE: &str =
    "checkpoint abandoned: a store changed outside its write-ahead log during the capture";

/// The largest store batch the journal carries as a record (bytes); a larger one stands in an
/// ingest barrier. Default [`MAX_RECORD_PAYLOAD`] (32 MiB, about 58,000 quads at the 574 bytes a
/// quad measured in `oxigraph-tap-experiment.md`).
pub const STORE_BATCH_LIMIT_ENV: &str = "GARDEN_JOURNAL_STORE_BATCH_LIMIT";

/// [`STORE_BATCH_LIMIT_ENV`], clamped to `1..=MAX_RECORD_PAYLOAD`.
pub fn store_batch_limit_from_env() -> usize {
    std::env::var(STORE_BATCH_LIMIT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|limit| limit.clamp(1, MAX_RECORD_PAYLOAD))
        .unwrap_or(MAX_RECORD_PAYLOAD)
}

/// Whether the store whose directory is `rel` (profile-relative) is journaled: its files are
/// authority (`durable_plane::classes`). A staged graph's store is process-local and the profile
/// catalogue's (`metadata.oxigraph`) is derived; their batches are not journaled.
pub fn store_journaled(rel: &str) -> bool {
    crate::durable_plane::classes::journaled(&format!("{rel}/CURRENT"))
}

/// What [`JournaledPlane::store_tap_event`] did with one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreTapOutcome {
    /// Nothing for the journal: not under the profile, not a journaled store, or a write too
    /// small to need a mark.
    Ignored,
    /// A `journal.store` record holds the batch.
    Journaled,
    /// An ingest barrier stands for the change: a checkpoint is owed.
    Barrier,
}

/// What a checkpoint attempt remembers between its cut and its publication.
#[derive(Debug, Clone, Copy)]
struct CaptureGuard {
    /// [`JournaledPlane::store_rewrites`] read before the cut.
    rewrites: u64,
    /// The watermark the attempt claims (the bounded cut's `sealed`).
    watermark: JournalSeq,
}

/// What a plane that pairs with a journal must offer: the checkpoint half of a journaled
/// plane. The object plane implements it (`durable_plane::object`).
pub trait CheckpointLog: DurablePlane {
    /// The journal position of the checkpoint the last `hydrate` restored or kept:
    /// `Some(JournalSeq(0))` when there was none, `Some(W)` for a checkpoint whose manifest
    /// records `journal_watermark = W`, and `None` for a checkpoint that makes no claim
    /// about any journal (taken by a plane that had none). Replay starts above it.
    fn hydrated_watermark(&self) -> Option<JournalSeq>;

    /// `hydrate`, on a disk that is only a cache: never keep a non-empty profile when a
    /// checkpoint exists (move it aside, never delete it); with no checkpoint keep it only
    /// when `keep_unbacked` (the journal holds nothing either), else move it aside too.
    fn hydrate_onto_cache(
        &self,
        profile_dir: &Path,
        keep_unbacked: bool,
    ) -> Result<HydrateOutcome, String>;

    /// `begin_checkpoint` for a capture that follows `cut`: if it commits, the checkpoint
    /// claims `journal_watermark = cut.sealed` and its `Coverage::journal` says so; it is
    /// `Unchanged` only if its base holds the same content and a watermark at or above
    /// `cut.effects`.
    fn begin_checkpoint_covering(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
        cut: JournalCut,
    ) -> Result<CheckpointStart, String>;
}

/// A plane with a journal. See the module documentation.
pub struct JournaledPlane<P> {
    inner: P,
    journal: Arc<Journal>,
    sink: Arc<dyn JournalSink>,
    /// The profile the seam's absolute paths are made relative to: given at construction
    /// or learnt from `hydrate`.
    profile_dir: Mutex<Option<PathBuf>>,
    /// What every checkpoint flushes between the journal seal and the capture.
    rooms: Mutex<Option<Arc<dyn DirtyRooms>>>,
    /// The hydrated profile is the graph's only copy (no checkpoint, an empty journal):
    /// replay sequences an ingest barrier for it at resume.
    unbacked_profile: Mutex<bool>,
    /// The last hydrate found nothing at all: no checkpoint, an empty journal, an empty disk.
    pristine: Mutex<bool>,
    /// The documents the last replay changed (graph id, document id): their projections are
    /// behind their records until re-projected.
    replayed_documents: Mutex<Vec<(String, String)>>,
    appliers: Appliers,
    /// What replay hands the document records it wrote to, where `appliers` names none: set by
    /// whoever selected the plane (the engine), after it was built.
    document_finisher: Mutex<Option<DocumentFinisher>>,
    seal_timeout: Duration,
    replay_page_bytes: usize,
    /// Store changes the journal does not carry (a bulk load's ingest, an oversized batch), counted
    /// when the store's tap reports one about to happen.
    store_rewrites: AtomicU64,
    /// The checkpoint attempt in progress (checkpoints are serialized by the flush funnel).
    capture_guard: Mutex<Option<CaptureGuard>>,
    /// See [`STORE_BATCH_LIMIT_ENV`].
    store_batch_limit: AtomicUsize,
}

impl<P: CheckpointLog> JournaledPlane<P> {
    pub fn new(
        inner: P,
        journal: Arc<Journal>,
        sink: Arc<dyn JournalSink>,
        profile_dir: PathBuf,
    ) -> JournaledPlane<P> {
        let plane = JournaledPlane::unbound(inner, journal, sink);
        *lock(&plane.profile_dir) = Some(profile_dir);
        plane
    }

    /// A plane that learns its profile from `hydrate` (gardend selects its plane before
    /// it knows where the profile is hydrated).
    pub fn unbound(
        inner: P,
        journal: Arc<Journal>,
        sink: Arc<dyn JournalSink>,
    ) -> JournaledPlane<P> {
        JournaledPlane {
            inner,
            journal,
            sink,
            profile_dir: Mutex::new(None),
            rooms: Mutex::new(None),
            unbacked_profile: Mutex::new(false),
            pristine: Mutex::new(false),
            replayed_documents: Mutex::new(Vec::new()),
            appliers: Appliers::default(),
            document_finisher: Mutex::new(None),
            seal_timeout: Duration::from_secs(30),
            replay_page_bytes: 8 * 1024 * 1024,
            store_rewrites: AtomicU64::new(0),
            capture_guard: Mutex::new(None),
            store_batch_limit: AtomicUsize::new(store_batch_limit_from_env()),
        }
    }

    /// Set the largest store batch carried as a record (see [`STORE_BATCH_LIMIT_ENV`]), clamped
    /// to `1..=MAX_RECORD_PAYLOAD`.
    pub fn set_store_batch_limit(&self, limit: usize) {
        self.store_batch_limit
            .store(limit.clamp(1, MAX_RECORD_PAYLOAD), Ordering::Relaxed);
    }

    /// One event of the write tap of the store whose directory is `store`, delivered under the
    /// store's tap lock (so in the store's commit order). See the module documentation.
    ///
    /// * `Before`: a batch above the limit, which the journal will not carry, is about to be
    ///   written: counted as a store change (before it happens, so a checkpoint whose capture
    ///   could hold it sees the count move).
    /// * `Written`: the store is marked dirty (before its record, so a checkpoint that cuts the
    ///   journal after the record backs the store up), then the batch is journaled, or an ingest
    ///   barrier stands for it above the limit.
    /// * `IngestBefore`: counted as a store change. `Ingested`: marked dirty, then a barrier.
    ///
    /// An error (the journal stopped) is returned to the store's committer: before a write it
    /// refuses the write, after one the write is on disk with no record and the process stops.
    pub fn store_tap_event(
        &self,
        store: &Path,
        event: WriteTapEvent<'_>,
    ) -> Result<StoreTapOutcome, String> {
        let Some(profile_dir) = lock(&self.profile_dir).clone() else {
            return Ok(StoreTapOutcome::Ignored);
        };
        // `None`: under the profile, but a path the journal cannot carry (not UTF-8).
        let rel = match relative(&profile_dir, store) {
            Ok(Some(rel)) => Some(rel),
            Ok(None) => return Ok(StoreTapOutcome::Ignored),
            Err(reason) => {
                log::warn!("journal: a store at {reason}; its writes stand in barriers");
                None
            }
        };
        if !rel.as_deref().map_or(true, store_journaled) {
            if matches!(
                event,
                WriteTapEvent::Written { .. } | WriteTapEvent::Ingested { .. }
            ) {
                crate::cell_durability::mark_rdf_store_path_written(store);
            }
            return Ok(StoreTapOutcome::Ignored);
        }
        let limit = self.store_batch_limit.load(Ordering::Relaxed);
        let carried = |len: usize| rel.is_some() && len <= limit;
        match event {
            WriteTapEvent::Before { len } => {
                // A journal that has stopped for good refuses the write before its effect: nothing
                // this process writes can become durable any more.
                if let Admission::Failed(reason) = self.journal.admission() {
                    return Err(format!("the journal stopped: {reason}"));
                }
                if !carried(len) {
                    self.store_rewrites.fetch_add(1, Ordering::SeqCst);
                }
                Ok(StoreTapOutcome::Ignored)
            }
            WriteTapEvent::Written {
                counter,
                ingest_epoch,
                batch,
            } => {
                crate::cell_durability::mark_rdf_store_path_written(store);
                match rel.as_deref().filter(|_| carried(batch.len())) {
                    Some(rel) => {
                        self.journal
                            .append_store_batch(rel, counter, ingest_epoch, batch)
                            .map_err(|error| error.to_string())?;
                        // A record the journal could not encode stood in a barrier.
                        Ok(if self.journal.pending_barrier().is_some() {
                            StoreTapOutcome::Barrier
                        } else {
                            StoreTapOutcome::Journaled
                        })
                    }
                    None => {
                        log::info!(
                            "journal: a {} byte batch into {} is above the store batch limit \
                             ({} bytes); an ingest barrier stands for it, a checkpoint makes it \
                             durable",
                            batch.len(),
                            store.display(),
                            limit
                        );
                        self.journal
                            .ingest_barrier(rel.as_deref(), Some(ingest_epoch))
                            .map_err(|error| error.to_string())?;
                        Ok(StoreTapOutcome::Barrier)
                    }
                }
            }
            WriteTapEvent::IngestBefore { .. } => {
                if let Admission::Failed(reason) = self.journal.admission() {
                    return Err(format!("the journal stopped: {reason}"));
                }
                self.store_rewrites.fetch_add(1, Ordering::SeqCst);
                Ok(StoreTapOutcome::Ignored)
            }
            WriteTapEvent::Ingested { ingest_epoch } => {
                crate::cell_durability::mark_rdf_store_path_written(store);
                self.journal
                    .ingest_barrier(rel.as_deref(), Some(ingest_epoch))
                    .map_err(|error| error.to_string())?;
                Ok(StoreTapOutcome::Barrier)
            }
        }
    }

    /// The rooms every checkpoint flushes after the journal seal and before the capture.
    /// Until this is called the plane refuses to checkpoint.
    pub fn register_rooms(&self, rooms: Arc<dyn DirtyRooms>) {
        *lock(&self.rooms) = Some(rooms);
    }

    fn bind_profile(&self, profile_dir: &Path) {
        *lock(&self.profile_dir) = Some(profile_dir.to_path_buf());
    }

    /// What replay hands each document record it wrote to (`journal::derive::
    /// finish_document_record`, in the engine), unless the appliers name one. Set before boot.
    pub fn set_document_finisher(&self, finisher: DocumentFinisher) {
        *lock(&self.document_finisher) = Some(finisher);
    }

    /// The appliers replay uses; file and Y.Doc appliers for the profile fill any gap.
    pub fn with_appliers(mut self, appliers: Appliers) -> JournaledPlane<P> {
        self.appliers = appliers;
        self
    }

    /// How long the stop sequence's seal and ship may take (30 s, design section 4.3).
    pub fn with_seal_timeout(mut self, timeout: Duration) -> JournaledPlane<P> {
        self.seal_timeout = timeout;
        self
    }

    /// Whether the last hydrate found nothing of the graph: no checkpoint, an empty journal
    /// and an empty disk (the first boot of a new graph).
    pub fn boot_was_pristine(&self) -> bool {
        *lock(&self.pristine)
    }

    /// The documents the last replay changed (graph id, document id), in order.
    pub fn replayed_documents(&self) -> Vec<(String, String)> {
        lock(&self.replayed_documents).clone()
    }

    /// The profile the plane journals for, once given or hydrated.
    pub fn profile_dir(&self) -> Option<PathBuf> {
        lock(&self.profile_dir).clone()
    }

    pub fn inner(&self) -> &P {
        &self.inner
    }

    pub fn journal_handle(&self) -> &Arc<Journal> {
        &self.journal
    }

    pub fn sink(&self) -> &Arc<dyn JournalSink> {
        &self.sink
    }

    /// Where replay starts: the hydrated checkpoint's watermark. A checkpoint that makes no
    /// journal claim is usable only over an empty journal: otherwise nothing says which of
    /// the journal's batches it already holds, and replaying them could undo its writes.
    fn replay_start(&self) -> Result<JournalSeq, String> {
        if let Some(watermark) = self.inner.hydrated_watermark() {
            return Ok(watermark);
        }
        let page = self
            .sink
            .read_after(JournalSeq(0), 1)
            .map_err(|error| format!("journal replay: read the sink: {error}"))?;
        if page.head.0 == 0 && page.floor.0 == 0 && page.batches.is_empty() {
            Ok(JournalSeq(0))
        } else {
            Err(format!(
                "the hydrated checkpoint was taken without a journal and makes no claim about \
                 one, but the journal holds batches (head {}, floor {}): which of them the \
                 checkpoint already holds is unknown, so replay refuses",
                page.head.0, page.floor.0
            ))
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One seam record, as the journal will hold it.
enum Converted<'r> {
    Records(Vec<Record<'r>>),
    /// Not under the profile: not graph state.
    Outside,
    /// On disk, but the journal cannot hold it.
    Unjournaled(String),
}

fn relative(profile_dir: &Path, path: &Path) -> Result<Option<String>, String> {
    let Ok(rest) = path.strip_prefix(profile_dir) else {
        return Ok(None);
    };
    let Some(text) = rest.to_str() else {
        return Err(format!("{} is not UTF-8", path.display()));
    };
    check_relative(text).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Some(text.to_string()))
}

/// What the journal leaves out (`durable_plane::classes`): process-local files, local secrets,
/// and derived files (rebuilt on replay from what the journal does hold).
fn not_journaled(rel: &str) -> bool {
    !crate::durable_plane::classes::journaled(rel)
}

/// Inside a RocksDB store directory: a file write there bypasses the store's write-ahead log.
fn inside_store(rel: &str) -> bool {
    crate::durable_plane::object::layout::store_root(rel).is_some()
}

fn convert<'r>(profile_dir: &Path, record: &JournalRecord<'r>) -> Converted<'r> {
    let path = match *record {
        JournalRecord::Ydoc { room, .. } => room,
        JournalRecord::Ledger { dir, .. } => dir,
        JournalRecord::FilePut { path, .. }
        | JournalRecord::FileCopy { path, .. }
        | JournalRecord::FileAppend { path, .. }
        | JournalRecord::FileRemove { path }
        | JournalRecord::TreeRemove { path } => path,
    };
    let rel = match relative(profile_dir, path) {
        Ok(Some(rel)) => rel,
        Ok(None) => return Converted::Outside,
        Err(reason) => return Converted::Unjournaled(reason),
    };
    if !matches!(
        record,
        JournalRecord::Ledger { .. } | JournalRecord::Ydoc { .. }
    ) {
        if not_journaled(&rel) {
            return Converted::Outside;
        }
        if inside_store(&rel) {
            return Converted::Unjournaled(format!(
                "{rel} is inside a RocksDB store: a file write there bypasses the store's \
                 write-ahead log"
            ));
        }
    }
    match *record {
        JournalRecord::Ydoc { update, .. } => Converted::Records(vec![Record::Ydoc {
            room: Cow::Owned(rel),
            update: Cow::Borrowed(update),
        }]),
        JournalRecord::Ledger { origin, change, .. } => {
            let frames = match change {
                LedgerChange::Appended { frames, .. } | LedgerChange::Applied { frames } => frames,
            };
            Converted::Records(vec![Record::Ledger {
                dir: Cow::Owned(rel),
                origin: Cow::Owned(origin.to_string()),
                frames: Cow::Borrowed(frames),
            }])
        }
        // A room projection's document record travels without its derived fields
        // (`journal::document_record`); replay makes them again from its own Y.Doc state.
        JournalRecord::FilePut { path, bytes }
            if super::document_record::is_document_record(&rel)
                && crate::durable_plane::hooks::record_is_derived(path) =>
        {
            match super::document_record::strip_document_record(bytes) {
                Some(stripped) => Converted::Records(Record::put_owned(rel, stripped)),
                None => Converted::Records(Record::put(rel, bytes)),
            }
        }
        JournalRecord::FilePut { bytes, .. } => Converted::Records(Record::put(rel, bytes)),
        // A copy or a new link: what matters is the bytes the target now holds (replaying
        // "copy source" would copy whatever the source holds at replay time).
        JournalRecord::FileCopy { path, .. } => match std::fs::read(path) {
            Ok(bytes) => Converted::Records(Record::put_owned(rel, bytes)),
            Err(error) => {
                Converted::Unjournaled(format!("read {} after its copy: {error}", path.display()))
            }
        },
        JournalRecord::FileAppend { offset, bytes, .. } => {
            Converted::Records(vec![Record::write_at(rel, offset, bytes)])
        }
        JournalRecord::FileRemove { .. } => Converted::Records(vec![Record::remove(rel)]),
        JournalRecord::TreeRemove { .. } => Converted::Records(vec![Record::remove_tree(rel)]),
    }
}

impl<P: CheckpointLog> DurablePlane for JournaledPlane<P> {
    fn kind(&self) -> PlaneKind {
        self.inner.kind()
    }

    /// Hydrate onto a disk that is only a cache (see the module documentation): a
    /// non-empty profile is kept only when there is neither a checkpoint nor a journal
    /// batch, and is then owed a barrier at resume.
    fn hydrate(&self, profile_dir: &Path) -> Result<HydrateOutcome, String> {
        self.bind_profile(profile_dir);
        let page = self
            .sink
            .read_after(JournalSeq(0), 1)
            .map_err(|error| format!("hydrate: read the journal sink: {error}"))?;
        let journal_empty = page.head.0 == 0 && page.floor.0 == 0 && page.batches.is_empty();
        let outcome = self.inner.hydrate_onto_cache(profile_dir, journal_empty)?;
        *lock(&self.unbacked_profile) = outcome.mode == HydrateMode::WarmProfile;
        *lock(&self.pristine) = journal_empty && outcome.mode == HydrateMode::Fresh;
        Ok(outcome)
    }

    /// Replay the sink's batches above the hydrated checkpoint, then continue the journal's
    /// sequence above them. Run before `boot_write_epoch` is read (design section 4.4).
    fn replay(&self, profile_dir: &Path) -> Result<(), String> {
        self.bind_profile(profile_dir);
        self.inner.replay(profile_dir)?;
        let after = self.replay_start()?;
        let mut appliers = self.appliers.clone();
        if appliers.documents.is_none() {
            appliers.documents = *lock(&self.document_finisher);
        }
        let appliers = appliers.or_profile(profile_dir);
        let report = replay::replay(&*self.sink, after, &appliers, self.replay_page_bytes)
            .map_err(|error| format!("journal replay above {}: {error}", after.0))?;
        log::info!(
            "journal replayed {} records in {} batches above {} (head {}, floor {}; {} bytes, \
             {} documents)",
            report.records,
            report.batches,
            after.0,
            report.head.0,
            report.floor.0,
            report.effect_bytes,
            report.documents.len()
        );
        *lock(&self.replayed_documents) = report.documents.iter().cloned().collect();
        self.journal
            .resume(ResumePoint {
                head: report.head,
                floor: report.floor,
                checkpoint: after,
                uncovered_bytes: report.effect_bytes,
                uncovered_since_ms: report.oldest_effect_sealed_ms,
            })
            .map_err(|error| error.to_string())?;
        if std::mem::take(&mut *lock(&self.unbacked_profile)) {
            // The profile this process kept is on this disk only, like a bulk load: hold
            // every later batch until a checkpoint holds it (one is owed at once).
            let barrier = self
                .journal
                .ingest_barrier(None, None)
                .map_err(|error| error.to_string())?;
            log::warn!(
                "journal: the profile {} is the graph's only copy (no checkpoint, an empty \
                 journal); barrier {} holds every later write until the first checkpoint",
                profile_dir.display(),
                barrier.0
            );
        }
        Ok(())
    }

    /// Steps 1 to 3 of a checkpoint (see the module documentation): the journal cut, then
    /// the dirty rooms, then the inner plane's base. A journal that has stopped for good
    /// answers `Fenced`: nothing this process does can become durable any more.
    fn begin_checkpoint(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
    ) -> Result<CheckpointStart, String> {
        let rooms = lock(&self.rooms).clone().ok_or_else(|| {
            "checkpoint refused: this journaled plane has no rooms registered \
             (JournaledPlane::register_rooms), so it cannot flush typing that is still in \
             memory before the capture"
                .to_string()
        })?;
        // Read before the cut: a store change the journal does not carry that the capture could
        // hold moves it (`checkpoint` compares).
        let rewrites = self.store_rewrites.load(Ordering::SeqCst);
        let cut = match self.journal.checkpoint_cut() {
            Ok(cut) => cut,
            Err(JournalError::Failed(reason)) => {
                log::warn!("checkpoint refused before any work: the journal stopped: {reason}");
                return Ok(CheckpointStart::Fenced);
            }
            Err(error) => return Err(format!("checkpoint: the journal seal failed: {error}")),
        };
        let flushed = rooms.flush_dirty_rooms().map_err(|error| {
            format!(
                "checkpoint: the dirty rooms were not all flushed after the journal seal at {} \
                 ({error}); nothing was captured, the journal still holds everything",
                cut.sealed.0
            )
        })?;
        if flushed > 0 {
            log::debug!(
                "checkpoint: flushed {flushed} dirty rooms after the journal seal at {}",
                cut.sealed.0
            );
        }
        // A room evicted with journaled edits its sidecar never received (a failed flush, at
        // this checkpoint or before) leaves records whose effect is in no file: the checkpoint
        // claims only below the first of them, so the journal keeps them (see
        // `Journal::effect_lost`). Read after the flush, so an eviction during it counts.
        let bounded = self.journal.bounded_cut(cut);
        if bounded != cut {
            log::warn!(
                "checkpoint: claims the journal only through {} (sealed {}): a room was evicted \
                 with journaled edits its sidecar lacks; the journal keeps them for replay",
                bounded.sealed.0,
                cut.sealed.0
            );
        }
        *lock(&self.capture_guard) = Some(CaptureGuard {
            rewrites,
            watermark: bounded.sealed,
        });
        self.inner
            .begin_checkpoint_covering(profile_dir, trace, bounded)
    }

    fn abandon_checkpoint(&self, base: CheckpointBase) -> Result<(), String> {
        lock(&self.capture_guard).take();
        self.inner.abandon_checkpoint(base)
    }

    /// Steps 4 and 5: publish through the inner plane; once its pointer commit has
    /// succeeded for a checkpoint that claims a journal watermark (`Coverage::journal`, the
    /// `H0` of this attempt's cut), the journal learns of it: those records are durable,
    /// the sink may drop them, barriers below them are released. Nothing is truncated
    /// after a refused, failed or killed commit, or an `Unchanged` attempt (its base holds
    /// an older watermark). A commit without a journal watermark changes nothing here.
    fn checkpoint(
        &self,
        base: CheckpointBase,
        capture: Capture,
        trace: &FlushTrace,
    ) -> Result<CheckpointOutcome, String> {
        // A store change the journal does not carry (a bulk load's ingest, an oversized batch)
        // may be in this capture. Replaying a store's batches from before such a change over a
        // capture that holds it would undo part of it (`oxigraph-tap-experiment.md` case I), so
        // the capture is published only if every such change it could hold began before the
        // cut and has its barrier at or below the watermark claimed: then every batch of that
        // store from before the change lies at or below the watermark and is never replayed.
        let guard = lock(&self.capture_guard).take();
        if let Some(guard) = guard {
            let now = self.store_rewrites.load(Ordering::SeqCst);
            let barrier = self.journal.barrier_above(guard.watermark);
            if now != guard.rewrites || barrier.is_some() {
                drop(capture);
                self.inner.abandon_checkpoint(base)?;
                return Err(format!(
                    "{CHECKPOINT_RACED_STORE_REWRITE} (store changes counted {} at the cut, {now} \
                     now; first uncovered barrier above the watermark {}: {:?})",
                    guard.rewrites,
                    guard.watermark.0,
                    barrier.map(|seq| seq.0)
                ));
            }
        }
        let outcome = self.inner.checkpoint(base, capture, trace)?;
        if let CheckpointOutcome::Published(commit) = &outcome {
            if let Some(watermark) = commit.covers.journal {
                self.journal
                    .checkpoint_committed(watermark)
                    .map_err(|error| {
                        format!("journal after checkpoint {}: {error}", watermark.0)
                    })?;
            }
        }
        Ok(outcome)
    }

    fn journal(&self, records: &[JournalRecord<'_>]) -> Result<Option<JournalSeq>, String> {
        let profile_dir = lock(&self.profile_dir).clone().ok_or_else(|| {
            "journal: this plane has not hydrated a profile yet, so it cannot tell which \
             writes are graph state"
                .to_string()
        })?;
        let mut converted = Vec::with_capacity(records.len());
        for record in records {
            match convert(&profile_dir, record) {
                Converted::Records(mut more) => converted.append(&mut more),
                Converted::Outside => {}
                Converted::Unjournaled(reason) => {
                    // The effect is on disk and the journal cannot hold it: like a bulk
                    // load, nothing after it may be relied on until a checkpoint covers it.
                    log::warn!("journal: {reason}; an ingest barrier stands in for the write");
                    return self
                        .journal
                        .ingest_barrier(None, None)
                        .map(Some)
                        .map_err(|error| error.to_string());
                }
            }
        }
        self.journal
            .append(&converted)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    fn durable(&self, seq: JournalSeq) -> DurableWait {
        self.journal.durable(seq)
    }

    fn seal_and_ship(&self) -> Result<(), String> {
        self.journal
            .seal_and_ship(self.seal_timeout)
            .map_err(|error| error.to_string())
    }

    /// The barrier names the store (profile-relative) when the seam knows it; it holds every
    /// later batch whatever the store.
    fn ingest_barrier(
        &self,
        store: Option<&Path>,
        ingest_epoch: Option<u64>,
    ) -> Result<Option<JournalSeq>, String> {
        let profile_dir = lock(&self.profile_dir).clone();
        let rel = match (store, profile_dir) {
            (Some(store), Some(profile_dir)) => relative(&profile_dir, store).ok().flatten(),
            _ => None,
        };
        self.journal
            .ingest_barrier(rel.as_deref(), ingest_epoch)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    fn fetch_cold(&self, path: &Path) -> Result<ColdFetch, String> {
        self.inner.fetch_cold(path)
    }

    fn cold_delete(&self, path: &Path) -> Result<(), String> {
        self.inner.cold_delete(path)
    }

    fn materialize(&self, prefix: &Path) -> Result<(), String> {
        self.inner.materialize(prefix)
    }
}

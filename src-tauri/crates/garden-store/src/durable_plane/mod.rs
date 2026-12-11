//! The durable plane: where a cell's state survives the machine it runs on.
//!
//! A gardend process writes its profile to local disk. Whether that disk is
//! the durable ground or only a cache depends on where the process runs, and
//! [`DurablePlane`] is the one seam between the engine and that answer
//! (cloud-4 `design/storage.md` section 5; `docs/durable-plane.md` is the
//! one-page version). Three planes are designed:
//!
//! * [`NoPlane`]: the desktop app, `gardend serve`, and a cell started
//!   without `GARDEN_DURABLE_DIR`. The local profile is the durable ground;
//!   every operation is a no-op and nothing is ever checkpointed.
//! * [`LocalSnapshotPlane`]: today's `CURRENT` pointer and immutable `snap-*`
//!   directories under `GARDEN_DURABLE_DIR`, used by today's hosted cells.
//!   Its behaviour is exactly the code it replaced; the U8 write lease
//!   (`cell_lease`, Gates A, B and C) and `boot_repair` belong to it.
//! * [`joined::JoinedPlane`]: the cloud-4 plane, content-addressed checkpoints
//!   in object storage ([`object::ObjectPlane`]) joined with the per-graph write
//!   journal off the machine (`crate::journal`), wired from one configuration
//!   so both halves carry the same fence. Selected by `GARDEN_STORAGE=object`
//!   with its own variables (`docs/durable-plane.md`, "Environment"); an
//!   incomplete configuration fails at boot with
//!   [`PlaneSelectionError::ObjectConfig`]. The object plane alone (no journal)
//!   remains as [`PlaneSelection::ObjectCheckpointOnly`], which nothing in the
//!   environment selects.
//!
//! # A checkpoint, as the source does it
//!
//! The capture (gate, epoch watermarks, coherent copy into local staging)
//! stays in `cell_durability`; a plane publishes what was captured. One
//! attempt runs, under the process flush serializer:
//!
//! 1. [`DurablePlane::begin_checkpoint`]: the plane's admission check (the
//!    lease's Gate A on the snapshot plane) and the [`CheckpointBase`] the
//!    capture diffs against;
//! 2. `cell_durability::capture_profile`: the lifecycle and flush gates, a
//!    RocksDB checkpoint of every dirty open store, and the hard-link freeze
//!    of the rest of the profile, all into local staging;
//! 3. [`DurablePlane::checkpoint`]: publication. On the snapshot plane that
//!    is the ship walk, the dirty-skip decision, the completeness check,
//!    Gate B, the rename and `CURRENT`, Gate C, and the prune. The plane calls
//!    [`Capture::mark_visible`] the instant the checkpoint can be read back
//!    and [`Capture::acknowledge_committed`] once it is committed, before any
//!    older checkpoint is retired.
//!
//! # Deviations from the design's signatures, and why
//!
//! The design names `hydrate`, `checkpoint(capture) -> Commit`,
//! `journal(records)`, `durable(seq)`, `fetch_cold(path)`, `cold_delete(path)`
//! and `materialize(prefix)`. Checked against the call sites:
//!
//! 1. **`checkpoint` is two calls, and returns an outcome, not a `Commit`.**
//!    The capture depends on the plane's newest checkpoint: a clean open store
//!    is left out of the capture and carried forward from that checkpoint,
//!    the hydrated-clean proof compares paths inside it, and the staging name
//!    and the sequence come from it. The lease's Gate A also refuses before
//!    any capture work. So the plane speaks first ([`begin_checkpoint`]) and
//!    publishes second ([`checkpoint`]). A publication can also end without a
//!    commit: the dirty-skip decision (`ConfirmedClean`) is made after the
//!    ship walk by comparing with the base, and Gates B and C can fence. The
//!    result is a [`CheckpointOutcome`], of which [`Commit`] is one arm.
//! 2. **The plane calls back into the capture.** Two watermarks move inside
//!    the plane's sequence, not after it: the plane-visible epoch when the
//!    snapshot becomes readable (before Gate C), and the per-store backup
//!    acknowledgements after Gate C and before the prune. Hence
//!    [`Capture::mark_visible`] and [`Capture::acknowledge_committed`].
//! 3. **[`abandon_checkpoint`] is added**: a capture that defers (write paths
//!    hold the gate past the wait) must release what `begin_checkpoint`
//!    reserved.
//! 4. **`replay` is added beside `hydrate`.** `boot_write_epoch` must be read
//!    after replay and before serving (design section 4.4 step 5), so replay
//!    is its own step. It is a no-op on both existing planes.
//! 5. **`hydrate` keeps today's [`HydrateOutcome`]** and must bracket its copy
//!    with the hydrated-clean proof (`cell_durability::begin_profile_hydration`
//!    and `finish_profile_hydration`) so the first checkpoint does not back up
//!    clean stores. The proof is keyed on a directory path; a plane without a
//!    directory form gives `CheckpointBase::previous = None`, which makes every
//!    store dirty on the first checkpoint (correct, and costly).
//! 6. **`journal` takes borrowed [`JournalRecord`]s** built from what each
//!    write site already holds, and returns `Option<JournalSeq>`: `None` means
//!    the plane keeps no journal.
//! 7. **`durable` returns a boxed future** ([`DurableWait`]): reply paths are
//!    async, the trait must stay object-safe, and no dependency is added. It
//!    resolves to [`DurableAck::NoJournal`] on a plane without a journal, so a
//!    reply keeps today's watermark verdict.
//! 8. **[`seal_and_ship`] is added** for the stop sequence (design section
//!    4.3, "seal and ship the journal"): a blocking whole-journal barrier for
//!    the final checkpoint's blocking thread, where a per-reply future is the
//!    wrong shape.
//! 9. **[`ingest_barrier`] is added** (`design/oxigraph-wal.md` section 3.3):
//!    a bulk load bypasses RocksDB's write-ahead log, so after one the journal
//!    must hold that store's later batches until a checkpoint covering the
//!    load commits.
//! 10. **`S_c` is a write epoch today, not a RocksDB sequence.** Oxigraph
//!     0.5.9's C checkpoint call drops `sequence_number_ptr` and `Store` has
//!     no sequence accessor (`oxigraph-wal.md` section 1.4). The capture
//!     reports per backed-up store the write epoch the checkpoint covers
//!     (gardend's own counter, which is what replay must key on anyway, F4)
//!     and an empty `rocks_sequence` that row 9 fills with a read taken
//!     before `Store::backup`.
//! 11. The lease's stuck-flush witness (`LeaseFlushMarker`) stays in the
//!     flush funnel, not the plane: it must span the import-defer check and
//!     the capture exactly as before. It does nothing without a lease.
//! 12. An unknown `GARDEN_STORAGE` value fails closed: a misspelt `object` on
//!     an ephemeral disk must not run silently without a plane.
//!
//! [`begin_checkpoint`]: DurablePlane::begin_checkpoint
//! [`checkpoint`]: DurablePlane::checkpoint
//! [`abandon_checkpoint`]: DurablePlane::abandon_checkpoint
//! [`seal_and_ship`]: DurablePlane::seal_and_ship
//! [`ingest_barrier`]: DurablePlane::ingest_barrier

// The desktop build compiles the seam but never selects a plane at boot.
#![cfg_attr(feature = "desktop", allow(dead_code))]

pub mod checkpoint;
pub mod classes;
pub mod cold;
pub mod hooks;
pub mod joined;
pub mod object;
pub mod store_tap;
#[cfg(test)]
mod store_tap_tests;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Instant;

pub use crate::cell_durability::local_snapshot::LocalSnapshotPlane;
use crate::cell_durability::{
    Capture, FlushAttemptOutcome, FlushOutcome, HydrateMode, HydrateOutcome,
};
use crate::cell_durability_trace::{FlushTrace, FlushTrigger};

/// The environment variable that selects a plane other than the one
/// `GARDEN_DURABLE_DIR` implies.
pub const STORAGE_ENV: &str = "GARDEN_STORAGE";

/// Which durable plane a process runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaneKind {
    /// The local profile is the durable ground.
    None,
    /// `CURRENT` and `snap-*` directories under `GARDEN_DURABLE_DIR`.
    LocalSnapshot,
    /// Manifests and chunks in object storage plus a journal (cloud-4).
    Object,
}

impl PlaneKind {
    /// The plane's short name, as logs and `GARDEN_STORAGE` spell it.
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::LocalSnapshot => "snapshot",
            Self::Object => "object",
        }
    }
}

/// gardend's own journal counter (design section 3.1): one value per journal
/// record, in local write order. Never a RocksDB sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))] // issued by the journal (storage.md section 5 row 4)
pub struct JournalSeq(pub u64);

/// What a checkpoint learns from the journal before its capture (design
/// section 4.2 step 1), from `Journal::checkpoint_cut`.
///
/// "No journal position" is spelt `Option<JournalCut>` (and, in a manifest or
/// a pointer record, `journal_watermark: None`): the plane that took the
/// checkpoint has no journal, so the checkpoint makes no claim about one. A
/// journal that has issued nothing still has a position, `JournalSeq(0)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalCut {
    /// `H0`: the last sequence issued, now sealed. Every record at or below it
    /// had its local effect applied before it was appended, so a capture taken
    /// after the cut (and after the dirty rooms are flushed) holds them all, and
    /// may claim `journal_watermark = H0`.
    pub sealed: JournalSeq,
    /// The last sequence at or below `sealed` whose record changed the disk
    /// (anything but the checkpoint marker the journal sequences after each
    /// commit). A base whose watermark is at or above it already holds every
    /// effect of the cut: an unchanged capture over it is `Unchanged`.
    pub effects: JournalSeq,
}

/// The rooms whose edits can be applied in memory before they reach their
/// sidecar: a deferred websocket frame is journaled when it is applied in
/// memory, and only the room's group commit (or a flush) writes it. A
/// journaled checkpoint flushes them after the journal seal and before the
/// capture (design section 4.2 step 2); otherwise it could claim, and then
/// truncate, a record whose effect was only in memory.
pub trait DirtyRooms: Send + Sync {
    /// Write every dirty room to its sidecar. An error means some room's
    /// state did not reach its file, and the checkpoint must not proceed.
    /// Returns how many rooms were written.
    fn flush_dirty_rooms(&self) -> Result<usize, String>;
}

/// A process that hosts no websocket rooms (tools, tests of the plane alone).
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))] // gardend registers its app's rooms
pub struct NoRooms;

impl DirtyRooms for NoRooms {
    fn flush_dirty_rooms(&self) -> Result<usize, String> {
        Ok(0)
    }
}

/// One durable write as a journal would record it (design section 3.1),
/// borrowed from what the write site already holds, so building one costs
/// nothing. Handed to [`hooks::journal`] after the write's local effect.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // the payloads are read by the journal (storage.md section 5 rows 4-7)
pub enum JournalRecord<'a> {
    /// A yrs v1 update applied to the room whose sidecar is `room` (row 5).
    Ydoc { room: &'a Path, update: &'a [u8] },
    /// Frames of one ledger stream, appended here or applied from a peer (row 6).
    /// `dir` is the ledger's directory (`graphs/{g}/ledger/{vocab}`), whose
    /// `{origin}.log` holds the stream.
    Ledger {
        dir: &'a Path,
        vocab: &'a str,
        origin: &'a str,
        change: LedgerChange<'a>,
    },
    /// A file written whole by temp file and rename (row 7).
    FilePut { path: &'a Path, bytes: &'a [u8] },
    /// A file made a copy of, or a new link to, `source` (row 7).
    FileCopy { source: &'a Path, path: &'a Path },
    /// Bytes appended to a file in place, landed at `offset` (row 7).
    FileAppend {
        path: &'a Path,
        offset: u64,
        bytes: &'a [u8],
    },
    /// A file removed (row 7).
    FileRemove { path: &'a Path },
    /// A directory tree removed (row 7).
    TreeRemove { path: &'a Path },
}

impl JournalRecord<'_> {
    /// The path the record is about, which decides the plane it reaches: the
    /// room's sidecar, the ledger's directory, or the file.
    pub fn path(&self) -> &Path {
        match self {
            Self::Ydoc { room, .. } => room,
            Self::Ledger { dir, .. } => dir,
            Self::FilePut { path, .. }
            | Self::FileCopy { path, .. }
            | Self::FileAppend { path, .. }
            | Self::FileRemove { path }
            | Self::TreeRemove { path } => path,
        }
    }
}

/// What changed in a ledger stream (row 6).
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // read by the journal (storage.md section 5 row 6)
pub enum LedgerChange<'a> {
    /// This cell appended the frame at `seq`, stored at `offset` in its stream.
    /// `frames` is the stream's previous tip frame (when the stream held one)
    /// followed by the new frame, garden-ledger encoding: `Ledger::apply`
    /// needs a one-frame overlap with what a stream already holds, so replay
    /// hands it exactly what a peer's sync would.
    Appended {
        seq: u64,
        offset: u64,
        frames: &'a [u8],
    },
    /// A peer's frames (garden-ledger frame encoding) that added at least one
    /// new frame.
    Applied { frames: &'a [u8] },
}

/// What a reply learns from [`DurablePlane::durable`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // `Committed` and `Failed` are the journal's answers (storage.md section 5 rows 4 and 10)
pub enum DurableAck {
    /// The plane keeps no journal: the reply's verdict comes from the snapshot
    /// watermarks (or the local disk), exactly as before the seam.
    NoJournal,
    /// The journal batch holding the sequence has committed off the machine.
    Committed,
    /// The batch cannot commit (unreachable, or the epoch was refused): the
    /// write must not be acknowledged as durable.
    Failed(String),
}

/// The future a reply awaits for [`DurablePlane::durable`].
pub type DurableWait = Pin<Box<dyn Future<Output = DurableAck> + Send>>;

/// Where a file's bytes are, for [`DurablePlane::fetch_cold`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColdFetch {
    /// On the local disk. Every file is, on both existing planes.
    Resident,
}

/// What a plane hands the capture before it runs.
#[derive(Debug)]
pub struct CheckpointBase {
    /// The sequence this attempt publishes under if it publishes.
    pub sequence: u64,
    /// A name unique to this attempt. The capture stages under
    /// `.{staging_label}.staging` beside the profile; the snapshot plane also
    /// names its build directory with it.
    pub staging_label: String,
    /// The directory form of the plane's newest checkpoint, if it has one.
    /// The clean-store rule and the hydrated-clean proof compare paths inside
    /// it; `None` makes every open store dirty.
    pub previous: Option<PathBuf>,
    /// When the attempt passed admission, for the plane's own log lines.
    pub started: Instant,
}

impl CheckpointBase {
    /// Where the base checkpoint holds the store whose directory is `rel`
    /// under the profile.
    pub fn previous_store(&self, rel: &Path) -> Option<PathBuf> {
        self.previous.as_ref().map(|previous| previous.join(rel))
    }
}

/// The plane's answer to [`DurablePlane::begin_checkpoint`].
#[derive(Debug)]
pub enum CheckpointStart {
    /// Capture against this base.
    Ready(CheckpointBase),
    /// The plane refused before any work (the lease's Gate A, enforce mode).
    Fenced,
}

/// What a checkpoint covers. On the snapshot plane `journal` is always
/// `None`; the journal lane sets it to the last sealed batch `H0` (design
/// section 4.2 step 1), and a commit may then truncate the journal to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    /// Every Garden write whose completion mark landed at or before this
    /// write epoch is in the checkpoint.
    pub write_epoch: u64,
    /// Every journal batch at or below this sequence is in the checkpoint.
    pub journal: Option<JournalSeq>,
}

/// A committed checkpoint.
#[derive(Debug, Clone)]
pub struct Commit {
    pub outcome: FlushOutcome,
    pub covers: Coverage,
}

/// How a publication ended.
#[derive(Debug)]
pub enum CheckpointOutcome {
    /// A new checkpoint is the plane's current one.
    Published(Commit),
    /// The full dirty computation found the base already holds everything
    /// (`FlushAttemptOutcome::ConfirmedClean`).
    Unchanged,
    /// The plane refused during publication (Gate B before the checkpoint
    /// became visible, Gate C after); `FlushOutcome` is what the attempt
    /// reports.
    Fenced(FlushOutcome),
}

/// The seam between the engine and where its state survives. See the module
/// documentation for the protocol and for each operation's origin.
pub trait DurablePlane: Send + Sync {
    fn kind(&self) -> PlaneKind;

    /// Boot: make `profile_dir` hold the plane's newest durable state.
    fn hydrate(&self, profile_dir: &Path) -> Result<HydrateOutcome, String>;

    /// Boot, after `hydrate`: replay what the plane holds above the
    /// checkpoint it hydrated (design section 4.4 step 4).
    fn replay(&self, profile_dir: &Path) -> Result<(), String>;

    /// Admission and base for one checkpoint attempt (see the module docs).
    fn begin_checkpoint(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
    ) -> Result<CheckpointStart, String>;

    /// Release what `begin_checkpoint` reserved when the capture deferred.
    fn abandon_checkpoint(&self, base: CheckpointBase) -> Result<(), String>;

    /// Publish a capture taken against `base`.
    fn checkpoint(
        &self,
        base: CheckpointBase,
        capture: Capture,
        trace: &FlushTrace,
    ) -> Result<CheckpointOutcome, String>;

    /// Record writes, after their local effect, in local order. `Ok(None)`:
    /// this plane keeps no journal.
    fn journal(&self, records: &[JournalRecord<'_>]) -> Result<Option<JournalSeq>, String>;

    /// Resolves once the journal batch holding `seq` has committed.
    fn durable(&self, seq: JournalSeq) -> DurableWait;

    /// Stop: seal the open batch and wait until every batch has committed.
    fn seal_and_ship(&self) -> Result<(), String>;

    /// After a write that reached the disk without a record: a bulk load into
    /// the store at `store` (its directory, when known), which bypasses
    /// RocksDB's WAL, at the store's `ingest_epoch` when it has one. Returns
    /// the barrier's sequence on a plane with a journal (`None` otherwise): a
    /// strict operation replies once a checkpoint covers it.
    fn ingest_barrier(
        &self,
        store: Option<&Path>,
        ingest_epoch: Option<u64>,
    ) -> Result<Option<JournalSeq>, String>;

    /// Make a cold file resident before it is read (design section 2.2).
    /// Engine code reaches it through `cold::ensure_resident`.
    #[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))] // the seam calls the object plane's directly
    fn fetch_cold(&self, path: &Path) -> Result<ColdFetch, String>;

    /// Record that a cold file, or every cold file under a directory, was
    /// deleted (design section 2.2 row 5). Engine code reaches it through
    /// `cold::removed`.
    #[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))] // the seam calls the object plane's directly
    fn cold_delete(&self, path: &Path) -> Result<(), String>;

    /// Make every cold file under `prefix` resident (design section 2.2 row 8).
    /// Engine code reaches it through `cold::materialize`.
    #[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))] // the seam calls the object plane's directly
    fn materialize(&self, prefix: &Path) -> Result<(), String>;
}

const NO_PLANE_CHECKPOINT: &str =
    "no durable plane is configured: the local profile is the durable ground";

/// No durable plane: the local profile is the durable ground. Nothing is
/// hydrated, replayed, journaled or checkpointed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoPlane;

impl DurablePlane for NoPlane {
    fn kind(&self) -> PlaneKind {
        PlaneKind::None
    }

    /// The answer gardend gave before the seam when no durable dir was set.
    fn hydrate(&self, _profile_dir: &Path) -> Result<HydrateOutcome, String> {
        Ok(HydrateOutcome {
            mode: HydrateMode::Fresh,
            snapshot_id: None,
            hydrated_bytes: None,
        })
    }

    fn replay(&self, _profile_dir: &Path) -> Result<(), String> {
        Ok(())
    }

    fn begin_checkpoint(
        &self,
        _profile_dir: &Path,
        _trace: &FlushTrace,
    ) -> Result<CheckpointStart, String> {
        Err(NO_PLANE_CHECKPOINT.to_string())
    }

    fn abandon_checkpoint(&self, _base: CheckpointBase) -> Result<(), String> {
        Ok(())
    }

    fn checkpoint(
        &self,
        _base: CheckpointBase,
        _capture: Capture,
        _trace: &FlushTrace,
    ) -> Result<CheckpointOutcome, String> {
        Err(NO_PLANE_CHECKPOINT.to_string())
    }

    fn journal(&self, _records: &[JournalRecord<'_>]) -> Result<Option<JournalSeq>, String> {
        Ok(None)
    }

    fn durable(&self, _seq: JournalSeq) -> DurableWait {
        Box::pin(std::future::ready(DurableAck::NoJournal))
    }

    fn seal_and_ship(&self) -> Result<(), String> {
        Ok(())
    }

    fn ingest_barrier(
        &self,
        _store: Option<&Path>,
        _ingest_epoch: Option<u64>,
    ) -> Result<Option<JournalSeq>, String> {
        Ok(None)
    }

    fn fetch_cold(&self, _path: &Path) -> Result<ColdFetch, String> {
        Ok(ColdFetch::Resident)
    }

    fn cold_delete(&self, _path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn materialize(&self, _prefix: &Path) -> Result<(), String> {
        Ok(())
    }
}

/// The plane `GARDEN_STORAGE` and `GARDEN_DURABLE_DIR` select (design
/// section 5): the handle the headless process boots and stops through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaneSelection {
    /// No durable plane: the local profile is the durable ground.
    None,
    /// Today's snapshot plane under `durable_dir`.
    LocalSnapshot { durable_dir: PathBuf },
    /// `GARDEN_STORAGE=object` (cloud-4): object checkpoints joined with the
    /// write journal, configured from the environment.
    Object(joined::JoinedPlane),
    /// The object plane alone, checkpoint-only: a write is durable once a
    /// committed checkpoint covers its epoch, as on the snapshot plane. Nothing
    /// in the environment selects it; it is the pilot's fallback, should one
    /// ever be wanted, and what the object plane's own tests boot through.
    ObjectCheckpointOnly(object::ObjectPlane),
}

/// Why a journaled plane's journal stopped for good ([`PlaneSelection::journal_stopped`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalStop {
    /// The sink refused this process's fence: a successor holds the graph.
    pub fenced: bool,
    pub reason: String,
}

/// Why no plane could be selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaneSelectionError {
    /// `GARDEN_STORAGE=object`, but the object plane's configuration is
    /// missing, malformed, or mixed with `GARDEN_DURABLE_DIR`.
    ObjectConfig(String),
    /// `GARDEN_STORAGE` holds a value this gardend does not know.
    UnknownStorage(String),
}

impl std::fmt::Display for PlaneSelectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ObjectConfig(reason) => write!(
                formatter,
                "{STORAGE_ENV}=object selects the object durable plane, but {reason} \
                 (docs/object-plane.md)"
            ),
            Self::UnknownStorage(value) => write!(
                formatter,
                "{STORAGE_ENV}={value:?} names no durable plane this gardend knows; leave it \
                 unset (GARDEN_DURABLE_DIR then selects the snapshot plane, or none)"
            ),
        }
    }
}

impl std::error::Error for PlaneSelectionError {}

/// Select a plane from a `GARDEN_STORAGE` value and the durable dir.
///
/// Unset or blank `storage` keeps the selection gardend always made:
/// `durable_dir` present means the snapshot plane, absent means none.
/// `object` names the joined object plane, configured from its own
/// environment variables (`docs/durable-plane.md`, "Environment"); opening it
/// opens the journal sink and, when the pointer and the sink are local files,
/// admits this process's epoch in both (the authority's act). It refuses
/// `durable_dir` (gardend's periodic flush still follows that variable, and
/// would publish to the snapshot plane beside it).
/// Anything else is refused, so a misspelling cannot run a cell without a
/// plane.
pub fn select_plane(
    storage: Option<&str>,
    durable_dir: Option<&Path>,
) -> Result<PlaneSelection, PlaneSelectionError> {
    select_plane_with(storage, durable_dir, |name| std::env::var(name).ok())
}

/// [`select_plane`] with the object plane's variables read through `lookup`
/// (an environment).
pub fn select_plane_with(
    storage: Option<&str>,
    durable_dir: Option<&Path>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<PlaneSelection, PlaneSelectionError> {
    match storage.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(match durable_dir {
            Some(durable_dir) => PlaneSelection::LocalSnapshot {
                durable_dir: durable_dir.to_path_buf(),
            },
            None => PlaneSelection::None,
        }),
        Some("object") => match durable_dir {
            Some(_) => Err(PlaneSelectionError::ObjectConfig(
                "GARDEN_DURABLE_DIR is also set; the object plane does not use it, unset it".into(),
            )),
            None => joined::JoinedConfig::from_lookup(lookup)
                .and_then(joined::JoinedPlane::open)
                .map(PlaneSelection::Object)
                .map_err(PlaneSelectionError::ObjectConfig),
        },
        Some(other) => Err(PlaneSelectionError::UnknownStorage(other.to_string())),
    }
}

/// [`select_plane`] with `GARDEN_STORAGE` read from the environment.
pub fn select_plane_from_env(
    durable_dir: Option<&Path>,
) -> Result<PlaneSelection, PlaneSelectionError> {
    let storage = std::env::var(STORAGE_ENV).ok();
    select_plane(storage.as_deref(), durable_dir)
}

impl PlaneSelection {
    pub fn kind(&self) -> PlaneKind {
        self.plane().kind()
    }

    pub fn plane(&self) -> Box<dyn DurablePlane> {
        match self {
            Self::None => Box::new(NoPlane),
            Self::LocalSnapshot { durable_dir } => {
                Box::new(LocalSnapshotPlane::new(durable_dir.clone()))
            }
            Self::Object(plane) => Box::new(plane.clone()),
            Self::ObjectCheckpointOnly(plane) => Box::new(plane.clone()),
        }
    }

    /// Give a journaled plane the rooms its checkpoints flush between the
    /// journal seal and the capture. Until this is called a journaled plane
    /// refuses to checkpoint; the other planes keep no journal and ignore it.
    pub fn register_rooms(&self, rooms: std::sync::Arc<dyn DirtyRooms>) {
        if let Self::Object(plane) = self {
            plane.register_rooms(rooms);
        }
    }

    /// Give a journaled plane what its replay hands each document record it wrote to: the
    /// engine's `journal::derive::finish_document_record`, which makes a record the journal
    /// carried stripped whole again and the files derived from every record true again. The
    /// store cannot name it (it needs the engine's projection), so whoever selects a plane gives
    /// it here, before boot: the engine's `headless::durability::select_plane*` do. Without it,
    /// replay refuses a stripped record (`journal::replay::ProfileFiles`). The other planes
    /// replay no journal and ignore it.
    pub fn with_document_finisher(
        self,
        finisher: crate::journal::replay::DocumentFinisher,
    ) -> Self {
        if let Self::Object(plane) = &self {
            plane.set_document_finisher(finisher);
        }
        self
    }

    /// Boot (design section 4.4 steps 3 and 4): hydrate `profile_dir` from
    /// the plane, then replay. The caller reads `boot_write_epoch` after this
    /// returns and before anything can write.
    ///
    /// A journaled plane is then activated for `profile_dir`: from here every
    /// write hook under it journals (`hooks`), so nothing setup writes is
    /// missed. The other planes keep no journal and activate nothing.
    pub fn hydrate_and_replay(&self, profile_dir: &Path) -> Result<HydrateOutcome, String> {
        let outcome = boot_sequence(&*self.plane(), profile_dir)?;
        if let Self::Object(plane) = self {
            plane.activate_hooks(profile_dir);
        }
        Ok(outcome)
    }

    /// Resolves once this plane's journal has stopped for good: the sink refused this
    /// process's fence (`fenced`: a successor holds the graph), or refused a batch in a way
    /// no retry can mend. From then on every write's reply is an error and nothing more can
    /// become durable, so gardend exits (code 4 when fenced, 5 otherwise) and its supervisor
    /// starts a successor. Never resolves on a plane without a journal.
    pub async fn journal_stopped(&self) -> JournalStop {
        let Self::Object(plane) = self else {
            return std::future::pending().await;
        };
        let mut status = plane.journal_handle().subscribe();
        loop {
            {
                let now = status.borrow_and_update();
                if let Some(reason) = &now.failure {
                    return JournalStop {
                        fenced: now.fenced,
                        reason: reason.clone(),
                    };
                }
            }
            if status.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    /// The graph this cell was started for, when its boot found nothing of it: the object
    /// plane hydrated no checkpoint and replayed an empty journal. `None` on every other plane
    /// and boot.
    pub fn pristine_cell_graph(&self) -> Option<String> {
        match self {
            Self::Object(plane) if plane.boot_was_pristine() => {
                Some(plane.config().object.graph.graph_id.clone())
            }
            _ => None,
        }
    }

    /// Stop (design section 4.3): after the drain and the dirty-room flush,
    /// seal and ship the journal, then run the forced final checkpoint.
    pub fn final_checkpoint(
        &self,
        profile_dir: &Path,
        trigger: FlushTrigger,
    ) -> Result<(FlushOutcome, FlushAttemptOutcome), String> {
        stop_sequence(&*self.plane(), profile_dir, trigger)
    }
}

/// The boot order every plane follows: hydrate, then replay. The cell's phase
/// (`cell_boot`, read by `/health` on an object cell) follows them.
pub fn boot_sequence(
    plane: &dyn DurablePlane,
    profile_dir: &Path,
) -> Result<HydrateOutcome, String> {
    hooks::witness(|| hooks::HookEvent::Hydrate);
    crate::cell_boot::enter(crate::cell_boot::CellPhase::Hydrate);
    let outcome = plane.hydrate(profile_dir)?;
    // Replay the journal batches in (W, head] onto the hydrated profile (the
    // joined plane); a no-op on the planes without a journal.
    hooks::witness(|| hooks::HookEvent::Replay);
    crate::cell_boot::enter(crate::cell_boot::CellPhase::Replay);
    plane.replay(profile_dir)?;
    crate::cell_boot::enter(crate::cell_boot::CellPhase::Setup);
    Ok(outcome)
}

/// The stop order every plane follows: seal and ship, then the final
/// checkpoint, forced.
pub fn stop_sequence(
    plane: &dyn DurablePlane,
    profile_dir: &Path,
    trigger: FlushTrigger,
) -> Result<(FlushOutcome, FlushAttemptOutcome), String> {
    // Storage design section 5 rows 4 and 13 fill this: after it, every
    // acknowledged write is off the machine (section 4.3). A no-op on both
    // planes that exist.
    hooks::witness(|| hooks::HookEvent::SealJournal);
    plane.seal_and_ship()?;
    crate::cell_durability::checkpoint_forced_through(plane, profile_dir, trigger)
}

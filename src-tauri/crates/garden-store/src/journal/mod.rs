//! The write journal (cloud-4 storage design, section 3 and section 5 row 4;
//! `docs/journal.md` is the protocol document).
//!
//! On a cloud cell the local disk disappears whenever the cell sleeps, so a confirmed
//! write must already be stored somewhere else. The journal records every durable write
//! in the order the local disk saw it, ships sealed batches to a durable sink (the graph's
//! Durable Object, or a local file), tells callers when a given write is durable, and
//! replays on boot. A checkpoint only shortens the replay.
//!
//! # Pieces
//!
//! * [`record`]: the record kinds and their encoding on the garden-ledger frame codec.
//! * [`Journal`]: the sequencer and the handle the write path uses: [`Journal::append`],
//!   [`Journal::durable`], [`Journal::ingest_barrier`], the checkpoint pair
//!   [`Journal::seal_for_checkpoint`] / [`Journal::checkpoint_committed`], and the
//!   signals ([`Journal::status`], [`Journal::subscribe`], [`Journal::admission`]).
//! * [`shipper`]: one thread per journal that seals and appends batches.
//! * [`sink`]: the [`sink::JournalSink`] trait; [`file_sink::FileSink`] and
//!   [`http_sink::HttpSink`] implement it.
//! * [`replay`]: boot-time replay through per-kind appliers.
//! * [`plane`]: [`plane::JournaledPlane`], the `DurablePlane` adapter for a plane with a
//!   sink.
//!
//! # Why a prefix of the sequence is a state a local disk could have been left in
//!
//! 1. *Effect, then log.* Every write site appends its records after its local effect and
//!    before anything that depends on the effect can be observed by another writer: the
//!    reply, the broadcast, the release of the lock that orders the path.
//! 2. *One total order.* Sequence numbers are issued under one mutex, so the sequence is
//!    a total order of records. If write A's effect happens before write B's (the same
//!    thread, or B learned of A through a lock, a channel or a reply), then A's record was
//!    appended before B's effect (rule 1) and B's record after it, so `seq(A) < seq(B)`.
//!    The sequence is a linearization consistent with happens-before.
//! 3. *Per-path order is the disk's order.* Writes to one path, or one RocksDB store, are
//!    serialized by their writer with the effect and the append under the same lock (the
//!    room's authority lock, the ledger's mutex, the store's write lock around the tap).
//!    So for each path the sequence order is the order the disk applied them.
//! 4. A prefix of a linearization consistent with happens-before is a consistent cut:
//!    every write in it has all of its causal predecessors in it. Two writes the prefix
//!    orders arbitrarily were concurrent and on different paths, and a power cut could
//!    leave the disk holding either one without the other, because nothing ordered them.
//! 5. A batch is a contiguous range of the sequence that commits whole, and a sink
//!    accepts a batch only at `max(head, floor) + 1`. The floor is the watermark of the
//!    newest committed checkpoint, and it can pass `head`: a checkpoint covers batches the
//!    sink never received (held behind an ingest barrier, or still unshipped when the
//!    checkpoint committed), which are then dropped, not shipped. So the sink, together
//!    with the checkpoint at its floor, always holds a prefix cut at a batch boundary.
//!
//! So replaying the sink's batches over a checkpoint reproduces exactly a disk that lost
//! power at a batch boundary, which every crash-recovery pass in gardend (atomic renames,
//! tail commits, projection stamps, the ledger fold's watermark) is written for.
//!
//! # Batches and calls
//!
//! A write site hands over its records in one call ([`Journal::append`]); the records of one
//! call get consecutive sequence numbers, but they are split across batches at record
//! boundaries like any others (a batch never passes the spill size, 8 MiB, and a record whose
//! frame is larger travels as `journal.part` records). A crash between two batches of one call
//! leaves a prefix that ends inside the call, and that is still a state the disk could hold:
//!
//! * The caller was never told the write succeeded: a reply waits for `durable` of the last
//!   record it issued, so for every batch of the call.
//! * Every record is an overwrite or a monotone merge of its own path, and the calls that
//!   produce more than one record write one path each: the parts of one file put
//!   (`journal.put-part`, assembled in `{path}.journal-part`, renamed by the last part) and the
//!   parts of one large record (`journal.part`, applied by replay once the last part arrives).
//!   A prefix that holds some parts leaves the target exactly as a crash in the middle of an
//!   atomic write leaves it: the old file, and a temp file nobody reads. Replay drops a
//!   `journal.part` run that never completes.
//! * A multi-file operation (a document save: the record, its history, the graph touch, the
//!   tail marker) was always several calls, and a power cut between them is what gardend's
//!   recovery passes repair (`ensure_document_persistence_tail`, the read fence, the RDF seed
//!   walk, the CRDT operation queue's recovery at boot). Splitting a call adds no new kind of
//!   intermediate state: no call writes two paths.
//!
//! So no operation needs its records kept together. One record still cannot be split by the
//! receiver: a batch of one record refused as too large (HTTP 413) stops the journal, and
//! gardend exits so its supervisor starts a successor (a larger batch refused that way is
//! split in two and sent again).
//!
//! Replay may start below the checkpoint's true position (a watermark under-claims):
//! every record is an overwrite (a put, a remove, a range write at a fixed offset) or a
//! monotone merge (a Y.Doc update, ledger frames, a RocksDB batch replayed over the
//! store), so an ordered suffix replayed onto any state between its start and its end
//! gives the end state. The one exception is a bulk load, which bypasses RocksDB's
//! write-ahead log and so is not in the journal: replay across one silently loses it
//! (measured, `oxigraph-tap-experiment.md` cases D and E). Hence the ingest barrier:
//! after one, nothing ships until a checkpoint taken after it has committed, and replay
//! refuses to cross one.
//!
//! # Invariants the write path must keep
//!
//! * Append a write's records after its effect, in one call per write, before the write
//!   is observable, under the lock that orders that path.
//! * Report a write durable only after [`Journal::durable`] resolved `Committed` for the
//!   last sequence of its records (or any later one: [`Journal::last_issued`] at reply
//!   time is a safe stand-in).
//! * Call [`Journal::ingest_barrier`] after any write that reaches the disk without a
//!   record (a bulk load), before the next write to that store.
//! * Take [`Journal::seal_for_checkpoint`] (or [`Journal::checkpoint_cut`]) before the
//!   dirty rooms are flushed and the capture starts, and pass it to
//!   [`Journal::checkpoint_committed`] only once that checkpoint's pointer commit has
//!   succeeded. `plane::JournaledPlane` does both, in that order, for every checkpoint.
//! * Stop accepting writes when [`Journal::admission`] says so; on a terminal failure
//!   (an epoch refused), stop the process: nothing it does can become durable.

// Nothing outside the tests calls the journal until the write-path lane wires it.
#![cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]

pub mod document_record;
pub mod file_sink;
pub mod http_sink;
pub mod plane;
pub mod record;
pub mod replay;
pub mod shipper;
pub mod sink;
#[cfg(any(test, feature = "test-support"))]
pub mod tests;

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use garden_ledger::OriginId;
use tokio::sync::watch;

use self::record::{Prepared, Record};
use self::shipper::{wall_ms, Shared, State};
use self::sink::{Fence, JournalSink};
use crate::durable_plane::{DurableAck, DurableWait, JournalCut, JournalSeq};

/// How the journal batches and ships. The defaults are the design's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalConfig {
    /// Seal the open batch this long after the first `durable()` waiter for a record in it
    /// arrives (group commit; 2 ms).
    pub waiter_delay: Duration,
    /// Seal it this long after its first record when nobody waits, as for typing frames
    /// (250 ms).
    pub frame_delay: Duration,
    /// Seal it as soon as it holds this many bytes (1 MiB).
    pub max_batch_bytes: usize,
    /// Signal lag when the oldest unshipped record is this old (1 s).
    pub lag_bound: Duration,
    /// No batch passes this size (8 MiB): a record that would carry a non-empty open batch
    /// past it seals the batch first, and a record whose frame alone is larger travels as
    /// `journal.part` records of at most this size. The HTTP sink sends a batch above its
    /// request size (also 8 MiB) in parts.
    pub spill_bytes: usize,
    /// Refuse admission when this many bytes are sequenced and not committed (256 MiB).
    pub max_pending_bytes: usize,
    /// First retry delay after a sink error (20 ms), doubling up to `retry_max` (1 s).
    pub retry_initial: Duration,
    pub retry_max: Duration,
    /// The `origin` written in every record header.
    pub origin: String,
}

impl Default for JournalConfig {
    fn default() -> Self {
        JournalConfig {
            waiter_delay: Duration::from_millis(2),
            frame_delay: Duration::from_millis(250),
            max_batch_bytes: 1024 * 1024,
            lag_bound: Duration::from_secs(1),
            spill_bytes: 8 * 1024 * 1024,
            max_pending_bytes: 256 * 1024 * 1024,
            retry_initial: Duration::from_millis(20),
            retry_max: Duration::from_secs(1),
            origin: "journal".to_string(),
        }
    }
}

/// What the journal is doing, as watchers see it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalStatus {
    /// The last sequence issued.
    pub issued: u64,
    /// Every record at or below is committed in the sink or covered by a checkpoint.
    pub durable: u64,
    /// The highest committed checkpoint watermark.
    pub checkpointed: u64,
    /// The first ingest barrier still waiting for a checkpoint: one is owed.
    pub barrier: Option<u64>,
    /// The oldest unshipped record is at least the lag bound old: stop accepting writes and
    /// close sockets. Computed from the clock whenever the status is read or published (the
    /// lag watch publishes the moment the bound passes, even while a sink request hangs).
    pub lagging: bool,
    /// Terminal: nothing more becomes durable.
    pub failure: Option<String>,
    /// The failure is a fence: the sink refused this process's epoch (a successor holds the
    /// graph). gardend exits with its fence code (4).
    pub fenced: bool,
    /// The most recent retryable sink error.
    pub last_error: Option<String>,
    pub unshipped_bytes: usize,
}

impl JournalStatus {
    fn durable_answer(&self, seq: u64) -> Option<DurableAck> {
        if seq <= self.durable {
            Some(DurableAck::Committed)
        } else {
            self.failure.clone().map(DurableAck::Failed)
        }
    }

    fn covered_answer(&self, seq: u64) -> Option<DurableAck> {
        if seq <= self.checkpointed {
            Some(DurableAck::Committed)
        } else {
            self.failure.clone().map(DurableAck::Failed)
        }
    }
}

/// Whether the write path should accept a new write now. Ask before the write's effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Open,
    /// The oldest unshipped record is older than the lag bound.
    Lagging {
        oldest: Duration,
    },
    /// Too many bytes are waiting to ship.
    Full {
        unshipped_bytes: usize,
    },
    /// Terminal.
    Failed(String),
}

/// A blocking wait's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    Durable,
    Failed(String),
    TimedOut,
}

/// Where the journal resumes after replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumePoint {
    /// The sink's last committed sequence.
    pub head: JournalSeq,
    /// The sink's floor.
    pub floor: JournalSeq,
    /// The watermark of the checkpoint the profile was hydrated from.
    pub checkpoint: JournalSeq,
    /// Bytes of the effect records replay found above that checkpoint, and the wall-clock
    /// milliseconds their oldest batch was sealed at: no checkpoint covers them yet, so they
    /// count toward the next periodic checkpoint's triggers.
    pub uncovered_bytes: u64,
    pub uncovered_since_ms: Option<u64>,
}

/// What the periodic checkpoint's triggers read ([`Journal::uncovered`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uncovered {
    /// Bytes of effect records (checkpoint markers left out) above the newest committed
    /// checkpoint.
    pub bytes: u64,
    /// How long ago the oldest of them was sequenced (sealed, for a replayed one).
    pub oldest_age: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalError {
    /// Terminal: the epoch was refused, or the sink answered what only a bug explains.
    Failed(String),
    /// The journal was shut down.
    Closed,
    /// A call the protocol does not allow.
    Invalid(String),
    /// A blocking wait ran out.
    TimedOut(String),
}

impl fmt::Display for JournalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(reason) => write!(formatter, "the journal stopped: {reason}"),
            Self::Closed => formatter.write_str("the journal is shut down"),
            Self::Invalid(reason) => write!(formatter, "journal: {reason}"),
            Self::TimedOut(reason) => write!(formatter, "journal wait timed out: {reason}"),
        }
    }
}

impl std::error::Error for JournalError {}

enum Ready {
    Durable,
    Failed(String),
}

/// The answer a waiter for `seq` already has, if any.
fn ready(state: &State, seq: u64, covered: bool) -> Option<Ready> {
    let done = if covered {
        seq <= state.checkpointed
    } else {
        seq <= state.durable
    };
    if done {
        Some(Ready::Durable)
    } else if let Some(failure) = &state.failure {
        Some(Ready::Failed(failure.clone()))
    } else if seq > state.issued() {
        Some(Ready::Failed(format!(
            "journal sequence {seq} was never issued (the last is {})",
            state.issued()
        )))
    } else {
        None
    }
}

fn usable(state: &State) -> Result<(), JournalError> {
    match &state.failure {
        Some(failure) => Err(JournalError::Failed(failure.clone())),
        None if state.closing => Err(JournalError::Closed),
        None => Ok(()),
    }
}

async fn watch_until<F>(mut receiver: watch::Receiver<JournalStatus>, answer: F) -> DurableAck
where
    F: Fn(&JournalStatus) -> Option<DurableAck> + Send,
{
    loop {
        let settled = {
            let status = receiver.borrow_and_update();
            answer(&*status)
        };
        if let Some(ack) = settled {
            return ack;
        }
        if receiver.changed().await.is_err() {
            return DurableAck::Failed("the journal stopped".to_string());
        }
    }
}

/// The write journal of one process. See the module documentation.
pub struct Journal {
    shared: Arc<Shared>,
    shipper: Mutex<Option<JoinHandle<()>>>,
    lag_watch: Mutex<Option<JoinHandle<()>>>,
}

impl Journal {
    /// Start a journal that appends to `sink` under `fence`, with its shipper thread.
    /// Sequence numbers start at 1 until [`Journal::resume`] moves them past what the sink
    /// and the checkpoint hold.
    pub fn start(
        sink: Arc<dyn JournalSink>,
        fence: Fence,
        config: JournalConfig,
    ) -> Result<Arc<Journal>, JournalError> {
        let origin = OriginId(config.origin.clone());
        origin.validate().map_err(|error| {
            JournalError::Invalid(format!("journal origin {:?}: {error}", config.origin))
        })?;
        let state = State::new(&config, fence.epoch);
        let (status, _) = watch::channel(state.status(Instant::now(), config.lag_bound));
        let shared = Arc::new(Shared {
            config,
            origin,
            sink,
            fence,
            state: Mutex::new(state),
            wake: Condvar::new(),
            progress: Condvar::new(),
            lag_wake: Condvar::new(),
            status,
            durable_hint: AtomicU64::new(0),
            lag_published: AtomicBool::new(false),
        });
        let worker = shared.clone();
        let handle = std::thread::Builder::new()
            .name("journal-ship".to_string())
            .spawn(move || shipper::run(worker))
            .map_err(|error| {
                JournalError::Invalid(format!("start the journal shipper: {error}"))
            })?;
        let journal = Journal {
            shared: shared.clone(),
            shipper: Mutex::new(Some(handle)),
            lag_watch: Mutex::new(None),
        };
        let watcher = shared;
        let lag_watch = std::thread::Builder::new()
            .name("journal-lag".to_string())
            .spawn(move || shipper::watch_lag(watcher))
            .map_err(|error| {
                JournalError::Invalid(format!("start the journal lag watch: {error}"))
            })?;
        *journal
            .lag_watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(lag_watch);
        Ok(Arc::new(journal))
    }

    /// The fence every append and truncation carries: the epoch and holder the authority
    /// minted for this process. The object plane's commits carry the same pair
    /// (`durable_plane::joined` builds both from one configuration).
    pub fn fence(&self) -> &Fence {
        &self.shared.fence
    }

    /// After replay: continue the sequence above everything the sink and the hydrated
    /// checkpoint hold. Refused once a record has been appended.
    pub fn resume(&self, point: ResumePoint) -> Result<(), JournalError> {
        // A bare resume point has no evidence about individual records.
        self.resume_inner(point, false)
    }

    /// Only the result of a complete replay can rule out effects between
    /// the installed checkpoint and the head. Replay counts the bytes of
    /// every batch with any non-marker record (including parts, barriers
    /// and deletes) above the checkpoint. It verifies contiguity first.
    fn resume_replayed(
        &self,
        after: JournalSeq,
        report: &replay::ReplayReport,
    ) -> Result<(), JournalError> {
        let point = ResumePoint {
            head: report.head,
            floor: report.floor,
            checkpoint: after,
            uncovered_bytes: report.effect_bytes,
            uncovered_since_ms: report.oldest_effect_sealed_ms,
        };
        let only_markers = after.0 > 0
            && report.floor.0 <= after.0
            && report.head.0 > after.0
            && report.applied_through == report.head
            && report.records as u64 == report.head.0 - after.0
            && report.effect_bytes == 0
            && report.dropped_parts == 0
            && report.oldest_effect_sealed_ms.is_none();
        self.resume_inner(point, only_markers)
    }

    fn resume_inner(&self, point: ResumePoint, only_markers: bool) -> Result<(), JournalError> {
        let mut state = self.shared.lock();
        usable(&state)?;
        if state.started {
            return Err(JournalError::Invalid(
                "records were appended before the journal resumed".to_string(),
            ));
        }
        let top = point.head.0.max(point.floor.0).max(point.checkpoint.0);
        state.next_seq = top + 1;
        state.durable = top;
        // Marker records still occupy sequence numbers. Keep the head
        // and the floor unchanged. Only the comparison of the cut's last
        // effect with the *existing* checkpoint may ignore these markers.
        state.last_effect = if only_markers {
            point.checkpoint.0
        } else {
            top
        };
        state.checkpointed = point.floor.0.max(point.checkpoint.0);
        if point.floor.0 < point.checkpoint.0 {
            // The checkpoint covers records the sink still holds (or never saw): the sink
            // takes the next batch only above a floor at the checkpoint.
            state.truncate_to = Some(point.checkpoint.0);
        }
        if point.uncovered_bytes > 0 && top > state.checkpointed {
            // The replayed tail is on this disk and in the sink, and no checkpoint holds it.
            let now = Instant::now();
            let since = point
                .uncovered_since_ms
                .map(|sealed| {
                    let age = Duration::from_millis(wall_ms().saturating_sub(sealed));
                    now.checked_sub(age).unwrap_or(now)
                })
                .unwrap_or(now);
            state.uncovered.push_back(shipper::UncoveredSpan {
                last_seq: top,
                bytes: point.uncovered_bytes,
                since,
            });
            state.uncovered_break = true;
        }
        self.shared.publish(&state);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Sequence one write's records, after its local effect, as consecutive sequence
    /// numbers (split across batches at record boundaries, see "Batches and calls"). Returns
    /// the last one (the last issued, for no records).
    ///
    /// Never blocks on the sink. If a record cannot be encoded the effect is on disk with
    /// no record, so an ingest barrier takes its place: the write becomes durable only
    /// when a checkpoint covers it.
    pub fn append(&self, records: &[Record<'_>]) -> Result<JournalSeq, JournalError> {
        let prepared: Vec<Prepared<'_>> =
            records.iter().map(|record| Prepared::of(record)).collect();
        let wall = wall_ms();
        let now = Instant::now();
        let mut state = self.shared.lock();
        usable(&state)?;
        let seq = match self.shared.push_records(&mut state, &prepared, now, wall) {
            Ok(Some(last)) => last,
            Ok(None) => state.issued(),
            Err(reason) => {
                log::warn!(
                    "{reason}; an ingest barrier holds everything after it until a checkpoint"
                );
                match self.shared.push_barrier(&mut state, None, None, now, wall) {
                    Ok(seq) => {
                        self.shared.publish(&state);
                        seq
                    }
                    Err(barrier_error) => {
                        let reason = format!("{reason}; and the barrier failed: {barrier_error}");
                        self.shared.fail(&mut state, reason.clone());
                        self.shared.publish(&state);
                        return Err(JournalError::Failed(reason));
                    }
                }
            }
        };
        self.shared.wake.notify_one();
        // A first unshipped record starts the lag clock.
        self.shared.lag_wake.notify_one();
        Ok(JournalSeq(seq))
    }

    /// A tapped RocksDB batch from the store at `store` (profile-relative). Cheap enough
    /// to run inside the store's write lock: it only sequences and copies.
    pub fn append_store_batch(
        &self,
        store: &str,
        counter: u64,
        ingest_epoch: u64,
        batch: &[u8],
    ) -> Result<JournalSeq, JournalError> {
        self.append(&[Record::store_batch(store, counter, ingest_epoch, batch)])
    }

    /// A bulk load committed into `store`, bypassing the write-ahead log. Every batch after
    /// this one is held until a checkpoint whose watermark is at or above the returned
    /// sequence commits; [`Journal::covered`] is what a strict operation waits on.
    pub fn ingest_barrier(
        &self,
        store: Option<&str>,
        ingest_epoch: Option<u64>,
    ) -> Result<JournalSeq, JournalError> {
        let wall = wall_ms();
        let now = Instant::now();
        let mut state = self.shared.lock();
        usable(&state)?;
        match self
            .shared
            .push_barrier(&mut state, store, ingest_epoch, now, wall)
        {
            Ok(seq) => {
                self.shared.publish(&state);
                self.shared.wake.notify_one();
                Ok(JournalSeq(seq))
            }
            Err(reason) => {
                self.shared.fail(&mut state, reason.clone());
                self.shared.publish(&state);
                Err(JournalError::Failed(reason))
            }
        }
    }

    /// Checkpoint step 1 (design section 4.2): seal the open batch and return `H0`, the
    /// last sequence issued. Every record at or below it had its effect applied before it
    /// was appended, so a capture that starts after this (and after the dirty rooms are
    /// flushed) contains them all.
    pub fn seal_for_checkpoint(&self) -> Result<JournalSeq, JournalError> {
        self.checkpoint_cut().map(|cut| cut.sealed)
    }

    /// [`Journal::seal_for_checkpoint`], with the last sequence at or below `H0` whose record
    /// changed the disk ([`JournalCut::effects`]): a checkpoint whose base already covers
    /// that needs no new manifest, although the checkpoint markers this journal sequences
    /// after each commit moved `H0` on.
    pub fn checkpoint_cut(&self) -> Result<JournalCut, JournalError> {
        let mut state = self.shared.lock();
        if let Some(failure) = &state.failure {
            return Err(JournalError::Failed(failure.clone()));
        }
        state.seal_open();
        // What is sequenced from here on is above this cut: a new uncovered span.
        state.uncovered_break = true;
        self.shared.wake.notify_one();
        let sealed = state.issued();
        Ok(JournalCut {
            sealed: JournalSeq(sealed),
            effects: JournalSeq(state.last_effect.min(sealed)),
        })
    }

    /// The effect of record `seq` reached no file and never will in this process: a room was
    /// evicted holding journaled edits its sidecar lacks (its flush failed, or it was discarded
    /// before its group commit). No checkpoint may claim `seq` from now on
    /// ([`Journal::bounded_cut`]), so the journal keeps it and replay restores the edit on the
    /// next boot. Idempotent; the lowest `seq` wins.
    pub fn effect_lost(&self, seq: JournalSeq) {
        let mut state = self.shared.lock();
        if seq.0 == 0 || seq.0 > state.issued() {
            return;
        }
        if seq.0 <= state.checkpointed {
            // A checkpoint already claims it. Only a flush that reported success for state it
            // did not write could lead here; say so rather than pretend.
            log::error!(
                "journal: record {} lost its effect but checkpoint {} already claims it",
                seq.0,
                state.checkpointed
            );
            return;
        }
        let floor = state.lost_floor.map_or(seq.0, |floor| floor.min(seq.0));
        if state.lost_floor != Some(floor) {
            log::warn!(
                "journal: record {} has no effect on disk (a room was evicted before its sidecar \
                 held it); checkpoints claim the journal only below it until the next boot replays it",
                floor
            );
        }
        state.lost_floor = Some(floor);
    }

    /// `cut`, lowered below the first record whose effect is lost ([`Journal::effect_lost`]),
    /// to a batch boundary, so a checkpoint never claims (and the sink never drops) a record
    /// that no file holds. A boundary matters because a watermark inside a batch that has not
    /// shipped would leave that batch below the sink's floor. Unchanged when nothing is lost.
    pub fn bounded_cut(&self, cut: JournalCut) -> JournalCut {
        let state = self.shared.lock();
        let Some(lost) = state.lost_floor else {
            return cut;
        };
        if lost > cut.sealed.0 {
            return cut;
        }
        let mut below = lost - 1;
        for pending in state.sealed.iter().rev() {
            let (first, last) = (pending.batch.first_seq.0, pending.batch.last_seq.0);
            if first <= below && below < last {
                below = first - 1;
            }
        }
        // A committed checkpoint's watermark is a floor the sink already holds: never claim
        // below it (`effect_lost` refuses to record a loss there).
        let below = below.max(state.checkpointed.min(cut.sealed.0));
        JournalCut {
            sealed: JournalSeq(below),
            effects: JournalSeq(cut.effects.0.min(below)),
        }
    }

    /// A checkpoint whose watermark is `watermark` (an `H0` from
    /// [`Journal::seal_for_checkpoint`]) has committed. Records at or below it are
    /// durable; their unshipped batches are dropped; the sink is truncated to it before the
    /// next append; barriers at or below it are released; and a checkpoint marker is
    /// sequenced. Returns the marker's sequence.
    pub fn checkpoint_committed(&self, watermark: JournalSeq) -> Result<JournalSeq, JournalError> {
        let w = watermark.0;
        let wall = wall_ms();
        let now = Instant::now();
        let mut state = self.shared.lock();
        if let Some(failure) = &state.failure {
            return Err(JournalError::Failed(failure.clone()));
        }
        if w > state.issued() {
            return Err(JournalError::Invalid(format!(
                "checkpoint watermark {w} is above the last issued sequence {}",
                state.issued()
            )));
        }
        if !state.open.is_empty() && w >= state.open.first_seq {
            return Err(JournalError::Invalid(format!(
                "checkpoint watermark {w} was never sealed (seal_for_checkpoint first)"
            )));
        }
        if state
            .sealed
            .iter()
            .any(|pending| pending.batch.first_seq.0 <= w && w < pending.batch.last_seq.0)
        {
            return Err(JournalError::Invalid(format!(
                "checkpoint watermark {w} falls inside a sealed batch"
            )));
        }
        if w > state.checkpointed {
            state.covered_through(w);
        }
        let marker = Record::Checkpoint { watermark: w };
        let prepared = [Prepared::of(&marker)];
        let seq = match self.shared.push_records(&mut state, &prepared, now, wall) {
            Ok(Some(seq)) => seq,
            Ok(None) => state.issued(),
            Err(reason) => {
                self.shared.fail(&mut state, reason.clone());
                self.shared.publish(&state);
                return Err(JournalError::Failed(reason));
            }
        };
        self.shared.publish(&state);
        self.shared.wake.notify_one();
        Ok(JournalSeq(seq))
    }

    /// Resolves `Committed` once the batch holding `seq` has committed in the sink (or a
    /// checkpoint covers it), `Failed` once the journal has stopped for good. While the
    /// sink is unreachable it does not resolve: wrap it in the reply's own timeout.
    /// Asking starts the 2 ms group-commit clock for the open batch.
    pub fn durable(&self, seq: JournalSeq) -> DurableWait {
        let receiver = self.shared.status.subscribe();
        {
            let mut state = self.shared.lock();
            match ready(&state, seq.0, false) {
                Some(Ready::Durable) => return Box::pin(std::future::ready(DurableAck::Committed)),
                Some(Ready::Failed(reason)) => {
                    return Box::pin(std::future::ready(DurableAck::Failed(reason)))
                }
                None => {}
            }
            if state.open.holds(seq.0) && state.open.waiter_since.is_none() {
                state.open.waiter_since = Some(Instant::now());
                self.shared.wake.notify_one();
            }
        }
        Box::pin(watch_until(receiver, move |status| {
            status.durable_answer(seq.0)
        }))
    }

    /// Resolves `Committed` once a checkpoint whose watermark is at or above `seq` has
    /// committed: what a strict operation (a bulk load, an import, a restore) waits on
    /// after its [`Journal::ingest_barrier`].
    pub fn covered(&self, seq: JournalSeq) -> DurableWait {
        let receiver = self.shared.status.subscribe();
        {
            let state = self.shared.lock();
            match ready(&state, seq.0, true) {
                Some(Ready::Durable) => return Box::pin(std::future::ready(DurableAck::Committed)),
                Some(Ready::Failed(reason)) => {
                    return Box::pin(std::future::ready(DurableAck::Failed(reason)))
                }
                None => {}
            }
        }
        Box::pin(watch_until(receiver, move |status| {
            status.covered_answer(seq.0)
        }))
    }

    /// [`Journal::durable`] for a blocking caller, bounded by `timeout`.
    pub fn wait_durable(&self, seq: JournalSeq, timeout: Duration) -> WaitOutcome {
        self.wait_blocking(seq.0, timeout, false)
    }

    /// [`Journal::covered`] for a blocking caller, bounded by `timeout`.
    pub fn wait_covered(&self, seq: JournalSeq, timeout: Duration) -> WaitOutcome {
        self.wait_blocking(seq.0, timeout, true)
    }

    fn wait_blocking(&self, seq: u64, timeout: Duration, covered: bool) -> WaitOutcome {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        if !covered && state.open.holds(seq) && state.open.waiter_since.is_none() {
            state.open.waiter_since = Some(Instant::now());
            self.shared.wake.notify_one();
        }
        loop {
            match ready(&state, seq, covered) {
                Some(Ready::Durable) => return WaitOutcome::Durable,
                Some(Ready::Failed(reason)) => return WaitOutcome::Failed(reason),
                None => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return WaitOutcome::TimedOut;
            }
            state = self
                .shared
                .progress
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }

    /// The stop sequence's step (design section 4.3): seal the open batch and wait until
    /// every batch sequenced so far has committed. Batches held by an ingest barrier wait
    /// for the final checkpoint instead, so this waits only up to the first barrier.
    pub fn seal_and_ship(&self, timeout: Duration) -> Result<(), JournalError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        if let Some(failure) = &state.failure {
            return Err(JournalError::Failed(failure.clone()));
        }
        state.seal_open();
        let issued = state.issued();
        self.shared.wake.notify_one();
        loop {
            if let Some(failure) = &state.failure {
                return Err(JournalError::Failed(failure.clone()));
            }
            let target = state
                .barriers
                .front()
                .map_or(issued, |barrier| (*barrier).min(issued));
            if state.durable >= target {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(JournalError::TimedOut(format!(
                    "durable through {} of {target}",
                    state.durable
                )));
            }
            state = self
                .shared
                .progress
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }

    /// The highest durable sequence, without taking the lock.
    pub fn durable_seq(&self) -> JournalSeq {
        JournalSeq(self.shared.durable_hint.load(Ordering::Acquire))
    }

    /// The first ingest barrier no checkpoint covers yet: a checkpoint is owed, and every batch
    /// after it is held until one commits.
    pub fn pending_barrier(&self) -> Option<u64> {
        self.shared.lock().barriers.front().copied()
    }

    /// The first ingest barrier above `seq` that no checkpoint covers yet. A checkpoint whose
    /// watermark is `seq` asks this after its capture: such a barrier stands for a change the
    /// journal does not carry, and the capture may hold it (`plane::JournaledPlane::checkpoint`).
    pub fn barrier_above(&self, seq: JournalSeq) -> Option<JournalSeq> {
        self.shared
            .lock()
            .barriers
            .iter()
            .copied()
            .find(|barrier| *barrier > seq.0)
            .map(JournalSeq)
    }

    /// The last sequence issued. A reply that awaits `durable(last_issued())` after its
    /// write's records were appended covers them.
    pub fn last_issued(&self) -> JournalSeq {
        JournalSeq(self.shared.lock().issued())
    }

    /// The journal no committed checkpoint covers yet: what the periodic checkpoint's
    /// triggers read (storage design section 4.2: 16 MiB above the watermark, or the oldest
    /// record above it 10 minutes old).
    pub fn uncovered(&self) -> Uncovered {
        let state = self.shared.lock();
        let (bytes, since) = state.uncovered_totals();
        Uncovered {
            bytes,
            oldest_age: since.map(|since| Instant::now().saturating_duration_since(since)),
        }
    }

    /// The other half of the plane learnt that this process is fenced (the checkpoint pointer
    /// refused its epoch, or moved under it): stop for good, as a refused append would, so the
    /// process exits with its fence code. Nothing more can become durable.
    pub fn fenced_elsewhere(&self, reason: String) {
        let mut state = self.shared.lock();
        if state.failure.is_none() {
            state.fenced = true;
        }
        self.shared.fail(&mut state, reason);
        self.shared.publish(&state);
    }

    /// The status as of now: `lagging` is computed from the clock at this call.
    pub fn status(&self) -> JournalStatus {
        self.shared
            .lock()
            .status(Instant::now(), self.shared.config.lag_bound)
    }

    /// Watch the status (lag, failure, barrier, durable progress). A change of `lagging` is
    /// published when the clock crosses the lag bound, whatever the shipper is doing.
    pub fn subscribe(&self) -> watch::Receiver<JournalStatus> {
        self.shared.status.subscribe()
    }

    /// Whether to accept a new write now. Ask before the write's effect: once the effect
    /// is on disk its record must be appended.
    pub fn admission(&self) -> Admission {
        let state = self.shared.lock();
        if let Some(failure) = &state.failure {
            return Admission::Failed(failure.clone());
        }
        let now = Instant::now();
        if state.lagging_at(now, self.shared.config.lag_bound) {
            if let Some(oldest) = state.oldest_unshipped() {
                return Admission::Lagging {
                    oldest: now.saturating_duration_since(oldest),
                };
            }
        }
        if state.unshipped_bytes > self.shared.config.max_pending_bytes {
            return Admission::Full {
                unshipped_bytes: state.unshipped_bytes,
            };
        }
        Admission::Open
    }

    /// Stop the shipper and wait for it. Anything unshipped stays unshipped; call
    /// [`Journal::seal_and_ship`] first to ship it.
    pub fn shutdown(&self) {
        self.stop();
        for slot in [&self.shipper, &self.lag_watch] {
            let handle = slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
    }

    fn stop(&self) {
        let mut state = self.shared.lock();
        state.closing = true;
        state.abandon = true;
        if state.failure.is_none() {
            state.failure = Some("the journal was shut down".to_string());
        }
        self.shared.publish(&state);
        self.shared.wake.notify_all();
        self.shared.lag_wake.notify_all();
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        // The shipper exits on its own once its request in flight returns; the lag watch
        // at once.
        self.stop();
    }
}

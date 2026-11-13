//! The sequencer's state and the shipper: one thread per journal that seals batches at
//! cuts and appends them to the sink, one request at a time.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use garden_ledger::{HlcClock, OriginId};
use tokio::sync::watch;

use super::record::{Prepared, Record, RecordKind};
use super::sink::{Batch, Fence, JournalSink, SinkError};
use super::{JournalConfig, JournalStatus};
use crate::durable_plane::JournalSeq;

/// `batch` as two batches, cut at the frame boundary nearest its middle byte: `None` for a
/// batch of one record. Frames are `[u32 LE body length][body]`.
pub(super) fn split_batch(batch: &Batch) -> Option<(Batch, Batch)> {
    let count = batch.last_seq.0.checked_sub(batch.first_seq.0)? + 1;
    if count < 2 {
        return None;
    }
    let bytes = &batch.bytes;
    let mut ends = Vec::with_capacity(count as usize);
    let mut position = 0usize;
    while position < bytes.len() {
        let prefix: [u8; 4] = bytes.get(position..position + 4)?.try_into().ok()?;
        position = position.checked_add(4 + u32::from_le_bytes(prefix) as usize)?;
        if position > bytes.len() {
            return None;
        }
        ends.push(position);
    }
    if ends.len() as u64 != count {
        return None;
    }
    let half = bytes.len() / 2;
    let (index, cut) = ends[..ends.len() - 1]
        .iter()
        .copied()
        .enumerate()
        .min_by_key(|(_, end)| end.abs_diff(half))?;
    let split_seq = batch.first_seq.0 + index as u64;
    let left = Batch {
        first_seq: batch.first_seq,
        last_seq: JournalSeq(split_seq),
        epoch: batch.epoch,
        sealed_ms: batch.sealed_ms,
        bytes: bytes[..cut].to_vec(),
    };
    let right = Batch {
        first_seq: JournalSeq(split_seq + 1),
        last_seq: batch.last_seq,
        epoch: batch.epoch,
        sealed_ms: batch.sealed_ms,
        bytes: bytes[cut..].to_vec(),
    };
    Some((left, right))
}

/// How much of a too-large frame one `journal.part` record carries: the spill size less room
/// for the part's own header (a few hundred bytes), so a part's frame never passes it.
pub(super) fn part_payload_bytes(config: &JournalConfig) -> usize {
    let spill = config.spill_bytes.max(2);
    spill.saturating_sub((spill / 2).min(4096)).max(1)
}

pub(super) fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// What the journal's handle and its shipper thread share.
pub(super) struct Shared {
    pub(super) config: JournalConfig,
    pub(super) origin: OriginId,
    pub(super) sink: Arc<dyn JournalSink>,
    pub(super) fence: Fence,
    pub(super) state: Mutex<State>,
    /// Wakes the shipper: a record, a waiter, a cut, a checkpoint, a stop.
    pub(super) wake: Condvar,
    /// Wakes blocking waiters: progress or failure.
    pub(super) progress: Condvar,
    /// Wakes the lag watch ([`watch_lag`]): a record, a publication, a stop.
    pub(super) lag_wake: Condvar,
    /// What async waiters and the write path watch.
    pub(super) status: watch::Sender<JournalStatus>,
    /// The highest durable sequence, readable without the lock.
    pub(super) durable_hint: AtomicU64,
    /// Whether the last published status said `lagging` (for the lag watch and the log
    /// line at each transition; lag itself is computed from the clock).
    pub(super) lag_published: AtomicBool,
}

/// A sealed batch that has not been committed yet.
pub(super) struct Pending {
    pub(super) batch: Arc<Batch>,
    /// When its first record was sequenced.
    pub(super) oldest: Instant,
}

/// The batch records are being added to.
#[derive(Default)]
pub(super) struct Open {
    pub(super) bytes: Vec<u8>,
    /// 0 when empty (sequence numbers start at 1).
    pub(super) first_seq: u64,
    pub(super) last_seq: u64,
    pub(super) oldest: Option<Instant>,
    /// When the first `durable()` waiter for a record in this batch arrived.
    pub(super) waiter_since: Option<Instant>,
}

impl Open {
    pub(super) fn is_empty(&self) -> bool {
        self.first_seq == 0
    }

    pub(super) fn holds(&self, seq: u64) -> bool {
        !self.is_empty() && seq >= self.first_seq && seq <= self.last_seq
    }
}

pub(super) struct State {
    /// The epoch batches are sealed under.
    pub(super) epoch: u64,
    /// The next sequence number to issue.
    pub(super) next_seq: u64,
    /// A record has been sequenced (so the start point can no longer move).
    pub(super) started: bool,
    pub(super) clock: HlcClock,
    pub(super) open: Open,
    /// Sealed, uncommitted batches in sequence order; the front may be in flight.
    pub(super) sealed: VecDeque<Pending>,
    /// The last sequence of the batch being appended right now.
    pub(super) in_flight: Option<u64>,
    /// Every record at or below is committed in the sink or covered by a checkpoint.
    pub(super) durable: u64,
    /// The last sequence whose record changed the disk: anything but a checkpoint marker
    /// (an ingest barrier counts, it stands for a bulk load). What `JournalCut::effects`
    /// reports.
    pub(super) last_effect: u64,
    /// The highest committed checkpoint watermark.
    pub(super) checkpointed: u64,
    /// A sink truncation owed before the next append.
    pub(super) truncate_to: Option<u64>,
    /// Ingest barriers not yet covered by a checkpoint, in order. Batches after the first
    /// one are held.
    pub(super) barriers: VecDeque<u64>,
    /// Terminal: nothing more ships and every waiter is answered with it.
    pub(super) failure: Option<String>,
    /// The failure was the sink refusing this process's fence: a successor holds the graph.
    pub(super) fenced: bool,
    /// The most recent retryable sink error, cleared by the next success.
    pub(super) last_error: Option<String>,
    pub(super) closing: bool,
    pub(super) abandon: bool,
    pub(super) running: bool,
    pub(super) retry_at: Option<Instant>,
    pub(super) backoff: Duration,
    /// Bytes sequenced and not yet committed (open and sealed).
    pub(super) unshipped_bytes: usize,
    /// The first record whose effect reached no file and never will in this process (a room
    /// evicted with journaled edits its sidecar lacks): no checkpoint may claim it, so the
    /// journal keeps it for replay. Cleared only by a restart.
    pub(super) lost_floor: Option<u64>,
    /// The journal no committed checkpoint covers yet, oldest first, in spans of records
    /// sequenced within a second of each other: what the periodic checkpoint's triggers read
    /// (bytes above the watermark, age of the oldest record above it). Checkpoint markers are
    /// left out (they change nothing), so a quiet cell never owes a checkpoint for its own
    /// last commit.
    pub(super) uncovered: VecDeque<UncoveredSpan>,
    /// A checkpoint cut was taken since the newest span began: the next record starts a new
    /// span, so the cut's watermark always falls on a span boundary.
    pub(super) uncovered_break: bool,
}

/// Records sequenced together that no checkpoint covers yet (see [`State::uncovered`]).
#[derive(Debug, Clone, Copy)]
pub(super) struct UncoveredSpan {
    pub(super) last_seq: u64,
    pub(super) bytes: u64,
    pub(super) since: Instant,
}

/// How long a span of uncovered records may grow before a new one starts.
const UNCOVERED_SPAN: Duration = Duration::from_secs(1);

fn earliest(current: Option<Instant>, candidate: Instant) -> Option<Instant> {
    Some(match current {
        Some(current) if current <= candidate => current,
        _ => candidate,
    })
}

impl State {
    pub(super) fn new(config: &JournalConfig, epoch: u64) -> State {
        State {
            epoch,
            next_seq: 1,
            started: false,
            clock: HlcClock::new(),
            open: Open::default(),
            sealed: VecDeque::new(),
            in_flight: None,
            durable: 0,
            last_effect: 0,
            checkpointed: 0,
            truncate_to: None,
            barriers: VecDeque::new(),
            failure: None,
            fenced: false,
            last_error: None,
            closing: false,
            abandon: false,
            running: false,
            retry_at: None,
            backoff: config.retry_initial,
            unshipped_bytes: 0,
            lost_floor: None,
            uncovered: VecDeque::new(),
            uncovered_break: false,
        }
    }

    /// Count `bytes` of effect records ending at `last` toward the uncovered journal.
    pub(super) fn note_uncovered(&mut self, last: u64, bytes: u64, now: Instant) {
        if !self.uncovered_break {
            if let Some(span) = self.uncovered.back_mut() {
                if now.saturating_duration_since(span.since) < UNCOVERED_SPAN {
                    span.last_seq = span.last_seq.max(last);
                    span.bytes = span.bytes.saturating_add(bytes);
                    return;
                }
            }
        }
        self.uncovered_break = false;
        self.uncovered.push_back(UncoveredSpan {
            last_seq: last,
            bytes,
            since: now,
        });
    }

    /// Bytes of effect records no committed checkpoint covers, and when the oldest of them
    /// was sequenced.
    pub(super) fn uncovered_totals(&self) -> (u64, Option<Instant>) {
        let bytes = self
            .uncovered
            .iter()
            .fold(0u64, |sum, span| sum.saturating_add(span.bytes));
        (bytes, self.uncovered.front().map(|span| span.since))
    }

    /// The last sequence issued (0: none).
    pub(super) fn issued(&self) -> u64 {
        self.next_seq - 1
    }

    /// The status as of `now`. `lagging` is a function of the clock: the oldest unshipped
    /// record is at least `lag_bound` old. It is computed whenever the status is read or
    /// published, never set by the shipper, which may be blocked inside a request.
    pub(super) fn status(&self, now: Instant, lag_bound: Duration) -> JournalStatus {
        JournalStatus {
            issued: self.issued(),
            durable: self.durable,
            checkpointed: self.checkpointed,
            barrier: self.barriers.front().copied(),
            lagging: self.lagging_at(now, lag_bound),
            failure: self.failure.clone(),
            fenced: self.fenced,
            last_error: self.last_error.clone(),
            unshipped_bytes: self.unshipped_bytes,
        }
    }

    /// Whether the oldest unshipped record is at least `lag_bound` old at `now`.
    pub(super) fn lagging_at(&self, now: Instant, lag_bound: Duration) -> bool {
        self.oldest_unshipped()
            .is_some_and(|oldest| now.saturating_duration_since(oldest) >= lag_bound)
    }

    pub(super) fn oldest_unshipped(&self) -> Option<Instant> {
        self.sealed
            .front()
            .map(|pending| pending.oldest)
            .or(self.open.oldest)
    }

    /// Add one call's frames (sequences `first`, `first + 1`, ...) to the open batch, splitting
    /// the call across batches at record boundaries: a frame that would carry a non-empty open
    /// batch past the spill size seals it first, and a batch that reaches the size target is
    /// sealed. No frame is larger than the spill size ([`Shared::push_records`] cuts larger
    /// ones into `journal.part` records), so no batch is either. Why a call may span batches,
    /// and why a prefix that ends inside one is still a state a disk could hold: the module
    /// documentation of `journal` ("Batches and calls").
    pub(super) fn push(
        &mut self,
        config: &JournalConfig,
        first: u64,
        frames: Vec<Vec<u8>>,
        now: Instant,
    ) {
        for (offset, frame) in frames.into_iter().enumerate() {
            let seq = first + offset as u64;
            if !self.open.is_empty() && self.open.bytes.len() + frame.len() > config.spill_bytes {
                self.seal_open();
            }
            if self.open.is_empty() {
                self.open.first_seq = seq;
                self.open.oldest = Some(now);
            }
            self.open.last_seq = seq;
            self.unshipped_bytes += frame.len();
            self.open.bytes.extend_from_slice(&frame);
            if self.open.bytes.len() >= config.max_batch_bytes {
                self.seal_open();
            }
        }
    }

    /// Seal the open batch, if it holds anything, onto the queue.
    pub(super) fn seal_open(&mut self) {
        if self.open.is_empty() {
            return;
        }
        let open = std::mem::take(&mut self.open);
        let batch = Batch {
            first_seq: JournalSeq(open.first_seq),
            last_seq: JournalSeq(open.last_seq),
            epoch: self.epoch,
            sealed_ms: wall_ms(),
            bytes: open.bytes,
        };
        self.sealed.push_back(Pending {
            batch: Arc::new(batch),
            oldest: open.oldest.unwrap_or_else(Instant::now),
        });
    }

    /// The next batch the shipper may send: the oldest sealed one, unless an ingest
    /// barrier before it holds it.
    pub(super) fn next_shippable(&self) -> Option<Arc<Batch>> {
        let front = self.sealed.front()?;
        match self.barriers.front() {
            Some(barrier) if front.batch.first_seq.0 > *barrier => None,
            _ => Some(front.batch.clone()),
        }
    }

    /// Whether the open batch is due by time: 2 ms after its first waiter, or 250 ms after
    /// its first record when nobody waits (both configurable). The size cut happens when
    /// records are added.
    pub(super) fn open_due(&self, config: &JournalConfig, now: Instant) -> bool {
        if self.open.is_empty() {
            return false;
        }
        if self.closing {
            return true;
        }
        let waiter = self
            .open
            .waiter_since
            .is_some_and(|since| now >= since + config.waiter_delay);
        let frames = self
            .open
            .oldest
            .is_some_and(|since| now >= since + config.frame_delay);
        waiter || frames
    }

    /// When the shipper must look again with nothing new arriving.
    pub(super) fn next_deadline(&self, config: &JournalConfig) -> Option<Instant> {
        let mut deadline = None;
        if self.sealed.is_empty() && !self.open.is_empty() {
            if let Some(since) = self.open.waiter_since {
                deadline = earliest(deadline, since + config.waiter_delay);
            }
            if let Some(since) = self.open.oldest {
                deadline = earliest(deadline, since + config.frame_delay);
            }
        }
        if let Some(at) = self.retry_at {
            deadline = earliest(deadline, at);
        }
        deadline
    }

    /// Replace the front sealed batch (which starts at `first`) by two batches cut at the
    /// record boundary nearest its middle byte. `false` when it holds one record (or is not the
    /// front any more, or cannot be read as frames).
    pub(super) fn split_front(&mut self, first: u64) -> bool {
        let Some(front) = self.sealed.front() else {
            return false;
        };
        if front.batch.first_seq.0 != first {
            return false;
        }
        let Some((left, right)) = split_batch(&front.batch) else {
            return false;
        };
        let oldest = front.oldest;
        self.sealed.pop_front();
        self.sealed.push_front(Pending {
            batch: Arc::new(right),
            oldest,
        });
        self.sealed.push_front(Pending {
            batch: Arc::new(left),
            oldest,
        });
        true
    }

    /// The batch ending at `last` committed.
    pub(super) fn committed(&mut self, last: u64) {
        if self
            .sealed
            .front()
            .is_some_and(|pending| pending.batch.last_seq.0 == last)
        {
            if let Some(pending) = self.sealed.pop_front() {
                self.unshipped_bytes = self
                    .unshipped_bytes
                    .saturating_sub(pending.batch.bytes.len());
            }
        }
        self.durable = self.durable.max(last);
    }

    /// A checkpoint covering every record at or below `watermark` committed: those
    /// records are durable, their batches need not ship, the sink may drop them, and the
    /// barriers they include are released.
    pub(super) fn covered_through(&mut self, watermark: u64) {
        self.checkpointed = self.checkpointed.max(watermark);
        self.durable = self.durable.max(watermark);
        let in_flight = self.in_flight;
        let mut freed = 0usize;
        let sealed = std::mem::take(&mut self.sealed);
        for pending in sealed {
            let last = pending.batch.last_seq.0;
            // The batch in flight stays at the front; its answer removes it.
            if last <= watermark && in_flight != Some(last) {
                freed += pending.batch.bytes.len();
            } else {
                self.sealed.push_back(pending);
            }
        }
        self.unshipped_bytes = self.unshipped_bytes.saturating_sub(freed);
        self.truncate_to = Some(
            self.truncate_to
                .map_or(watermark, |owed| owed.max(watermark)),
        );
        while self
            .barriers
            .front()
            .is_some_and(|barrier| *barrier <= watermark)
        {
            self.barriers.pop_front();
        }
        while self
            .uncovered
            .front()
            .is_some_and(|span| span.last_seq <= watermark)
        {
            self.uncovered.pop_front();
        }
    }
}

impl Shared {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Tell every watcher what changed. The status is computed as of now, lag included.
    pub(super) fn publish(&self, state: &State) {
        self.durable_hint.store(state.durable, Ordering::Release);
        let status = state.status(Instant::now(), self.config.lag_bound);
        let was_lagging = self.lag_published.swap(status.lagging, Ordering::AcqRel);
        if status.lagging != was_lagging {
            if status.lagging {
                log::warn!(
                    "journal lags: the oldest unshipped record is older than {:?}",
                    self.config.lag_bound
                );
            } else {
                log::info!("journal caught up");
            }
        }
        self.status.send_replace(status);
        self.progress.notify_all();
        self.lag_wake.notify_all();
    }

    /// Stop for good.
    pub(super) fn fail(&self, state: &mut State, reason: String) {
        if state.failure.is_none() {
            log::error!("journal stopped: {reason}");
            state.failure = Some(reason);
        }
        self.wake.notify_all();
        self.lag_wake.notify_all();
    }

    /// Sequence and frame `prepared` as one call and add it to the open batch (which it may
    /// seal and continue in a new one, at record boundaries). A record whose frame is larger
    /// than the spill size travels as `journal.part` records, one sequence number each, the
    /// slices of its whole frame in order. On an encoding error nothing changes and the
    /// reason is returned.
    pub(super) fn push_records(
        &self,
        state: &mut State,
        prepared: &[Prepared<'_>],
        now: Instant,
        wall: u64,
    ) -> Result<Option<u64>, String> {
        if prepared.is_empty() {
            return Ok(None);
        }
        let first = state.next_seq;
        let mut seq = first;
        let mut frames = Vec::with_capacity(prepared.len());
        let part_bytes = part_payload_bytes(&self.config);
        let mut clock = state.clock.clone();
        for record in prepared {
            let hlc = clock.now(wall);
            let frame = record.frame(&self.origin, seq, hlc).map_err(|error| {
                format!(
                    "journal record {seq} ({}) cannot be encoded: {error}",
                    record.kind()
                )
            })?;
            if frame.len() <= self.config.spill_bytes {
                frames.push(frame);
                seq += 1;
                continue;
            }
            let total = frame.len() as u64;
            for (index, slice) in frame.chunks(part_bytes).enumerate() {
                let part = Record::Part {
                    offset: (index * part_bytes) as u64,
                    total,
                    bytes: Cow::Borrowed(slice),
                };
                let part_frame = Prepared::of(&part)
                    .frame(&self.origin, seq, clock.now(wall))
                    .map_err(|error| {
                        format!("journal record {seq} (a part) cannot be encoded: {error}")
                    })?;
                frames.push(part_frame);
                seq += 1;
            }
        }
        let last = seq - 1;
        state.clock = clock;
        state.next_seq = last + 1;
        state.started = true;
        if prepared
            .iter()
            .any(|record| record.kind() != RecordKind::Checkpoint)
        {
            state.last_effect = last;
            let bytes = frames.iter().map(|frame| frame.len() as u64).sum();
            state.note_uncovered(last, bytes, now);
        }
        state.push(&self.config, first, frames, now);
        Ok(Some(last))
    }

    /// Sequence an ingest barrier: it ends its batch, and every later batch is held until
    /// a checkpoint covers it.
    pub(super) fn push_barrier(
        &self,
        state: &mut State,
        store: Option<&str>,
        ingest_epoch: Option<u64>,
        now: Instant,
        wall: u64,
    ) -> Result<u64, String> {
        let record = Record::IngestBarrier {
            store: store.map(Cow::Borrowed),
            ingest_epoch,
        };
        let prepared = [Prepared::of(&record)];
        let seq = match self.push_records(state, &prepared, now, wall)? {
            Some(seq) => seq,
            None => return Err("an ingest barrier produced no record".to_string()),
        };
        state.seal_open();
        state.barriers.push_back(seq);
        Ok(seq)
    }
}

fn retry_later(config: &JournalConfig, state: &mut State, reason: String) {
    let wait = state.backoff;
    state.retry_at = Some(Instant::now() + wait);
    state.backoff = (wait * 2).min(config.retry_max).max(config.retry_initial);
    log::warn!("journal sink unavailable, retrying in {wait:?}: {reason}");
    state.last_error = Some(reason);
}

fn recovered(config: &JournalConfig, state: &mut State) {
    state.backoff = config.retry_initial;
    state.retry_at = None;
    state.last_error = None;
}

/// The shipper thread.
pub(super) fn run(shared: Arc<Shared>) {
    let mut state = shared.lock();
    state.running = true;
    loop {
        if state.failure.is_some() || state.abandon {
            break;
        }
        let now = Instant::now();
        if state.retry_at.is_some_and(|at| at <= now) {
            state.retry_at = None;
        }
        // A time cut happens only when nothing sealed waits: while a request is in flight
        // the open batch keeps growing, which is the group commit.
        if state.sealed.is_empty() && state.open_due(&shared.config, now) {
            state.seal_open();
        }
        if state.retry_at.is_none() {
            // A truncation the last checkpoint owes goes before any later batch: the sink
            // accepts the next batch only above its floor.
            if let Some(through) = state.truncate_to {
                drop(state);
                let result = shared.sink.truncate(&shared.fence, JournalSeq(through));
                state = shared.lock();
                match result {
                    Ok(()) => {
                        if state.truncate_to == Some(through) {
                            state.truncate_to = None;
                        }
                        recovered(&shared.config, &mut state);
                    }
                    Err(SinkError::Unavailable(reason)) => retry_later(
                        &shared.config,
                        &mut state,
                        format!("truncate through {through}: {reason}"),
                    ),
                    Err(error) => {
                        state.fenced |= matches!(error, SinkError::Fenced { .. });
                        shared.fail(
                            &mut state,
                            format!("the sink refused to truncate through {through}: {error}"),
                        )
                    }
                }
                shared.publish(&state);
                continue;
            }
            if let Some(batch) = state.next_shippable() {
                let (first, last) = (batch.first_seq.0, batch.last_seq.0);
                state.in_flight = Some(last);
                drop(state);
                let result = shared.sink.append(&shared.fence, &batch);
                state = shared.lock();
                state.in_flight = None;
                match result {
                    Ok(_) => {
                        state.committed(last);
                        recovered(&shared.config, &mut state);
                    }
                    Err(SinkError::Unavailable(reason)) => {
                        if last <= state.durable {
                            // A checkpoint covered it while the request was out.
                            state.committed(last);
                        } else {
                            retry_later(
                                &shared.config,
                                &mut state,
                                format!("append {first}..={last}: {reason}"),
                            );
                        }
                    }
                    Err(SinkError::TooLarge(reason)) => {
                        // Split at a record boundary and send the halves; one record still
                        // refused cannot be made smaller (its sequence number is issued).
                        if !state.split_front(first) {
                            shared.fail(
                                &mut state,
                                format!(
                                    "the sink refused batch {first}..={last} as too large and it \
                                     holds one record: {reason}"
                                ),
                            );
                        } else {
                            log::warn!(
                                "journal: the sink refused batch {first}..={last} as too large \
                                 ({reason}); split at a record boundary and resent"
                            );
                        }
                    }
                    Err(error) => {
                        state.fenced |= matches!(error, SinkError::Fenced { .. });
                        shared.fail(
                            &mut state,
                            format!("the sink refused batch {first}..={last}: {error}"),
                        )
                    }
                }
                shared.publish(&state);
                continue;
            }
        }
        if state.closing
            && state.open.is_empty()
            && state.next_shippable().is_none()
            && state.truncate_to.is_none()
        {
            break;
        }
        state = match state.next_deadline(&shared.config) {
            Some(deadline) => {
                let timeout = deadline.saturating_duration_since(Instant::now());
                shared
                    .wake
                    .wait_timeout(state, timeout)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0
            }
            None => shared
                .wake
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        };
    }
    state.running = false;
    shared.publish(&state);
}

/// The lag watch: one small thread per journal that publishes the status at the moment the
/// oldest unshipped record passes the lag bound. Lag is a function of the clock
/// ([`State::status`]); what this thread adds is that somebody publishes when the clock
/// crosses the bound, so `status()` readers and `subscribe()` watchers both learn it while
/// the shipper is blocked inside a request to a sink that hangs. It sleeps until the next
/// deadline, or until a record, a publication or a stop wakes it, and never touches the sink.
pub(super) fn watch_lag(shared: Arc<Shared>) {
    let bound = shared.config.lag_bound;
    let mut state = shared.lock();
    loop {
        if state.abandon || state.failure.is_some() {
            break;
        }
        let now = Instant::now();
        let timeout = match state.oldest_unshipped() {
            Some(oldest) if now.saturating_duration_since(oldest) >= bound => {
                if !shared.lag_published.load(Ordering::Acquire) {
                    shared.publish(&state);
                }
                // Lagging and said so: nothing to do until something changes.
                None
            }
            Some(oldest) => Some((oldest + bound).saturating_duration_since(now)),
            None => None,
        };
        state = match timeout {
            Some(timeout) => {
                shared
                    .lag_wake
                    .wait_timeout(state, timeout)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0
            }
            None => shared
                .lag_wake
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        };
    }
}

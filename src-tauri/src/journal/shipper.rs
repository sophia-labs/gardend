//! The sequencer's state and the shipper: one thread per journal that seals batches at
//! cuts and appends them to the sink, one request at a time.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use garden_ledger::{HlcClock, OriginId};
use tokio::sync::watch;

use super::record::{Prepared, Record};
use super::sink::{Batch, Fence, JournalSink, SinkError};
use super::{JournalConfig, JournalStatus};
use crate::durable_plane::JournalSeq;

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
    /// What async waiters and the write path watch.
    pub(super) status: watch::Sender<JournalStatus>,
    /// The highest durable sequence, readable without the lock.
    pub(super) durable_hint: AtomicU64,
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
    /// The highest committed checkpoint watermark.
    pub(super) checkpointed: u64,
    /// A sink truncation owed before the next append.
    pub(super) truncate_to: Option<u64>,
    /// Ingest barriers not yet covered by a checkpoint, in order. Batches after the first
    /// one are held.
    pub(super) barriers: VecDeque<u64>,
    /// Terminal: nothing more ships and every waiter is answered with it.
    pub(super) failure: Option<String>,
    /// The most recent retryable sink error, cleared by the next success.
    pub(super) last_error: Option<String>,
    pub(super) lagging: bool,
    pub(super) closing: bool,
    pub(super) abandon: bool,
    pub(super) running: bool,
    pub(super) retry_at: Option<Instant>,
    pub(super) backoff: Duration,
    /// Bytes sequenced and not yet committed (open and sealed).
    pub(super) unshipped_bytes: usize,
}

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
            checkpointed: 0,
            truncate_to: None,
            barriers: VecDeque::new(),
            failure: None,
            last_error: None,
            lagging: false,
            closing: false,
            abandon: false,
            running: false,
            retry_at: None,
            backoff: config.retry_initial,
            unshipped_bytes: 0,
        }
    }

    /// The last sequence issued (0: none).
    pub(super) fn issued(&self) -> u64 {
        self.next_seq - 1
    }

    pub(super) fn status(&self) -> JournalStatus {
        JournalStatus {
            issued: self.issued(),
            durable: self.durable,
            checkpointed: self.checkpointed,
            barrier: self.barriers.front().copied(),
            lagging: self.lagging,
            failure: self.failure.clone(),
            last_error: self.last_error.clone(),
            unshipped_bytes: self.unshipped_bytes,
        }
    }

    pub(super) fn oldest_unshipped(&self) -> Option<Instant> {
        self.sealed
            .front()
            .map(|pending| pending.oldest)
            .or(self.open.oldest)
    }

    /// Add one call's frames to the open batch. A call's records always share a batch: a
    /// call that would carry a non-empty open batch past the spill size seals it first.
    pub(super) fn push(
        &mut self,
        config: &JournalConfig,
        first: u64,
        last: u64,
        frames: Vec<Vec<u8>>,
        now: Instant,
    ) {
        let size: usize = frames.iter().map(Vec::len).sum();
        if !self.open.is_empty() && self.open.bytes.len() + size > config.spill_bytes {
            self.seal_open();
        }
        if self.open.is_empty() {
            self.open.first_seq = first;
            self.open.oldest = Some(now);
        }
        self.open.last_seq = last;
        self.open.bytes.reserve(size);
        for frame in frames {
            self.open.bytes.extend_from_slice(&frame);
        }
        self.unshipped_bytes += size;
        if self.open.bytes.len() >= config.max_batch_bytes {
            self.seal_open();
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
        if !self.lagging {
            if let Some(oldest) = self.oldest_unshipped() {
                deadline = earliest(deadline, oldest + config.lag_bound);
            }
        }
        if let Some(at) = self.retry_at {
            deadline = earliest(deadline, at);
        }
        deadline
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
    }
}

impl Shared {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Tell every watcher what changed.
    pub(super) fn publish(&self, state: &State) {
        self.durable_hint.store(state.durable, Ordering::Release);
        self.status.send_replace(state.status());
        self.progress.notify_all();
    }

    /// Stop for good.
    pub(super) fn fail(&self, state: &mut State, reason: String) {
        if state.failure.is_none() {
            log::error!("journal stopped: {reason}");
            state.failure = Some(reason);
        }
        self.wake.notify_all();
    }

    /// Sequence and frame `prepared` as one call and add it to the open batch. On an
    /// encoding error nothing changes and the reason is returned.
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
        let mut frames = Vec::with_capacity(prepared.len());
        for (offset, record) in prepared.iter().enumerate() {
            let seq = first + offset as u64;
            let hlc = state.clock.now(wall);
            let frame = record.frame(&self.origin, seq, hlc).map_err(|error| {
                format!(
                    "journal record {seq} ({}) cannot be encoded: {error}",
                    record.kind()
                )
            })?;
            frames.push(frame);
        }
        let last = first + prepared.len() as u64 - 1;
        state.next_seq = last + 1;
        state.started = true;
        state.push(&self.config, first, last, frames, now);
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

fn refresh_lag(shared: &Shared, state: &mut State, now: Instant) {
    let lagging = state
        .oldest_unshipped()
        .is_some_and(|oldest| now.saturating_duration_since(oldest) >= shared.config.lag_bound);
    if lagging != state.lagging {
        state.lagging = lagging;
        if lagging {
            log::warn!(
                "journal lags: the oldest unshipped record is older than {:?}",
                shared.config.lag_bound
            );
        } else {
            log::info!("journal caught up");
        }
        shared.publish(state);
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
        refresh_lag(&shared, &mut state, now);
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
                    Err(error) => shared.fail(
                        &mut state,
                        format!("the sink refused to truncate through {through}: {error}"),
                    ),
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
                    Err(error) => shared.fail(
                        &mut state,
                        format!("the sink refused batch {first}..={last}: {error}"),
                    ),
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

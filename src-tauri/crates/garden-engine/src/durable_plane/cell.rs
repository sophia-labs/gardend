//! A cell that comes and goes (cloud-4: `design/storage.md` section 4, `design/edge.md`
//! section 5; `docs/durable-plane.md`, "The cell's life on the object plane").
//!
//! On the joined plane a gardend is started on demand by its graph's Durable Object, stopped
//! when idle, and its disk disappears when it stops. Three things make that a whole life, and
//! they live here:
//!
//! * **periodic checkpoints** ([`run_checkpointer`]): when the journal no checkpoint covers
//!   passes a size ([`CheckpointPolicy::journal_bytes`], 16 MiB) or its oldest record an age
//!   ([`CheckpointPolicy::max_age`], 10 minutes). A failed checkpoint is not fatal (the journal
//!   still holds everything): it backs off and retries, and `/health` says so;
//! * **the stop sequence** ([`stop_cell`]), on SIGTERM and on idle exit: admission closes with a
//!   clear error, sockets close with 4503 (reconnect), admitted work drains, the journal is
//!   sealed and shipped (from then on every acknowledged write and every applied frame is off
//!   the machine), a final checkpoint is taken, the journal truncated behind it, and the
//!   process exits 0. Each phase is bounded ([`StopBudget`]);
//! * **what a supervisor reads** ([`add_plane_json`]): the journal's head and durable position,
//!   the last checkpoint, whether one is in progress, whether the cell is stopping.
//!
//! Exit codes a supervisor sees from a cell on this plane are listed in [`exit`].

// The checkpoint policy, its reasons and ledger, what `/health` says about them, and the
// selection's handle on them (`arm_cell`, `replayed_documents`, `checkpoint_due`) live in the
// store's `durable_plane::checkpoint`, which the joined plane and the ingest barrier name. They
// are re-exported here under their old paths.
pub use super::checkpoint::{
    add_plane_json, CheckpointLedger, CheckpointPolicy, CheckpointReason,
    CHECKPOINT_JOURNAL_BYTES_ENV, CHECKPOINT_MAX_AGE_ENV, CHECKPOINT_RETRY_ENV,
};
#[cfg(not(feature = "desktop"))]
use super::checkpoint::{env_u64, wall_ms};

/// Exit codes of a gardend on the object plane (`docs/durable-plane.md`, "Exit codes").
pub mod exit {
    /// Stopped normally (a signal, or idle): every acknowledged write is in the journal, and the
    /// final checkpoint committed or (said in the log) could not be taken.
    pub const SLEPT: i32 = 0;
    /// Configuration or engine setup refused at boot (nothing was served).
    pub const CONFIG: i32 = 2;
    /// Hydrate or replay failed at boot (nothing was served).
    pub const HYDRATE: i32 = 3;
    /// Fenced: a newer epoch holds the graph (the journal or the pointer refused this cell's
    /// epoch). Nothing this process did after the fence was confirmed.
    pub const FENCED: i32 = 4;
    /// The journal stopped for another reason no retry mends (a record the sink refuses as too
    /// large, an answer only a bug explains). Also: the boot could not install its testimony
    /// writer.
    pub const JOURNAL_FAILED: i32 = 5;
    /// The stop finished without the journal's tail shipped: the sink stayed unreachable through
    /// the seal bound and no final checkpoint covered the tail. Nothing acknowledged is lost
    /// (acknowledgements wait for the journal); unacknowledged typing of the last second may be.
    pub const JOURNAL_NOT_SHIPPED: i32 = 8;
}

/// The stop sequence's drain bound, seconds (default `GARDEN_QUIESCE_TIMEOUT_SECONDS`, else 60).
pub const STOP_DRAIN_ENV: &str = "GARDEN_STOP_DRAIN_SECONDS";
/// The stop sequence's seal-and-ship bound, seconds (30).
pub const STOP_SEAL_ENV: &str = "GARDEN_STOP_SEAL_SECONDS";
/// The stop sequence's final-checkpoint bound, seconds (480).
pub const STOP_CHECKPOINT_ENV: &str = "GARDEN_STOP_CHECKPOINT_SECONDS";
/// How long boot waits for the re-projection of replayed documents before it says ready,
/// milliseconds (2000).
pub const BOOT_PROJECTION_WAIT_ENV: &str = "GARDEN_BOOT_PROJECTION_WAIT_MS";

// ---------------------------------------------------- the cell's own tasks (gardend)

#[cfg(not(feature = "desktop"))]
pub use tasks::*;

#[cfg(not(feature = "desktop"))]
mod tasks {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{exit, wall_ms, CheckpointPolicy, CheckpointReason};
    use crate::cell_durability::FlushAttemptOutcome;
    use crate::cell_durability_trace::FlushTrigger;
    use crate::cell_lifecycle::CellLifecycle;
    use crate::durable_plane::PlaneSelection;
    use crate::journal::JournalError;

    /// Run periodic checkpoints until `stop` turns true or the cell drains. Each one holds a
    /// maintenance lease while it runs (a stop waits for it, bounded by the drain; the idle
    /// clock never moves) and runs on a blocking thread. A failure backs off (5 s doubling to
    /// 5 minutes by default) and is reported on `/health`; a fenced checkpoint ends the task
    /// (the journal is then stopped, and gardend exits 4). Nothing on any other plane.
    pub async fn run_checkpointer(
        plane: PlaneSelection,
        lifecycle: Arc<CellLifecycle>,
        policy: CheckpointPolicy,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        let PlaneSelection::Object(joined) = &plane else {
            return;
        };
        log::info!(
            "periodic checkpoints: at {} bytes of journal above the newest checkpoint, or its \
             oldest record {} s old",
            policy.journal_bytes,
            policy.max_age.as_secs()
        );
        let mut retry_at: Option<Instant> = None;
        let mut backoff = policy.retry_initial;
        loop {
            tokio::select! {
                changed = stop.changed() => if changed.is_err() || *stop.borrow() { return },
                _ = tokio::time::sleep(policy.poll) => {}
            }
            if *stop.borrow() || lifecycle.is_draining() || joined.is_stopping() {
                return;
            }
            if retry_at.is_some_and(|at| Instant::now() < at) {
                continue;
            }
            let Some(reason) = plane.checkpoint_due(&policy) else {
                continue;
            };
            if joined.journal_handle().status().failure.is_some() {
                return;
            }
            let Ok(lease) = lifecycle.begin_maintenance("object-checkpoint") else {
                return;
            };
            log::info!("periodic checkpoint ({})", reason.name());
            let worker = joined.clone();
            let started = Instant::now();
            let result = crate::app_runtime::async_runtime::spawn_blocking(move || {
                worker.run_checkpoint(reason, FlushTrigger::RpoCeiling)
            })
            .await
            .unwrap_or_else(|error| Err(format!("checkpoint task panicked: {error}")));
            drop(lease);
            match result {
                Ok((_, FlushAttemptOutcome::Published)) => {
                    log::info!(
                        "periodic checkpoint ({}) committed in {} ms",
                        reason.name(),
                        started.elapsed().as_millis()
                    );
                    retry_at = None;
                    backoff = policy.retry_initial;
                }
                Ok((_, FlushAttemptOutcome::ConfirmedClean | FlushAttemptOutcome::Deferred)) => {
                    // Nothing new to commit (or the capture gave way to writers): look again
                    // after the first retry delay, not at every poll.
                    retry_at = Some(Instant::now() + policy.retry_initial);
                }
                Ok((_, FlushAttemptOutcome::Fenced)) => {
                    log::error!(
                        "periodic checkpoint refused: this cell is fenced (a successor holds \
                         the graph); no more checkpoints"
                    );
                    return;
                }
                Err(error) => {
                    log::warn!(
                        "periodic checkpoint ({}) failed: {error}; the journal still holds \
                         everything; retrying in {} s",
                        reason.name(),
                        backoff.as_secs()
                    );
                    retry_at = Some(Instant::now() + backoff);
                    joined
                        .checkpoint_ledger()
                        .retry_at(Some(wall_ms() + backoff.as_millis() as u64));
                    backoff = (backoff * 2).min(policy.retry_max);
                }
            }
        }
    }

    /// How long each phase of the stop may take (`design/storage.md` section 4.3). The sum
    /// of the defaults (about 9.5 minutes) leaves more than five of Cloudflare's fifteen.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct StopBudget {
        /// Admitted requests and open sockets finish (sockets are told to reconnect).
        pub drain: Duration,
        /// The dirty rooms are written and the journal is sealed and shipped.
        pub seal: Duration,
        /// The final checkpoint.
        pub checkpoint: Duration,
        /// The truncation the final checkpoint owes, and its marker, reach the sink.
        pub settle: Duration,
    }

    impl StopBudget {
        /// From [`super::STOP_DRAIN_ENV`] (else `GARDEN_QUIESCE_TIMEOUT_SECONDS`, else 60),
        /// [`super::STOP_SEAL_ENV`] (30) and [`super::STOP_CHECKPOINT_ENV`] (480); settle 10.
        pub fn from_env() -> Self {
            let seconds = |name: &str| super::env_u64(name).filter(|value| *value > 0);
            StopBudget {
                drain: Duration::from_secs(
                    seconds(super::STOP_DRAIN_ENV)
                        .or_else(|| seconds("GARDEN_QUIESCE_TIMEOUT_SECONDS"))
                        .unwrap_or(60),
                ),
                seal: Duration::from_secs(seconds(super::STOP_SEAL_ENV).unwrap_or(30)),
                checkpoint: Duration::from_secs(seconds(super::STOP_CHECKPOINT_ENV).unwrap_or(480)),
                settle: Duration::from_secs(10),
            }
        }
    }

    /// How the final checkpoint ended.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum FinalCheckpoint {
        /// A new checkpoint is current; the journal at or below its watermark was dropped.
        Committed {
            seq: Option<u64>,
            watermark: Option<u64>,
        },
        /// The newest checkpoint already held everything.
        Unchanged,
        /// Not taken (why); the journal holds everything it would have covered.
        Skipped(String),
        /// Attempted and failed (why); the journal holds everything.
        Failed(String),
        /// Refused on the epoch: a successor holds the graph.
        Fenced,
    }

    /// What [`stop_cell`] did, for the log, the testimony and the exit code.
    #[derive(Debug, Clone)]
    pub struct StopReport {
        pub exit_code: i32,
        /// Admitted work finished inside the drain bound.
        pub drained: bool,
        /// Every record issued before the seal is in the sink (or covered by the checkpoint).
        pub journal_durable: bool,
        pub journal_error: Option<String>,
        pub final_checkpoint: FinalCheckpoint,
        /// A second signal asked the stop to hurry.
        pub hurried: bool,
        pub drain_ms: u64,
        pub seal_ms: u64,
        pub checkpoint_ms: u64,
        pub total_ms: u64,
    }

    async fn hurried(rx: &mut tokio::sync::watch::Receiver<bool>) {
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    /// The stop sequence on the object plane, after a signal or the idle rule
    /// (`design/storage.md` section 4.3):
    ///
    /// 1. **Admission closes.** New writes are refused before any effect with "storage
    ///    unavailable: the cell is stopping; retry shortly"; new HTTP requests get `503
    ///    cell_draining`; every socket on a journaled room is closed with 4503 ("the cell is
    ///    stopping; reconnect"), and the client's next connection re-sends what it holds.
    /// 2. **Drain** (≤ `budget.drain`): admitted requests finish (their writes are confirmed or
    ///    refused), background work in flight ends.
    /// 3. **Seal and ship** (≤ `budget.seal`): the dirty rooms are written, the open batch is
    ///    sealed, every batch is committed in the sink. From here nothing acknowledged or
    ///    applied is only on this machine.
    /// 4. **Final checkpoint** (≤ `budget.checkpoint`): it shortens the next boot's replay; if it
    ///    cannot be taken (the object store is unreachable, the bound passes), the stop goes on:
    ///    the journal alone recovers the graph, and the log says so.
    /// 5. **Truncate** (≤ `budget.settle`): the journal ships the truncation the checkpoint owes
    ///    (the Durable Object's commit has already dropped those rows) and the checkpoint marker.
    ///
    /// A second SIGTERM or SIGINT (`hurry`) never interrupts a file or a request: it ends the
    /// drain wait at once and, once the journal is sealed and shipped, stops waiting for the
    /// final checkpoint (the process then exits, as a kill at that step would, which the
    /// design shows loses nothing). Exit code: [`exit::SLEPT`] (0); [`exit::FENCED`] (4) when
    /// the journal or the pointer refused the epoch; [`exit::JOURNAL_FAILED`] (5) when the
    /// journal stopped otherwise; [`exit::JOURNAL_NOT_SHIPPED`] (8) when the tail never reached
    /// the sink and no checkpoint covered it.
    pub async fn stop_cell(
        plane: &PlaneSelection,
        app: &crate::app_runtime::AppHandle,
        lifecycle: &Arc<CellLifecycle>,
        reason: &str,
        budget: StopBudget,
        mut hurry: tokio::sync::watch::Receiver<bool>,
    ) -> StopReport {
        let started = Instant::now();
        let mut report = StopReport {
            exit_code: exit::SLEPT,
            drained: false,
            journal_durable: false,
            journal_error: None,
            final_checkpoint: FinalCheckpoint::Skipped("not reached".into()),
            hurried: false,
            drain_ms: 0,
            seal_ms: 0,
            checkpoint_ms: 0,
            total_ms: 0,
        };
        let PlaneSelection::Object(joined) = plane else {
            report.final_checkpoint = FinalCheckpoint::Skipped("not the object plane".into());
            return report;
        };
        crate::cell_boot::mark_stopping(reason);
        joined.begin_stopping();
        lifecycle.begin_draining();
        log::info!(
            "stop ({reason}): admission closed; draining (at most {} s), then seal and ship \
             (at most {} s), then the final checkpoint (at most {} s)",
            budget.drain.as_secs(),
            budget.seal.as_secs(),
            budget.checkpoint.as_secs()
        );

        // 2. Drain.
        let drain_started = Instant::now();
        report.drained = tokio::select! {
            quiet = lifecycle.wait_for_quiescence(budget.drain) => quiet,
            _ = hurried(&mut hurry) => {
                report.hurried = true;
                log::warn!("stop: a second signal: no more waiting for admitted work");
                false
            }
        };
        report.drain_ms = drain_started.elapsed().as_millis() as u64;
        if !report.drained && !report.hurried {
            log::warn!(
                "stop: admitted work did not finish within {} s ({:?}); going on",
                budget.drain.as_secs(),
                lifecycle.snapshot()
            );
        }

        // 3. The rooms, then seal and ship.
        let seal_started = Instant::now();
        match tokio::time::timeout(budget.seal, crate::headless::flush_dirty_rooms(app)).await {
            Ok(0) => {}
            Ok(rooms) => log::info!("stop: wrote {rooms} dirty rooms"),
            Err(_) => log::warn!(
                "stop: writing the dirty rooms passed {} s",
                budget.seal.as_secs()
            ),
        }
        let journal = joined.journal_handle().clone();
        let seal = budget
            .seal
            .saturating_sub(seal_started.elapsed())
            .max(Duration::from_secs(1));
        let sealed =
            crate::app_runtime::async_runtime::spawn_blocking(move || journal.seal_and_ship(seal))
                .await
                .unwrap_or_else(|error| {
                    Err(JournalError::Invalid(format!(
                        "seal task panicked: {error}"
                    )))
                });
        report.seal_ms = seal_started.elapsed().as_millis() as u64;
        match sealed {
            Ok(()) => {
                report.journal_durable = true;
                log::info!(
                    "stop: journal sealed and shipped through {} in {} ms: every acknowledged \
                     write is stored off this machine",
                    joined.journal_handle().status().durable,
                    report.seal_ms
                );
            }
            Err(JournalError::Failed(why)) => {
                // Terminal: a fenced cell's checkpoint would be the zombie write, and an
                // unfenced one's journal can no longer be truncated behind it.
                let fenced = joined.journal_handle().status().fenced;
                report.exit_code = if fenced {
                    exit::FENCED
                } else {
                    exit::JOURNAL_FAILED
                };
                report.journal_error = Some(why.clone());
                report.final_checkpoint =
                    FinalCheckpoint::Skipped(format!("the journal stopped: {why}"));
                report.total_ms = started.elapsed().as_millis() as u64;
                log::error!(
                    "stop: the journal stopped ({}): {why}; no final checkpoint",
                    if fenced { "fenced" } else { "not fenced" }
                );
                return report;
            }
            Err(other) => {
                report.journal_error = Some(other.to_string());
                log::error!(
                    "stop: the journal's tail did not reach the sink within {} s ({other}); \
                     trying the final checkpoint, which would cover it",
                    budget.seal.as_secs()
                );
            }
        }

        // 4. The final checkpoint.
        let checkpoint_started = Instant::now();
        if report.hurried && report.journal_durable {
            report.final_checkpoint = FinalCheckpoint::Skipped(
                "a second signal: the journal is shipped and holds everything".into(),
            );
        } else {
            let worker = joined.clone();
            let task = crate::app_runtime::async_runtime::spawn_blocking(move || {
                worker.run_checkpoint(CheckpointReason::Stop, FlushTrigger::FinalShutdown)
            });
            let outcome = tokio::select! {
                joined = tokio::time::timeout(budget.checkpoint, task) => match joined {
                    Ok(Ok(result)) => Some(result),
                    Ok(Err(error)) => Some(Err(format!("checkpoint task panicked: {error}"))),
                    Err(_) => None,
                },
                _ = async {
                    if report.journal_durable { hurried(&mut hurry).await } else { std::future::pending().await }
                } => {
                    report.hurried = true;
                    report.final_checkpoint = FinalCheckpoint::Skipped(
                        "a second signal: the journal is shipped and holds everything".into(),
                    );
                    None
                }
            };
            report.final_checkpoint = match outcome {
                Some(Ok((_, FlushAttemptOutcome::Published))) => {
                    let pointer = joined.object().committed_pointer();
                    FinalCheckpoint::Committed {
                        seq: pointer.as_ref().map(|record| record.seq),
                        watermark: pointer.and_then(|record| record.journal_watermark),
                    }
                }
                Some(Ok((_, FlushAttemptOutcome::ConfirmedClean))) => FinalCheckpoint::Unchanged,
                Some(Ok((_, FlushAttemptOutcome::Fenced))) => FinalCheckpoint::Fenced,
                Some(Ok((_, FlushAttemptOutcome::Deferred))) => {
                    FinalCheckpoint::Failed("the capture gave way to writers".into())
                }
                Some(Err(error)) => FinalCheckpoint::Failed(error),
                None if report.hurried => report.final_checkpoint.clone(),
                None => FinalCheckpoint::Failed(format!(
                    "not finished within {} s",
                    budget.checkpoint.as_secs()
                )),
            };
        }
        report.checkpoint_ms = checkpoint_started.elapsed().as_millis() as u64;
        match &report.final_checkpoint {
            FinalCheckpoint::Committed { seq, watermark } => log::info!(
                "stop: final checkpoint {} committed (journal watermark {}) in {} ms",
                seq.map_or("?".into(), |seq| seq.to_string()),
                watermark.map_or("none".into(), |w| w.to_string()),
                report.checkpoint_ms
            ),
            FinalCheckpoint::Unchanged => {
                log::info!("stop: the newest checkpoint already holds everything")
            }
            FinalCheckpoint::Skipped(why) => log::warn!(
                "stop: no final checkpoint ({why}); the next boot replays the journal above the \
                 newest checkpoint"
            ),
            FinalCheckpoint::Failed(why) => log::warn!(
                "stop: the final checkpoint could not be taken ({why}); the journal holds every \
                 acknowledged write, and the next boot replays it"
            ),
            FinalCheckpoint::Fenced => log::error!(
                "stop: the final checkpoint was refused on the epoch: a successor holds the graph"
            ),
        }

        // 5. Truncate behind a committed checkpoint (and ship its marker).
        let committed = matches!(report.final_checkpoint, FinalCheckpoint::Committed { .. });
        if committed {
            let journal = joined.journal_handle().clone();
            let settle = budget.settle;
            let settled = crate::app_runtime::async_runtime::spawn_blocking(move || {
                journal.seal_and_ship(settle)
            })
            .await;
            match settled {
                Ok(Ok(())) => {
                    if !report.journal_durable {
                        // The checkpoint covered the tail the seal could not ship, and the sink
                        // took what followed it.
                        report.journal_durable = true;
                    }
                }
                Ok(Err(error)) => log::warn!(
                    "stop: the journal did not settle behind the checkpoint ({error}); the \
                     checkpoint holds everything through its watermark"
                ),
                Err(error) => log::warn!("stop: settle task panicked: {error}"),
            }
        }

        report.exit_code = match &report.final_checkpoint {
            FinalCheckpoint::Fenced => exit::FENCED,
            _ if joined.journal_handle().status().fenced => exit::FENCED,
            _ if report.journal_durable || committed => exit::SLEPT,
            _ => exit::JOURNAL_NOT_SHIPPED,
        };
        report.total_ms = started.elapsed().as_millis() as u64;
        log::info!(
            "stop ({reason}) done in {} ms: drain {} ms{}, seal {} ms, final checkpoint {} ms; \
             exit {}",
            report.total_ms,
            report.drain_ms,
            if report.drained { "" } else { " (not quiet)" },
            report.seal_ms,
            report.checkpoint_ms,
            report.exit_code
        );
        report
    }

    /// Start re-projecting, in the background, the documents the boot's replay changed
    /// (`flush_ops::boot_reprojection`), and wait at most `wait` for it before returning: a
    /// small replay is then done before the cell says ready, a large one goes on behind a
    /// ready cell whose reads of those documents answer "projection pending" promptly.
    /// Returns how many documents are still pending.
    pub async fn reproject_replayed_documents(
        plane: &PlaneSelection,
        app: &crate::app_runtime::AppHandle,
        lifecycle: &Arc<CellLifecycle>,
        wait: Duration,
    ) -> usize {
        let documents = plane.replayed_documents();
        if documents.is_empty() {
            return 0;
        }
        let total = documents.len();
        crate::cell_boot::projection_total(total as u64);
        let started = Instant::now();
        log::info!("boot: re-projecting {total} replayed documents in the background");
        let task = crate::crdt_engine::flush_ops::boot_reprojection::start(
            app.clone(),
            documents,
            lifecycle.clone(),
            Arc::new(move |(graph, document), result| {
                crate::cell_boot::projection_one_done();
                if let Err(error) = result {
                    log::warn!(
                        "boot: re-projection of {graph}/{document} failed ({error}); its next \
                         read takes the ordinary fence"
                    );
                }
            }),
        );
        let finished = tokio::time::timeout(wait, task).await.is_ok();
        let pending = crate::crdt_engine::flush_ops::boot_reprojection::pending_count();
        if finished {
            log::info!(
                "boot: {total} replayed documents re-projected in {} ms",
                started.elapsed().as_millis()
            );
        } else {
            log::info!(
                "boot: {pending} of {total} replayed documents still re-projecting after {} ms; \
                 ready now, and their reads answer projection pending until each is done",
                started.elapsed().as_millis()
            );
        }
        pending
    }
}

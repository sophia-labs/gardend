//! What a cell's checkpoints are and what `/health` says about them: the policy, the reasons,
//! the ledger the joined plane keeps, and the selection's handle on them. The cell's own tasks
//! (the checkpointer and the stop sequence) live in `durable_plane::cell`, above the store; this
//! is the part the store itself names (the joined plane, the ingest barrier, `cell_boot`).

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::joined::{JoinedPlane, WeakJoinedPlane};
use super::object::pointer::PointerRecord;
use super::PlaneSelection;
use crate::cell_durability::{FlushAttemptOutcome, FlushOutcome};

/// The size trigger, bytes of journal above the newest checkpoint.
pub const CHECKPOINT_JOURNAL_BYTES_ENV: &str = "GARDEN_CHECKPOINT_JOURNAL_BYTES";
/// The age trigger, seconds the oldest uncovered record may wait.
pub const CHECKPOINT_MAX_AGE_ENV: &str = "GARDEN_CHECKPOINT_MAX_AGE_SECONDS";
/// The first retry delay after a failed periodic checkpoint, seconds (doubling to 5 minutes).
pub const CHECKPOINT_RETRY_ENV: &str = "GARDEN_CHECKPOINT_RETRY_SECONDS";

/// A positive whole number from the environment (unset or malformed: `None`). Also read by the
/// cell's stop budget (`durable_plane::cell`).
pub fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Wall-clock milliseconds since the epoch (0 if the clock is before it).
pub fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

// ------------------------------------------------------------------- policy

/// When a periodic checkpoint is due, and how a failed one is retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointPolicy {
    /// Checkpoint once the journal above the newest checkpoint holds this many bytes (16 MiB).
    pub journal_bytes: u64,
    /// Checkpoint once the oldest record above it is this old (10 minutes).
    pub max_age: Duration,
    /// How often the triggers are read (1 s).
    pub poll: Duration,
    /// After a failure: first retry delay (5 s), doubling up to `retry_max` (5 minutes).
    pub retry_initial: Duration,
    pub retry_max: Duration,
}

impl Default for CheckpointPolicy {
    fn default() -> Self {
        CheckpointPolicy {
            journal_bytes: 16 * 1024 * 1024,
            max_age: Duration::from_secs(600),
            poll: Duration::from_secs(1),
            retry_initial: Duration::from_secs(5),
            retry_max: Duration::from_secs(300),
        }
    }
}

impl CheckpointPolicy {
    /// The defaults, with [`CHECKPOINT_JOURNAL_BYTES_ENV`], [`CHECKPOINT_MAX_AGE_ENV`] and
    /// [`CHECKPOINT_RETRY_ENV`] read where set (0 or malformed: the default).
    pub fn from_env() -> Self {
        let default = Self::default();
        let retry_initial = env_u64(CHECKPOINT_RETRY_ENV)
            .filter(|seconds| *seconds > 0)
            .map(Duration::from_secs)
            .unwrap_or(default.retry_initial);
        CheckpointPolicy {
            journal_bytes: env_u64(CHECKPOINT_JOURNAL_BYTES_ENV)
                .filter(|bytes| *bytes > 0)
                .unwrap_or(default.journal_bytes),
            max_age: env_u64(CHECKPOINT_MAX_AGE_ENV)
                .filter(|seconds| *seconds > 0)
                .map(Duration::from_secs)
                .unwrap_or(default.max_age),
            retry_initial,
            retry_max: default.retry_max.max(retry_initial),
            ..default
        }
    }
}

/// Why a checkpoint ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointReason {
    /// The journal above the newest checkpoint passed the size trigger.
    JournalBytes,
    /// Its oldest record passed the age trigger.
    JournalAge,
    /// An ingest barrier owes one (a bulk load, an imported profile; `hooks::request_checkpoint`).
    Barrier,
    /// The stop sequence's final checkpoint.
    Stop,
}

impl CheckpointReason {
    pub fn name(self) -> &'static str {
        match self {
            Self::JournalBytes => "journal-bytes",
            Self::JournalAge => "journal-age",
            Self::Barrier => "barrier",
            Self::Stop => "stop",
        }
    }
}

// ------------------------------------------------------------------- ledger

/// What this process's checkpoints did, for `/health` (kept by the joined plane).
#[derive(Debug, Default)]
pub struct CheckpointLedger {
    in_progress: Option<(CheckpointReason, u64)>,
    committed: u64,
    last_outcome: Option<(&'static str, CheckpointReason, u64)>,
    last_error: Option<(String, u64)>,
    consecutive_failures: u32,
    next_retry_at_ms: Option<u64>,
}

impl CheckpointLedger {
    pub fn started(&mut self, reason: CheckpointReason) {
        self.in_progress = Some((reason, wall_ms()));
    }

    pub fn finished(
        &mut self,
        reason: CheckpointReason,
        result: &Result<(FlushOutcome, FlushAttemptOutcome), String>,
        _pointer: Option<&PointerRecord>,
    ) {
        self.in_progress = None;
        let now = wall_ms();
        match result {
            Ok((_, outcome)) => {
                let name = match outcome {
                    FlushAttemptOutcome::Published => {
                        self.committed += 1;
                        "committed"
                    }
                    FlushAttemptOutcome::ConfirmedClean => "unchanged",
                    FlushAttemptOutcome::Deferred => "deferred",
                    FlushAttemptOutcome::Fenced => "fenced",
                };
                self.last_outcome = Some((name, reason, now));
                if matches!(
                    outcome,
                    FlushAttemptOutcome::Published | FlushAttemptOutcome::ConfirmedClean
                ) {
                    self.consecutive_failures = 0;
                    self.next_retry_at_ms = None;
                }
            }
            Err(error) => {
                self.last_outcome = Some(("failed", reason, now));
                self.last_error = Some((error.clone(), now));
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            }
        }
    }

    pub fn retry_at(&mut self, at_ms: Option<u64>) {
        self.next_retry_at_ms = at_ms;
    }

    #[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))] // `/health` reads the field; the tests ask
    pub fn in_progress(&self) -> bool {
        self.in_progress.is_some()
    }
}

// ------------------------------------------------------------- what /health says

static REGISTERED: Mutex<Option<WeakJoinedPlane>> = Mutex::new(None);

fn registered() -> Option<JoinedPlane> {
    REGISTERED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(WeakJoinedPlane::upgrade)
}

/// Add the plane's part of the `cell` object `/health` carries: the journal (head, durable
/// position, what no checkpoint covers), the checkpoints (the newest committed, the one in
/// progress, the last error and when the next retry is), and whether the plane is stopping.
/// `plane` defaults to the one gardend armed ([`PlaneSelection::arm_cell`]); none: nothing.
pub fn add_plane_json(cell: &mut serde_json::Value, plane: Option<&JoinedPlane>) {
    let Some(plane) = plane.cloned().or_else(registered) else {
        return;
    };
    let Some(object) = cell.as_object_mut() else {
        return;
    };
    let journal = plane.journal_handle();
    let status = journal.status();
    let uncovered = journal.uncovered();
    object.insert(
        "journal".into(),
        serde_json::json!({
            "head": status.issued,
            "durable": status.durable,
            "checkpointed": status.checkpointed,
            "lagging": status.lagging,
            "barrier": status.barrier,
            "unshippedBytes": status.unshipped_bytes,
            "uncoveredBytes": uncovered.bytes,
            "oldestUncoveredAgeMs": uncovered.oldest_age.map(|age| age.as_millis() as u64),
            "failure": status.failure,
            "fenced": status.fenced,
            "lastError": status.last_error,
        }),
    );
    let pointer = plane.object().committed_pointer();
    let ledger = plane.checkpoint_ledger();
    object.insert(
        "checkpoint".into(),
        serde_json::json!({
            "inProgress": ledger.in_progress.is_some(),
            "inProgressReason": ledger.in_progress.map(|(reason, _)| reason.name()),
            "inProgressSinceMs": ledger.in_progress.map(|(_, since)| since),
            "lastSeq": pointer.as_ref().map(|record| record.seq),
            "lastEpoch": pointer.as_ref().map(|record| record.epoch),
            "lastWatermark": pointer.as_ref().and_then(|record| record.journal_watermark),
            "lastCommittedAtMs": pointer.as_ref().map(|record| record.committed_ms),
            "committedByThisCell": ledger.committed,
            "lastOutcome": ledger.last_outcome.map(|(outcome, _, _)| outcome),
            "lastReason": ledger.last_outcome.map(|(_, reason, _)| reason.name()),
            "lastAttemptAtMs": ledger.last_outcome.map(|(_, _, at)| at),
            "lastError": ledger.last_error.as_ref().map(|(error, _)| error.clone()),
            "lastErrorAtMs": ledger.last_error.as_ref().map(|(_, at)| *at),
            "consecutiveFailures": ledger.consecutive_failures,
            "nextRetryAtMs": ledger.next_retry_at_ms,
        }),
    );
    drop(ledger);
    if plane.is_stopping() {
        object.insert("stopping".into(), serde_json::Value::Bool(true));
    }
}

// --------------------------------------------------------- the selection's handle

impl PlaneSelection {
    /// On the object plane: this process is a cell that comes and goes. Its life is reported
    /// on `/health` from now on (`cell_boot`), and the plane is the one that report reads.
    /// `false` (nothing done) on every other plane.
    pub fn arm_cell(&self) -> bool {
        let Self::Object(plane) = self else {
            return false;
        };
        *REGISTERED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(plane.downgrade());
        crate::cell_boot::arm();
        true
    }

    /// The documents the boot's replay changed (graph id, document id); empty on other planes.
    pub fn replayed_documents(&self) -> Vec<(String, String)> {
        match self {
            Self::Object(plane) => plane.replayed_documents(),
            _ => Vec::new(),
        }
    }

    /// Which periodic trigger has fired, if any (never on other planes).
    pub fn checkpoint_due(&self, policy: &CheckpointPolicy) -> Option<CheckpointReason> {
        let Self::Object(plane) = self else {
            return None;
        };
        let uncovered = plane.journal_handle().uncovered();
        if uncovered.bytes >= policy.journal_bytes {
            Some(CheckpointReason::JournalBytes)
        } else if uncovered
            .oldest_age
            .is_some_and(|age| age >= policy.max_age)
        {
            Some(CheckpointReason::JournalAge)
        } else {
            None
        }
    }
}

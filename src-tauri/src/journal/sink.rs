//! The durable end of the journal: sealed batches, the fence they are appended under, and
//! the three operations a remote durable log needs.

use std::fmt;

use sha2::{Digest, Sha256};

use super::record::{decode_batch, DecodedRecord, RecordError};
use crate::durable_plane::JournalSeq;

/// What makes an append conditional: the epoch the authority minted when it started this
/// process, and the holder token it handed over with it. A sink refuses an append, a
/// truncation or a part upload whose fence is not its current one, so a process that has
/// been superseded can never make anything durable, and so can never acknowledge it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fence {
    pub(crate) epoch: u64,
    pub(crate) holder: String,
}

impl Fence {
    pub(crate) fn new(epoch: u64, holder: impl Into<String>) -> Fence {
        Fence {
            epoch,
            holder: holder.into(),
        }
    }
}

/// A sealed batch: the records `first_seq..=last_seq`, every one of them, as concatenated
/// record frames. A batch is a cut (design section 3.1): it holds everything sequenced
/// before its seal and after the previous batch, and it commits whole or not at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub(crate) first_seq: JournalSeq,
    pub(crate) last_seq: JournalSeq,
    /// The epoch the batch was sealed and appended under.
    pub(crate) epoch: u64,
    /// Wall-clock milliseconds at the seal.
    pub(crate) sealed_ms: u64,
    pub(crate) bytes: Vec<u8>,
}

impl Batch {
    /// Lowercase hex SHA-256 of the batch bytes: what idempotent retries compare, and
    /// what a receiver can check with WebCrypto.
    pub(crate) fn digest(&self) -> String {
        sha256_hex(&self.bytes)
    }

    /// The batch's records, checked dense from `first_seq` to `last_seq`.
    pub(crate) fn records(&self) -> Result<Vec<DecodedRecord>, RecordError> {
        decode_batch(self.first_seq.0, self.last_seq.0, &self.bytes)
    }
}

/// Lowercase hex SHA-256.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A successful append.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppendOutcome {
    /// The batch is committed now.
    Committed,
    /// The same batch (same range, same digest) was already committed: a retry after a
    /// lost reply.
    Duplicate,
    /// A checkpoint already covers every record of the batch; nothing was stored.
    Covered,
}

/// Why a sink operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SinkError {
    /// The sink could not be reached or could not answer now. Retry the same request.
    Unavailable(String),
    /// The fence is not the sink's current one: another process holds the graph. Terminal.
    Fenced {
        current: Option<u64>,
        detail: String,
    },
    /// The request contradicts what the sink holds (an overlap with a different digest, a
    /// gap, a protocol answer this build does not understand). Only a bug explains it.
    /// Terminal.
    Conflict(String),
    /// What the sink returned fails its own checksums.
    Corrupt(String),
    /// The sink refused the request as too large (HTTP 413). The shipper splits the batch at
    /// a record boundary and sends the halves; a batch of one record that is still refused is
    /// terminal.
    TooLarge(String),
}

impl SinkError {
    pub(crate) fn is_retryable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

impl fmt::Display for SinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(formatter, "journal sink unavailable: {detail}"),
            Self::Fenced { current, detail } => match current {
                Some(current) => write!(
                    formatter,
                    "journal sink fenced this process (current epoch {current}): {detail}"
                ),
                None => write!(formatter, "journal sink fenced this process: {detail}"),
            },
            Self::Conflict(detail) => write!(formatter, "journal sink conflict: {detail}"),
            Self::Corrupt(detail) => {
                write!(formatter, "journal sink returned damaged data: {detail}")
            }
            Self::TooLarge(detail) => write!(
                formatter,
                "journal sink refused a batch as too large: {detail}"
            ),
        }
    }
}

impl std::error::Error for SinkError {}

/// One page of a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadPage {
    /// Whole committed batches with `last_seq > after`, in order.
    pub(crate) batches: Vec<Batch>,
    /// The last sequence committed in the sink (0: none).
    pub(crate) head: JournalSeq,
    /// Every record at or below the floor is covered by a checkpoint and was dropped.
    pub(crate) floor: JournalSeq,
    /// More batches follow this page.
    pub(crate) more: bool,
}

/// A durable log of batches. Batches are contiguous: an append is accepted only when its
/// first sequence is `max(head, floor) + 1`, so what the sink holds is always a prefix of
/// the journal cut at a batch boundary.
pub(crate) trait JournalSink: Send + Sync {
    /// Append `batch` if `fence` is the sink's current fence. Idempotent: the same batch
    /// again answers [`AppendOutcome::Duplicate`], a batch at or below the floor
    /// [`AppendOutcome::Covered`].
    fn append(&self, fence: &Fence, batch: &Batch) -> Result<AppendOutcome, SinkError>;

    /// Committed batches whose `last_seq > after`, in order, about `max_bytes` of them
    /// (always at least one when any exists). Not fenced: reading is harmless.
    fn read_after(&self, after: JournalSeq, max_bytes: usize) -> Result<ReadPage, SinkError>;

    /// Drop every batch with `last_seq <= through` and raise the floor to `through`,
    /// because a committed checkpoint covers them. Fenced; idempotent.
    fn truncate(&self, fence: &Fence, through: JournalSeq) -> Result<(), SinkError>;
}

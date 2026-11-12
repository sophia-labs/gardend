//! The journal behind the `DurablePlane` seam: [`JournaledPlane`] wraps a plane that owns
//! hydration and checkpoints (the object plane) and answers the journal-facing operations
//! (`journal`, `durable`, `seal_and_ship`, `ingest_barrier`, `replay`) from a [`Journal`]
//! with a sink. `NoPlane` and `LocalSnapshotPlane` are untouched: neither keeps a journal.
//!
//! The seam's `JournalRecord`s are converted to journal [`Record`]s with paths relative
//! to the profile. Two of them carry less than replay needs; until the write-path lane
//! extends them (see `docs/journal.md`), the adapter stands in an ingest barrier for the
//! write, which makes it durable only once a checkpoint covers the disk:
//!
//! * `Ledger` has neither the stream's directory nor, for `Appended`, the frame bytes;
//! * `FileAppend` has no offset, so the adapter reads the file's length after the
//!   append, which is right only while appends to that path are serialized.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::record::{check_relative, Record};
use super::replay::{self, Appliers};
use super::sink::JournalSink;
use super::{Journal, ResumePoint};
use crate::cell_durability::{Capture, HydrateOutcome};
use crate::cell_durability_trace::FlushTrace;
use crate::durable_plane::{
    CheckpointBase, CheckpointOutcome, CheckpointStart, ColdFetch, DurablePlane, DurableWait,
    JournalRecord, JournalSeq, PlaneKind,
};

/// What a plane that pairs with a journal must say about its checkpoints.
pub(crate) trait CheckpointLog: DurablePlane {
    /// The journal watermark `W` of the checkpoint the last `hydrate` restored:
    /// `JournalSeq(0)` when it restored none.
    fn hydrated_watermark(&self) -> JournalSeq;
}

/// A plane with a journal. See the module documentation.
pub(crate) struct JournaledPlane<P> {
    inner: P,
    journal: Arc<Journal>,
    sink: Arc<dyn JournalSink>,
    profile_dir: PathBuf,
    appliers: Appliers,
    seal_timeout: Duration,
    replay_page_bytes: usize,
}

impl<P: CheckpointLog> JournaledPlane<P> {
    pub(crate) fn new(
        inner: P,
        journal: Arc<Journal>,
        sink: Arc<dyn JournalSink>,
        profile_dir: PathBuf,
    ) -> JournaledPlane<P> {
        JournaledPlane {
            inner,
            journal,
            sink,
            profile_dir,
            appliers: Appliers::default(),
            seal_timeout: Duration::from_secs(30),
            replay_page_bytes: 8 * 1024 * 1024,
        }
    }

    /// The appliers replay uses; file and Y.Doc appliers for the profile fill any gap.
    pub(crate) fn with_appliers(mut self, appliers: Appliers) -> JournaledPlane<P> {
        self.appliers = appliers;
        self
    }

    /// How long the stop sequence's seal and ship may take (30 s, design section 4.3).
    pub(crate) fn with_seal_timeout(mut self, timeout: Duration) -> JournaledPlane<P> {
        self.seal_timeout = timeout;
        self
    }

    pub(crate) fn inner(&self) -> &P {
        &self.inner
    }

    pub(crate) fn journal_handle(&self) -> &Arc<Journal> {
        &self.journal
    }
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

fn convert<'r>(profile_dir: &Path, record: &JournalRecord<'r>) -> Converted<'r> {
    let path = match *record {
        JournalRecord::Ydoc { room, .. } => room,
        JournalRecord::Ledger { vocab, origin, .. } => {
            return Converted::Unjournaled(format!(
                "ledger record {vocab}/{origin}: the hook carries neither the stream's directory \
                 nor the frame bytes replay needs"
            ))
        }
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
    match *record {
        JournalRecord::Ydoc { update, .. } => Converted::Records(vec![Record::Ydoc {
            room: Cow::Owned(rel),
            update: Cow::Borrowed(update),
        }]),
        JournalRecord::FilePut { bytes, .. } => Converted::Records(Record::put(rel, bytes)),
        // A copy or a new link: what matters is the bytes the target now holds (replaying
        // "copy source" would copy whatever the source holds at replay time).
        JournalRecord::FileCopy { path, .. } => match std::fs::read(path) {
            Ok(bytes) => Converted::Records(Record::put_owned(rel, bytes)),
            Err(error) => {
                Converted::Unjournaled(format!("read {} after its copy: {error}", path.display()))
            }
        },
        JournalRecord::FileAppend { path, bytes } => match std::fs::metadata(path) {
            Ok(metadata) => match metadata.len().checked_sub(bytes.len() as u64) {
                Some(offset) => Converted::Records(vec![Record::write_at(rel, offset, bytes)]),
                None => Converted::Unjournaled(format!(
                    "{} is shorter than the bytes just appended to it",
                    path.display()
                )),
            },
            Err(error) => {
                Converted::Unjournaled(format!("stat {} after its append: {error}", path.display()))
            }
        },
        JournalRecord::FileRemove { .. } => Converted::Records(vec![Record::remove(rel)]),
        JournalRecord::TreeRemove { .. } => Converted::Records(vec![Record::remove_tree(rel)]),
        JournalRecord::Ledger { .. } => Converted::Outside,
    }
}

impl<P: CheckpointLog> DurablePlane for JournaledPlane<P> {
    fn kind(&self) -> PlaneKind {
        self.inner.kind()
    }

    fn hydrate(&self, profile_dir: &Path) -> Result<HydrateOutcome, String> {
        self.inner.hydrate(profile_dir)
    }

    /// Replay the sink's batches above the hydrated checkpoint, then continue the journal's
    /// sequence above them. Run before `boot_write_epoch` is read (design section 4.4).
    fn replay(&self, profile_dir: &Path) -> Result<(), String> {
        self.inner.replay(profile_dir)?;
        let after = self.inner.hydrated_watermark();
        let appliers = self.appliers.clone().or_profile(profile_dir);
        let report = replay::replay(&*self.sink, after, &appliers, self.replay_page_bytes)
            .map_err(|error| format!("journal replay above {}: {error}", after.0))?;
        log::info!(
            "journal replayed {} records in {} batches above {} (head {}, floor {})",
            report.records,
            report.batches,
            after.0,
            report.head.0,
            report.floor.0
        );
        self.journal
            .resume(ResumePoint {
                head: report.head,
                floor: report.floor,
                checkpoint: after,
            })
            .map_err(|error| error.to_string())
    }

    fn begin_checkpoint(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
    ) -> Result<CheckpointStart, String> {
        self.inner.begin_checkpoint(profile_dir, trace)
    }

    fn abandon_checkpoint(&self, base: CheckpointBase) -> Result<(), String> {
        self.inner.abandon_checkpoint(base)
    }

    /// Publish through the inner plane; once it commits a checkpoint that claims a journal
    /// watermark (`Coverage::journal`, an `H0` from `seal_for_checkpoint`), the journal
    /// learns of it: those records are durable, the sink may drop them, barriers below
    /// them are released. A commit without a journal watermark changes nothing here.
    fn checkpoint(
        &self,
        base: CheckpointBase,
        capture: Capture,
        trace: &FlushTrace,
    ) -> Result<CheckpointOutcome, String> {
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
        let mut converted = Vec::with_capacity(records.len());
        for record in records {
            match convert(&self.profile_dir, record) {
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

    /// The seam hands a `Store`, which names no path; the barrier holds every later batch
    /// whatever the store, so it needs none.
    fn ingest_barrier(&self, _store: &oxigraph::store::Store) -> Result<(), String> {
        self.journal
            .ingest_barrier(None, None)
            .map(|_| ())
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

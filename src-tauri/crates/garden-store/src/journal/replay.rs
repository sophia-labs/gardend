//! Replay on boot (design section 4.4 step 4): read the batches above the hydrated
//! checkpoint's watermark from the sink and hand each record, in order, to the applier for
//! its kind.
//!
//! * A torn tail is the sink's business: a file sink cuts it on open, the HTTP sink only
//!   ever returns whole committed batches. Replay sees whole batches.
//! * A gap is refused: a batch that does not start right after the last one applied, a
//!   floor above the hydrated checkpoint (the checkpoint is older than the journal's
//!   truncation), or a head beyond the batches returned.
//! * Crossing an ingest barrier is refused: a record after a bulk load's barrier that no
//!   covering checkpoint marker precedes (the journal never ships one; this guards
//!   against a sink that did).
//! * Replay is idempotent: every record is an overwrite or a monotone merge, so a replay
//!   that dies part way is run again from the same watermark.
//! * A record too large for a batch arrives as `journal.part` records: the parts are joined
//!   and the record is applied once the last one arrives. A run that never completes (a crash
//!   between two batches of its call, so its write was never confirmed) or whose first parts a
//!   checkpoint already covers (its effect is in that checkpoint) is dropped.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use yrs::updates::decoder::Decode;
use yrs::{Doc, ReadTxn, Transact, Update};

use super::record::{check_relative, FileOp, Record, RecordKind};
use super::sink::{JournalSink, SinkError};
use crate::durable_plane::JournalSeq;

/// Applies file operations (the applier that needs nothing new: [`ProfileFiles`]).
pub trait FileApplier: Send + Sync {
    fn apply_file(&self, op: &FileOp<'_>) -> Result<(), String>;

    /// Replay reached the end of the journal: let go of what a run of parts that never
    /// completed left behind (its write was cut by a crash between two batches of its call,
    /// and never confirmed).
    fn finish(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Applies a Y.Doc update to the room whose sidecar is `room` ([`YdocSidecars`]).
pub trait YdocApplier: Send + Sync {
    fn apply_ydoc(&self, room: &str, update: &[u8]) -> Result<(), String>;
}

/// Applies ledger frames to the stream `dir/{origin}.log` (`Ledger::apply`, which
/// deduplicates by position). [`ProfileLedgers`] is the one replay uses (design row 6).
pub trait LedgerApplier: Send + Sync {
    fn apply_ledger(&self, dir: &str, origin: &str, frames: &[u8]) -> Result<(), String>;

    /// A file record is about to change `path` (profile-relative): let go of any ledger held
    /// open at or under it, so a removed (or recreated) ledger is reopened from the disk.
    fn release(&self, _path: &str) {}
}

/// Applies one tapped RocksDB batch to the store at `store`
/// (`rocksdb_writebatch_create_from` + `rocksdb_write`). It may skip a batch whose
/// `counter` the restored store already holds; applying it again is harmless on the same
/// side of the last ingest. [`ProfileStores`] is the one replay uses (design row 9).
pub trait StoreApplier: Send + Sync {
    fn apply_store_batch(
        &self,
        store: &str,
        counter: u64,
        ingest_epoch: u64,
        batch: &[u8],
    ) -> Result<(), String>;

    /// A file record is about to change `path` (profile-relative): let go of any store held open
    /// at, under or above it, so a removed (or recreated) store is reopened from the disk.
    fn release(&self, _path: &str) {}

    /// Replay reached the end of the journal: let go of every store, so the engine opens them.
    fn finish(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Makes a replayed document record whole and the derived files that hang off it true again:
/// `journal::derive::finish_document_record`, in the engine (it re-projects the record's Y.Doc
/// state, which the store cannot). The engine gives it to the plane it selects
/// (`PlaneSelection::with_document_finisher`); see [`ProfileFiles`] for a replay without one.
pub type DocumentFinisher = fn(&Path, &str) -> Result<(), String>;

/// Sees every record after its applier ran: telemetry, and the tests' witness.
pub trait ReplayObserver: Send + Sync {
    fn applied(&self, seq: JournalSeq, record: &Record<'_>);
}

/// The appliers replay dispatches to. A record whose kind has no applier stops replay:
/// skipping it would leave the profile at a state no disk was ever in.
#[derive(Clone, Default)]
pub struct Appliers {
    pub files: Option<Arc<dyn FileApplier>>,
    pub ydoc: Option<Arc<dyn YdocApplier>>,
    pub ledger: Option<Arc<dyn LedgerApplier>>,
    pub store: Option<Arc<dyn StoreApplier>>,
    pub observer: Option<Arc<dyn ReplayObserver>>,
    /// Given to the profile's file applier when [`Appliers::or_profile`] makes it.
    pub documents: Option<DocumentFinisher>,
}

impl Appliers {
    /// The appliers that need nothing beyond the profile directory: files and Y.Doc
    /// sidecars.
    pub fn for_profile(profile_dir: &Path) -> Appliers {
        Appliers::default().or_profile(profile_dir)
    }

    /// Fill the file and Y.Doc appliers for `profile_dir` where none is set.
    pub fn or_profile(mut self, profile_dir: &Path) -> Appliers {
        if self.files.is_none() {
            self.files = Some(Arc::new(
                ProfileFiles::new(profile_dir).with_document_finisher(self.documents),
            ));
        }
        if self.ydoc.is_none() {
            self.ydoc = Some(Arc::new(YdocSidecars::new(profile_dir)));
        }
        if self.ledger.is_none() {
            self.ledger = Some(Arc::new(ProfileLedgers::new(profile_dir)));
        }
        if self.store.is_none() {
            self.store = Some(Arc::new(ProfileStores::new(profile_dir)));
        }
        self
    }

    fn apply(&self, seq: JournalSeq, record: &Record<'_>) -> Result<(), ReplayError> {
        let kind = record.kind();
        let missing = || ReplayError::NoApplier { seq: seq.0, kind };
        let result = match record {
            Record::File(op) => {
                if let Some(ledger) = &self.ledger {
                    ledger.release(op.path());
                }
                if let Some(store) = &self.store {
                    store.release(op.path());
                }
                self.files.as_ref().ok_or_else(missing)?.apply_file(op)
            }
            Record::Ydoc { room, update } => self
                .ydoc
                .as_ref()
                .ok_or_else(missing)?
                .apply_ydoc(room, update),
            Record::Ledger {
                dir,
                origin,
                frames,
            } => self
                .ledger
                .as_ref()
                .ok_or_else(missing)?
                .apply_ledger(dir, origin, frames),
            Record::StoreBatch {
                store,
                counter,
                ingest_epoch,
                batch,
            } => self.store.as_ref().ok_or_else(missing)?.apply_store_batch(
                store,
                *counter,
                *ingest_epoch,
                batch,
            ),
            Record::IngestBarrier { .. } | Record::Checkpoint { .. } => Ok(()),
            // `replay` joins parts and applies the record they carry.
            Record::Part { .. } => Err("a part reached an applier unjoined".to_string()),
        };
        result.map_err(|detail| ReplayError::Apply {
            seq: seq.0,
            kind,
            detail,
        })?;
        if let Some(observer) = &self.observer {
            observer.applied(seq, record);
        }
        Ok(())
    }
}

/// Why replay stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    Sink(SinkError),
    /// The sink dropped records above the hydrated checkpoint: that checkpoint is older
    /// than the one the journal was truncated to.
    Truncated {
        after: u64,
        floor: u64,
    },
    /// A batch does not start right after the last one applied.
    Gap {
        expected: u64,
        found: u64,
    },
    /// The sink says it holds more than it returned.
    HeadBeyondBatches {
        head: u64,
        applied: u64,
    },
    /// A committed batch whose records cannot be read.
    Corrupt {
        first_seq: u64,
        detail: String,
    },
    /// A record after an ingest barrier that no covering checkpoint marker precedes.
    CrossesIngest {
        barrier: u64,
        seq: u64,
    },
    NoApplier {
        seq: u64,
        kind: RecordKind,
    },
    Apply {
        seq: u64,
        kind: RecordKind,
        detail: String,
    },
}

impl fmt::Display for ReplayError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sink(error) => write!(formatter, "{error}"),
            Self::Truncated { after, floor } => write!(
                formatter,
                "the journal is truncated through {floor}, above the checkpoint's {after}: \
                 that checkpoint is not the newest"
            ),
            Self::Gap { expected, found } => write!(
                formatter,
                "the journal has a gap: expected a batch from {expected}, found one from {found}"
            ),
            Self::HeadBeyondBatches { head, applied } => write!(
                formatter,
                "the sink's head is {head} but its batches end at {applied}"
            ),
            Self::Corrupt { first_seq, detail } => {
                write!(formatter, "batch from {first_seq} cannot be read: {detail}")
            }
            Self::CrossesIngest { barrier, seq } => write!(
                formatter,
                "record {seq} follows the ingest barrier at {barrier} with no checkpoint covering \
                 it: replaying it would lose the bulk load"
            ),
            Self::NoApplier { seq, kind } => {
                write!(formatter, "no applier for {kind} record {seq}")
            }
            Self::Apply { seq, kind, detail } => {
                write!(formatter, "applying {kind} record {seq}: {detail}")
            }
        }
    }
}

impl std::error::Error for ReplayError {}

/// What replay did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayReport {
    pub batches: usize,
    pub records: usize,
    /// Records at or below the starting watermark found in a batch that straddles it.
    pub skipped: usize,
    /// The last sequence applied (the starting watermark when nothing was).
    pub applied_through: JournalSeq,
    /// `journal.part` runs dropped: never completed, or begun below the starting watermark.
    pub dropped_parts: usize,
    pub head: JournalSeq,
    pub floor: JournalSeq,
    /// Bytes of the batches applied that held an effect record (anything but a checkpoint
    /// marker), and the wall-clock milliseconds the oldest of them was sealed at: the journal
    /// no checkpoint covers yet, which the periodic checkpoint's triggers count from boot.
    pub effect_bytes: u64,
    pub oldest_effect_sealed_ms: Option<u64>,
    /// The documents (graph id, document id) whose record or Y.Doc sidecar a replayed record
    /// changed: their projections (RDF faces, tail marker, stamp) are behind until re-projected.
    pub documents: std::collections::BTreeSet<(String, String)>,
}

/// The document a profile-relative path belongs to: `graphs/{g}/documents/{d}/...` (its record,
/// history) or `graphs/{g}/ydocs/documents/{d}/...` (its Y.Doc sidecar).
pub fn document_of_path(rel: &str) -> Option<(String, String)> {
    let mut parts = rel.split('/');
    if parts.next()? != "graphs" {
        return None;
    }
    let graph = parts.next()?;
    let document = match parts.next()? {
        "documents" => parts.next()?,
        "ydocs" if parts.next()? == "documents" => parts.next()?,
        _ => return None,
    };
    if graph.is_empty() || document.is_empty() {
        return None;
    }
    Some((graph.to_string(), document.to_string()))
}

/// The document a replayed record touched, if any.
fn touched_document(record: &Record<'_>) -> Option<(String, String)> {
    match record {
        Record::Ydoc { room, .. } => document_of_path(room),
        Record::File(op) => document_of_path(op.path()),
        _ => None,
    }
}

/// TEST ONLY: `GARDEN_TEST_REPLAY_BATCH_DELAY_MS` slows replay down by that much per batch, so
/// a process test can watch a cell report "not ready" through a long replay. No production
/// configuration sets it.
fn test_batch_delay() -> Option<std::time::Duration> {
    static DELAY: std::sync::OnceLock<Option<std::time::Duration>> = std::sync::OnceLock::new();
    *DELAY.get_or_init(|| {
        std::env::var("GARDEN_TEST_REPLAY_BATCH_DELAY_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(std::time::Duration::from_millis)
    })
}

/// Replay every committed batch above `after` (the hydrated checkpoint's watermark) in
/// order, reading pages of about `page_bytes`.
pub fn replay(
    sink: &dyn JournalSink,
    after: JournalSeq,
    appliers: &Appliers,
    page_bytes: usize,
) -> Result<ReplayReport, ReplayError> {
    let mut cursor = after.0;
    let mut report = ReplayReport {
        batches: 0,
        records: 0,
        skipped: 0,
        applied_through: after,
        dropped_parts: 0,
        head: JournalSeq(0),
        floor: JournalSeq(0),
        effect_bytes: 0,
        oldest_effect_sealed_ms: None,
        documents: std::collections::BTreeSet::new(),
    };
    let mut barrier: Option<u64> = None;
    // A large record's frame being joined from its `journal.part` records: (total, bytes).
    let mut joining: Option<(u64, Vec<u8>)> = None;
    let mut first_page = true;
    loop {
        let page = sink
            .read_after(JournalSeq(cursor), page_bytes.max(1))
            .map_err(ReplayError::Sink)?;
        if first_page && page.floor.0 > after.0 {
            return Err(ReplayError::Truncated {
                after: after.0,
                floor: page.floor.0,
            });
        }
        first_page = false;
        report.head = page.head;
        report.floor = page.floor;
        let mut progressed = false;
        for batch in &page.batches {
            if batch.last_seq.0 <= cursor {
                continue;
            }
            if batch.first_seq.0 > cursor + 1 {
                return Err(ReplayError::Gap {
                    expected: cursor + 1,
                    found: batch.first_seq.0,
                });
            }
            let records = batch.records().map_err(|error| ReplayError::Corrupt {
                first_seq: batch.first_seq.0,
                detail: error.to_string(),
            })?;
            if records.iter().any(|decoded| {
                decoded.seq > cursor && !matches!(decoded.record, Record::Checkpoint { .. })
            }) {
                report.effect_bytes = report.effect_bytes.saturating_add(batch.bytes.len() as u64);
                report.oldest_effect_sealed_ms = Some(
                    report
                        .oldest_effect_sealed_ms
                        .map_or(batch.sealed_ms, |oldest| oldest.min(batch.sealed_ms)),
                );
            }
            for decoded in &records {
                if decoded.seq <= cursor {
                    report.skipped += 1;
                    continue;
                }
                let seq = JournalSeq(decoded.seq);
                match &decoded.record {
                    Record::IngestBarrier { .. } => {
                        if barrier.is_none() {
                            barrier = Some(decoded.seq);
                        }
                    }
                    Record::Checkpoint { watermark } => {
                        if barrier.is_some_and(|at| at <= *watermark) {
                            barrier = None;
                        }
                    }
                    _ => {
                        if let Some(at) = barrier {
                            return Err(ReplayError::CrossesIngest {
                                barrier: at,
                                seq: decoded.seq,
                            });
                        }
                    }
                }
                if let Record::Part {
                    offset,
                    total,
                    bytes,
                } = &decoded.record
                {
                    let continues = joining.as_ref().is_some_and(|(expected, joined)| {
                        expected == total && joined.len() as u64 == *offset
                    });
                    if !continues {
                        if joining.take().is_some() {
                            report.dropped_parts += 1;
                        }
                        if *offset != 0 {
                            // Its first parts are at or below the starting watermark: the
                            // checkpoint holds its effect.
                            report.dropped_parts += 1;
                            report.records += 1;
                            continue;
                        }
                        joining = Some((*total, Vec::new()));
                    }
                    let Some((total, joined)) = joining.as_mut() else {
                        continue;
                    };
                    joined.extend_from_slice(bytes);
                    report.records += 1;
                    if (joined.len() as u64) < *total {
                        continue;
                    }
                    let frame = std::mem::take(joined);
                    joining = None;
                    let inner = super::record::decode_record(&frame).map_err(|error| {
                        ReplayError::Corrupt {
                            first_seq: batch.first_seq.0,
                            detail: format!(
                                "the record joined from parts ending at {seq:?}: {error}"
                            ),
                        }
                    })?;
                    if let Some(document) = touched_document(&inner.record) {
                        report.documents.insert(document);
                    }
                    appliers.apply(seq, &inner.record)?;
                    continue;
                }
                if joining.take().is_some() {
                    // A run cut short by a crash between two batches of its call; the next
                    // process went on from the head.
                    report.dropped_parts += 1;
                }
                if let Some(document) = touched_document(&decoded.record) {
                    report.documents.insert(document);
                }
                appliers.apply(seq, &decoded.record)?;
                report.records += 1;
            }
            cursor = batch.last_seq.0;
            report.batches += 1;
            report.applied_through = JournalSeq(cursor);
            progressed = true;
            if let Some(delay) = test_batch_delay() {
                std::thread::sleep(delay);
            }
            crate::cell_boot::replay_progress(crate::cell_boot::ReplayProgress {
                batches: report.batches as u64,
                records: report.records as u64,
                bytes: report.effect_bytes,
                applied_through: cursor,
                head: page.head.0,
            });
        }
        if !progressed || !page.more {
            break;
        }
    }
    if joining.is_some() {
        report.dropped_parts += 1;
    }
    if let Some(files) = &appliers.files {
        files.finish().map_err(|detail| ReplayError::Apply {
            seq: cursor,
            kind: RecordKind::File,
            detail,
        })?;
    }
    if let Some(store) = &appliers.store {
        store.finish().map_err(|detail| ReplayError::Apply {
            seq: cursor,
            kind: RecordKind::StoreBatch,
            detail,
        })?;
    }
    if report.head.0 > cursor {
        return Err(ReplayError::HeadBeyondBatches {
            head: report.head.0,
            applied: cursor,
        });
    }
    Ok(report)
}

fn resolve(root: &Path, relative: &str) -> Result<PathBuf, String> {
    check_relative(relative).map_err(|error| error.to_string())?;
    Ok(root.join(relative))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    match path.parent() {
        Some(parent) => fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display())),
        None => Ok(()),
    }
}

fn sync_parent(path: &Path) -> Result<(), String> {
    // A directory opens as a file only on Unix; elsewhere the rename is what there is.
    if cfg!(unix) {
        if let Some(parent) = path.parent() {
            fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|error| format!("sync {}: {error}", parent.display()))?;
        }
    }
    Ok(())
}

/// Write `bytes` as the whole content of `path`: a temp file, then a rename.
fn write_whole(path: &Path, bytes: &[u8], sync: bool) -> Result<(), String> {
    ensure_parent(path)?;
    let temp = with_suffix(path, ".journal-tmp");
    let written = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        if sync {
            file.sync_all()?;
        }
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(format!("write {}: {error}", temp.display()));
    }
    fs::rename(&temp, path)
        .map_err(|error| format!("rename {} into place: {error}", path.display()))?;
    if sync {
        sync_parent(path)?;
    }
    Ok(())
}

/// File operations applied under a profile directory, with plain `std::fs` (replay's own
/// writes are already in the journal and must not be journaled again).
///
/// At the end of the replay every document record it wrote is handed to the
/// [`DocumentFinisher`]. Without one (the store's own tests; nothing in a gardend, whose plane
/// the engine selects): a record the journal carried stripped is refused, because nothing
/// could read it, and any other record is left as replayed, which is logged.
pub struct ProfileFiles {
    root: PathBuf,
    sync: bool,
    /// `{path}.journal-part` files a put's parts are being assembled in.
    open_parts: std::sync::Mutex<std::collections::BTreeSet<PathBuf>>,
    /// Document records replayed: made whole, and their derived files made true again, once,
    /// at the end of the replay (`journal::derive`; nothing reads them in between).
    records: std::sync::Mutex<std::collections::BTreeSet<String>>,
    finisher: Option<DocumentFinisher>,
}

impl ProfileFiles {
    pub fn new(root: &Path) -> ProfileFiles {
        ProfileFiles {
            root: root.to_path_buf(),
            sync: false,
            open_parts: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            records: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            finisher: None,
        }
    }

    /// What makes the replayed document records whole (`None`: see [`ProfileFiles`]).
    pub fn with_document_finisher(mut self, finisher: Option<DocumentFinisher>) -> ProfileFiles {
        self.finisher = finisher;
        self
    }

    fn record_replayed(&self, path: &str) {
        if super::document_record::is_document_record(path) {
            self.records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(path.to_string());
        }
    }

    /// fsync each file and directory entry: for a profile on a disk that outlives the
    /// process. A cloud cell's disk is a cache and does not need it.
    pub fn with_sync(mut self, sync: bool) -> ProfileFiles {
        self.sync = sync;
        self
    }
}

impl FileApplier for ProfileFiles {
    fn finish(&self) -> Result<(), String> {
        let records = std::mem::take(
            &mut *self
                .records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let mut unfinished = 0usize;
        for record in records {
            let path = self.root.join(&record);
            if !path.is_file() {
                continue;
            }
            match self.finisher {
                Some(finish) => finish(&self.root, &record)?,
                None => {
                    let bytes = fs::read(&path)
                        .map_err(|error| format!("read {}: {error}", path.display()))?;
                    if super::document_record::is_stripped(&bytes) {
                        return Err(format!(
                            "{record}: the journal carried this document record without its \
                             derived fields, and this replay has no document finisher to make \
                             them again (PlaneSelection::with_document_finisher)"
                        ));
                    }
                    unfinished += 1;
                }
            }
        }
        if unfinished > 0 {
            log::warn!(
                "journal replay: {unfinished} document record(s) replayed with no document \
                 finisher; their projection side files, tail markers and projection stamps \
                 were left as they were"
            );
        }
        let open = std::mem::take(
            &mut *self
                .open_parts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for part in open {
            match fs::remove_file(&part) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("remove {}: {error}", part.display())),
            }
        }
        Ok(())
    }

    fn apply_file(&self, op: &FileOp<'_>) -> Result<(), String> {
        match op {
            FileOp::Put { path, bytes } => {
                write_whole(&resolve(&self.root, path)?, bytes, self.sync)?;
                self.record_replayed(path);
                Ok(())
            }
            FileOp::PutPart {
                path,
                offset,
                total,
                bytes,
            } => {
                let target = resolve(&self.root, path)?;
                let part = with_suffix(&target, ".journal-part");
                ensure_parent(&part)?;
                let last = offset + bytes.len() as u64 >= *total;
                let written = (|| -> std::io::Result<()> {
                    let mut file = OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(*offset == 0)
                        .open(&part)?;
                    file.seek(SeekFrom::Start(*offset))?;
                    file.write_all(bytes)?;
                    if last {
                        file.set_len(*total)?;
                        if self.sync {
                            file.sync_all()?;
                        }
                    }
                    Ok(())
                })();
                written.map_err(|error| format!("write {}: {error}", part.display()))?;
                {
                    let mut open = self
                        .open_parts
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if last {
                        open.remove(&part);
                    } else {
                        open.insert(part.clone());
                    }
                }
                if last {
                    fs::rename(&part, &target).map_err(|error| {
                        format!("rename {} into place: {error}", target.display())
                    })?;
                    if self.sync {
                        sync_parent(&target)?;
                    }
                    self.record_replayed(path);
                }
                Ok(())
            }
            FileOp::WriteAt {
                path,
                offset,
                bytes,
            } => {
                // No truncation: a later part of the file already on disk is either the
                // same bytes (this record applied twice) or overwritten by a later record.
                let target = resolve(&self.root, path)?;
                // A write in place lands on the checkpoint's bytes: an absent cold file is
                // fetched first (the cold seam), never written as a fragment.
                crate::durable_plane::cold::ensure_resident(&target)?;
                ensure_parent(&target)?;
                let written = (|| -> std::io::Result<()> {
                    let mut file = OpenOptions::new().create(true).write(true).open(&target)?;
                    file.seek(SeekFrom::Start(*offset))?;
                    file.write_all(bytes)?;
                    if self.sync {
                        file.sync_data()?;
                    }
                    Ok(())
                })();
                written.map_err(|error| format!("write {}: {error}", target.display()))
            }
            // A removal also deletes the absent cold files at or under its path (the cold
            // seam): the hydrate left them remote, and the checkpoint after this replay must
            // not carry them forward.
            FileOp::Remove { path } => {
                let target = resolve(&self.root, path)?;
                let removed = match fs::remove_file(&target) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(format!("remove {}: {error}", target.display())),
                };
                crate::durable_plane::cold::removed(&target);
                removed
            }
            FileOp::RemoveTree { path } => {
                let target = resolve(&self.root, path)?;
                let removed = match fs::remove_dir_all(&target) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(format!("remove {}: {error}", target.display())),
                };
                crate::durable_plane::cold::removed(&target);
                removed
            }
        }
    }
}

/// Ledger frames replayed into the profile's ledgers with `Ledger::apply`, the call a peer's
/// sync makes: it checks the frames' crcs, their chain and the one-frame overlap with what the
/// stream holds, skips what it holds already, and appends the rest. An append's record carries
/// the stream's previous tip frame for that overlap (`LedgerChange::Appended`); a peer's chunk
/// carries its own. Each ledger is opened once per replay, with the record's origin as the local
/// writer (`Ledger::open` writes no `origin` file; that file is journaled where it is minted), and
/// let go before a file record touches it and when the replay ends.
pub struct ProfileLedgers {
    root: PathBuf,
    open: std::sync::Mutex<std::collections::BTreeMap<String, garden_ledger::Ledger>>,
}

impl ProfileLedgers {
    pub fn new(root: &Path) -> ProfileLedgers {
        ProfileLedgers {
            root: root.to_path_buf(),
            open: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }
}

impl LedgerApplier for ProfileLedgers {
    fn apply_ledger(&self, dir: &str, origin: &str, frames: &[u8]) -> Result<(), String> {
        let origin = garden_ledger::OriginId(origin.to_string());
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ledger = match open.entry(dir.to_string()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let path = resolve(&self.root, dir)?;
                let (ledger, _recoveries) = garden_ledger::Ledger::open(&path, origin.clone())
                    .map_err(|error| format!("open the ledger {dir}: {error}"))?;
                entry.insert(ledger)
            }
        };
        ledger
            .apply(&origin, frames)
            .map(|_| ())
            .map_err(|error| format!("{dir}/{}.log: {error}", origin.0))
    }

    fn release(&self, path: &str) {
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        open.retain(|dir, _| {
            !(dir == path
                || dir.starts_with(&format!("{path}/"))
                || path.starts_with(&format!("{dir}/")))
        });
    }
}

/// Tapped RocksDB batches replayed into the profile's stores with `Store::apply_batch` (design
/// row 9; `docs/rdf-journal.md`). A batch is blind puts, deletes and range deletes on
/// content-addressed keys, so applying an ordered suffix onto a store that already holds some of
/// it gives the end state (`oxigraph-tap-experiment.md` cases A to H). Each store is opened once
/// per replay with a plain `Store::open` (no tap: replay's own writes are already in the journal;
/// a store the checkpoint did not hold is created, which a fresh store accepts, case G), and let go
/// before a file record touches it and when the replay ends, so the engine opens it afresh.
///
/// Every batch applied marks its store written (`cell_durability::mark_rdf_store_path_written`):
/// the hydrated-clean proof the boot took covers the checkpoint's copy of the store, which no
/// longer holds what replay added, so the first checkpoint must back the store up rather than
/// carry the old copy forward.
///
/// A graph store replay had to create (no checkpoint holds it) may lack what was written into it
/// before it was journaled: a new graph's store is filled in its staging directory, which is
/// process-local, then published by a rename (`graph_duplicate_storage`), and only its later
/// batches are journaled. That first content is derived (the graph record's triples), but the
/// seed walk's marker can travel in a later batch and would then say the store is complete. So
/// at the end of the replay the seed marker of every graph store replay created is cleared, and
/// the next query rebuilds the derived graphs (`rdf_seed_service`).
pub struct ProfileStores {
    root: PathBuf,
    open: std::sync::Mutex<std::collections::BTreeMap<String, oxigraph::store::Store>>,
    /// The stores (profile-relative) this replay created.
    created: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl ProfileStores {
    pub fn new(root: &Path) -> ProfileStores {
        ProfileStores {
            root: root.to_path_buf(),
            open: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            created: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        }
    }

    /// The graph whose store is `rel`, when `rel` is `graphs/{g}/store.oxigraph`.
    fn graph_of_store(rel: &str) -> Option<&str> {
        let mut parts = rel.split('/');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some("graphs"), Some(graph), Some("store.oxigraph"), None) if !graph.is_empty() => {
                Some(graph)
            }
            _ => None,
        }
    }

    /// Clear the seed marker of the graph store `rel` replay created, if it is still there.
    fn forget_seed_marker(&self, rel: &str) -> Result<(), String> {
        let Some(graph) = Self::graph_of_store(rel) else {
            return Ok(());
        };
        let path = resolve(&self.root, rel)?;
        if !path.is_dir() {
            return Ok(());
        }
        let marker =
            oxigraph::model::NamedNode::new(crate::rdf_authority::seed_marker_graph_iri(graph))
                .map_err(|error| format!("the seed marker graph of {graph}: {error}"))?;
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let handle = match open.entry(rel.to_string()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                oxigraph::store::Store::open(&path)
                    .map_err(|error| format!("open the store {rel}: {error}"))?,
            ),
        };
        handle
            .clear_graph(marker.as_ref())
            .map_err(|error| format!("clear the seed marker of {rel}: {error}"))
    }
}

impl StoreApplier for ProfileStores {
    fn apply_store_batch(
        &self,
        store: &str,
        _counter: u64,
        _ingest_epoch: u64,
        batch: &[u8],
    ) -> Result<(), String> {
        let path = resolve(&self.root, store)?;
        {
            let mut open = self
                .open
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let handle = match open.entry(store.to_string()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    ensure_parent(&path)?;
                    if !path.exists() {
                        self.created
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(store.to_string());
                    }
                    let opened = oxigraph::store::Store::open(&path)
                        .map_err(|error| format!("open the store {store}: {error}"))?;
                    entry.insert(opened)
                }
            };
            handle
                .apply_batch(batch)
                .map_err(|error| format!("{store}: {error}"))?;
        }
        crate::cell_durability::mark_rdf_store_path_written(&path);
        Ok(())
    }

    fn release(&self, path: &str) {
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        open.retain(|store, _| {
            !(store == path
                || store.starts_with(&format!("{path}/"))
                || path.starts_with(&format!("{store}/")))
        });
    }

    fn finish(&self) -> Result<(), String> {
        let created = std::mem::take(
            &mut *self
                .created
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for rel in created {
            self.forget_seed_marker(&rel)?;
        }
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        Ok(())
    }
}

/// Merge a yrs v1 update into a full-state v1 encoding (empty: no state yet), returning
/// the new full state. Applying an update the state already holds changes nothing.
pub fn merge_ydoc_update(state: &[u8], update: &[u8]) -> Result<Vec<u8>, String> {
    let doc = Doc::new();
    {
        let mut txn = doc.transact_mut();
        if !state.is_empty() {
            let decoded =
                Update::decode_v1(state).map_err(|error| format!("decode the sidecar: {error}"))?;
            txn.apply_update(decoded)
                .map_err(|error| format!("apply the sidecar: {error}"))?;
        }
        let decoded =
            Update::decode_v1(update).map_err(|error| format!("decode the update: {error}"))?;
        txn.apply_update(decoded)
            .map_err(|error| format!("apply the update: {error}"))?;
    }
    let txn = doc.transact();
    let merged = txn.encode_state_as_update_v1(&yrs::StateVector::default());
    Ok(merged)
}

/// Y.Doc updates applied to the rooms' sidecars (`ydocs/.../update-v1.bin`, the room's
/// whole state): read the sidecar, apply the update, write the whole state back. This is
/// what a room does on open and persist, without a room.
pub struct YdocSidecars {
    root: PathBuf,
    sync: bool,
}

impl YdocSidecars {
    pub fn new(root: &Path) -> YdocSidecars {
        YdocSidecars {
            root: root.to_path_buf(),
            sync: false,
        }
    }

    pub fn with_sync(mut self, sync: bool) -> YdocSidecars {
        self.sync = sync;
        self
    }
}

impl YdocApplier for YdocSidecars {
    fn apply_ydoc(&self, room: &str, update: &[u8]) -> Result<(), String> {
        let path = resolve(&self.root, room)?;
        let state = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        let merged = merge_ydoc_update(&state, update)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        write_whole(&path, &merged, self.sync)
    }
}

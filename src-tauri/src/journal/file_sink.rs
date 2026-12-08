//! A journal sink on one append-only local file, with checksums and fsync: the sink the
//! journal's tests run against, and one a self-hosted cell can use with the file on a
//! disk that outlives the process.
//!
//! The file `journal.sink` is a sequence of garden-ledger frames (format v1: crc32c over
//! the header, crc32c over the payload, blake3 of the payload in the header):
//!
//! | `mode` | Header fields | Payload |
//! |---|---|---|
//! | `sink.epoch` | `epoch`, and `holder` when one was named | empty: the fence the sink now accepts |
//! | `sink.floor` | `floor` | empty: batches at or below are covered by a checkpoint |
//! | `sink.chunk` | `first_seq`, `index` | part of a batch larger than one frame |
//! | `sink.batch` | `first_seq`, `last_seq`, `epoch`, `sealed_ms`, `sha256`, `chunks` | the batch bytes, or empty when `chunks > 0` |
//!
//! A batch is committed when its `sink.batch` frame is on disk and fsynced; chunks before
//! it belong to it. On open, a torn tail (a short frame, a damaged last frame, zeros, or
//! chunks with no batch frame after them) is cut back to the last committed unit; damage
//! followed by valid frames is refused. Truncation appends a floor frame (its commit
//! point), then rewrites the file without the dropped batches once they are most of it.
//!
//! Where the graph's Durable Object is stricter than a plain log, a sink opened beside a
//! checkpoint pointer is too: it fences on the holder as well as the epoch (when the claim
//! named one, [`FileSink::claim`]), and a truncation never passes the journal watermark of the
//! committed checkpoint ([`FileSink::with_checkpoint_watermark`]), so it cannot drop a batch no
//! checkpoint holds.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use garden_ledger::frame::{self, FrameError, PayloadState};
use garden_ledger::{Header, Hlc, Mode, OriginId};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::sink::{sha256_hex, AppendOutcome, Batch, Fence, JournalSink, ReadPage, SinkError};
use crate::durable_plane::JournalSeq;

/// The sink's file name inside its directory.
pub(crate) const SINK_FILE: &str = "journal.sink";
/// The largest payload one sink frame carries; a bigger batch is stored as chunks.
pub(crate) const DEFAULT_CHUNK_BYTES: usize = 32 * 1024 * 1024;
/// Version of the sink's frame layout (`jv`).
const SINK_VERSION: u64 = 1;
const ORIGIN: &str = "journal-sink";
const VOCAB: &str = "garden.journal.sink";
const WITNESS: &str = "garden:journal-sink";
const MODE_EPOCH: &str = "sink.epoch";
const MODE_FLOOR: &str = "sink.floor";
const MODE_CHUNK: &str = "sink.chunk";
const MODE_BATCH: &str = "sink.batch";
/// Rewrite the file once dropped batches take at least this many bytes and half of it.
const COMPACT_DEAD_BYTES: u64 = 4 * 1024 * 1024;

/// How a file sink behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileSinkOptions {
    /// fsync after every append, claim and truncation. Off only where the file is a
    /// scratch copy.
    pub(crate) sync: bool,
    /// The largest payload of one frame.
    pub(crate) chunk_bytes: usize,
}

impl Default for FileSinkOptions {
    fn default() -> Self {
        FileSinkOptions {
            sync: true,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
        }
    }
}

/// One committed batch in the file.
#[derive(Debug, Clone)]
struct Entry {
    first_seq: u64,
    last_seq: u64,
    epoch: u64,
    sealed_ms: u64,
    sha256: String,
    /// The frames whose payloads are the batch bytes, in order: the chunks, or the batch
    /// frame itself.
    segments: Vec<(u64, u64)>,
    /// The batch's whole run of frames in the file, chunks through batch frame.
    start: u64,
    end: u64,
}

struct State {
    file: File,
    len: u64,
    epoch: u64,
    /// The holder the epoch was claimed for, when the claim named one.
    holder: Option<String>,
    floor: u64,
    head: u64,
    entries: Vec<Entry>,
    /// Bytes of dropped batches still in the file.
    dead: u64,
}

/// A journal sink on `{dir}/journal.sink`.
pub(crate) struct FileSink {
    dir: PathBuf,
    path: PathBuf,
    options: FileSinkOptions,
    state: Mutex<State>,
    /// The committed checkpoint's journal watermark, read at each truncation (the pointer
    /// beside this sink), when there is a pointer.
    checkpoint_watermark: Option<CheckpointWatermark>,
}

/// Reads the journal watermark of the committed checkpoint (`None`: no checkpoint).
pub(crate) type CheckpointWatermark = Box<dyn Fn() -> Result<Option<u64>, String> + Send + Sync>;

fn io_error(what: String, error: std::io::Error) -> SinkError {
    SinkError::Unavailable(format!("{what}: {error}"))
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    // A directory opens as a file only on Unix; elsewhere the rename is what there is.
    if cfg!(unix) {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// One sink frame.
fn sink_frame(
    mode: &str,
    seq: u64,
    ms: u64,
    fields: &[(&str, Value)],
    payload: &[u8],
) -> Result<Vec<u8>, SinkError> {
    let mut extra = BTreeMap::new();
    extra.insert("jv".to_string(), Value::from(SINK_VERSION));
    for (key, value) in fields {
        extra.insert((*key).to_string(), value.clone());
    }
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| SinkError::Conflict(format!("a sink frame of {} bytes", payload.len())))?;
    let header = Header {
        v: frame::VERSION,
        origin: OriginId(ORIGIN.to_string()),
        seq,
        hlc: Hlc { ms, count: 0 },
        witness: WITNESS.to_string(),
        vocab: VOCAB.to_string(),
        subjects: Vec::new(),
        mode: Mode::Other(mode.to_string()),
        payload_hash: frame::payload_hash(payload),
        payload_len,
        txn: None,
        sig: None,
        extra,
    };
    let header_bytes = frame::canonical_header_bytes(&header)
        .map_err(|error| SinkError::Conflict(format!("encode a sink frame: {error}")))?;
    frame::assemble(&header_bytes, payload)
        .map_err(|error| SinkError::Conflict(format!("encode a sink frame: {error}")))
}

fn number(header: &Header, key: &str) -> Result<u64, SinkError> {
    header
        .extra
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| SinkError::Corrupt(format!("sink frame without {key}")))
}

fn text(header: &Header, key: &str) -> Result<String, SinkError> {
    header
        .extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| SinkError::Corrupt(format!("sink frame without {key}")))
}

/// Whether the undecodable bytes at the end of the file are an append that did not
/// finish: zeros, or one damaged frame that is the last thing in the file.
fn is_torn_tail(rest: &[u8]) -> bool {
    if rest.iter().all(|byte| *byte == 0) || rest.len() < frame::LEN_PREFIX {
        return true;
    }
    let body_len = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
    frame::LEN_PREFIX.saturating_add(body_len) >= rest.len()
}

struct Scan {
    valid_len: u64,
    epoch: u64,
    holder: Option<String>,
    floor: u64,
    head: u64,
    entries: Vec<Entry>,
    dead: u64,
}

fn corrupt(position: usize, detail: impl std::fmt::Display) -> SinkError {
    SinkError::Corrupt(format!("journal sink at byte {position}: {detail}"))
}

/// Index the file. Stops at a torn tail; refuses damage that valid frames follow.
fn scan(bytes: &[u8]) -> Result<Scan, SinkError> {
    let mut position = 0usize;
    let mut valid = 0usize;
    let mut epoch = 0u64;
    let mut holder: Option<String> = None;
    let mut floor = 0u64;
    let mut head = 0u64;
    let mut entries: Vec<Entry> = Vec::new();
    let mut chunks: Vec<(u64, u64, Vec<u8>)> = Vec::new();
    let mut dead = 0u64;
    while position < bytes.len() {
        let decoded = match frame::decode(&bytes[position..]) {
            Ok(decoded) => decoded,
            Err(FrameError::Short { .. }) => break,
            Err(error) => {
                if is_torn_tail(&bytes[position..]) {
                    break;
                }
                return Err(corrupt(position, error));
            }
        };
        if decoded.state != PayloadState::Intact {
            return Err(corrupt(position, format!("payload is {:?}", decoded.state)));
        }
        let frame_len = decoded.frame_len;
        let header = &decoded.header;
        let version = number(header, "jv")?;
        if version != SINK_VERSION {
            return Err(corrupt(position, format!("sink frame version {version}")));
        }
        let mode = match &header.mode {
            Mode::Other(name) => name.as_str(),
            known => {
                return Err(corrupt(
                    position,
                    format!("unexpected mode {}", known.as_str()),
                ))
            }
        };
        match mode {
            MODE_EPOCH => {
                let claimed = number(header, "epoch")?;
                if claimed < epoch {
                    return Err(corrupt(position, format!("epoch {claimed} after {epoch}")));
                }
                epoch = claimed;
                holder = header
                    .extra
                    .get("holder")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                valid = position + frame_len;
            }
            MODE_FLOOR => {
                floor = floor.max(number(header, "floor")?);
                let before = entries.len();
                let mut kept = Vec::with_capacity(before);
                for entry in entries.drain(..) {
                    if entry.last_seq <= floor {
                        dead += entry.end - entry.start;
                    } else {
                        kept.push(entry);
                    }
                }
                entries = kept;
                valid = position + frame_len;
            }
            MODE_CHUNK => {
                chunks.push((position as u64, frame_len as u64, decoded.payload.clone()));
            }
            MODE_BATCH => {
                let first = number(header, "first_seq")?;
                let last = number(header, "last_seq")?;
                let batch_epoch = number(header, "epoch")?;
                let sealed_ms = number(header, "sealed_ms")?;
                let sha256 = text(header, "sha256")?;
                let chunk_count = number(header, "chunks")? as usize;
                if chunk_count != chunks.len() {
                    return Err(corrupt(
                        position,
                        format!(
                            "batch names {chunk_count} chunks, {} precede it",
                            chunks.len()
                        ),
                    ));
                }
                let digest = if chunk_count == 0 {
                    sha256_hex(&decoded.payload)
                } else {
                    let mut hasher = Sha256::new();
                    for (_, _, payload) in &chunks {
                        hasher.update(payload);
                    }
                    format!("{:x}", hasher.finalize())
                };
                if digest != sha256 {
                    return Err(corrupt(
                        position,
                        format!("batch {first}..={last} fails its sha256"),
                    ));
                }
                let expected = head.max(floor) + 1;
                if last < first || first != expected {
                    return Err(corrupt(
                        position,
                        format!("batch {first}..={last} does not follow {}", expected - 1),
                    ));
                }
                let segments: Vec<(u64, u64)> = if chunk_count == 0 {
                    vec![(position as u64, frame_len as u64)]
                } else {
                    chunks
                        .iter()
                        .map(|(offset, len, _)| (*offset, *len))
                        .collect()
                };
                let start = segments
                    .first()
                    .map(|(offset, _)| *offset)
                    .unwrap_or(position as u64);
                chunks.clear();
                entries.push(Entry {
                    first_seq: first,
                    last_seq: last,
                    epoch: batch_epoch,
                    sealed_ms,
                    sha256,
                    segments,
                    start,
                    end: (position + frame_len) as u64,
                });
                head = last;
                valid = position + frame_len;
            }
            other => return Err(corrupt(position, format!("unknown sink frame {other:?}"))),
        }
        position += frame_len;
    }
    Ok(Scan {
        valid_len: valid as u64,
        epoch,
        holder,
        floor,
        head,
        entries,
        dead,
    })
}

fn read_range(file: &File, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let mut reader: &File = file;
    reader.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; len as usize];
    reader.read_exact(&mut buffer)?;
    Ok(buffer)
}

impl FileSink {
    /// Open (or create) the sink in `dir`, cutting a torn tail.
    pub(crate) fn open(dir: &Path) -> Result<FileSink, SinkError> {
        Self::open_with(dir, FileSinkOptions::default())
    }

    pub(crate) fn open_with(dir: &Path, options: FileSinkOptions) -> Result<FileSink, SinkError> {
        fs::create_dir_all(dir)
            .map_err(|error| io_error(format!("create {}", dir.display()), error))?;
        let path = dir.join(SINK_FILE);
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)
            .map_err(|error| io_error(format!("open {}", path.display()), error))?;
        let mut bytes = Vec::new();
        (&file)
            .read_to_end(&mut bytes)
            .map_err(|error| io_error(format!("read {}", path.display()), error))?;
        let scan = scan(&bytes)?;
        if scan.valid_len < bytes.len() as u64 {
            log::warn!(
                "journal sink {}: cut a torn tail of {} bytes",
                path.display(),
                bytes.len() as u64 - scan.valid_len
            );
            file.set_len(scan.valid_len)
                .map_err(|error| io_error(format!("cut {}", path.display()), error))?;
            if options.sync {
                file.sync_all()
                    .map_err(|error| io_error(format!("sync {}", path.display()), error))?;
            }
        }
        Ok(FileSink {
            dir: dir.to_path_buf(),
            path,
            options,
            checkpoint_watermark: None,
            state: Mutex::new(State {
                file,
                len: scan.valid_len,
                epoch: scan.epoch,
                holder: scan.holder,
                floor: scan.floor,
                head: scan.head,
                entries: scan.entries,
                dead: scan.dead,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The sink's file.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The epoch appends must carry.
    pub(crate) fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// The last committed sequence.
    pub(crate) fn head(&self) -> JournalSeq {
        JournalSeq(self.lock().head)
    }

    /// Records at or below the floor are covered by a checkpoint.
    pub(crate) fn floor(&self) -> JournalSeq {
        JournalSeq(self.lock().floor)
    }

    /// Committed batches still held.
    pub(crate) fn batch_count(&self) -> usize {
        self.lock().entries.len()
    }

    /// For each held batch, its last sequence and the byte offset where its commit frame
    /// ends: the boundaries a crash can leave the file at without losing that batch.
    pub(crate) fn committed_extents(&self) -> Vec<(JournalSeq, u64)> {
        self.lock()
            .entries
            .iter()
            .map(|entry| (JournalSeq(entry.last_seq), entry.end))
            .collect()
    }

    /// Accept appends only under `epoch` from now on, from any holder: what the authority does
    /// when it starts a new process for the graph. A lower or equal epoch is refused.
    pub(crate) fn claim_epoch(&self, epoch: u64) -> Result<(), SinkError> {
        self.claim_fence(epoch, None)
    }

    /// [`FileSink::claim_epoch`] for one holder: appends, truncations and checks must then
    /// carry both, as the graph's Durable Object checks both against its one row.
    pub(crate) fn claim(&self, epoch: u64, holder: &str) -> Result<(), SinkError> {
        self.claim_fence(epoch, Some(holder))
    }

    fn claim_fence(&self, epoch: u64, holder: Option<&str>) -> Result<(), SinkError> {
        let mut state = self.lock();
        if epoch <= state.epoch {
            return Err(SinkError::Fenced {
                current: Some(state.epoch),
                detail: format!("epoch {epoch} is not above {}", state.epoch),
            });
        }
        let mut fields = vec![("epoch", Value::from(epoch))];
        if let Some(holder) = holder {
            fields.push(("holder", Value::from(holder)));
        }
        let frame = sink_frame(MODE_EPOCH, 0, wall_ms(), &fields, &[])?;
        self.write_frames(&mut state, &frame)?;
        state.epoch = epoch;
        state.holder = holder.map(str::to_string);
        Ok(())
    }

    /// The holder the current epoch was claimed for, when the claim named one.
    pub(crate) fn holder(&self) -> Option<String> {
        self.lock().holder.clone()
    }

    /// Clamp every truncation to the journal watermark `watermark` reads (the committed
    /// checkpoint's), as the graph's Durable Object does.
    pub(crate) fn with_checkpoint_watermark(mut self, watermark: CheckpointWatermark) -> FileSink {
        self.checkpoint_watermark = Some(watermark);
        self
    }

    /// Append `bytes` at the end and fsync; on failure cut back to where it started.
    fn write_frames(&self, state: &mut State, bytes: &[u8]) -> Result<(), SinkError> {
        let start = state.len;
        let written = (&state.file).write_all(bytes).and_then(|()| {
            if self.options.sync {
                state.file.sync_data()
            } else {
                Ok(())
            }
        });
        if let Err(error) = written {
            let _ = state.file.set_len(start);
            return Err(io_error(
                format!("append to {}", self.path.display()),
                error,
            ));
        }
        state.len = start + bytes.len() as u64;
        Ok(())
    }

    fn check_fence(state: &State, fence: &Fence) -> Result<(), SinkError> {
        if let Some(holder) = &state.holder {
            if fence.epoch == state.epoch && *holder != fence.holder {
                return Err(SinkError::Fenced {
                    current: Some(state.epoch),
                    detail: format!(
                        "epoch {} was claimed for another holder than {}",
                        state.epoch, fence.holder
                    ),
                });
            }
        }
        if fence.epoch == state.epoch {
            Ok(())
        } else {
            Err(SinkError::Fenced {
                current: Some(state.epoch),
                detail: format!(
                    "the sink accepts epoch {}, this writer holds {}",
                    state.epoch, fence.epoch
                ),
            })
        }
    }

    fn read_entry(&self, state: &State, entry: &Entry) -> Result<Vec<u8>, SinkError> {
        let mut bytes = Vec::new();
        for (offset, len) in &entry.segments {
            let raw = read_range(&state.file, *offset, *len)
                .map_err(|error| io_error(format!("read {}", self.path.display()), error))?;
            let decoded = frame::decode(&raw).map_err(|error| corrupt(*offset as usize, error))?;
            if decoded.state != PayloadState::Intact {
                return Err(corrupt(
                    *offset as usize,
                    format!("payload is {:?}", decoded.state),
                ));
            }
            bytes.extend_from_slice(&decoded.payload);
        }
        if sha256_hex(&bytes) != entry.sha256 {
            return Err(SinkError::Corrupt(format!(
                "batch {}..={} fails its sha256",
                entry.first_seq, entry.last_seq
            )));
        }
        Ok(bytes)
    }

    /// Rewrite the file holding only the epoch, the floor and the live batches.
    fn compact(&self, state: &mut State) -> Result<(), SinkError> {
        let mut out = Vec::new();
        if state.epoch > 0 {
            let mut fields = vec![("epoch", Value::from(state.epoch))];
            if let Some(holder) = &state.holder {
                fields.push(("holder", Value::from(holder.as_str())));
            }
            out.extend_from_slice(&sink_frame(MODE_EPOCH, 0, wall_ms(), &fields, &[])?);
        }
        out.extend_from_slice(&sink_frame(
            MODE_FLOOR,
            state.floor,
            wall_ms(),
            &[("floor", Value::from(state.floor))],
            &[],
        )?);
        let mut entries = Vec::with_capacity(state.entries.len());
        for entry in &state.entries {
            let raw = read_range(&state.file, entry.start, entry.end - entry.start)
                .map_err(|error| io_error(format!("read {}", self.path.display()), error))?;
            let new_start = out.len() as u64;
            out.extend_from_slice(&raw);
            let mut moved = entry.clone();
            moved.segments = entry
                .segments
                .iter()
                .map(|(offset, len)| (offset - entry.start + new_start, *len))
                .collect();
            moved.start = new_start;
            moved.end = new_start + (entry.end - entry.start);
            entries.push(moved);
        }
        let temp = self.dir.join(format!("{SINK_FILE}.compact"));
        let rewrite = || -> std::io::Result<File> {
            let mut file = File::create(&temp)?;
            file.write_all(&out)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &self.path)?;
            sync_dir(&self.dir)?;
            OpenOptions::new().read(true).append(true).open(&self.path)
        };
        let file = rewrite()
            .map_err(|error| io_error(format!("compact {}", self.path.display()), error))?;
        state.file = file;
        state.len = out.len() as u64;
        state.entries = entries;
        state.dead = 0;
        Ok(())
    }
}

impl JournalSink for FileSink {
    fn append(&self, fence: &Fence, batch: &Batch) -> Result<AppendOutcome, SinkError> {
        let mut state = self.lock();
        Self::check_fence(&state, fence)?;
        let (first, last) = (batch.first_seq.0, batch.last_seq.0);
        if last < first || first == 0 {
            return Err(SinkError::Conflict(format!(
                "batch {first}..={last} is empty"
            )));
        }
        if last <= state.floor {
            return Ok(AppendOutcome::Covered);
        }
        let expected = state.head.max(state.floor) + 1;
        let digest = batch.digest();
        if first < expected {
            return match state.entries.iter().find(|entry| entry.first_seq == first) {
                Some(entry) if entry.last_seq == last && entry.sha256 == digest => {
                    Ok(AppendOutcome::Duplicate)
                }
                _ => Err(SinkError::Conflict(format!(
                    "batch {first}..={last} overlaps the committed journal (the next batch starts at {expected})"
                ))),
            };
        }
        if first > expected {
            return Err(SinkError::Conflict(format!(
                "batch {first}..={last} leaves a gap: the next batch starts at {expected}"
            )));
        }
        let chunk_bytes = self.options.chunk_bytes.max(1);
        let chunked = batch.bytes.len() > chunk_bytes;
        let mut out = Vec::with_capacity(batch.bytes.len() + 1024);
        let mut segments = Vec::new();
        let start = state.len;
        if chunked {
            for (index, chunk) in batch.bytes.chunks(chunk_bytes).enumerate() {
                let frame = sink_frame(
                    MODE_CHUNK,
                    first,
                    batch.sealed_ms,
                    &[
                        ("first_seq", Value::from(first)),
                        ("index", Value::from(index as u64)),
                    ],
                    chunk,
                )?;
                segments.push((start + out.len() as u64, frame.len() as u64));
                out.extend_from_slice(&frame);
            }
        }
        let chunk_count = segments.len() as u64;
        let inline: &[u8] = if chunked { &[] } else { &batch.bytes };
        let batch_frame = sink_frame(
            MODE_BATCH,
            last,
            batch.sealed_ms,
            &[
                ("first_seq", Value::from(first)),
                ("last_seq", Value::from(last)),
                ("epoch", Value::from(fence.epoch)),
                ("sealed_ms", Value::from(batch.sealed_ms)),
                ("sha256", Value::from(digest.clone())),
                ("chunks", Value::from(chunk_count)),
            ],
            inline,
        )?;
        if !chunked {
            segments.push((start + out.len() as u64, batch_frame.len() as u64));
        }
        out.extend_from_slice(&batch_frame);
        self.write_frames(&mut state, &out)?;
        let end = state.len;
        state.entries.push(Entry {
            first_seq: first,
            last_seq: last,
            epoch: fence.epoch,
            sealed_ms: batch.sealed_ms,
            sha256: digest,
            segments,
            start,
            end,
        });
        state.head = last;
        Ok(AppendOutcome::Committed)
    }

    fn read_after(&self, after: JournalSeq, max_bytes: usize) -> Result<ReadPage, SinkError> {
        let state = self.lock();
        let mut batches = Vec::new();
        let mut total = 0usize;
        let mut more = false;
        for entry in state
            .entries
            .iter()
            .filter(|entry| entry.last_seq > after.0)
        {
            if !batches.is_empty() && total >= max_bytes {
                more = true;
                break;
            }
            let bytes = self.read_entry(&state, entry)?;
            total += bytes.len();
            batches.push(Batch {
                first_seq: JournalSeq(entry.first_seq),
                last_seq: JournalSeq(entry.last_seq),
                epoch: entry.epoch,
                sealed_ms: entry.sealed_ms,
                bytes,
            });
        }
        Ok(ReadPage {
            batches,
            head: JournalSeq(state.head),
            floor: JournalSeq(state.floor),
            more,
        })
    }

    fn truncate(&self, fence: &Fence, through: JournalSeq) -> Result<(), SinkError> {
        let mut state = self.lock();
        Self::check_fence(&state, fence)?;
        // Never past what the committed checkpoint covers (the Durable Object's rule).
        let through = match &self.checkpoint_watermark {
            Some(watermark) => {
                let covered = watermark()
                    .map_err(|error| {
                        SinkError::Unavailable(format!("read the checkpoint pointer: {error}"))
                    })?
                    .unwrap_or(0);
                let effective = through.0.min(covered.max(state.floor));
                if effective < through.0 {
                    log::warn!(
                        "journal sink {}: a truncation through {} clamped to {effective}, the \
                         committed checkpoint's watermark",
                        self.path.display(),
                        through.0
                    );
                }
                JournalSeq(effective)
            }
            None => through,
        };
        if through.0 <= state.floor {
            return Ok(());
        }
        let frame = sink_frame(
            MODE_FLOOR,
            through.0,
            wall_ms(),
            &[("floor", Value::from(through.0))],
            &[],
        )?;
        self.write_frames(&mut state, &frame)?;
        state.floor = through.0;
        let mut dropped = 0u64;
        let entries = std::mem::take(&mut state.entries);
        let mut kept = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.last_seq <= through.0 {
                dropped += entry.end - entry.start;
            } else {
                kept.push(entry);
            }
        }
        state.entries = kept;
        state.dead += dropped;
        if state.dead >= COMPACT_DEAD_BYTES && state.dead.saturating_mul(2) >= state.len {
            // The floor frame above is the commit point; a failed rewrite leaves the old
            // file, which says the same thing.
            if let Err(error) = self.compact(&mut state) {
                log::warn!(
                    "journal sink {}: compaction failed: {error}",
                    self.path.display()
                );
            }
        }
        Ok(())
    }
}

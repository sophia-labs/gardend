//! Journal records: one durable write as the journal holds it, and its encoding on the
//! garden-ledger frame codec (cloud-4 storage design, section 3.1 and section 5 row 4).
//!
//! Every record is one ledger frame (`garden_ledger::frame`, format v1): a canonical-JSON
//! header guarded by a crc32c, then the payload guarded by its own crc32c and by the
//! blake3 `payload_hash` in the header. The journal fills the header like this:
//!
//! | Field | Value |
//! |---|---|
//! | `v` | 1 (the frame format) |
//! | `origin` | the journal's origin (`journal` unless configured) |
//! | `seq` | the record's journal sequence number |
//! | `hlc` | when the record was sequenced |
//! | `witness`, `vocab` | `garden:journal`, `garden.journal` |
//! | `subjects` | empty |
//! | `mode` | the record kind, `journal.<kind>` (table below) |
//! | `jv` | the record layout version, [`RECORD_VERSION`] |
//! | other keys | the kind's fields (table below) |
//!
//! | Kind (`mode`) | Header fields | Payload |
//! |---|---|---|
//! | `journal.ydoc` | `room`: the room's sidecar, profile-relative | the yrs v1 update |
//! | `journal.ledger` | `dir`: the ledger directory, `stream`: the stream's origin | frames, garden-ledger encoding |
//! | `journal.put` | `path` | the file's whole new content |
//! | `journal.put-part` | `path`, `offset`, `total` | one part of a put too large for one frame |
//! | `journal.write-at` | `path`, `offset` | bytes written at `offset` (an append) |
//! | `journal.remove` | `path` | empty |
//! | `journal.remove-tree` | `path` | empty |
//! | `journal.store` | `store`, `counter`, `ingest_epoch` | one tapped RocksDB write batch |
//! | `journal.ingest` | `store` and `ingest_epoch` when known | empty |
//! | `journal.checkpoint` | `watermark` | empty |
//! | `journal.part` | `offset`, `total` | one slice of another record's whole frame, too large for a batch |
//!
//! A reader refuses a record whose `jv` it does not know, whose kind it does not know, or
//! whose path is not a plain relative path: replay cannot skip a record and stay correct,
//! and a path from the sink must never write outside the profile.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path};

use garden_ledger::frame::{self, FrameError, PayloadState};
use garden_ledger::{Header, Hlc, HlcClock, Mode, OriginId};
use serde_json::Value;

/// The record layout version written as `jv` in every record header.
pub(crate) const RECORD_VERSION: u64 = 1;
/// The `vocab` of every record.
pub(crate) const RECORD_VOCAB: &str = "garden.journal";
/// The `witness` of every record.
pub(crate) const RECORD_WITNESS: &str = "garden:journal";
/// The largest payload one put record carries. A file put above it is journaled as parts
/// (`journal.put-part`). The frame codec's own limit is 64 MiB. A frame still larger than a
/// batch may hold (`JournalConfig::spill_bytes`) travels as `journal.part` records.
pub(crate) const MAX_RECORD_PAYLOAD: usize = 32 * 1024 * 1024;

const MODE_YDOC: &str = "journal.ydoc";
const MODE_LEDGER: &str = "journal.ledger";
const MODE_PUT: &str = "journal.put";
const MODE_PUT_PART: &str = "journal.put-part";
const MODE_WRITE_AT: &str = "journal.write-at";
const MODE_REMOVE: &str = "journal.remove";
const MODE_REMOVE_TREE: &str = "journal.remove-tree";
const MODE_STORE: &str = "journal.store";
const MODE_INGEST: &str = "journal.ingest";
const MODE_CHECKPOINT: &str = "journal.checkpoint";
const MODE_PART: &str = "journal.part";

/// One durable write, in the form the journal keeps. Paths are relative to the profile
/// and use `/`. Built borrowed from what a write site holds; decoded owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Record<'a> {
    /// A yrs v1 update applied to the room whose sidecar is `room` (design row 5).
    Ydoc {
        room: Cow<'a, str>,
        update: Cow<'a, [u8]>,
    },
    /// Frames of one ledger stream, in the garden-ledger encoding, that the stream at
    /// `dir/{origin}.log` now holds (design row 6). Replay hands them to `Ledger::apply`,
    /// which deduplicates by position.
    Ledger {
        dir: Cow<'a, str>,
        origin: Cow<'a, str>,
        frames: Cow<'a, [u8]>,
    },
    /// A file operation (design row 7).
    File(FileOp<'a>),
    /// One RocksDB write batch from the store at `store`, as the patched store's write tap
    /// hands it over: gardend's own per-store `counter`, the store's `ingest_epoch`, and the
    /// batch bytes, opaque here (design row 9; `oxigraph-tap-experiment.md`).
    StoreBatch {
        store: Cow<'a, str>,
        counter: u64,
        ingest_epoch: u64,
        batch: Cow<'a, [u8]>,
    },
    /// A write reached the disk without passing through the journal: a bulk load (it
    /// bypasses RocksDB's write-ahead log), or a record that could not be encoded. Nothing
    /// sequenced after it ships until a checkpoint that covers it has committed.
    IngestBarrier {
        store: Option<Cow<'a, str>>,
        ingest_epoch: Option<u64>,
    },
    /// A checkpoint covering every record at or below `watermark` has committed.
    Checkpoint { watermark: u64 },
    /// One slice of another record's whole frame (`bytes` at `offset` of `total`), for a
    /// record larger than a batch may hold. The parts of one record are consecutive records;
    /// replay applies the record once its last part arrives, and drops a run that never
    /// completes (a crash between two batches of the call, or a run whose start a checkpoint
    /// already covers).
    Part {
        offset: u64,
        total: u64,
        bytes: Cow<'a, [u8]>,
    },
}

/// A file operation. Each is an overwrite (last writer wins per path) or a byte-range
/// write at a fixed offset, so replaying an ordered suffix onto any state between the
/// suffix's start and its end gives the end state (design section 3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileOp<'a> {
    /// The file's whole content (a temp file and rename; a copy; a new link).
    Put {
        path: Cow<'a, str>,
        bytes: Cow<'a, [u8]>,
    },
    /// One part of a put larger than [`MAX_RECORD_PAYLOAD`]. The parts of one put are
    /// consecutive records of one batch; the last one (`offset + len == total`) renames
    /// the assembled file into place.
    PutPart {
        path: Cow<'a, str>,
        offset: u64,
        total: u64,
        bytes: Cow<'a, [u8]>,
    },
    /// Bytes written at `offset` without truncating (an append, recorded with the offset
    /// it landed at, so a second application writes the same bytes to the same place).
    WriteAt {
        path: Cow<'a, str>,
        offset: u64,
        bytes: Cow<'a, [u8]>,
    },
    /// The file removed.
    Remove { path: Cow<'a, str> },
    /// The directory tree removed.
    RemoveTree { path: Cow<'a, str> },
}

impl FileOp<'_> {
    /// The profile-relative path the operation changes.
    pub(crate) fn path(&self) -> &str {
        match self {
            FileOp::Put { path, .. }
            | FileOp::PutPart { path, .. }
            | FileOp::WriteAt { path, .. }
            | FileOp::Remove { path }
            | FileOp::RemoveTree { path } => path,
        }
    }
}

/// The kind of a record, for errors and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordKind {
    Ydoc,
    Ledger,
    File,
    StoreBatch,
    IngestBarrier,
    Checkpoint,
    Part,
}

impl RecordKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Ydoc => "ydoc",
            Self::Ledger => "ledger",
            Self::File => "file",
            Self::StoreBatch => "store",
            Self::IngestBarrier => "ingest",
            Self::Checkpoint => "checkpoint",
            Self::Part => "part",
        }
    }
}

impl fmt::Display for RecordKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

impl<'a> Record<'a> {
    pub(crate) fn kind(&self) -> RecordKind {
        match self {
            Self::Ydoc { .. } => RecordKind::Ydoc,
            Self::Ledger { .. } => RecordKind::Ledger,
            Self::File(_) => RecordKind::File,
            Self::StoreBatch { .. } => RecordKind::StoreBatch,
            Self::IngestBarrier { .. } => RecordKind::IngestBarrier,
            Self::Checkpoint { .. } => RecordKind::Checkpoint,
            Self::Part { .. } => RecordKind::Part,
        }
    }

    /// A Y.Doc delta for the room whose sidecar is `room`.
    pub(crate) fn ydoc(room: impl Into<Cow<'a, str>>, update: &'a [u8]) -> Record<'a> {
        Record::Ydoc {
            room: room.into(),
            update: Cow::Borrowed(update),
        }
    }

    /// Frames now held by the ledger stream `dir/{origin}.log`.
    pub(crate) fn ledger(
        dir: impl Into<Cow<'a, str>>,
        origin: impl Into<Cow<'a, str>>,
        frames: &'a [u8],
    ) -> Record<'a> {
        Record::Ledger {
            dir: dir.into(),
            origin: origin.into(),
            frames: Cow::Borrowed(frames),
        }
    }

    /// A tapped RocksDB write batch.
    pub(crate) fn store_batch(
        store: impl Into<Cow<'a, str>>,
        counter: u64,
        ingest_epoch: u64,
        batch: &'a [u8],
    ) -> Record<'a> {
        Record::StoreBatch {
            store: store.into(),
            counter,
            ingest_epoch,
            batch: Cow::Borrowed(batch),
        }
    }

    /// The records of a whole-file put: one `Put`, or `PutPart`s above
    /// [`MAX_RECORD_PAYLOAD`]. Append them in one call so they share a batch.
    pub(crate) fn put(path: impl Into<Cow<'a, str>>, bytes: &'a [u8]) -> Vec<Record<'a>> {
        Self::put_with_part_size(path.into(), bytes, MAX_RECORD_PAYLOAD)
    }

    /// [`Record::put`] with a chosen part size.
    pub(crate) fn put_with_part_size(
        path: Cow<'a, str>,
        bytes: &'a [u8],
        part: usize,
    ) -> Vec<Record<'a>> {
        let part = part.max(1);
        if bytes.len() <= part {
            return vec![Record::File(FileOp::Put {
                path,
                bytes: Cow::Borrowed(bytes),
            })];
        }
        let total = bytes.len() as u64;
        bytes
            .chunks(part)
            .enumerate()
            .map(|(index, chunk)| {
                Record::File(FileOp::PutPart {
                    path: path.clone(),
                    offset: (index * part) as u64,
                    total,
                    bytes: Cow::Borrowed(chunk),
                })
            })
            .collect()
    }

    /// [`Record::put`] for bytes the caller owns (a file read back after a copy).
    pub(crate) fn put_owned(path: String, bytes: Vec<u8>) -> Vec<Record<'static>> {
        if bytes.len() <= MAX_RECORD_PAYLOAD {
            return vec![Record::File(FileOp::Put {
                path: Cow::Owned(path),
                bytes: Cow::Owned(bytes),
            })];
        }
        let total = bytes.len() as u64;
        bytes
            .chunks(MAX_RECORD_PAYLOAD)
            .enumerate()
            .map(|(index, chunk)| {
                Record::File(FileOp::PutPart {
                    path: Cow::Owned(path.clone()),
                    offset: (index * MAX_RECORD_PAYLOAD) as u64,
                    total,
                    bytes: Cow::Owned(chunk.to_vec()),
                })
            })
            .collect()
    }

    /// Bytes written at `offset` (an append).
    pub(crate) fn write_at(
        path: impl Into<Cow<'a, str>>,
        offset: u64,
        bytes: &'a [u8],
    ) -> Record<'a> {
        Record::File(FileOp::WriteAt {
            path: path.into(),
            offset,
            bytes: Cow::Borrowed(bytes),
        })
    }

    /// A file removed.
    pub(crate) fn remove(path: impl Into<Cow<'a, str>>) -> Record<'a> {
        Record::File(FileOp::Remove { path: path.into() })
    }

    /// A directory tree removed.
    pub(crate) fn remove_tree(path: impl Into<Cow<'a, str>>) -> Record<'a> {
        Record::File(FileOp::RemoveTree { path: path.into() })
    }

    /// The same record, owning its data.
    pub(crate) fn into_owned(self) -> Record<'static> {
        fn text(value: Cow<'_, str>) -> Cow<'static, str> {
            Cow::Owned(value.into_owned())
        }
        fn bytes(value: Cow<'_, [u8]>) -> Cow<'static, [u8]> {
            Cow::Owned(value.into_owned())
        }
        match self {
            Record::Ydoc { room, update } => Record::Ydoc {
                room: text(room),
                update: bytes(update),
            },
            Record::Ledger {
                dir,
                origin,
                frames,
            } => Record::Ledger {
                dir: text(dir),
                origin: text(origin),
                frames: bytes(frames),
            },
            Record::File(op) => Record::File(match op {
                FileOp::Put { path, bytes: data } => FileOp::Put {
                    path: text(path),
                    bytes: bytes(data),
                },
                FileOp::PutPart {
                    path,
                    offset,
                    total,
                    bytes: data,
                } => FileOp::PutPart {
                    path: text(path),
                    offset,
                    total,
                    bytes: bytes(data),
                },
                FileOp::WriteAt {
                    path,
                    offset,
                    bytes: data,
                } => FileOp::WriteAt {
                    path: text(path),
                    offset,
                    bytes: bytes(data),
                },
                FileOp::Remove { path } => FileOp::Remove { path: text(path) },
                FileOp::RemoveTree { path } => FileOp::RemoveTree { path: text(path) },
            }),
            Record::StoreBatch {
                store,
                counter,
                ingest_epoch,
                batch,
            } => Record::StoreBatch {
                store: text(store),
                counter,
                ingest_epoch,
                batch: bytes(batch),
            },
            Record::IngestBarrier {
                store,
                ingest_epoch,
            } => Record::IngestBarrier {
                store: store.map(text),
                ingest_epoch,
            },
            Record::Checkpoint { watermark } => Record::Checkpoint { watermark },
            Record::Part {
                offset,
                total,
                bytes: data,
            } => Record::Part {
                offset,
                total,
                bytes: bytes(data),
            },
        }
    }
}

/// Why a record could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecordError {
    /// The frame itself is bad (short, a crc, a frame version this build does not know).
    Frame(FrameError),
    /// The payload fails its hash although its crc held.
    Payload(PayloadState),
    /// The record layout version (`jv`) is not one this build reads.
    Version(u64),
    /// The header carries no `jv`: not a journal record.
    MissingVersion,
    /// A record kind this build does not know.
    UnknownKind(String),
    /// A field the kind requires is missing or has the wrong type.
    Field(&'static str),
    /// A path that is not a plain relative path.
    Path(String),
    /// The records of a batch are not dense from its first sequence to its last.
    Sequence { expected: u64, found: u64 },
}

impl fmt::Display for RecordError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Frame(error) => write!(formatter, "journal frame: {error}"),
            Self::Payload(state) => write!(formatter, "journal payload is {state:?}"),
            Self::Version(version) => write!(
                formatter,
                "journal record version {version} is not {RECORD_VERSION}, the one this gardend reads"
            ),
            Self::MissingVersion => formatter.write_str("frame has no journal record version (jv)"),
            Self::UnknownKind(kind) => write!(formatter, "unknown journal record kind {kind:?}"),
            Self::Field(field) => write!(formatter, "journal record field {field:?} is missing or malformed"),
            Self::Path(path) => write!(formatter, "journal path {path:?} is not a plain relative path"),
            Self::Sequence { expected, found } => write!(
                formatter,
                "journal records out of sequence: expected {expected}, found {found}"
            ),
        }
    }
}

impl std::error::Error for RecordError {}

/// A path the journal may carry: non-empty, relative, every component a plain name.
pub(crate) fn check_relative(path: &str) -> Result<(), RecordError> {
    let plain = !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if plain {
        Ok(())
    } else {
        Err(RecordError::Path(path.to_string()))
    }
}

/// A record ready to be framed: everything but its sequence number and clock, computed
/// outside the journal's lock (the payload hash is the expensive part).
pub(crate) struct Prepared<'r> {
    kind: RecordKind,
    mode: &'static str,
    extra: BTreeMap<String, Value>,
    payload: &'r [u8],
    payload_hash: String,
}

impl<'r> Prepared<'r> {
    pub(crate) fn of(record: &'r Record<'_>) -> Prepared<'r> {
        let mut extra = BTreeMap::new();
        extra.insert("jv".to_string(), Value::from(RECORD_VERSION));
        let empty: &'r [u8] = &[];
        let (mode, payload): (&'static str, &'r [u8]) = match record {
            Record::Ydoc { room, update } => {
                extra.insert("room".to_string(), Value::from(&**room));
                (MODE_YDOC, &**update)
            }
            Record::Ledger {
                dir,
                origin,
                frames,
            } => {
                extra.insert("dir".to_string(), Value::from(&**dir));
                extra.insert("stream".to_string(), Value::from(&**origin));
                (MODE_LEDGER, &**frames)
            }
            Record::File(FileOp::Put { path, bytes }) => {
                extra.insert("path".to_string(), Value::from(&**path));
                (MODE_PUT, &**bytes)
            }
            Record::File(FileOp::PutPart {
                path,
                offset,
                total,
                bytes,
            }) => {
                extra.insert("path".to_string(), Value::from(&**path));
                extra.insert("offset".to_string(), Value::from(*offset));
                extra.insert("total".to_string(), Value::from(*total));
                (MODE_PUT_PART, &**bytes)
            }
            Record::File(FileOp::WriteAt {
                path,
                offset,
                bytes,
            }) => {
                extra.insert("path".to_string(), Value::from(&**path));
                extra.insert("offset".to_string(), Value::from(*offset));
                (MODE_WRITE_AT, &**bytes)
            }
            Record::File(FileOp::Remove { path }) => {
                extra.insert("path".to_string(), Value::from(&**path));
                (MODE_REMOVE, empty)
            }
            Record::File(FileOp::RemoveTree { path }) => {
                extra.insert("path".to_string(), Value::from(&**path));
                (MODE_REMOVE_TREE, empty)
            }
            Record::StoreBatch {
                store,
                counter,
                ingest_epoch,
                batch,
            } => {
                extra.insert("store".to_string(), Value::from(&**store));
                extra.insert("counter".to_string(), Value::from(*counter));
                extra.insert("ingest_epoch".to_string(), Value::from(*ingest_epoch));
                (MODE_STORE, &**batch)
            }
            Record::IngestBarrier {
                store,
                ingest_epoch,
            } => {
                if let Some(store) = store {
                    extra.insert("store".to_string(), Value::from(&**store));
                }
                if let Some(ingest_epoch) = ingest_epoch {
                    extra.insert("ingest_epoch".to_string(), Value::from(*ingest_epoch));
                }
                (MODE_INGEST, empty)
            }
            Record::Checkpoint { watermark } => {
                extra.insert("watermark".to_string(), Value::from(*watermark));
                (MODE_CHECKPOINT, empty)
            }
            Record::Part {
                offset,
                total,
                bytes,
            } => {
                extra.insert("offset".to_string(), Value::from(*offset));
                extra.insert("total".to_string(), Value::from(*total));
                (MODE_PART, &**bytes)
            }
        };
        Prepared {
            kind: record.kind(),
            mode,
            extra,
            payload,
            payload_hash: frame::payload_hash(payload),
        }
    }

    pub(crate) fn kind(&self) -> RecordKind {
        self.kind
    }

    /// The record's frame at `seq`.
    pub(crate) fn frame(
        &self,
        origin: &OriginId,
        seq: u64,
        hlc: Hlc,
    ) -> Result<Vec<u8>, FrameError> {
        let payload_len = u32::try_from(self.payload.len())
            .map_err(|_| FrameError::TooLarge(self.payload.len()))?;
        let header = Header {
            v: frame::VERSION,
            origin: origin.clone(),
            seq,
            hlc,
            witness: RECORD_WITNESS.to_string(),
            vocab: RECORD_VOCAB.to_string(),
            subjects: Vec::new(),
            mode: Mode::Other(self.mode.to_string()),
            payload_hash: self.payload_hash.clone(),
            payload_len,
            txn: None,
            sig: None,
            extra: self.extra.clone(),
        };
        let header_bytes = frame::canonical_header_bytes(&header)?;
        frame::assemble(&header_bytes, self.payload)
    }
}

/// Frame `records` as consecutive sequence numbers from `first_seq`, concatenated: the
/// bytes of one batch. The journal does this under its lock, record by record; this is
/// the same encoding for tools and tests.
pub(crate) fn encode_records(
    origin: &OriginId,
    first_seq: u64,
    wall_ms: u64,
    records: &[Record<'_>],
) -> Result<Vec<u8>, FrameError> {
    let mut clock = HlcClock::new();
    let mut out = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let frame =
            Prepared::of(record).frame(origin, first_seq + index as u64, clock.now(wall_ms))?;
        out.extend_from_slice(&frame);
    }
    Ok(out)
}

/// One record read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedRecord {
    pub(crate) seq: u64,
    pub(crate) hlc: Hlc,
    pub(crate) record: Record<'static>,
    /// Bytes the record's frame occupies.
    pub(crate) frame_len: usize,
}

fn text_field(extra: &BTreeMap<String, Value>, key: &'static str) -> Result<String, RecordError> {
    extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or(RecordError::Field(key))
}

fn path_field(
    extra: &BTreeMap<String, Value>,
    key: &'static str,
) -> Result<Cow<'static, str>, RecordError> {
    let path = text_field(extra, key)?;
    check_relative(&path)?;
    Ok(Cow::Owned(path))
}

fn number_field(extra: &BTreeMap<String, Value>, key: &'static str) -> Result<u64, RecordError> {
    extra
        .get(key)
        .and_then(Value::as_u64)
        .ok_or(RecordError::Field(key))
}

/// Read the record framed at the start of `bytes`; trailing bytes are ignored.
pub(crate) fn decode_record(bytes: &[u8]) -> Result<DecodedRecord, RecordError> {
    let frame::Decoded {
        header,
        payload,
        state,
        frame_len,
        ..
    } = frame::decode(bytes).map_err(RecordError::Frame)?;
    if state != PayloadState::Intact {
        return Err(RecordError::Payload(state));
    }
    let version = header
        .extra
        .get("jv")
        .ok_or(RecordError::MissingVersion)?
        .as_u64()
        .ok_or(RecordError::Field("jv"))?;
    if version != RECORD_VERSION {
        return Err(RecordError::Version(version));
    }
    let mode = match &header.mode {
        Mode::Other(name) => name.as_str(),
        known => return Err(RecordError::UnknownKind(known.as_str().to_string())),
    };
    let extra = &header.extra;
    let record = match mode {
        MODE_YDOC => Record::Ydoc {
            room: path_field(extra, "room")?,
            update: Cow::Owned(payload),
        },
        MODE_LEDGER => Record::Ledger {
            dir: path_field(extra, "dir")?,
            origin: Cow::Owned(text_field(extra, "stream")?),
            frames: Cow::Owned(payload),
        },
        MODE_PUT => Record::File(FileOp::Put {
            path: path_field(extra, "path")?,
            bytes: Cow::Owned(payload),
        }),
        MODE_PUT_PART => Record::File(FileOp::PutPart {
            path: path_field(extra, "path")?,
            offset: number_field(extra, "offset")?,
            total: number_field(extra, "total")?,
            bytes: Cow::Owned(payload),
        }),
        MODE_WRITE_AT => Record::File(FileOp::WriteAt {
            path: path_field(extra, "path")?,
            offset: number_field(extra, "offset")?,
            bytes: Cow::Owned(payload),
        }),
        MODE_REMOVE => Record::File(FileOp::Remove {
            path: path_field(extra, "path")?,
        }),
        MODE_REMOVE_TREE => Record::File(FileOp::RemoveTree {
            path: path_field(extra, "path")?,
        }),
        MODE_STORE => Record::StoreBatch {
            store: path_field(extra, "store")?,
            counter: number_field(extra, "counter")?,
            ingest_epoch: number_field(extra, "ingest_epoch")?,
            batch: Cow::Owned(payload),
        },
        MODE_INGEST => Record::IngestBarrier {
            store: match extra.get("store") {
                Some(_) => Some(path_field(extra, "store")?),
                None => None,
            },
            ingest_epoch: match extra.get("ingest_epoch") {
                Some(_) => Some(number_field(extra, "ingest_epoch")?),
                None => None,
            },
        },
        MODE_CHECKPOINT => Record::Checkpoint {
            watermark: number_field(extra, "watermark")?,
        },
        MODE_PART => Record::Part {
            offset: number_field(extra, "offset")?,
            total: number_field(extra, "total")?,
            bytes: Cow::Owned(payload),
        },
        other => return Err(RecordError::UnknownKind(other.to_string())),
    };
    Ok(DecodedRecord {
        seq: header.seq,
        hlc: header.hlc,
        record,
        frame_len,
    })
}

/// Read every record of a batch and check they are exactly `first..=last`, in order.
pub(crate) fn decode_batch(
    first: u64,
    last: u64,
    bytes: &[u8],
) -> Result<Vec<DecodedRecord>, RecordError> {
    let mut records = Vec::new();
    let mut position = 0usize;
    let mut expected = first;
    while position < bytes.len() {
        let decoded = decode_record(&bytes[position..])?;
        if decoded.seq != expected {
            return Err(RecordError::Sequence {
                expected,
                found: decoded.seq,
            });
        }
        position += decoded.frame_len;
        expected += 1;
        records.push(decoded);
    }
    if expected != last.saturating_add(1) {
        return Err(RecordError::Sequence {
            expected: last,
            found: expected.saturating_sub(1),
        });
    }
    Ok(records)
}

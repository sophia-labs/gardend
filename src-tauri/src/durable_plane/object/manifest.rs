//! Manifest v1: one immutable object per checkpoint that names every byte of
//! it (cloud-4 `design/storage.md` section 2.3; `docs/object-plane.md`).
//!
//! The stored object is zstd over
//!
//! ```text
//! sophia-object-manifest 1 <b3 of the body>\n<body: the manifest as JSON>
//! ```
//!
//! The manifest's identity is the BLAKE3 of the body bytes exactly as stored,
//! so it verifies offline without re-serializing anything: the header names
//! the hash, the pointer names it again, and a reader checks both. The body
//! binds the graph, the checkpoint sequence and epoch, the journal watermark
//! it covers, the engine that wrote it, the RocksDB stores it holds, and the
//! full inventory: every file with its size, hash, class (hot or cold) and
//! location (empty, a slice of a pack, or a list of chunks). Hydration needs
//! nothing else.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::chunk::zstd_decode_bounded;
use super::layout::safe_relative;

pub(crate) const MANIFEST_FORMAT: u32 = 1;
const MANIFEST_MAGIC: &str = "sophia-object-manifest";
/// The most a manifest may decode to. A bound against hostile frames, not a
/// target: a 40,000-file graph's manifest is under 15 MB of JSON.
const MANIFEST_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// zstd level for manifests (they are small and read once per wake).
const MANIFEST_ZSTD_LEVEL: i32 = 9;

/// BLAKE3 of the empty input, the hash an empty file is recorded with.
pub(crate) fn empty_hash() -> String {
    hash_hex(&[])
}

/// Lowercase hex BLAKE3 of `bytes`.
pub(crate) fn hash_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(crate) fn is_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// `m/{seq:012}-e{epoch:010}.mf`: unique per (sequence, epoch), never
/// overwritten.
pub(crate) fn manifest_key(seq: u64, epoch: u64) -> String {
    format!("m/{seq:012}-e{epoch:010}.mf")
}

/// `p/{b3}`: a pack, named by the BLAKE3 of its bytes.
pub(crate) fn pack_key(b3: &str) -> String {
    format!("p/{b3}")
}

/// `b/{b3[0:2]}/{b3}`: a chunk or whole blob, named by the BLAKE3 of its
/// stored bytes.
pub(crate) fn blob_key(b3: &str) -> String {
    format!("b/{}/{b3}", &b3[..2.min(b3.len())])
}

/// Which graph a manifest belongs to. Hydration refuses a manifest bound to
/// another graph or generation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct GraphBinding {
    pub(crate) owner: String,
    pub(crate) graph_id: String,
    pub(crate) generation: u64,
}

/// The engine that wrote a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EngineStamp {
    pub(crate) gardend: String,
    /// `crate::storage_format::STORAGE_FORMAT`: hydration refuses another.
    pub(crate) storage_format: u32,
}

impl EngineStamp {
    pub(crate) fn current() -> Self {
        Self {
            gardend: env!("CARGO_PKG_VERSION").to_string(),
            storage_format: crate::storage_format::STORAGE_FORMAT,
        }
    }
}

/// The checkpoint this one was taken against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ParentRef {
    pub(crate) seq: u64,
    pub(crate) b3: String,
}

/// One RocksDB store the checkpoint holds, with the design's `S_c`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoreRecord {
    pub(crate) path: String,
    /// gardend's write epoch the store's checkpoint covers.
    pub(crate) covered_write_epoch: u64,
    /// RocksDB's sequence number, once the Oxigraph patch exposes it.
    pub(crate) rocks_sequence: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FileClass {
    /// Hydrated before the cell serves.
    Hot,
    /// History payloads, restore-point bundles, keepsakes: the cold seam may
    /// leave these remote and fetch them on first read. The first ship
    /// hydrates them too.
    Cold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Encoding {
    Raw,
    Zstd,
}

/// One chunk object of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChunkRef {
    /// BLAKE3 of the stored object (its key is `blob_key(b3)`).
    pub(crate) b3: String,
    /// Stored bytes.
    pub(crate) size: u64,
    /// BLAKE3 of the chunk's bytes before encoding (equal to `b3` when raw).
    pub(crate) raw_b3: String,
    pub(crate) raw_size: u64,
    pub(crate) encoding: Encoding,
}

/// A file's bytes inside a pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackSlice {
    /// BLAKE3 of the pack object (its key is `pack_key(pack)`).
    pub(crate) pack: String,
    pub(crate) offset: u64,
    /// Stored bytes in the pack.
    pub(crate) size: u64,
    pub(crate) encoding: Encoding,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Location {
    Empty,
    Pack(PackSlice),
    Chunks(Vec<ChunkRef>),
}

/// One file of the checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileEntry {
    /// Relative to the profile, `/`-separated.
    pub(crate) path: String,
    pub(crate) size: u64,
    /// BLAKE3 of the file's bytes.
    pub(crate) b3: String,
    /// The modification time the capture saw, restored at hydrate (0: none).
    pub(crate) mtime_ns: u64,
    pub(crate) class: FileClass,
    pub(crate) loc: Location,
}

/// A pack the manifest references, with its whole size (live or not), so a
/// repack can tell how much of it is still used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackRecord {
    pub(crate) b3: String,
    pub(crate) size: u64,
    pub(crate) class: FileClass,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) format: u32,
    pub(crate) graph: GraphBinding,
    pub(crate) seq: u64,
    pub(crate) epoch: u64,
    pub(crate) parent: Option<ParentRef>,
    pub(crate) created_ms: u64,
    pub(crate) engine: EngineStamp,
    /// Every journal batch at or below this sequence is in the checkpoint.
    pub(crate) journal_watermark: Option<u64>,
    pub(crate) stores: Vec<StoreRecord>,
    pub(crate) packs: Vec<PackRecord>,
    /// Sorted by path, each path once.
    pub(crate) files: Vec<FileEntry>,
}

/// A manifest as stored, with its identity.
#[derive(Debug, Clone)]
pub(crate) struct EncodedManifest {
    pub(crate) bytes: Vec<u8>,
    pub(crate) b3: String,
}

impl Manifest {
    /// Encode for storage; refuses a manifest that does not validate.
    pub(crate) fn encode(&self) -> Result<EncodedManifest, String> {
        self.validate()?;
        let body = serde_json::to_vec(self).map_err(|error| format!("encode manifest: {error}"))?;
        let b3 = hash_hex(&body);
        let mut framed = format!("{MANIFEST_MAGIC} {MANIFEST_FORMAT} {b3}\n").into_bytes();
        framed.extend_from_slice(&body);
        let bytes = zstd::stream::encode_all(&framed[..], MANIFEST_ZSTD_LEVEL)
            .map_err(|error| format!("compress manifest: {error}"))?;
        Ok(EncodedManifest { bytes, b3 })
    }

    /// Decode and verify a stored manifest: the frame, the header's hash
    /// against the body, `expected_b3` (the pointer's) when given, and every
    /// structural rule of [`Manifest::validate`]. Returns the manifest and its
    /// identity.
    pub(crate) fn decode(
        stored: &[u8],
        expected_b3: Option<&str>,
    ) -> Result<(Self, String), String> {
        let framed = zstd_decode_bounded(stored, MANIFEST_MAX_BYTES)
            .map_err(|error| format!("manifest is not a readable object: {error}"))?;
        let newline = framed
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or("manifest has no header line")?;
        let header = std::str::from_utf8(&framed[..newline])
            .map_err(|_| "manifest header is not UTF-8".to_string())?;
        let body = &framed[newline + 1..];
        let mut fields = header.split(' ');
        let (magic, format, named) = (fields.next(), fields.next(), fields.next());
        if magic != Some(MANIFEST_MAGIC) || fields.next().is_some() {
            return Err(format!(
                "manifest header {header:?} is not a {MANIFEST_MAGIC} header"
            ));
        }
        if format != Some("1") {
            return Err(format!(
                "manifest format {} is not one this gardend reads ({MANIFEST_FORMAT})",
                format.unwrap_or("?")
            ));
        }
        let named = named.unwrap_or_default();
        let actual = hash_hex(body);
        if actual != named {
            return Err(format!(
                "manifest body hashes to {actual}, but its header names {named}: the object was altered"
            ));
        }
        if let Some(expected) = expected_b3 {
            if actual != expected {
                return Err(format!(
                    "manifest is {actual}, but the checkpoint pointer names {expected}"
                ));
            }
        }
        let manifest: Manifest =
            serde_json::from_slice(body).map_err(|error| format!("manifest body: {error}"))?;
        manifest.validate()?;
        Ok((manifest, actual))
    }

    /// The structural rules every manifest keeps; a reader refuses any
    /// manifest that breaks one.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.format != MANIFEST_FORMAT {
            return Err(format!(
                "manifest format {} is not {MANIFEST_FORMAT}",
                self.format
            ));
        }
        if self.graph.graph_id.is_empty() {
            return Err("manifest names no graph".into());
        }
        if self.seq == 0 {
            return Err("manifest sequence 0 is reserved for \"no checkpoint\"".into());
        }
        if let Some(parent) = &self.parent {
            if parent.seq >= self.seq || !is_hash(&parent.b3) {
                return Err(format!(
                    "manifest {} names parent {} {:?}, which cannot precede it",
                    self.seq, parent.seq, parent.b3
                ));
            }
        }
        let mut packs: BTreeMap<&str, &PackRecord> = BTreeMap::new();
        for pack in &self.packs {
            if !is_hash(&pack.b3) || packs.insert(pack.b3.as_str(), pack).is_some() {
                return Err(format!("manifest lists pack {:?} badly or twice", pack.b3));
            }
        }
        let mut store_paths = BTreeSet::new();
        for store in &self.stores {
            if !safe_relative(&store.path) || !store_paths.insert(store.path.as_str()) {
                return Err(format!(
                    "manifest lists store {:?} badly or twice",
                    store.path
                ));
            }
        }
        let empty = empty_hash();
        let mut previous: Option<&str> = None;
        for entry in &self.files {
            let path = entry.path.as_str();
            if !safe_relative(path) {
                return Err(format!("manifest names an unsafe path {path:?}"));
            }
            if previous.is_some_and(|previous| previous >= path) {
                return Err(format!(
                    "manifest paths are not sorted and unique at {path:?}"
                ));
            }
            previous = Some(path);
            if !is_hash(&entry.b3) {
                return Err(format!("{path}: {:?} is not a BLAKE3 hash", entry.b3));
            }
            match &entry.loc {
                Location::Empty => {
                    if entry.size != 0 || entry.b3 != empty {
                        return Err(format!("{path}: an empty location for a non-empty file"));
                    }
                }
                Location::Pack(slice) => {
                    let pack = packs.get(slice.pack.as_str()).ok_or_else(|| {
                        format!(
                            "{path}: pack {} is not in the manifest's pack list",
                            slice.pack
                        )
                    })?;
                    let end = slice.offset.checked_add(slice.size);
                    if end.is_none_or(|end| end > pack.size) || slice.size == 0 {
                        return Err(format!("{path}: slice lies outside pack {}", slice.pack));
                    }
                    if slice.encoding == Encoding::Raw && slice.size != entry.size {
                        return Err(format!("{path}: raw slice size differs from the file size"));
                    }
                }
                Location::Chunks(chunks) => {
                    if chunks.is_empty() {
                        return Err(format!("{path}: a chunked file with no chunks"));
                    }
                    let mut total: u64 = 0;
                    for chunk in chunks {
                        if !is_hash(&chunk.b3) || !is_hash(&chunk.raw_b3) || chunk.raw_size == 0 {
                            return Err(format!("{path}: malformed chunk {:?}", chunk.b3));
                        }
                        if chunk.encoding == Encoding::Raw
                            && (chunk.b3 != chunk.raw_b3 || chunk.size != chunk.raw_size)
                        {
                            return Err(format!(
                                "{path}: raw chunk {} disagrees with itself",
                                chunk.b3
                            ));
                        }
                        total = total
                            .checked_add(chunk.raw_size)
                            .ok_or_else(|| format!("{path}: chunk sizes overflow"))?;
                    }
                    if total != entry.size {
                        return Err(format!(
                            "{path}: chunks hold {total} bytes, the file {}",
                            entry.size
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Every object key the manifest's files need (packs and blobs), not
    /// counting the manifest itself.
    pub(crate) fn referenced_keys(&self) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        for pack in &self.packs {
            keys.insert(pack_key(&pack.b3));
        }
        for entry in &self.files {
            if let Location::Chunks(chunks) = &entry.loc {
                for chunk in chunks {
                    keys.insert(blob_key(&chunk.b3));
                }
            }
        }
        keys
    }

    pub(crate) fn entry(&self, path: &str) -> Option<&FileEntry> {
        self.files
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
            .ok()
            .map(|index| &self.files[index])
    }

    pub(crate) fn pack(&self, b3: &str) -> Option<&PackRecord> {
        self.packs.iter().find(|pack| pack.b3 == b3)
    }
}

/// Two inventories hold the same content: the same paths, sizes, hashes and
/// classes, wherever the bytes are stored and whatever the recorded times.
pub(crate) fn same_content(left: &[FileEntry], right: &[FileEntry]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(a, b)| {
            a.path == b.path && a.size == b.size && a.b3 == b.b3 && a.class == b.class
        })
}

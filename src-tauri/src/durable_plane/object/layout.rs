//! What a profile path is to the object plane (cloud-4 `design/storage.md`
//! sections 2.1 and 2.3): hot or cold, how its bytes are stored, whether
//! compressing it is worth trying, and when hydration fetches it.
//!
//! Every rule here reads only the path relative to the profile, written with
//! `/` separators (the manifest's spelling), and the file's size.

use super::manifest::FileClass;

pub(crate) const MIB: u64 = 1024 * 1024;

/// The size rules for one plane. The defaults are the design's; tests use
/// smaller values to reach every boundary with small files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Layout {
    /// A non-empty file smaller than this goes into a pack (design: 1 MiB).
    pub(crate) pack_member_max: u64,
    /// A pack is closed before its members' sizes pass this (design: 64 MiB).
    pub(crate) pack_target: u64,
    /// An immutable file is cut into chunks of this size (design: 64 MiB, under
    /// the container's 100 MiB outbound request body).
    pub(crate) fixed_chunk: u64,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            pack_member_max: MIB,
            pack_target: 64 * MIB,
            fixed_chunk: 64 * MIB,
        }
    }
}

/// How one file's bytes are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    /// No bytes; the manifest entry alone recreates it.
    Empty,
    /// A member of a pack.
    Pack,
    /// Fixed-size chunks (immutable files: RocksDB SSTs and blob files,
    /// uploaded originals).
    Fixed,
    /// Content-defined chunks (large mutable files: Y.Doc sidecars, `.log`,
    /// `.jsonl`, indexes), so an append or a local edit re-uploads one or two
    /// chunks.
    ContentDefined,
}

impl Layout {
    pub(crate) fn method(&self, rel: &str, size: u64) -> Method {
        if size == 0 {
            Method::Empty
        } else if size < self.pack_member_max {
            Method::Pack
        } else if immutable(rel) {
            Method::Fixed
        } else {
            Method::ContentDefined
        }
    }

    /// The upper bound of one chunk's bytes under this layout.
    pub(crate) fn chunk_bound(&self, method: Method) -> u64 {
        match method {
            Method::Fixed => self.fixed_chunk.max(1),
            Method::ContentDefined => super::chunk::CDC_MAX as u64,
            Method::Pack => self.pack_member_max,
            Method::Empty => 0,
        }
    }
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// Files that are never rewritten in place once written.
fn immutable(rel: &str) -> bool {
    let name = file_name(rel);
    name.ends_with(".sst") || name.ends_with(".blob") || rel.contains("/original/")
}

/// The design's hot/cold split (section 2.1). Unknown paths are hot:
/// misclassifying something as hot costs bytes, misclassifying it as cold
/// costs a silent wrong answer.
///
/// Cold: `graphs/{g}/documents/{d}/history/snapshots/**`;
/// `graphs/{g}/restore-points/{rp}/**` except its `manifest.json`;
/// `graphs/{g}/.migration/{custody}/**` except the JSON files at the custody
/// folder's root.
///
/// Hot inside a custody folder: its root `*.json` files, the small markers and
/// indexes the engine reads on request paths without the cold seam: `claim.json`
/// and `unavailable-bodies.json` (`document_body_availability`, on every
/// document read and every SPARQL fence; the 12-01 cold-tier incident), and
/// `materialization-complete.json` and `document-history.json`
/// (`document_legacy_history::catalog`). What stays cold is the bulk: the source
/// `archive.tar.gz` and the unpacked `source/**` members, which
/// `document_legacy_history` reads through the seam.
pub(crate) fn file_class(rel: &str) -> FileClass {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() < 5 || parts[0] != "graphs" {
        return FileClass::Hot;
    }
    match parts[2] {
        "documents" if parts.len() >= 7 && parts[4] == "history" && parts[5] == "snapshots" => {
            FileClass::Cold
        }
        "restore-points" if !(parts.len() == 5 && parts[4] == "manifest.json") => FileClass::Cold,
        ".migration" if !(parts.len() == 5 && parts[4].ends_with(".json")) => FileClass::Cold,
        _ => FileClass::Hot,
    }
}

/// Whether a hydrate leaves this checkpoint entry remote: cold by the class the
/// manifest recorded **and** by today's [`file_class`]. A checkpoint written
/// before a path was reclassified hot still records it cold; the current rule
/// wins, so that file is hydrated (and the next checkpoint records it hot).
pub(crate) fn left_remote(rel: &str, recorded: FileClass) -> bool {
    recorded == FileClass::Cold && file_class(rel) == FileClass::Cold
}

/// Whether zstd is worth trying. SSTs are compressed by RocksDB and are the
/// bulk of a hydration, so they are stored as they are (the `lite` instance's
/// 1/16 vCPU is the constraint, design section 2.3); so are formats that are
/// compressed already. Anything else is compressed only when that saves at
/// least a sixteenth (`chunk::encode_object`).
pub(crate) fn compressible(rel: &str) -> bool {
    let name = file_name(rel).to_ascii_lowercase();
    const STORED_AS_IS: &[&str] = &[
        ".sst", ".blob", ".gz", ".tgz", ".zip", ".zst", ".xz", ".bz2", ".7z", ".png", ".jpg",
        ".jpeg", ".gif", ".webp", ".avif", ".heic", ".mp3", ".mp4", ".m4a", ".mov", ".webm",
        ".ogg", ".opus", ".flac", ".woff", ".woff2",
    ];
    !STORED_AS_IS.iter().any(|suffix| name.ends_with(*suffix))
}

/// When hydration fetches a file (design section 4.4 step 3): what the engine
/// needs first arrives first. Lower is earlier.
///
/// 0. profile-root files, `jobs/`, `worklog/` and each `graph.json`;
/// 1. `graphs/*/ydocs/workspace/`;
/// 2. `graphs/*/ledger/`;
/// 3. document records and `graphs/*/ydocs/documents/`;
/// 4. RocksDB stores (`*.oxigraph/`, `omphalos/`);
/// 5. `graphs/*/indexes/`;
/// 6. every other hot file;
/// 7. cold files.
pub(crate) fn hydrate_priority(rel: &str, class: FileClass) -> u8 {
    if class == FileClass::Cold {
        return 7;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let in_store = parts.first() == Some(&"omphalos")
        || parts[..parts.len().saturating_sub(1)]
            .iter()
            .any(|part| part.ends_with(".oxigraph"));
    if in_store {
        return 4;
    }
    if parts.len() == 1 || matches!(parts[0], "jobs" | "worklog") {
        return 0;
    }
    if parts[0] != "graphs" || parts.len() < 3 {
        return 6;
    }
    if parts.len() == 3 && parts[2] == "graph.json" {
        return 0;
    }
    match (parts[2], parts.get(3).copied()) {
        ("ydocs", Some("workspace")) => 1,
        ("ledger", _) => 2,
        ("documents", _) | ("ydocs", Some("documents")) => 3,
        ("indexes", _) => 5,
        _ => 6,
    }
}

/// The root directories of the RocksDB stores a set of paths holds: each
/// shortest prefix ending in a `*.oxigraph` component, and `omphalos` at the
/// profile root. The plane's directory form (`CheckpointBase::previous`)
/// holds exactly these directories, which is all the clean-store rule and the
/// hydrated-clean proof read.
pub(crate) fn store_root(rel: &str) -> Option<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() > 1 && parts[0] == "omphalos" {
        return Some("omphalos".to_string());
    }
    let last_dir = parts.len().saturating_sub(1);
    parts[..last_dir]
        .iter()
        .position(|part| part.ends_with(".oxigraph"))
        .map(|end| parts[..=end].join("/"))
}

/// A relative path as the manifest may name it: `/`-separated, no empty,
/// `.` or `..` component, no leading `/`, no backslash or NUL. Hydration
/// refuses any other spelling, so a manifest cannot write outside the profile.
pub(crate) fn safe_relative(rel: &str) -> bool {
    !rel.is_empty()
        && rel.len() <= 4096
        && !rel.contains('\\')
        && !rel.contains('\0')
        && rel
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// `path` lies strictly under the directory `dir` (both relative, `/`-spelled).
pub(crate) fn is_under(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

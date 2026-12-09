//! `gardend import-object`: an existing profile, such as a Sirin `snap-*`
//! directory restored from the restic copy, published as an object-plane
//! checkpoint (cloud-4 `design/storage.md` section 5 row 15;
//! `docs/object-plane.md`, "Importing a profile").
//!
//! Nothing here is a new format. The checkpoint is the one a cell publishes:
//! the same inventory and upload (`upload::build`, every byte hashed is the
//! byte uploaded), the same manifest v1, stored by the same `put_manifest`
//! and committed through the same pointer protocol, as sequence 1 against an
//! empty pointer with journal watermark 0 (the graph's journal starts empty).
//! Process-local files and local secrets are left out by the one
//! classification (`durable_plane::classes`), exactly as a cell's checkpoint
//! leaves them out.
//!
//! Verification, unless `--no-verify`: the committed checkpoint is hydrated
//! onto an empty directory through `ObjectPlane::hydrate`, the path every
//! object boot takes (pointer, manifest hash, graph binding, storage format,
//! every object's size and hash), and the hydrated profile is compared with
//! the source: every file (path, size, BLAKE3), the document records, and
//! each RDF store's quads (in all, per named graph, documents, distinct
//! subjects and predicates: the restore drill's five numbers and more).
//!
//! Idempotent: a pointer that already holds an import of the same content
//! (same paths, sizes, hashes and classes) answers `already-imported` and
//! changes nothing; a pointer that holds anything else is refused.
//!
//! `gardend import-object verify` hydrates a committed checkpoint from any
//! transport (the move's admin route in front of R2, for one) and compares
//! it with an import report.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::gc::{fetch_manifest, put_manifest};
use super::layout::{store_root, Layout};
use super::manifest::{
    manifest_key, same_content, EngineStamp, GraphBinding, Manifest, StoreRecord, MANIFEST_FORMAT,
};
use super::pointer::{now_ms, CommitError, CommitRequest, PointerRecord, Refusal};
use super::store::ObjectStore;
use super::upload::{self, rel_string, BuildInput, HashCache};
use super::{Endpoint, ObjectPlane, ObjectPlaneConfig};
use crate::durable_plane::classes::{classify, in_object_checkpoint, PathClass};
use crate::durable_plane::DurablePlane;

/// The schema of the JSON report `import-object` prints and writes.
pub(crate) const REPORT_SCHEMA: &str = "sophia.import-object.report.v1";
/// The schema of `import-object verify`'s answer.
pub(crate) const VERIFY_SCHEMA: &str = "sophia.import-object.verify.v1";
/// An import is the graph's first checkpoint.
pub(crate) const IMPORT_SEQ: u64 = 1;
/// Every journal batch at or below 0 is in the checkpoint: the graph's journal
/// starts empty on the new authority.
pub(crate) const IMPORT_WATERMARK: u64 = 0;
/// The class gardend projects documents as (`doc:TipTapDocument`).
const TIPTAP_DOCUMENT: &str = "http://mnemosyne.dev/doc#TipTapDocument";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// Exit codes of `gardend import-object`.
pub(crate) mod exit {
    pub(crate) const OK: i32 = 0;
    pub(crate) const FAILED: i32 = 1;
    pub(crate) const USAGE: i32 = 2;
    pub(crate) const VERIFY: i32 = 3;
    pub(crate) const EPOCH: i32 = 4;
    pub(crate) const OCCUPIED: i32 = 10;
}

// --------------------------------------------------------------------- types

/// One import. (No `Debug`: it carries bearer tokens.)
#[derive(Clone)]
pub(crate) struct ImportSpec {
    /// The profile root (a `snap-*` directory as restic restored it).
    pub(crate) profile: PathBuf,
    pub(crate) store: Endpoint,
    pub(crate) store_token: Option<String>,
    pub(crate) pointer: Endpoint,
    pub(crate) pointer_token: Option<String>,
    pub(crate) graph: GraphBinding,
    /// The epoch the commit carries (the authority must admit it).
    pub(crate) epoch: u64,
    pub(crate) holder: String,
    /// The manifest's `created_ms`; default: the newest modification time in
    /// the profile, so the same profile gives the same manifest.
    pub(crate) created_ms: Option<u64>,
    /// Scratch (staging by hard link, the verification hydrate); outside the
    /// profile.
    pub(crate) work: PathBuf,
    pub(crate) verify: bool,
    /// Keep the scratch after a successful run.
    pub(crate) keep_work: bool,
    /// Root-level names that are not part of the profile (a restic staging
    /// tree's `manifest.json` and `manifest.json.sha256`).
    pub(crate) exclude_root: Vec<String>,
    /// Allow a profile holding graphs besides `graph.graph_id`.
    pub(crate) allow_extra_graphs: bool,
    pub(crate) layout: Layout,
}

/// One `import-object verify`. (No `Debug`: it carries bearer tokens.)
#[derive(Clone)]
pub(crate) struct VerifySpec {
    pub(crate) store: Endpoint,
    pub(crate) store_token: Option<String>,
    pub(crate) pointer: Endpoint,
    pub(crate) pointer_token: Option<String>,
    pub(crate) graph: GraphBinding,
    pub(crate) work: PathBuf,
    pub(crate) keep_work: bool,
    /// The import report to compare with (its `source`).
    pub(crate) expect: Option<ProfileStats>,
    /// The pointer must name exactly this manifest.
    pub(crate) expect_manifest_b3: Option<String>,
}

#[derive(Debug)]
pub(crate) enum ImportError {
    Usage(String),
    /// The authority refused the epoch (or holder).
    Epoch(String),
    /// The pointer holds a checkpoint that is not this import.
    Occupied(String),
    Verify(String),
    Failed(String),
}

impl ImportError {
    pub(crate) fn code(&self) -> i32 {
        match self {
            Self::Usage(_) => exit::USAGE,
            Self::Epoch(_) => exit::EPOCH,
            Self::Occupied(_) => exit::OCCUPIED,
            Self::Verify(_) => exit::VERIFY,
            Self::Failed(_) => exit::FAILED,
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Usage(_) => "usage",
            Self::Epoch(_) => "epoch-refused",
            Self::Occupied(_) => "pointer-occupied",
            Self::Verify(_) => "verify-failed",
            Self::Failed(_) => "failed",
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Usage(m)
            | Self::Epoch(m)
            | Self::Occupied(m)
            | Self::Verify(m)
            | Self::Failed(m) => m,
        }
    }
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.kind(), self.message())
    }
}

fn failed<E: std::fmt::Display>(error: E) -> ImportError {
    ImportError::Failed(error.to_string())
}

/// One RDF store's numbers. Named-graph figures are what the restore drill
/// asks a running cell (`GRAPH ?g { ... }`); `quads` and
/// `default_graph_quads` add the default graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoreStats {
    pub(crate) path: String,
    pub(crate) quads: u64,
    pub(crate) default_graph_quads: u64,
    pub(crate) named_graph_quads: u64,
    pub(crate) named_graphs: u64,
    /// Distinct `?d a doc:TipTapDocument` in a named graph (the drill's
    /// `documentCount`).
    pub(crate) documents: u64,
    pub(crate) distinct_subjects: u64,
    pub(crate) distinct_predicates: u64,
    /// BLAKE3 over the sorted lines `{graph name}\t{quads}\n`: the quad count
    /// of every named graph, without naming one in the report.
    pub(crate) per_graph_b3: String,
}

/// What a profile holds, as the comparison sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProfileStats {
    /// Files an object checkpoint holds (process-local files and local
    /// secrets are not counted).
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    /// BLAKE3 over the sorted lines `{path}\0{size}\0{b3}\n`.
    pub(crate) tree_b3: String,
    /// `graphs/*/documents/*/document.json`.
    pub(crate) document_records: u64,
    /// `graphs/*/ydocs/documents/*/update-v1.bin`.
    pub(crate) ydoc_sidecars: u64,
    pub(crate) graphs: u64,
    pub(crate) stores: Vec<StoreStats>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeftOut {
    /// Root names excluded by `--exclude-root`.
    pub(crate) excluded_root: Vec<String>,
    pub(crate) process_local_files: u64,
    pub(crate) local_secret_files: u64,
    pub(crate) symlinks_or_special: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ManifestSummary {
    pub(crate) key: String,
    pub(crate) b3: String,
    pub(crate) size: u64,
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    pub(crate) packs: u64,
    /// Objects the manifest references (packs and chunks), the manifest not
    /// counted.
    pub(crate) objects: u64,
    pub(crate) stores: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UploadSummary {
    pub(crate) files_read: u64,
    pub(crate) objects_put: u64,
    pub(crate) bytes_put: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Timings {
    pub(crate) stage_ms: u64,
    pub(crate) upload_ms: u64,
    pub(crate) commit_ms: u64,
    pub(crate) verify_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Outcome {
    Imported,
    AlreadyImported,
}

/// What `import-object` prints (stdout) and writes (`--report`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportReport {
    pub(crate) schema: String,
    pub(crate) outcome: Outcome,
    pub(crate) graph: GraphBinding,
    /// The committed pointer record (snake_case, as the pointer protocol
    /// spells it, so it can be posted to an authority unchanged).
    pub(crate) pointer: PointerRecord,
    pub(crate) manifest: ManifestSummary,
    pub(crate) upload: UploadSummary,
    pub(crate) left_out: LeftOut,
    pub(crate) source: ProfileStats,
    pub(crate) hydrated: Option<ProfileStats>,
    pub(crate) verified: bool,
    pub(crate) engine: EngineStamp,
    pub(crate) timings: Timings,
}

/// What `import-object verify` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VerifyReport {
    pub(crate) schema: String,
    pub(crate) ok: bool,
    pub(crate) graph: GraphBinding,
    pub(crate) pointer: PointerRecord,
    pub(crate) hydrated: ProfileStats,
    pub(crate) mismatches: Vec<String>,
    pub(crate) hydrate_ms: u64,
}

// ------------------------------------------------------------------- the walk

#[derive(Debug, Default)]
struct Staged {
    files: u64,
    newest_mtime_ms: u64,
    left_out: LeftOut,
}

/// Hard-link every file of `profile` that an object checkpoint holds into
/// `staging` (a copy where a link cannot be made), leaving out the excluded
/// root names, process-local files and local secrets. The upload then reads
/// only the staging tree, so nothing outside the profile model is uploaded
/// and the source directory is never opened for writing.
fn stage(profile: &Path, staging: &Path, exclude: &BTreeSet<String>) -> Result<Staged, String> {
    fn walk(
        root: &Path,
        dir: &Path,
        staging: &Path,
        exclude: &BTreeSet<String>,
        out: &mut Staged,
    ) -> Result<(), String> {
        let entries =
            fs::read_dir(dir).map_err(|error| format!("read {}: {error}", dir.display()))?;
        let mut entries: Vec<fs::DirEntry> = entries
            .collect::<Result<_, _>>()
            .map_err(|error| format!("read {}: {error}", dir.display()))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let rel_path = path
                .strip_prefix(root)
                .map_err(|_| format!("{} escapes the profile", path.display()))?;
            let rel = rel_string(rel_path)?;
            if dir == root && exclude.contains(&rel) {
                out.left_out.excluded_root.push(rel);
                continue;
            }
            let kind = fs::symlink_metadata(&path)
                .map_err(|error| format!("stat {}: {error}", path.display()))?
                .file_type();
            if kind.is_dir() {
                walk(root, &path, staging, exclude, out)?;
                continue;
            }
            if !kind.is_file() {
                out.left_out.symlinks_or_special += 1;
                continue;
            }
            match classify(&rel) {
                Some(PathClass::ProcessLocal) => {
                    out.left_out.process_local_files += 1;
                    continue;
                }
                Some(PathClass::LocalSecret) => {
                    out.left_out.local_secret_files += 1;
                    continue;
                }
                _ => {}
            }
            let target = staging.join(rel_path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("create {}: {error}", parent.display()))?;
            }
            if fs::hard_link(&path, &target).is_err() {
                fs::copy(&path, &target).map_err(|error| {
                    format!(
                        "stage {} into {}: {error}",
                        path.display(),
                        target.display()
                    )
                })?;
                // A copy keeps the bytes; give it the source's time too, so the
                // manifest records the time the profile had.
                let meta = fs::metadata(&path)
                    .map_err(|error| format!("stat {}: {error}", path.display()))?;
                if let Ok(modified) = meta.modified() {
                    let file = fs::File::options()
                        .write(true)
                        .open(&target)
                        .map_err(|error| format!("open {}: {error}", target.display()))?;
                    file.set_modified(modified)
                        .map_err(|error| format!("time {}: {error}", target.display()))?;
                }
            }
            let meta = fs::metadata(&target)
                .map_err(|error| format!("stat {}: {error}", target.display()))?;
            out.files += 1;
            out.newest_mtime_ms = out.newest_mtime_ms.max(upload::mtime_ns(&meta) / 1_000_000);
        }
        Ok(())
    }
    fs::create_dir_all(staging)
        .map_err(|error| format!("create {}: {error}", staging.display()))?;
    let mut out = Staged::default();
    walk(profile, profile, staging, exclude, &mut out)?;
    Ok(out)
}

/// `(path, size, b3)` of every file an object checkpoint holds, sorted by path.
fn tree(root: &Path) -> Result<Vec<(String, u64, String)>, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, u64, String)>) -> Result<(), String> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("read {}: {error}", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|error| format!("read {}: {error}", dir.display()))?;
            let path = entry.path();
            let kind = fs::symlink_metadata(&path)
                .map_err(|error| format!("stat {}: {error}", path.display()))?
                .file_type();
            if kind.is_dir() {
                walk(root, &path, out)?;
            } else if kind.is_file() {
                let rel = rel_string(
                    path.strip_prefix(root)
                        .map_err(|_| format!("{} escapes {}", path.display(), root.display()))?,
                )?;
                if !in_object_checkpoint(&rel) {
                    continue;
                }
                let (size, b3) = hash_file(&path)?;
                out.push((rel, size, b3));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, root, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn hash_file(path: &Path) -> Result<(u64, String), String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size: u64 = 0;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((size, hasher.finalize().to_hex().to_string()))
}

fn tree_b3(entries: &[(String, u64, String)]) -> String {
    let mut hasher = blake3::Hasher::new();
    for (path, size, b3) in entries {
        hasher.update(path.as_bytes());
        hasher.update(&[0]);
        hasher.update(size.to_string().as_bytes());
        hasher.update(&[0]);
        hasher.update(b3.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

fn key128(text: &str) -> u128 {
    let hash = blake3::hash(text.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    u128::from_le_bytes(bytes)
}

/// Count the RDF store at `dir`. It is opened read-only; a store an older
/// Oxigraph wrote may lack a column family this one names, which only a
/// read-write open creates, so then a private copy under `scratch` is opened
/// read-write instead (the profile's own files are never opened for writing).
/// In memory: one 16-byte key per distinct subject, predicate and document,
/// and one counter per named graph.
pub(crate) fn store_stats(dir: &Path, rel: &str, scratch: &Path) -> Result<StoreStats, String> {
    match oxigraph::store::Store::open_read_only(dir) {
        Ok(store) => count_store(&store, rel),
        Err(read_only) => {
            let copy = scratch.join(format!("rdf-{}", key128(rel)));
            let _ = fs::remove_dir_all(&copy);
            copy_dir(dir, &copy)?;
            let store = oxigraph::store::Store::open(&copy).map_err(|error| {
                format!(
                    "open the RDF store {rel}: read-only ({read_only}), and a private copy \
                     read-write ({error})"
                )
            })?;
            let stats = count_store(&store, rel);
            drop(store);
            let _ = fs::remove_dir_all(&copy);
            stats
        }
    }
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|error| format!("create {}: {error}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|error| format!("read {}: {error}", from.display()))? {
        let entry = entry.map_err(|error| format!("read {}: {error}", from.display()))?;
        let kind = entry
            .file_type()
            .map_err(|error| format!("stat {}: {error}", entry.path().display()))?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)
                .map_err(|error| format!("copy {}: {error}", entry.path().display()))?;
        }
    }
    Ok(())
}

fn count_store(store: &oxigraph::store::Store, rel: &str) -> Result<StoreStats, String> {
    use oxigraph::model::{GraphName, Term};
    let mut per_graph: BTreeMap<String, u64> = BTreeMap::new();
    let mut quads: u64 = 0;
    let mut default_graph_quads: u64 = 0;
    let mut subjects: HashSet<u128> = HashSet::new();
    let mut predicates: HashSet<u128> = HashSet::new();
    let mut documents: HashSet<u128> = HashSet::new();
    for quad in store.iter() {
        let quad = quad.map_err(|error| format!("read the RDF store {rel}: {error}"))?;
        quads += 1;
        if quad.graph_name == GraphName::DefaultGraph {
            default_graph_quads += 1;
            continue;
        }
        *per_graph.entry(quad.graph_name.to_string()).or_default() += 1;
        let subject = quad.subject.to_string();
        let subject_key = key128(&subject);
        subjects.insert(subject_key);
        predicates.insert(key128(quad.predicate.as_str()));
        if quad.predicate.as_str() == RDF_TYPE {
            if let Term::NamedNode(class) = &quad.object {
                if class.as_str() == TIPTAP_DOCUMENT {
                    documents.insert(subject_key);
                }
            }
        }
    }
    let mut hasher = blake3::Hasher::new();
    for (graph, count) in &per_graph {
        hasher.update(graph.as_bytes());
        hasher.update(b"\t");
        hasher.update(count.to_string().as_bytes());
        hasher.update(b"\n");
    }
    Ok(StoreStats {
        path: rel.to_string(),
        quads,
        default_graph_quads,
        named_graph_quads: quads - default_graph_quads,
        named_graphs: per_graph.len() as u64,
        documents: documents.len() as u64,
        distinct_subjects: subjects.len() as u64,
        distinct_predicates: predicates.len() as u64,
        per_graph_b3: hasher.finalize().to_hex().to_string(),
    })
}

/// The comparison's view of the profile at `root`; `entries` is its tree when
/// the caller already has it; `scratch` takes private store copies when one
/// must be opened read-write.
fn profile_stats(
    root: &Path,
    entries: Option<Vec<(String, u64, String)>>,
    scratch: &Path,
) -> Result<ProfileStats, String> {
    let entries = match entries {
        Some(entries) => entries,
        None => tree(root)?,
    };
    let mut document_records = 0u64;
    let mut ydoc_sidecars = 0u64;
    let mut graphs: BTreeSet<&str> = BTreeSet::new();
    let mut stores: BTreeSet<String> = BTreeSet::new();
    for (path, _, _) in &entries {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() >= 3 && parts[0] == "graphs" {
            graphs.insert(parts[1]);
        }
        if parts.len() == 5
            && parts[0] == "graphs"
            && parts[2] == "documents"
            && parts[4] == "document.json"
        {
            document_records += 1;
        }
        if parts.len() == 6
            && parts[0] == "graphs"
            && parts[2] == "ydocs"
            && parts[3] == "documents"
            && parts[5] == "update-v1.bin"
        {
            ydoc_sidecars += 1;
        }
        if let Some(store) = store_root(path) {
            if store.ends_with(".oxigraph") {
                stores.insert(store);
            }
        }
    }
    let mut store_stats_list = Vec::new();
    for rel in &stores {
        let mut dir = root.to_path_buf();
        for part in rel.split('/') {
            dir.push(part);
        }
        store_stats_list.push(store_stats(&dir, rel, scratch)?);
    }
    Ok(ProfileStats {
        files: entries.len() as u64,
        bytes: entries.iter().map(|(_, size, _)| size).sum(),
        tree_b3: tree_b3(&entries),
        document_records,
        ydoc_sidecars,
        graphs: graphs.len() as u64,
        stores: store_stats_list,
    })
}

/// Differences between two profiles, in counts and digests only (never a path
/// or a graph name: the report may travel further than the profile).
pub(crate) fn compare(expected: &ProfileStats, actual: &ProfileStats) -> Vec<String> {
    let mut out = Vec::new();
    let mut field = |name: &str, a: u64, b: u64| {
        if a != b {
            out.push(format!("{name}: expected {a}, found {b}"));
        }
    };
    field("files", expected.files, actual.files);
    field("bytes", expected.bytes, actual.bytes);
    field(
        "documentRecords",
        expected.document_records,
        actual.document_records,
    );
    field("ydocSidecars", expected.ydoc_sidecars, actual.ydoc_sidecars);
    field("graphs", expected.graphs, actual.graphs);
    if expected.tree_b3 != actual.tree_b3 {
        out.push(format!(
            "treeB3: expected {}, found {}",
            expected.tree_b3, actual.tree_b3
        ));
    }
    let actual_stores: BTreeMap<&str, &StoreStats> = actual
        .stores
        .iter()
        .map(|store| (store.path.as_str(), store))
        .collect();
    if expected.stores.len() != actual.stores.len() {
        out.push(format!(
            "stores: expected {}, found {}",
            expected.stores.len(),
            actual.stores.len()
        ));
    }
    for (index, store) in expected.stores.iter().enumerate() {
        let Some(other) = actual_stores.get(store.path.as_str()) else {
            out.push(format!("store #{index}: missing"));
            continue;
        };
        if *other != store {
            out.push(format!(
                "store #{index}: quads {}/{}, named graphs {}/{}, documents {}/{}, subjects {}/{}, \
                 predicates {}/{}, per-graph digest {}",
                store.quads,
                other.quads,
                store.named_graphs,
                other.named_graphs,
                store.documents,
                other.documents,
                store.distinct_subjects,
                other.distinct_subjects,
                store.distinct_predicates,
                other.distinct_predicates,
                if store.per_graph_b3 == other.per_graph_b3 {
                    "equal"
                } else {
                    "differs"
                }
            ));
        }
    }
    out
}

// ---------------------------------------------------------------- transports

fn open_store(endpoint: &Endpoint, token: Option<String>) -> Result<Box<dyn ObjectStore>, String> {
    Ok(match endpoint {
        Endpoint::Local(path) => Box::new(super::store::DirObjectStore::new(path.clone())),
        Endpoint::Http(url) => Box::new(super::store::HttpObjectStore::new(url, token)?),
    })
}

fn open_pointer(
    endpoint: &Endpoint,
    token: Option<String>,
) -> Result<Box<dyn super::pointer::CheckpointPointer>, String> {
    Ok(match endpoint {
        Endpoint::Local(path) => Box::new(super::pointer::FilePointer::new(path.clone())),
        Endpoint::Http(url) => Box::new(super::pointer::HttpPointer::new(url, token)?),
    })
}

/// The import record among what the pointer holds: the current one, or the
/// retained history (a graph that woke and checkpointed since).
fn find_import(
    pointer: &dyn super::pointer::CheckpointPointer,
    current: &PointerRecord,
) -> Option<PointerRecord> {
    if current.seq == IMPORT_SEQ {
        return Some(current.clone());
    }
    pointer
        .recent(1000)
        .ok()?
        .into_iter()
        .find(|record| record.seq == IMPORT_SEQ)
}

/// Is `record` an import of exactly `manifest`'s content into this graph?
fn same_import(store: &dyn ObjectStore, record: &PointerRecord, manifest: &Manifest) -> bool {
    match fetch_manifest(store, record, &manifest.graph) {
        Ok(theirs) => theirs.parent.is_none() && same_content(&theirs.files, &manifest.files),
        Err(_) => false,
    }
}

fn summary_of(record: &PointerRecord, manifest: &Manifest) -> ManifestSummary {
    ManifestSummary {
        key: record.manifest_key.clone(),
        b3: record.manifest_b3.clone(),
        size: record.manifest_size,
        files: manifest.files.len() as u64,
        bytes: manifest.files.iter().map(|entry| entry.size).sum(),
        packs: manifest.packs.len() as u64,
        objects: manifest.referenced_keys().len() as u64,
        stores: manifest.stores.len() as u64,
    }
}

/// Hydrate the checkpoint the pointer names onto `profile` (empty), as a cell
/// does at boot. Returns the pointer record it hydrated.
fn hydrate_checkpoint(
    store: &Endpoint,
    store_token: Option<String>,
    pointer: &Endpoint,
    pointer_token: Option<String>,
    graph: &GraphBinding,
    profile: &Path,
    state_dir: &Path,
) -> Result<PointerRecord, String> {
    fs::create_dir_all(profile)
        .map_err(|error| format!("create {}: {error}", profile.display()))?;
    let config = ObjectPlaneConfig {
        store: store.clone(),
        store_token,
        pointer: pointer.clone(),
        pointer_token,
        graph: graph.clone(),
        // Hydrate commits nothing: the epoch and holder are never sent.
        epoch: 1,
        holder: "import-verify".into(),
        state_dir: Some(state_dir.to_path_buf()),
        layout: Layout::default(),
        // Verification compares the hydrated profile file for file: every
        // cold file too.
        cold_hydrate: super::ColdHydrate::Whole,
    };
    let plane = ObjectPlane::from_config(config)?;
    let outcome = DurablePlane::hydrate(&plane, profile)?;
    if !outcome.restored() {
        return Err(
            "hydrating gave no restored profile: the pointer holds no checkpoint, or the target \
             was not empty"
                .into(),
        );
    }
    plane
        .committed_pointer()
        .ok_or_else(|| "the hydrate named no checkpoint".to_string())
}

// -------------------------------------------------------------------- import

fn check_spec(spec: &ImportSpec) -> Result<(), ImportError> {
    let usage = |message: String| Err(ImportError::Usage(message));
    if !spec.profile.is_dir() {
        return usage(format!(
            "--profile {} is not a directory",
            spec.profile.display()
        ));
    }
    if !spec.profile.is_absolute() || !spec.work.is_absolute() {
        return usage("--profile and --work must be absolute paths".into());
    }
    if spec.work.starts_with(&spec.profile) || spec.profile.starts_with(&spec.work) {
        return usage("--work must lie outside the profile (and the profile outside it)".into());
    }
    if let Endpoint::Local(objects) = &spec.store {
        if objects.starts_with(&spec.profile) {
            return usage("--objects must lie outside the profile".into());
        }
    }
    if spec.graph.graph_id.is_empty() {
        return usage("--graph-id is required".into());
    }
    if spec.epoch == 0 {
        return usage("--epoch must be a positive whole number".into());
    }
    for name in &spec.exclude_root {
        if name.is_empty() || name.contains('/') || name == "graphs" {
            return usage(format!("--exclude-root {name:?} is not a root file name"));
        }
    }
    let graphs = spec.profile.join("graphs");
    let mut ids: Vec<String> = fs::read_dir(&graphs)
        .map_err(|error| ImportError::Usage(format!("the profile has no graphs/ ({error})")))?
        .flatten()
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect();
    ids.sort();
    if !ids.iter().any(|id| id == &spec.graph.graph_id) {
        return usage(format!(
            "the profile holds no graphs/{} ({} graph folder(s) found)",
            spec.graph.graph_id,
            ids.len()
        ));
    }
    if !graphs
        .join(&spec.graph.graph_id)
        .join("graph.json")
        .is_file()
    {
        return usage(format!(
            "graphs/{}/graph.json is missing: not a graph folder",
            spec.graph.graph_id
        ));
    }
    if ids.len() > 1 && !spec.allow_extra_graphs {
        return usage(format!(
            "the profile holds {} graph folders; a cell's profile holds one (pass \
             --allow-extra-graphs to import them all)",
            ids.len()
        ));
    }
    Ok(())
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Import `spec.profile` as checkpoint 1 of `spec.graph`.
pub(crate) fn import_profile(spec: &ImportSpec) -> Result<ImportReport, ImportError> {
    check_spec(spec)?;
    let run = spec
        .work
        .join(format!("import-{}-{}", std::process::id(), now_ms()));
    let staging = run.join("staging");
    let exclude: BTreeSet<String> = spec.exclude_root.iter().cloned().collect();
    let mut timings = Timings::default();

    let started = Instant::now();
    let staged = stage(&spec.profile, &staging, &exclude).map_err(failed)?;
    let source_tree = tree(&staging).map_err(failed)?;
    timings.stage_ms = elapsed_ms(started);

    let store = open_store(&spec.store, spec.store_token.clone()).map_err(ImportError::Usage)?;
    let pointer =
        open_pointer(&spec.pointer, spec.pointer_token.clone()).map_err(ImportError::Usage)?;

    let started = Instant::now();
    let cache = Mutex::new(HashCache::default());
    let built = upload::build(BuildInput {
        store: &*store,
        layout: spec.layout,
        staging: &staging,
        carried: Vec::new(),
        index: None,
        cache: &cache,
    })
    .map_err(failed)?;
    timings.upload_ms = elapsed_ms(started);
    // What was uploaded is what was walked, file for file.
    let uploaded: Vec<(String, u64, String)> = built
        .files
        .iter()
        .map(|entry| (entry.path.clone(), entry.size, entry.b3.clone()))
        .collect();
    if uploaded != source_tree {
        return Err(ImportError::Verify(format!(
            "the upload holds {} files and the staged profile {}: they differ (tree {} vs {})",
            uploaded.len(),
            source_tree.len(),
            tree_b3(&uploaded),
            tree_b3(&source_tree)
        )));
    }

    let stores: BTreeSet<String> = built
        .files
        .iter()
        .filter_map(|entry| store_root(&entry.path))
        .collect();
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        graph: spec.graph.clone(),
        seq: IMPORT_SEQ,
        epoch: spec.epoch,
        parent: None,
        created_ms: spec.created_ms.unwrap_or(staged.newest_mtime_ms.max(1)),
        engine: EngineStamp::current(),
        journal_watermark: Some(IMPORT_WATERMARK),
        stores: stores
            .into_iter()
            .map(|path| StoreRecord {
                path,
                // A write epoch is a process's counter; an imported store was
                // written by no process this plane knows.
                covered_write_epoch: 0,
                rocks_sequence: None,
            })
            .collect(),
        packs: built.packs.clone(),
        files: built.files.clone(),
    };
    manifest.validate().map_err(failed)?;

    let started = Instant::now();
    let (outcome, record) = commit_import(&*store, &*pointer, &manifest, spec)?;
    timings.commit_ms = elapsed_ms(started);

    let (source, hydrated, verified, verify_ms) = if spec.verify {
        let started = Instant::now();
        let target = run.join("verify").join("profile");
        let state = run.join("verify").join("state");
        let hydrated_record = hydrate_checkpoint(
            &spec.store,
            spec.store_token.clone(),
            &spec.pointer,
            spec.pointer_token.clone(),
            &spec.graph,
            &target,
            &state,
        )
        .map_err(|error| ImportError::Verify(format!("hydrate: {error}")))?;
        if hydrated_record.seq == IMPORT_SEQ && hydrated_record.manifest_b3 != record.manifest_b3 {
            return Err(ImportError::Verify(format!(
                "the pointer hydrated manifest {}, not the import's {}",
                hydrated_record.manifest_b3, record.manifest_b3
            )));
        }
        let source = profile_stats(&staging, Some(source_tree), &run).map_err(failed)?;
        let after = profile_stats(&target, None, &run).map_err(failed)?;
        // A graph that woke and checkpointed since its import hydrates newer
        // content; only the import itself can be compared file for file.
        let verified = hydrated_record.seq == IMPORT_SEQ;
        if verified {
            let mismatches = compare(&source, &after);
            if !mismatches.is_empty() {
                return Err(ImportError::Verify(mismatches.join("; ")));
            }
        }
        (source, Some(after), verified, elapsed_ms(started))
    } else {
        let source = profile_stats(&staging, Some(source_tree), &run).map_err(failed)?;
        (source, None, false, 0)
    };
    timings.verify_ms = verify_ms;
    Ok(finish(
        spec, &run, outcome, record, &manifest, &built, staged, source, hydrated, verified, timings,
    ))
}

#[allow(clippy::too_many_arguments)]
fn finish(
    spec: &ImportSpec,
    run: &Path,
    outcome: Outcome,
    record: PointerRecord,
    manifest: &Manifest,
    built: &upload::Built,
    staged: Staged,
    source: ProfileStats,
    hydrated: Option<ProfileStats>,
    verified: bool,
    timings: Timings,
) -> ImportReport {
    if !spec.keep_work {
        // Only this run's own scratch: hard links into the source (removing a
        // link never touches the file it names) and the verification copy.
        let _ = fs::remove_dir_all(run);
    }
    ImportReport {
        schema: REPORT_SCHEMA.into(),
        outcome,
        graph: spec.graph.clone(),
        manifest: summary_of(&record, manifest),
        pointer: record,
        upload: UploadSummary {
            files_read: built.report.files_read as u64,
            objects_put: built.report.objects_put as u64,
            bytes_put: built.report.bytes_put,
        },
        left_out: staged.left_out,
        source,
        hydrated,
        verified,
        engine: manifest.engine.clone(),
        timings,
    }
}

/// Store the manifest and commit it as the graph's first checkpoint; or find
/// it already there.
fn commit_import(
    store: &dyn ObjectStore,
    pointer: &dyn super::pointer::CheckpointPointer,
    manifest: &Manifest,
    spec: &ImportSpec,
) -> Result<(Outcome, PointerRecord), ImportError> {
    let occupied = |current: &PointerRecord| {
        ImportError::Occupied(format!(
            "the pointer holds checkpoint {} of epoch {} ({}), which is not an import of this \
             profile: refusing to replace a graph's state",
            current.seq, current.epoch, current.manifest_key
        ))
    };
    if let Some(current) = pointer.read().map_err(failed)? {
        return match find_import(pointer, &current) {
            Some(record) if same_import(store, &record, manifest) => {
                Ok((Outcome::AlreadyImported, record))
            }
            _ => Err(occupied(&current)),
        };
    }
    let encoded = manifest.encode().map_err(failed)?;
    let key = manifest_key(manifest.seq, manifest.epoch);
    put_manifest(store, &key, &encoded).map_err(failed)?;
    let request = CommitRequest {
        epoch: manifest.epoch,
        holder: spec.holder.clone(),
        parent_seq: 0,
        seq: manifest.seq,
        manifest_key: key,
        manifest_b3: encoded.b3.clone(),
        manifest_size: encoded.bytes.len() as u64,
        journal_watermark: manifest.journal_watermark,
    };
    match pointer.commit(&request) {
        Ok(record) => Ok((Outcome::Imported, record)),
        Err(CommitError::Refused {
            reason: Refusal::Epoch,
            current,
        }) => Err(ImportError::Epoch(format!(
            "the authority refused epoch {} (holder {:?}); the pointer holds {:?}: a newer \
             activation exists, so the graph is not the empty one an import may fill",
            request.epoch,
            request.holder,
            current.map(|record| record.seq)
        ))),
        Err(CommitError::Refused {
            reason: Refusal::Stale,
            current,
        }) => match current {
            // Someone committed between the read and the commit: is it ours?
            Some(current) => match find_import(pointer, &current) {
                Some(record) if same_import(store, &record, manifest) => {
                    Ok((Outcome::AlreadyImported, record))
                }
                _ => Err(occupied(&current)),
            },
            None => Err(ImportError::Occupied(
                "the authority refused the import as stale but holds no checkpoint: its journal \
                 already holds batches (the graph was woken before the import)"
                    .into(),
            )),
        },
        Err(CommitError::Unavailable(message)) => Err(ImportError::Failed(message)),
    }
}

/// Hydrate the checkpoint `spec.pointer` names and compare it with
/// `spec.expect`.
pub(crate) fn verify_checkpoint(spec: &VerifySpec) -> Result<VerifyReport, ImportError> {
    if !spec.work.is_absolute() {
        return Err(ImportError::Usage("--work must be an absolute path".into()));
    }
    let run = spec
        .work
        .join(format!("verify-{}-{}", std::process::id(), now_ms()));
    let started = Instant::now();
    let record = hydrate_checkpoint(
        &spec.store,
        spec.store_token.clone(),
        &spec.pointer,
        spec.pointer_token.clone(),
        &spec.graph,
        &run.join("profile"),
        &run.join("state"),
    )
    .map_err(|error| ImportError::Verify(format!("hydrate: {error}")))?;
    let hydrate_ms = elapsed_ms(started);
    let hydrated = profile_stats(&run.join("profile"), None, &run).map_err(failed)?;
    let mut mismatches = Vec::new();
    if let Some(expected) = &spec.expect_manifest_b3 {
        if &record.manifest_b3 != expected {
            mismatches.push(format!(
                "the pointer names manifest {}, not the expected {expected}",
                record.manifest_b3
            ));
        }
    }
    if let Some(expected) = &spec.expect {
        mismatches.extend(compare(expected, &hydrated));
    }
    if !spec.keep_work {
        let _ = fs::remove_dir_all(&run);
    }
    Ok(VerifyReport {
        schema: VERIFY_SCHEMA.into(),
        ok: mismatches.is_empty(),
        graph: spec.graph.clone(),
        pointer: record,
        hydrated,
        mismatches,
        hydrate_ms,
    })
}

// ----------------------------------------------------------------------- CLI

pub(crate) const USAGE: &str = "\
gardend import-object: a profile as an object-plane checkpoint (cloud-4 move)

  gardend import-object --profile DIR --objects DIR|URL --pointer FILE|URL
      --graph-id ID [--owner PRINCIPAL] [--generation N] [--epoch N] [--holder NAME]
      --work DIR [--report FILE] [--exclude-root NAME]... [--created-ms MS]
      [--allow-extra-graphs] [--no-verify] [--keep-work]

  gardend import-object verify --objects DIR|URL --pointer FILE|URL
      --graph-id ID [--owner PRINCIPAL] [--generation N] --work DIR
      [--expect REPORT.json] [--report FILE] [--keep-work]

The profile is read, never written: its files are staged by hard link under --work.
The checkpoint is sequence 1, journal watermark 0, committed by compare-and-set
against an empty pointer; a pointer that already holds this import answers
already-imported; one that holds anything else is refused. Unless --no-verify,
the committed checkpoint is hydrated as a cell's boot would and compared with the
source: every file, the document records, and each RDF store's quads.

Bearer tokens come from the environment only: GARDEN_OBJECT_TOKEN, and
GARDEN_CHECKPOINT_TOKEN (default: GARDEN_OBJECT_TOKEN).

Exit: 0 imported, already imported or verified; 2 usage; 3 verification failed;
4 the authority refused the epoch; 10 the pointer holds another checkpoint;
1 anything else. The report (JSON) goes to stdout and to --report.";

#[derive(Debug, Default)]
struct Args {
    values: BTreeMap<String, Vec<String>>,
    flags: BTreeSet<String>,
}

impl Args {
    fn parse(args: &[String]) -> Result<Self, String> {
        const FLAGS: [&str; 4] = ["allow-extra-graphs", "no-verify", "keep-work", "help"];
        const VALUES: [&str; 14] = [
            "profile",
            "objects",
            "pointer",
            "graph-id",
            "owner",
            "generation",
            "epoch",
            "holder",
            "work",
            "report",
            "exclude-root",
            "created-ms",
            "expect",
            "expect-manifest-b3",
        ];
        let mut out = Self::default();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            if arg == "-h" || arg == "--help" {
                out.flags.insert("help".into());
                continue;
            }
            let name = arg
                .strip_prefix("--")
                .ok_or_else(|| format!("unexpected argument {arg:?}"))?;
            let (name, inline) = match name.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (name, None),
            };
            if FLAGS.contains(&name) {
                out.flags.insert(name.into());
            } else if VALUES.contains(&name) {
                let value = match inline {
                    Some(value) => value,
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("--{name} needs a value"))?,
                };
                out.values.entry(name.into()).or_default().push(value);
            } else {
                return Err(format!("unknown option --{name}"));
            }
        }
        Ok(out)
    }

    fn one(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .and_then(|values| values.last())
            .map(String::as_str)
    }

    fn required(&self, name: &str) -> Result<&str, String> {
        self.one(name)
            .ok_or_else(|| format!("--{name} is required"))
    }

    fn number(&self, name: &str, default: u64) -> Result<u64, String> {
        match self.one(name) {
            Some(value) => value
                .parse::<u64>()
                .map_err(|_| format!("--{name} {value:?} is not a whole number")),
            None => Ok(default),
        }
    }

    fn path(&self, name: &str) -> Result<PathBuf, String> {
        let path = PathBuf::from(self.required(name)?);
        if !path.is_absolute() {
            return Err(format!("--{name} must be an absolute path"));
        }
        Ok(path)
    }

    fn graph(&self) -> Result<GraphBinding, String> {
        Ok(GraphBinding {
            owner: self.one("owner").unwrap_or_default().to_string(),
            graph_id: self.required("graph-id")?.to_string(),
            generation: self.number("generation", 0)?,
        })
    }
}

fn env_token(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn tokens() -> (Option<String>, Option<String>) {
    let store = env_token(super::OBJECT_TOKEN_ENV);
    let pointer = env_token(super::POINTER_TOKEN_ENV).or_else(|| store.clone());
    (store, pointer)
}

fn write_report(path: Option<&str>, value: &impl Serialize) -> Result<String, String> {
    let text =
        serde_json::to_string_pretty(value).map_err(|error| format!("encode report: {error}"))?;
    if let Some(path) = path {
        let path = PathBuf::from(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create {}: {error}", parent.display()))?;
        }
        let temp = path.with_extension(format!("tmp-{}", std::process::id()));
        let mut file = fs::File::create(&temp)
            .map_err(|error| format!("create {}: {error}", temp.display()))?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("write {}: {error}", temp.display()))?;
        fs::rename(&temp, &path).map_err(|error| format!("rename {}: {error}", path.display()))?;
    }
    Ok(text)
}

fn spec_of(args: &Args) -> Result<ImportSpec, String> {
    let (store_token, pointer_token) = tokens();
    Ok(ImportSpec {
        profile: args.path("profile")?,
        store: Endpoint::parse("--objects", args.required("objects")?)?,
        store_token,
        pointer: Endpoint::parse("--pointer", args.required("pointer")?)?,
        pointer_token,
        graph: args.graph()?,
        epoch: args.number("epoch", 1)?,
        holder: args.one("holder").unwrap_or("import-object").to_string(),
        created_ms: match args.one("created-ms") {
            Some(_) => Some(args.number("created-ms", 0)?),
            None => None,
        },
        work: args.path("work")?,
        verify: !args.flags.contains("no-verify"),
        keep_work: args.flags.contains("keep-work"),
        exclude_root: args.values.get("exclude-root").cloned().unwrap_or_default(),
        allow_extra_graphs: args.flags.contains("allow-extra-graphs"),
        layout: Layout::default(),
    })
}

fn verify_spec_of(args: &Args) -> Result<VerifySpec, String> {
    let (store_token, pointer_token) = tokens();
    let (expect, expect_manifest_b3) = match args.one("expect") {
        Some(path) => {
            let bytes = fs::read(path).map_err(|error| format!("read --expect {path}: {error}"))?;
            let report: ImportReport = serde_json::from_slice(&bytes)
                .map_err(|error| format!("--expect {path} is not an import report: {error}"))?;
            (Some(report.source), Some(report.pointer.manifest_b3))
        }
        None => (None, None),
    };
    Ok(VerifySpec {
        store: Endpoint::parse("--objects", args.required("objects")?)?,
        store_token,
        pointer: Endpoint::parse("--pointer", args.required("pointer")?)?,
        pointer_token,
        graph: args.graph()?,
        work: args.path("work")?,
        keep_work: args.flags.contains("keep-work"),
        expect,
        expect_manifest_b3: args
            .one("expect-manifest-b3")
            .map(str::to_string)
            .or(expect_manifest_b3),
    })
}

/// `gardend import-object ...` (the arguments after the verb). Returns the
/// process exit code.
pub fn run(args: &[String]) -> i32 {
    let verify = args.first().map(String::as_str) == Some("verify");
    let rest = if verify { &args[1..] } else { args };
    let parsed = match Args::parse(rest) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("gardend import-object: {message}\n\n{USAGE}");
            return exit::USAGE;
        }
    };
    if parsed.flags.contains("help") {
        println!("{USAGE}");
        return exit::OK;
    }
    if verify {
        let spec = match verify_spec_of(&parsed) {
            Ok(spec) => spec,
            Err(message) => {
                eprintln!("gardend import-object verify: {message}\n\n{USAGE}");
                return exit::USAGE;
            }
        };
        return match verify_checkpoint(&spec) {
            Ok(report) => {
                match write_report(parsed.one("report"), &report) {
                    Ok(text) => println!("{text}"),
                    Err(error) => {
                        eprintln!("gardend import-object verify: {error}");
                        return exit::FAILED;
                    }
                }
                if report.ok {
                    eprintln!(
                        "gardend import-object verify: checkpoint {} hydrated and equal ({} files)",
                        report.pointer.seq, report.hydrated.files
                    );
                    exit::OK
                } else {
                    eprintln!(
                        "gardend import-object verify: {} mismatch(es): {}",
                        report.mismatches.len(),
                        report.mismatches.join("; ")
                    );
                    exit::VERIFY
                }
            }
            Err(error) => {
                eprintln!("gardend import-object verify: {error}");
                error.code()
            }
        };
    }
    let spec = match spec_of(&parsed) {
        Ok(spec) => spec,
        Err(message) => {
            eprintln!("gardend import-object: {message}\n\n{USAGE}");
            return exit::USAGE;
        }
    };
    match import_profile(&spec) {
        Ok(report) => {
            match write_report(parsed.one("report"), &report) {
                Ok(text) => println!("{text}"),
                Err(error) => {
                    eprintln!("gardend import-object: {error}");
                    return exit::FAILED;
                }
            }
            eprintln!(
                "gardend import-object: {} checkpoint {} ({} files, {} bytes, {} objects; {} \
                 uploaded){}",
                match report.outcome {
                    Outcome::Imported => "imported as",
                    Outcome::AlreadyImported => "already imported as",
                },
                report.pointer.seq,
                report.manifest.files,
                report.manifest.bytes,
                report.manifest.objects,
                report.upload.objects_put,
                if report.verified {
                    "; hydrated and verified"
                } else {
                    ""
                }
            );
            exit::OK
        }
        Err(error) => {
            eprintln!("gardend import-object: {error}");
            error.code()
        }
    }
}

#[cfg(test)]
#[path = "import_tests.rs"]
mod tests;

//! Graph archive export: gardend writes the `.tar.gz` its own importer reads.
//!
//! The importer (`crdt_engine::import_archive_ops`: the operation
//! `graph.importArchive`, the route `POST /graphs/import`) is the
//! specification of the format. This module writes what that reader reads and
//! nothing it would refuse:
//!
//! | Member | What it holds |
//! |---|---|
//! | `manifest.json` | version 1, format `mnemosyne-graph-export`, the source identity, the counts, `files`, what is carried and what was left out |
//! | `graph.nq` | the graph's statements as N-Quads: the default graph and every named graph the importer may write (`:user:rdf` and any other unreserved graph), in the importer's source identity |
//! | `crdt/workspace.yjs` | the workspace Y.Doc, a v1 full-state update |
//! | `crdt/documents/{id}.yjs` | one per live document, a v1 full-state update |
//!
//! # What is carried that is easy to miss
//!
//! - **Memories.** A graph's memories are part of the graph. `remember`
//!   keeps each live memory of the graph's memory queue as statements too
//!   (a `mnemo:Memory` row in the default graph, one statement for each
//!   field of the queue's record), and those rows travel in `graph.nq`. The
//!   import makes the new graph's memory queue from them and gives the rows
//!   the new graph's id (`import_archive_ops::archive_statements_for_graph`),
//!   so `recall`, `care` and `remember` work on the copy as on the source:
//!   the same memories under the same numbers, and a new one numbered after
//!   them. The manifest's `carried.memories` counts them.
//! - **The workspace, whole.** `crdt/workspace.yjs` holds the titles and
//!   places of the documents in the Trash, whose contents are left out.
//! - **Comments.** Each is in its document's Y.Doc.
//!
//! # What is left out
//!
//! The manifest's `left_out` names all of it, counted where counting is
//! cheap: attached files and images (`includes_artifacts` is `false`), the
//! contents of the documents in the Trash, restore points, document history,
//! archived memories (`archive_memories` moves them out of the queue's live
//! records into its `archives` list, a file, and a document that lists
//! them: they are not rows, and stay behind), every document whose content
//! is in its record and in no Y.Doc (an archive carries a document as its
//! Y.Doc and would hold such a one empty; the documents that list archived
//! memories are written so, by reading its writer so are the Song's
//! (`geist_projection_document`), and so is any document saved as a file
//! with no Y.Doc, renamed since or not; the archive documents are in no
//! workspace, so the Trash does not take them: they are left out and named
//! and do not stop the export; the response says how many, and Import graph
//! warns of them by name),
//! every reserved graph of the store by name (the graph's own
//! main graph, `:projection:*`, `:ledger:*`: the importer refuses statements
//! in them), and every other entry of the graph's folder, by name.
//!
//! Of the reserved graphs: the import rebuilds the workspace and document
//! projections from the Y.Docs. The memory projection (`projection:memory`)
//! is rebuilt on the copy by `backfill_memory_projection`, from the queue
//! the import made, as claims that carry the backfill tag: what a memory's
//! record held beyond its text (its sources, kind, tags, what it
//! superseded) was in the projection only and does not travel. The
//! memories of a witness (filed under an observer) are in no queue and no
//! row, only in that witness's projection graph
//! (`projection:memory:agent`): they do not travel. Salience, song, agent
//! sessions and agent worlds are not carried, and nothing in the import
//! rebuilds them.
//!
//! # What stops an export
//!
//! An archive Import graph would refuse is not made, and neither is one that
//! would import with an author's content missing: a graph past the
//! importer's bounds, a live document whose id is longer than the member
//! name the importer reads, and a named graph the importer would refuse in
//! any new graph each stop the export with a message that names the cause.
//!
//! # Consistency
//!
//! The export holds the graph's lifecycle-exclusive lease and applies the
//! same flush `duplicate_graph` does, then reads the files and the store
//! under that lease. What waits for the lease: document and workspace
//! operations, client frames, SPARQL updates, and statement loads
//! (`rdf_load`, `POST /api/rdf/load`, the RDF file import). What does not:
//! code that writes the store directly and takes no lifecycle lease. Two
//! such writers are known by reading them: memory materialization
//! (`geist_memory_rdf`, reached from `remember`, `care` and the memory
//! archive) and `workflow_book_apply`'s update and load. The store's
//! writers have not been audited, so there may be more. The lease is
//! therefore not what makes the statements consistent: every statement of
//! an archive is read from ONE snapshot of the store (`Store::iter`), so a
//! commit made during the read is in the archive whole or not at all,
//! whoever made it. That is said of a commit, and a writer is whole only if
//! it writes in one: memory materialization does (it clears the graph's
//! memory rows and writes the queue's in a single update), so an archive
//! holds the memory rows of one moment of the queue. The memory queue file
//! itself is read apart from the store, for `left_out` only.
//! The Y.Docs are read under the lease, after the flush, and every writer
//! of those waits for it.
//!
//! One archive export of a graph runs at a time: a second request while one
//! is being built is refused (`Busy`), so exclusive leases cannot be queued.
//!
//! # Memory
//!
//! One pass. The statements are spooled to an unnamed temporary file (a tar
//! member's size comes before its bytes), each Y.Doc is read and written one
//! at a time, and the archive itself is an unnamed temporary file the caller
//! streams. The peak is the largest single Y.Doc plus the compressor's
//! window. The store is walked once, whole: the reserved graphs are read to
//! be counted and are not written.

use crate::app_runtime::{AppHandle, Manager};
use crate::crdt_engine::import_archive_ops::{
    archive_graph_name_is_refused, GraphArchiveManifest, MAX_ARCHIVE_FILES, MAX_EXTRACTED_SIZE,
};
use crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator;
use crate::document_types::DocumentRecord;
use crate::graph_record_store::GraphRecord;
use flate2::{write::GzEncoder, Compression};
use oxigraph::io::{RdfFormat, RdfSerializer};
use oxigraph::model::{GraphName, NamedNode, NamedOrBlankNode, Quad, Term, Triple};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use yrs::updates::decoder::Decode;
use yrs::Update;

/// The user every gardend graph belongs to in archive identity. Storage keys
/// say `users/default/`, and the importer maps any source user to it.
pub const ARCHIVE_SOURCE_USER_ID: &str = "default";
pub const ARCHIVE_FORMAT: &str = "mnemosyne-graph-export";
pub const ARCHIVE_VERSION: u32 = 1;
pub const ARCHIVE_MEDIA_TYPE: &str = "application/gzip";
const MANIFEST_MEMBER: &str = "manifest.json";
const RDF_MEMBER: &str = "graph.nq";
const WORKSPACE_MEMBER: &str = "crdt/workspace.yjs";
const DOCUMENTS_DIR: &str = "crdt/documents/";
/// Members beside the documents: the manifest, the statements, the workspace.
const FIXED_MEMBERS: usize = 3;
/// The longest member name the importer's tar reader takes after a prefix:
/// the ustar `name` field. `crdt/documents` goes in the `prefix` field, so a
/// document's `{id}.yjs` must fit here.
const USTAR_NAME_MAX: usize = 100;
/// The longest document id an archive can carry.
pub const MAX_DOCUMENT_ID_LEN: usize = USTAR_NAME_MAX - ".yjs".len();

/// What the reader of an archive accepts. [`ArchiveLimits::importer`] is the
/// importer's own bounds, by the importer's own constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// Tar members, every header counted.
    pub max_files: usize,
    /// The members' bytes together.
    pub max_extracted_bytes: u64,
    /// The compressed archive.
    pub max_archive_bytes: u64,
}

impl ArchiveLimits {
    pub const fn importer() -> Self {
        Self {
            max_files: MAX_ARCHIVE_FILES,
            max_extracted_bytes: MAX_EXTRACTED_SIZE as u64,
            max_archive_bytes: MAX_EXTRACTED_SIZE as u64,
        }
    }
}

#[derive(Debug)]
pub enum GraphArchiveExportError {
    /// No such graph.
    NotFound(String),
    /// The graph does not fit an archive the importer accepts. Nothing was
    /// exported.
    TooLarge(String),
    /// The graph holds something an archive cannot carry and must not drop
    /// (a live document or an author's statements the importer could not
    /// read). Nothing was exported.
    Refused(String),
    /// An archive of this graph is being exported already.
    Busy(String),
    Failed(String),
}

impl GraphArchiveExportError {
    pub fn message(&self) -> &str {
        match self {
            Self::NotFound(message)
            | Self::TooLarge(message)
            | Self::Refused(message)
            | Self::Busy(message)
            | Self::Failed(message) => message,
        }
    }
}

impl std::fmt::Display for GraphArchiveExportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

fn failed(message: impl Into<String>) -> GraphArchiveExportError {
    GraphArchiveExportError::Failed(message.into())
}

/// A finished archive: an unnamed temporary file, rewound, and what it holds.
#[derive(Debug)]
pub struct GraphArchiveExport {
    pub file: File,
    pub size_bytes: u64,
    pub sha256: String,
    pub source_graph_id: String,
    pub title: String,
    pub document_count: usize,
    pub rdf_statement_count: usize,
    pub member_count: usize,
    pub extracted_bytes: u64,
    /// Left out of the archive (the importer cannot restore them).
    pub attached_files_left_out: usize,
    pub images_left_out: usize,
    pub trashed_documents_left_out: usize,
    /// Live documents left out because their content is in no Y.Doc
    /// (`left_out.documents_without_ydoc` in the manifest names them).
    pub documents_without_ydoc_left_out: usize,
}

/// One archive export of a graph at a time, by the graph's folder. Held from
/// before the lease is asked for until the archive is written.
struct ExportInFlight(PathBuf);

fn exports_in_flight() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    IN_FLIGHT
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ExportInFlight {
    fn begin(graph_dir: &Path) -> Option<Self> {
        exports_in_flight()
            .insert(graph_dir.to_path_buf())
            .then(|| Self(graph_dir.to_path_buf()))
    }
}

impl Drop for ExportInFlight {
    fn drop(&mut self) {
        exports_in_flight().remove(&self.0);
    }
}

/// Export `graph_id` as a graph archive the importer reads.
pub async fn export_graph_archive(
    app: AppHandle,
    graph_id: String,
) -> Result<GraphArchiveExport, GraphArchiveExportError> {
    #[cfg(any(test, feature = "test-support"))]
    let limits = test_hooks::limits_for(&graph_id).unwrap_or(ArchiveLimits::importer());
    #[cfg(not(any(test, feature = "test-support")))]
    let limits = ArchiveLimits::importer();
    export_graph_archive_with_limits(app, graph_id, limits).await
}

/// [`export_graph_archive`] against other bounds than the importer's. For the
/// tests of the bounds: a graph of 20,000 documents is not needed to show
/// that the count is checked.
pub async fn export_graph_archive_with_limits(
    app: AppHandle,
    graph_id: String,
    limits: ArchiveLimits,
) -> Result<GraphArchiveExport, GraphArchiveExportError> {
    // A name that cannot be a graph's id names no graph.
    crate::ids::validate_local_id(&graph_id, "graph_id")
        .map_err(GraphArchiveExportError::NotFound)?;
    // Never the self-healing lookup: an export of a graph that is not there
    // answers "not found", it does not create the graph to export it empty.
    let graph_dir =
        crate::graph_paths::existing_graph_dir_no_heal(&app, &graph_id).map_err(|error| {
            if error.contains("not found") {
                GraphArchiveExportError::NotFound(error)
            } else {
                failed(error)
            }
        })?;
    // Before the lease is asked for: a second export of a graph being
    // exported is refused, not queued behind the first's lease.
    let in_flight = ExportInFlight::begin(&graph_dir).ok_or_else(|| {
        GraphArchiveExportError::Busy(format!(
            "An archive of graph {graph_id} is being exported. Wait for it to finish, then \
             export again."
        ))
    })?;
    let coordinator = app
        .try_state::<GraphPersistenceCoordinator>()
        .ok_or_else(|| failed("graph persistence coordinator is unavailable"))?;
    // The same source snapshot boundary as `duplicate_graph`: the
    // lifecycle-exclusive lease, then the leased flush of every room and
    // sidecar. Held until the archive is written.
    let lease = coordinator
        .acquire_lifecycle_exclusive(&graph_id)
        .await
        .map_err(failed)?;
    crate::crdt_engine::flush_ops::flush_graph_under_lifecycle_lease(&app, &graph_id, "export")
        .await
        .map_err(failed)?;
    let (record_dir, graph) = crate::graph_record_store::read_graph_record(&app, &graph_id)
        .map_err(|error| failed(error.message()))?;
    if record_dir != graph_dir {
        return Err(failed("graph path changed while export authority was held"));
    }
    // File reads, the store walk and compression are synchronous: off the
    // async workers. The lease goes with the work, as a SPARQL update's
    // does: if the caller goes away and this future is dropped, the read
    // that is still running stays under the lease until it ends.
    crate::app_runtime::async_runtime::spawn_blocking(move || {
        let _in_flight = in_flight;
        let _lease = lease;
        #[cfg(any(test, feature = "test-support"))]
        test_hooks::pause_if_asked(&graph.graph_id);
        write_graph_archive(&graph_dir, &graph, limits)
    })
    .await
    .map_err(|error| failed(format!("graph archive export task failed: {error}")))?
}

fn mebibytes(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn too_many_files(documents: usize, limits: ArchiveLimits) -> GraphArchiveExportError {
    GraphArchiveExportError::TooLarge(format!(
        "This graph has {documents} documents. A graph archive holds at most {} files ({} documents \
         beside its manifest, statements and workspace), because Import graph refuses an archive \
         with more. Nothing was exported.",
        limits.max_files,
        limits.max_files.saturating_sub(FIXED_MEMBERS),
    ))
}

fn too_many_bytes(would_be: u64, limits: ArchiveLimits) -> GraphArchiveExportError {
    GraphArchiveExportError::TooLarge(format!(
        "This graph's archive would unpack to more than {} (at least {}), and Import graph \
         refuses an archive that unpacks to more. Nothing was exported.",
        mebibytes(limits.max_extracted_bytes),
        mebibytes(would_be),
    ))
}

/// Counts and hashes what passes through to the archive file.
struct ArchiveSink {
    file: File,
    hasher: Sha256,
    written: u64,
}

impl Write for ArchiveSink {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let count = self.file.write(data)?;
        self.hasher.update(&data[..count]);
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// A spool that refuses to grow past `limit`, so a graph whose statements
/// alone exceed the archive bound fails before the disk fills.
struct BoundedSpool<W: Write> {
    inner: W,
    written: u64,
    limit: u64,
}

const SPOOL_LIMIT_REACHED: &str = "graph archive statements exceed the archive bound";

impl<W: Write> Write for BoundedSpool<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() as u64 > self.limit.saturating_sub(self.written) {
            return Err(std::io::Error::other(SPOOL_LIMIT_REACHED));
        }
        let count = self.inner.write(data)?;
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn write_graph_archive(
    graph_dir: &Path,
    graph: &GraphRecord,
    limits: ArchiveLimits,
) -> Result<GraphArchiveExport, GraphArchiveExportError> {
    let graph_id = graph.graph_id.as_str();

    // The live documents: not tombstoned, not in the Trash (the cold walk's
    // own rule), in id order so the same graph gives the same member order.
    let mut document_ids: Vec<String> =
        crate::document_record_store::read_graph_document_summaries(graph_dir)
            .map_err(failed)?
            .iter()
            .map(|summary| summary.document_id.clone())
            .collect();
    document_ids.sort();
    document_ids.dedup();
    let mut left_out = count_left_out(graph_dir, graph_id);
    // A document whose content is in its record and in no Y.Doc stays
    // behind, named: an archive carries a document as its Y.Doc and would
    // hold this one empty. `archive_memories` writes the documents that list
    // archived memories so.
    let mut carried_ids = Vec::with_capacity(document_ids.len());
    for document_id in document_ids {
        if content_is_in_no_ydoc(graph_dir, &document_id)? {
            left_out.documents_without_ydoc.push(document_id);
        } else {
            carried_ids.push(document_id);
        }
    }
    let document_ids = carried_ids;
    if document_ids.len() + FIXED_MEMBERS > limits.max_files {
        return Err(too_many_files(document_ids.len(), limits));
    }
    refuse_unreadable_document_ids(&document_ids)?;

    // The statements, spooled: their size must be known before their bytes.
    let mut spool = tempfile::tempfile()
        .map_err(|error| failed(format!("create the statements spool: {error}")))?;
    let Spooled {
        statements: rdf_statement_count,
        bytes: rdf_bytes,
        memories,
        reserved,
    } = spool_statements(graph_dir, graph_id, &mut spool, limits)?;

    let workspace_path = crate::ydoc_paths::workspace_ydoc_state_path(graph_dir);
    let workspace_bytes = if workspace_path.is_file() {
        let bytes =
            crate::storage::read_bytes(&workspace_path).map_err(|error| failed(error.message()))?;
        if bytes.is_empty() {
            None
        } else {
            require_ydoc_update(&bytes, "the workspace")?;
            Some(bytes)
        }
    } else {
        None
    };

    // Before anything is compressed: what the files on disk say the archive
    // will unpack to. A sidecar's size is its member's size.
    let mut expected = rdf_bytes
        + workspace_bytes
            .as_ref()
            .map_or(0, |bytes| bytes.len() as u64);
    for document_id in &document_ids {
        let state_path = crate::ydoc_paths::document_ydoc_state_path(graph_dir, document_id);
        expected += std::fs::metadata(&state_path).map_or(0, |metadata| metadata.len());
        if expected > limits.max_extracted_bytes {
            return Err(too_many_bytes(expected, limits));
        }
    }

    let manifest = serde_json::to_vec_pretty(&json!({
        "version": ARCHIVE_VERSION,
        "format": ARCHIVE_FORMAT,
        "source_user_id": ARCHIVE_SOURCE_USER_ID,
        "source_graph_id": graph_id,
        "source_graph_title": graph.title,
        "source_graph_description": graph.description,
        "includes_artifacts": false,
        "document_count": document_ids.len(),
        "rdf_triple_count": rdf_statement_count,
        "exported_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "exporter": { "name": "gardend", "version": env!("CARGO_PKG_VERSION") },
        "carried": {
            "documents": document_ids.len(),
            "statements": rdf_statement_count,
            "memories": memories,
            "notes": {
                "memory": "The graph's memories travel. Each live memory of its memory queue is \
                    a mnemo:Memory row in graph.nq (carried.memories). Import graph makes the new \
                    graph's memory queue from those rows and gives them the new graph's id, so \
                    recall, care and remember work there: the same memories under the same \
                    numbers, and a new one numbered after them. Not carried: the memory \
                    projection (left_out.reserved_graphs, projection:memory), which \
                    backfill_memory_projection rebuilds on the new graph from its queue, as \
                    claims with the backfill tag and without what a memory's record held beyond \
                    its text (sources, kind, tags, what it superseded). Run \
                    backfill_memory_projection once after the import, before the first remember \
                    in the new graph: run after one, it files that memory in the projection a \
                    second time (recall reads the queue and is not affected). Also not carried: \
                    the memories of a \
                    witness, filed under an observer (they are in no queue and no row, only in \
                    left_out.reserved_graphs, projection:memory:agent), which do not travel; \
                    archived memories (left_out.memory_archives), which stay in this graph \
                    with the documents that list them (left_out.documents_without_ydoc); and a \
                    queue record that has no row (left_out.memories_without_statements).",
                "trash": "crdt/workspace.yjs is the whole workspace: it holds the titles and \
                    places of the documents in the Trash. Their contents are left out.",
                "comments": "Each document's comments travel inside its Y.Doc, \
                    crdt/documents/{id}.yjs.",
                "import": "This archive is made for Import graph (POST /graphs/import, the \
                    operation graph.importArchive), which makes a new graph from it. It is not \
                    an input for graph.restoreArchive: a restore follows another contract and \
                    restores no memory queue. A limit of the import: a care or archive_memories \
                    in the new graph while its statements are still being loaded can leave a \
                    memory row that the graph's memory queue does not agree with. recall stays \
                    right, and the next remember, care or archive_memories there writes the \
                    rows again from the queue; an archive exported from the new graph before \
                    that can lose that memory, or bring back one that was archived, in a copy \
                    made of it.",
            },
        },
        "left_out": {
            "attached_files": left_out.attached_files,
            "images": left_out.images,
            "trashed_documents": left_out.trashed_documents,
            "restore_points": left_out.restore_points,
            "document_history": {
                "documents": left_out.history_documents,
                "snapshots": left_out.history_snapshots,
            },
            "documents_without_ydoc": {
                "count": left_out.documents_without_ydoc.len(),
                "ids": left_out
                    .documents_without_ydoc
                    .iter()
                    .take(DOCUMENTS_WITHOUT_YDOC_NAMED)
                    .collect::<Vec<_>>(),
            },
            "memory_archives": {
                "archives": left_out.memory_archives,
                "memories": left_out.archived_memories,
            },
            "memories_without_statements": left_out.memory_records.saturating_sub(memories),
            "reserved_graphs": reserved,
            "other_graph_files": left_out.other_graph_files,
        },
        "files": {
            "rdf": RDF_MEMBER,
            "workspace": WORKSPACE_MEMBER,
            "documents_dir": DOCUMENTS_DIR,
        },
    }))
    .map_err(|error| failed(format!("serialize the archive manifest: {error}")))?;

    let archive_file = tempfile::tempfile()
        .map_err(|error| failed(format!("create the archive file: {error}")))?;
    let sink = ArchiveSink {
        file: archive_file,
        hasher: Sha256::new(),
        written: 0,
    };
    let mut members = ArchiveMembers {
        builder: tar::Builder::new(GzEncoder::new(
            BufWriter::with_capacity(1 << 16, sink),
            Compression::default(),
        )),
        modified: (crate::clock::epoch_millis() / 1000) as u64,
        count: 0,
        extracted_bytes: 0,
        limits,
    };
    members.append(MANIFEST_MEMBER, manifest.len() as u64, manifest.as_slice())?;
    spool
        .seek(SeekFrom::Start(0))
        .map_err(|error| failed(format!("rewind the statements spool: {error}")))?;
    members.append(RDF_MEMBER, rdf_bytes, (&mut spool).take(rdf_bytes))?;
    drop(spool);
    if let Some(bytes) = workspace_bytes {
        members.append(WORKSPACE_MEMBER, bytes.len() as u64, bytes.as_slice())?;
    }
    for document_id in &document_ids {
        let bytes = document_state_bytes(graph_dir, graph_id, document_id)?;
        members.append(
            &format!("{DOCUMENTS_DIR}{document_id}.yjs"),
            bytes.len() as u64,
            bytes.as_slice(),
        )?;
    }
    let member_count = members.count;
    let extracted_bytes = members.extracted_bytes;
    let sink = members
        .builder
        .into_inner()
        .and_then(GzEncoder::finish)
        .and_then(|buffered| buffered.into_inner().map_err(|error| error.into_error()))
        .map_err(|error| failed(format!("finish the graph archive: {error}")))?;
    let ArchiveSink {
        mut file,
        hasher,
        written,
    } = sink;
    if written > limits.max_archive_bytes {
        return Err(GraphArchiveExportError::TooLarge(format!(
            "This graph's archive is {}, and Import graph refuses an archive over {}. Nothing was \
             exported.",
            mebibytes(written),
            mebibytes(limits.max_archive_bytes),
        )));
    }
    file.flush()
        .and_then(|_| file.seek(SeekFrom::Start(0)))
        .map_err(|error| failed(format!("rewind the graph archive: {error}")))?;
    Ok(GraphArchiveExport {
        file,
        size_bytes: written,
        sha256: format!("{:x}", hasher.finalize()),
        source_graph_id: graph_id.to_string(),
        title: graph.title.clone(),
        document_count: document_ids.len(),
        rdf_statement_count,
        member_count,
        extracted_bytes,
        attached_files_left_out: left_out.attached_files,
        images_left_out: left_out.images,
        trashed_documents_left_out: left_out.trashed_documents,
        documents_without_ydoc_left_out: left_out.documents_without_ydoc.len(),
    })
}

struct ArchiveMembers<W: Write> {
    builder: tar::Builder<W>,
    modified: u64,
    count: usize,
    extracted_bytes: u64,
    limits: ArchiveLimits,
}

impl<W: Write> ArchiveMembers<W> {
    /// One regular ustar member. The importer reads ustar names (`name`, or
    /// `prefix/name`) and nothing else: a name that needs a GNU or pax
    /// extension header is refused here, not written for nobody to read.
    fn append(
        &mut self,
        path: &str,
        size: u64,
        data: impl Read,
    ) -> Result<(), GraphArchiveExportError> {
        if self.count + 1 > self.limits.max_files {
            return Err(GraphArchiveExportError::TooLarge(format!(
                "A graph archive holds at most {} files, because Import graph refuses an archive \
                 with more. Nothing was exported.",
                self.limits.max_files
            )));
        }
        if self.extracted_bytes + size > self.limits.max_extracted_bytes {
            return Err(too_many_bytes(self.extracted_bytes + size, self.limits));
        }
        let mut header = tar::Header::new_ustar();
        header.set_path(path).map_err(|error| {
            failed(format!(
                "archive member {path} has a name the importer cannot read: {error}"
            ))
        })?;
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(size);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(self.modified);
        header.set_cksum();
        self.builder
            .append(&header, data)
            .map_err(|error| failed(format!("write archive member {path}: {error}")))?;
        self.count += 1;
        self.extracted_bytes += size;
        Ok(())
    }
}

#[derive(Debug, Default, Clone)]
struct LeftOut {
    attached_files: usize,
    images: usize,
    trashed_documents: usize,
    /// `None`: the restore-point index could not be read.
    restore_points: Option<usize>,
    history_documents: usize,
    history_snapshots: usize,
    /// Live records of the memory queue.
    memory_records: usize,
    /// The queue's archives, and the memories in them.
    memory_archives: usize,
    archived_memories: usize,
    /// Live documents whose content is in their record and in no Y.Doc.
    documents_without_ydoc: Vec<String>,
    other_graph_files: Vec<String>,
}

/// The entries of a graph's folder the archive is made from.
const GRAPH_FILES_READ: [&str; 4] = ["graph.json", "documents", "ydocs", "store.oxigraph"];
/// The entries of a graph's folder `left_out` counts under a name of its own.
const GRAPH_FILES_COUNTED: [&str; 4] = [
    "artifacts",
    "images",
    crate::time_travel_paths::RESTORE_POINTS_DIR,
    "memory",
];

fn entry_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn visible_entries(dir: &Path) -> usize {
    entry_names(dir)
        .iter()
        .filter(|name| !name.starts_with('.'))
        .count()
}

/// What the graph holds that an archive does not carry, so the manifest and
/// the caller can say so: counted where the count is cheap, named where it
/// is not.
///
/// Restore points and document history are counted from their indexes (the
/// restore-point index, each document's `history.json`), never by listing
/// their bundles or payloads: a hosted cell keeps the indexes on its disk
/// and may hold the payloads in cold storage only
/// (`durable_plane::object::layout::file_class`), where a listing would
/// count what is resident and not what exists.
fn count_left_out(graph_dir: &Path, graph_id: &str) -> LeftOut {
    let documents_dir = crate::graph_paths::documents_dir(graph_dir);
    let mut left_out = LeftOut {
        attached_files: visible_entries(&crate::graph_paths::artifacts_dir(graph_dir)),
        images: visible_entries(&crate::graph_paths::images_dir(graph_dir)),
        ..LeftOut::default()
    };
    for document_id in entry_names(&documents_dir) {
        let document_dir = documents_dir.join(&document_id);
        if document_dir.join("document.json").is_file()
            && crate::document_trash_service::document_is_trashed(graph_dir, &document_id)
            && !crate::document_tombstone_store::document_is_tombstoned(graph_dir, &document_id)
                .unwrap_or(true)
        {
            left_out.trashed_documents += 1;
        }
        let history_index =
            crate::document_history_store::document_history_store_path(graph_dir, &document_id);
        if history_index.is_file() {
            match crate::storage::read_json::<
                crate::document_history_store::LocalDocumentHistoryStore,
            >(&history_index)
            {
                Ok(index) if index.snapshots.is_empty() => {}
                Ok(index) => {
                    left_out.history_documents += 1;
                    left_out.history_snapshots += index.snapshots.len();
                }
                // A history that cannot be read is still a history left out.
                Err(_) => left_out.history_documents += 1,
            }
        }
    }
    left_out.restore_points = crate::time_travel_store::read_index(graph_dir, graph_id)
        .ok()
        .map(|index| index.entries.len());
    // The memory queue: its live records travel as memory rows; its
    // archives do not.
    if crate::geist_memory_store::memory_store_exists(graph_dir) {
        if let Ok(queue) = crate::geist_memory_store::read_memory_store(graph_dir, graph_id) {
            left_out.memory_records = queue.memories.len();
            left_out.memory_archives = queue.archives.len();
            left_out.archived_memories = queue
                .archives
                .iter()
                .map(|archive| archive.memories.len())
                .sum();
        }
    }
    left_out.other_graph_files = entry_names(graph_dir)
        .into_iter()
        .filter(|name| {
            !GRAPH_FILES_READ.contains(&name.as_str())
                && !GRAPH_FILES_COUNTED.contains(&name.as_str())
        })
        .collect();
    left_out
}

/// A live document whose id does not fit the member name the importer reads
/// stops the export: left out, the archive would import cleanly with the
/// document missing (the workspace would still list it).
fn refuse_unreadable_document_ids(document_ids: &[String]) -> Result<(), GraphArchiveExportError> {
    let too_long: Vec<&str> = document_ids
        .iter()
        .filter(|id| id.len() > MAX_DOCUMENT_ID_LEN)
        .map(String::as_str)
        .collect();
    let Some(first) = too_long.first() else {
        return Ok(());
    };
    let others = match too_long.len() - 1 {
        0 => String::new(),
        more => format!(" ({more} more like it)"),
    };
    Err(GraphArchiveExportError::Refused(format!(
        "Document {first} has an id of {} characters{others}. A graph archive names each \
         document's file by its id, and Import graph reads ids of at most \
         {MAX_DOCUMENT_ID_LEN} characters, so an archive cannot carry this document, and an \
         archive without it would import with the document missing. Copy its content to a new \
         document and move this one to the Trash, then export again. Nothing was exported.",
        first.len(),
    )))
}

fn require_ydoc_update(bytes: &[u8], what: &str) -> Result<(), GraphArchiveExportError> {
    Update::decode_v1(bytes).map(|_| ()).map_err(|error| {
        failed(format!(
            "the stored Y.Doc of {what} does not decode ({error}); Import graph would refuse it. \
             Nothing was exported."
        ))
    })
}

/// The v1 full-state update of a Y.Doc nothing was ever written to: what a
/// record saved with no Y.Doc update gets for a stored Y.Doc
/// (`document_sidecar_store::write_ydoc_update`).
fn empty_ydoc_update() -> Vec<u8> {
    crate::document_sidecar_store::empty_ydoc_update_v1()
}

/// The most ids `left_out.documents_without_ydoc` names; its count is of all.
const DOCUMENTS_WITHOUT_YDOC_NAMED: usize = 100;

/// A stored Y.Doc longer than this is read as one that holds content,
/// without being decoded where the documents are sorted into carried and
/// left out: the update of a Y.Doc nothing was written to is two bytes. (It
/// is decoded where it is written to the archive, and one that held nothing
/// after all, beside a record with content, fails the export there.)
const EMPTY_YDOC_MAX_BYTES: u64 = 64;

/// Whether `bytes` are a Y.Doc that holds nothing: no bytes (the sentinel
/// older profiles wrote), or an update with no blocks and no deletions. It
/// is asked of the decoded update, as the title sync and the duplicate do
/// (`crdt_engine::document_ops`, `graph_duplicate_storage`), not of the
/// bytes.
fn ydoc_holds_nothing(bytes: &[u8], what: &str) -> Result<bool, GraphArchiveExportError> {
    if bytes.is_empty() {
        return Ok(true);
    }
    Update::decode_v1(bytes)
        .map(|update| update.is_empty())
        .map_err(|error| {
            failed(format!(
                "the stored Y.Doc of {what} does not decode ({error}); Import graph would refuse \
                 it. Nothing was exported."
            ))
        })
}

/// A document's stored Y.Doc: `None` when there is no such file. Any other
/// failure to read it is a failure of the export: a Y.Doc that is there and
/// cannot be read is not a document without one.
fn stored_ydoc(
    graph_dir: &Path,
    document_id: &str,
) -> Result<Option<Vec<u8>>, GraphArchiveExportError> {
    let state_path = crate::ydoc_paths::document_ydoc_state_path(graph_dir, document_id);
    let unreadable = |error: &dyn std::fmt::Display| {
        failed(format!(
            "read the stored Y.Doc of document {document_id}: {error}. Nothing was exported."
        ))
    };
    match std::fs::metadata(&state_path) {
        Ok(_) => crate::storage::read_bytes(&state_path)
            .map(Some)
            .map_err(|error| unreadable(&error.message())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unreadable(&error)),
    }
}

/// The Y.Doc update a record carries inline (`ydocUpdateBase64`): a legacy
/// record that predates stored Y.Docs has its state there, and a record
/// read and saved again has a copy of its stored one.
fn inline_ydoc(record: &DocumentRecord) -> Result<Vec<u8>, GraphArchiveExportError> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(record.ydoc_update_base64.as_bytes())
        .map_err(|error| {
            failed(format!(
                "decode the inline Y.Doc of document {}: {error}. Nothing was exported.",
                record.document_id
            ))
        })
}

/// Whether a record holds content of its own: text, blocks, markup, or a
/// tree with anything under its root. (A page that came from an archive
/// empty has a tree, with an empty root: that is no content.)
pub(crate) fn record_has_content(record: &DocumentRecord) -> bool {
    !record.blocks.is_empty()
        || !record.body.trim().is_empty()
        || !record.tiptap_xml.trim().is_empty()
        || record
            .tree
            .as_ref()
            .is_some_and(|tree| !tree.root.children.is_empty())
}

/// Whether a document's content is in its record and in no Y.Doc: its stored
/// Y.Doc is missing or holds nothing; the Y.Doc its record carries inline
/// holds nothing either; and its record has content. Such a document reads
/// whole on this graph (from the record) and would be empty in an archive.
///
/// "Holds nothing" is asked of the decoded update, never of the text of the
/// inline field: a record saved as a file with no Y.Doc gets the empty Y.Doc
/// for a stored one, a read fills its inline field from that, and a rename
/// in the workspace saves the record back with it, so the field is then not
/// empty and the document is as much without a Y.Doc as before.
///
/// A record that cannot be read answers `false`, and the export fails on it
/// where it reads the document.
fn content_is_in_no_ydoc(
    graph_dir: &Path,
    document_id: &str,
) -> Result<bool, GraphArchiveExportError> {
    let state_path = crate::ydoc_paths::document_ydoc_state_path(graph_dir, document_id);
    // The size first, so that no Y.Doc with content is read twice. (A size
    // that cannot be read is told of by the read that follows, and so is
    // what is no file: a directory's size is 4096 on ext4, 64 on APFS.)
    if std::fs::metadata(&state_path)
        .is_ok_and(|stored| stored.is_file() && stored.len() > EMPTY_YDOC_MAX_BYTES)
    {
        return Ok(false);
    }
    if let Some(bytes) = stored_ydoc(graph_dir, document_id)? {
        if !ydoc_holds_nothing(&bytes, &format!("document {document_id}"))? {
            return Ok(false);
        }
    }
    let record_path = crate::graph_paths::documents_dir(graph_dir)
        .join(document_id)
        .join("document.json");
    let Ok(record) = crate::storage::read_json::<DocumentRecord>(&record_path) else {
        return Ok(false);
    };
    if !ydoc_holds_nothing(
        &inline_ydoc(&record)?,
        &format!("document {document_id} (inline)"),
    )? {
        return Ok(false);
    }
    Ok(record_has_content(&record))
}

/// One document's v1 full-state update: its stored Y.Doc; for a legacy
/// record that predates stored Y.Docs, the record's inline update; for a
/// record with neither and no content, an empty Y.Doc. A stored or inline
/// Y.Doc that holds nothing is no state either. A record that carries
/// content and no Y.Doc state is not asked for here:
/// `content_is_in_no_ydoc` left it out before. If one is met all the same
/// the export fails: an archive would hold the document empty.
fn document_state_bytes(
    graph_dir: &Path,
    graph_id: &str,
    document_id: &str,
) -> Result<Vec<u8>, GraphArchiveExportError> {
    let what = format!("document {document_id}");
    let stored = stored_ydoc(graph_dir, document_id)?.unwrap_or_default();
    if !ydoc_holds_nothing(&stored, &what)? {
        return Ok(stored);
    }
    let record_path = crate::graph_paths::documents_dir(graph_dir)
        .join(document_id)
        .join("document.json");
    let record: DocumentRecord =
        crate::storage::read_json(&record_path).map_err(|error| failed(error.message()))?;
    if record.graph_id != graph_id || record.document_id != document_id {
        return Err(failed(format!(
            "document record {document_id} names another document; nothing was exported"
        )));
    }
    let inline = inline_ydoc(&record)?;
    if !ydoc_holds_nothing(&inline, &format!("{what} (inline)"))? {
        return Ok(inline);
    }
    if record_has_content(&record) {
        return Err(failed(format!(
            "document {document_id} has content and no stored Y.Doc state; an archive would \
             hold it empty. Nothing was exported."
        )));
    }
    Ok(empty_ydoc_update())
}

/// `iri` in the importer's source identity when it is the graph's own IRI or
/// under it (`urn:mnemosyne:local:graph:{id}` then end, `:`, `#` or `/`), so
/// that the importer's rewrite to the new graph finds it. An IRI of another
/// graph whose id merely starts with this one's is left alone.
fn source_identity_iri(iri: &str, local_root: &str, source_root: &str) -> Option<String> {
    let rest = iri.strip_prefix(local_root)?;
    (rest.is_empty() || rest.starts_with([':', '#', '/'])).then(|| format!("{source_root}{rest}"))
}

struct SourceIdentity {
    graph_id: String,
    local_root: String,
    source_root: String,
}

impl SourceIdentity {
    fn new(graph_id: &str) -> Self {
        Self {
            graph_id: graph_id.to_string(),
            local_root: crate::rdf::graph_subject(graph_id),
            source_root: source_graph_iri(graph_id),
        }
    }

    fn node(&self, node: NamedNode) -> Result<NamedNode, String> {
        match source_identity_iri(node.as_str(), &self.local_root, &self.source_root) {
            Some(iri) => NamedNode::new(iri).map_err(|error| error.to_string()),
            None => Ok(node),
        }
    }

    fn subject(&self, subject: NamedOrBlankNode) -> Result<NamedOrBlankNode, String> {
        Ok(match subject {
            NamedOrBlankNode::NamedNode(node) => self.node(node)?.into(),
            other => other,
        })
    }

    fn term(&self, term: Term) -> Result<Term, String> {
        Ok(match term {
            Term::NamedNode(node) => self.node(node)?.into(),
            Term::Triple(triple) => {
                let Triple {
                    subject,
                    predicate,
                    object,
                } = *triple;
                Term::Triple(Box::new(Triple {
                    subject: self.subject(subject)?,
                    predicate: self.node(predicate)?,
                    object: self.term(object)?,
                }))
            }
            other => other,
        })
    }

    fn quad(&self, quad: Quad) -> Result<Quad, String> {
        Ok(Quad {
            subject: self.subject(quad.subject)?,
            predicate: self.node(quad.predicate)?,
            object: self.term(quad.object)?,
            graph_name: match quad.graph_name {
                GraphName::NamedNode(node) => self.node(node)?.into(),
                other => other,
            },
        })
    }
}

/// The IRI the importer takes for the source graph: its rewrite maps this to
/// the new graph's `urn:mnemosyne:local:graph:{new id}`.
pub fn source_graph_iri(graph_id: &str) -> String {
    format!("urn:mnemosyne:user:{ARCHIVE_SOURCE_USER_ID}:graph:{graph_id}")
}

/// How many graphs and statements of one kind of reserved graph the store
/// holds. They are not in the archive.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
struct ReservedGraphs {
    graphs: usize,
    statements: usize,
}

/// The reserved graphs the manifest names even when the store holds none:
/// the graph's own main graph, and what an agent's work fills.
const RESERVED_ALWAYS_NAMED: [&str; 7] = [
    "main",
    "projection:memory",
    "projection:memory:agent",
    "projection:salience",
    "projection:song",
    "projection:session",
    "projection:agent-world",
];

/// The name `left_out.reserved_graphs` counts a reserved graph under: `main`
/// for the graph's own IRI, else its kind and first segment
/// (`projection:memory`; `projection:document` for every document's;
/// `ledger:fold`), and `profile` for the profile's graphs. One kind is split
/// in two: `projection:memory` is the commons memory projection, which the
/// backfill rebuilds on a copy, and `projection:memory:agent` is every
/// witness's own (`…:projection:memory:agent:{id}`), which nothing rebuilds.
fn reserved_group(iri: &str, local_root: &str) -> String {
    let Some(rest) = iri.strip_prefix(local_root) else {
        return "profile".to_string();
    };
    if rest.starts_with(":projection:memory:agent:") {
        return "projection:memory:agent".to_string();
    }
    let mut segments = rest.trim_start_matches(':').splitn(3, ':');
    match (segments.next(), segments.next()) {
        (Some(""), _) | (None, _) => "main".to_string(),
        (Some(kind), Some(name)) => format!("{kind}:{name}"),
        (Some(kind), None) => kind.to_string(),
    }
}

struct Spooled {
    statements: usize,
    bytes: u64,
    /// The graph's memory rows among the statements carried: the subjects
    /// the importer makes the new graph's memory queue from.
    memories: usize,
    reserved: BTreeMap<String, ReservedGraphs>,
}

/// Where the statements of one graph of the store go.
enum Place {
    Carried,
    /// Left out, counted under this name.
    Reserved(String),
}

impl SourceIdentity {
    /// The importer's view of the archive this export writes.
    fn manifest(&self) -> GraphArchiveManifest {
        GraphArchiveManifest {
            source_user_id: ARCHIVE_SOURCE_USER_ID.to_string(),
            source_graph_id: self.graph_id.clone(),
            source_graph_title: None,
            source_graph_description: None,
            includes_artifacts: false,
        }
    }

    /// Whether the statements of `graph` are carried, left out as a reserved
    /// graph, or stop the export: a graph an author may write (it is not
    /// reserved here) whose name the importer would refuse in any new graph.
    /// Decided with the importer's own rewrite and the loader's own
    /// predicate (`archive_graph_name_is_refused`).
    fn place(&self, graph: &GraphName) -> Result<Place, GraphArchiveExportError> {
        let GraphName::NamedNode(node) = graph else {
            return Ok(Place::Carried);
        };
        let iri = node.as_str();
        if crate::rdf_authority::is_reserved_rdf_graph_iri(&self.graph_id, iri) {
            return Ok(Place::Reserved(reserved_group(iri, &self.local_root)));
        }
        let archived = source_identity_iri(iri, &self.local_root, &self.source_root);
        if archive_graph_name_is_refused(&self.manifest(), archived.as_deref().unwrap_or(iri)) {
            return Err(GraphArchiveExportError::Refused(format!(
                "This graph holds statements in the named graph <{iri}>. Import graph refuses \
                 statements under that name: in the new graph it would be the graph's own main \
                 graph, a projection or a ledger. An archive with them could not be imported, \
                 and an archive without them would lose them. Move them to a graph name of your \
                 own (SPARQL: MOVE GRAPH <{iri}> TO GRAPH <...>), then export again. Nothing was \
                 exported."
            )));
        }
        Ok(Place::Carried)
    }
}

/// The graph's memory rows, counted as the statements go by: the subjects
/// of the default graph that are a `mnemo:Memory` and say
/// `mnemo:graphId "<this graph's id>"`. It is the importer's own rule
/// (`import_archive_ops::archive_statements_for_graph`), so the count is of
/// the memories the new graph will be given.
#[derive(Default)]
struct MemoryRows {
    typed: HashSet<String>,
    of_this_graph: HashSet<String>,
}

impl MemoryRows {
    fn see(&mut self, quad: &Quad, graph_id: &str) {
        use crate::runtime_config::{MNEMO_NS, RDF_TYPE};
        let (GraphName::DefaultGraph, NamedOrBlankNode::NamedNode(subject)) =
            (&quad.graph_name, &quad.subject)
        else {
            return;
        };
        let predicate = quad.predicate.as_str();
        if predicate == RDF_TYPE {
            if matches!(&quad.object, Term::NamedNode(class)
                if class.as_str().strip_prefix(MNEMO_NS) == Some("Memory"))
            {
                self.typed.insert(subject.as_str().to_string());
            }
        } else if predicate.strip_prefix(MNEMO_NS) == Some("graphId")
            && matches!(&quad.object, Term::Literal(literal)
                if literal.value() == graph_id
                    && literal.language().is_none()
                    && literal.datatype() == oxigraph::model::vocab::xsd::STRING)
        {
            self.of_this_graph.insert(subject.as_str().to_string());
        }
    }

    fn count(&self) -> usize {
        self.typed.intersection(&self.of_this_graph).count()
    }
}

/// Write the graph's own statements to `spool` as N-Quads in source
/// identity: the default graph and every named graph the importer may write.
/// The reserved graphs (the graph root, `:projection:*`, `:ledger:*`, the
/// profile's) are either rebuilt by the importer from the Y.Docs or refused
/// by it: they are counted, not written.
///
/// Every statement comes from ONE snapshot of the store (`Store::iter` takes
/// one for the whole walk), so the archive's statements are one moment of
/// the graph whatever is written meanwhile, by a writer that waits for the
/// lifecycle lease or by one that does not.
fn spool_statements(
    graph_dir: &Path,
    graph_id: &str,
    spool: &mut File,
    limits: ArchiveLimits,
) -> Result<Spooled, GraphArchiveExportError> {
    let mut reserved: BTreeMap<String, ReservedGraphs> = RESERVED_ALWAYS_NAMED
        .iter()
        .map(|name| (name.to_string(), ReservedGraphs::default()))
        .collect();
    if !graph_dir.join("store.oxigraph").exists() {
        return Ok(Spooled {
            statements: 0,
            bytes: 0,
            memories: 0,
            reserved,
        });
    }
    let store = crate::rdf_store_service::open_graph_store(graph_dir).map_err(failed)?;
    let identity = SourceIdentity::new(graph_id);
    let mut serializer = RdfSerializer::from_format(RdfFormat::NQuads).for_writer(BoundedSpool {
        inner: BufWriter::with_capacity(1 << 16, spool),
        written: 0,
        limit: limits.max_extracted_bytes,
    });
    let mut count = 0usize;
    let mut memory_rows = MemoryRows::default();
    let over_limit = |error: &std::io::Error| error.to_string().contains(SPOOL_LIMIT_REACHED);
    // The graph the walk is in, and where its statements go. The store
    // yields a graph's statements together; the set keeps the count of
    // graphs right if it ever does not.
    let mut current: Option<(GraphName, Place)> = None;
    let mut reserved_seen: HashSet<String> = HashSet::new();
    for quad in store.iter() {
        let quad = quad.map_err(|error| failed(format!("read the graph's statements: {error}")))?;
        if current
            .as_ref()
            .is_none_or(|(graph, _)| graph != &quad.graph_name)
        {
            let place = identity.place(&quad.graph_name)?;
            if let Place::Reserved(group) = &place {
                if reserved_seen.insert(quad.graph_name.to_string()) {
                    reserved.entry(group.clone()).or_default().graphs += 1;
                }
            }
            current = Some((quad.graph_name.clone(), place));
        }
        if let Some((_, Place::Reserved(group))) = &current {
            reserved.entry(group.clone()).or_default().statements += 1;
            continue;
        }
        memory_rows.see(&quad, graph_id);
        let quad = identity.quad(quad).map_err(failed)?;
        serializer.serialize_quad(&quad).map_err(|error| {
            if over_limit(&error) {
                too_many_bytes(limits.max_extracted_bytes + 1, limits)
            } else {
                failed(format!("write the graph's statements: {error}"))
            }
        })?;
        count += 1;
        #[cfg(any(test, feature = "test-support"))]
        if count == 1 {
            test_hooks::first_statement_read(graph_id);
        }
    }
    let mut bounded = serializer
        .finish()
        .map_err(|error| failed(format!("write the graph's statements: {error}")))?;
    bounded.flush().map_err(|error| {
        if over_limit(&error) {
            too_many_bytes(limits.max_extracted_bytes + 1, limits)
        } else {
            failed(format!("write the graph's statements: {error}"))
        }
    })?;
    let BoundedSpool { inner, written, .. } = bounded;
    inner
        .into_inner()
        .map_err(|error| {
            let error = error.into_error();
            if over_limit(&error) {
                too_many_bytes(limits.max_extracted_bytes + 1, limits)
            } else {
                failed(format!("write the graph's statements: {error}"))
            }
        })?
        .flush()
        .map_err(|error| failed(format!("write the graph's statements: {error}")))?;
    Ok(Spooled {
        statements: count,
        bytes: written,
        memories: memory_rows.count(),
        reserved,
    })
}

/// Test-only: hold one export of a graph at its snapshot (the lease held, the
/// flush done, nothing read yet) until the test lets it go; and bound one
/// graph's exports more tightly than the importer does, so the refusal can be
/// seen through the route without a graph of 20,000 documents.
#[cfg(any(test, feature = "test-support"))]
pub mod test_hooks {
    use super::ArchiveLimits;
    use std::collections::HashMap;
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    struct Armed {
        graph_id: String,
        reached: Sender<()>,
        release: Receiver<()>,
    }

    static PAUSE: OnceLock<Mutex<Option<Armed>>> = OnceLock::new();
    static LIMITS: OnceLock<Mutex<HashMap<String, ArchiveLimits>>> = OnceLock::new();

    fn limits() -> std::sync::MutexGuard<'static, HashMap<String, ArchiveLimits>> {
        LIMITS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Bound every export of `graph_id` by `bounds` (`None`: the importer's
    /// again).
    pub fn limit_exports_of(graph_id: &str, bounds: Option<ArchiveLimits>) {
        match bounds {
            Some(bounds) => limits().insert(graph_id.to_string(), bounds),
            None => limits().remove(graph_id),
        };
    }

    pub(super) fn limits_for(graph_id: &str) -> Option<ArchiveLimits> {
        limits().get(graph_id).copied()
    }

    /// The test's end of a paused export.
    pub struct ExportPause {
        reached: Receiver<()>,
        release: Sender<()>,
    }

    impl ExportPause {
        /// Whether the export reached its snapshot within `wait`.
        pub fn reached_within(&self, wait: Duration) -> bool {
            self.reached.recv_timeout(wait).is_ok()
        }

        pub fn release(&self) {
            let _ = self.release.send(());
        }
    }

    /// Pause the next export of `graph_id` at its snapshot.
    pub fn pause_next_export(graph_id: &str) -> ExportPause {
        let (reached_tx, reached_rx) = channel();
        let (release_tx, release_rx) = channel();
        *PAUSE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Armed {
            graph_id: graph_id.to_string(),
            reached: reached_tx,
            release: release_rx,
        });
        ExportPause {
            reached: reached_rx,
            release: release_tx,
        }
    }

    type MidRead = (String, Box<dyn FnOnce() + Send>);
    static MID_READ: OnceLock<Mutex<Option<MidRead>>> = OnceLock::new();

    /// Run `act` once, in the middle of the next read of `graph_id`'s
    /// statements: after the first statement is written, before the second
    /// is read. For the test that the statements are one moment of the store.
    pub fn after_first_statement_of(graph_id: &str, act: impl FnOnce() + Send + 'static) {
        *MID_READ
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((graph_id.to_string(), Box::new(act)));
    }

    pub(super) fn first_statement_read(graph_id: &str) {
        let armed = {
            let mut slot = MID_READ
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.as_ref().is_some_and(|(armed, _)| armed == graph_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, act)) = armed {
            act();
        }
    }

    pub(super) fn pause_if_asked(graph_id: &str) {
        let armed = {
            let mut slot = PAUSE
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot
                .as_ref()
                .is_some_and(|armed| armed.graph_id == graph_id)
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(armed) = armed {
            let _ = armed.reached.send(());
            let _ = armed.release.recv_timeout(Duration::from_secs(60));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exporters_bounds_are_the_importers() {
        let limits = ArchiveLimits::importer();
        assert_eq!(limits.max_files, MAX_ARCHIVE_FILES);
        assert_eq!(limits.max_extracted_bytes, MAX_EXTRACTED_SIZE as u64);
        assert_eq!(limits.max_archive_bytes, MAX_EXTRACTED_SIZE as u64);
    }

    #[test]
    fn only_the_graphs_own_iris_move_to_source_identity() {
        let local = "urn:mnemosyne:local:graph:notes";
        let source = "urn:mnemosyne:user:default:graph:notes";
        for (iri, expected) in [
            (local, Some(source.to_string())),
            (
                "urn:mnemosyne:local:graph:notes:user:rdf",
                Some(format!("{source}:user:rdf")),
            ),
            (
                "urn:mnemosyne:local:graph:notes#thing",
                Some(format!("{source}#thing")),
            ),
            (
                "urn:mnemosyne:local:graph:notes/thing",
                Some(format!("{source}/thing")),
            ),
            // Another graph whose id starts with this one's.
            ("urn:mnemosyne:local:graph:notes-2:folder:a", None),
            ("urn:mnemosyne:local:graph:notes2", None),
            ("urn:mnemosyne:local:document:doc-1", None),
            ("https://example.org/notes", None),
        ] {
            assert_eq!(source_identity_iri(iri, local, source), expected, "{iri}");
        }
    }

    /// The importer's own rewrite brings a source-identity statement to the
    /// new graph, in every term position and in the graph name.
    #[test]
    fn the_importers_rewrite_inverts_source_identity() {
        use crate::crdt_engine::import_archive_ops::{
            rewrite_graph_archive_rdf, GraphArchiveManifest,
        };
        let identity = SourceIdentity::new("notes");
        let node = |iri: &str| NamedNode::new(iri).unwrap();
        let quad = identity
            .quad(Quad {
                subject: node("urn:mnemosyne:local:graph:notes:thing:a").into(),
                predicate: node("https://example.org/p"),
                object: node("urn:mnemosyne:local:graph:notes").into(),
                graph_name: node("urn:mnemosyne:local:graph:notes:user:rdf").into(),
            })
            .unwrap();
        let line = format!("{quad} .\n");
        assert!(!line.contains("urn:mnemosyne:local:graph:notes"), "{line}");
        let manifest = GraphArchiveManifest {
            source_user_id: ARCHIVE_SOURCE_USER_ID.to_string(),
            source_graph_id: "notes".to_string(),
            source_graph_title: None,
            source_graph_description: None,
            includes_artifacts: false,
        };
        assert_eq!(
            rewrite_graph_archive_rdf(&line, &manifest, "copy").unwrap(),
            "<urn:mnemosyne:local:graph:copy:thing:a> <https://example.org/p> \
             <urn:mnemosyne:local:graph:copy> <urn:mnemosyne:local:graph:copy:user:rdf> .\n"
        );
    }

    /// 1(a). Every statement of an archive is read from one snapshot of the
    /// store. A writer that gets past the lease (the engine has writers that
    /// take none) and commits in the middle of the read is in the archive
    /// whole or not at all: here it commits after the first statement was
    /// read, so not at all, and the next read has all of it.
    #[test]
    fn the_statements_are_one_moment_of_the_store() {
        use oxigraph::model::{GraphNameRef, Literal, NamedNodeRef, QuadRef};
        let scratch = tempfile::tempdir().unwrap();
        let graph_dir = scratch.path().join("moment-1224");
        std::fs::create_dir_all(&graph_dir).unwrap();
        fn write(graph_dir: &Path, when: &str, graphs: &[Option<&str>]) {
            let store = crate::rdf_store_service::open_graph_store(graph_dir).unwrap();
            for (index, graph) in graphs.iter().enumerate() {
                let subject = format!("urn:moment:{when}:{index}");
                let object = Literal::new_simple_literal(when);
                store
                    .insert(QuadRef::new(
                        NamedNodeRef::new(&subject).unwrap(),
                        NamedNodeRef::new("urn:moment:written").unwrap(),
                        &object,
                        match graph {
                            Some(name) => GraphNameRef::NamedNode(NamedNodeRef::new(name).unwrap()),
                            None => GraphNameRef::DefaultGraph,
                        },
                    ))
                    .unwrap();
            }
        }
        let before = [None, Some("urn:moment:early"), Some("urn:moment:late")];
        write(&graph_dir, "before", &before);
        // One load into four graphs: the default graph, two graphs the read
        // has yet to reach, and a graph that did not exist when it began.
        let during = [
            None,
            Some("urn:moment:early"),
            Some("urn:moment:late"),
            Some("urn:moment:new"),
        ];
        test_hooks::after_first_statement_of("moment-1224", {
            let graph_dir = graph_dir.clone();
            move || write(&graph_dir, "during", &during)
        });
        let read = |graph_dir: &Path| {
            let mut spool = tempfile::tempfile().unwrap();
            spool_statements(
                graph_dir,
                "moment-1224",
                &mut spool,
                ArchiveLimits::importer(),
            )
            .unwrap();
            spool.seek(SeekFrom::Start(0)).unwrap();
            let mut text = String::new();
            spool.read_to_string(&mut text).unwrap();
            text
        };
        let archive = read(&graph_dir);
        assert_eq!(archive.matches("\"before\"").count(), 3, "{archive}");
        assert_eq!(
            archive.matches("\"during\"").count(),
            0,
            "a write committed in the middle of the read is in the archive in part:\n{archive}"
        );
        let next = read(&graph_dir);
        assert_eq!(next.matches("\"before\"").count(), 3, "{next}");
        assert_eq!(next.matches("\"during\"").count(), 4, "{next}");
    }

    /// S3. Only a stored Y.Doc that is not there counts as none. One that is
    /// there and cannot be read fails the export, where the documents are
    /// sorted into carried and left out and where a document is written: it
    /// is not a document "whose content is in no Y.Doc". The one here is a
    /// directory in the file's place, which no user can read as a file
    /// (a file mode would not stop root).
    #[test]
    fn a_stored_ydoc_that_cannot_be_read_is_not_a_missing_one() {
        let scratch = tempfile::tempdir().unwrap();
        let graph_dir = scratch.path();
        assert!(matches!(stored_ydoc(graph_dir, "absent"), Ok(None)));
        assert!(matches!(
            content_is_in_no_ydoc(graph_dir, "absent"),
            Ok(false)
        ));

        let state_path = crate::ydoc_paths::document_ydoc_state_path(graph_dir, "there");
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(&state_path, empty_ydoc_update()).unwrap();
        assert_eq!(
            stored_ydoc(graph_dir, "there").unwrap(),
            Some(empty_ydoc_update())
        );

        let state_path = crate::ydoc_paths::document_ydoc_state_path(graph_dir, "locked");
        std::fs::create_dir_all(&state_path).unwrap();
        for (what, error) in [
            (
                "read",
                stored_ydoc(graph_dir, "locked")
                    .err()
                    .map(|error| error.to_string()),
            ),
            (
                "sorted",
                content_is_in_no_ydoc(graph_dir, "locked")
                    .err()
                    .map(|error| error.to_string()),
            ),
            (
                "written",
                document_state_bytes(graph_dir, "graph", "locked")
                    .err()
                    .map(|error| error.to_string()),
            ),
        ] {
            let error = error.unwrap_or_else(|| panic!("{what}: an unreadable Y.Doc is an error"));
            assert!(
                error.starts_with("read the stored Y.Doc of document locked: ")
                    && error.ends_with("Nothing was exported."),
                "{what}: {error}"
            );
        }
    }

    /// M1. "Holds nothing" is asked of the decoded update: no bytes, and the
    /// update of a Y.Doc nothing was written to, hold nothing; an update
    /// with a deletion or a block holds something; bytes that are no update
    /// are an error, not an empty Y.Doc.
    #[test]
    fn an_empty_ydoc_is_known_by_decoding_it() {
        use yrs::{Doc, GetString, ReadTxn, Text, Transact};
        assert!(ydoc_holds_nothing(&[], "x").unwrap());
        assert!(ydoc_holds_nothing(&empty_ydoc_update(), "x").unwrap());
        let doc = Doc::new();
        let text = doc.get_or_insert_text("t");
        text.insert(&mut doc.transact_mut(), 0, "windfalls");
        assert_eq!(text.get_string(&doc.transact()), "windfalls");
        let written = doc
            .transact()
            .encode_state_as_update_v1(&yrs::StateVector::default());
        assert!(!ydoc_holds_nothing(&written, "x").unwrap());
        assert!(ydoc_holds_nothing(b"\xff\xff\xff", "x").is_err());
    }

    #[test]
    fn a_member_past_the_bounds_is_refused_and_says_why() {
        let limits = ArchiveLimits {
            max_files: 2,
            max_extracted_bytes: 10,
            max_archive_bytes: 1 << 20,
        };
        let mut members = ArchiveMembers {
            builder: tar::Builder::new(Vec::new()),
            modified: 0,
            count: 0,
            extracted_bytes: 0,
            limits,
        };
        members.append("a", 4, &b"aaaa"[..]).unwrap();
        let too_big = members.append("b", 7, &b"bbbbbbb"[..]).unwrap_err();
        assert!(
            matches!(&too_big, GraphArchiveExportError::TooLarge(message) if message.contains("Import graph refuses")),
            "{too_big}"
        );
        members.append("b", 6, &b"bbbbbb"[..]).unwrap();
        let too_many = members.append("c", 0, &b""[..]).unwrap_err();
        assert!(
            matches!(&too_many, GraphArchiveExportError::TooLarge(message) if message.contains("at most 2 files")),
            "{too_many}"
        );
    }

    /// A name the importer's ustar reader cannot read is an error, never a
    /// GNU long-name member the importer would skip.
    #[test]
    fn a_member_name_the_importer_cannot_read_is_refused() {
        let mut members = ArchiveMembers {
            builder: tar::Builder::new(Vec::new()),
            modified: 0,
            count: 0,
            extracted_bytes: 0,
            limits: ArchiveLimits::importer(),
        };
        let long = format!("{DOCUMENTS_DIR}{}.yjs", "d".repeat(120));
        let refused = members.append(&long, 0, &b""[..]).unwrap_err();
        assert!(
            matches!(&refused, GraphArchiveExportError::Failed(message) if message.contains("cannot read")),
            "{refused}"
        );
        let fits = format!("{DOCUMENTS_DIR}{}.yjs", "d".repeat(96));
        members.append(&fits, 0, &b""[..]).unwrap();
    }
}

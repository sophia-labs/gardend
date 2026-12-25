//! Graph archive export: gardend writes the `.tar.gz` its own importer reads.
//!
//! The importer (`crdt_engine::import_archive_ops`: the operation
//! `graph.importArchive`, the route `POST /graphs/import`) is the
//! specification of the format. This module writes what that reader reads and
//! nothing it would refuse:
//!
//! | Member | What it holds |
//! |---|---|
//! | `manifest.json` | version 1, format `mnemosyne-graph-export`, the source identity, the counts, `files`, what was left out |
//! | `graph.nq` | the graph's own statements as N-Quads: every named graph the importer may write (`:user:rdf` and any other unreserved graph), in the importer's source identity |
//! | `crdt/workspace.yjs` | the workspace Y.Doc, a v1 full-state update |
//! | `crdt/documents/{id}.yjs` | one per live document, a v1 full-state update |
//!
//! What an archive does NOT hold, because the importer cannot restore it:
//! attached files and images (`includes_artifacts` is `false`), the documents
//! in the Trash, restore points and document history, and the store-only
//! projections (memory, salience, song, agent sessions, published
//! operations), which the importer refuses as reserved graphs. The
//! file-backed projections (workspace, documents) are rebuilt by the importer
//! from the Y.Docs, so they are not written either.
//!
//! Consistency: the export holds the graph's lifecycle-exclusive lease and
//! applies the same flush `duplicate_graph` does, then reads the files and
//! the store under that lease. Every write to the graph (API operations and
//! client frames) waits for the lease, so the archive is one cut of the graph
//! and an edit made during the export lands after it, in the source only.
//!
//! Memory: one pass. The statements are spooled to an unnamed temporary file
//! (a tar member's size comes before its bytes), each Y.Doc is read and
//! written one at a time, and the archive itself is an unnamed temporary file
//! the caller streams. The peak is the largest single Y.Doc plus the
//! compressor's window.

use crate::app_runtime::{AppHandle, Manager};
use crate::crdt_engine::import_archive_ops::{MAX_ARCHIVE_FILES, MAX_EXTRACTED_SIZE};
use crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator;
use crate::document_types::DocumentRecord;
use crate::graph_record_store::GraphRecord;
use flate2::{write::GzEncoder, Compression};
use oxigraph::io::{RdfFormat, RdfSerializer};
use oxigraph::model::{GraphName, NamedNode, NamedOrBlankNode, Quad, Term, Triple};
use oxigraph::store::Store;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use yrs::updates::decoder::Decode;
use yrs::{ReadTxn, StateVector, Transact, Update};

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
    Failed(String),
}

impl GraphArchiveExportError {
    pub fn message(&self) -> &str {
        match self {
            Self::NotFound(message) | Self::TooLarge(message) | Self::Failed(message) => message,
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
    if document_ids.len() + FIXED_MEMBERS > limits.max_files {
        return Err(too_many_files(document_ids.len(), limits));
    }
    let left_out = count_left_out(graph_dir);

    // The statements, spooled: their size must be known before their bytes.
    let mut spool = tempfile::tempfile()
        .map_err(|error| failed(format!("create the statements spool: {error}")))?;
    let (rdf_statement_count, rdf_bytes) =
        spool_statements(graph_dir, graph_id, &mut spool, limits)?;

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
        "left_out": {
            "attached_files": left_out.attached_files,
            "images": left_out.images,
            "trashed_documents": left_out.trashed_documents,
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

#[derive(Debug, Default, Clone, Copy)]
struct LeftOut {
    attached_files: usize,
    images: usize,
    trashed_documents: usize,
}

/// What the graph holds that an archive cannot carry, counted so the manifest
/// and the caller can say so.
fn count_left_out(graph_dir: &Path) -> LeftOut {
    let entries = |dir: std::path::PathBuf| -> usize {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| !name.starts_with('.'))
                    })
                    .count()
            })
            .unwrap_or(0)
    };
    let documents_dir = crate::graph_paths::documents_dir(graph_dir);
    let trashed_documents = std::fs::read_dir(&documents_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .filter(|document_id| {
                    documents_dir
                        .join(document_id)
                        .join("document.json")
                        .is_file()
                        && crate::document_trash_service::document_is_trashed(
                            graph_dir,
                            document_id,
                        )
                        && !crate::document_tombstone_store::document_is_tombstoned(
                            graph_dir,
                            document_id,
                        )
                        .unwrap_or(true)
                })
                .count()
        })
        .unwrap_or(0);
    LeftOut {
        attached_files: entries(crate::graph_paths::artifacts_dir(graph_dir)),
        images: entries(crate::graph_paths::images_dir(graph_dir)),
        trashed_documents,
    }
}

fn require_ydoc_update(bytes: &[u8], what: &str) -> Result<(), GraphArchiveExportError> {
    Update::decode_v1(bytes).map(|_| ()).map_err(|error| {
        failed(format!(
            "the stored Y.Doc of {what} does not decode ({error}); Import graph would refuse it. \
             Nothing was exported."
        ))
    })
}

/// One document's v1 full-state update: its sidecar; for a legacy record that
/// predates sidecars, the record's inline update; for a record with neither
/// and no content, an empty Y.Doc. A record that carries content and no
/// Y.Doc state fails the export, as it fails a restore-point capture: an
/// archive that silently held an empty document would be data loss at import.
fn document_state_bytes(
    graph_dir: &Path,
    graph_id: &str,
    document_id: &str,
) -> Result<Vec<u8>, GraphArchiveExportError> {
    let state_path = crate::ydoc_paths::document_ydoc_state_path(graph_dir, document_id);
    let mut bytes = if state_path.is_file() {
        crate::storage::read_bytes(&state_path).map_err(|error| failed(error.message()))?
    } else {
        Vec::new()
    };
    if bytes.is_empty() {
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
        if !record.ydoc_update_base64.is_empty() {
            use base64::Engine;
            bytes = base64::engine::general_purpose::STANDARD
                .decode(record.ydoc_update_base64.as_bytes())
                .map_err(|error| {
                    failed(format!(
                        "decode the inline Y.Doc of document {document_id}: {error}"
                    ))
                })?;
        } else {
            let content_empty = record.blocks.is_empty()
                && record.body.trim().is_empty()
                && record.tiptap_xml.trim().is_empty()
                && record.tree.is_none();
            if !content_empty {
                return Err(failed(format!(
                    "document {document_id} has content and no stored Y.Doc state; an archive \
                     would hold it empty. Open the document once so its state is written, then \
                     export again. Nothing was exported."
                )));
            }
            bytes = yrs::Doc::new()
                .transact()
                .encode_state_as_update_v1(&StateVector::default());
        }
    }
    require_ydoc_update(&bytes, &format!("document {document_id}"))?;
    Ok(bytes)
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
    local_root: String,
    source_root: String,
}

impl SourceIdentity {
    fn new(graph_id: &str) -> Self {
        Self {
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

/// The graphs of `store` an archive carries: the default graph and every
/// named graph the importer may write. The reserved ones (the graph root,
/// `:projection:*`, `:ledger:*`, the profile's) are either rebuilt by the
/// importer from the Y.Docs or refused by it.
fn exported_graph_names(store: &Store, graph_id: &str) -> Result<Vec<GraphName>, String> {
    let mut named: Vec<GraphName> = Vec::new();
    for graph in store.named_graphs() {
        match graph.map_err(|error| format!("list the graph's named graphs: {error}"))? {
            NamedOrBlankNode::NamedNode(node) => {
                if !crate::rdf_authority::is_reserved_rdf_graph_iri(graph_id, node.as_str()) {
                    named.push(node.into());
                }
            }
            NamedOrBlankNode::BlankNode(node) => named.push(node.into()),
        }
    }
    named.sort_by_key(|graph| graph.to_string());
    let mut graphs = vec![GraphName::DefaultGraph];
    graphs.extend(named);
    Ok(graphs)
}

/// Write the graph's own statements to `spool` as N-Quads in source
/// identity. Answers how many statements and how many bytes.
fn spool_statements(
    graph_dir: &Path,
    graph_id: &str,
    spool: &mut File,
    limits: ArchiveLimits,
) -> Result<(usize, u64), GraphArchiveExportError> {
    if !graph_dir.join("store.oxigraph").exists() {
        return Ok((0, 0));
    }
    let store = crate::rdf_store_service::open_graph_store(graph_dir).map_err(failed)?;
    let identity = SourceIdentity::new(graph_id);
    let graphs = exported_graph_names(&store, graph_id).map_err(failed)?;
    let mut serializer = RdfSerializer::from_format(RdfFormat::NQuads).for_writer(BoundedSpool {
        inner: BufWriter::with_capacity(1 << 16, spool),
        written: 0,
        limit: limits.max_extracted_bytes,
    });
    let mut count = 0usize;
    let over_limit = |error: &std::io::Error| error.to_string().contains(SPOOL_LIMIT_REACHED);
    for graph in &graphs {
        for quad in store.quads_for_pattern(None, None, None, Some(graph.as_ref())) {
            let quad =
                quad.map_err(|error| failed(format!("read the graph's statements: {error}")))?;
            let quad = identity.quad(quad).map_err(failed)?;
            serializer.serialize_quad(&quad).map_err(|error| {
                if over_limit(&error) {
                    too_many_bytes(limits.max_extracted_bytes + 1, limits)
                } else {
                    failed(format!("write the graph's statements: {error}"))
                }
            })?;
            count += 1;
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
    Ok((count, written))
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
            rewrite_graph_archive_rdf(&line, &manifest, "copy"),
            "<urn:mnemosyne:local:graph:copy:thing:a> <https://example.org/p> \
             <urn:mnemosyne:local:graph:copy> <urn:mnemosyne:local:graph:copy:user:rdf> .\n"
        );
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

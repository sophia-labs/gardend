use crate::app_error::PersistenceError;
pub(super) use crate::document_sidecar_store::write_ydoc_update;
pub use crate::workspace_record_store::read_workspace_record;
use crate::{
    document_sidecar_store::{
        read_ydoc_update_base64, write_document_projection_files, write_document_state_files,
    },
    document_types::DocumentRecord,
    ids::validate_local_id,
    paths::{document_ydoc_state_path, documents_dir, ensure_document_dirs},
    runtime_config::DOCUMENT_SCHEMA_VERSION,
    storage::{create_dir_all, display_path, read_json, write_json},
};
use std::{fs, path::Path};

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    // Actual reader-dispatch counts on this test thread, not filesystem byte
    // or allocator measurements. There is no production counter/global state.
    static RECORD_READ_COUNTS: std::cell::Cell<(usize, usize)> = const {
        std::cell::Cell::new((0, 0))
    };
}

/// Test-only: how many cold and hydrating record reads this thread has made.
#[cfg(any(test, feature = "test-support"))]
pub fn record_read_counts_for_test() -> (usize, usize) {
    RECORD_READ_COUNTS.with(std::cell::Cell::get)
}

#[cfg(any(test, feature = "test-support"))]
pub fn reset_record_read_counts_for_test() {
    RECORD_READ_COUNTS.with(|counts| counts.set((0, 0)));
}

pub fn read_document_record(
    graph_dir: &Path,
    manifest_path: &Path,
) -> Result<DocumentRecord, String> {
    read_document_record_classified(graph_dir, manifest_path).map_err(Into::into)
}

pub(super) fn read_document_record_classified(
    graph_dir: &Path,
    manifest_path: &Path,
) -> Result<DocumentRecord, PersistenceError> {
    let document = read_json::<DocumentRecord>(manifest_path)?;
    validate_document_record_ids(&document).map_err(PersistenceError::permanent)?;
    crate::document_tombstone_store::require_document_not_tombstoned(
        graph_dir,
        &document.document_id,
    )?;
    hydrate_document_record(graph_dir, document, SidecarBackfill::Allowed).map_err(Into::into)
}

/// The workspace title sweep needs history only when it will actually save a
/// rename. Validate the same complete manifest and tombstone as the hydrating
/// reader, then decide before any sidecar read/backfill. A changed title uses
/// that SAME parsed record, rather than a second manifest read with a new
/// revision/content observation. The existing save path owns the rename.
pub(super) fn read_document_record_if_title_changed(
    graph_dir: &Path,
    manifest_path: &Path,
    title: &str,
) -> Result<Option<DocumentRecord>, PersistenceError> {
    let document = read_json::<DocumentRecord>(manifest_path)?;
    validate_document_record_ids(&document).map_err(PersistenceError::permanent)?;
    crate::document_tombstone_store::require_document_not_tombstoned(
        graph_dir,
        &document.document_id,
    )?;
    if document.title == title {
        return Ok(None);
    }
    hydrate_document_record(graph_dir, document, SidecarBackfill::Allowed)
        .map(Some)
        .map_err(Into::into)
}

/// Transient compact-inventory projection, NOT another persisted authority.
/// No body, TipTap tree, block payload or Y.Doc history escapes the walk in
/// this type. Manifests are still fully parsed/validated one at a time: this
/// bounds retained content to one record, not total source bytes or CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentInventoryRecord {
    pub document_id: String,
    pub title: String,
    pub updated_at: String,
    pub block_count: usize,
    pub rdf_triple_count: usize,
}

impl From<DocumentRecord> for DocumentInventoryRecord {
    fn from(document: DocumentRecord) -> Self {
        Self {
            document_id: document.document_id,
            title: document.title,
            updated_at: document.updated_at,
            block_count: document.blocks.len(),
            rdf_triple_count: document.rdf_triple_count,
        }
    }
}

/// A record's paths as the graph keeps them at rest: relative to the graph
/// folder it was read from (`storage::graph_relative_path`), whatever an
/// older engine wrote, so a moved or restored home reads right.
fn relocate_document_paths(graph_dir: &Path, document: &mut DocumentRecord) {
    document.ydoc_state_path = crate::storage::graph_relative_path(
        graph_dir,
        &document_ydoc_state_path(graph_dir, &document.document_id),
    );
    if let Ok(dir) = crate::document_paths::document_dir(graph_dir, &document.document_id) {
        document.local_path = crate::storage::graph_relative_path(graph_dir, &dir);
    }
}

/// COLD read of one document record: everything `read_document_record` yields
/// EXCEPT the Y.Doc update payload. Same manifest parse, same embedded-ID
/// validation, same tombstone fence, same schema stamp and derived
/// `ydoc_state_path` — but NO sidecar I/O, NO legacy inline-update backfill
/// write, and the inline `ydoc_update_base64` the manifest may carry is
/// dropped immediately after parse.
///
/// WHY THIS EXISTS (the gardend OOM discipline): on the canary graph a
/// document's Y.Doc update history can be tens of MB (repeated full
/// rewrites), and `read_document_record` hydrates the FULL history into a
/// base64 `String` for every caller. Every all-documents walk built on it
/// (the old hydrating `read_graph_documents`: workspace projection, MCP
/// search, salience, orientation, semantic refresh, the RDF seed walk,
/// time-travel capture) therefore paid O(total Y.Doc history) memory for
/// reads that only ever consume the projected content fields
/// (title/body/blocks/tree/tiptap).
/// Callers that genuinely need the update payload (editor blob routes,
/// single-document `read_document`, persistence) keep the hydrating read.
pub fn read_document_record_cold(
    graph_dir: &Path,
    manifest_path: &Path,
) -> Result<DocumentRecord, String> {
    #[cfg(any(test, feature = "test-support"))]
    RECORD_READ_COUNTS.with(|counts| {
        let (cold, hydration) = counts.get();
        counts.set((cold + 1, hydration));
    });
    let mut document = read_json::<DocumentRecord>(manifest_path)?;
    validate_document_record_ids(&document)?;
    crate::document_tombstone_store::require_document_not_tombstoned(
        graph_dir,
        &document.document_id,
    )?;
    document.schema_version = DOCUMENT_SCHEMA_VERSION;
    relocate_document_paths(graph_dir, &mut document);
    // Drop the inline history payload NOW: the transient parse cost is
    // unavoidable while manifests carry it, but no cold caller may retain it.
    document.ydoc_update_base64 = String::new();
    Ok(document)
}

/// Read, validate, and hydrate a cold record for one expected route identity
/// from a single manifest parse. A valid but mismatched record returns `None`;
/// invalid embedded IDs are errors. Crucially, neither case may derive or
/// touch a sidecar path from the rejected manifest.
pub(super) fn read_document_record_for_identity(
    graph_dir: &Path,
    manifest_path: &Path,
    expected_graph_id: &str,
    expected_document_id: &str,
    backfill: SidecarBackfill,
) -> Result<Option<DocumentRecord>, String> {
    validate_local_id(expected_graph_id, "graph_id")?;
    validate_local_id(expected_document_id, "document_id")?;
    crate::document_tombstone_store::require_document_not_tombstoned(
        graph_dir,
        expected_document_id,
    )?;
    let document = read_json::<DocumentRecord>(manifest_path)?;
    validate_document_record_ids(&document)?;
    if document.graph_id != expected_graph_id || document.document_id != expected_document_id {
        return Ok(None);
    }
    hydrate_document_record(graph_dir, document, backfill)
        .map(Some)
        .map_err(Into::into)
}

fn validate_document_record_ids(document: &DocumentRecord) -> Result<(), String> {
    validate_local_id(&document.graph_id, "graph_id")?;
    validate_local_id(&document.document_id, "document_id")
}

/// Whether a hydrating read may backfill a missing sidecar from the
/// manifest's legacy inline payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SidecarBackfill {
    /// Write the legacy inline payload into the missing sidecar. Only for
    /// callers whose lease may write (the hot read/save paths).
    Allowed,
    /// Never write. The room-open path runs under a `SharedLease`, whose
    /// type-level claim is "cannot write" — the read serves the manifest's
    /// inline bytes as-is, and a legacy document backfills on its first
    /// hot-write touch instead.
    ReadOnly,
}

fn hydrate_document_record(
    graph_dir: &Path,
    mut document: DocumentRecord,
    backfill: SidecarBackfill,
) -> Result<DocumentRecord, PersistenceError> {
    #[cfg(any(test, feature = "test-support"))]
    RECORD_READ_COUNTS.with(|counts| {
        let (cold, hydration) = counts.get();
        counts.set((cold, hydration + 1));
    });
    document.schema_version = DOCUMENT_SCHEMA_VERSION;
    relocate_document_paths(graph_dir, &mut document);

    let state_path = document_ydoc_state_path(graph_dir, &document.document_id);
    if let Some(ydoc_update_base64) = read_ydoc_update_base64(&state_path)? {
        document.ydoc_update_base64 = ydoc_update_base64;
    } else if !document.ydoc_update_base64.is_empty() && backfill == SidecarBackfill::Allowed {
        let _durability_guard = crate::cell_durability::write_guard();
        write_ydoc_update(&state_path, &document.ydoc_update_base64)?;
    }

    Ok(document)
}

/// Full-content all-documents listing over [`read_document_record_cold`]: every record's
/// content projection with NO Y.Doc history hydration. This is the ONLY
/// full-content listing — the hydrating equivalent was removed on purpose:
/// a walk built on hydrating reads holds every document's full update
/// history (base64, ~1.33x raw) in one `Vec` simultaneously, which is
/// exactly the O(all histories) residency that OOM'd 8Gi gardend cells on
/// fat graphs. Callers that need one document's Y.Doc payload read THAT ONE
/// document via `read_document_record`/`read_document`.
pub fn read_graph_documents_cold(graph_dir: &Path) -> Result<Vec<DocumentRecord>, String> {
    let mut documents = Vec::new();
    visit_graph_documents_cold(graph_dir, |document| documents.push(document))?;
    documents.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    Ok(documents)
}

pub fn read_graph_document_inventory(
    graph_dir: &Path,
) -> Result<Vec<DocumentInventoryRecord>, String> {
    // Keep exactly the former stable, descending updated_at ordering. Count
    // joins relied on the first occurrence for duplicate embedded IDs.
    Ok(read_graph_document_summaries(graph_dir)?
        .iter()
        .map(|summary| DocumentInventoryRecord {
            document_id: summary.document_id.clone(),
            title: summary.title.clone(),
            updated_at: summary.updated_at.clone(),
            block_count: summary.block_count,
            rdf_triple_count: summary.rdf_triple_count,
        })
        .collect())
}

/// What the inventory reads (`list_documents`, `get_workspace`, title search)
/// need of a document, and nothing more: no body (except a whiteboard's, which
/// is its searchable outline), no blocks, no tree, no history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSummary {
    pub document_id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub block_count: usize,
    pub rdf_triple_count: usize,
    pub schema_version: u32,
    pub document_kind: Option<String>,
    /// Kept only for a whiteboard (its words live in `body`); empty otherwise.
    pub whiteboard_body: String,
}

impl From<&DocumentRecord> for DocumentSummary {
    fn from(document: &DocumentRecord) -> Self {
        let whiteboard = crate::whiteboard::is_whiteboard(document.document_kind.as_deref());
        Self {
            document_id: document.document_id.clone(),
            title: document.title.clone(),
            created_at: document.created_at.clone(),
            updated_at: document.updated_at.clone(),
            block_count: document.blocks.len(),
            rdf_triple_count: document.rdf_triple_count,
            schema_version: document.schema_version,
            document_kind: document.document_kind.clone(),
            whiteboard_body: if whiteboard {
                document.body.clone()
            } else {
                String::new()
            },
        }
    }
}

/// What a manifest looked like when it was parsed. Every writer of
/// `document.json` replaces the file by an atomic rename (a new inode, a new
/// mtime), so an unchanged stamp means unchanged bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManifestStamp {
    len: u64,
    modified_nanos: u128,
    inode: u64,
}

/// A manifest modified this recently is not cached: a second write within the
/// filesystem's timestamp grain could leave the stamp unchanged (git's "racily
/// clean" rule).
const MANIFEST_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

fn manifest_stamp(metadata: &fs::Metadata) -> Option<ManifestStamp> {
    let modified = metadata.modified().ok()?;
    let age = std::time::SystemTime::now().duration_since(modified).ok()?;
    if age < MANIFEST_SETTLE {
        return None;
    }
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(metadata);
    #[cfg(not(unix))]
    let inode = 0;
    Some(ManifestStamp {
        len: metadata.len(),
        modified_nanos: modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos(),
        inode,
    })
}

type SummaryEntries =
    std::collections::HashMap<String, (ManifestStamp, std::sync::Arc<DocumentSummary>)>;
type SummaryCache = std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, SummaryEntries>>;

/// Per graph directory, the summaries of the manifests last parsed, replaced
/// wholesale by each walk (so a deleted document leaves nothing behind). Holds
/// a few hundred bytes per document, never content.
fn summary_cache() -> &'static SummaryCache {
    static CACHE: std::sync::OnceLock<SummaryCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The inventory of a graph in `read_graph_documents_cold`'s order (updated_at
/// descending, ties in directory order), for the cost of one `stat` per
/// document when no manifest changed since the last walk. A changed, new or
/// unsettled manifest is parsed (and validated) exactly as the cold reader
/// does; a vanished one drops out; an invalid one is an error, never cached.
pub fn read_graph_document_summaries(
    graph_dir: &Path,
) -> Result<Vec<std::sync::Arc<DocumentSummary>>, String> {
    let previous: SummaryEntries = summary_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(graph_dir)
        .cloned()
        .unwrap_or_default();
    let mut next = SummaryEntries::new();
    let mut summaries = Vec::new();
    visit_graph_manifests(graph_dir, |document_id, manifest_path, metadata| {
        let stamp = manifest_stamp(metadata);
        if let (Some(stamp), Some((known, summary))) = (stamp, previous.get(&document_id)) {
            if *known == stamp {
                // The walk already checked the directory ID. Older layouts
                // can carry a different embedded ID, which the cold reader
                // always checks too. A tombstone can postdate a cache hit.
                crate::document_tombstone_store::require_document_not_tombstoned(
                    graph_dir,
                    &summary.document_id,
                )?;
                summaries.push(summary.clone());
                next.insert(document_id, (stamp, summary.clone()));
                return Ok(());
            }
        }
        let record = read_document_record_cold(graph_dir, manifest_path)?;
        let summary = std::sync::Arc::new(DocumentSummary::from(&record));
        if let Some(stamp) = stamp {
            next.insert(document_id, (stamp, summary.clone()));
        }
        summaries.push(summary);
        Ok(())
    })?;
    summary_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(graph_dir.to_path_buf(), next);
    summaries.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    Ok(summaries)
}

fn visit_graph_documents_cold(
    graph_dir: &Path,
    mut visit: impl FnMut(DocumentRecord),
) -> Result<(), String> {
    visit_graph_manifests(graph_dir, |_, manifest_path, _| {
        visit(read_document_record_cold(graph_dir, manifest_path)?);
        Ok(())
    })
}

/// The live manifests of a graph (not tombstoned, not trashed), with the
/// metadata of the one `stat` that found them.
fn visit_graph_manifests(
    graph_dir: &Path,
    mut visit: impl FnMut(String, &Path, &fs::Metadata) -> Result<(), String>,
) -> Result<(), String> {
    let documents_dir = documents_dir(graph_dir);
    create_dir_all(&documents_dir)?;

    let entries =
        fs::read_dir(&documents_dir).map_err(|error| format!("read documents dir: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read document entry: {error}"))?;
        let manifest_path = entry.path().join("document.json");
        let Ok(metadata) = fs::metadata(&manifest_path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(document_id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if crate::document_tombstone_store::document_is_tombstoned(graph_dir, &document_id)? {
            continue;
        }
        // In the trash: kept whole, out of every walk (listings, search, index).
        if crate::document_trash_service::document_is_trashed(graph_dir, &document_id) {
            continue;
        }
        visit(document_id, &manifest_path, &metadata)?;
    }
    Ok(())
}

pub fn write_document_record(
    graph_dir: &Path,
    document: &DocumentRecord,
) -> Result<(), PersistenceError> {
    write_document_record_inner(graph_dir, document, true)
}

/// Write the room's disposable faces without rewriting its newer authority.
pub(super) fn write_document_projection_record(
    graph_dir: &Path,
    document: &DocumentRecord,
) -> Result<(), PersistenceError> {
    write_document_record_inner(graph_dir, document, false)
}

#[tracing::instrument(target = "gardend_otel", name = "document.record.write", skip_all,
    fields(sophia.graph.id = %document.graph_id, sophia.document.id = %document.document_id,
        sophia.document.body_bytes = document.body.len() as u64,
        sophia.document.blocks = document.blocks.len() as u64,
        sophia.document.revision = document.revision))]
fn write_document_record_inner(
    graph_dir: &Path,
    document: &DocumentRecord,
    write_authority: bool,
) -> Result<(), PersistenceError> {
    crate::document_body_availability::require_available(graph_dir, &document.document_id)
        .map_err(PersistenceError::permanent)?;
    let _durability_guard = crate::cell_durability::write_guard();
    // The manifest title is about to change or be confirmed: the workspace title
    // sweep must look at this document again.
    crate::crdt_engine::workspace_ops::forget_reconciled_title(graph_dir, &document.document_id);
    let (document_dir, _) = ensure_document_dirs(graph_dir, &document.document_id)
        .map_err(PersistenceError::transient)?;
    if write_authority {
        write_document_state_files(graph_dir, document)?;
    } else {
        write_document_projection_files(graph_dir, document)?;
    }
    // The manifest is parsed by every reader; compact, and untouched when nothing in
    // the record changed (an identical re-save keeps the file, and its mtime).
    // Its paths go to disk relative to the graph folder, whatever the caller
    // built (`relocate_document_paths`); a copy only when they differ.
    let relocated;
    let document = {
        let mut probe_paths = (String::new(), String::new());
        probe_paths.0 = crate::storage::graph_relative_path(
            graph_dir,
            &document_ydoc_state_path(graph_dir, &document.document_id),
        );
        probe_paths.1 = crate::storage::graph_relative_path(graph_dir, &document_dir);
        if document.ydoc_state_path == probe_paths.0 && document.local_path == probe_paths.1 {
            document
        } else {
            let mut copy = document.clone();
            copy.ydoc_state_path = probe_paths.0;
            copy.local_path = probe_paths.1;
            relocated = copy;
            &relocated
        }
    };
    crate::storage::write_json_compact_if_changed_ordered(
        &document_dir.join("document.json"),
        document,
    )
    .map(|_| ())
    .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        document_types::{
            BlockSnapshot, DocumentTreeSnapshot, TreeNodeAttributes, TreeNodeSnapshot,
        },
        paths::{document_ydoc_dir, document_ydoc_state_path},
        rdf::document_subject,
        runtime_config::{LOCAL_GRAPH_ORIGIN, LOCAL_PROVIDER_ID},
    };
    use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
    use std::path::PathBuf;
    use uuid::Uuid;

    fn temp_graph_dir(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()))
    }

    fn test_document(graph_dir: &Path, document_id: &str) -> DocumentRecord {
        DocumentRecord {
            document_id: document_id.to_string(),
            graph_id: "graph-a".to_string(),
            title: "Document A".to_string(),
            revision: 1,
            body: "Document body".to_string(),
            origin: LOCAL_GRAPH_ORIGIN.to_string(),
            provider_id: LOCAL_PROVIDER_ID.to_string(),
            local_path: display_path(&documents_dir(graph_dir).join(document_id)),
            rdf_subject: document_subject(document_id),
            created_at: "1000".to_string(),
            updated_at: "2000".to_string(),
            capabilities: Vec::new(),
            schema_version: DOCUMENT_SCHEMA_VERSION,
            tiptap_xml: String::new(),
            tiptap_json: None,
            ydoc_update_base64: String::new(),
            ydoc_state_path: display_path(&document_ydoc_state_path(graph_dir, document_id)),
            tree: None,
            blocks: Vec::new(),
            rdf_triple_count: 0,
            document_kind: None,
        }
    }

    fn write_manifest_only(graph_dir: &Path, document: &DocumentRecord) -> Result<PathBuf, String> {
        let document_dir = documents_dir(graph_dir).join(&document.document_id);
        fs::create_dir_all(&document_dir)
            .map_err(|error| format!("create test document dir: {error}"))?;
        let manifest_path = document_dir.join("document.json");
        write_json(&manifest_path, document)?;
        Ok(manifest_path)
    }

    fn write_manifest_only_at(manifest: &Path, document: &DocumentRecord) -> PathBuf {
        write_json(manifest, document).unwrap();
        manifest.to_path_buf()
    }

    #[test]
    fn workspace_inventory_unchanged_title_never_reads_or_backfills_history() {
        let graph_dir = temp_graph_dir("sophia-workspace-inventory-title");
        let mut document = test_document(&graph_dir, "doc-a");
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"legacy-history");
        let manifest = write_manifest_only(&graph_dir, &document).unwrap();
        let before = fs::read(&manifest).unwrap();
        let sidecar = document_ydoc_state_path(&graph_dir, "doc-a");

        RECORD_READ_COUNTS.with(|counts| counts.set((0, 0)));
        assert!(
            read_document_record_if_title_changed(&graph_dir, &manifest, &document.title)
                .unwrap()
                .is_none()
        );
        assert_eq!(RECORD_READ_COUNTS.with(std::cell::Cell::get), (0, 0));
        assert!(
            !sidecar.exists(),
            "equal title must not backfill legacy history"
        );

        // A directory at the exact byte-file path makes legacy backfill fail.
        // The unchanged-title path must not enter hydration/backfill at all.
        fs::create_dir_all(&sidecar).unwrap();
        assert!(read_document_record(&graph_dir, &manifest).is_err());
        RECORD_READ_COUNTS.with(|counts| counts.set((0, 0)));
        assert!(
            read_document_record_if_title_changed(&graph_dir, &manifest, &document.title)
                .unwrap()
                .is_none()
        );
        assert_eq!(RECORD_READ_COUNTS.with(std::cell::Cell::get), (0, 0));
        assert!(sidecar.is_dir());
        assert_eq!(fs::read(&manifest).unwrap(), before);
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn workspace_inventory_changed_title_keeps_hydration_and_legacy_backfill() {
        let graph_dir = temp_graph_dir("sophia-workspace-inventory-rename");
        let mut document = test_document(&graph_dir, "doc-a");
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"legacy-history");
        let manifest = write_manifest_only(&graph_dir, &document).unwrap();
        let sidecar = document_ydoc_state_path(&graph_dir, "doc-a");

        RECORD_READ_COUNTS.with(|counts| counts.set((0, 0)));
        let record = read_document_record_if_title_changed(&graph_dir, &manifest, "Renamed")
            .unwrap()
            .expect("rename retains the actual record for the save path");
        assert_eq!(
            record.title, document.title,
            "the reader must not save a rename"
        );
        assert_eq!(record.body, document.body);
        assert_eq!(record.revision, document.revision);
        assert_eq!(fs::read(&sidecar).unwrap(), b"legacy-history");
        fs::write(&sidecar, b"current-sidecar").unwrap();
        let record = read_document_record_if_title_changed(&graph_dir, &manifest, "Renamed")
            .unwrap()
            .unwrap();
        assert_eq!(
            record.ydoc_update_base64,
            BASE64_STANDARD.encode(b"current-sidecar")
        );
        assert_eq!(record.updated_at, document.updated_at);
        assert_eq!(RECORD_READ_COUNTS.with(std::cell::Cell::get), (0, 2));
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn workspace_inventory_equal_title_still_validates_the_record() {
        let graph_dir = temp_graph_dir("sophia-workspace-inventory-invalid");
        let document = test_document(&graph_dir, "doc-a");
        let manifest = write_manifest_only(&graph_dir, &document).unwrap();
        let mut value = serde_json::to_value(&document).unwrap();
        value["documentId"] = serde_json::json!("../escape");
        write_json(&manifest, &value).unwrap();
        assert!(
            read_document_record_if_title_changed(&graph_dir, &manifest, &document.title)
                .unwrap_err()
                .contains("document_id")
        );
        value["documentId"] = serde_json::json!("doc-a");
        value["body"] = serde_json::json!({"malformed": true});
        write_json(&manifest, &value).unwrap();
        assert!(
            read_document_record_if_title_changed(&graph_dir, &manifest, &document.title).is_err(),
            "metadata optimization must not silently bless malformed content"
        );
        write_json(&manifest, &document).unwrap();
        crate::document_tombstone_store::write_document_tombstone_for_operation(
            &graph_dir,
            "doc-a",
            Some("inventory-delete"),
        )
        .unwrap();
        assert!(
            read_document_record_if_title_changed(&graph_dir, &manifest, &document.title)
                .unwrap_err()
                .contains("tombstoned")
        );
        assert!(read_graph_document_inventory(&graph_dir)
            .unwrap()
            .is_empty());
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn workspace_inventory_retains_metadata_not_all_content_or_histories() {
        let graph_dir = temp_graph_dir("sophia-workspace-inventory-retention");
        for index in 0..4 {
            let mut document = test_document(&graph_dir, &format!("doc-{index}"));
            document.title = format!("Title {index}");
            document.updated_at = format!("{index}");
            document.body = "large body ".repeat(64 * 1024);
            document.ydoc_update_base64 = BASE64_STANDARD.encode(vec![42; 128 * 1024]);
            document.rdf_triple_count = index + 3;
            write_manifest_only(&graph_dir, &document).unwrap();
            // Poison every actual sidecar path: inventory must be cold.
            fs::create_dir_all(document_ydoc_state_path(&graph_dir, &document.document_id))
                .unwrap();
        }
        RECORD_READ_COUNTS.with(|counts| counts.set((0, 0)));
        let inventory = read_graph_document_inventory(&graph_dir).unwrap();
        assert_eq!(
            RECORD_READ_COUNTS.with(std::cell::Cell::get),
            (4, 0),
            "one actual cold reader dispatch per manifest, no hydration dispatch"
        );
        let expected = read_graph_documents_cold(&graph_dir)
            .unwrap()
            .into_iter()
            .map(DocumentInventoryRecord::from)
            .collect::<Vec<_>>();
        assert_eq!(
            inventory, expected,
            "same sorted metadata as the previous full-record walk"
        );
        assert_eq!(inventory.len(), 4);
        assert_eq!(inventory[0].document_id, "doc-3");
        assert_eq!(inventory[0].rdf_triple_count, 6);
        let retained_strings = inventory
            .iter()
            .map(|record| record.document_id.len() + record.title.len() + record.updated_at.len())
            .sum::<usize>();
        assert!(
            retained_strings < 256,
            "only identity/title/time strings escape the walk"
        );

        // The slice still scans and validates EVERY manifest, even a small
        // page's invisible document. It claims lower peak retention, not a
        // total-byte or parse budget.
        fs::write(
            documents_dir(&graph_dir).join("doc-0/document.json"),
            b"{ malformed",
        )
        .unwrap();
        assert!(read_graph_document_inventory(&graph_dir).is_err());
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn workspace_inventory_preserves_missing_manifest_and_duplicate_ordering() {
        let graph_dir = temp_graph_dir("sophia-workspace-inventory-listing");
        let mut old = test_document(&graph_dir, "doc-a");
        old.updated_at = "10".into();
        old.rdf_triple_count = 1;
        write_manifest_only(&graph_dir, &old).unwrap();
        let mut newer = old.clone();
        newer.updated_at = "20".into();
        newer.rdf_triple_count = 2;
        // Existing listing semantics accept valid embedded IDs even if the
        // directory name differs. Do not silently "fix" that in this slice.
        let second = documents_dir(&graph_dir).join("second-slot");
        fs::create_dir_all(&second).unwrap();
        write_json(&second.join("document.json"), &newer).unwrap();
        fs::create_dir_all(documents_dir(&graph_dir).join("missing-manifest")).unwrap();
        let inventory = read_graph_document_inventory(&graph_dir).unwrap();
        assert_eq!(inventory.len(), 2);
        assert_eq!(inventory[0].document_id, "doc-a");
        assert_eq!(inventory[0].rdf_triple_count, 2);
        assert_eq!(inventory[1].rdf_triple_count, 1);
        fs::remove_dir_all(graph_dir).unwrap();
    }

    /// Put a manifest's mtime well in the past, so the summary cache trusts its stamp.
    fn settle(manifest: &Path) {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(manifest)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    #[test]
    fn a_cached_inventory_rechecks_the_embedded_tombstone() {
        let graph_dir = tempfile::tempdir().unwrap();
        let root = graph_dir.path();
        let folder = documents_dir(root).join("second-slot");
        fs::create_dir_all(&folder).unwrap();
        let manifest = folder.join("document.json");
        write_json(&manifest, &test_document(root, "doc-a")).unwrap();
        settle(&manifest);
        assert_eq!(read_graph_document_summaries(root).unwrap().len(), 1);
        crate::document_tombstone_store::write_document_tombstone_for_operation(
            root,
            "doc-a",
            Some("test"),
        )
        .unwrap();
        assert!(read_graph_document_summaries(root)
            .unwrap_err()
            .contains("tombstoned"));
    }

    fn doc_with(graph_dir: &Path, id: &str, title: &str, updated_at: &str) -> DocumentRecord {
        let mut document = test_document(graph_dir, id);
        document.title = title.into();
        document.updated_at = updated_at.into();
        document.body = format!("body of {id} {}", "x".repeat(2000));
        document.rdf_triple_count = 7;
        document
    }

    /// The cold reader's own listing, shaped like a summary, as the oracle.
    fn oracle(graph_dir: &Path) -> Vec<(String, String, String, String, usize, usize, u32)> {
        read_graph_documents_cold(graph_dir)
            .unwrap()
            .into_iter()
            .map(|d| {
                (
                    d.document_id,
                    d.title,
                    d.created_at,
                    d.updated_at,
                    d.blocks.len(),
                    d.rdf_triple_count,
                    d.schema_version,
                )
            })
            .collect()
    }

    fn shape(graph_dir: &Path) -> Vec<(String, String, String, String, usize, usize, u32)> {
        read_graph_document_summaries(graph_dir)
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d.document_id.clone(),
                    d.title.clone(),
                    d.created_at.clone(),
                    d.updated_at.clone(),
                    d.block_count,
                    d.rdf_triple_count,
                    d.schema_version,
                )
            })
            .collect()
    }

    #[test]
    fn summaries_equal_the_cold_listing_and_unchanged_manifests_are_not_reparsed() {
        let graph_dir = temp_graph_dir("sophia-summary-cache");
        for (id, title, at) in [
            ("doc-a", "Alpha", "30"),
            ("doc-b", "Beta", "10"),
            ("doc-c", "Gamma", "20"),
        ] {
            let manifest =
                write_manifest_only(&graph_dir, &doc_with(&graph_dir, id, title, at)).unwrap();
            settle(&manifest);
        }
        reset_record_read_counts_for_test();
        let first = shape(&graph_dir);
        assert_eq!(
            record_read_counts_for_test().0,
            3,
            "first walk parses each manifest"
        );
        assert_eq!(
            first.iter().map(|d| d.0.as_str()).collect::<Vec<_>>(),
            ["doc-a", "doc-c", "doc-b"]
        );
        reset_record_read_counts_for_test();
        let second = shape(&graph_dir);
        assert_eq!(
            record_read_counts_for_test().0,
            0,
            "second walk parses nothing"
        );
        assert_eq!(second, first);
        // The oracle itself reads cold (and counts); it must agree field for field.
        assert_eq!(oracle(&graph_dir), second);
        // The inventory view is the same walk.
        let inventory = read_graph_document_inventory(&graph_dir).unwrap();
        assert_eq!(
            inventory
                .iter()
                .map(|d| (d.document_id.as_str(), d.title.as_str()))
                .collect::<Vec<_>>(),
            [("doc-a", "Alpha"), ("doc-c", "Gamma"), ("doc-b", "Beta")]
        );
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn a_rewrite_a_new_document_and_a_delete_are_visible_to_the_next_walk() {
        let graph_dir = temp_graph_dir("sophia-summary-invalidate");
        for (id, title, at) in [("doc-a", "Alpha", "30"), ("doc-b", "Beta", "10")] {
            settle(&write_manifest_only(&graph_dir, &doc_with(&graph_dir, id, title, at)).unwrap());
        }
        let _ = shape(&graph_dir);
        // Rename doc-b and make it the newest. The file keeps its byte length (title and
        // timestamp are the same width) and its mtime is put back into the past, so only
        // the atomic rewrite's new inode and mtime tell it apart.
        let manifest =
            write_manifest_only(&graph_dir, &doc_with(&graph_dir, "doc-b", "Bexa", "99")).unwrap();
        settle(&manifest);
        reset_record_read_counts_for_test();
        let after_rename = shape(&graph_dir);
        assert_eq!(
            record_read_counts_for_test().0,
            1,
            "only the rewritten manifest is parsed"
        );
        assert_eq!(after_rename[0].0, "doc-b");
        assert_eq!(after_rename[0].1, "Bexa");
        assert_eq!(after_rename, oracle(&graph_dir));
        // A new document.
        settle(
            &write_manifest_only(&graph_dir, &doc_with(&graph_dir, "doc-c", "Gamma", "50"))
                .unwrap(),
        );
        let with_new = shape(&graph_dir);
        assert_eq!(
            with_new.iter().map(|d| d.0.as_str()).collect::<Vec<_>>(),
            ["doc-b", "doc-c", "doc-a"]
        );
        // A delete (tombstone) and a vanished directory.
        crate::document_tombstone_store::write_document_tombstone_for_operation(
            &graph_dir, "doc-c", None,
        )
        .unwrap();
        fs::remove_dir_all(documents_dir(&graph_dir).join("doc-a")).unwrap();
        let after_delete = shape(&graph_dir);
        assert_eq!(
            after_delete
                .iter()
                .map(|d| d.0.as_str())
                .collect::<Vec<_>>(),
            ["doc-b"]
        );
        assert_eq!(after_delete, oracle(&graph_dir));
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn a_manifest_written_just_now_is_never_trusted_from_the_cache() {
        let graph_dir = temp_graph_dir("sophia-summary-racy");
        write_manifest_only(&graph_dir, &doc_with(&graph_dir, "doc-a", "Alpha", "10")).unwrap();
        reset_record_read_counts_for_test();
        let _ = shape(&graph_dir);
        let _ = shape(&graph_dir);
        assert_eq!(
            record_read_counts_for_test().0,
            2,
            "a fresh manifest is parsed on every walk"
        );
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn an_invalid_manifest_is_an_error_and_is_not_cached_as_valid() {
        let graph_dir = temp_graph_dir("sophia-summary-invalid");
        let manifest =
            write_manifest_only(&graph_dir, &doc_with(&graph_dir, "doc-a", "Alpha", "10")).unwrap();
        settle(&manifest);
        assert_eq!(shape(&graph_dir).len(), 1);
        let mut bad = doc_with(&graph_dir, "doc-a", "Alpha", "10");
        bad.document_id = "../escape".into();
        settle(&write_manifest_only_at(&manifest, &bad));
        assert!(read_graph_document_summaries(&graph_dir).is_err());
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn only_a_whiteboard_keeps_its_body_in_the_summary() {
        let graph_dir = temp_graph_dir("sophia-summary-whiteboard");
        let mut board = doc_with(&graph_dir, "board-a", "Board", "10");
        board.document_kind = Some(crate::whiteboard::WHITEBOARD_KIND.to_string());
        board.body = "words drawn on it".into();
        settle(&write_manifest_only(&graph_dir, &board).unwrap());
        settle(
            &write_manifest_only(&graph_dir, &doc_with(&graph_dir, "doc-a", "Alpha", "5")).unwrap(),
        );
        let summaries = read_graph_document_summaries(&graph_dir).unwrap();
        let by_id = |id: &str| {
            summaries
                .iter()
                .find(|d| d.document_id == id)
                .unwrap()
                .clone()
        };
        assert_eq!(by_id("board-a").whiteboard_body, "words drawn on it");
        assert_eq!(by_id("doc-a").whiteboard_body, "");
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn read_document_record_prefers_sidecar_ydoc_state() {
        let graph_dir = temp_graph_dir("sophia-document-sidecar");
        let document_id = "doc-a";
        let mut document = test_document(&graph_dir, document_id);
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"manifest-state");
        let manifest_path = write_manifest_only(&graph_dir, &document).unwrap();
        let state_path = document_ydoc_state_path(&graph_dir, document_id);
        fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        fs::write(&state_path, b"sidecar-state").unwrap();

        let record = read_document_record(&graph_dir, &manifest_path).unwrap();

        assert_eq!(
            record.ydoc_update_base64,
            BASE64_STANDARD.encode(b"sidecar-state")
        );
        assert_eq!(
            record.ydoc_state_path,
            crate::storage::graph_relative_path(&graph_dir, &state_path)
        );
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn read_document_record_backfills_legacy_inline_ydoc_update() {
        let graph_dir = temp_graph_dir("sophia-document-backfill");
        let document_id = "doc-a";
        let mut document = test_document(&graph_dir, document_id);
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"legacy-state");
        let manifest_path = write_manifest_only(&graph_dir, &document).unwrap();
        let state_path = document_ydoc_state_path(&graph_dir, document_id);
        assert!(!state_path.exists());

        let record = read_document_record(&graph_dir, &manifest_path).unwrap();

        assert_eq!(
            record.ydoc_update_base64,
            BASE64_STANDARD.encode(b"legacy-state")
        );
        assert_eq!(fs::read(&state_path).unwrap(), b"legacy-state");
        fs::remove_dir_all(graph_dir).unwrap();
    }

    /// The cold read is the no-hydration organism every all-documents walk
    /// must ride: (1) a legacy manifest carrying its full inline Y.Doc
    /// history comes back with content fields intact and the history payload
    /// DROPPED, and — unlike the hydrating read, whose legacy backfill writes
    /// the sidecar as a side effect — the sidecar file must NOT appear; (2) a
    /// present sidecar is left untouched and never loaded into the record.
    #[test]
    fn read_document_record_cold_drops_history_and_never_touches_the_sidecar() {
        let graph_dir = temp_graph_dir("sophia-document-cold-read");
        let document_id = "doc-a";
        let mut document = test_document(&graph_dir, document_id);
        document.body = "Cold body".to_string();
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"legacy-history-payload");
        let manifest_path = write_manifest_only(&graph_dir, &document).unwrap();
        let state_path = document_ydoc_state_path(&graph_dir, document_id);
        assert!(!state_path.exists());

        // (1) Legacy inline-only manifest: content intact, history dropped,
        // and NO backfill side effect (the hydrating read would have written
        // the sidecar here — see read_document_record_backfills_legacy_inline_ydoc_update).
        let record = read_document_record_cold(&graph_dir, &manifest_path).unwrap();
        assert_eq!(record.title, "Document A");
        assert_eq!(record.body, "Cold body");
        assert_eq!(record.ydoc_update_base64, "");
        assert_eq!(
            record.ydoc_state_path,
            crate::storage::graph_relative_path(&graph_dir, &state_path)
        );
        assert!(
            !state_path.exists(),
            "a cold read must never write the sidecar as a side effect"
        );

        // (2) Sidecar present: still not read, still not altered.
        fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        fs::write(&state_path, b"sidecar-history").unwrap();
        let record = read_document_record_cold(&graph_dir, &manifest_path).unwrap();
        assert_eq!(record.ydoc_update_base64, "");
        assert_eq!(fs::read(&state_path).unwrap(), b"sidecar-history");
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn read_document_record_rejects_embedded_ids_before_sidecar_derivation() {
        let graph_dir = temp_graph_dir("sophia-document-embedded-id-safety");
        let safe_manifest = documents_dir(&graph_dir)
            .join("safe-route")
            .join("document.json");
        fs::create_dir_all(safe_manifest.parent().unwrap()).unwrap();
        let mut document = test_document(&graph_dir, "safe-route");
        document.document_id = "../../escape".to_string();
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"must-not-write");
        write_json(&safe_manifest, &document).unwrap();

        let error = read_document_record(&graph_dir, &safe_manifest)
            .expect_err("invalid embedded document id must be rejected");
        assert!(error.contains("document_id"), "{error}");
        assert!(!graph_dir.join("escape/update-v1.bin").exists());

        document.document_id = "safe-route".to_string();
        document.graph_id = "../escape-graph".to_string();
        write_json(&safe_manifest, &document).unwrap();
        let error = read_document_record(&graph_dir, &safe_manifest)
            .expect_err("invalid embedded graph id must be rejected");
        assert!(error.contains("graph_id"), "{error}");
        assert!(!document_ydoc_state_path(&graph_dir, "safe-route").exists());
        fs::remove_dir_all(graph_dir).unwrap();
    }

    /// The window: re-saving a document's projections (the hot path of every document write) issues barriers
    /// and no full flush on the op's thread where barriers exist, and writes exactly the bytes it always did.
    #[test]
    fn a_projection_write_issues_no_full_flush_where_barriers_exist() {
        use crate::storage_atomic::{
            set_thread_barrier_model, thread_full_sync_total, thread_sync_count_kind, SyncKind,
        };
        set_thread_barrier_model(true);
        let graph_dir = temp_graph_dir("sophia-document-window");
        let mut document = test_document(&graph_dir, "doc-w");
        document.tiptap_xml = "<doc><p>one</p></doc>".to_string();
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"ydoc-state");
        // The first write makes the directories (new entries are full syncs, as before).
        write_document_projection_record(&graph_dir, &document).unwrap();

        document.tiptap_xml = "<doc><p>two</p></doc>".to_string();
        let full_before = thread_full_sync_total();
        let barriers_before = thread_sync_count_kind("atomic.file", SyncKind::Barrier);
        write_document_projection_record(&graph_dir, &document).unwrap();
        assert_eq!(
            thread_full_sync_total(),
            full_before,
            "a projection write issued a full flush"
        );
        assert!(
            thread_sync_count_kind("atomic.file", SyncKind::Barrier) > barriers_before,
            "the changed projection was ordered"
        );
        assert_eq!(
            fs::read_to_string(document_ydoc_dir(&graph_dir, "doc-w").join("tiptap.xml")).unwrap(),
            "<doc><p>two</p></doc>"
        );
        fs::remove_dir_all(graph_dir).unwrap();
    }

    #[test]
    fn write_document_record_writes_projection_sidecars() {
        let graph_dir = temp_graph_dir("sophia-document-write");
        let document_id = "doc-a";
        let mut document = test_document(&graph_dir, document_id);
        document.tiptap_xml = "<doc><p>Hello</p></doc>".to_string();
        document.tiptap_json = Some(serde_json::json!({
            "type": "doc",
            "content": [{ "type": "paragraph" }]
        }));
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"ydoc-state");
        document.tree = Some(DocumentTreeSnapshot {
            doc_id: document_id.to_string(),
            root: TreeNodeSnapshot {
                kind: "element".to_string(),
                tag_name: Some("doc".to_string()),
                text_content: None,
                attributes: TreeNodeAttributes::default(),
                children: vec![TreeNodeSnapshot {
                    kind: "text".to_string(),
                    tag_name: None,
                    text_content: Some("Hello".to_string()),
                    attributes: TreeNodeAttributes::default(),
                    children: Vec::new(),
                }],
            },
        });
        document.blocks = vec![BlockSnapshot {
            id: "block-a".to_string(),
            block_type: "paragraph".to_string(),
            content: "Hello".to_string(),
            parent_id: None,
            order: 0.0,
            level: None,
            checked: None,
            language: None,
            marks: Vec::new(),
        }];

        write_document_record(&graph_dir, &document).unwrap();

        let document_dir = documents_dir(&graph_dir).join(document_id);
        let ydoc_dir = document_ydoc_dir(&graph_dir, document_id);
        assert!(document_dir.join("document.json").is_file());
        assert_eq!(
            fs::read(document_ydoc_state_path(&graph_dir, document_id)).unwrap(),
            b"ydoc-state"
        );
        assert_eq!(
            fs::read_to_string(ydoc_dir.join("tiptap.xml")).unwrap(),
            "<doc><p>Hello</p></doc>"
        );
        let tiptap_json = read_json::<serde_json::Value>(&ydoc_dir.join("tiptap.json")).unwrap();
        assert_eq!(tiptap_json["type"], "doc");
        let tree = read_json::<DocumentTreeSnapshot>(&ydoc_dir.join("tree.json")).unwrap();
        assert_eq!(tree.doc_id, document_id);
        let blocks = read_json::<Vec<BlockSnapshot>>(&ydoc_dir.join("blocks.json")).unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].id, "block-a");
        let manifest = read_json::<DocumentRecord>(&document_dir.join("document.json")).unwrap();
        assert_eq!(manifest.document_id, document_id);
        fs::remove_dir_all(graph_dir).unwrap();
    }

    /// W6: a projection rewrite that changes nothing rewrites no file (no new
    /// inode: an atomic write renames a fresh file into place), one that changes
    /// the body rewrites document.json and only the sidecars whose content
    /// changed, and every file stays valid, compact JSON that the readers parse.
    #[cfg(unix)]
    #[test]
    fn unchanged_projection_rewrite_leaves_record_files_alone() {
        use std::os::unix::fs::MetadataExt;

        let graph_dir = temp_graph_dir("sophia-document-unchanged");
        let document_id = "doc-a";
        let mut document = test_document(&graph_dir, document_id);
        document.tiptap_xml = "<doc><p>Hello</p></doc>".to_string();
        document.tiptap_json = Some(serde_json::json!({ "type": "doc", "content": [] }));
        document.ydoc_update_base64 = BASE64_STANDARD.encode(b"ydoc-state");
        document.tree = Some(DocumentTreeSnapshot {
            doc_id: document_id.to_string(),
            root: TreeNodeSnapshot {
                kind: "element".to_string(),
                tag_name: Some("doc".to_string()),
                text_content: None,
                attributes: TreeNodeAttributes::default(),
                children: Vec::new(),
            },
        });
        document.blocks = vec![BlockSnapshot {
            id: "block-a".to_string(),
            block_type: "paragraph".to_string(),
            content: "Hello".to_string(),
            parent_id: None,
            order: 0.0,
            level: None,
            checked: None,
            language: None,
            marks: Vec::new(),
        }];

        write_document_record(&graph_dir, &document).unwrap();
        let document_dir = documents_dir(&graph_dir).join(document_id);
        let ydoc_dir = document_ydoc_dir(&graph_dir, document_id);
        let files = [
            document_dir.join("document.json"),
            ydoc_dir.join("tiptap.xml"),
            ydoc_dir.join("tiptap.json"),
            ydoc_dir.join("tree.json"),
            ydoc_dir.join("blocks.json"),
        ];
        let inodes = |files: &[PathBuf]| -> Vec<u64> {
            files
                .iter()
                .map(|file| fs::metadata(file).unwrap().ino())
                .collect()
        };
        let first = inodes(&files);

        write_document_projection_record(&graph_dir, &document).unwrap();
        assert_eq!(inodes(&files), first, "nothing changed, nothing rewritten");

        // Only the body (and with it the manifest) changes.
        document.body = "A different body".to_string();
        write_document_projection_record(&graph_dir, &document).unwrap();
        let second = inodes(&files);
        assert_ne!(
            second[0], first[0],
            "document.json changed, so it was rewritten"
        );
        assert_eq!(
            second[1..],
            first[1..],
            "the unchanged sidecars were left alone"
        );

        // The blocks change: blocks.json follows, tree.json and tiptap.json do not.
        document.blocks[0].content = "Hello again".to_string();
        write_document_projection_record(&graph_dir, &document).unwrap();
        let third = inodes(&files);
        assert_ne!(third[4], second[4]);
        assert_eq!(third[1..4], second[1..4]);

        for file in &files[0..1] {
            let raw = fs::read_to_string(file).unwrap();
            assert_eq!(raw.lines().count(), 1, "compact: one line: {file:?}");
            assert!(raw.ends_with('\n'));
        }
        let manifest = read_json::<DocumentRecord>(&document_dir.join("document.json")).unwrap();
        assert_eq!(manifest.body, "A different body");
        assert_eq!(manifest.blocks[0].content, "Hello again");
        let blocks = read_json::<Vec<BlockSnapshot>>(&ydoc_dir.join("blocks.json")).unwrap();
        assert_eq!(blocks[0].content, "Hello again");
        fs::remove_dir_all(graph_dir).unwrap();
    }
}

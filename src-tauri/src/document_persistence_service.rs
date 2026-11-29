use crate::app_error::PersistenceError;
use crate::app_runtime::AppHandle;
use crate::{
    clock::timestamp,
    crdt_queue::record_crdt_phase,
    document_history_file_store::{read_document_tail_commit, write_document_tail_commit},
    document_history_service::{
        committed_snapshot_for_document, ensure_document_snapshot_for_revision_with_tombstone_fence,
    },
    document_history_store::{LocalDocumentTailCommit, DOCUMENT_TAIL_COMMIT_SCHEMA_VERSION},
    document_meaningful_object::reconcile_document_record,
    document_record_store::{
        read_workspace_record, write_document_projection_record, write_document_record,
        write_ydoc_update,
    },
    document_service::{
        DocumentRecord, SaveDocumentInput, SaveDocumentYDocStateInput, SaveWorkspaceYDocStateInput,
    },
    document_types::{SaveWorkspaceInput, WorkspaceRecord},
    graph_record_store::{touch_graph_content_revision, GraphRecord},
    ids::normalize_stored_title,
    paths::{
        document_dir, document_ydoc_state_path, ensure_document_dirs, existing_document_dir,
        existing_graph_dir, workspace_snapshot_path, workspace_ydoc_state_path,
    },
    rdf::document_subject,
    rdf_service::{document_tree_triples, open_graph_store, reconcile_workspace_snapshot},
    restore_guard::require_no_active_restore,
    runtime_config::{DOCUMENT_SCHEMA_VERSION, LOCAL_GRAPH_ORIGIN, LOCAL_PROVIDER_ID},
    storage::{display_path, read_json, write_json},
};
use std::{path::Path, time::Instant};

fn document_tail_commit_is_current(
    graph_dir: &Path,
    document: &DocumentRecord,
) -> Result<bool, String> {
    // A corrupt marker is incomplete tail state, not authority. The repair
    // path overwrites it atomically after rebuilding every preceding stage.
    let commit = match read_document_tail_commit(graph_dir, &document.document_id) {
        Ok(Some(commit)) => commit,
        Ok(None) | Err(_) => return Ok(false),
    };
    if commit.schema_version != DOCUMENT_TAIL_COMMIT_SCHEMA_VERSION
        || commit.graph_id != document.graph_id
        || commit.document_id != document.document_id
        || commit.document_revision != document.revision
    {
        return Ok(false);
    }
    let graph = read_json::<GraphRecord>(&graph_dir.join("graph.json"))?;
    if graph.graph_id != document.graph_id {
        return Ok(false);
    }
    let graph_covers_commit = match (
        graph
            .content_revision
            .as_deref()
            .and_then(crate::clock::parse_timestamp),
        crate::clock::parse_timestamp(&commit.graph_content_revision),
    ) {
        (Some(current), Some(committed)) => current >= committed,
        _ => graph.content_revision.as_deref() == Some(commit.graph_content_revision.as_str()),
    };
    if !graph_covers_commit {
        return Ok(false);
    }
    Ok(committed_snapshot_for_document(graph_dir, document, &commit.snapshot_id)?.is_some())
}

/// Complete or repair every durable projection for one exact document
/// revision. The final marker is authoritative only after all preceding
/// stages succeed; this function never writes document.json or increments its
/// revision.
pub(super) fn ensure_document_persistence_tail(
    graph_dir: &Path,
    document: &DocumentRecord,
) -> Result<bool, PersistenceError> {
    ensure_document_persistence_tail_with_tombstone_fence(graph_dir, document, None)
}

pub(crate) fn ensure_document_persistence_tail_with_tombstone_fence(
    graph_dir: &Path,
    document: &DocumentRecord,
    expected_deletion_id: Option<&str>,
) -> Result<bool, PersistenceError> {
    let _durability_guard = crate::cell_durability::write_guard();
    if let Some(expected_deletion_id) = expected_deletion_id {
        crate::document_tombstone_store::require_document_tombstone_matches(
            graph_dir,
            &document.document_id,
            expected_deletion_id,
        )?;
    }
    if document_tail_commit_is_current(graph_dir, document).map_err(PersistenceError::transient)? {
        return Ok(false);
    }

    let store = open_graph_store(graph_dir).map_err(PersistenceError::transient)?;
    reconcile_document_record(&store, document).map_err(PersistenceError::transient)?;
    // Flow boards additionally reconcile the graph's `:projection:flow` lane
    // from the record's Y.Doc bytes (a no-op for every other kind) — same
    // repairable tail slot as the document MO reconcile above, so a crashed
    // tail replays it under the same revision. Unit G3.
    crate::flow_board_reconcile::reconcile_flow_board_record(&store, graph_dir, document)
        .map_err(PersistenceError::transient)?;
    crate::pdf_source::reconcile(&store, document).map_err(PersistenceError::transient)?;
    // Whiteboards additionally reconcile the graph's `:projection:whiteboard` lane (a no-op for every other kind).
    crate::whiteboard::lane::reconcile_record(&store, graph_dir, document)
        .map_err(PersistenceError::transient)?;
    let snapshot = if let Some(expected_deletion_id) = expected_deletion_id {
        ensure_document_snapshot_for_revision_with_tombstone_fence(
            graph_dir,
            document,
            Some(expected_deletion_id),
        )?
    } else {
        ensure_document_snapshot_for_revision_with_tombstone_fence(graph_dir, document, None)?
    };
    // The document's RDF faces were just reconciled into `store` above, so the
    // bump may carry the seed marker with it (see the function's contract); a
    // following read then neither walks nor dirties the store.
    let graph_content_revision =
        crate::rdf_seed_service::touch_graph_content_revision_keeping_seed(graph_dir, &store)?;
    write_document_tail_commit(
        graph_dir,
        &LocalDocumentTailCommit {
            schema_version: DOCUMENT_TAIL_COMMIT_SCHEMA_VERSION,
            graph_id: document.graph_id.clone(),
            document_id: document.document_id.clone(),
            document_revision: document.revision,
            snapshot_id: snapshot.snapshot_id,
            graph_content_revision,
        },
    )
    .map_err(PersistenceError::transient)?;
    Ok(true)
}

/// Top-level workspace-snapshot fields that change on every save regardless of
/// content and so must be ignored when deciding whether the RDF seed's input
/// actually changed. `materializedAt` is a fresh build timestamp on every
/// snapshot; `counts` is derived from the content arrays (redundant with them).
/// Everything else — folders, documents, artifacts, wires, tree, ui — is real.
const WORKSPACE_SNAPSHOT_VOLATILE_KEYS: [&str; 2] = ["materializedAt", "counts"];

/// A copy of the snapshot with the save-volatile keys removed, for change
/// detection only (the full snapshot, timestamp and all, is still persisted).
fn workspace_snapshot_content(snapshot: &serde_json::Value) -> serde_json::Value {
    let mut content = snapshot.clone();
    if let Some(object) = content.as_object_mut() {
        for key in WORKSPACE_SNAPSHOT_VOLATILE_KEYS {
            object.remove(key);
        }
    }
    content
}

/// True when `snapshot` carries the same seed-materializable CONTENT as the
/// workspace snapshot already on disk at `snapshot_path`. Compares parsed JSON
/// values with the save-volatile keys stripped, so a fresh `materializedAt`
/// (which changes on every save) is not mistaken for a content change —
/// otherwise the RDF-seed marker restales on every launch. Incidental
/// key-ordering is also not a change. A missing or unparseable prior snapshot
/// counts as changed (fail toward doing the work), so a first save always
/// materializes.
fn workspace_snapshot_content_unchanged(
    snapshot_path: &Path,
    snapshot: &serde_json::Value,
) -> bool {
    read_json::<serde_json::Value>(snapshot_path)
        .map(|existing| {
            workspace_snapshot_content(&existing) == workspace_snapshot_content(snapshot)
        })
        .unwrap_or(false)
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub(super) fn save_workspace(
    app: AppHandle,
    input: SaveWorkspaceInput,
) -> Result<WorkspaceRecord, String> {
    let _lease =
        crate::crdt_engine::persistence_coordinator::acquire_hot_write_blocking_if_managed(
            &app,
            &input.graph_id,
        )?;
    save_workspace_with_lease(app, input).map_err(Into::into)
}

/// Non-reentrant workspace save body for a queue/import root that already
/// owns graph persistence authority.
pub(crate) fn save_workspace_with_lease(
    app: AppHandle,
    input: SaveWorkspaceInput,
) -> Result<WorkspaceRecord, PersistenceError> {
    let _flush_guard = crate::cell_durability::write_guard();
    require_no_active_restore(&app, &input.graph_id).map_err(PersistenceError::transient)?;
    let trace_operation_id = input.trace_operation_id.clone();
    let load_started = Instant::now();
    let graph_dir =
        existing_graph_dir(&app, &input.graph_id).map_err(PersistenceError::permanent)?;
    record_crdt_phase(
        &app,
        trace_operation_id.as_deref(),
        "rustWorkspaceLoadGraphMs",
        load_started.elapsed(),
    );

    let write_ydoc_started = Instant::now();
    write_ydoc_update(
        &workspace_ydoc_state_path(&graph_dir),
        &input.ydoc_update_base64,
    )?;
    record_crdt_phase(
        &app,
        trace_operation_id.as_deref(),
        "rustWriteWorkspaceYdocMs",
        write_ydoc_started.elapsed(),
    );
    // Reconcile the RDF projection and bump the content revision ONLY when the
    // workspace snapshot actually changed. The UI re-saves an identical
    // snapshot as part of every session join; bumping unconditionally moved
    // content_revision (and, with it, updated_at) on every launch, which
    // staled the rdf-seed marker AND the time-travel capture index, triggering
    // a full-graph reseed walk + capture storm against a live query on boot
    // — the revision-churn root cause that made the imported graph fail to
    // load (2026-08-30). The Y.Doc write above is unconditional (crash
    // recovery); only the projection-affecting work is gated. A no-op re-save
    // would reconcile to byte-identical RDF, so skipping it changes nothing.
    let mut workspace_content_changed = false;
    if let Some(snapshot) = input.snapshot {
        let snapshot_path = workspace_snapshot_path(&graph_dir);
        // Decide BEFORE overwriting whether the seed-materializable content
        // actually changed (volatile fields like materializedAt stripped).
        workspace_content_changed =
            !workspace_snapshot_content_unchanged(&snapshot_path, &snapshot);
        // Always persist the full snapshot — the UI's view state (expanded
        // folders, materializedAt, etc.) lives here and must survive even a
        // content no-op.
        let write_snapshot_started = Instant::now();
        write_json(&snapshot_path, &snapshot)?;
        record_crdt_phase(
            &app,
            trace_operation_id.as_deref(),
            "rustWriteWorkspaceSnapshotMs",
            write_snapshot_started.elapsed(),
        );
        // But only re-materialize the RDF projection when content changed. A
        // no-op re-save would reconcile to byte-identical RDF, so skipping it
        // (and the revision bump below) changes nothing except the storms.
        if workspace_content_changed {
            let materialize_started = Instant::now();
            let store = open_graph_store(&graph_dir).map_err(PersistenceError::transient)?;
            reconcile_workspace_snapshot(&store, &input.graph_id, &snapshot)
                .map_err(PersistenceError::transient)?;
            record_crdt_phase(
                &app,
                trace_operation_id.as_deref(),
                "rustMaterializeWorkspaceRdfMs",
                materialize_started.elapsed(),
            );
        }
    }
    if workspace_content_changed {
        let touch_started = Instant::now();
        touch_graph_content_revision(&graph_dir)?;
        record_crdt_phase(
            &app,
            trace_operation_id.as_deref(),
            "rustTouchWorkspaceGraphMs",
            touch_started.elapsed(),
        );
    }
    let read_started = Instant::now();
    let record = read_workspace_record(&graph_dir, &input.graph_id);
    record_crdt_phase(
        &app,
        trace_operation_id.as_deref(),
        "rustReadWorkspaceRecordMs",
        read_started.elapsed(),
    );
    record.map_err(crate::app_error::PersistenceError::transient)
}

/// Hot-path workspace persistence: write only the workspace Y.Doc binary state
/// for crash recovery. Full workspace snapshot/RDF materialization is handled
/// by the debounced cold flush.
#[cfg_attr(feature = "desktop", tauri::command)]
pub(super) fn save_workspace_ydoc_state(
    app: AppHandle,
    input: SaveWorkspaceYDocStateInput,
) -> Result<(), String> {
    let _lease =
        crate::crdt_engine::persistence_coordinator::acquire_hot_write_blocking_if_managed(
            &app,
            &input.graph_id,
        )?;
    save_workspace_ydoc_state_with_lease(app, input)
}

fn save_workspace_ydoc_state_with_lease(
    app: AppHandle,
    input: SaveWorkspaceYDocStateInput,
) -> Result<(), String> {
    let _flush_guard = crate::cell_durability::write_guard();
    require_no_active_restore(&app, &input.graph_id)?;
    let trace_operation_id = input.trace_operation_id.clone();
    let started = Instant::now();
    let graph_dir = existing_graph_dir(&app, &input.graph_id)?;
    write_ydoc_update(
        &workspace_ydoc_state_path(&graph_dir),
        &input.ydoc_update_base64,
    )?;
    record_crdt_phase(
        &app,
        trace_operation_id.as_deref(),
        "rustWriteWorkspaceYDocStateMs",
        started.elapsed(),
    );
    Ok(())
}

/// Hot-path persistence: write only the Y.Doc binary state for crash recovery.
/// Skips document.json updates, projection files, RDF re-materialization, and
/// the graph touch between debounced full materializations.
#[cfg_attr(feature = "desktop", tauri::command)]
pub(super) fn save_document_ydoc_state(
    app: AppHandle,
    input: SaveDocumentYDocStateInput,
) -> Result<(), String> {
    let _lease =
        crate::crdt_engine::persistence_coordinator::acquire_hot_write_blocking_if_managed(
            &app,
            &input.graph_id,
        )?;
    save_document_ydoc_state_with_lease(app, input)
}

fn save_document_ydoc_state_with_lease(
    app: AppHandle,
    input: SaveDocumentYDocStateInput,
) -> Result<(), String> {
    let _flush_guard = crate::cell_durability::write_guard();
    require_no_active_restore(&app, &input.graph_id)?;
    let trace_operation_id = input.trace_operation_id.clone();
    let started = Instant::now();
    let graph_dir = existing_graph_dir(&app, &input.graph_id)?;
    crate::document_tombstone_store::require_document_not_tombstoned(
        &graph_dir,
        &input.document_id,
    )?;
    let _ = existing_document_dir(&graph_dir, &input.document_id)?;
    write_ydoc_update(
        &document_ydoc_state_path(&graph_dir, &input.document_id),
        &input.ydoc_update_base64,
    )?;
    record_crdt_phase(
        &app,
        trace_operation_id.as_deref(),
        "rustWriteYDocStateMs",
        started.elapsed(),
    );
    Ok(())
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub(super) fn save_document(
    app: AppHandle,
    input: SaveDocumentInput,
) -> Result<DocumentRecord, String> {
    let _lease =
        crate::crdt_engine::persistence_coordinator::acquire_hot_write_blocking_if_managed(
            &app,
            &input.graph_id,
        )?;
    save_document_with_lease(app, input).map_err(Into::into)
}

/// Non-reentrant document save body for queue/import handlers that already
/// hold the graph persistence lease.
pub(crate) fn save_document_with_lease(
    app: AppHandle,
    input: SaveDocumentInput,
) -> Result<DocumentRecord, PersistenceError> {
    save_document_with_tombstone_fence(app, input, None, true)
}

/// The room committed its Y.Doc before entering the ordered projection gate.
/// This save may run with only a lifecycle-shared lease: it must not overwrite
/// a newer client update in the authority sidecar with its captured snapshot.
pub(crate) fn save_room_document_projection(
    app: AppHandle,
    input: SaveDocumentInput,
) -> Result<DocumentRecord, PersistenceError> {
    save_document_with_tombstone_fence(app, input, None, false)
}

/// Persist a fresh same-ID authority while retaining its public deletion
/// marker. The exact deletion UUID is revalidated by the history tail before
/// the save can commit as a legitimate recreation.
pub(crate) fn save_document_for_recreation(
    app: AppHandle,
    input: SaveDocumentInput,
    expected_deletion_id: &str,
) -> Result<DocumentRecord, PersistenceError> {
    save_document_with_tombstone_fence(app, input, Some(expected_deletion_id), true)
}

#[tracing::instrument(target = "gardend_otel", name = "document.save", skip_all,
    fields(sophia.graph.id = %input.graph_id, sophia.document.id = %input.document_id))]
fn save_document_with_tombstone_fence(
    app: AppHandle,
    input: SaveDocumentInput,
    expected_deletion_id: Option<&str>,
    write_authority: bool,
) -> Result<DocumentRecord, PersistenceError> {
    let _flush_guard = crate::cell_durability::write_guard();
    require_no_active_restore(&app, &input.graph_id).map_err(PersistenceError::transient)?;
    let trace_operation_id = input.trace_operation_id.clone();
    let load_started = Instant::now();
    let graph_dir =
        existing_graph_dir(&app, &input.graph_id).map_err(PersistenceError::permanent)?;
    if let Some(expected_deletion_id) = expected_deletion_id {
        crate::document_tombstone_store::require_document_tombstone_matches(
            &graph_dir,
            &input.document_id,
            expected_deletion_id,
        )?;
    } else {
        crate::document_tombstone_store::require_document_not_tombstoned(
            &graph_dir,
            &input.document_id,
        )?;
    }
    let title = normalize_stored_title(&input.title).map_err(PersistenceError::permanent)?;
    let mut document = read_or_initialize_document_record(
        &graph_dir,
        &input.graph_id,
        &input.document_id,
        &title,
    )?;
    record_crdt_phase(
        &app,
        trace_operation_id.as_deref(),
        "rustLoadDocumentRecordMs",
        load_started.elapsed(),
    );
    document.title = title;
    document.revision = next_revision(document.revision, input.expected_revision)?;
    document.body = input.body;
    document.schema_version = DOCUMENT_SCHEMA_VERSION;
    document.tiptap_xml = input.tiptap_xml.unwrap_or_default();
    document.tiptap_json = input.tiptap_json;
    // Sticky kind (unit G3): a kind is declared at creation and never changes
    // (interfaces.md §A), so a save that carries one records it and a
    // metadata-only save that omits it must not erase it.
    if let Some(kind) = input.document_kind {
        document.document_kind = Some(kind);
    }
    document.ydoc_update_base64 = input.ydoc_update_base64.unwrap_or_default();
    document.ydoc_state_path = crate::storage::graph_relative_path(
        &graph_dir,
        &document_ydoc_state_path(&graph_dir, &document.document_id),
    );
    // Where the graph is now, relative to its folder: an absolute path an
    // older engine wrote is replaced on the first save.
    if let Ok(dir) = document_dir(&graph_dir, &document.document_id) {
        document.local_path = crate::storage::graph_relative_path(&graph_dir, &dir);
    }
    document.tree = input.tree;
    document.blocks = input.blocks.unwrap_or_default();
    let tree_triples = document_tree_triples(&document);
    document.rdf_triple_count = tree_triples.len();
    document.updated_at = timestamp();

    let write_started = Instant::now();
    if write_authority {
        write_document_record(&graph_dir, &document)?;
    } else {
        write_document_projection_record(&graph_dir, &document)?;
    }
    record_crdt_phase(
        &app,
        trace_operation_id.as_deref(),
        "rustWriteDocumentFilesMs",
        write_started.elapsed(),
    );
    let materialize_started = Instant::now();
    ensure_document_persistence_tail_with_tombstone_fence(
        &graph_dir,
        &document,
        expected_deletion_id,
    )?;
    record_crdt_phase(
        &app,
        trace_operation_id.as_deref(),
        "rustPersistDocumentTailMs",
        materialize_started.elapsed(),
    );

    Ok(document)
}

/// A2 item 9 — idempotency-aware revision increment.
///
/// Returns the next revision value or an error on unrelated mismatch.
///
/// | `expected_revision` | `current` vs `expected` | outcome                          |
/// |---------------------|-------------------------|----------------------------------|
/// | `None`              | any                     | `current + 1` (unconditional)    |
/// | `Some(e)`           | `current == e`          | `current + 1` (normal write)     |
/// | `Some(e)`           | `current == e + 1`      | `current` (already-applied replay) |
/// | `Some(e)`           | anything else           | `Err` (conflict)                 |
pub(crate) fn next_revision(
    current: u64,
    expected_revision: Option<u64>,
) -> Result<u64, PersistenceError> {
    match expected_revision {
        None => Ok(current.saturating_add(1)),
        Some(expected) if current == expected => Ok(current.saturating_add(1)),
        Some(expected) if current == expected.saturating_add(1) => Ok(current),
        Some(expected) => Err(PersistenceError::permanent(format!(
            "revision conflict: expected {expected}, actual {current}"
        ))),
    }
}

fn read_or_initialize_document_record(
    graph_dir: &Path,
    graph_id: &str,
    document_id: &str,
    title: &str,
) -> Result<DocumentRecord, PersistenceError> {
    let document_dir = document_dir(graph_dir, document_id).map_err(PersistenceError::permanent)?;
    if document_dir.join("document.json").is_file() {
        return read_json::<DocumentRecord>(&document_dir.join("document.json"))
            .map_err(Into::into);
    }

    ensure_document_dirs(graph_dir, document_id).map_err(PersistenceError::transient)?;
    let now = timestamp();
    Ok(DocumentRecord {
        document_id: document_id.to_string(),
        graph_id: graph_id.to_string(),
        title: title.to_string(),
        revision: 0,
        body: String::new(),
        origin: LOCAL_GRAPH_ORIGIN.to_string(),
        provider_id: LOCAL_PROVIDER_ID.to_string(),
        local_path: crate::storage::graph_relative_path(graph_dir, &document_dir),
        rdf_subject: document_subject(document_id),
        created_at: now.clone(),
        updated_at: now,
        capabilities: vec![
            "document.local.read".to_string(),
            "document.local.write".to_string(),
            "document.local.materialize.rdf".to_string(),
            "document.local.ydoc".to_string(),
            "document.local.tiptap-tree".to_string(),
        ],
        schema_version: DOCUMENT_SCHEMA_VERSION,
        tiptap_xml: String::new(),
        tiptap_json: None,
        ydoc_update_base64: String::new(),
        ydoc_state_path: display_path(&document_ydoc_state_path(graph_dir, document_id)),
        tree: None,
        blocks: Vec::new(),
        rdf_triple_count: 0,
        document_kind: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    fn temp_graph_dir(prefix: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()))
    }

    #[test]
    fn read_or_initialize_document_record_bootstraps_missing_manifest() {
        let graph_dir = temp_graph_dir("sophia-save-document-bootstrap");
        let document_id = "doc-bootstrap";

        let record =
            read_or_initialize_document_record(&graph_dir, "graph-a", document_id, "Draft")
                .expect("bootstrap document record");

        assert_eq!(record.document_id, document_id);
        assert_eq!(record.graph_id, "graph-a");
        assert_eq!(record.title, "Draft");
        assert_eq!(record.revision, 0);
        assert!(graph_dir.join("documents/doc-bootstrap").is_dir());
        assert!(graph_dir.join("ydocs/documents/doc-bootstrap").is_dir());
        fs::remove_dir_all(graph_dir).unwrap();
    }

    // --- A2 item 9: next_revision tests ---

    /// Normal write: expected_revision matches current → increment.
    #[test]
    fn revision_increments_when_expected_revision_matches() {
        assert_eq!(next_revision(3, Some(3)).unwrap(), 4);
        // Also works at 0 (new document).
        assert_eq!(next_revision(0, Some(0)).unwrap(), 1);
    }

    /// Replay: current is already ahead-by-one → treat as already-applied,
    /// return current unchanged.
    #[test]
    fn revision_skips_increment_on_replay_when_expected_plus_one() {
        assert_eq!(next_revision(4, Some(3)).unwrap(), 4);
        assert_eq!(next_revision(1, Some(0)).unwrap(), 1);
    }

    /// Unrelated mismatch (current differs by more than one from expected) →
    /// conflict error.
    #[test]
    fn revision_returns_conflict_on_unrelated_mismatch() {
        let err = next_revision(5, Some(3)).unwrap_err();
        assert!(
            err.contains("conflict"),
            "expected conflict in error message, got: {err}"
        );
        // Also errors when current is behind expected.
        let err2 = next_revision(2, Some(5)).unwrap_err();
        assert!(err2.contains("conflict"), "expected conflict, got: {err2}");
    }

    /// Backward-compat: absent expected_revision → unconditional increment.
    #[test]
    fn revision_increments_unconditionally_when_expected_revision_absent() {
        assert_eq!(next_revision(0, None).unwrap(), 1);
        assert_eq!(next_revision(99, None).unwrap(), 100);
        // Saturating at u64::MAX.
        assert_eq!(next_revision(u64::MAX, None).unwrap(), u64::MAX);
    }

    #[test]
    fn workspace_snapshot_content_unchanged_ignores_volatile_and_catches_real_change() {
        let dir = temp_graph_dir("sophia-ws-snap-cmp");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("workspace.snapshot.json");
        let snap = serde_json::json!({
            "materializedAt": 1000,
            "counts": {"documents": 1},
            "documents": [{"id": "a", "title": "A"}],
            "folders": [],
            "wires": [],
        });

        // Missing prior snapshot → treated as changed (first save does the work).
        assert!(!workspace_snapshot_content_unchanged(&path, &snap));

        write_json(&path, &snap).unwrap();
        // Byte-identical re-save → unchanged.
        assert!(workspace_snapshot_content_unchanged(&path, &snap));
        // THE REGRESSION: only materializedAt/counts differ (what happens on
        // every real save) → still unchanged, so the seed does not restale.
        let volatile_only = serde_json::json!({
            "materializedAt": 9999,
            "counts": {"documents": 1},
            "documents": [{"id": "a", "title": "A"}],
            "folders": [],
            "wires": [],
        });
        assert!(workspace_snapshot_content_unchanged(&path, &volatile_only));
        // Object key reordering is not a change (semantic compare, not textual).
        let reordered = serde_json::json!({
            "wires": [],
            "materializedAt": 1000,
            "folders": [],
            "counts": {"documents": 1},
            "documents": [{"title": "A", "id": "a"}],
        });
        assert!(workspace_snapshot_content_unchanged(&path, &reordered));
        // A real content difference → changed, even with identical volatiles.
        let changed = serde_json::json!({
            "materializedAt": 1000,
            "counts": {"documents": 1},
            "documents": [{"id": "a", "title": "A"}, {"id": "b", "title": "B"}],
            "folders": [],
            "wires": [],
        });
        assert!(!workspace_snapshot_content_unchanged(&path, &changed));

        fs::remove_dir_all(dir).unwrap();
    }

    /// The revision-churn regression guard: an identical workspace re-save (what
    /// the UI does on every session join) must NOT bump content_revision — that
    /// bump is what staled the rdf-seed marker and time-travel index every
    /// launch and made the imported graph fail to load. A real change must
    /// still bump. Real engine, real graph, real save path.
    #[test]
    fn identical_workspace_resave_does_not_bump_content_revision() {
        let _serial = crate::tauri_runtime::profile_env_serial()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let profile = std::env::temp_dir().join(format!("garden-ws-noop-{nanos}"));
        std::env::set_var("GARDEN_PROFILE_DIR", &profile);

        let result = std::panic::catch_unwind(|| {
            let app = crate::tauri_runtime::build_mock_app_for_tests(true);
            let graph_id = "ws-noop-graph";
            crate::graph_service::create_graph_service(
                &app,
                crate::graph_service::CreateGraphInput {
                    title: "Workspace No-Op".to_string(),
                    graph_id: Some(graph_id.to_string()),
                    description: None,
                    operation_id: None,
                },
            )
            .expect("create graph");
            let graph_dir = existing_graph_dir(&app, graph_id).expect("graph dir");

            let save = |snapshot: serde_json::Value| {
                save_workspace_with_lease(
                    app.clone(),
                    SaveWorkspaceInput {
                        graph_id: graph_id.to_string(),
                        ydoc_update_base64: String::new(),
                        snapshot: Some(snapshot),
                        trace_operation_id: None,
                    },
                )
                .expect("save workspace");
            };
            let revision = || {
                read_json::<GraphRecord>(&graph_dir.join("graph.json"))
                    .expect("graph record")
                    .content_revision
            };

            // Snapshots carry a fresh materializedAt on every save, exactly as
            // the real UI does — the no-op detection must see past it.
            let snapshot = |materialized_at: u64, docs: serde_json::Value| {
                serde_json::json!({
                    "materializedAt": materialized_at,
                    "documents": docs,
                    "folders": [],
                    "wires": [],
                })
            };
            let one_doc = || serde_json::json!([{"id": "d1", "title": "One"}]);

            save(snapshot(1000, one_doc()));
            let r1 = revision();
            assert!(r1.is_some(), "first save establishes a content revision");

            // Session-join re-save: identical content, NEW materializedAt →
            // must not move the revision (this is the launch-churn regression).
            save(snapshot(2000, one_doc()));
            assert_eq!(
                r1,
                revision(),
                "content-identical re-save must not bump content_revision despite a new materializedAt"
            );

            // A genuine content change must bump it.
            save(snapshot(
                3000,
                serde_json::json!([
                    {"id": "d1", "title": "One"},
                    {"id": "d2", "title": "Two"},
                ]),
            ));
            assert_ne!(
                r1,
                revision(),
                "a changed workspace must bump content_revision"
            );
        });

        std::env::remove_var("GARDEN_PROFILE_DIR");
        let _ = std::fs::remove_dir_all(&profile);
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }
}

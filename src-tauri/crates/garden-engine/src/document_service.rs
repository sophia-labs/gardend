use crate::app_error::PersistenceError;
use crate::app_runtime::AppHandle;
pub use crate::document_delete_service::delete_document;
pub use crate::document_persistence_service::{
    save_document, save_document_ydoc_state, save_workspace, save_workspace_ydoc_state,
};
pub use crate::document_record_store::{
    read_document_record, read_document_record_cold, read_graph_document_summaries,
    read_graph_documents_cold, read_workspace_record, write_document_record,
};
pub use crate::document_types::{
    BlockSnapshot, CreateDocumentInput, DocumentRecord, InlineMarkSnapshot, SaveDocumentInput,
    SaveDocumentYDocStateInput, SaveWorkspaceYDocStateInput, TreeNodeSnapshot, WorkspaceRecord,
};
#[cfg(any(test, feature = "test-support"))]
pub(super) use crate::document_types::{DocumentTreeSnapshot, TreeNodeAttributes};
use crate::{
    clock::timestamp,
    document_persistence_service::ensure_document_persistence_tail,
    document_sidecar_store::empty_ydoc_update_base64,
    ids::{make_document_id, normalize_title, validate_local_id},
    paths::{
        document_dir, document_ydoc_state_path, documents_dir, ensure_document_dirs,
        existing_document_dir, existing_graph_dir,
    },
    rdf::document_subject,
    restore_guard::require_no_active_restore,
    runtime_config::{DOCUMENT_SCHEMA_VERSION, LOCAL_GRAPH_ORIGIN, LOCAL_PROVIDER_ID},
    storage::create_dir_all,
};
use std::{fs, path::PathBuf};

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn list_documents(app: AppHandle, graph_id: String) -> Result<Vec<DocumentRecord>, String> {
    list_documents_with(app, graph_id, read_document_record)
}

/// [`list_documents`] without the Y.Doc history: each record comes from the
/// cold reader (content projection only; no sidecar read, no base64). For
/// callers that count, list or preview (`quick_orient`, `context_bundle`) and
/// would drop the update payload. The hydrating walk is O(all histories).
pub fn list_documents_cold(
    app: AppHandle,
    graph_id: String,
) -> Result<Vec<DocumentRecord>, String> {
    list_documents_with(app, graph_id, read_document_record_cold)
}

fn list_documents_with(
    app: AppHandle,
    graph_id: String,
    read_record: fn(&std::path::Path, &std::path::Path) -> Result<DocumentRecord, String>,
) -> Result<Vec<DocumentRecord>, String> {
    let graph_dir = existing_graph_dir(&app, &graph_id)?;
    list_records(&graph_dir, read_record)
}

fn visible_manifest(
    graph_dir: &std::path::Path,
    entry: &fs::DirEntry,
) -> Result<Option<(String, PathBuf)>, String> {
    let manifest_path = entry.path().join("document.json");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    let Some(document_id) = entry.file_name().to_str().map(str::to_string) else {
        return Ok(None);
    };
    if crate::document_tombstone_store::document_is_tombstoned(graph_dir, &document_id)?
        || crate::document_trash_service::document_is_trashed(graph_dir, &document_id)
    {
        return Ok(None);
    }
    Ok(Some((document_id, manifest_path)))
}

fn list_records(
    graph_dir: &std::path::Path,
    read_record: fn(&std::path::Path, &std::path::Path) -> Result<DocumentRecord, String>,
) -> Result<Vec<DocumentRecord>, String> {
    let documents_dir = documents_dir(graph_dir);
    create_dir_all(&documents_dir)?;

    let mut documents = Vec::new();
    let entries =
        fs::read_dir(&documents_dir).map_err(|error| format!("read documents dir: {error}"))?;

    for entry in entries {
        let entry = entry.map_err(|error| format!("read document entry: {error}"))?;
        if let Some((_, path)) = visible_manifest(graph_dir, &entry)? {
            documents.push(read_record(graph_dir, &path)?);
        }
    }

    documents.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    Ok(documents)
}

/// The loopback endpoint promises complete records, including all Y.Doc
/// updates. Called by a blocking worker under the loopback listing permit.
/// Synchronous persistence callers keep their ordinary sequential walk.
pub fn list_documents_loopback(
    app: AppHandle,
    graph_id: String,
) -> Result<Vec<DocumentRecord>, String> {
    let graph_dir = existing_graph_dir(&app, &graph_id)?;
    if let Ok(workers) = std::thread::available_parallelism() {
        if workers.get() >= 2 {
            if let Some(documents) = read_listing_parts(&graph_dir, &graph_id, workers.get().min(4))
            {
                return Ok(documents);
            }
        }
    }
    // A legacy backfill may write, so revalidate after the parallel walk.
    list_documents(app, graph_id)
}

// Each worker only reads. If an old manifest needs a sidecar backfill or a
// read cannot be validated, defer to the ordered reader for the entire walk.
fn read_listing_parts(
    graph_dir: &std::path::Path,
    graph_id: &str,
    workers: usize,
) -> Option<Vec<DocumentRecord>> {
    use crate::document_record_store::{read_document_record_for_identity, SidecarBackfill};
    let entries = fs::read_dir(documents_dir(graph_dir))
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if entries.len() < 32 {
        return None;
    }
    let read = |entries: &[fs::DirEntry]| -> Option<Vec<DocumentRecord>> {
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some((id, path)) = visible_manifest(graph_dir, entry).ok()? else {
                continue;
            };
            let record = read_document_record_for_identity(
                graph_dir,
                &path,
                graph_id,
                &id,
                SidecarBackfill::ReadOnly,
            )
            .ok()??;
            if !document_ydoc_state_path(graph_dir, &id).is_file() {
                return None;
            }
            out.push(record);
        }
        Some(out)
    };
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for chunk in entries.chunks(entries.len().div_ceil(workers)) {
            handles.push(
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || read(chunk))
                    .ok()?,
            );
        }
        let mut out = Vec::with_capacity(entries.len());
        // Join in directory order. The stable sort must preserve tied dates.
        for handle in handles {
            out.extend(handle.join().expect("document reader failed")?);
        }
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Some(out)
    })
}

#[test]
fn listing_parts_preserve_payload_order_visibility_and_legacy_backfill() {
    use crate::document_tombstone_store::write_document_tombstone_for_operation;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for n in 0..36 {
        let id = format!("note-{n}");
        let (folder, _) = ensure_document_dirs(root, &id).unwrap();
        let record = serde_json::json!({
            "documentId": id, "graphId": "test", "title": id,
            "body": "A test note", "origin": "local", "providerId": "local",
            "localPath": ".", "rdfSubject": "urn:note",
            "createdAt":"0", "updatedAt": (n % 5).to_string(),
            "capabilities": [], "ydocUpdateBase64": "AQI="
        });
        fs::write(folder.join("document.json"), record.to_string()).unwrap();
        fs::write(document_ydoc_state_path(root, &id), [3, 4]).unwrap();
    }
    fs::write(documents_dir(root).join("note-3/trash.json"), "{}").unwrap();
    write_document_tombstone_for_operation(root, "note-9", Some("test")).unwrap();
    let expected = list_records(root, read_document_record).unwrap();
    assert_eq!(expected.len(), 34);
    assert!(expected.iter().all(|d| d.ydoc_update_base64 == "AwQ="));
    for workers in 2..=4 {
        let records = read_listing_parts(root, "test", workers).unwrap();
        assert_eq!(
            serde_json::to_value(records).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }
    assert!(read_listing_parts(root, "wrong-graph", 2).is_none());
    let missing = document_ydoc_state_path(root, "note-1");
    fs::remove_file(&missing).unwrap();
    assert!(read_listing_parts(root, "test", 2).is_none());
    assert!(!missing.exists());
    list_records(root, read_document_record).unwrap();
    assert_eq!(fs::read(missing).unwrap(), [1, 2]);
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn create_document(
    app: AppHandle,
    input: CreateDocumentInput,
) -> Result<DocumentRecord, String> {
    let _lease =
        crate::crdt_engine::persistence_coordinator::acquire_hot_write_blocking_if_managed(
            &app,
            &input.graph_id,
        )?;
    create_document_with_lease(app, input).map_err(Into::into)
}

/// Non-reentrant create body for queue/import handlers that already hold the
/// graph persistence lease.
/// The refusals `create_document_with_lease` makes of a caller's document id,
/// for a queued operation to make before its first durable write: an id that
/// is not a local id, a deleted document's id. A refusal after that write is
/// kept as a tail to retry (right for a disk or a lease that comes back), so
/// one that can never pass held the operation, and every later write to the
/// graph behind it, forever. A tombstone read that fails is not a refusal: the
/// create reads it again, and a failure there is retried.
pub fn refuse_uncreatable_document_id(
    graph_dir: &std::path::Path,
    document_id: &str,
) -> Result<(), String> {
    validate_local_id(document_id, "document_id")?;
    if matches!(
        crate::document_tombstone_store::document_is_tombstoned(graph_dir, document_id),
        Ok(true)
    ) {
        return Err(format!(
            "document tombstoned: {document_id}; a deleted document is not created again (create a new document)"
        ));
    }
    Ok(())
}

pub fn create_document_with_lease(
    app: AppHandle,
    input: CreateDocumentInput,
) -> Result<DocumentRecord, PersistenceError> {
    let title = normalize_title(&input.title).map_err(PersistenceError::permanent)?;
    create_document_record_with_lease(app, input, title)
}

/// Archive-only entry: exact bounded stored title, explicit destination ID.
/// This changes no authority/deletion/existence fences or public create policy.
pub fn create_imported_document_with_lease(
    app: AppHandle,
    input: CreateDocumentInput,
) -> Result<DocumentRecord, PersistenceError> {
    let title =
        crate::ids::normalize_stored_title(&input.title).map_err(PersistenceError::permanent)?;
    if title != input.title || input.document_id.is_none() {
        return Err(PersistenceError::permanent(
            "imported document requires exact title and explicit identity",
        ));
    }
    create_document_record_with_lease(app, input, title)
}

fn create_document_record_with_lease(
    app: AppHandle,
    input: CreateDocumentInput,
    title: String,
) -> Result<DocumentRecord, PersistenceError> {
    let _durability_guard = crate::cell_durability::write_guard();
    require_no_active_restore(&app, &input.graph_id).map_err(PersistenceError::transient)?;
    let graph_dir =
        existing_graph_dir(&app, &input.graph_id).map_err(PersistenceError::permanent)?;
    let document_id = match input.document_id {
        Some(document_id) => {
            validate_local_id(&document_id, "document_id").map_err(PersistenceError::permanent)?;
            document_id
        }
        None => make_document_id(&title),
    };
    let document_dir =
        document_dir(&graph_dir, &document_id).map_err(PersistenceError::permanent)?;
    let now = timestamp();
    crate::document_body_availability::require_available(&graph_dir, &document_id)
        .map_err(PersistenceError::permanent)?;

    if crate::document_tombstone_store::document_is_tombstoned(&graph_dir, &document_id)
        .map_err(PersistenceError::transient)?
    {
        return Err(PersistenceError::permanent(format!(
            "document tombstoned: {document_id}; a deleted document is not created again (create a new document)"
        )));
    }

    if document_dir.join("document.json").is_file() {
        let document = crate::document_record_store::read_document_record_classified(
            &graph_dir,
            &document_dir.join("document.json"),
        )?;
        ensure_document_persistence_tail(&graph_dir, &document)?;
        return Ok(document);
    }

    ensure_document_dirs(&graph_dir, &document_id).map_err(PersistenceError::transient)?;

    let ydoc_state_path = crate::storage::graph_relative_path(
        &graph_dir,
        &document_ydoc_state_path(&graph_dir, &document_id),
    );
    let document = DocumentRecord {
        document_id: document_id.clone(),
        graph_id: input.graph_id,
        title,
        revision: 0,
        body: String::new(),
        origin: LOCAL_GRAPH_ORIGIN.to_string(),
        provider_id: LOCAL_PROVIDER_ID.to_string(),
        local_path: crate::storage::graph_relative_path(&graph_dir, &document_dir),
        rdf_subject: document_subject(&document_id),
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
        ydoc_update_base64: empty_ydoc_update_base64(),
        ydoc_state_path,
        tree: None,
        blocks: Vec::new(),
        rdf_triple_count: 0,
        document_kind: None,
    };

    write_document_record(&graph_dir, &document)?;
    ensure_document_persistence_tail(&graph_dir, &document)?;

    Ok(document)
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn read_document(
    app: AppHandle,
    graph_id: String,
    document_id: String,
) -> Result<DocumentRecord, String> {
    let (graph_dir, document_dir) = document_read_paths(&app, &graph_id, &document_id, false)?;
    read_document_record(&graph_dir, &document_dir.join("document.json"))
}

/// Hydrating read for a caller that already owns the graph persistence lease.
///
/// The distinction matters only on headless ghost self-heal: the ordinary
/// authoring read acquires the graph lease before healing, while this variant
/// must call the non-reentrant healing body.
pub fn read_document_with_lease(
    app: AppHandle,
    graph_id: String,
    document_id: String,
) -> Result<DocumentRecord, String> {
    let (graph_dir, document_dir) = document_read_paths(&app, &graph_id, &document_id, true)?;
    read_document_record(&graph_dir, &document_dir.join("document.json"))
}

/// COLD single-document read: identical route checks, tombstone fence, and
/// headless ghost self-heal as [`read_document`], but the record comes back
/// via `read_document_record_cold` — content projection only, NO Y.Doc
/// history hydration. This is the read for consumers that never decode or
/// forward the update payload (document-history snapshot capture, and any
/// future projection-only reader); on fat documents the hydrating read costs
/// O(full rewrite history) per call for bytes those callers immediately drop.
pub fn read_document_cold(
    app: AppHandle,
    graph_id: String,
    document_id: String,
) -> Result<DocumentRecord, String> {
    read_document_cold_inner(app, graph_id, document_id, false)
}

/// Cold read for a caller that already owns the graph persistence lease.
pub fn read_document_cold_with_lease(
    app: AppHandle,
    graph_id: String,
    document_id: String,
) -> Result<DocumentRecord, String> {
    read_document_cold_inner(app, graph_id, document_id, true)
}

fn read_document_cold_inner(
    app: AppHandle,
    graph_id: String,
    document_id: String,
    graph_lease_held: bool,
) -> Result<DocumentRecord, String> {
    let (graph_dir, document_dir) =
        document_read_paths(&app, &graph_id, &document_id, graph_lease_held)?;
    read_document_record_cold(&graph_dir, &document_dir.join("document.json"))
}

fn document_read_paths(
    app: &AppHandle,
    graph_id: &str,
    document_id: &str,
    graph_lease_held: bool,
) -> Result<(PathBuf, PathBuf), String> {
    #[cfg(any(not(feature = "headless"), feature = "desktop"))]
    let _ = graph_lease_held;
    let graph_dir = existing_graph_dir(app, graph_id)?;
    crate::document_tombstone_store::require_document_not_tombstoned(&graph_dir, document_id)?;
    let document_dir = document_dir(&graph_dir, document_id)?;
    if !document_dir.join("document.json").is_file() {
        // F8: a genuine ghost (still listed in the workspace Y.Doc but
        // missing its manifest) self-heals only in a pure headless cell with
        // self-heal enabled. Select the non-reentrant body when the caller
        // already owns the graph persistence lease.
        #[cfg(all(feature = "headless", not(feature = "desktop")))]
        if graph_lease_held {
            if !crate::runtime_config::self_heal_graphs_enabled() {
                return Err(format!("document not found: {document_id}"));
            }
            crate::document_paths::self_heal_missing_document_with_lease(
                app,
                &graph_dir,
                graph_id,
                document_id,
            )?;
        } else {
            crate::document_paths::self_heal_missing_document(
                app,
                &graph_dir,
                graph_id,
                document_id,
            )?;
        }
        #[cfg(any(not(feature = "headless"), feature = "desktop"))]
        return Err(format!("document not found: {document_id}"));
    }
    let document_dir = existing_document_dir(&graph_dir, document_id)?;
    Ok((graph_dir, document_dir))
}

#[cfg_attr(feature = "desktop", tauri::command)]
pub fn read_workspace(app: AppHandle, graph_id: String) -> Result<WorkspaceRecord, String> {
    let graph_dir = existing_graph_dir(&app, &graph_id)?;
    read_workspace_record(&graph_dir, &graph_id)
}

//! MCP `upload_artifact` (contract E2a): a local file becomes an **artifact** and its first
//! **issue**, never a document unless asked. The bytes are stored the way the Files route stores
//! them (adopted into `artifacts/{id}/original/`, registered with `workspace.putArtifact`), the
//! stored bytes are recorded as the first issue (`artifact_revisions::record_first_issue`), and a
//! file the engine reads (EPUB, XHTML, HTML, markdown, plain text) gets its text layer derived
//! and stored beside that issue (`artifact_text_layer`). `ingest: true` also submits today's
//! `document.uploadIngest` job, which makes a read-only document of the file as before.

use crate::app_runtime::AppHandle;
use crate::{
    app_error::{AppError, AppResult},
    artifact_kinds::kind_from_mime,
    files_service::{self, AdoptOutcome, MAX_LABEL_CHARS},
    ids::{local_upload_mime_type_for_filename, safe_filename, validate_local_id},
    local_crdt_jobs::{insert_and_spawn_crdt_job_for, LocalCrdtJobInput},
    local_jobs::{local_job_submit_response, LocalJobRecord, LocalJobRegistry},
    mcp_utils::{mcp_arg_bool, mcp_arg_string, mcp_graph_id_or_default},
    paths::{copy_pending_upload_file, create_pending_upload_file_writer, existing_graph_dir},
    runtime_config::LOCAL_UPLOAD_MAX_BYTES,
    storage::{display_path, remove_file_if_exists},
};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

fn mcp_artifact_upload_job_response(
    record: &LocalJobRecord,
    document_id: &str,
    graph_id: &str,
) -> Result<serde_json::Value, String> {
    let mut value = serde_json::to_value(local_job_submit_response(record))
        .map_err(|error| format!("serialize MCP artifact upload job response: {error}"))?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "jobId".to_string(),
            serde_json::Value::String(record.job_id.clone()),
        );
        object.insert(
            "documentId".to_string(),
            serde_json::Value::String(document_id.to_string()),
        );
        object.insert(
            "document_id".to_string(),
            serde_json::Value::String(document_id.to_string()),
        );
        object.insert(
            "graphId".to_string(),
            serde_json::Value::String(graph_id.to_string()),
        );
        object.insert(
            "graph_id".to_string(),
            serde_json::Value::String(graph_id.to_string()),
        );
        object.insert("accepted".to_string(), serde_json::Value::Bool(true));
        object.insert("asyncWork".to_string(), serde_json::Value::Bool(true));
    }
    Ok(value)
}

/// A Files refusal as an engine error of the same meaning.
fn files_error(error: files_service::FilesError) -> AppError {
    let message = error.message().to_string();
    match error.status().as_u16() {
        400 | 413 => AppError::validation(message),
        404 => AppError::not_found(message),
        409 => AppError::conflict(message),
        _ => AppError::internal(message),
    }
}

struct StoredUpload {
    artifact_id: String,
    mime_type: String,
    size_bytes: usize,
    sha256: String,
    label: String,
    entity: Option<Value>,
}

/// Store a copy of `source` as a new artifact, as the Files route does: stage a copy (the
/// caller's file is only read), hash the copy, adopt it, register the workspace entry.
async fn store_artifact(
    app: &AppHandle,
    graph_id: &str,
    source: &Path,
    filename: &str,
    mime_type: &str,
    parent_id: Option<&str>,
    label: Option<String>,
) -> AppResult<StoredUpload> {
    let graph_dir = existing_graph_dir(app, graph_id).map_err(AppError::not_found)?;
    if let Some(parent) = parent_id {
        if validate_local_id(parent, "parentId").is_err()
            || !files_service::artifacts_folder_exists(app, graph_id, parent)
                .map_err(files_error)?
        {
            return Err(AppError::not_found(format!(
                "parentId: no folder {parent} in graph {graph_id}"
            )));
        }
    }
    let label = label.unwrap_or_else(|| filename.to_string());
    if label.chars().count() > MAX_LABEL_CHARS {
        return Err(AppError::validation(format!(
            "label is longer than {MAX_LABEL_CHARS} characters"
        )));
    }
    let staged = copy_pending_upload_file(&graph_dir, source).map_err(AppError::storage)?;
    let artifact_id = format!("file-{}", Uuid::new_v4().simple());
    let adopted = files_service::hash_file(&staged)
        .map_err(AppError::storage)
        .and_then(|(size_bytes, sha256)| {
            let outcome = files_service::adopt_uploaded_file(
                app,
                graph_id,
                &artifact_id,
                filename,
                mime_type,
                &staged,
                size_bytes as usize,
                &sha256,
            )
            .map_err(files_error)?;
            let manifest = match outcome {
                AdoptOutcome::Adopted(manifest) | AdoptOutcome::Replayed(manifest) => manifest,
            };
            Ok((manifest, sha256))
        });
    // Adopted or not, the staged copy is no longer needed.
    if let Err(error) = remove_file_if_exists(&staged) {
        tracing::warn!(path = %display_path(&staged), error = %error.message_ref(), "could not remove a staged upload");
    }
    let (manifest, sha256) = adopted?;
    let payload = json!({
        "artifactId": artifact_id,
        "id": artifact_id,
        "label": label,
        "parentId": parent_id,
        "originalFilename": filename,
        "mimeType": manifest.mime_type,
        "sizeBytes": manifest.size_bytes,
        "fileType": crate::crdt_engine::workspace_ops::artifact_file_type(filename),
        "status": "ready",
        "storageKey": format!("local://artifacts/{artifact_id}/original/{}", manifest.filename),
    });
    files_service::enqueue_workspace_operation(
        app,
        "workspace.putArtifact",
        graph_id,
        &artifact_id,
        payload,
    )
    .await
    .map_err(AppError::validation)?;
    files_service::flush_projection(app, graph_id)
        .await
        .map_err(files_error)?;
    let entity = files_service::find_artifact_entity(app, graph_id, &artifact_id)
        .map_err(files_error)?
        .map(|entity| files_service::artifact_value(&entity, graph_id));
    Ok(StoredUpload {
        artifact_id,
        mime_type: manifest.mime_type,
        size_bytes: manifest.size_bytes,
        sha256,
        label,
        entity,
    })
}

/// MCP `upload_artifact {graphId?, file_path, label?, parentId?, ingest?}`.
pub(super) async fn mcp_local_upload_artifact(
    app: AppHandle,
    jobs: Arc<LocalJobRegistry>,
    arguments: &serde_json::Value,
) -> AppResult<serde_json::Value> {
    let graph_id = mcp_graph_id_or_default(&app, arguments).map_err(AppError::validation)?;
    let file_path = mcp_arg_string(arguments, &["file_path", "filePath"])
        .ok_or_else(|| AppError::validation("file_path is required"))?;
    if arguments
        .get("ingest")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(AppError::validation("ingest must be true or false"));
    }
    let ingest = mcp_arg_bool(arguments, &["ingest"], false);
    let path = PathBuf::from(&file_path);
    let metadata = fs::metadata(&path).map_err(|error| {
        AppError::validation(format!("read upload file metadata {file_path}: {error}"))
    })?;
    if !metadata.is_file() {
        return Err(AppError::validation(format!(
            "upload path is not a file: {file_path}"
        )));
    }
    if metadata.len() > LOCAL_UPLOAD_MAX_BYTES as u64 {
        return Err(AppError::validation(format!(
            "File too large. Maximum size: {}MB",
            LOCAL_UPLOAD_MAX_BYTES / (1024 * 1024)
        )));
    }
    if metadata.len() == 0 {
        return Err(AppError::validation("Empty file uploaded"));
    }
    let filename = path
        .file_name()
        .and_then(|value| value.to_str())
        .map(safe_filename)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unnamed".to_string());
    let parent_id = mcp_arg_string(arguments, &["parent_id", "parentId"]);
    let label = mcp_arg_string(arguments, &["label"]);
    upload_file_as_artifact(
        app,
        jobs,
        &graph_id,
        &path,
        metadata.len(),
        filename,
        parent_id,
        label,
        ingest,
    )
    .await
}

/// The shared body of `upload_artifact` and `upload_artifact_bytes`: store `path` (only read, never
/// moved) as a new artifact and its first issue, derive its text layer, and with `ingest` submit
/// the older read-only document job.
#[allow(clippy::too_many_arguments)]
async fn upload_file_as_artifact(
    app: AppHandle,
    jobs: Arc<LocalJobRegistry>,
    graph_id: &str,
    path: &Path,
    size_bytes: u64,
    filename: String,
    parent_id: Option<String>,
    label: Option<String>,
    ingest: bool,
) -> AppResult<serde_json::Value> {
    let graph_id = graph_id.to_string();
    let mime_type = local_upload_mime_type_for_filename(&filename);

    let stored = store_artifact(
        &app,
        &graph_id,
        path,
        &filename,
        &mime_type,
        parent_id.as_deref(),
        label.clone(),
    )
    .await?;
    let artifact_id = stored.artifact_id.clone();
    let (issue, text) = {
        let (app, graph_id, artifact_id) = (app.clone(), graph_id.clone(), artifact_id.clone());
        crate::app_runtime::async_runtime::spawn_blocking(move || {
            let issue = crate::artifact_revisions::record_first_issue(
                &app,
                &graph_id,
                &artifact_id,
                Some("Uploaded".to_string()),
            )?;
            let text = crate::artifact_text_layer::issue_text(
                &app,
                &graph_id,
                &artifact_id,
                Some(&issue.revision_id),
            );
            AppResult::Ok((issue, text))
        })
        .await
        .map_err(|error| AppError::internal(format!("upload issue task failed: {error}")))??
    };
    let mut out = json!({
        "success": true,
        "graphId": graph_id,
        "graph_id": graph_id,
        "artifactId": artifact_id,
        "artifact_id": artifact_id,
        "kind": kind_from_mime(
            &stored.mime_type,
            Some(&crate::crdt_engine::workspace_ops::artifact_file_type(&filename)),
        ),
        "issue": issue.revision_id,
        "sha256": stored.sha256,
        "label": stored.label,
        "filename": filename,
        "mimeType": stored.mime_type,
        "sizeBytes": stored.size_bytes,
        "artifact": stored.entity,
    });
    match text {
        Ok(text) => out["textLayer"] = text.summary(),
        Err(error) => {
            out["textLayer"] = Value::Null;
            out["textLayerReason"] = json!(error.message_ref());
        }
    }
    if ingest {
        let job = submit_upload_ingest(
            app, jobs, &graph_id, path, &filename, &mime_type, size_bytes, parent_id, label,
        )
        .map_err(AppError::internal)?;
        out["ingest"] = job;
    }
    Ok(out)
}

/// The largest file `upload_artifact_bytes` takes, after decoding. Its bytes travel inside one
/// JSON-RPC request as base64 (a third larger), so the cap is far below the Files route's; a bigger
/// file goes to `POST /artifacts/{graph_id}/files` (multipart) instead.
pub(crate) const MCP_UPLOAD_BYTES_MAX: usize = 10 * 1024 * 1024;

/// MCP `upload_artifact_bytes {graph_id, filename, content_base64, label?, parent_id?, ingest?}`:
/// `upload_artifact` for a caller that holds the file itself (a hosted agent, any graph-bound
/// token), so it names no path on the engine's machine and stays inside its one graph. The
/// decoded bytes are staged under the graph and stored exactly as `upload_artifact` stores a file.
pub(super) async fn mcp_local_upload_artifact_bytes(
    app: AppHandle,
    jobs: Arc<LocalJobRegistry>,
    arguments: &serde_json::Value,
) -> AppResult<serde_json::Value> {
    use base64::Engine as _;

    let graph_id = mcp_graph_id_or_default(&app, arguments).map_err(AppError::validation)?;
    let filename = mcp_arg_string(arguments, &["filename"])
        .map(|value| safe_filename(&value))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::validation("filename is required"))?;
    let encoded = arguments
        .get("content_base64")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::validation("content_base64 is required"))?;
    if arguments
        .get("ingest")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(AppError::validation("ingest must be true or false"));
    }
    let ingest = mcp_arg_bool(arguments, &["ingest"], false);
    // Standard base64 with padding; line breaks and spaces (as a wrapped encoder writes them)
    // are dropped first, anything else that is not base64 is refused. An oversized payload is
    // refused before it is decoded: base64 is 4 characters for every 3 bytes.
    if encoded.len() > 2 * MCP_UPLOAD_BYTES_MAX {
        return Err(too_large_for_mcp());
    }
    let compact: String = encoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if compact.len() / 4 * 3 > MCP_UPLOAD_BYTES_MAX + 3 {
        return Err(too_large_for_mcp());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|error| AppError::validation(format!("content_base64 is not base64: {error}")))?;
    if bytes.is_empty() {
        return Err(AppError::validation("Empty file uploaded"));
    }
    if bytes.len() > MCP_UPLOAD_BYTES_MAX {
        return Err(too_large_for_mcp());
    }
    let parent_id = mcp_arg_string(arguments, &["parent_id", "parentId"]);
    let label = mcp_arg_string(arguments, &["label"]);

    let graph_dir = existing_graph_dir(&app, &graph_id).map_err(AppError::not_found)?;
    let mut writer = create_pending_upload_file_writer(&graph_dir).map_err(AppError::storage)?;
    writer
        .write_chunk(&bytes, MCP_UPLOAD_BYTES_MAX)
        .map_err(|error| AppError::storage(error.message()))?;
    let (staged, size_bytes) = writer.finish().map_err(AppError::storage)?;
    drop(bytes);
    let outcome = upload_file_as_artifact(
        app,
        jobs,
        &graph_id,
        &staged,
        size_bytes as u64,
        filename,
        parent_id,
        label,
        ingest,
    )
    .await;
    // store_artifact and the ingest job each took their own copy; this one is done.
    if let Err(error) = remove_file_if_exists(&staged) {
        tracing::warn!(path = %display_path(&staged), error = %error.message_ref(), "could not remove a staged upload");
    }
    outcome
}

fn too_large_for_mcp() -> AppError {
    AppError::validation(format!(
        "File too large for upload_artifact_bytes. Maximum size: {}MB; send a larger file to POST /artifacts/{{graph_id}}/files (multipart)",
        MCP_UPLOAD_BYTES_MAX / (1024 * 1024)
    ))
}

/// Today's ingest: a `document.uploadIngest` job that makes a read-only document of the file.
/// Its result names the document (`artifactId` there is the document id, as it always was).
#[allow(clippy::too_many_arguments)]
fn submit_upload_ingest(
    app: AppHandle,
    jobs: Arc<LocalJobRegistry>,
    graph_id: &str,
    path: &Path,
    filename: &str,
    mime_type: &str,
    size_bytes: u64,
    parent_id: Option<String>,
    label: Option<String>,
) -> Result<serde_json::Value, String> {
    let graph_id = graph_id.to_string();
    let filename = filename.to_string();
    let mime_type = mime_type.to_string();
    let graph_dir = existing_graph_dir(&app, &graph_id)?;
    let pending_original_path = copy_pending_upload_file(&graph_dir, path)?;
    let document_id = format!("doc-{}", Uuid::new_v4().simple());
    let source_file = serde_json::json!({
        "storageKey": format!(
            "local://documents/{document_id}/original/{}",
            safe_filename(&filename)
        ),
        "originalFilename": filename.clone(),
        "mimeType": mime_type.clone(),
        "sizeBytes": size_bytes,
    });
    let payload = serde_json::json!({
        "filename": filename,
        "mimeType": mime_type,
        "sizeBytes": size_bytes,
        "pendingOriginalPath": display_path(&pending_original_path),
        "parentId": parent_id,
        "label": label,
        "documentId": document_id.clone(),
        "sourceFile": source_file,
    });

    let record = insert_and_spawn_crdt_job_for(
        app,
        jobs,
        LocalCrdtJobInput {
            job_type: "mcp_artifact_upload".to_string(),
            graph_id: graph_id.clone(),
            operation_kind: "document.uploadIngest".to_string(),
            document_id: Some(document_id.clone()),
            payload,
            detail: serde_json::json!({
                "graphId": graph_id.clone(),
                "documentId": document_id.clone(),
                "filename": path.file_name().and_then(|value| value.to_str()).unwrap_or("unnamed"),
                "sizeBytes": size_bytes,
                "asyncWork": true,
                "mcpTool": "upload_artifact",
            }),
            pending_cleanup_path: Some(pending_original_path),
            running_message: "Ingesting MCP artifact upload".to_string(),
            success_message: "MCP artifact upload import complete".to_string(),
            result_mapper: Some(Box::new({
                let graph_id = graph_id.clone();
                let document_id = document_id.clone();
                move |mut value| {
                    if let Some(object) = value.as_object_mut() {
                        object.insert("success".to_string(), serde_json::Value::Bool(true));
                        object.insert(
                            "graph_id".to_string(),
                            serde_json::Value::String(graph_id.clone()),
                        );
                        object.insert("graphId".to_string(), serde_json::Value::String(graph_id));
                        object
                            .entry("artifact_id".to_string())
                            .or_insert_with(|| serde_json::Value::String(document_id.clone()));
                        object
                            .entry("artifactId".to_string())
                            .or_insert_with(|| serde_json::Value::String(document_id));
                        object.insert("auto_ingested".to_string(), serde_json::Value::Bool(true));
                        object.insert("autoIngested".to_string(), serde_json::Value::Bool(true));
                        return Ok(value);
                    }
                    Ok(serde_json::json!({
                        "success": true,
                        "graph_id": graph_id.clone(),
                        "graphId": graph_id,
                        "artifact_id": document_id.clone(),
                        "artifactId": document_id,
                        "auto_ingested": true,
                        "autoIngested": true,
                        "value": value,
                    }))
                }
            })),
        },
    )?;

    mcp_artifact_upload_job_response(&record, &document_id, &graph_id)
}

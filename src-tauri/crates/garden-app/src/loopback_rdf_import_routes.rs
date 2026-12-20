use crate::{
    clock::epoch_millis,
    loopback_http::{loopback_app_error, loopback_error, require_loopback_scope},
    loopback_import_job_response::import_job_accepted_response,
    loopback_state::LoopbackState,
    multipart_pending_upload::stream_field_to_pending_upload,
    paths::{cleanup_pending_upload_file, existing_graph_dir},
    rdf_import_service::{detect_rdf_import_mime, import_rdf_into_graph},
    rdf_service::RdfLoadOptions,
    runtime_config::LOCAL_UPLOAD_MAX_BYTES,
    storage::read_bytes,
};
use axum::{
    extract::{Multipart, Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use std::{path::PathBuf, sync::Arc};

// A trailing field can refuse the import, or the client can disconnect
// while that field is read. Keep the completed file owned until its bytes
// have been copied, and remove it on every error and cancellation path.
struct StagedRdf(PathBuf);

impl Drop for StagedRdf {
    fn drop(&mut self) {
        cleanup_pending_upload_file(&self.0);
    }
}

pub(super) async fn loopback_hosted_import_rdf(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    AxumPath(graph_id): AxumPath<String>,
    mut multipart: Multipart,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, "rdf.load") {
        return response;
    }
    let graph_dir = match existing_graph_dir(&state.app, &graph_id) {
        Ok(graph_dir) => graph_dir,
        Err(error) => return loopback_error(StatusCode::NOT_FOUND, &error),
    };

    let mut filename: Option<String> = None;
    let mut format_override: Option<String> = None;
    let mut preserve = None;
    let mut strict = None;
    let mut staged = None;
    let mut size_bytes: usize = 0;

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => {
                return loopback_error(
                    StatusCode::BAD_REQUEST,
                    &format!("invalid multipart import: {error}"),
                )
            }
        };

        let name = field.name().map(str::to_string).unwrap_or_default();
        if name == "file" {
            let field_filename = field
                .file_name()
                .map(str::to_string)
                .unwrap_or_else(|| "import.rdf".to_string());
            let upload = match stream_field_to_pending_upload(
                &graph_dir,
                field,
                LOCAL_UPLOAD_MAX_BYTES,
                "failed to read RDF import file",
            )
            .await
            {
                Ok(upload) => upload,
                Err(error) => return loopback_error(error.status, &error.message),
            };
            staged = Some(StagedRdf(upload.path));
            filename = Some(field_filename);
            size_bytes = upload.bytes_written;
            continue;
        }

        let text = match field.text().await {
            Ok(value) => value.trim().to_string(),
            Err(error) => {
                return loopback_error(
                    StatusCode::BAD_REQUEST,
                    &format!("failed to read multipart field {name}: {error}"),
                )
            }
        };
        let field_option = match name.as_str() {
            "preserveGraphs" => Some(&mut preserve),
            "rejectNormalizedLiterals" => Some(&mut strict),
            _ => None,
        };
        if let Some(slot) = field_option {
            let value = text.parse::<bool>().ok();
            if slot.is_some() || value.is_none() {
                return loopback_error(
                    StatusCode::BAD_REQUEST,
                    &format!("expected one true or false for {name}"),
                );
            }
            *slot = value;
            continue;
        }
        if text.is_empty() {
            continue;
        }
        if name == "format" {
            format_override = Some(text);
        }
    }

    let options = RdfLoadOptions {
        preserve_graphs: preserve.unwrap_or(false),
        reject_normalized_literals: strict.unwrap_or(false),
    };
    let Some(file) = staged else {
        return loopback_error(StatusCode::BAD_REQUEST, "missing multipart file field");
    };
    if size_bytes == 0 {
        return loopback_error(StatusCode::BAD_REQUEST, "Empty file uploaded");
    }
    let filename = filename.unwrap_or_else(|| "import.rdf".to_string());
    let mime_type = match detect_rdf_import_mime(&filename, format_override) {
        Ok(mime_type) => mime_type,
        Err(error) => {
            return loopback_error(StatusCode::BAD_REQUEST, &error);
        }
    };
    let bytes = match read_bytes(&file.0) {
        Ok(bytes) => bytes,
        Err(error) => {
            return loopback_app_error(error);
        }
    };

    drop(file);
    let started_at_ms = epoch_millis();
    // Recorded in the source ledger on a graph under source authority
    // (`source_sync::record_authored_write`); unchanged elsewhere.
    let writer = state.app.clone();
    let import_graph_id = graph_id.clone();
    let result = crate::source_sync::record_authored_write(
        &state.app,
        &graph_id,
        "rdfImport",
        crate::source_sync::AuthoredScope::UserGraphs,
        async {
            import_rdf_into_graph(writer, import_graph_id, filename, mime_type, bytes, options)
        },
    )
    .await;
    let record = match state.jobs.insert_finished(
        "import_rdf",
        Some(graph_id),
        started_at_ms,
        result,
        "application/json",
    ) {
        Ok(record) => record,
        Err(error) => return loopback_app_error(error),
    };
    import_job_accepted_response(&record)
}

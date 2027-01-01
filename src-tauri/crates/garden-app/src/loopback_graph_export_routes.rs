use crate::{
    clock::epoch_millis,
    graph_archive_export::{
        export_graph_archive, GraphArchiveExport, GraphArchiveExportError, ARCHIVE_MEDIA_TYPE,
    },
    ids::content_disposition_filename,
    local_jobs::local_job_submit_response,
    loopback_graph_inputs::GraphExportInput,
    loopback_http::{loopback_app_error, loopback_error, require_loopback_scopes},
    loopback_state::LoopbackState,
    rdf_service::{dump_rdf, RdfDumpInput},
};
use axum::{
    body::{Body, Bytes},
    extract::{Path as AxumPath, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use std::sync::Arc;

/// How many documents a graph archive holds, on its response.
pub const ARCHIVE_DOCUMENTS_HEADER: &str = "x-sophia-archive-documents";
/// How many statements a graph archive holds, on its response.
pub const ARCHIVE_STATEMENTS_HEADER: &str = "x-sophia-archive-statements";
/// How many attached files and images the graph holds that the archive
/// leaves out, on its response.
pub const ARCHIVE_FILES_LEFT_OUT_HEADER: &str = "x-sophia-archive-files-left-out";
/// How many live documents the archive leaves out because their content is
/// in no Y.Doc, on its response. The archive's manifest names them
/// (`left_out.documents_without_ydoc`), and Import graph warns of them.
pub const ARCHIVE_DOCUMENTS_LEFT_OUT_HEADER: &str = "x-sophia-archive-documents-left-out";

/// `POST /graphs/{graph_id}/export`. Two formats, one set of rights
/// (`graphs.export` and `rdf.dump`):
///
/// - `trig` (the default, and what every caller before the format existed
///   gets): the graph's statements as TriG, for other tools, in a finished
///   job whose result carries the text.
/// - `archive`: the graph archive `POST /graphs/import` reads, as the
///   response body itself (`application/gzip`, an attachment named
///   `{graph_id}.tar.gz`). A job result is JSON kept in the job store; an
///   archive is bytes of up to 500 MiB, so it is streamed from a temporary
///   file and never held in a job.
pub(super) async fn loopback_hosted_export_graph(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    AxumPath(graph_id): AxumPath<String>,
    Json(input): Json<GraphExportInput>,
) -> Response {
    if let Err(response) = require_loopback_scopes(&headers, &state, &["graphs.export", "rdf.dump"])
    {
        return response;
    }
    match input.format.as_deref().map(str::trim) {
        None | Some("") | Some("trig") => {}
        Some("archive") => return export_graph_archive_response(&state, graph_id, &input).await,
        Some(other) => {
            return loopback_error(
                StatusCode::BAD_REQUEST,
                &format!("Unknown graph export format '{other}'. Must be one of: archive, trig"),
            )
        }
    }
    if input.include_artifacts {
        return loopback_error(
            StatusCode::BAD_REQUEST,
            "Graph export with artifacts is not yet supported. Retry with include_artifacts=false.",
        );
    }

    let started_at_ms = epoch_millis();
    let result = dump_rdf(
        state.app.clone(),
        RdfDumpInput {
            graph_id: graph_id.clone(),
            format: "trig".to_string(),
            source_graph_iri: None,
        },
    )
    .and_then(strip_machine_paths)
    .and_then(|dump| serde_json::to_value(dump).map_err(|error| error.to_string()));
    let record = match state.jobs.insert_finished(
        "export_graph",
        Some(graph_id),
        started_at_ms,
        result,
        "application/json",
    ) {
        Ok(record) => record,
        Err(error) => return loopback_app_error(error),
    };

    (
        StatusCode::ACCEPTED,
        Json(local_job_submit_response(&record)),
    )
        .into_response()
}

async fn export_graph_archive_response(
    state: &LoopbackState,
    graph_id: String,
    input: &GraphExportInput,
) -> Response {
    if input.include_artifacts {
        // The importer restores no attached file, so an archive that claimed
        // to hold them would be a claim nothing can honour.
        return loopback_error(
            StatusCode::BAD_REQUEST,
            "A graph archive cannot carry attached files yet: Import graph does not restore them. \
             Retry with include_artifacts=false.",
        );
    }
    match export_graph_archive(state.app.clone(), graph_id).await {
        Ok(archive) => graph_archive_response(archive),
        Err(GraphArchiveExportError::NotFound(message)) => {
            loopback_error(StatusCode::NOT_FOUND, &message)
        }
        // What the graph is stops the export: its size, a document or a
        // graph name the importer could not read. The message names it.
        Err(
            GraphArchiveExportError::TooLarge(message) | GraphArchiveExportError::Refused(message),
        ) => loopback_error(StatusCode::UNPROCESSABLE_ENTITY, &message),
        // One archive export of a graph at a time.
        Err(GraphArchiveExportError::Busy(message)) => {
            loopback_error(StatusCode::CONFLICT, &message)
        }
        Err(GraphArchiveExportError::Failed(message)) => {
            loopback_error(StatusCode::INTERNAL_SERVER_ERROR, &message)
        }
    }
}

fn graph_archive_response(archive: GraphArchiveExport) -> Response {
    let filename = format!("{}.tar.gz", archive.source_graph_id);
    let built = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ARCHIVE_MEDIA_TYPE)
        .header(header::CONTENT_LENGTH, archive.size_bytes.to_string())
        .header(
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename=\"{}\"",
                content_disposition_filename(&filename)
            ),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .header(ARCHIVE_DOCUMENTS_HEADER, archive.document_count.to_string())
        .header(
            ARCHIVE_STATEMENTS_HEADER,
            archive.rdf_statement_count.to_string(),
        )
        .header(
            ARCHIVE_FILES_LEFT_OUT_HEADER,
            (archive.attached_files_left_out + archive.images_left_out).to_string(),
        )
        .header(
            ARCHIVE_DOCUMENTS_LEFT_OUT_HEADER,
            archive.documents_without_ydoc_left_out.to_string(),
        )
        .header("x-sophia-archive-sha256", archive.sha256.as_str())
        .body(archive_body(archive.file));
    match built {
        Ok(response) => response,
        Err(error) => loopback_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("build graph archive response: {error}"),
        ),
    }
}

/// The archive file as a streamed body: a blocking reader hands 256 KiB
/// chunks through a channel of four, so the response holds about a mebibyte
/// whatever the archive's size. The file is unnamed; it is gone when the
/// reader finishes or the client goes away.
fn archive_body(mut file: std::fs::File) -> Body {
    const CHUNK: usize = 256 * 1024;
    let (sender, receiver) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    crate::app_runtime::async_runtime::spawn_blocking(move || {
        use std::io::Read;
        loop {
            let mut chunk = vec![0u8; CHUNK];
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    chunk.truncate(count);
                    if sender.blocking_send(Ok(Bytes::from(chunk))).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = sender.blocking_send(Err(error));
                    break;
                }
            }
        }
    });
    Body::from_stream(futures_util::stream::unfold(
        receiver,
        |mut receiver| async move { receiver.recv().await.map(|item| (item, receiver)) },
    ))
}

/// Predicates whose values are paths on the exporting machine (the profile's
/// own layout, `localPath`, `ydocStatePath`). An export is a file people hand
/// to each other, and an import never reads them: they are left out.
const MACHINE_PATH_PREDICATES: [&str; 2] = ["localPath", "ydocStatePath"];

fn is_machine_path_predicate(iri: &str) -> bool {
    let local = iri.rsplit(['#', '/']).next().unwrap_or(iri);
    MACHINE_PATH_PREDICATES.contains(&local)
}

fn strip_machine_paths(
    mut dump: crate::rdf_query_service::RdfDumpResult,
) -> Result<crate::rdf_query_service::RdfDumpResult, String> {
    use oxigraph::io::{RdfFormat, RdfParser, RdfSerializer};
    let mut kept = 0usize;
    let mut writer = RdfSerializer::from_format(RdfFormat::TriG).for_writer(Vec::new());
    for quad in RdfParser::from_format(RdfFormat::TriG).for_slice(dump.data.as_bytes()) {
        let quad = quad.map_err(|error| format!("re-read the export: {error}"))?;
        if is_machine_path_predicate(quad.predicate.as_str()) {
            continue;
        }
        writer
            .serialize_quad(&quad)
            .map_err(|error| format!("write the export: {error}"))?;
        kept += 1;
    }
    let bytes = writer
        .finish()
        .map_err(|error| format!("write the export: {error}"))?;
    dump.data =
        String::from_utf8(bytes).map_err(|error| format!("export is not UTF-8: {error}"))?;
    dump.quad_count = kept;
    Ok(dump)
}

#[cfg(test)]
mod machine_path_tests {
    use super::is_machine_path_predicate;

    #[test]
    fn machine_path_predicates_are_the_path_ones_only() {
        assert!(is_machine_path_predicate(
            "http://mnemosyne.dev/doc#localPath"
        ));
        assert!(is_machine_path_predicate(
            "http://mnemosyne.dev/doc#ydocStatePath"
        ));
        assert!(is_machine_path_predicate(
            "http://example.org/ydocStatePath"
        ));
        assert!(!is_machine_path_predicate(
            "http://mnemosyne.dev/doc#tiptapXml"
        ));
        assert!(!is_machine_path_predicate("http://mnemosyne.dev/doc#path"));
    }
}

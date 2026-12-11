use crate::{
    clock::epoch_millis,
    local_jobs::local_job_submit_response,
    loopback_graph_inputs::GraphExportInput,
    loopback_http::{loopback_app_error, loopback_error, require_loopback_scopes},
    loopback_state::LoopbackState,
    rdf_service::{dump_rdf, RdfDumpInput},
};
use axum::{
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use std::sync::Arc;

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

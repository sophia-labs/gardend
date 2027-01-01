use crate::{
    cell_graph_boundary_http::CellGraphJson,
    loopback_graph_job_routes::{loopback_graph_query_job, loopback_graph_update_job},
    loopback_http::{loopback_app_result, require_loopback_scope},
    loopback_sparql_protocol::{loopback_graph_store_read, loopback_protocol_query},
    loopback_state::LoopbackState,
    rdf_service::{dump_rdf_service, RdfDumpInput, RdfLoadInput, RdfLoadOptions},
};
use axum::{
    extract::State,
    http::HeaderMap,
    response::Response,
    routing::{get, post},
    Router,
};
use std::sync::Arc;

pub(super) fn loopback_rdf_router() -> Router<Arc<LoopbackState>> {
    Router::new()
        .route("/api/sparql/query", post(loopback_graph_query_job))
        .route("/api/sparql/update", post(loopback_graph_update_job))
        .route("/api/rdf/load", post(loopback_rdf_load))
        .route("/api/rdf/dump", post(loopback_rdf_dump))
}

/// Authenticated local reads and the hosted cell's private aliases.
pub(super) fn private_protocol_router() -> Router<Arc<LoopbackState>> {
    Router::new()
        .route("/api/rdf/{graph_id}/data", get(loopback_graph_store_read))
        .route(
            "/api/rdf/{graph_id}/sparql",
            get(loopback_protocol_query).post(loopback_protocol_query),
        )
}

#[derive(serde::Deserialize)]
pub(super) struct LoadRequest {
    #[serde(flatten)]
    input: RdfLoadInput,
    #[serde(flatten)]
    options: RdfLoadOptions,
}

pub(super) async fn loopback_rdf_load(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    CellGraphJson(load): CellGraphJson<LoadRequest>,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, "rdf.load") {
        return response;
    }
    let LoadRequest { input, options } = load;
    // Recorded in the source ledger on a graph under source authority
    // (`source_sync::record_authored_write`); unchanged elsewhere. The load
    // itself waits for the graph lifecycle lease, as a SPARQL update does.
    let graph_id = input.graph_id.clone();
    let writer = state.app.clone();
    loopback_app_result(
        crate::source_sync::record_authored_write(
            &state.app,
            &graph_id,
            "rdfLoad",
            crate::source_sync::AuthoredScope::UserGraphs,
            crate::sparql_admission::run_external_rdf_load(writer, options, input),
        )
        .await,
    )
}

pub(super) async fn loopback_rdf_dump(
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    CellGraphJson(input): CellGraphJson<RdfDumpInput>,
) -> Response {
    if let Err(response) = require_loopback_scope(&headers, &state, "rdf.dump") {
        return response;
    }
    loopback_app_result(dump_rdf_service(state.app.clone(), input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn load_body_preserves_the_old_shape_and_checks_both_booleans() {
        let old = json!({"graphId":"a","data":"...","format":"nq","targetGraphIri":"urn:s"});
        let plain: LoadRequest = serde_json::from_value(old).unwrap();
        assert_eq!(plain.input.target_graph_iri.as_deref(), Some("urn:s"));
        assert!(!plain.options.preserve_graphs);
        assert!(!plain.options.reject_normalized_literals);
        let mut body = json!({"graphId":"b","data":"...","format":"nq",
                            "preserveGraphs":true,"rejectNormalizedLiterals":true});
        let dataset: LoadRequest = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(dataset.input.graph_id, "b");
        assert!(dataset.options.preserve_graphs && dataset.options.reject_normalized_literals);
        body["preserveGraphs"] = json!("false");
        assert!(serde_json::from_value::<LoadRequest>(body).is_err());
    }
}

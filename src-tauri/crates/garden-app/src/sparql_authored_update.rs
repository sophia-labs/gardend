//! The external SPARQL update as its callers make it (the `sparql_update` tool and the `/api/sparql/update`,
//! `/graphs/update`, `/api/graphs/update` routes): on a graph under source authority it is recorded as an authored
//! write (`source_sync::record_authored_write`), elsewhere it runs as admission runs it
//! (`sparql_admission::run_external_sparql_update_unrecorded`).
//!
//! Moved up out of `sparql_admission` and `rdf_service` (S5 cut-prep): the recording is `source_sync`'s, which goes to
//! garden-app with its ledger, while admission stays in the engine. The bodies are unchanged.

use crate::app_error::{AppError, AppResult};
use crate::app_runtime::AppHandle;
use crate::rdf_mcp_inputs::{
    external_sparql_options_from_mcp_args, sparql_update_input_from_mcp_args,
};
use crate::rdf_service::{MutationResult, SparqlUpdateInput};
use crate::sparql_admission::run_external_sparql_update_unrecorded;

/// Every external SPARQL update (the `sparql_update` tool and the
/// `/api/sparql/update`, `/graphs/update`, `/api/graphs/update` routes). On a
/// graph under source authority its effect is recorded in the source ledger,
/// so a rebuild replays it instead of rewinding it
/// (`source_sync::record_authored_write`); elsewhere it runs as before.
pub async fn run_external_sparql_update(
    app: AppHandle,
    input: SparqlUpdateInput,
) -> AppResult<MutationResult> {
    let graph_id = input.graph_id.clone();
    let recorder = app.clone();
    crate::source_sync::record_authored_write(
        &recorder,
        &graph_id,
        "sparqlUpdate",
        crate::source_sync::AuthoredScope::UserGraphs,
        run_external_sparql_update_unrecorded(app, input),
    )
    .await
}

pub async fn mcp_local_sparql_update(
    app: AppHandle,
    arguments: &serde_json::Value,
) -> AppResult<serde_json::Value> {
    let options = external_sparql_options_from_mcp_args(arguments);
    if options.timeout_ms.is_some() {
        return Err(AppError::validation(
            "timeoutMs/timeout_ms is not accepted for SPARQL updates: Oxigraph 0.5.9 cannot cooperatively cancel every update operation",
        ));
    }
    if options.max_rows.is_some() {
        return Err(AppError::validation(
            "maxRows/max_rows applies only to SPARQL queries",
        ));
    }
    if options.cursor.is_some() {
        return Err(AppError::validation(
            "cursor applies only to SPARQL queries",
        ));
    }
    let result =
        run_external_sparql_update(app, sparql_update_input_from_mcp_args(arguments)).await?;
    serde_json::to_value(result).map_err(|error| {
        AppError::serialization(format!("serialize sparql update result: {error}"))
    })
}

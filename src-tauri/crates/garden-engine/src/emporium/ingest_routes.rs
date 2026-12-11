//! `POST /emporium/ingest/{graph_id}` — the ingest endpoint.
//!
//! Receive → validate (shape) → survey (read-only) → plan → (apply). `graph_id`
//! is a URL PATH param, which deliberately bypasses the MCP-sparql camelCase
//! `graphId` seam (the body never carries a graphId).
//!
//! Scope:
//! - accept + validate the JSON payload (the typed inbox, `schemas.rs`);
//! - `dry_run=true`: run the read-only spine ([`spine::gather_and_plan`]) — the
//!   survey over `GRAPH <{root}:user:rdf>` (read==write graph) + workspace
//!   snapshot reads, then the PURE planner — and return the full [`Plan`]
//!   (graph/workflow/mode/shortId/workflowDocId/steps/summary/warnings);
//! - `dry_run=false`: spine plan, then the loud-halt CRDT applier
//!   ([`applier::apply_plan`]) — maps each plan verb to gardend's in-process CRDT
//!   surface, folds RDF + emp: provenance into `GRAPH <{root}:user:rdf>` via
//!   `graph_wrap` + `run_sparql_update_service` (read==write; the validator BANS
//!   the bare root + :projection:). Returns the apply report; a halted step
//!   surfaces as a 422 with `ok=false` + `haltedAt`.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
#[cfg(any(test, feature = "test-support"))]
use serde::Serialize;

use crate::app_error::AppError;
use crate::emporium::schemas::IngestRequest;
use crate::emporium::spine::{apply_and_assert, gather_and_plan, gather_and_plan_with};
#[cfg(any(test, feature = "test-support"))]
use crate::emporium::survey::Live;
use crate::loopback_http::{loopback_app_error, loopback_error, require_loopback_scope};
use crate::loopback_state::LoopbackState;

/// The surveyed counts that project from a [`Live`] snapshot (read-graph anchor
/// + entity tallies). Retained as a test fixture / projection helper now that the
/// apply path returns the applier report instead of an ACK envelope.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SurveyCounts {
    pub read_graph: String,
    pub workflows: usize,
    pub archetypes: usize,
    pub contracts: usize,
    pub runs: usize,
    pub nodes: usize,
}

#[cfg(any(test, feature = "test-support"))]
impl From<&Live> for SurveyCounts {
    fn from(live: &Live) -> Self {
        let nodes = live.nodes_by_workflow.values().map(|m| m.len()).sum();
        SurveyCounts {
            read_graph: live.read_graph.clone(),
            workflows: live.workflows.len(),
            archetypes: live.archetypes.len(),
            contracts: live.contracts.len(),
            runs: live.runs.len(),
            nodes,
        }
    }
}

/// `POST /emporium/ingest/{graph_id}` handler.
pub async fn ingest_handler(
    Path(graph_id): Path<String>,
    State(state): State<Arc<LoopbackState>>,
    headers: HeaderMap,
    body: Result<Json<IngestRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    // The vocab routes are intentionally auth-free (they only serve the
    // sha-pinned golden bytes). This route MUTATES the cell, so — unlike the
    // gateway, which is the only guard in the remote path — it carries its own
    // scope guard for the local/desktop loopback surface, matching the other
    // mutating RDF loopback routes (`loopback_rdf_routes`). The read-only
    // dry_run path requires the `rdf.query` read scope; the apply path requires
    // the `rdf.update` write scope. Payload shape is validated only after the
    // caller clears the scope gate.
    let Json(request) = match body {
        Ok(json) => json,
        Err(rejection) => {
            return loopback_error(
                StatusCode::BAD_REQUEST,
                &format!("invalid ingest payload: {rejection}"),
            );
        }
    };

    let caller = match crate::loopback_http::authorized_loopback_caller(&headers, &state, &[]) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if !caller.reaches_graph(&graph_id) {
        return loopback_error(
            StatusCode::FORBIDDEN,
            &format!("this token is not for the graph {graph_id}"),
        );
    }
    // The runs lane: a caller holding `emporium.ingest.runs` and not
    // `rdf.update` may file a finished run's records, and nothing else.
    let runs_lane = !request.dry_run
        && !caller.holds("rdf.update")
        && caller.holds(crate::loopback_token_grants::INGEST_RUNS_SCOPE);
    if runs_lane {
        if let Err(message) = request.validate() {
            return loopback_error(StatusCode::BAD_REQUEST, &message);
        }
        if let Err(refusal) = runs_lane_admits(&state, &graph_id, &request) {
            return loopback_error(
                StatusCode::FORBIDDEN,
                &format!("the runs lane (emporium.ingest.runs) refuses this ingest: {refusal}"),
            );
        }
    } else {
        let required_scope = if request.dry_run {
            "rdf.query"
        } else {
            "rdf.update"
        };
        if let Err(response) = require_loopback_scope(&headers, &state, required_scope) {
            return response;
        }
        if let Err(message) = request.validate() {
            return loopback_error(StatusCode::BAD_REQUEST, &message);
        }
    }

    // Publishing an Operation (anything into `:projection:api`, the graph the
    // operation invoke route executes from) is an admin's act on a local
    // gardend, as running one is: `services.manage`. A cell's gateway
    // decides that for hosted graphs.
    if !request.dry_run && !state.cell_graph.is_enabled() && publishes_operations(&request) {
        if let Err(response) = require_loopback_scope(&headers, &state, "services.manage") {
            return response;
        }
    }

    // dry_run=true → the read-only spine: survey + workspace snapshot reads, then
    // the PURE planner. Return the full plan (graph/workflow/mode/shortId/
    // workflowDocId/steps/summary/warnings). No writes.
    if request.dry_run {
        return match gather_and_plan(&state.app, &graph_id, &request) {
            Ok(planned) => (StatusCode::OK, Json(planned.plan)).into_response(),
            Err(error) => ingest_error_response(error),
        };
    }

    // dry_run=false → the full apply path: survey + plan (the spine), then run
    // the loud-halt CRDT applier and — for the workflow kind — fold in the
    // post-apply re-survey + assertion. Returns the apply report
    // ({ok, steps, summary, warnings, haltedAt?, assertion}).
    //
    // Per-graph write gate: survey→plan→apply is a read-modify-write; hold the
    // gate across both phases so concurrent mutating ingests serialize (the
    // dry-run path above is read-only and deliberately ungated).
    //
    // On a graph under source authority the apply is recorded in the source
    // ledger (`source_sync::record_authored_write`), so a rebuild replays it;
    // the source gate is taken before the write gate. Unchanged elsewhere.
    let recorded = crate::source_sync::record_authored_write(
        &state.app,
        &graph_id,
        "emporiumIngest",
        crate::source_sync::AuthoredScope::Authored,
        async {
            let _write_gate = crate::emporium::write_gate::acquire_write_gate(&graph_id).await;
            let planned = match gather_and_plan_with(&state.app, &graph_id, &request, runs_lane) {
                Ok(planned) => planned,
                Err(error) => return Ok::<Response, AppError>(ingest_error_response(error)),
            };
            // The contract is now PLAN-DERIVED (the spine selected wf vs memory). The
            // apply-dispatch fork inside `apply_and_assert` routes by `plan.vocab`, so the
            // memory kind is not forced through the wf contract/applier.
            let report = apply_and_assert(
                &state.app,
                &graph_id,
                &planned.plan,
                planned.contract,
                &request,
            )
            .await;
            let status = if report.ok {
                StatusCode::OK
            } else {
                // A loud halt is a 422: the request was well-formed but a step failed.
                StatusCode::UNPROCESSABLE_ENTITY
            };
            Ok((status, Json(report)).into_response())
        },
    )
    .await;
    match recorded {
        Ok(response) => response,
        Err(error) => loopback_app_error(error),
    }
}

/// The vocabulary the runs lane files a run's agent sessions with.
pub const RUNS_LANE_SESSION_VOCAB: &str = "wf-agent-session-projection";

/// The subjects each session-projection class is for, as Sophia Compute
/// mints them (`agent-ontology.ts`, `workflow/vocab.ts`): the agent witness
/// and everything nested under it (voice, session, run, turn, tool) in
/// `urn:sophia:agent:`, the workflow-run anchors in `urn:sophia:wf-run:`.
pub fn runs_lane_subject_namespace(kind: &str) -> Option<&'static str> {
    match kind {
        "Agent" | "Voice" | "Session" | "Run" | "Turn" | "Tool" => Some("urn:sophia:agent:"),
        "WorkflowRunAnchor" | "WorkflowAgentRunAnchor" => Some("urn:sophia:wf-run:"),
        _ => None,
    }
}

/// What the runs lane admits, and nothing else:
/// - `wf-agent-session-projection`, generic records of its declared classes,
///   each subject in its class's namespace, the graph named its own, never a
///   whole-class replace (so a batch changes only the subjects it names), and
///   never a Session or Run another owner's runs put there;
/// - `workflow`, a `run-record` with no phases, nodes, edges or script (filed
///   as RDF only: no folder, no workspace document).
fn runs_lane_admits(
    state: &LoopbackState,
    graph_id: &str,
    request: &IngestRequest,
) -> Result<(), String> {
    use crate::emporium::schemas::IngestPayload;
    if request.replace_class {
        return Err("it never replaces a whole class".to_string());
    }
    match (&request.payload, request.vocab.as_str()) {
        (
            IngestPayload::Workflow {
                parsed, judgment, ..
            },
            "workflow",
        ) => {
            if parsed.kind != "run-record" || parsed.run.is_none() {
                return Err("a workflow ingest must be a run-record".to_string());
            }
            if !parsed.phases.is_empty()
                || !parsed.nodes.is_empty()
                || !parsed.edges.is_empty()
                || !parsed.script.is_empty()
                || judgment.is_some()
            {
                return Err(
                    "a run-record carries no phases, nodes, edges, script or judgment".to_string(),
                );
            }
            Ok(())
        }
        (IngestPayload::Generic { records }, RUNS_LANE_SESSION_VOCAB) => {
            let sink = format!("{}:projection:session", crate::rdf::graph_subject(graph_id));
            for (index, record) in records.iter().enumerate() {
                let namespace = runs_lane_subject_namespace(&record.kind).ok_or_else(|| {
                    format!("record [{index}]: class {} is not a run's", record.kind)
                })?;
                let local_id = record
                    .fields
                    .get("localId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let rest = local_id.strip_prefix(namespace).unwrap_or_default();
                if rest.is_empty()
                    || rest.chars().any(|ch| {
                        ch.is_whitespace() || ch.is_control() || "<>\"{}|^`\\".contains(ch)
                    })
                {
                    return Err(format!(
                        "record [{index}] ({}): its localId must be an IRI in {namespace}",
                        record.kind
                    ));
                }
                if let Some(named) = record
                    .fields
                    .get("graphId")
                    .and_then(serde_json::Value::as_str)
                {
                    if named != graph_id {
                        return Err(format!(
                            "record [{index}] ({}) names another graph",
                            record.kind
                        ));
                    }
                }
                if matches!(record.kind.as_str(), "Session" | "Run") {
                    let owner = record
                        .fields
                        .get("ownerUserId")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if let Some(held) = held_owner(state, graph_id, &sink, local_id)? {
                        if held != owner {
                            return Err(format!(
                                "record [{index}] ({}): that subject belongs to another owner's runs",
                                record.kind
                            ));
                        }
                    }
                }
            }
            Ok(())
        }
        _ => Err(format!(
            "it takes only a {RUNS_LANE_SESSION_VOCAB} batch or a workflow run-record, not {}",
            request.vocab
        )),
    }
}

/// The `agt:ownerUserId` a subject already holds in the session sink.
fn held_owner(
    state: &LoopbackState,
    graph_id: &str,
    sink: &str,
    subject: &str,
) -> Result<Option<String>, String> {
    use oxigraph::model::{GraphNameRef, NamedNodeRef, Term};
    let Ok(graph_dir) = crate::graph_paths::existing_graph_dir(&state.app, graph_id) else {
        return Ok(None);
    };
    let store = crate::rdf_service::open_graph_store(&graph_dir)?;
    let (Ok(subject), Ok(predicate), Ok(graph)) = (
        NamedNodeRef::new(subject),
        NamedNodeRef::new("http://mnemosyne.dev/agent#ownerUserId"),
        NamedNodeRef::new(sink),
    ) else {
        return Ok(None);
    };
    for quad in store.quads_for_pattern(
        Some(subject.into()),
        Some(predicate),
        None,
        Some(GraphNameRef::NamedNode(graph)),
    ) {
        let quad = quad.map_err(|error| format!("read the session sink: {error}"))?;
        if let Term::Literal(literal) = quad.object {
            return Ok(Some(literal.value().to_string()));
        }
    }
    Ok(None)
}

/// Whether an ingest writes the API projection (`projection:api`).
fn publishes_operations(request: &IngestRequest) -> bool {
    let crate::emporium::schemas::IngestPayload::Generic { records } = &request.payload else {
        return false;
    };
    let Some(contract) = crate::emporium::contract::get_vocabulary(&request.vocab) else {
        return false;
    };
    let kinds: Vec<&str> = records.iter().map(|r| r.kind.as_str()).collect();
    contract
        .generic_projection_target(&kinds)
        .is_ok_and(|target| target == "projection:api")
}

/// Map a survey error to a clean HTTP response. `existing_graph_dir` failure on
/// a non-existent graph arrives as a storage error; we surface it as a 404 so
/// the route never panics on an unknown graph.
fn ingest_error_response(error: AppError) -> Response {
    let message = error.message_ref();
    if message.contains("not found") || message.contains("No such file") {
        return loopback_error(StatusCode::NOT_FOUND, message);
    }
    loopback_app_error(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emporium::survey::EntityRow;

    fn live_with(workflows: usize, runs: usize) -> Live {
        let mut live = Live {
            graph: "lab".into(),
            prefix: "urn:mnemosyne:local:graph:lab".into(),
            read_graph: "urn:mnemosyne:local:graph:lab:user:rdf".into(),
            ..Live::default()
        };
        for i in 0..workflows {
            live.workflows.insert(
                format!("wf{i}"),
                EntityRow {
                    uri: format!("urn:mnemosyne:local:graph:lab:doc:wf{i}"),
                    doc_id: Some(format!("wf{i}")),
                    name: format!("wf{i}"),
                    sha: None,
                },
            );
        }
        live.runs = (0..runs).map(|i| format!("run-{i}")).collect();
        live
    }

    #[test]
    fn survey_counts_project_from_live() {
        let live = live_with(2, 3);
        let counts = SurveyCounts::from(&live);
        assert_eq!(counts.workflows, 2);
        assert_eq!(counts.runs, 3);
        assert_eq!(counts.read_graph, "urn:mnemosyne:local:graph:lab:user:rdf");
    }
}

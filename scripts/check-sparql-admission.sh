#!/usr/bin/env bash
set -euo pipefail

repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_dir"

require() {
  local pattern="$1"
  local file="$2"
  if ! rg -q --fixed-strings "$pattern" "$file"; then
    echo "missing admission invariant: '$pattern' in $file" >&2
    exit 1
  fi
}

reject() {
  local pattern="$1"
  local file="$2"
  if rg -q --fixed-strings "$pattern" "$file"; then
    echo "forbidden stale SPARQL behavior: '$pattern' in $file" >&2
    exit 1
  fi
}

routes="src-tauri/crates/garden-app/src/loopback_graph_job_routes.rs"
require "run_external_sparql_query" "$routes"
require "run_external_sparql_update" "$routes"
require "timeout_ms is not accepted for SPARQL updates" "$routes"
reject "StatusCode::ACCEPTED" "$routes"
reject "insert_finished(" "$routes"

require 'route("/api/sparql/query", post(loopback_graph_query_job))' \
  "src-tauri/crates/garden-app/src/loopback_rdf_routes.rs"
require 'route("/api/sparql/update", post(loopback_graph_update_job))' \
  "src-tauri/crates/garden-app/src/loopback_rdf_routes.rs"
require ".or(self.update.as_deref())" \
  "src-tauri/crates/garden-app/src/loopback_graph_inputs.rs"

admission="src-tauri/crates/garden-engine/src/sparql_admission.rs"
require "spawn_blocking" "$admission"
require "coordinator.acquire_lifecycle_shared(graph_id)" "$admission"
require 'visitor.then_some(worker_hidden.as_slice())' "$admission"
require 'crate::sparql_cursor::require_revision(page, current.as_deref())?' \
  "src-tauri/crates/garden-engine/src/rdf_service.rs"
require "with_cancellation_token" "src-tauri/crates/garden-engine/src/rdf_query_service.rs"
require "cancellation.cancel();" "$admission"
require "GraphPersistenceCoordinator" "$admission"
require "declare_rdf_writes_self_tracked" "$admission"
require "require_no_active_restore" "$admission"
require "ensure_graph_store_seeded_with_cancellation" \
  "src-tauri/crates/garden-engine/src/rdf_service.rs"
require "require_seed_not_cancelled" \
  "src-tauri/crates/garden-engine/src/rdf_seed_service.rs"

protocol="src-tauri/crates/garden-engine/src/sparql_protocol.rs"
require 'run_admitted_graph_read(' "$protocol"
require 'without_default_http_service_handler()' "$protocol"
require 'with_cancellation_token(token.clone())' "$protocol"
require 'current_public_request().is_some()' "$protocol"
local_route="src-tauri/crates/garden-app/src/loopback_sparql_protocol.rs"
require 'authorized_loopback_caller(request.headers(), state, &[scope])' "$local_route"
require 'Route::Query => "rdf.query"' "$local_route"
require 'Route::Graph => "rdf.dump"' "$local_route"
require 'store.graph_quads(' "$protocol"
address="src-tauri/crates/garden-app/src/loopback_sparql_protocol/address.rs"
require 'address::endpoint(state, request.headers(), &graph)' "$local_route"
require '!door_enabled(state)' "$address"
require 'current_cell_lease()?' "$address"
require 'headers.get("x-pn-rdf-origin")?' "$address"
require 'cell.owner_graph_id()?' "$address"
require '!caller.reaches_graph(&graph)' "$local_route"
require 'get(loopback_protocol_query).post(loopback_protocol_query)' \
  "src-tauri/crates/garden-app/src/loopback_rdf_routes.rs"

registry="src-tauri/crates/garden-app/src/mcp_dispatch_registry.rs"
require "mcp_local_query_graph(app, args)" "$registry"
require "mcp_local_sparql_query(app, args)" "$registry"
require "mcp_local_sparql_update(app, args)" "$registry"
require "run_external_sparql_query" "src-tauri/crates/garden-app/src/mcp_graph_service.rs"
require "run_external_sparql_query" "src-tauri/crates/garden-engine/src/rdf_service.rs"
# The sparql_update MCP entry records its update as an authored write (S5 cut-prep: moved out of rdf_service).
require "run_external_sparql_update" "src-tauri/crates/garden-app/src/sparql_authored_update.rs"
require "timeoutMs/timeout_ms is not accepted for SPARQL updates" \
  "src-tauri/crates/garden-app/src/sparql_authored_update.rs"

restore="src-tauri/crates/garden-engine/src/time_travel_restore_service.rs"
# Restore now serializes hot writes and separately fences live client frames.
require "coordinator.acquire_hot_write(graph_id).await" "$restore"
require "coordinator.fence_client_frames(graph_id).await" "$restore"
require 'let _graph_lease = graph_lease;' "$restore"
require 'let _frame_fence = frame_fence;' "$restore"
require "capture_restore_point_with_lease" "$restore"
require "let _restore_guard = restore_guard;" "$restore"
require "read_document_cold_with_lease" \
  "src-tauri/crates/garden-engine/src/document_history_service.rs"
require "self_heal_missing_document_with_lease" \
  "src-tauri/crates/garden-engine/src/document_service.rs"
require "read_document_with_lease" \
  "src-tauri/crates/garden-engine/src/time_travel_service.rs"
require "declare_rdf_writes_self_tracked" \
  "src-tauri/crates/garden-engine/src/time_travel_service.rs"

catalog="src-tauri/crates/garden-engine/src/mcp_tool_catalog.json"
require '"timeoutMs"' "$catalog"
require '"maxRows"' "$catalog"
require '"timeout_ms"' "$catalog"
require '"max_rows"' "$catalog"

jq empty "$catalog"
require "'POST /graphs/query': 'SparqlQueryResult'" \
  "parity/openapi-route-contracts.mjs"
require "'POST /graphs/update': 'MutationResult'" \
  "parity/openapi-route-contracts.mjs"
require '"inline SPARQL query result"' \
  "parity/route-envelope-snapshot.json"
require '"properties": ["graphId", "maxRows", "query", "timeoutMs"]' \
  "parity/mcp-tool-schema-snapshot.json"
node parity/generate-openapi.mjs --check
jq empty \
  parity/local-openapi.json \
  parity/mcp-tool-schema-snapshot.json \
  parity/route-envelope-snapshot.json \
  parity/surface-classification.json \
  parity/surface-contracts.json
cargo fmt --manifest-path src-tauri/Cargo.toml --all -- --check

echo "SPARQL admission static invariants: PASS"

//! Internal to the garden workspace: no API or stability promise; items are pub so sibling crates can reach them.
//!
//! Everything that faces a caller: the loopback HTTP routes, the MCP tools, the services behind them, and the Tauri
//! runtime. The engine's modules are re-exported below under their own names, so `crate::x::...` resolves here as it did
//! before the split.
#![recursion_limit = "512"]

// The engine, module by module.
#[doc(hidden)]
pub use garden_engine::active_documents;
#[doc(hidden)]
pub use garden_engine::agent_claim;
#[doc(hidden)]
pub use garden_engine::app_error;
#[doc(hidden)]
pub use garden_engine::app_error_codes;
#[doc(hidden)]
pub use garden_engine::app_runtime;
#[doc(hidden)]
pub use garden_engine::artifact_ingest_payloads;
#[doc(hidden)]
pub use garden_engine::artifact_ingest_title;
#[doc(hidden)]
pub use garden_engine::artifact_kinds;
#[doc(hidden)]
pub use garden_engine::artifact_revisions;
#[doc(hidden)]
#[cfg(feature = "headless")]
pub use garden_engine::capture_event;
#[doc(hidden)]
pub use garden_engine::cell_boot;
#[doc(hidden)]
pub use garden_engine::cell_durability;
#[doc(hidden)]
pub use garden_engine::cell_durability_trace;
#[doc(hidden)]
pub use garden_engine::cell_graph_boundary_http;
#[doc(hidden)]
pub use garden_engine::cell_lease;
#[doc(hidden)]
pub use garden_engine::cell_lifecycle;
#[doc(hidden)]
pub use garden_engine::cell_registry_authority;
#[doc(hidden)]
pub use garden_engine::clock;
#[doc(hidden)]
pub use garden_engine::comment_authorship;
#[doc(hidden)]
pub use garden_engine::comment_reader_keys;
#[doc(hidden)]
pub use garden_engine::crdt_operation_audit;
#[doc(hidden)]
pub use garden_engine::crdt_operation_journal;
#[doc(hidden)]
pub use garden_engine::crdt_operation_queue;
#[doc(hidden)]
pub use garden_engine::crdt_operation_types;
#[doc(hidden)]
pub use garden_engine::crdt_projection_flush;
#[doc(hidden)]
pub use garden_engine::crdt_queue;
#[doc(hidden)]
pub use garden_engine::crdt_timing;
#[doc(hidden)]
pub use garden_engine::datasheet_identity;
#[doc(hidden)]
pub use garden_engine::datasheet_keyvalues;
#[doc(hidden)]
pub use garden_engine::document_block_projection;
#[doc(hidden)]
pub use garden_engine::document_block_rendering;
#[doc(hidden)]
pub use garden_engine::document_body_availability;
#[doc(hidden)]
pub use garden_engine::document_comments_read;
#[doc(hidden)]
pub use garden_engine::document_delete_service;
#[doc(hidden)]
pub use garden_engine::document_digest_connections;
#[doc(hidden)]
pub use garden_engine::document_export_http;
#[doc(hidden)]
pub use garden_engine::document_export_rendering;
#[doc(hidden)]
pub use garden_engine::document_history_file_store;
#[doc(hidden)]
pub use garden_engine::document_history_hosted;
#[doc(hidden)]
pub use garden_engine::document_history_persistence;
#[doc(hidden)]
pub use garden_engine::document_history_projection;
#[doc(hidden)]
pub use garden_engine::document_history_store;
#[doc(hidden)]
pub use garden_engine::document_hosted_projection;
#[doc(hidden)]
pub use garden_engine::document_hosted_write_payloads;
#[doc(hidden)]
pub use garden_engine::document_incarnation_store;
#[doc(hidden)]
pub use garden_engine::document_mcp_blocks;
#[doc(hidden)]
pub use garden_engine::document_mcp_service;
#[doc(hidden)]
pub use garden_engine::document_mcp_write_payloads;
#[doc(hidden)]
#[allow(dead_code)]
pub use garden_engine::document_meaningful_object;
#[doc(hidden)]
pub use garden_engine::document_paths;
#[doc(hidden)]
pub use garden_engine::document_persistence_service;
#[doc(hidden)]
pub use garden_engine::document_record_store;
#[doc(hidden)]
pub use garden_engine::document_service;
#[doc(hidden)]
pub use garden_engine::document_sidecar_store;
#[doc(hidden)]
pub use garden_engine::document_tombstone_store;
#[doc(hidden)]
pub use garden_engine::document_trash_service;
#[doc(hidden)]
pub use garden_engine::document_types;
#[doc(hidden)]
pub use garden_engine::duration_text;
#[doc(hidden)]
pub use garden_engine::elk;
#[doc(hidden)]
pub use garden_engine::entity_embedder;
#[doc(hidden)]
pub use garden_engine::entity_verbalize;
#[doc(hidden)]
pub use garden_engine::files_service;
#[doc(hidden)]
pub use garden_engine::flow_board;
#[doc(hidden)]
pub use garden_engine::flow_board_reconcile;
#[doc(hidden)]
pub use garden_engine::geist_memory_archive;
#[doc(hidden)]
pub use garden_engine::geist_memory_rdf;
#[doc(hidden)]
pub use garden_engine::geist_memory_store;
#[doc(hidden)]
pub use garden_engine::geist_song_lines;
#[doc(hidden)]
pub use garden_engine::graph_backup;
#[doc(hidden)]
pub use garden_engine::graph_catalog_projection;
#[doc(hidden)]
pub use garden_engine::graph_catalog_store;
#[doc(hidden)]
pub use garden_engine::graph_duplicate_service;
#[doc(hidden)]
pub use garden_engine::graph_duplicate_storage;
#[doc(hidden)]
pub use garden_engine::graph_incarnation_admission;
#[doc(hidden)]
pub use garden_engine::graph_metadata_materializer;
#[doc(hidden)]
pub use garden_engine::graph_paths;
#[doc(hidden)]
pub use garden_engine::graph_record_store;
#[doc(hidden)]
pub use garden_engine::graph_service;
#[doc(hidden)]
pub use garden_engine::graph_usage_service;
#[doc(hidden)]
pub use garden_engine::hosted_navigation_projection;
#[doc(hidden)]
pub use garden_engine::hosted_oauth;
#[doc(hidden)]
pub use garden_engine::ids;
#[doc(hidden)]
pub use garden_engine::ingestion_approach_static;
#[doc(hidden)]
pub use garden_engine::ingestion_approach_types;
#[doc(hidden)]
pub use garden_engine::journal;
#[doc(hidden)]
pub use garden_engine::json_utils;
#[doc(hidden)]
pub use garden_engine::jsonl_mutation_lock;
#[doc(hidden)]
pub use garden_engine::kg_ultra_intuition_mo;
#[doc(hidden)]
pub use garden_engine::local_job_db;
#[doc(hidden)]
pub use garden_engine::local_job_record_builder;
#[doc(hidden)]
pub use garden_engine::local_job_registry;
#[doc(hidden)]
pub use garden_engine::local_job_results;
#[doc(hidden)]
pub use garden_engine::local_job_store;
#[doc(hidden)]
pub use garden_engine::local_job_transitions;
#[doc(hidden)]
pub use garden_engine::local_job_types;
#[doc(hidden)]
pub use garden_engine::local_jobs;
#[doc(hidden)]
pub use garden_engine::loopback_audit_log;
#[doc(hidden)]
pub use garden_engine::loopback_client_token_audit;
#[doc(hidden)]
pub use garden_engine::loopback_client_token_records;
#[doc(hidden)]
pub use garden_engine::loopback_client_token_scope_resolution;
#[doc(hidden)]
pub use garden_engine::loopback_client_token_service;
#[doc(hidden)]
pub use garden_engine::loopback_client_token_store;
#[doc(hidden)]
pub use garden_engine::loopback_client_token_types;
#[doc(hidden)]
pub use garden_engine::loopback_document_inputs;
#[doc(hidden)]
pub use garden_engine::loopback_door;
#[doc(hidden)]
pub use garden_engine::loopback_hocuspocus_routes;
#[doc(hidden)]
pub use garden_engine::loopback_http;
#[doc(hidden)]
pub use garden_engine::loopback_http_core;
#[doc(hidden)]
pub use garden_engine::loopback_knowledge_scopes;
#[doc(hidden)]
pub use garden_engine::loopback_ledger_routes;
#[doc(hidden)]
pub use garden_engine::loopback_navigation_payloads;
#[doc(hidden)]
pub use garden_engine::loopback_scope_catalog;
#[doc(hidden)]
pub use garden_engine::loopback_scope_types;
#[doc(hidden)]
pub use garden_engine::loopback_scopes;
#[doc(hidden)]
pub use garden_engine::loopback_self_host;
#[doc(hidden)]
#[cfg(not(feature = "desktop"))]
pub use garden_engine::loopback_service_settings;
#[doc(hidden)]
pub use garden_engine::loopback_session_door;
#[doc(hidden)]
pub use garden_engine::loopback_state;
#[doc(hidden)]
pub use garden_engine::loopback_system_scopes;
#[doc(hidden)]
pub use garden_engine::loopback_token_grants;
#[doc(hidden)]
pub use garden_engine::loopback_workspace_scopes;
#[doc(hidden)]
pub use garden_engine::mcp_arg_utils;
#[doc(hidden)]
pub use garden_engine::mcp_block_payloads;
#[doc(hidden)]
pub use garden_engine::mcp_rpc_protocol;
#[doc(hidden)]
pub use garden_engine::mcp_tool_registry;
#[doc(hidden)]
pub use garden_engine::mcp_utils;
#[doc(hidden)]
pub use garden_engine::mcp_workspace_comment_payloads;
#[doc(hidden)]
pub use garden_engine::mcp_workspace_crdt_service;
#[doc(hidden)]
pub use garden_engine::mcp_workspace_raw_payloads;
#[doc(hidden)]
pub use garden_engine::model_setup_paths;
#[doc(hidden)]
pub use garden_engine::omphalos;
#[doc(hidden)]
#[cfg(feature = "desktop")]
pub use garden_engine::onboarding_archive;
#[doc(hidden)]
pub use garden_engine::operation_completion_ledger;
#[doc(hidden)]
pub use garden_engine::original_file_access_tokens;
#[doc(hidden)]
pub use garden_engine::original_file_http;
#[doc(hidden)]
pub use garden_engine::original_file_manifest_store;
#[doc(hidden)]
pub use garden_engine::original_file_service;
#[doc(hidden)]
pub use garden_engine::original_file_storage;
#[doc(hidden)]
pub use garden_engine::original_file_types;
#[doc(hidden)]
pub use garden_engine::page_fit;
#[doc(hidden)]
pub use garden_engine::paths;
#[doc(hidden)]
pub use garden_engine::pdf_ocr_text_layer;
#[doc(hidden)]
pub use garden_engine::pdf_pipeline_catalog;
#[doc(hidden)]
pub use garden_engine::pdf_pipeline_engine_specs;
#[doc(hidden)]
pub use garden_engine::pdf_runtime_processes;
#[doc(hidden)]
pub use garden_engine::pdf_source;
#[doc(hidden)]
pub use garden_engine::pdf_source_wire;
#[doc(hidden)]
pub use garden_engine::pending_upload_paths;
#[doc(hidden)]
pub use garden_engine::pending_upload_service;
#[doc(hidden)]
pub use garden_engine::process_utils;
#[doc(hidden)]
pub use garden_engine::profile_lock;
#[doc(hidden)]
pub use garden_engine::profile_metadata_db;
#[doc(hidden)]
pub use garden_engine::profile_paths;
#[doc(hidden)]
pub use garden_engine::profile_rdf_store_service;
#[doc(hidden)]
pub use garden_engine::profile_service;
#[doc(hidden)]
pub use garden_engine::public_request;
#[doc(hidden)]
pub use garden_engine::rdf;
#[doc(hidden)]
pub use garden_engine::rdf_authority;
#[doc(hidden)]
pub use garden_engine::rdf_document_tree;
#[doc(hidden)]
pub use garden_engine::rdf_document_tree_terms;
#[doc(hidden)]
pub use garden_engine::rdf_document_tree_text;
#[doc(hidden)]
pub use garden_engine::rdf_lane_fence;
#[doc(hidden)]
pub use garden_engine::rdf_mcp_inputs;
#[doc(hidden)]
pub use garden_engine::rdf_query_service;
#[doc(hidden)]
pub use garden_engine::rdf_record_materializer;
#[doc(hidden)]
pub use garden_engine::rdf_seed_service;
#[doc(hidden)]
pub use garden_engine::rdf_service;
#[doc(hidden)]
pub use garden_engine::rdf_store_service;
#[doc(hidden)]
pub use garden_engine::rdf_wire_materializer;
#[doc(hidden)]
pub use garden_engine::rdf_workspace_entity_triples;
#[doc(hidden)]
pub use garden_engine::rdf_workspace_materializer;
#[doc(hidden)]
pub use garden_engine::rdf_workspace_store_materializer;
#[doc(hidden)]
pub use garden_engine::rdf_workspace_terms;
#[doc(hidden)]
pub use garden_engine::rdf_workspace_values;
#[doc(hidden)]
pub use garden_engine::request_actor;
#[doc(hidden)]
pub use garden_engine::restore_guard;
#[doc(hidden)]
pub use garden_engine::runtime_capabilities;
#[doc(hidden)]
pub use garden_engine::runtime_config;
#[doc(hidden)]
pub use garden_engine::salience_mcp_inputs;
#[doc(hidden)]
pub use garden_engine::salience_mcp_valuation;
#[doc(hidden)]
pub use garden_engine::salience_rdf_materializer;
#[doc(hidden)]
pub use garden_engine::salience_route_inputs;
#[doc(hidden)]
pub use garden_engine::salience_score_projection;
#[doc(hidden)]
pub use garden_engine::salience_score_values;
#[doc(hidden)]
pub use garden_engine::salience_value_config;
#[doc(hidden)]
pub use garden_engine::salience_value_scoring;
#[doc(hidden)]
pub use garden_engine::salience_value_store;
#[doc(hidden)]
pub use garden_engine::salience_wire_context;
#[doc(hidden)]
pub use garden_engine::scene_wire;
#[doc(hidden)]
pub use garden_engine::search_lexical_projection;
#[doc(hidden)]
pub use garden_engine::self_update;
#[doc(hidden)]
#[cfg(not(feature = "desktop"))]
pub use garden_engine::selfhost;
#[doc(hidden)]
pub use garden_engine::semantic_embedder_backend;
#[doc(hidden)]
pub use garden_engine::semantic_index;
#[doc(hidden)]
pub use garden_engine::semantic_index_paths;
#[doc(hidden)]
pub use garden_engine::semantic_index_status;
#[doc(hidden)]
pub use garden_engine::semantic_index_utils;
#[doc(hidden)]
pub use garden_engine::semantic_model_catalog;
#[doc(hidden)]
pub use garden_engine::semantic_model_remote;
#[doc(hidden)]
pub use garden_engine::semantic_model_runtime;
#[doc(hidden)]
pub use garden_engine::semantic_model_state;
#[doc(hidden)]
pub use garden_engine::semantic_model_status;
#[doc(hidden)]
pub use garden_engine::semantic_model_status_types;
#[doc(hidden)]
pub use garden_engine::semantic_models;
#[doc(hidden)]
pub use garden_engine::semantic_search_projection;
#[doc(hidden)]
pub use garden_engine::source_pull_budget;
#[doc(hidden)]
pub use garden_engine::source_sync;
#[doc(hidden)]
pub use garden_engine::sparql_admission;
#[doc(hidden)]
pub use garden_engine::sparql_authored_update;
#[doc(hidden)]
pub use garden_engine::sparql_cursor;
#[doc(hidden)]
pub use garden_engine::storage;
#[doc(hidden)]
pub use garden_engine::storage_atomic;
#[doc(hidden)]
pub use garden_engine::storage_file_ops;
#[doc(hidden)]
pub use garden_engine::storage_format;
#[doc(hidden)]
pub use garden_engine::telemetry;
#[doc(hidden)]
pub use garden_engine::test_support;
#[doc(hidden)]
pub use garden_engine::text_utils;
#[doc(hidden)]
pub use garden_engine::time_travel_paths;
#[doc(hidden)]
pub use garden_engine::time_travel_restore_service;
#[doc(hidden)]
pub use garden_engine::time_travel_service;
#[doc(hidden)]
pub use garden_engine::time_travel_store;
#[doc(hidden)]
pub use garden_engine::time_travel_types;
#[doc(hidden)]
pub use garden_engine::verbalize;
#[doc(hidden)]
pub use garden_engine::visitor_fence_routes;
#[doc(hidden)]
pub use garden_engine::web_fetch;
#[doc(hidden)]
pub use garden_engine::wire_predicates;
#[doc(hidden)]
pub use garden_engine::wire_state;
#[doc(hidden)]
pub use garden_engine::wire_traversal_payloads;
#[doc(hidden)]
pub use garden_engine::workflow_book_mcp;
#[doc(hidden)]
pub use garden_engine::workflow_run_mcp;
#[doc(hidden)]
pub use garden_engine::workspace_entity_projection;
#[doc(hidden)]
pub use garden_engine::workspace_record_store;
#[doc(hidden)]
pub use garden_engine::ydoc_paths;
#[doc(hidden)]
pub use garden_engine::youtube_transcript_format;
#[doc(hidden)]
pub use garden_engine::youtube_transcript_service;
#[doc(hidden)]
pub use garden_engine::youtube_transcript_sources;

// Names the app's own modules reach as `crate::<name>`; they were `use` lines of the old crate root.
use garden_engine::profile_service::get_profile;

// The app's own modules.
pub mod agent_self_image;
pub mod agent_status;
pub mod artifact_ingest_service;
pub mod artifact_mcp_service;
pub mod artifact_text_layer;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod artifact_text_layer_tests;
pub mod artifact_text_service;
pub mod artifact_upload_service;
pub mod backlinks_service;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod backlinks_store_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod block_contract_store_tests;
pub mod cell_graph_boundary;
pub mod chat_persistence;
pub mod conversation_archive;
pub mod crdt_engine;
pub mod custom_css;
pub mod datasheet_facts;
pub mod datasheet_import;
pub mod document_create_once_mcp;
pub mod document_digest_service;
pub mod document_history_mcp;
pub mod document_history_service;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod document_kind_store_tests;
pub mod document_legacy_history;
pub mod document_mutation_service;
pub mod document_projection_service;
pub mod document_rendering;
pub mod document_ydoc_projection;
pub mod durable_plane;
pub mod emporium;
pub mod emporium_mcp_surface;
pub mod entity_find;
pub mod entity_index;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod fence_tests;
pub mod file_search;
pub mod flow_board_mcp;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod forward_restore_store_tests;
pub mod geist_memory_backfill;
pub mod geist_memory_recall_service;
pub mod geist_memory_service;
pub mod geist_projection_document;
pub mod geist_service;
pub mod geist_song_blocks;
pub mod geist_song_projection;
pub mod geist_song_rdf;
pub mod geist_song_service;
pub mod geist_song_store;
pub mod graph_intuition_mcp;
pub mod graph_maintenance_service;
pub mod graph_projection_service;
pub mod graph_rdf_terms;
pub mod hosted_credentials;
pub mod hosted_entity_payloads;
pub mod hosted_entity_read_service;
pub mod hosted_entity_service;
pub mod hosted_mode;
pub mod hosted_search_projection;
pub mod hosted_wire_projection;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod idless_blocks_tests;
pub mod ingestion_approaches;
#[cfg(test)]
mod integrity_mcp_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod json_text_face_store_tests;
pub mod lme_recall_benchmark;
pub mod local_crdt_jobs;
#[cfg(test)]
mod local_job_registry_tests;
pub mod local_provider_keys;
pub mod local_service_host;
pub mod loopback_agent_memory;
pub mod loopback_ai_routes;
pub mod loopback_artifact_ingest_routes;
pub mod loopback_artifact_routes;
pub mod loopback_backlinks_routes;
pub mod loopback_batch_routes;
#[cfg(feature = "headless")]
pub mod loopback_capture_identity;
pub mod loopback_client_tokens;
pub mod loopback_commit_routes;
pub mod loopback_core_routes;
pub mod loopback_crdt_routes;
pub mod loopback_custom_css_routes;
pub mod loopback_document_history_routes;
pub mod loopback_document_routes;
pub mod loopback_entity_routes;
pub mod loopback_files_routes;
pub mod loopback_graph_export_routes;
pub mod loopback_graph_inputs;
pub mod loopback_graph_job_routes;
pub mod loopback_graph_preflight_routes;
pub mod loopback_graph_routes;
pub mod loopback_graph_workspace_routes;
pub mod loopback_hosted_document_mutation_routes;
pub mod loopback_hosted_document_read_routes;
pub mod loopback_hosted_graph_lifecycle_routes;
pub mod loopback_hosted_graph_read_routes;
pub mod loopback_image_routes;
pub mod loopback_import_job_response;
pub mod loopback_import_routes;
pub mod loopback_import_uploads;
pub mod loopback_ingestion_routes;
pub mod loopback_job_responses;
pub mod loopback_manifest_command;
pub mod loopback_mcp_routes;
pub mod loopback_navigation_read_routes;
pub mod loopback_navigation_routes;
pub mod loopback_pdf_ingest_routes;
pub mod loopback_rdf_import_routes;
pub mod loopback_rdf_routes;
pub mod loopback_restore_routes;
pub mod loopback_router;
pub mod loopback_salience_routes;
pub mod loopback_self_host_routes;
pub mod loopback_semantic_routes;
pub mod loopback_server;
pub mod loopback_service_routes;
pub mod loopback_time_travel_routes;
pub mod loopback_web_import_routes;
pub mod loopback_wire_routes;
pub mod loopback_workspace_document_routes;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod markdown_fidelity_store_tests;
pub mod mcp_block_mutation_service;
pub mod mcp_delete_service;
pub mod mcp_dispatch_registry;
pub mod mcp_graph_service;
pub mod mcp_job_service;
pub mod mcp_result_envelope;
pub mod mcp_search_service;
pub mod mcp_tool_dispatch;
pub mod mcp_wire_payloads;
pub mod mcp_wire_read_service;
pub mod mcp_workspace_delete_targets;
pub mod mcp_workspace_mutation_service;
pub mod mcp_workspace_payloads;
#[cfg(all(test, feature = "headless"))]
mod meaningful_objects_fixture;
pub mod memory_semantic_recall_service;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod minimal_edit_store_tests;
pub mod multipart_pending_upload;
pub mod observatory;
#[cfg(feature = "desktop")]
pub mod onboarding_service;
pub mod orientation_service;
pub mod pdf_docling_job;
pub mod pdf_docling_runtime_manifest;
pub mod pdf_ingest_job_types;
pub mod pdf_ingest_jobs;
pub mod pdf_ingest_payloads;
pub mod pdf_ingest_submission;
pub mod pdf_ingest_upload;
pub mod pdf_ingestion_commands;
pub mod pdf_parsers;
pub mod pdf_pipeline;
pub mod pdf_pipeline_config;
pub mod pdf_pipeline_descriptors;
pub mod pdf_pipeline_python_runtime;
pub mod pdf_pipeline_resolution;
pub mod pdf_pipeline_runtime;
pub mod pdf_pymupdf_job;
pub mod pdf_runtimes;
pub mod public_mode;
pub mod rdf_import_service;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod read_cold_paths_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod restore_point_dedupe_store_tests;
pub mod salience_config_projection;
pub mod salience_important_blocks;
pub mod salience_route_service;
pub mod salience_service;
pub mod scan_text_service;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod schema_discipline_tests;
pub mod search_projection_service;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod selfhost_sparql_paging_tests;
pub mod semantic_embedder;
pub mod semantic_index_progress;
pub mod semantic_index_refresh;
pub mod semantic_index_refresh_jobs;
pub mod semantic_mcp_inputs;
pub mod semantic_model_prepare_jobs;
pub mod semantic_reasoner;
pub mod semantic_relation;
pub mod semantic_scaffold;
pub mod semantic_scaffold_rdf;
pub mod semantic_search_service;
pub mod semantic_service;
pub mod service_mcp;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod source_pull_tree_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod sparql_lease_tests;
pub mod swarm_mcp;
pub mod swarm_read;
pub mod swarm_store;
#[cfg(test)]
mod swarm_store_tests;
pub mod tauri_runtime;
#[cfg(test)]
mod test_support_reach_tests;
pub mod time_travel_interval_scheduler;
pub mod time_travel_mcp;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod typed_objects_tests;
pub mod visitor_fence;
pub mod whiteboard;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod whiteboard_blocks_store_tests;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod whiteboard_lane_store_tests;
#[cfg(feature = "desktop")]
pub mod window_settings;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod wire_iri_store_tests;
pub mod wire_projection_service;
pub mod wire_traversal_service;
pub mod workflow_authoring_mcp;
pub mod workflow_plan_mcp;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod workflow_plan_tests;
pub mod workspace_document_projection;
pub mod workspace_projection_service;
#[cfg(all(test, feature = "headless", not(feature = "desktop")))]
mod write_placement_store_tests;

/// Entry points for the headless `gardend` cell binary: the engine's facade, plus what needs the app (runtime mode, core
/// setup, readiness, the loopback manifest, the supervised local services).
#[cfg(not(feature = "desktop"))]
pub mod headless {
    use crate::app_runtime::Manager;

    pub use garden_engine::headless::*;

    pub use crate::hosted_mode::RuntimeMode;

    /// Full core setup (profile lock, managed state, loopback server,
    /// CRDT recovery, scheduler) on a native headless handle.
    pub fn setup(
        handle: &crate::app_runtime::AppHandle,
    ) -> Result<RuntimeMode, Box<dyn std::error::Error>> {
        crate::tauri_runtime::setup_core(handle)
    }

    /// Await recovered-work drain and successful loopback API exposure. Core
    /// setup returns before that asynchronous headless bootstrap completes.
    pub async fn wait_until_ready(handle: &crate::app_runtime::AppHandle) -> Result<(), String> {
        crate::tauri_runtime::wait_for_headless_readiness(handle).await
    }

    /// Start the local services this gardend is configured to supervise
    /// (`GARDEN_<ID>_MANIFEST`, `GARDEN_SERVICES_DIR`, or `services/<id>/`
    /// beside the binary: Choreograph today). Never in a hosted cell; with
    /// nothing configured it does nothing.
    /// Returns one line per service for the log. Call once the API is ready.
    pub fn autostart_local_services(handle: &crate::app_runtime::AppHandle) -> Vec<String> {
        let Some(state) =
            handle.try_state::<std::sync::Arc<crate::loopback_state::LoopbackState>>()
        else {
            return Vec::new();
        };
        let state = state.inner().clone();
        crate::local_service_host::autostart_local_services(
            &state.services,
            &state.app,
            &state.manifest,
            state.cell_graph.is_enabled(),
        )
    }

    /// Stop every supervised local service and its whole process group, and
    /// start none again: gardend's exit path. Blocks up to the stop grace.
    pub fn stop_local_services(handle: &crate::app_runtime::AppHandle) {
        if let Some(state) =
            handle.try_state::<std::sync::Arc<crate::loopback_state::LoopbackState>>()
        {
            state.inner().services.shutdown();
        }
    }

    /// Gardend's clean exit: remove `<profile>/loopback.json` if it still
    /// names this process (a crash leaves it). `Ok(true)` when removed.
    pub fn remove_own_loopback_manifest(
        handle: &crate::app_runtime::AppHandle,
    ) -> Result<bool, String> {
        crate::loopback_server::remove_own_loopback_manifest(handle)
    }
}

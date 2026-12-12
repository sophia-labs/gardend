//! Internal to the garden workspace: no API or stability promise; items are pub so sibling crates can reach them.
#![recursion_limit = "512"]

pub mod active_documents;
#[doc(hidden)]
pub use garden_base::app_error;
#[doc(hidden)]
pub use garden_base::app_error_codes;
#[doc(hidden)]
pub use garden_base::app_runtime;
pub mod artifact_ingest_payloads;
pub mod artifact_ingest_title;
pub mod artifact_kinds;
pub mod artifact_revisions;
pub mod artifact_text_service;
#[doc(hidden)]
#[cfg(feature = "headless")]
pub use garden_store::capture_event;
#[doc(hidden)]
pub use garden_store::cell_boot;
/// `garden_store::cell_durability`, and its tests that reach the engine.
pub mod cell_durability {
    pub use garden_store::cell_durability::*;

    #[cfg(test)]
    mod engine_tests;
}
#[doc(hidden)]
pub use garden_base::cell_durability_trace;
pub mod cell_graph_boundary;
#[doc(hidden)]
pub use garden_base::cell_lifecycle;
#[doc(hidden)]
pub use garden_store::cell_lease;
pub mod cell_registry_authority;
pub mod agent_claim;
#[doc(hidden)]
pub use garden_base::clock;
pub mod comment_authorship;
pub mod comment_reader_keys;
pub mod crdt_engine;
pub mod crdt_operation_audit;
pub mod crdt_operation_journal;
pub mod crdt_operation_queue;
#[doc(hidden)]
pub use garden_base::crdt_operation_types;
pub mod crdt_projection_flush;
pub mod crdt_queue;
pub mod crdt_timing;
pub mod custom_css;
pub mod datasheet_identity;
pub mod datasheet_keyvalues;
pub mod document_block_projection;
pub mod document_block_rendering;
pub mod document_comments_read;
pub mod document_delete_service;
pub mod document_digest_connections;
pub mod document_export_http;
pub mod document_export_rendering;
pub mod document_history_file_store;
pub mod document_history_hosted;
pub mod document_history_persistence;
pub mod document_history_projection;
pub mod document_history_service;
pub mod document_history_store;
pub mod document_hosted_projection;
pub mod document_hosted_write_payloads;
pub mod document_incarnation_store;
pub mod document_mcp_blocks;
pub mod document_mcp_service;
#[doc(hidden)]
pub use garden_base::duration_text;
#[doc(hidden)]
pub use garden_store::document_mcp_write_payloads;
pub mod loopback_ledger_routes;
pub mod self_update;
/// `gardend serve|url|token|service`: running your own Sophia.
#[cfg(not(feature = "desktop"))]
pub mod selfhost;
#[doc(hidden)]
pub use garden_base::storage_format;
#[doc(hidden)]
pub use garden_base::telemetry;
// ADDITIVE Meaningful-Object projection path — a parallel, tested alternative to
// the production materializer. `save_document` does NOT call it (it is exercised
// by the parity tests + is the drop-in a future switch would use), so its public
// API reads as dead code in non-test builds; that is by design.
pub mod document_body_availability;
#[allow(dead_code)]
pub mod document_meaningful_object;
pub mod document_paths;
pub mod document_persistence_service;
pub mod document_record_store;
pub mod document_service;
pub mod document_sidecar_store;
pub mod document_tombstone_store;
pub mod document_trash_service;
pub mod document_types;
/// The `DurablePlane` seam: where a cell's state survives (cloud-4 storage design). It is `garden_store::durable_plane`,
/// and what of it stays in the engine: the cell's own tasks (`cell`: the checkpointer and the stop sequence flush the
/// app's rooms) and the tests that reach the engine (`joined::tests`). Its tests that reach the app (`cold_tests`,
/// `engine_tests`, `tests`) are declared by garden-app's `durable_plane` (S3).
pub mod durable_plane {
    pub use garden_store::durable_plane::*;

    pub mod cell;

    /// `garden_store::durable_plane::joined`, and its tests (one drives the engine's rooms).
    pub mod joined {
        pub use garden_store::durable_plane::joined::*;

        #[cfg(test)]
        mod tests;
    }
}
/// The board layout engine (ELK on QuickJS), used by the whiteboard's `layout` move.
pub mod elk;
pub mod emporium;
pub mod entity_embedder;
pub mod entity_index;
pub mod entity_verbalize;
pub mod files_service;
pub mod flow_board;
pub mod flow_board_reconcile;
pub mod geist_memory_archive;
pub mod geist_memory_rdf;
pub mod geist_memory_service;
pub mod geist_memory_store;
pub mod geist_song_lines;
pub mod graph_backup;
pub mod graph_catalog_projection;
pub mod graph_catalog_store;
pub mod graph_duplicate_service;
pub mod graph_duplicate_storage;
pub mod graph_metadata_materializer;
pub mod graph_paths;
pub mod graph_record_store;
pub mod graph_service;
pub mod graph_usage_service;
pub mod hosted_navigation_projection;
pub mod hosted_oauth;
#[doc(hidden)]
pub use garden_base::ids;
pub mod ingestion_approach_static;
pub mod ingestion_approach_types;
/// The write journal behind the durable plane (cloud-4 storage design, section 5 row 4). It is `garden_store::journal`,
/// and `derive`: replay's document finisher, which needs the engine's projection.
pub mod journal {
    pub use garden_store::journal::*;

    pub mod derive;
}
#[doc(hidden)]
pub use garden_base::json_utils;
#[doc(hidden)]
pub use garden_store::jsonl_mutation_lock;
pub mod kg_ultra_intuition_mo;
pub mod local_job_db;
pub mod local_job_record_builder;
pub mod local_job_registry;
pub mod local_job_results;
pub mod local_job_store;
pub mod local_job_transitions;
pub mod local_job_types;
pub mod local_jobs;
pub mod local_service_host;
pub mod loopback_agent_memory;
pub mod loopback_audit_log;
pub mod pdf_source;
pub mod pdf_source_wire;
// `pub` (not plain `mod`, unlike every sibling here): `tests/observatory_authority.rs`
// is a separate integration-test crate and needs a real path to the harness
// functions inside. See `observatory/mod.rs` for why this is safe (a
// curated bridge, not a general publicity grant — mirrors `pub mod headless`
// below).
// Depends on `capture_event` (headless-only): normalizes the
// gateway-forwarded `x-sophia-capture-identity` header into cell request
// scope. See plans/observatory-capture-phase1-spine-spec-20260718.md.
pub mod loopback_client_token_audit;
pub mod loopback_client_token_records;
pub mod loopback_client_token_scope_resolution;
pub mod loopback_client_token_service;
pub mod loopback_client_token_store;
pub mod loopback_client_token_types;
pub mod loopback_document_inputs;
pub mod loopback_door;
pub mod loopback_hocuspocus_routes;
pub mod loopback_http;
pub mod loopback_knowledge_scopes;
pub mod loopback_navigation_payloads;
pub mod loopback_scope_catalog;
pub mod loopback_scope_types;
pub mod loopback_scopes;
pub mod loopback_self_host;
pub mod loopback_self_host_routes;
pub mod loopback_service_routes;
// Service settings on the control plane share `gardend service`'s own code, which is gardend's alone.
#[cfg(not(feature = "desktop"))]
pub mod loopback_service_settings;
pub mod loopback_session_door;
pub mod loopback_state;
pub mod loopback_system_scopes;
pub mod loopback_token_grants;
pub mod loopback_workspace_scopes;
#[doc(hidden)]
pub use garden_base::mcp_arg_utils;
pub mod mcp_block_payloads;
pub mod mcp_rpc_protocol;
pub mod mcp_tool_registry;
pub mod mcp_utils;
pub mod mcp_workspace_comment_payloads;
pub mod mcp_workspace_crdt_service;
pub mod mcp_workspace_raw_payloads;
pub mod model_setup_paths;
// First-launch onboarding (welcome-graph seed). Desktop-only: the seed command
// is wired through the native invoke-handler and the bundled archive
// (`include_bytes!` of onboarding-v2.tar.gz) has no role in a headless cell,
// which is seeded by the platform rather than a bundled welcome graph.
pub mod graph_incarnation_admission;
pub mod omphalos;
#[cfg(feature = "desktop")]
pub mod onboarding_archive;
pub mod operation_completion_ledger;
pub mod original_file_access_tokens;
pub mod original_file_http;
pub mod original_file_manifest_store;
pub mod original_file_service;
pub mod original_file_storage;
pub mod original_file_types;
pub mod page_fit;
pub mod paths;
pub mod pdf_ocr_text_layer;
pub mod pdf_pipeline_catalog;
pub mod pdf_pipeline_engine_specs;
pub mod pdf_runtime_processes;
pub mod pending_upload_paths;
pub mod pending_upload_service;
pub mod process_utils;
pub mod profile_lock;
pub mod profile_metadata_db;
#[doc(hidden)]
pub use garden_base::profile_paths;
#[doc(hidden)]
pub use garden_store::profile_rdf_store_service;
pub mod profile_service;
pub mod public_mode;
#[doc(hidden)]
pub use garden_base::rdf;
#[doc(hidden)]
pub use garden_base::rdf_authority;
pub mod rdf_document_tree;
pub mod rdf_document_tree_terms;
pub mod rdf_document_tree_text;
pub mod rdf_lane_fence;
pub mod rdf_mcp_inputs;
pub mod rdf_query_service;
pub mod rdf_record_materializer;
pub mod rdf_seed_service;
pub mod rdf_service;
#[doc(hidden)]
pub use garden_store::rdf_store_service;
pub mod rdf_wire_materializer;
pub mod rdf_workspace_entity_triples;
pub mod rdf_workspace_materializer;
pub mod rdf_workspace_store_materializer;
pub mod rdf_workspace_terms;
pub mod rdf_workspace_values;
pub mod request_actor;
pub mod restore_guard;
pub mod runtime_capabilities;
#[doc(hidden)]
pub use garden_base::runtime_config;
pub mod salience_mcp_inputs;
pub mod salience_mcp_valuation;
pub mod salience_rdf_materializer;
pub mod salience_route_inputs;
pub mod salience_score_projection;
pub mod salience_score_values;
pub mod salience_value_config;
pub mod salience_value_scoring;
pub mod salience_value_store;
pub mod salience_wire_context;
pub mod scene_wire;
pub mod search_lexical_projection;
pub mod semantic_embedder_backend;
pub mod semantic_index;
pub mod semantic_index_paths;
pub mod semantic_index_status;
pub mod semantic_index_utils;
pub mod semantic_model_catalog;
pub mod semantic_model_remote;
pub mod semantic_model_runtime;
pub mod semantic_model_state;
pub mod semantic_model_status;
pub mod semantic_model_status_types;
pub mod semantic_models;
pub mod semantic_search_projection;
pub mod source_pull_budget;
pub mod source_sync;
pub mod sparql_admission;
pub mod sparql_cursor;
#[doc(hidden)]
pub use garden_base::storage_atomic;
#[doc(hidden)]
pub use garden_store::storage;
#[doc(hidden)]
pub use garden_store::storage_file_ops;
pub mod test_support;
#[doc(hidden)]
pub use garden_base::text_utils;
pub mod time_travel_paths;
pub mod time_travel_restore_service;
pub mod time_travel_service;
pub mod time_travel_store;
pub mod time_travel_types;
pub mod verbalize;
pub mod visitor_fence;
pub mod web_fetch;
// Native title-bar appearance (macOS overlay/frameless modes). GUI-only: pulls
// Tauri webview/window APIs (WebviewWindowBuilder, ns_window, objc2), so it is
// excluded from the headless cell build.
pub mod whiteboard;
pub mod wire_predicates;
pub mod wire_state;
pub mod wire_traversal_payloads;
pub mod workflow_book_mcp;
pub mod workflow_run_mcp;
pub mod workspace_entity_projection;
pub mod workspace_record_store;
#[doc(hidden)]
pub use garden_base::ydoc_paths;
pub mod youtube_transcript_format;
pub mod youtube_transcript_service;
pub mod youtube_transcript_sources;

// Names the engine's own modules reach as `crate::<name>`; they were `use` lines of the old crate root, beside `run()`.
use document_types::BlockSnapshot;
use profile_service::get_profile;

#[cfg(not(feature = "desktop"))]
/// Entry points for the headless `gardend` cell binary.
#[cfg(not(feature = "desktop"))]
pub mod headless {
    use crate::app_runtime::Manager;

    pub use crate::telemetry::init as init_telemetry;

    /// Construct the native headless application shell. It owns the managed
    /// state registry shared by all cloned handles and has no GUI lifecycle.
    pub fn new_app() -> crate::app_runtime::App {
        crate::app_runtime::App::new()
    }

    /// Tokio facade used by the Gardend process and the core service layer.
    pub use crate::app_runtime::async_runtime;

    /// Shutdown: write every websocket room that still holds changes the
    /// sidecar lacks (the group-commit tail), directory entries included.
    /// Returns how many rooms were written. Call after admitted work has
    /// drained and before the final durable flush.
    pub async fn flush_dirty_rooms(handle: &crate::app_runtime::AppHandle) -> usize {
        match handle.try_state::<crate::crdt_engine::rooms::RoomRegistry>() {
            Some(registry) => registry.flush_dirty_rooms().await,
            None => 0,
        }
    }

    /// Give the selected durable plane the app's websocket rooms. A journaled plane
    /// (`GARDEN_STORAGE=object`) flushes them at every checkpoint between the journal seal
    /// and the capture (cloud-4 storage design section 4.2 step 2), and refuses to
    /// checkpoint until they are registered. Call once, after `setup`. The other planes keep
    /// no journal and ignore it.
    pub fn register_rooms_with_plane(
        plane: &crate::durable_plane::PlaneSelection,
        handle: &crate::app_runtime::AppHandle,
    ) {
        plane.register_rooms(std::sync::Arc::new(crate::crdt_engine::rooms::HostedRooms(
            handle.clone(),
        )));
    }

    /// On an object boot that found nothing of its graph (no checkpoint, an empty journal),
    /// create the graph the cell was started for (`GARDEN_CELL_GRAPH_ID`), so the cell comes
    /// up with it present, as a graph's first wake should. Call once, after `setup` and
    /// `register_rooms_with_plane`. Returns the graph created, if any; every other plane and
    /// boot does nothing.
    pub fn create_pristine_cell_graph(
        plane: &crate::durable_plane::PlaneSelection,
        handle: &crate::app_runtime::AppHandle,
    ) -> Result<Option<String>, String> {
        let Some(graph_id) = plane.pristine_cell_graph() else {
            return Ok(None);
        };
        if graph_id.trim().is_empty() {
            return Ok(None);
        }
        let graph_dir = crate::profile_paths::graphs_dir(handle)?.join(&graph_id);
        if graph_dir.join("graph.json").is_file() {
            return Ok(None);
        }
        match crate::graph_service::create_graph_service(
            handle,
            crate::graph_service::CreateGraphInput {
                graph_id: Some(graph_id.clone()),
                title: graph_id.clone(),
                description: None,
                operation_id: None,
            },
        ) {
            Ok(_) => Ok(Some(graph_id)),
            // A client reached the API first and created it: the graph is present.
            Err(_) if graph_dir.join("graph.json").is_file() => Ok(None),
            Err(error) => Err(format!("create the cell's graph {graph_id}: {error}")),
        }
    }

    /// Pay every owed full flush now (barrier-only persists reach the media), synchronously. Gardend's final
    /// durable flush calls this at exit; `flush_dirty_rooms` already does.
    pub fn flush_ordered_writes() -> Result<(), String> {
        crate::storage_atomic::flush_now().map_err(|error| error.to_string())
    }

    /// Strongly consistent minimal-registry read. Gardend calls this before
    /// durable hydrate so an unknown/tombstoned/stale binding cannot touch
    /// storage.
    pub fn preflight_cell_registry() -> Result<(), String> {
        crate::cell_registry_authority::preflight_before_storage().map(|_| ())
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

    /// Warm-open this cell's own graph store so the process-wide store cache
    /// is populated BEFORE the durable flusher's first exclusive
    /// lifecycle-gate window. `rdf_store_service::open_graph_store`'s
    /// cache-hit path is deliberately gate-free (see its module doc), so
    /// after this one call every SPARQL/Emporium open resolves without
    /// waiting on `rdf_store_lifecycle_gate()`. Without it, the first
    /// post-hydration query on a fat cell blocks inside `open_graph_store`
    /// for the whole boot-flush plain-file walk while holding its admission
    /// permit and graph persistence lease, starving every later caller.
    /// Resolves the SAME `Arc<Store>` the request path uses (process-wide
    /// cache keyed by path), never a second competing handle; safe to call
    /// repeatedly.
    pub fn warm_open_cell_graph_store(
        handle: &crate::app_runtime::AppHandle,
        graph_id: &str,
    ) -> Result<(), String> {
        let graph_dir = crate::graph_paths::existing_graph_dir(handle, graph_id)?;
        crate::rdf_store_service::open_graph_store(&graph_dir).map(|_| ())
    }

    /// Durable-plane hydrate/flush machinery for the EFS cell pattern.
    /// Active only when `GARDEN_DURABLE_DIR` is set; see `cell_durability`.
    /// The plane itself is selected through `select_plane_from_env` (see
    /// `durable_plane`).
    pub mod durability {
        pub use crate::cell_durability::{
            boot_repair, current_write_epoch, flush, flush_forced, flush_forced_detailed,
            flush_forced_detailed_with_trigger, flush_forced_with_trigger, flush_scheduled,
            flush_scheduled_with_trigger, hydrate, hydrate_detailed, set_durable_dirs,
            BootRepairOutcome, DirtyFlushScheduler, FlushAttemptOutcome, FlushOutcome, HydrateMode,
            HydrateOutcome, SchedulerAction,
        };
        pub use crate::cell_durability_trace::FlushTrigger;
        pub use crate::durable_plane::{
            JournalStop, PlaneKind, PlaneSelection, PlaneSelectionError, STORAGE_ENV,
        };

        /// `durable_plane::select_plane`, with the engine's document finisher given to a
        /// journaled plane (`PlaneSelection::with_document_finisher`): its replay makes the
        /// document records it wrote whole, and their derived files true, again
        /// (`journal::derive::finish_document_record`, which the store cannot name).
        pub fn select_plane(
            storage: Option<&str>,
            durable_dir: Option<&std::path::Path>,
        ) -> Result<PlaneSelection, PlaneSelectionError> {
            crate::durable_plane::select_plane(storage, durable_dir).map(|plane| {
                plane.with_document_finisher(crate::journal::derive::finish_document_record)
            })
        }

        /// `durable_plane::select_plane_from_env`, with the engine's document finisher (see
        /// [`select_plane`]). gardend selects its plane here.
        pub fn select_plane_from_env(
            durable_dir: Option<&std::path::Path>,
        ) -> Result<PlaneSelection, PlaneSelectionError> {
            crate::durable_plane::select_plane_from_env(durable_dir).map(|plane| {
                plane.with_document_finisher(crate::journal::derive::finish_document_record)
            })
        }
    }

    /// Closed, content-free Observatory testimony emitted by a headless cell.
    pub mod testimony {
        pub use crate::capture_event::{
            install_process_writer, ActivityCounts, BootFailureStage, BootMode, CaptureWriter,
            DependencyDetailCode, ErrorCode, FailedFinalFlush, FlushMeasurements, FlushMode,
            SnapshotId, StopReason, SuccessfulFinalFlush,
        };
    }

    /// Cross-process write lease client (U8 bridge lease, spec §3.3). Active
    /// only when both `GARDEN_DURABLE_DIR` and `GARDEN_DURABLE_EPOCH` are
    /// set; see `cell_lease`.
    pub mod lease {
        pub use crate::cell_lease::{
            handle, init, FirstRenew, InitOutcome, LeaseMode, PublishError, PublishPhase,
            PublishRefusalCode, TerminalReason, WriteLease,
        };
    }

    /// A cell that comes and goes on the object plane (cloud-4): its boot phases and readiness,
    /// periodic checkpoints, the stop sequence and its exit codes (`docs/durable-plane.md`,
    /// "The cell's life on the object plane").
    pub mod cell {
        pub use crate::cell_boot::{
            arm, armed, enter, is_ready, mark_ready, mark_stopping, phase, serve_boot_status,
            timings, BootTimings, CellPhase,
        };
        pub use crate::durable_plane::cell::{
            exit, reproject_replayed_documents, run_checkpointer, stop_cell, CheckpointPolicy,
            CheckpointReason, FinalCheckpoint, StopBudget, StopReport, BOOT_PROJECTION_WAIT_ENV,
            CHECKPOINT_JOURNAL_BYTES_ENV, CHECKPOINT_MAX_AGE_ENV, CHECKPOINT_RETRY_ENV,
            STOP_CHECKPOINT_ENV, STOP_DRAIN_ENV, STOP_SEAL_ENV,
        };
    }

    /// `gardend import-object`: an existing profile (a Sirin snapshot restored from restic) as an
    /// object-plane checkpoint, verified by hydrating it as a cell's boot would (cloud-4 move;
    /// `docs/object-plane.md`, "Importing a profile"). cloud4: IMPORT
    pub mod import_object {
        pub use crate::durable_plane::object::import::run;
    }

    /// Cell-local activity/quiescence authority used by the headless process.
    pub mod lifecycle {
        pub use crate::cell_lifecycle::{
            AdmissionClosed, BackgroundLease, CellActivitySnapshot, CellLifecycle, CellPhase,
            RequestLease, RequestVerified, SocketActivity, WebSocketLease,
        };

        pub fn tracker(handle: &crate::app_runtime::AppHandle) -> std::sync::Arc<CellLifecycle> {
            use crate::app_runtime::Manager;
            handle
                .state::<std::sync::Arc<CellLifecycle>>()
                .inner()
                .clone()
        }
    }
}

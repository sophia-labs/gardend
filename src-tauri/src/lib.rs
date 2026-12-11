//! The garden app: a thin shell over `garden-engine`. It holds the public face (the modules `tests/` and the
//! `gardend` example reach through `garden_lib::`) and `run()`, the Tauri entry point that names every command.
#![recursion_limit = "512"]

pub use garden_engine::{
    app_runtime, conversation_archive, crdt_engine, observatory, self_update, storage_format,
};
#[cfg(not(feature = "desktop"))]
pub use garden_engine::{headless, selfhost};

#[cfg(not(feature = "desktop"))]
pub fn run() {
    panic!(
        "garden desktop binary requires the `desktop` feature; use the `gardend` bin for headless"
    );
}

#[cfg(feature = "desktop")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(garden_engine::tauri_runtime::setup_native_app)
        // A command reached through a re-export (`document_service::delete_document`) is named at its definition: the
        // `__cmd__` macro beside it is not re-exported.
        .invoke_handler(tauri::generate_handler![
            garden_engine::runtime_capabilities::get_capabilities,
            garden_engine::profile_service::get_profile,
            garden_engine::hosted_mode::get_hosted_mode_config,
            garden_engine::hosted_mode::set_hosted_mode_config,
            garden_engine::hosted_mode::consume_hosted_mode_recovery_flag,
            garden_engine::hosted_credentials::get_hosted_credentials,
            garden_engine::hosted_credentials::store_hosted_credentials,
            garden_engine::hosted_credentials::clear_hosted_credentials,
            garden_engine::local_provider_keys::get_provider_keys,
            garden_engine::local_provider_keys::store_provider_key,
            garden_engine::local_provider_keys::delete_provider_key,
            garden_engine::local_provider_keys::provider_key_status,
            garden_engine::chat_persistence::chat_persist_session,
            garden_engine::chat_persistence::chat_load_sessions,
            garden_engine::chat_persistence::chat_load_session,
            garden_engine::chat_persistence::chat_delete_session,
            garden_engine::hosted_oauth::start_hosted_oauth_listener,
            garden_engine::hosted_oauth::stop_hosted_oauth_listener,
            garden_engine::loopback_manifest_command::get_loopback_manifest,
            garden_engine::loopback_audit_log::list_loopback_audit_events,
            garden_engine::loopback_client_tokens::list_loopback_client_tokens,
            garden_engine::loopback_client_tokens::create_loopback_client_token,
            garden_engine::loopback_client_tokens::revoke_loopback_client_token,
            garden_engine::graph_service::list_graphs,
            garden_engine::graph_service::create_graph,
            garden_engine::onboarding_service::seed_onboarding_graph,
            garden_engine::operation_completion_ledger::get_completion_entry,
            garden_engine::operation_completion_ledger::append_completion_entry_command,
            garden_engine::document_service::list_documents,
            garden_engine::document_service::create_document,
            garden_engine::document_service::read_document,
            garden_engine::document_delete_service::delete_document,
            garden_engine::document_service::read_workspace,
            garden_engine::document_persistence_service::save_workspace,
            garden_engine::document_persistence_service::save_workspace_ydoc_state,
            garden_engine::document_persistence_service::save_document,
            garden_engine::document_persistence_service::save_document_ydoc_state,
            garden_engine::active_documents::set_active_documents,
            garden_engine::original_file_service::save_original_file,
            garden_engine::original_file_service::save_original_file_manifest,
            garden_engine::original_file_service::adopt_pending_original_file,
            garden_engine::original_file_service::read_original_file,
            garden_engine::pending_upload_service::read_pending_upload_file,
            garden_engine::pending_upload_service::cleanup_pending_upload,
            garden_engine::rdf_service::run_sparql_query,
            garden_engine::rdf_service::run_sparql_update,
            garden_engine::rdf_service::load_rdf,
            garden_engine::rdf_service::load_rdf_dataset,
            garden_engine::rdf_service::dump_rdf,
            garden_engine::semantic_service::get_semantic_index_status,
            garden_engine::semantic_service::get_semantic_model_status,
            garden_engine::semantic_service::list_semantic_models,
            garden_engine::semantic_service::set_semantic_model_config,
            garden_engine::pdf_ingestion_commands::get_docling_runtime_status,
            garden_engine::pdf_ingestion_commands::get_pdf_ingestion_pipeline_status,
            garden_engine::pdf_ingestion_commands::set_pdf_ingestion_pipeline_config,
            garden_engine::pdf_ingestion_commands::list_ingestion_approaches,
            garden_engine::semantic_service::prepare_semantic_model,
            garden_engine::semantic_service::prepare_semantic_model_job,
            garden_engine::semantic_service::get_prepare_semantic_model_job,
            garden_engine::semantic_service::cancel_prepare_semantic_model_job,
            garden_engine::pdf_ingestion_commands::prepare_docling_runtime,
            garden_engine::semantic_service::start_semantic_index_refresh,
            garden_engine::semantic_service::get_semantic_index_refresh_job,
            garden_engine::semantic_service::cancel_semantic_index_refresh_job,
            garden_engine::semantic_service::refresh_semantic_index,
            garden_engine::semantic_search_service::semantic_search,
            garden_engine::semantic_reasoner::semantic_reason,
            garden_engine::crdt_queue::poll_crdt_operations,
            garden_engine::crdt_queue::complete_crdt_operation,
            garden_engine::window_settings::get_window_appearance,
            garden_engine::window_settings::set_window_appearance,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

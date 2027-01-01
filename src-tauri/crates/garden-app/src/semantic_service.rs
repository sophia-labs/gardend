use crate::app_runtime::AppHandle;
pub(super) use crate::semantic_embedder::semantic_model_status;
pub(super) use crate::semantic_index_refresh::{
    submit_semantic_index_refresh_job, RefreshSemanticIndexInput,
};
pub(super) use crate::semantic_index_status::remove_document_from_semantic_index;
pub use crate::semantic_reasoner::{semantic_reason, SemanticReasonInput};
pub use crate::semantic_search_service::{semantic_search, SemanticSearchInput};
use crate::{
    app_error::{AppError, AppResult},
    paths::existing_graph_dir,
    profile_service::ensure_profile,
    semantic_embedder::{ensure_semantic_embedder, semantic_model_catalog},
    semantic_index::SemanticIndexStatus,
    semantic_index_status::semantic_index_status,
    semantic_models::{
        read_semantic_model_config, semantic_model_spec_by_id, write_semantic_model_config,
        write_semantic_model_setup_manifest, SemanticModelConfigInput, SemanticModelDescriptor,
        SemanticModelStatus,
    },
};

pub(super) fn get_semantic_index_status_service(
    app: &AppHandle,
    graph_id: String,
) -> AppResult<SemanticIndexStatus> {
    let graph_dir = existing_graph_dir(app, &graph_id).map_err(AppError::storage)?;
    semantic_index_status(app, &graph_dir, &graph_id).map_err(AppError::storage)
}

pub(super) fn get_semantic_model_status_service(app: &AppHandle) -> AppResult<SemanticModelStatus> {
    ensure_profile(app).map_err(AppError::storage)?;
    semantic_model_status(app)
}

pub(super) fn list_semantic_models_service(
    app: &AppHandle,
) -> AppResult<Vec<SemanticModelDescriptor>> {
    ensure_profile(app).map_err(AppError::storage)?;
    semantic_model_catalog(app)
}

pub(super) fn set_semantic_model_config_service(
    app: &AppHandle,
    input: SemanticModelConfigInput,
) -> AppResult<SemanticModelStatus> {
    ensure_profile(app).map_err(AppError::storage)?;
    write_semantic_model_config(app, &input.model_id, input.batch_size)
        .map_err(AppError::storage)?;
    semantic_model_status(app)
}

// Legacy synchronous prepare command. Blocks the Tauri runtime for the full
// model load (potentially minutes). Retained for tests/scripts that don't have
// a job-poll loop. New UI surfaces should use `prepare_semantic_model_job`.
pub fn prepare_semantic_model(app: AppHandle) -> Result<SemanticModelStatus, String> {
    prepare_semantic_model_service(&app).map_err(AppError::message)
}

pub(super) fn prepare_semantic_model_service(app: &AppHandle) -> AppResult<SemanticModelStatus> {
    ensure_profile(app).map_err(AppError::storage)?;
    ensure_semantic_embedder(app, true)?;
    let config = read_semantic_model_config(app).map_err(AppError::storage)?;
    let spec =
        semantic_model_spec_by_id(&config.selected_model_id).map_err(AppError::validation)?;
    write_semantic_model_setup_manifest(app, &spec).map_err(AppError::storage)?;
    semantic_model_status(app)
}

pub fn refresh_semantic_index(
    app: AppHandle,
    input: RefreshSemanticIndexInput,
) -> Result<SemanticIndexStatus, String> {
    crate::semantic_index_refresh::refresh_semantic_index_with_progress(
        &app,
        &input.graph_id,
        input.flush_boundary,
        None,
    )
}

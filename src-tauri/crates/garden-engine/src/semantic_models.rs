use serde::{Deserialize, Serialize};

pub use crate::semantic_model_catalog::semantic_model_spec_by_id;
pub use crate::semantic_model_state::{
    read_semantic_model_config, semantic_model_effective_batch_size, write_semantic_model_config,
    write_semantic_model_setup_manifest,
};
pub use crate::semantic_model_status::{
    semantic_model_catalog, semantic_model_status, SemanticModelDescriptor, SemanticModelStatus,
};

pub const SEMANTIC_INDEX_SCHEMA_VERSION: u32 = 1;
pub const SEMANTIC_MODEL_CACHE_POLICY: &str = "hf-hub-user-cache";

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SemanticModelConfigInput {
    pub model_id: String,
    #[serde(default)]
    pub batch_size: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SemanticModelSelectionConfig {
    pub schema_version: u32,
    pub selected_model_id: String,
    pub batch_size: Option<usize>,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SemanticModelSetupManifest {
    pub schema_version: u32,
    pub provider_id: String,
    pub model_id: String,
    pub hf_repo: String,
    pub dimensions: usize,
    pub max_tokens: usize,
    pub cache_policy: String,
    pub cache_path: String,
    pub prepared_at: String,
}

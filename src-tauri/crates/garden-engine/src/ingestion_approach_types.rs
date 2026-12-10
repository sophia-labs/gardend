use serde::Serialize;

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct IngestionApproachDescriptor {
    pub approach_id: String,
    pub label: String,
    pub family: String,
    pub status: String,
    pub runtime: String,
    pub file_types: Vec<String>,
    pub mime_types: Vec<String>,
    pub speed: String,
    pub fidelity: String,
    pub output: String,
    pub setup_required: bool,
    pub selectable: bool,
    pub default_for: Vec<String>,
    pub supports_ocr: bool,
    pub supports_tables: bool,
    pub supports_page_anchors: bool,
    pub supports_original_view: bool,
    pub supports_source_annotations: bool,
    pub dependency_summary: String,
    pub best_for: Vec<String>,
    pub limitations: Vec<String>,
}

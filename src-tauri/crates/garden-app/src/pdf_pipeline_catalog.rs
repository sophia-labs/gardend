pub use crate::pdf_pipeline_engine_specs::pdf_pipeline_engine_specs;

pub const PDF_PIPELINE_AUTO_ENGINE_ID: &str = "auto";
pub const PDF_FAST_TEXT_ENGINE_ID: &str = "pdf.fast-text";
pub const PDF_DOCLING_ENGINE_ID: &str = "pdf.docling-accurate";
pub const PDF_PYMUPDF_ENGINE_ID: &str = "pdf.pymupdf4llm";
pub const PDF_OCRMYPDF_ENGINE_ID: &str = "pdf.ocrmypdf-tesseract";
pub const PDF_GROBID_ENGINE_ID: &str = "pdf.grobid-paper";

#[derive(Debug, Clone, Copy)]
pub enum PdfEngineRuntimeKind {
    BuiltIn,
    Docling,
    PythonModuleOrUv {
        env_var: &'static str,
        module_name: &'static str,
        command_candidates: &'static [&'static str],
        uv_packages: &'static [&'static str],
    },
    CliCommands {
        commands: &'static [&'static str],
    },
    ServiceUrl {
        env_vars: &'static [&'static str],
    },
}

#[derive(Debug, Clone, Copy)]
pub struct PdfEngineSpec {
    pub engine_id: &'static str,
    pub label: &'static str,
    pub preference_label: &'static str,
    pub preference_description: &'static str,
    pub runtime: &'static str,
    pub role: &'static str,
    pub speed: &'static str,
    pub fidelity: &'static str,
    pub output: &'static str,
    pub implemented: bool,
    pub selectable: bool,
    pub auto_select: bool,
    pub auto_priority: u8,
    pub supports_ocr: bool,
    pub supports_tables: bool,
    pub supports_page_anchors: bool,
    pub supports_original_view: bool,
    pub supports_source_annotations: bool,
    pub best_for: &'static [&'static str],
    pub capabilities: &'static [&'static str],
    pub limitations: &'static [&'static str],
    pub setup_hint: Option<&'static str>,
    pub adapter_pending_reason: Option<&'static str>,
    pub runtime_kind: PdfEngineRuntimeKind,
}

pub fn known_pdf_pipeline_engine_ids() -> Vec<&'static str> {
    let mut ids = vec![PDF_PIPELINE_AUTO_ENGINE_ID];
    ids.extend(
        pdf_pipeline_engine_specs()
            .into_iter()
            .map(|spec| spec.engine_id),
    );
    ids
}

pub fn normalize_pdf_pipeline_engine_id(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        PDF_PIPELINE_AUTO_ENGINE_ID.to_string()
    } else {
        normalized
    }
}

pub fn validate_pdf_pipeline_engine_id(engine_id: &str) -> Result<(), String> {
    let known_engine_ids = known_pdf_pipeline_engine_ids();
    if known_engine_ids.iter().any(|known| *known == engine_id) {
        Ok(())
    } else {
        Err(format!(
            "unknown PDF ingestion engine '{engine_id}'. Expected one of: {}",
            known_engine_ids.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_pipeline_engine_ids_are_known() {
        let ids = known_pdf_pipeline_engine_ids();

        assert!(ids.contains(&PDF_FAST_TEXT_ENGINE_ID));
        assert!(ids.contains(&PDF_DOCLING_ENGINE_ID));
        assert!(ids.contains(&PDF_PYMUPDF_ENGINE_ID));
    }

    #[test]
    fn pdf_pipeline_engine_normalization_handles_empty_and_case() {
        assert_eq!(
            normalize_pdf_pipeline_engine_id(""),
            PDF_PIPELINE_AUTO_ENGINE_ID
        );
        assert_eq!(
            normalize_pdf_pipeline_engine_id(" PDF.PYMUPDF4LLM "),
            PDF_PYMUPDF_ENGINE_ID
        );
    }

    #[test]
    fn pdf_pipeline_engine_validation_rejects_unknown_values() {
        let error = validate_pdf_pipeline_engine_id("pdf.unknown")
            .expect_err("unknown engines should be rejected");

        assert!(error.contains("unknown PDF ingestion engine"));
    }
}

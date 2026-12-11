use crate::pdf_pipeline::PdfPipelineJobContext;
use std::path::PathBuf;

#[derive(Clone)]
pub struct DoclingPdfJobInput {
    pub graph_id: String,
    pub document_id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub pending_original_path: PathBuf,
    pub parent_id: Option<String>,
    pub title: Option<String>,
    pub source_storage_key: String,
    pub pipeline_context: PdfPipelineJobContext,
}

#[derive(Clone)]
pub struct Pymupdf4llmPdfJobInput {
    pub graph_id: String,
    pub document_id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub pending_original_path: PathBuf,
    pub parent_id: Option<String>,
    pub title: Option<String>,
    pub source_storage_key: String,
    pub pipeline_context: PdfPipelineJobContext,
}

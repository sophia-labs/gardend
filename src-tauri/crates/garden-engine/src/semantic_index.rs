use crate::{
    paths::{semantic_index_dir, semantic_index_path},
    storage::{create_dir_all, read_json, write_json},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};

pub use crate::semantic_index_utils::{
    dot_product, normalize_semantic_text, normalize_vector, semantic_content_hash,
    semantic_text_is_indexable,
};

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SemanticIndexFile {
    pub manifest: SemanticIndexManifest,
    pub blocks: Vec<SemanticBlockEmbedding>,
    #[serde(default)]
    pub entities: Vec<SemanticEntity>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SemanticIndexManifest {
    pub schema_version: u32,
    pub graph_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub dimensions: usize,
    pub block_count: usize,
    pub document_count: usize,
    pub indexed_at: String,
    pub index_path: String,
    /// The prefixes the passages were embedded with (`SemanticModelSpec`'s
    /// scheme); absent = built before prefixes were per model (legacy task
    /// prefixes), and queried that way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_scheme: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SemanticBlockEmbedding {
    #[serde(default)]
    pub iri: String,
    #[serde(default)]
    pub kind: String,
    pub graph_id: String,
    pub document_id: String,
    pub document_title: String,
    pub block_id: String,
    pub block_type: String,
    pub content: String,
    pub content_hash: String,
    pub order: f64,
    pub vector: Vec<f32>,
    #[serde(default)]
    pub vector_ref: Option<SemanticVectorRef>,
}

#[derive(Debug, Clone)]
pub struct SemanticBlockSource {
    pub iri: String,
    pub kind: String,
    pub graph_id: String,
    pub document_id: String,
    pub document_title: String,
    pub block_id: String,
    pub block_type: String,
    pub content: String,
    pub content_hash: String,
    pub order: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SemanticVectorRef {
    pub file: String,
    pub index: usize,
    pub dimensions: usize,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SemanticEntity {
    pub iri: String,
    pub kind: String,
    pub vector_ref: SemanticVectorRef,
    pub content_hash: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticIndexStatus {
    pub graph_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub dimensions: usize,
    pub active_model_id: String,
    pub active_dimensions: usize,
    pub compatible: bool,
    pub compatibility_reason: String,
    pub exists: bool,
    pub index_path: String,
    pub block_count: usize,
    pub document_count: usize,
    pub stale_document_count: usize,
    pub indexed_at: Option<String>,
}

pub fn semantic_vector_ref(index: usize, dimensions: usize) -> SemanticVectorRef {
    SemanticVectorRef {
        file: "blocks.json".to_string(),
        index,
        dimensions,
    }
}

pub fn semantic_entities_from_blocks(
    blocks: &[SemanticBlockEmbedding],
    dimensions: usize,
) -> Vec<SemanticEntity> {
    blocks
        .iter()
        .enumerate()
        .filter_map(|(index, block)| {
            if block.iri.trim().is_empty() {
                return None;
            }
            Some(SemanticEntity {
                iri: block.iri.clone(),
                kind: block.kind.clone(),
                vector_ref: block
                    .vector_ref
                    .clone()
                    .unwrap_or_else(|| semantic_vector_ref(index, dimensions)),
                content_hash: block.content_hash.clone(),
            })
        })
        .collect()
}

pub fn read_semantic_index(graph_dir: &Path) -> Result<SemanticIndexFile, String> {
    let path = semantic_index_path(graph_dir);
    if !path.is_file() {
        return Err("semantic index not found; run refresh_semantic_index first".to_string());
    }
    read_json::<SemanticIndexFile>(&path).map_err(Into::into)
}

pub fn write_semantic_index(
    graph_dir: &Path,
    index: &SemanticIndexFile,
) -> Result<(), String> {
    let _flush_guard = crate::cell_durability::write_guard();
    create_dir_all(&semantic_index_dir(graph_dir))?;
    write_json(&semantic_index_path(graph_dir), index).map_err(Into::into)
}

pub fn semantic_index_document_count(blocks: &[SemanticBlockEmbedding]) -> usize {
    blocks
        .iter()
        .map(|block| block.document_id.as_str())
        .collect::<BTreeSet<_>>()
        .len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_index_document_count_uses_unique_documents() {
        let block = |document_id: &str| SemanticBlockEmbedding {
            iri: format!("urn:mnemosyne:local:document:{document_id}#block-block"),
            kind: "block".to_string(),
            graph_id: "graph".to_string(),
            document_id: document_id.to_string(),
            document_title: "Document".to_string(),
            block_id: "block".to_string(),
            block_type: "paragraph".to_string(),
            content: "alpha beta gamma".to_string(),
            content_hash: semantic_content_hash("alpha beta gamma"),
            order: 1.0,
            vector: vec![1.0],
            vector_ref: Some(semantic_vector_ref(0, 1)),
        };

        assert_eq!(
            semantic_index_document_count(&[block("doc-1"), block("doc-1"), block("doc-2")]),
            2
        );
    }

    #[test]
    fn semantic_entities_reference_blocks_by_vector_ref() {
        let blocks = vec![SemanticBlockEmbedding {
            iri: "urn:mnemosyne:local:document:doc#block-a".to_string(),
            kind: "block".to_string(),
            graph_id: "graph".to_string(),
            document_id: "doc".to_string(),
            document_title: "Document".to_string(),
            block_id: "a".to_string(),
            block_type: "paragraph".to_string(),
            content: "alpha beta gamma".to_string(),
            content_hash: semantic_content_hash("alpha beta gamma"),
            order: 1.0,
            vector: vec![1.0, 0.0],
            vector_ref: None,
        }];

        let entities = semantic_entities_from_blocks(&blocks, 2);

        assert_eq!(
            entities,
            vec![SemanticEntity {
                iri: "urn:mnemosyne:local:document:doc#block-a".to_string(),
                kind: "block".to_string(),
                vector_ref: semantic_vector_ref(0, 2),
                content_hash: semantic_content_hash("alpha beta gamma"),
            }]
        );
    }
}

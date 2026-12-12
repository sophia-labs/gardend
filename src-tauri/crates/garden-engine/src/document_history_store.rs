use crate::{document_service::BlockSnapshot, paths::documents_dir};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const HISTORY_STORE_SCHEMA_VERSION: u32 = 3;
pub const HISTORY_STORE_FILE: &str = "history.json";
pub const DOCUMENT_TAIL_COMMIT_FILE: &str = "tail-commit.json";
// Version 2 completion includes the derived PDF-source face.
pub const DOCUMENT_TAIL_COMMIT_SCHEMA_VERSION: u32 = 2;
pub const HISTORY_TIER_MAX_SLOTS: usize = 4;
pub const HISTORY_TIERS: [&str; 5] = ["20min", "2h", "12h", "daily", "weekly"];

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LocalDocumentHistoryStore {
    pub schema_version: u32,
    pub graph_id: String,
    pub document_id: String,
    #[serde(default)]
    pub total_count: u64,
    /// Highest document revision whose automatic snapshot was durably added to
    /// this store. This survives tier collapse and makes the history tail
    /// idempotent when document.json was written before a crash or later tail
    /// failure. Manual snapshots deliberately do not advance it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_automatic_revision: Option<u64>,
    /// Snapshot referenced by `latest_automatic_revision`. Schema-v2 stores do
    /// not have this field; migration may adopt their newest automatic entry
    /// only after its payload has been decoded and compared with document.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_automatic_snapshot_id: Option<String>,
    #[serde(default)]
    pub snapshots: Vec<LocalDocumentSnapshotMeta>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LocalDocumentSnapshotMeta {
    pub snapshot_id: String,
    pub graph_id: String,
    pub document_id: String,
    #[serde(default)]
    pub is_manual: bool,
    /// Exact durable document revision captured by this snapshot. `None` is
    /// retained only for pre-v3 history entries whose revision is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_revision: Option<u64>,
    pub tier: String,
    #[serde(default = "default_snapshot_count")]
    pub snapshot_count: u64,
    #[serde(default)]
    pub chars_added: i64,
    #[serde(default)]
    pub chars_removed: i64,
    #[serde(default)]
    pub blocks_added: i64,
    #[serde(default)]
    pub blocks_removed: i64,
    #[serde(default)]
    pub blocks_modified: i64,
    pub created_at: String,
    #[serde(default)]
    pub label: Option<String>,
    /// Who wrote since the snapshot before this one (merged when snapshots
    /// are). The label is claimed; `by` and `app` are what the door proved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<crate::agent_claim::SnapshotAgent>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LocalDocumentSnapshotPayload {
    pub snapshot_id: String,
    pub graph_id: String,
    pub document_id: String,
    pub title: String,
    pub created_at: String,
    pub blocks: Vec<BlockSnapshot>,
    #[serde(default)]
    pub tiptap_xml: String,
}

/// Final commit record for the document persistence tail. This is written only
/// after RDF reconciliation, automatic-history payload + metadata, and the
/// graph content-revision touch have all committed. A matching marker is still
/// validated against its referenced history payload before a replay can skip.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LocalDocumentTailCommit {
    pub schema_version: u32,
    pub graph_id: String,
    pub document_id: String,
    pub document_revision: u64,
    pub snapshot_id: String,
    pub graph_content_revision: String,
}

fn default_snapshot_count() -> u64 {
    1
}

pub fn document_history_dir(graph_dir: &Path, document_id: &str) -> PathBuf {
    documents_dir(graph_dir).join(document_id).join("history")
}

pub fn document_history_store_path(graph_dir: &Path, document_id: &str) -> PathBuf {
    document_history_dir(graph_dir, document_id).join(HISTORY_STORE_FILE)
}

pub fn document_tail_commit_path(graph_dir: &Path, document_id: &str) -> PathBuf {
    document_history_dir(graph_dir, document_id).join(DOCUMENT_TAIL_COMMIT_FILE)
}

pub fn document_history_snapshots_dir(graph_dir: &Path, document_id: &str) -> PathBuf {
    document_history_dir(graph_dir, document_id).join("snapshots")
}

pub fn document_snapshot_payload_path(
    graph_dir: &Path,
    document_id: &str,
    snapshot_id: &str,
) -> PathBuf {
    document_history_snapshots_dir(graph_dir, document_id).join(format!("{snapshot_id}.json"))
}

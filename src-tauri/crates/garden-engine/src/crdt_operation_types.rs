use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CrdtOperation {
    pub operation_id: String,
    pub kind: String,
    pub graph_id: String,
    pub document_id: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
    pub enqueue_timestamp: String,
    #[serde(
        default,
        skip_serializing_if = "crate::telemetry::TraceContext::is_empty"
    )]
    pub trace_context: crate::telemetry::TraceContext,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueCrdtOperationInput {
    pub kind: String,
    pub graph_id: String,
    pub document_id: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CrdtOperationResult {
    pub(super) ok: bool,
    pub(super) value: Option<serde_json::Value>,
    pub(super) error: Option<String>,
    pub(super) timing: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompleteCrdtOperationInput {
    pub operation_id: String,
    pub ok: bool,
    pub value: Option<serde_json::Value>,
    pub error: Option<String>,
    pub timing: Option<serde_json::Value>,
}

pub struct EnqueuedCrdtOutcome {
    pub operation_id: String,
    pub value: serde_json::Value,
}

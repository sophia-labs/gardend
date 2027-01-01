//! The example graph: the pages the old desktop app put into a new Garden, for a person who asks. Made by the ordinary
//! graph import (`graph.importArchive`) from the archive gardend carries, so it is a graph like any other afterwards.
//! The archive is the old app's without the three pages that were empty and without the exported RDF: the old app did not
//! read it either, and the engine writes its own from the pages.
//! Never made unasked, and never over a graph: one of that name, even in the Trash of deleted graphs, refuses it.

use crate::crdt_queue::{enqueue_crdt_operation, EnqueueCrdtOperationInput};
use crate::loopback_service_settings::{refuse, SettingsError};
use crate::loopback_state::LoopbackState;
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde_json::{json, Value};

pub const EXAMPLE_GRAPH_ID: &str = "onboarding";
const EXAMPLE_TITLE: &str = "Example";
const ARCHIVE: &[u8] = include_bytes!("../../../resources/example/example-graph.tar.gz");

pub fn tool_schema() -> Value {
    json!({
        "name": "create_example_graph",
        "description": "Owner only: make the example graph, a few connected pages about working in Sophia, as the graph `onboarding`. Refused (`graph_exists`) where a graph has that id or had it.",
        "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
    })
}

/// Whether the id is free: no graph, no deleted graph, no folder left of one.
pub fn is_free(state: &LoopbackState) -> Result<bool, String> {
    Ok(!crate::paths::graphs_dir(&state.app)?
        .join(EXAMPLE_GRAPH_ID)
        .exists())
}

/// Make it, and answer its id and title once its pages can be read.
pub async fn create(state: &LoopbackState) -> Result<(String, String), SettingsError> {
    let failed = |error: String| SettingsError {
        code: -32000,
        reason: "failed",
        message: error,
    };
    if !is_free(state).map_err(failed)? {
        return Err(refuse(
            "graph_exists",
            format!("there is already a graph called {EXAMPLE_GRAPH_ID} here; nothing was changed"),
        ));
    }
    enqueue_crdt_operation(
        state.app.clone(),
        EnqueueCrdtOperationInput {
            kind: "graph.importArchive".to_string(),
            graph_id: EXAMPLE_GRAPH_ID.to_string(),
            document_id: None,
            payload: json!({
                "newGraphId": EXAMPLE_GRAPH_ID,
                "newTitle": EXAMPLE_TITLE,
                "filename": "example.tar.gz",
                "tarGzBase64": BASE64_STANDARD.encode(ARCHIVE),
            }),
        },
    )
    .await
    .map_err(failed)?;
    Ok((EXAMPLE_GRAPH_ID.to_string(), EXAMPLE_TITLE.to_string()))
}

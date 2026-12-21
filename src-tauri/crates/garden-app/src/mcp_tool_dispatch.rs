use crate::{
    loopback_agent_memory::observed_call_agent,
    loopback_scopes::{crdt_operation_scopes, mcp_tool_observed_scope, mcp_tool_scopes},
    loopback_state::LoopbackState,
    mcp_dispatch_registry::{lookup, McpCallCtx},
    mcp_rpc_protocol::{
        mcp_error, mcp_error_with_data, mcp_scope_error, mcp_success, McpRpcResponse,
    },
};
use tracing::Instrument;

pub async fn handle_mcp_tool_call(
    state: &LoopbackState,
    id: Option<serde_json::Value>,
    params: serde_json::Value,
    token_scopes: &[String],
    role: crate::cell_graph_boundary::CellRole,
) -> McpRpcResponse {
    if let Some(error) = mcp_scope_error(token_scopes, id.clone(), "mcp.tools.call") {
        return error;
    }
    let name = params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    if let Err(error) = state.cell_graph.authorize_mcp_role(name, role) {
        return mcp_error(id, error.mcp_code(), error.mcp_message());
    }
    let required_scopes = match mcp_call_required_scopes(name, &arguments) {
        Ok(scopes) => scopes,
        Err(error) => return mcp_error(id, -32602, error),
    };
    // A scope the token lacks may be stood in for by its observed scope
    // (`loopback_agent_memory`): then the call must name an agent observer,
    // checked below on the arguments the tool will read.
    let mut observed = None;
    for required_scope in required_scopes {
        let Some(error) = mcp_scope_error(token_scopes, id.clone(), required_scope) else {
            continue;
        };
        match mcp_tool_observed_scope(name, required_scope)
            .filter(|scope| token_scopes.iter().any(|held| held == scope))
        {
            Some(scope) => observed = Some((required_scope, scope)),
            None => return error,
        }
    }

    let Some(entry) = lookup(name) else {
        return mcp_error(id, -32602, format!("unknown tool {name}"));
    };
    let arguments = match state
        .cell_graph
        .scope_mcp_arguments(name, arguments, &state.jobs)
    {
        Ok(arguments) => arguments,
        Err(error) => return mcp_error(id, error.mcp_code(), error.mcp_message()),
    };
    if let Some((required_scope, scope)) = observed {
        if let Err(why) = observed_call_agent(name, &arguments) {
            return observed_scope_refusal(id, name, required_scope, scope, &why);
        }
    }

    let ctx = McpCallCtx {
        app: state.app.clone(),
        jobs: &state.jobs,
    };
    // The dispatcher boundary is no longer lossy about KIND-adjacent meaning:
    // every registry handler returns `AppResult<Value>`; the message stays
    // verbatim (doctrine: errors surface verbatim) and the taxonomy code
    // (`app_error_codes`), when the error was classified, rides in `data`.
    // The JSON-RPC code stays -32000 so no client's envelope handling changes.
    let span = tracing::info_span!(target: "gardend_otel", "tools/call",
        otel.name = %format!("tools/call {}", entry.name), otel.kind = "server",
        rpc.system = "mcp", rpc.method = "tools/call", rpc.service = entry.name,
        otel.status_code = tracing::field::Empty,
        sophia.mcp.result_bytes = tracing::field::Empty);
    let result = (entry.handler)(&ctx, &arguments)
        .instrument(span.clone())
        .await;
    // On a journaled cell a tool that may write answers only once every journal record issued
    // so far, its own among them, has committed off the machine; past the reply bound the answer
    // is an error, never a success (`docs/rdf-journal.md`, "Replies"). Without a journaled plane:
    // one atomic load. Tools whose service already waited find nothing left to wait for.
    let result = match result {
        Ok(value) if crate::loopback_scopes::mcp_tool_may_write(name) => {
            match journal_reply_wait(&state.app).await {
                Ok(()) => Ok(value),
                Err(reason) => Err(crate::app_error::AppError::storage(reason)),
            }
        }
        other => other,
    };
    if result.is_err() {
        span.record("otel.status_code", "ERROR");
    }

    match result {
        Ok(value) => {
            let response = success_for_request(name, &params, value);
            if !span.is_disabled() {
                // Payload size, never payload content.
                span.record(
                    "sophia.mcp.result_bytes",
                    response["content"][0]["text"].as_str().map_or(0, str::len) as u64,
                );
            }
            mcp_success(id, response)
        }
        Err(error) => tool_failure_response(id, error),
    }
}

/// What a write tool's reply waits for on a journaled plane (`hooks::reply_wait`): `Err` past the
/// bound or once the journal has stopped.
async fn journal_reply_wait(app: &crate::app_runtime::AppHandle) -> Result<(), String> {
    if !crate::durable_plane::hooks::active() {
        return Ok(());
    }
    let profile = crate::paths::profile_dir(app)?;
    match crate::durable_plane::hooks::reply_wait(&profile).await {
        Some(Err(reason)) => Err(reason),
        _ => Ok(()),
    }
}

/// The `tools/call` success envelope. The answer is serialised ONCE, compact,
/// as a `text` block. By default the same value also rides as `structuredContent`.
/// The server speaks MCP 2025-03-26. Its clients read `content[].text` while newer
/// clients can read `structuredContent` first.
///
/// Every answer passes through [`crate::mcp_result_envelope::shape_result`] first, so all
/// tools answer in one shape (camelCase keys, ISO times, W3C SPARQL JSON, `total` and
/// `nextCursor` on lists); this is the only place that does it.
pub fn tool_success_result(value: serde_json::Value) -> serde_json::Value {
    tool_success_result_for("", value)
}

/// [`tool_success_result`] for the answer of the named tool: a protocol tool's answer
/// ([`crate::mcp_result_envelope::is_unshaped`]) goes out exactly as the handler built it.
pub fn tool_success_result_for(tool: &str, value: serde_json::Value) -> serde_json::Value {
    success_for_request(tool, &serde_json::Value::Null, value)
}

/// A consumer of JSON text can explicitly decline the second copy on these
/// large reads. The preference is per request, outside of tool arguments.
/// Leave tools that might require an output schema on their normal path.
fn success_for_request(
    tool: &str,
    params: &serde_json::Value,
    value: serde_json::Value,
) -> serde_json::Value {
    let text_only = matches!(tool, "source_pull" | "rdf_dump" | "sparql_query")
        && params["_meta"]["sophia-labs.com/result"] == "json-text";
    let value = if crate::mcp_result_envelope::is_unshaped(tool) {
        value
    } else {
        crate::mcp_result_envelope::shape_result(value)
    };
    // Owned, so the structured copy is a move, not a deep clone.
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string());
    let mut envelope = serde_json::json!({"content": [{ "type": "text", "text": text }]});
    if !text_only {
        envelope["structuredContent"] = value;
    }
    envelope
}

/// The dispatcher boundary's error→envelope mapping (§4.2.5): the message
/// stays verbatim (doctrine: errors surface verbatim) and the taxonomy code
/// (`app_error_codes`), when the error was classified, rides in `data`. The
/// JSON-RPC code stays `-32000` so no client's envelope handling changes.
/// Factored out of [`handle_mcp_tool_call`] so it is unit-testable without a
/// full `LoopbackState`/tool registry.
fn tool_failure_response(
    id: Option<serde_json::Value>,
    error: crate::app_error::AppError,
) -> McpRpcResponse {
    let data = error.code().map(|code| serde_json::json!({ "code": code }));
    mcp_error_with_data(id, -32000, error.message(), data)
}

/// The usual `-32003` for the full scope a call lacks, saying why the
/// observed scope the token holds does not admit this call.
fn observed_scope_refusal(
    id: Option<serde_json::Value>,
    tool: &str,
    required_scope: &str,
    observed_scope: &str,
    why: &str,
) -> McpRpcResponse {
    mcp_error(
        id,
        -32003,
        format!(
            "loopback token missing required scope {required_scope}: its {observed_scope} admits {tool} only for a call whose observer_agent_id is an agent id ({why})"
        ),
    )
}

fn mcp_call_required_scopes(
    name: &str,
    arguments: &serde_json::Value,
) -> Result<Vec<&'static str>, String> {
    if name != "crdt_operation" {
        return Ok(mcp_tool_scopes(name));
    }

    let kind = arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();
    crdt_operation_scopes(kind)
        .ok_or_else(|| format!("unsupported local CRDT operation kind {kind}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_crdt_operation_scopes_are_selected_from_kind_argument() {
        assert_eq!(
            mcp_call_required_scopes(
                "crdt_operation",
                &serde_json::json!({"kind": " workspace.deleteDocument "}),
            ),
            Ok(vec!["documents.delete.crdt", "workspace.delete.crdt"])
        );
        assert_eq!(
            mcp_call_required_scopes("write_document", &serde_json::json!({})),
            Ok(vec!["documents.write.crdt"])
        );
        assert!(mcp_call_required_scopes(
            "crdt_operation",
            &serde_json::json!({"kind": "unknown.operation"}),
        )
        .is_err());
    }

    #[test]
    fn tool_failure_carries_the_code_in_error_data() {
        let response = tool_failure_response(
            Some(serde_json::json!(7)),
            crate::app_error::AppError::conflict(
                "stale graph incarnation for g: expected a, actual b",
            )
            .with_code(crate::app_error_codes::STALE_GRAPH_INCARNATION),
        );
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["error"]["code"], -32000);
        assert_eq!(
            value["error"]["message"],
            "stale graph incarnation for g: expected a, actual b"
        );
        assert_eq!(value["error"]["data"]["code"], "stale_graph_incarnation");
    }

    #[test]
    fn unclassified_tool_failure_omits_error_data() {
        let response = tool_failure_response(None, crate::app_error::AppError::internal("boom"));
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["error"]["code"], -32000);
        assert_eq!(value["error"]["message"], "boom");
        assert!(
            value["error"].get("data").is_none(),
            "data must be absent, not null, when the error carries no code"
        );
    }

    #[test]
    fn success_envelope_is_compact_text_plus_the_same_structured_value() {
        let value = serde_json::json!({"rows": [{"a": 1, "b": "x y"}], "count": 1});
        let envelope = tool_success_result(value.clone());
        let text = envelope["content"][0]["text"].as_str().unwrap();
        assert_eq!(envelope["content"][0]["type"], "text");
        assert!(!text.contains('\n'), "compact: no newlines or indentation");
        assert!(!text.contains("  "), "compact: no indentation");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap(),
            value,
            "the text is the answer as JSON, for clients that parse it"
        );
        assert_eq!(envelope["structuredContent"], value);
    }

    #[test]
    fn explicit_text_reads_match_the_legacy_envelope_after_shaping() {
        use serde_json::json;
        let preference = json!({"_meta": {"sophia-labs.com/result": "json-text"}});
        let value = json!({"sample_text": "早期\n\"Die Bühne\"", "values": [null, false, 42]});
        for tool in ["source_pull", "rdf_dump", "sparql_query"] {
            let both = tool_success_result_for(tool, value.clone());
            let one = success_for_request(tool, &preference, value.clone());
            assert_eq!(one["content"], both["content"]);
            assert!(one.get("structuredContent").is_none());
            let text = one["content"][0]["text"].as_str().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(text).unwrap(),
                both["structuredContent"]
            );
            for other in [
                json!({}),
                json!({"arguments": preference}),
                json!({"_meta": {"sophia-labs.com/result": true}}),
                json!({"_meta": {"sophia-labs.com/result": "future"}}),
            ] {
                assert_eq!(success_for_request(tool, &other, value.clone()), both);
            }
        }
        for tool in ["source_push", "read_document", "list_graphs"] {
            assert_eq!(
                success_for_request(tool, &preference, value.clone()),
                tool_success_result_for(tool, value.clone()),
            );
        }
    }

    /// A source bundle shaped like `source_pull`'s: snake keys and epoch times inside members whose digests the
    /// mirror verifies. It must arrive byte for byte.
    #[test]
    fn protocol_tool_answers_pass_through_unshaped() {
        let bundle = serde_json::json!({
            "manifest": { "bundle_id": "b1", "created_at": "1797034878223", "digest": "sha256:ab" },
            "valuationStores": { "values/obs_1.json": { "updated_at": 1797034878223u64, "weight_sum": 1.5 } },
            "projection_snapshot": { "doc_count": 2 },
        });
        for tool in [
            "source_pull",
            "source_push",
            "source_rebuild",
            "crdt_operation",
        ] {
            let envelope = tool_success_result_for(tool, bundle.clone());
            assert_eq!(envelope["structuredContent"], bundle, "{tool}");
            assert_eq!(
                envelope["content"][0]["text"],
                serde_json::to_string(&bundle).unwrap(),
                "{tool}: the text is the answer as it was built"
            );
        }
        // Any other tool's answer is still shaped.
        let shaped = tool_success_result_for("read_document", bundle.clone());
        assert_ne!(shaped["structuredContent"], bundle);
        assert!(shaped["structuredContent"]["manifest"]
            .get("bundleId")
            .is_some());
    }

    #[test]
    fn success_envelope_shapes_the_answer_once_for_both_copies() {
        let envelope = tool_success_result(serde_json::json!({
            "document_id": "d", "documentId": "d", "updated_at": "1797034878223",
        }));
        let expected = serde_json::json!({
            "documentId": "d", "updatedAt": "2026-12-12T00:21:18.223Z",
        });
        assert_eq!(envelope["structuredContent"], expected);
        let text = envelope["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(text).unwrap(),
            expected
        );
    }
}

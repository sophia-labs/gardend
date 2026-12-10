use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpRpcRequest {
    pub jsonrpc: Option<String>,
    pub id: Option<serde_json::Value>,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct McpRpcResponse {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<McpRpcError>,
}

impl McpRpcResponse {
    /// Whether this answers with an error rather than a result.
    pub fn is_error(&self) -> bool {
        self.error.is_some()
    }

    /// The result, to narrow it (a limited token's `list_graphs`).
    pub fn result_mut(&mut self) -> Option<&mut serde_json::Value> {
        self.result.as_mut()
    }
}

#[derive(Debug, Serialize)]
struct McpRpcError {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
}

pub fn mcp_success(
    id: Option<serde_json::Value>,
    result: serde_json::Value,
) -> McpRpcResponse {
    McpRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    }
}

/// Unchanged signature — every existing call site keeps compiling.
pub fn mcp_error(
    id: Option<serde_json::Value>,
    code: i64,
    message: impl Into<String>,
) -> McpRpcResponse {
    mcp_error_with_data(id, code, message, None)
}

/// The taxonomy code (`app_error_codes`) rides in `data`, never displacing
/// the JSON-RPC `code` (which stays `-32000` for tool failures — changing it
/// would break `McpClient.toolsCall`'s envelope handling on older clients)
/// or the verbatim `message`.
pub fn mcp_error_with_data(
    id: Option<serde_json::Value>,
    code: i64,
    message: impl Into<String>,
    data: Option<serde_json::Value>,
) -> McpRpcResponse {
    McpRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(McpRpcError {
            code,
            message: message.into(),
            data,
        }),
    }
}

pub fn mcp_scope_error(
    token_scopes: &[String],
    id: Option<serde_json::Value>,
    required_scope: &str,
) -> Option<McpRpcResponse> {
    if token_scopes
        .iter()
        .any(|candidate| candidate == required_scope)
    {
        None
    } else {
        Some(mcp_error(
            id,
            -32003,
            format!("loopback token missing required scope {required_scope}"),
        ))
    }
}

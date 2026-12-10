use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateLoopbackClientTokenInput {
    pub label: Option<String>,
    #[serde(alias = "grant_profile_id")]
    pub grant_profile_id: Option<String>,
    pub scopes: Option<Vec<String>>,
    #[serde(alias = "expires_in_days")]
    pub expires_in_days: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevokeLoopbackClientTokenInput {
    #[serde(alias = "token_id")]
    pub token_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateLoopbackClientTokenResponse {
    pub token: String,
    pub record: LoopbackClientTokenSummary,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopbackClientTokenSummary {
    pub token_id: String,
    pub label: String,
    pub grant_profile_id: Option<String>,
    pub scopes: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
    pub revoked_at: Option<String>,
    pub active: bool,
    /// The graphs this token may reach; absent: every graph.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graphs: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopbackClientTokenRecord {
    pub token_id: String,
    pub label: String,
    #[serde(default)]
    pub token_hash: String,
    pub grant_profile_id: Option<String>,
    pub scopes: Vec<String>,
    pub created_at: String,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub revoked_at: Option<String>,
    /// The graphs this token may reach; absent (every token minted before
    /// graph lists existed): every graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphs: Option<Vec<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopbackClientTokenStore {
    #[serde(default)]
    pub tokens: Vec<LoopbackClientTokenRecord>,
}

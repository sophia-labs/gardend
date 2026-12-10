use crate::clock::parse_timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveOriginalFileInput {
    pub graph_id: String,
    pub document_id: String,
    pub filename: String,
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdoptPendingOriginalFileInput {
    pub graph_id: String,
    pub document_id: String,
    pub pending_path: String,
    pub filename: String,
    pub mime_type: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OriginalFileManifest {
    pub filename: String,
    /// Exact imported name as data only; `filename` remains the safe storage key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_filename: Option<String>,
    pub mime_type: String,
    pub size_bytes: usize,
    pub local_path: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginalFileRecord {
    pub graph_id: String,
    pub document_id: String,
    pub filename: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_filename: Option<String>,
    pub mime_type: String,
    pub size_bytes: usize,
    pub local_path: String,
    pub updated_at: String,
    pub data_base64: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginalFileManifestRecord {
    pub graph_id: String,
    pub document_id: String,
    pub filename: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_filename: Option<String>,
    pub mime_type: String,
    pub size_bytes: usize,
    pub local_path: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImageAccessTokenManifest {
    pub token: String,
    pub created_at: String,
    #[serde(default)]
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAccessToken {
    pub token: String,
    pub expires_at: String,
}

pub const IMAGE_ACCESS_TOKEN_TTL_MS: u128 = 24 * 60 * 60 * 1000;

impl ImageAccessTokenManifest {
    pub fn expires_at_ms(&self) -> Option<u128> {
        parse_timestamp(self.expires_at.trim()).or_else(|| {
            parse_timestamp(self.created_at.trim())
                .map(|created_at| created_at.saturating_add(IMAGE_ACCESS_TOKEN_TTL_MS))
        })
    }

    pub fn matches(
        &self,
        candidate: Option<&String>,
        candidate_expires_at: Option<&String>,
        now_ms: u128,
    ) -> bool {
        let Some(candidate) = candidate
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        else {
            return false;
        };
        if self.token != candidate {
            return false;
        }

        let Some(expires_at_ms) = self.expires_at_ms() else {
            return false;
        };
        if now_ms > expires_at_ms {
            return false;
        }

        if let Some(candidate_expires_at) = candidate_expires_at
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            return parse_timestamp(candidate_expires_at) == Some(expires_at_ms);
        }

        true
    }
}

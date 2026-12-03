use crate::{
    semantic_model_catalog::{SemanticModelBackend, SemanticModelSpec},
    semantic_model_remote::{remote_embeddings_token, with_pool_token},
    semantic_model_runtime::ensure_semantic_onnx_runtime_available,
};
use candle_core::{DType, Device};
use fastembed::{NomicV2MoeTextEmbedding, TextEmbedding, TextInitOptions};

pub(crate) enum SemanticEmbedderBackend {
    FastembedText(TextEmbedding),
    NomicV2Moe(NomicV2MoeTextEmbedding),
    Remote(RemoteEmbedder),
}

pub(crate) struct RemoteEmbedder {
    endpoint: String,
    /// `GARDEN_EMBEDDINGS_TOKEN` when set: sent as a bearer on every request to the pool.
    token: Option<String>,
    dimensions: usize,
    agent: ureq::Agent,
}

impl RemoteEmbedder {
    fn connect(endpoint: String, spec: &SemanticModelSpec) -> Result<Self, String> {
        let agent = ureq::Agent::new_with_defaults();
        let token = remote_embeddings_token();
        let health_url = format!("{endpoint}/health");
        with_pool_token(agent.get(&health_url), token.as_deref())
            .call()
            .map_err(|error| format!("embeddings pool not reachable at {health_url}: {error}"))?;
        Ok(Self {
            endpoint,
            token,
            dimensions: spec.dimensions,
            agent,
        })
    }

    fn embed(&self, batch: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let url = format!("{}/embed", self.endpoint);
        let mut response = with_pool_token(self.agent.post(&url), self.token.as_deref())
            .send_json(serde_json::json!({ "inputs": batch, "truncate": true }))
            .map_err(|error| format!("embeddings pool request failed ({url}): {error}"))?;
        let vectors: Vec<Vec<f32>> = response
            .body_mut()
            .read_json()
            .map_err(|error| format!("embeddings pool returned invalid JSON: {error}"))?;
        if vectors.len() != batch.len() {
            return Err(format!(
                "embeddings pool returned {} vectors for {} inputs",
                vectors.len(),
                batch.len()
            ));
        }
        if let Some(bad) = vectors.iter().find(|v| v.len() != self.dimensions) {
            return Err(format!(
                "embeddings pool returned {}-dim vectors, expected {} — pool model mismatch",
                bad.len(),
                self.dimensions
            ));
        }
        Ok(vectors)
    }
}

pub(crate) fn load_semantic_embedder_backend(
    spec: &SemanticModelSpec,
    remote_endpoint: Option<&str>,
) -> Result<SemanticEmbedderBackend, String> {
    // Remote pool takes precedence over local backends when configured
    // (headless cells). Health-probed here so the existing prepare/status
    // flows report failures at the same point local model loads would. The
    // caller supplies the endpoint it used to derive the loaded-runtime
    // identity so an env change cannot bind a different backend between the
    // cache check and this load.
    if let Some(endpoint) = remote_endpoint {
        return Ok(SemanticEmbedderBackend::Remote(RemoteEmbedder::connect(
            endpoint.to_string(),
            spec,
        )?));
    }
    match spec.backend.clone() {
        SemanticModelBackend::FastembedText(model_name) => {
            ensure_semantic_onnx_runtime_available()?;
            let options = TextInitOptions::new(model_name)
                .with_max_length(spec.max_tokens)
                .with_show_download_progress(false);
            Ok(SemanticEmbedderBackend::FastembedText(
                TextEmbedding::try_new(options)
                    .map_err(|error| format!("initialize fastembed ONNX model: {error}"))?,
            ))
        }
        SemanticModelBackend::NomicV2Moe => {
            let device = Device::Cpu;
            Ok(SemanticEmbedderBackend::NomicV2Moe(
                NomicV2MoeTextEmbedding::from_hf(
                    spec.hf_repo,
                    &device,
                    DType::F32,
                    spec.max_tokens,
                )
                .map_err(|error| format!("initialize fastembed Nomic model: {error}"))?,
            ))
        }
        // Unreachable in practice: the remote early-return above always
        // intercepts a RemotePool spec before this match runs. Kept so the
        // match stays exhaustive and self-documenting.
        SemanticModelBackend::RemotePool => Err(
            "semantic model backend RemotePool reached the local loader; GARDEN_EMBEDDINGS_URL was unset after a remote spec was resolved".to_string(),
        ),
    }
}

pub(crate) fn embed_semantic_batch(
    model: &mut SemanticEmbedderBackend,
    batch: &[String],
) -> Result<Vec<Vec<f32>>, String> {
    match model {
        SemanticEmbedderBackend::FastembedText(model) => model
            .embed(batch, Some(batch.len()))
            .map_err(|error| format!("generate fastembed ONNX embeddings: {error}")),
        SemanticEmbedderBackend::NomicV2Moe(model) => model
            .embed(batch)
            .map_err(|error| format!("generate fastembed Nomic embeddings: {error}")),
        SemanticEmbedderBackend::Remote(remote) => remote.embed(batch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_model_catalog::semantic_model_spec_by_id;
    use crate::semantic_model_remote::test_support::{
        embed_input_count, embed_vectors_response, remote_embeddings_test_serial,
        spawn_recording_pool, PoolRequest,
    };
    use crate::semantic_model_remote::{
        REMOTE_EMBEDDINGS_ENV, REMOTE_EMBEDDINGS_TOKEN_ENV, REMOTE_POOL_MODEL_ID,
    };

    const TOKEN: &str = "engine-token-for-the-embeddings-pool";

    /// A pool that requires the bearer on every request (as the door's
    /// `/engine/o/{o}/g/{g}/embeddings/{info|embed|health}` does), 384 dimensions.
    fn bearer_pool(
        required: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<PoolRequest>>>) {
        spawn_recording_pool(move |request| {
            if request.authorization.as_deref() != Some(&format!("Bearer {required}")) {
                return (401, r#"{"error":"unauthorized"}"#.to_string());
            }
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/health") => (200, "{}".to_string()),
                ("GET", "/info") => (200, r#"{"model_id":"BAAI/bge-small-en-v1.5"}"#.to_string()),
                ("POST", "/embed") => (
                    200,
                    embed_vectors_response(embed_input_count(&request.body), 384),
                ),
                _ => (404, "not found".to_string()),
            }
        })
    }

    /// Probe the pool, load the remote backend and embed two passages, as the engine does,
    /// with the env given (each `None` unset). Restores both variables.
    fn embed_through(
        endpoint: &str,
        token: Option<&str>,
    ) -> Result<(SemanticModelSpec, Vec<Vec<f32>>), String> {
        std::env::set_var(REMOTE_EMBEDDINGS_ENV, endpoint);
        match token {
            Some(token) => std::env::set_var(REMOTE_EMBEDDINGS_TOKEN_ENV, token),
            None => std::env::remove_var(REMOTE_EMBEDDINGS_TOKEN_ENV),
        }
        let result = (|| {
            let spec = semantic_model_spec_by_id(REMOTE_POOL_MODEL_ID)?;
            let mut backend = load_semantic_embedder_backend(&spec, Some(endpoint))?;
            let vectors =
                embed_semantic_batch(&mut backend, &["one".to_string(), "two".to_string()])?;
            Ok((spec, vectors))
        })();
        std::env::remove_var(REMOTE_EMBEDDINGS_ENV);
        std::env::remove_var(REMOTE_EMBEDDINGS_TOKEN_ENV);
        result
    }

    /// `GARDEN_EMBEDDINGS_TOKEN` rides as `Authorization: Bearer` on every request to the pool
    /// (the identity probe's `/embed` and `/info`, the backend's `/health` and `/embed`), and
    /// never in a URL.
    #[test]
    fn the_embeddings_token_is_a_bearer_header_on_every_pool_request() {
        let _serial = remote_embeddings_test_serial()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (endpoint, seen) = bearer_pool(TOKEN);
        let (spec, vectors) =
            embed_through(&endpoint, Some(TOKEN)).expect("the pool accepts the bearer");
        assert_eq!(spec.model_id, "BAAI/bge-small-en-v1.5");
        assert_eq!(vectors.len(), 2);
        assert_eq!(vectors[0].len(), 384);

        let seen = seen.lock().unwrap().clone();
        let calls: Vec<(String, String)> = seen
            .iter()
            .map(|request| (request.method.clone(), request.path.clone()))
            .collect();
        for expected in [("POST", "/embed"), ("GET", "/info"), ("GET", "/health")] {
            assert!(
                calls
                    .iter()
                    .any(|(method, path)| method == expected.0 && path == expected.1),
                "{expected:?} not in {calls:?}"
            );
        }
        for request in &seen {
            assert_eq!(
                request.authorization.as_deref(),
                Some(format!("Bearer {TOKEN}").as_str()),
                "{} {}",
                request.method,
                request.path
            );
            assert!(!request.path.contains(TOKEN), "{}", request.path);
        }
    }

    /// Without `GARDEN_EMBEDDINGS_TOKEN` no `Authorization` header is sent, and the older form
    /// keeps working: a pool whose base URL carries the token as a path segment.
    #[test]
    fn without_the_token_variable_no_header_is_sent_and_a_url_token_still_works() {
        let _serial = remote_embeddings_test_serial()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prefix = format!("/embeddings/{TOKEN}");
        let (base, seen) = spawn_recording_pool(move |request| {
            let Some(op) = request.path.strip_prefix(&prefix) else {
                return (401, r#"{"error":"unauthorized"}"#.to_string());
            };
            match (request.method.as_str(), op) {
                ("GET", "/health") => (200, "{}".to_string()),
                ("GET", "/info") => (200, r#"{"model_id":"url-token-pool"}"#.to_string()),
                ("POST", "/embed") => (
                    200,
                    embed_vectors_response(embed_input_count(&request.body), 384),
                ),
                _ => (404, "not found".to_string()),
            }
        });
        let endpoint = format!("{base}/embeddings/{TOKEN}");
        let (spec, vectors) = embed_through(&endpoint, None).expect("the URL-token form works");
        assert_eq!(spec.model_id, "url-token-pool");
        assert_eq!(vectors.len(), 2);
        let seen = seen.lock().unwrap().clone();
        assert!(seen.len() >= 4, "{seen:?}");
        assert!(
            seen.iter().all(|request| request.authorization.is_none()),
            "{seen:?}"
        );
    }

    /// A pool that requires the bearer refuses an engine with no token, at the first request.
    #[test]
    fn a_bearer_pool_refuses_an_engine_without_the_token() {
        let _serial = remote_embeddings_test_serial()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (endpoint, _) = bearer_pool(TOKEN);
        let error = match embed_through(&endpoint, None) {
            Ok(_) => panic!("a bearer pool served an engine without the token"),
            Err(error) => error,
        };
        assert!(error.contains("401"), "{error}");
        assert!(!error.contains(TOKEN), "{error}");
    }
}

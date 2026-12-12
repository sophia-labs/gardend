//! Single-graph ownership boundary for hosted `gardend` cells.
//!
//! Desktop Garden and ordinary local/headless runtimes remain multi-graph.
//! A pure headless process becomes a single-graph cell only when
//! `GARDEN_CELL_ID` is set. The owner is parsed once at startup, carried
//! as managed process state, mirrored in [`LoopbackState`], and consumed by
//! every state-selection boundary:
//!
//! - route middleware checks path-selected graphs and graph-owned jobs;
//! - [`CellGraphJson`] checks/injects JSON body selectors without a second
//!   parse or a second body allocation;
//! - MCP dispatch checks/injects the same owner before registry dispatch.
//! - durable enqueue/recovery and background schedulers reuse the same owner.
//!
//! The embedded policy is deliberately closed. In cell mode an unclassified
//! non-graph route fails closed at runtime; the parity checker enumerates both
//! the REST/OpenAPI surface and all MCP tools so drift fails before release.

use crate::{
    local_job_types::local_job_graph_id,
    loopback_http::{
        bearer_token, loopback_error, loopback_master_token_presented, origin_allowed,
        require_loopback_scopes,
    },
    loopback_scopes::crdt_operation_scopes,
    loopback_state::LoopbackState,
};
use axum::{
    extract::{FromRef, FromRequest, MatchedPath, Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const POLICY_JSON: &str = include_str!("cell_graph_boundary_policy.json");

const MCP_CATALOG_JSON: &str = include_str!("mcp_tool_catalog.json");
const EFFECT_REGISTRY_JSON: &str = include_str!("../../../../parity/local-loopback-surface.json");

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CellGraphBoundaryPolicy {
    rest_surface_sha256: String,
    mcp_surface_sha256: String,
    effect_registry_sha256: String,
    rest_global: BTreeSet<String>,
    rest_path_graph: BTreeSet<String>,
    rest_body_graph: BTreeSet<String>,
    rest_operation_graph: BTreeSet<String>,
    rest_job_graph: BTreeSet<String>,
    rest_profile_denied: BTreeSet<String>,
    rest_profile_denied_any_method: BTreeSet<String>,
    rest_job_handlers: BTreeMap<String, String>,
    mcp_global: BTreeSet<String>,
    mcp_job_graph: BTreeSet<String>,
    mcp_job_carriers: BTreeMap<String, Vec<String>>,
    mcp_operation_guarded: BTreeSet<String>,
    mcp_profile_denied: BTreeSet<String>,
    mcp_graph_scoped: BTreeSet<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EffectRegistry {
    routes: Vec<EffectEntry>,
    mcp_tools: Vec<EffectEntry>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EffectEntry {
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    scope_mode: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CellGraphBoundary {
    owner_graph_id: Option<String>,
    owner_principal: Option<String>,
    graph_generation: Option<u64>,
    registry_revision: Option<u64>,
    policy: Arc<CellGraphBoundaryPolicy>,
    rest_effects: Arc<BTreeMap<String, EffectEntry>>,
    mcp_effects: Arc<BTreeMap<String, EffectEntry>>,
    mcp_graph_scoped: Arc<BTreeSet<String>>,
    surface_drift: Arc<Vec<String>>,
    lease_secret: Option<Arc<Vec<u8>>>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum CellRole {
    Viewer,
    Editor,
    Owner,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CellLeaseClaims {
    iss: String,
    aud: String,
    sub: String,
    owner: String,
    graph_id: String,
    generation: u64,
    cell_id: String,
    role: CellRole,
    policy_revision: u64,
    registry_revision: u64,
    session_id: String,
    iat: u64,
    exp: u64,
}

/// How far (seconds) the minting clock may run ahead of this engine's clock (`iat`), and how far past `exp` the
/// engine still accepts a lease. The door mints with a 60 s lifetime; engines on VMs whose clock ran 6-8 s behind the
/// Worker's refused every lease under the former 2 s allowance (2026-12-11).
pub const CELL_LEASE_IAT_LEEWAY_SECS: u64 = 30;
pub const CELL_LEASE_EXP_LEEWAY_SECS: u64 = 30;
/// The body `code` of a refused lease: a gateway that sees it knows the lease, not the request, was refused, and may
/// close this activation and start another.
pub const CELL_LEASE_REFUSED_CODE: &str = "cell_lease_refused";

/// Why a lease was refused: one reason per failed check. The coarse name goes in the response and the log; claim
/// values go in the log only, and only for a clock refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseRefusalReason {
    /// No `x-sophia-cell-lease` header.
    Missing,
    /// Not a three-part HS256 token, or its parts do not decode.
    Malformed,
    /// The signature does not verify under this cell's secret.
    Signature,
    /// `iss` or `aud` is not the gateway's.
    Issuer,
    /// owner, graph, generation or cell id is not this cell's.
    Binding,
    /// The lease's registry revision is below the one this cell booted with.
    Revision,
    /// `sub` or session blank, or policy revision 0.
    Principal,
    /// `iat` is more than the leeway ahead of this engine's clock.
    ClockAhead,
    /// `exp` is more than the leeway behind this engine's clock.
    Expired,
    /// This cell has no lease secret or no binding.
    NotConfigured,
}

impl LeaseRefusalReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Malformed => "malformed",
            Self::Signature => "signature",
            Self::Issuer => "issuer",
            Self::Binding => "binding",
            Self::Revision => "revision",
            Self::Principal => "principal",
            Self::ClockAhead => "clock_ahead",
            Self::Expired => "expired",
            Self::NotConfigured => "not_configured",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRefusal {
    pub reason: LeaseRefusalReason,
    /// For the log only. Never sent to the client.
    pub detail: String,
}

impl LeaseRefusal {
    fn new(reason: LeaseRefusalReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for LeaseRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason.as_str(), self.detail)
    }
}

/// The 401 for a refused lease: a distinct `code` and the coarse reason, no claim values.
pub fn cell_lease_refused_response(reason: LeaseRefusalReason) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({
            "ok": false,
            "error": "invalid cell authorization lease",
            "code": CELL_LEASE_REFUSED_CODE,
            "reason": reason.as_str(),
        })),
    )
        .into_response()
}

#[derive(Debug, Clone)]
pub struct VerifiedCellLease {
    pub principal: String,
    pub role: CellRole,
    pub policy_revision: u64,
}

tokio::task_local! {
    static CURRENT_CELL_LEASE: VerifiedCellLease;
}

pub fn current_cell_lease() -> Option<VerifiedCellLease> {
    CURRENT_CELL_LEASE.try_with(Clone::clone).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestPolicy {
    Global,
    BodyGraph,
    OperationGraph,
    JobGraph,
    ProfileDenied,
    PathGraph,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpPolicy {
    Global,
    JobGraph,
    OperationGuarded,
    ProfileDenied,
    GraphScoped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellGraphBoundaryError {
    GraphMismatch,
    JobNotOwned,
    InsufficientRole(String),
    ProfileWideOperation(String),
    UnclassifiedRestRoute(String),
    UnclassifiedMcpTool(String),
    InvalidRequest(String),
}

impl CellGraphBoundaryError {
    pub fn mcp_code(&self) -> i64 {
        match self {
            Self::InvalidRequest(_) => -32602,
            Self::UnclassifiedRestRoute(_) | Self::UnclassifiedMcpTool(_) => -32603,
            Self::InsufficientRole(_) => -32003,
            Self::GraphMismatch | Self::JobNotOwned | Self::ProfileWideOperation(_) => -32004,
        }
    }

    pub fn mcp_message(&self) -> String {
        match self {
            Self::GraphMismatch | Self::JobNotOwned => "graph not found in this cell".to_string(),
            Self::InsufficientRole(operation) => {
                format!("cell role does not permit {operation}")
            }
            Self::ProfileWideOperation(operation) => {
                format!("operation {operation} is disabled in a single-graph gardend cell")
            }
            Self::UnclassifiedRestRoute(route) => {
                format!("cell graph boundary has no REST policy for {route}")
            }
            Self::UnclassifiedMcpTool(tool) => {
                format!("cell graph boundary has no MCP policy for {tool}")
            }
            Self::InvalidRequest(message) => message.clone(),
        }
    }

    pub fn http_response(&self) -> Response {
        match self {
            // Do not reveal the configured owner to a caller that selected a
            // different graph (including anonymous signed-image requests).
            Self::GraphMismatch | Self::JobNotOwned => {
                loopback_error(StatusCode::NOT_FOUND, "graph not found in this cell")
            }
            Self::InsufficientRole(operation) => loopback_error(
                StatusCode::FORBIDDEN,
                &format!("cell role does not permit {operation}"),
            ),
            Self::ProfileWideOperation(operation) => loopback_error(
                StatusCode::FORBIDDEN,
                &format!("operation {operation} is disabled in a single-graph gardend cell"),
            ),
            Self::InvalidRequest(message) => loopback_error(StatusCode::BAD_REQUEST, message),
            Self::UnclassifiedRestRoute(route) => loopback_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("cell graph boundary has no REST policy for {route}"),
            ),
            Self::UnclassifiedMcpTool(tool) => loopback_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("cell graph boundary has no MCP policy for {tool}"),
            ),
        }
    }
}

impl CellGraphBoundary {
    pub fn from_process_env() -> Result<Self, String> {
        #[cfg(all(feature = "headless", not(feature = "desktop")))]
        let binding = crate::cell_registry_authority::verified_binding()?;
        #[cfg(all(feature = "headless", not(feature = "desktop")))]
        let (owner_graph_id, owner_principal, graph_generation, registry_revision) = match binding {
            Some(binding) => (
                Some(binding.graph_id),
                Some(binding.owner),
                Some(binding.generation),
                Some(binding.registry_revision),
            ),
            None => (None, None, None, None),
        };
        #[cfg(any(not(feature = "headless"), feature = "desktop"))]
        let (owner_graph_id, owner_principal, graph_generation, registry_revision) =
            (None, None, None, None);

        let lease_secret = match std::env::var("GARDEN_CELL_LEASE_SECRET") {
            Ok(value) if value.as_bytes().len() >= 32 => Some(value.into_bytes()),
            Ok(_) => return Err("GARDEN_CELL_LEASE_SECRET must contain at least 32 bytes".into()),
            Err(std::env::VarError::NotPresent) if owner_graph_id.is_none() => None,
            Err(std::env::VarError::NotPresent) => {
                return Err("GARDEN_CELL_LEASE_SECRET is required for a bound gardend cell".into())
            }
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err("GARDEN_CELL_LEASE_SECRET is not valid Unicode".into())
            }
        };
        Self::new_with_binding(
            owner_graph_id,
            owner_principal,
            graph_generation,
            registry_revision,
            lease_secret,
        )
    }

    fn new(owner_graph_id: Option<String>) -> Result<Self, String> {
        let enabled = owner_graph_id.is_some();
        Self::new_with_binding(
            owner_graph_id,
            enabled.then(|| "user:test-owner".to_string()),
            enabled.then_some(1),
            enabled.then_some(1),
            None,
        )
    }

    pub fn new_with_binding(
        owner_graph_id: Option<String>,
        owner_principal: Option<String>,
        graph_generation: Option<u64>,
        registry_revision: Option<u64>,
        lease_secret: Option<Vec<u8>>,
    ) -> Result<Self, String> {
        if let Some(graph_id) = owner_graph_id.as_deref() {
            crate::ids::validate_local_id(graph_id, "GARDEN_CELL_GRAPH_ID")
                .map_err(|error| format!("invalid GARDEN_CELL_GRAPH_ID: {error}"))?;
        }
        let policy: CellGraphBoundaryPolicy = serde_json::from_str(POLICY_JSON)
            .map_err(|error| format!("parse embedded cell graph boundary policy: {error}"))?;
        validate_disjoint_policy_sets(&policy)?;
        let (rest_effects, mcp_effects, mcp_graph_scoped, surface_drift) = if owner_graph_id
            .is_some()
        {
            // Surface drift is a deployment fault, not a reason to crash the
            // cell. Preserve the last explicit allow-list, quarantine anything
            // unknown at discovery and dispatch, and make the drift observable.
            // The parity gate performs these same checks as a fatal CI error.
            let (rest_effects, mcp_effects) = parse_effect_registry()?;
            let mut drift = Vec::new();
            if let Err(error) = validate_effect_registry(&policy) {
                drift.push(error);
            }
            if let Err(error) = validate_rest_openapi_surface(&policy, &rest_effects) {
                drift.push(error);
            }
            let mcp_graph_scoped = match validate_and_classify_mcp_catalog(&policy, &mcp_effects) {
                Ok(classified) => classified,
                Err(error) => {
                    drift.push(error);
                    known_catalog_tools()?
                        .intersection(&policy.mcp_graph_scoped)
                        .cloned()
                        .collect()
                }
            };
            for finding in &drift {
                log::error!(target: "cell_surface_drift", "{finding}");
            }
            (rest_effects, mcp_effects, mcp_graph_scoped, drift)
        } else {
            (
                BTreeMap::new(),
                BTreeMap::new(),
                BTreeSet::new(),
                Vec::new(),
            )
        };
        Ok(Self {
            owner_graph_id,
            owner_principal,
            graph_generation,
            registry_revision,
            policy: Arc::new(policy),
            rest_effects: Arc::new(rest_effects),
            mcp_effects: Arc::new(mcp_effects),
            mcp_graph_scoped: Arc::new(mcp_graph_scoped),
            surface_drift: Arc::new(surface_drift),
            lease_secret: lease_secret.map(Arc::new),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(owner_graph_id: Option<&str>) -> Self {
        Self::new(owner_graph_id.map(str::to_string)).expect("test cell graph boundary")
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test_binding(
        owner_graph_id: &str,
        owner_principal: &str,
        graph_generation: u64,
    ) -> Self {
        Self::new_with_binding(
            Some(owner_graph_id.to_string()),
            Some(owner_principal.to_string()),
            Some(graph_generation),
            Some(1),
            None,
        )
        .expect("bound test cell graph boundary")
    }

    pub fn owner_graph_id(&self) -> Option<&str> {
        self.owner_graph_id.as_deref()
    }

    pub fn owner_principal(&self) -> Option<&str> {
        self.owner_principal.as_deref()
    }

    pub fn graph_generation(&self) -> Option<u64> {
        self.graph_generation
    }

    pub fn registry_revision(&self) -> Option<u64> {
        self.registry_revision
    }

    pub fn is_enabled(&self) -> bool {
        self.owner_graph_id.is_some()
    }

    pub fn surface_drift(&self) -> &[String] {
        &self.surface_drift
    }

    pub fn authorize_graph_id(
        &self,
        requested_graph_id: &str,
    ) -> Result<(), CellGraphBoundaryError> {
        let Some(owner_graph_id) = self.owner_graph_id() else {
            return Ok(());
        };
        if requested_graph_id.trim() == owner_graph_id {
            Ok(())
        } else {
            Err(CellGraphBoundaryError::GraphMismatch)
        }
    }

    /// F4c may repair only the graph this process was bound to at startup.
    /// Keep the public error indistinguishable from an ordinary missing graph:
    /// the configured owner is authority, not response data.
    #[cfg(all(feature = "headless", not(feature = "desktop")))]
    pub fn authorize_graph_self_heal(&self, graph_id: &str) -> Result<(), String> {
        self.authorize_graph_id(graph_id)
            .map_err(|_| format!("graph not found: {graph_id}"))
    }

    fn rest_policy(
        &self,
        method: &Method,
        matched_path: &str,
    ) -> Result<RestPolicy, CellGraphBoundaryError> {
        let method = if method == Method::HEAD {
            Method::GET
        } else {
            method.clone()
        };
        let key = format!("{method} {matched_path}");
        if self.policy.rest_profile_denied.contains(&key)
            || self
                .policy
                .rest_profile_denied_any_method
                .contains(matched_path)
        {
            return Ok(RestPolicy::ProfileDenied);
        }
        if self.policy.rest_job_graph.contains(&key) {
            return Ok(RestPolicy::JobGraph);
        }
        if self.policy.rest_operation_graph.contains(&key) {
            return Ok(RestPolicy::OperationGraph);
        }
        if self.policy.rest_body_graph.contains(&key) {
            return Ok(RestPolicy::BodyGraph);
        }
        if self.policy.rest_global.contains(&key) {
            return Ok(RestPolicy::Global);
        }
        if self.policy.rest_path_graph.contains(&key) {
            return Ok(RestPolicy::PathGraph);
        }
        if [
            &self.policy.rest_global,
            &self.policy.rest_path_graph,
            &self.policy.rest_body_graph,
            &self.policy.rest_operation_graph,
            &self.policy.rest_job_graph,
            &self.policy.rest_profile_denied,
        ]
        .into_iter()
        .any(|entries| {
            entries.iter().any(|entry| {
                entry
                    .split_once(' ')
                    .is_some_and(|(_, path)| path == matched_path)
            })
        }) {
            // The path is classified, but Axum did not register this method.
            // Let its MethodRouter return the ordinary 405 without touching
            // state. Opaque `any` service proxies were denied above by path.
            return Ok(RestPolicy::Global);
        }
        Err(CellGraphBoundaryError::UnclassifiedRestRoute(key))
    }

    fn mcp_policy(&self, tool_name: &str) -> Result<McpPolicy, CellGraphBoundaryError> {
        if self.policy.mcp_profile_denied.contains(tool_name) {
            return Ok(McpPolicy::ProfileDenied);
        }
        if self.policy.mcp_job_graph.contains(tool_name) {
            return Ok(McpPolicy::JobGraph);
        }
        if self.policy.mcp_operation_guarded.contains(tool_name) {
            return Ok(McpPolicy::OperationGuarded);
        }
        if self.policy.mcp_global.contains(tool_name) {
            return Ok(McpPolicy::Global);
        }
        if self.mcp_graph_scoped.contains(tool_name) {
            return Ok(McpPolicy::GraphScoped);
        }
        Err(CellGraphBoundaryError::UnclassifiedMcpTool(
            tool_name.to_string(),
        ))
    }

    pub fn mcp_tool_visible(&self, tool_name: &str) -> bool {
        !self.is_enabled()
            || !matches!(
                self.mcp_policy(tool_name),
                Ok(McpPolicy::ProfileDenied) | Err(_)
            )
    }

    pub fn mcp_tool_visible_for_role(&self, tool_name: &str, role: CellRole) -> bool {
        if !self.is_enabled() {
            // The local/desktop loopback has no gateway-issued cell lease and
            // intentionally leaves the cell effect registry empty. Its bearer
            // token scopes remain authoritative; a nonexistent lease role must
            // not erase the entire MCP discovery surface.
            return true;
        }
        self.mcp_tool_visible(tool_name)
            && self
                .mcp_effects
                .get(tool_name)
                .and_then(minimum_role_for_effect)
                .is_some_and(|minimum| role >= minimum)
    }

    pub fn authorize_mcp_role(
        &self,
        tool_name: &str,
        role: CellRole,
    ) -> Result<(), CellGraphBoundaryError> {
        if !self.is_enabled() || self.mcp_tool_visible_for_role(tool_name, role) {
            Ok(())
        } else {
            Err(CellGraphBoundaryError::InsufficientRole(format!(
                "MCP tool {tool_name}"
            )))
        }
    }

    fn verify_cell_lease(&self, token: &str) -> Result<VerifiedCellLease, LeaseRefusal> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        self.verify_cell_lease_at(token, now)
    }

    /// `verify_cell_lease` against a given clock (seconds since the epoch), so the clock checks can be tested.
    fn verify_cell_lease_at(
        &self,
        token: &str,
        now: u64,
    ) -> Result<VerifiedCellLease, LeaseRefusal> {
        use base64::Engine as _;
        use hmac::{Hmac, Mac};
        use LeaseRefusalReason as R;

        let secret = self.lease_secret.as_deref().ok_or_else(|| {
            LeaseRefusal::new(
                R::NotConfigured,
                "cell lease verification is not configured",
            )
        })?;
        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(LeaseRefusal::new(R::Malformed, "malformed cell lease"));
        };
        let malformed = |what: &str| LeaseRefusal::new(R::Malformed, what.to_string());
        let header_json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(header)
            .map_err(|_| malformed("invalid cell lease header encoding"))?;
        let header_value: serde_json::Value = serde_json::from_slice(&header_json)
            .map_err(|_| malformed("invalid cell lease header"))?;
        if header_value.get("alg").and_then(serde_json::Value::as_str) != Some("HS256") {
            return Err(malformed("cell lease algorithm must be HS256"));
        }
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| malformed("invalid cell lease signature encoding"))?;
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| {
            LeaseRefusal::new(R::NotConfigured, "invalid cell lease verification secret")
        })?;
        mac.update(format!("{header}.{payload}").as_bytes());
        mac.verify_slice(&signature)
            .map_err(|_| LeaseRefusal::new(R::Signature, "invalid cell lease signature"))?;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| malformed("invalid cell lease payload encoding"))?;
        let claims: CellLeaseClaims =
            serde_json::from_slice(&payload).map_err(|_| malformed("invalid cell lease claims"))?;
        let unbound = |what: &str| LeaseRefusal::new(R::NotConfigured, what.to_string());
        let owner = self
            .owner_principal()
            .ok_or_else(|| unbound("cell has no owner binding"))?;
        let graph_id = self
            .owner_graph_id()
            .ok_or_else(|| unbound("cell has no graph binding"))?;
        let generation = self
            .graph_generation()
            .ok_or_else(|| unbound("cell has no generation binding"))?;
        let registry_revision = self
            .registry_revision()
            .ok_or_else(|| unbound("cell has no revision binding"))?;
        let expected_cell_id = bound_cell_id(owner, graph_id, generation);
        if claims.iss != "pn-gateway" || claims.aud != "gardend-cell" {
            return Err(LeaseRefusal::new(
                R::Issuer,
                "issuer or audience is not the gateway's",
            ));
        }
        if claims.owner != owner
            || claims.graph_id != graph_id
            || claims.generation != generation
            || claims.cell_id != expected_cell_id
        {
            return Err(LeaseRefusal::new(R::Binding, "lease is for another cell"));
        }
        if claims.registry_revision < registry_revision {
            return Err(LeaseRefusal::new(
                R::Revision,
                format!(
                    "lease registry revision {} is below this cell's {registry_revision}",
                    claims.registry_revision
                ),
            ));
        }
        if claims.sub.trim().is_empty()
            || claims.session_id.trim().is_empty()
            || claims.policy_revision == 0
        {
            return Err(LeaseRefusal::new(
                R::Principal,
                "lease names no principal, session or policy",
            ));
        }
        if claims.iat > now.saturating_add(CELL_LEASE_IAT_LEEWAY_SECS) {
            return Err(LeaseRefusal::new(
                R::ClockAhead,
                format!(
                    "engine_now={now} iat={} exp={} (iat is {}s ahead of this engine's clock; leeway {}s)",
                    claims.iat,
                    claims.exp,
                    claims.iat - now,
                    CELL_LEASE_IAT_LEEWAY_SECS
                ),
            ));
        }
        if claims.exp.saturating_add(CELL_LEASE_EXP_LEEWAY_SECS) < now {
            return Err(LeaseRefusal::new(
                R::Expired,
                format!(
                    "engine_now={now} iat={} exp={} (exp is {}s behind this engine's clock; leeway {}s)",
                    claims.iat,
                    claims.exp,
                    now - claims.exp,
                    CELL_LEASE_EXP_LEEWAY_SECS
                ),
            ));
        }
        Ok(VerifiedCellLease {
            principal: claims.sub,
            role: claims.role,
            policy_revision: claims.policy_revision,
        })
    }

    pub fn authorize_json_graph_references(
        &self,
        value: &serde_json::Value,
    ) -> Result<(), CellGraphBoundaryError> {
        match self.owner_graph_id() {
            Some(owner_graph_id) => authorize_json_graph_selectors(owner_graph_id, value),
            None => Ok(()),
        }
    }

    /// Apply the same ownership rule to every durable CRDT operation, whether
    /// it arrived through REST/MCP, an internal helper, or journal recovery.
    /// This runs before any graph lease, graph directory, or Y.Doc is opened.
    pub fn authorize_crdt_operation(
        &self,
        kind: &str,
        graph_id: &str,
        payload: &serde_json::Value,
    ) -> Result<(), CellGraphBoundaryError> {
        if !self.is_enabled() {
            return Ok(());
        }
        authorize_crdt_operation_for_owner(
            self.owner_graph_id().expect("enabled cell has owner"),
            kind,
            graph_id,
            payload,
        )
    }

    fn authorize_rest_effect(
        &self,
        method: &Method,
        matched_path: &str,
        headers: &axum::http::HeaderMap,
        state: &LoopbackState,
        body: Option<&serde_json::Value>,
    ) -> Result<(), Response> {
        let method = if method == Method::HEAD {
            Method::GET
        } else {
            method.clone()
        };
        let key = format!("{method} {matched_path}");
        let Some(effect) = self.rest_effects.get(&key) else {
            // The only routes intentionally registered with `any` are the
            // opaque service proxies. They are denied in cell mode, but still
            // authenticate their authoritative proxy effect before revealing
            // that denial.
            if self
                .policy
                .rest_profile_denied_any_method
                .contains(matched_path)
            {
                return require_loopback_scopes(headers, state, &["services.proxy"]);
            }
            return Err(CellGraphBoundaryError::UnclassifiedRestRoute(key).http_response());
        };
        let scope_mode = effect.scope_mode.as_deref().unwrap_or("all");
        match scope_mode {
            "public" => Ok(()),
            "bearer-token" => {
                if loopback_master_token_presented(headers, state) {
                    Ok(())
                } else {
                    Err(loopback_error(
                        StatusCode::UNAUTHORIZED,
                        "missing or invalid loopback token (Authorization header or bearer.<token> subprotocol)",
                    ))
                }
            }
            "bearer-or-signed-url" => {
                if !origin_allowed(headers, state) {
                    return Err(loopback_error(StatusCode::FORBIDDEN, "invalid origin"));
                }
                if bearer_token(headers).is_none() {
                    // Query-token validation is graph-local and remains in the
                    // handler. A foreign graph is mapped to the exact same
                    // unauthorized response as an invalid query token below.
                    Ok(())
                } else {
                    require_effect_scopes(headers, state, effect)
                }
            }
            "operation-kind" => {
                let kind = body
                    .and_then(serde_json::Value::as_object)
                    .and_then(|object| object.get("kind"))
                    .ok_or_else(|| {
                        CellGraphBoundaryError::InvalidRequest(
                            "CRDT operation kind is required".to_string(),
                        )
                        .http_response()
                    })?;
                let kind = kind
                    .as_str()
                    .map(str::trim)
                    .filter(|kind| !kind.is_empty())
                    .ok_or_else(|| {
                        CellGraphBoundaryError::InvalidRequest(
                            "CRDT operation kind must be a non-empty string".to_string(),
                        )
                        .http_response()
                    })?;
                let scopes = crdt_operation_scopes(kind).ok_or_else(|| {
                    CellGraphBoundaryError::InvalidRequest(format!(
                        "unsupported local CRDT operation kind {kind}"
                    ))
                    .http_response()
                })?;
                require_loopback_scopes(headers, state, &scopes)
            }
            "json-rpc-method" => Ok(()),
            "all" => require_effect_scopes(headers, state, effect),
            other => Err(CellGraphBoundaryError::InvalidRequest(format!(
                "unsupported REST scope mode {other}"
            ))
            .http_response()),
        }
    }

    pub fn authorize_job_id(
        &self,
        jobs: &crate::local_jobs::LocalJobRegistry,
        job_id: &str,
    ) -> Result<(), CellGraphBoundaryError> {
        if !self.is_enabled() {
            return Ok(());
        }
        if let Some(record) = jobs
            .get(job_id)
            .map_err(|error| CellGraphBoundaryError::InvalidRequest(error.message()))?
        {
            authorize_job_record(self, &record)?;
        } else {
            return Err(CellGraphBoundaryError::JobNotOwned);
        }
        Ok(())
    }

    pub fn filter_openapi(&self, openapi: &mut serde_json::Value) {
        if !self.is_enabled() {
            return;
        }
        let Some(paths) = openapi
            .get_mut("paths")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return;
        };
        for (path, methods) in paths.iter_mut() {
            let Some(methods) = methods.as_object_mut() else {
                continue;
            };
            methods.retain(|method, _| {
                let key = format!("{} {path}", method.to_ascii_uppercase());
                matches!(
                    self.rest_policy(
                        &Method::from_bytes(method.as_bytes()).unwrap_or(Method::GET),
                        path,
                    ),
                    Ok(RestPolicy::Global)
                        | Ok(RestPolicy::PathGraph)
                        | Ok(RestPolicy::BodyGraph)
                        | Ok(RestPolicy::OperationGraph)
                        | Ok(RestPolicy::JobGraph)
                ) && !self.policy.rest_profile_denied.contains(&key)
            });
        }
        paths.retain(|_, methods| {
            methods
                .as_object()
                .is_some_and(|methods| !methods.is_empty())
        });
        openapi["x-sophia-cellGraphBoundary"] = serde_json::json!("single-graph-v1");
    }

    /// Whether a graph-bound MCP caller (a delegation token on a multi-graph
    /// gardend) may see and call `tool_name`: every policy class but the
    /// profile-wide one, and nothing unclassified.
    pub fn mcp_tool_bindable(&self, tool_name: &str) -> bool {
        let policy = &self.policy;
        !policy.mcp_profile_denied.contains(tool_name)
            && (policy.mcp_graph_scoped.contains(tool_name)
                || policy.mcp_operation_guarded.contains(tool_name)
                || policy.mcp_job_graph.contains(tool_name)
                || policy.mcp_global.contains(tool_name))
    }

    /// A tool a public-mode visitor may call (`public_mode`): one that reads
    /// one graph, or a global one (vocabularies, artifact kinds). Never a job,
    /// operation-guarded, profile-wide or unclassified tool.
    pub fn mcp_tool_public(&self, tool_name: &str) -> bool {
        let policy = &self.policy;
        !policy.mcp_profile_denied.contains(tool_name)
            && !policy.mcp_job_graph.contains(tool_name)
            && !policy.mcp_operation_guarded.contains(tool_name)
            && (policy.mcp_graph_scoped.contains(tool_name)
                || policy.mcp_global.contains(tool_name))
    }

    /// A tool that reaches no graph (`mcpGlobal`).
    pub fn mcp_tool_global(&self, tool_name: &str) -> bool {
        self.policy.mcp_global.contains(tool_name)
    }

    /// Bind one MCP call to `graph_id` on a multi-graph gardend, the way a
    /// hosted cell binds every call to its one graph, with the same policy
    /// classes: a graph-scoped tool gets the graph filled in (under the
    /// argument name its schema declares, `graphId` or `graph_id`) and is
    /// refused when it names another graph anywhere in its arguments; a job
    /// tool reaches only jobs of this graph; `delete` and `crdt_operation`
    /// keep their operation guards; a profile-wide tool (list or create
    /// graphs, upload host files, start workflows) and an unclassified one
    /// are refused. A gardend that is a hosted cell binds through
    /// [`Self::scope_mcp_arguments`] instead and never calls this.
    pub fn bind_mcp_call_to_graph(
        &self,
        graph_id: &str,
        tool_name: &str,
        mut arguments: serde_json::Value,
        jobs: &crate::local_jobs::LocalJobRegistry,
    ) -> Result<serde_json::Value, CellGraphBoundaryError> {
        let policy = &self.policy;
        if policy.mcp_profile_denied.contains(tool_name) {
            return Err(CellGraphBoundaryError::ProfileWideOperation(format!(
                "MCP tool {tool_name}"
            )));
        }
        if policy.mcp_job_graph.contains(tool_name) {
            authorize_json_graph_selectors(graph_id, &arguments)?;
            for job_id in required_job_carriers(policy, tool_name, &arguments)? {
                let record = jobs
                    .get(job_id)
                    .map_err(|error| CellGraphBoundaryError::InvalidRequest(error.message()))?
                    .ok_or(CellGraphBoundaryError::JobNotOwned)?;
                if local_job_graph_id(&record).as_deref() != Some(graph_id) {
                    return Err(CellGraphBoundaryError::JobNotOwned);
                }
            }
            return Ok(arguments);
        }
        if policy.mcp_operation_guarded.contains(tool_name) {
            bind_graph_argument(graph_id, tool_name, &mut arguments)?;
            authorize_mcp_operation(tool_name, graph_id, &arguments)?;
            return Ok(arguments);
        }
        if policy.mcp_global.contains(tool_name) {
            return Ok(arguments);
        }
        if policy.mcp_graph_scoped.contains(tool_name) {
            bind_graph_argument(graph_id, tool_name, &mut arguments)?;
            return Ok(arguments);
        }
        Err(CellGraphBoundaryError::UnclassifiedMcpTool(
            tool_name.to_string(),
        ))
    }

    /// The one REST decision for a request bound to `graph_id`: the route's
    /// policy, and whether the request stays on that graph. A hosted cell asks
    /// it with its owner graph (`cell_graph_boundary_middleware`), a local
    /// door address with the graph it names (`authorize_door_rest`); neither
    /// has its own copy. The verdict is the path graph's (`{graph_id}` must be
    /// the bound graph; a job route without one is left to its handler); for
    /// a global, body, operation or profile-wide route it is `Ok` and the
    /// caller acts on the policy. An unclassified route is an error.
    fn bind_rest(
        &self,
        graph_id: &str,
        method: &Method,
        matched_path: &str,
        actual_path: &str,
    ) -> Result<(RestPolicy, Result<(), CellGraphBoundaryError>), CellGraphBoundaryError> {
        let policy = self.rest_policy(method, matched_path)?;
        let verdict = match policy {
            RestPolicy::PathGraph | RestPolicy::JobGraph => {
                match path_parameter(matched_path, actual_path, "{graph_id}") {
                    Some(named) if named.trim() == graph_id => Ok(()),
                    Some(_) => Err(CellGraphBoundaryError::GraphMismatch),
                    None if policy == RestPolicy::JobGraph
                        && !matched_path.contains("{graph_id}") =>
                    {
                        Ok(())
                    }
                    None => Err(CellGraphBoundaryError::InvalidRequest(
                        "graph-scoped route did not resolve graph_id".to_string(),
                    )),
                }
            }
            _ => Ok(()),
        };
        Ok((policy, verdict))
    }

    /// A REST request that arrived under `/o/{owner}/g/{graph}` on a local
    /// gardend ([`Self::bind_rest`] with that graph). A body, operation or
    /// profile-wide route is refused: in a cell their graph is checked by the
    /// handlers against the owner graph, which a local gardend does not have,
    /// so under the door nothing would check it.
    /// Whether a route takes its graph from the request body, through
    /// [`CellGraphJson`] (every `restBodyGraph` route does), which binds the
    /// body to an address's graph under the local door.
    pub fn is_body_graph_route(&self, method: &Method, matched_path: &str) -> bool {
        matches!(
            self.rest_policy(method, matched_path),
            Ok(RestPolicy::BodyGraph)
        )
    }

    pub fn authorize_door_rest(
        &self,
        graph_id: &str,
        method: &Method,
        matched_path: &str,
        actual_path: &str,
    ) -> Result<(), CellGraphBoundaryError> {
        let (policy, verdict) = self.bind_rest(graph_id, method, matched_path, actual_path)?;
        match policy {
            RestPolicy::Global => Ok(()),
            RestPolicy::PathGraph | RestPolicy::JobGraph => verdict,
            RestPolicy::BodyGraph | RestPolicy::OperationGraph | RestPolicy::ProfileDenied => Err(
                CellGraphBoundaryError::ProfileWideOperation(format!("{method} {matched_path}")),
            ),
        }
    }

    pub fn scope_mcp_arguments(
        &self,
        tool_name: &str,
        mut arguments: serde_json::Value,
        jobs: &crate::local_jobs::LocalJobRegistry,
    ) -> Result<serde_json::Value, CellGraphBoundaryError> {
        let Some(owner_graph_id) = self.owner_graph_id() else {
            return Ok(arguments);
        };
        match self.mcp_policy(tool_name)? {
            McpPolicy::Global => Ok(arguments),
            McpPolicy::ProfileDenied => Err(CellGraphBoundaryError::ProfileWideOperation(format!(
                "MCP tool {tool_name}"
            ))),
            McpPolicy::JobGraph => {
                // A declared graph selector is only a consistency assertion;
                // the durable job record below is the resource authority.
                // Validate both so a contradictory request fails closed while
                // never mistaking the supplied graph id for ownership proof.
                authorize_json_graph_selectors(owner_graph_id, &arguments)?;
                for job_id in required_job_carriers(&self.policy, tool_name, &arguments)? {
                    let record = jobs
                        .get(job_id)
                        .map_err(|error| CellGraphBoundaryError::InvalidRequest(error.message()))?
                        .ok_or(CellGraphBoundaryError::JobNotOwned)?;
                    authorize_job_record(self, &record)?;
                }
                Ok(arguments)
            }
            McpPolicy::OperationGuarded => {
                scope_graph_arguments(owner_graph_id, &mut arguments)?;
                authorize_mcp_operation(tool_name, owner_graph_id, &arguments)?;
                Ok(arguments)
            }
            McpPolicy::GraphScoped => {
                scope_graph_arguments(owner_graph_id, &mut arguments)?;
                Ok(arguments)
            }
        }
    }
}

/// JSON extractor for the closed set of routes whose graph selector lives in
/// the request body. It parses exactly once into `Value`, checks/injects the
/// cell owner, then moves the same allocations into `T` via `from_value`.
pub struct CellGraphJson<T>(pub T);

impl<S, T> FromRequest<S> for CellGraphJson<T>
where
    S: Send + Sync,
    Arc<LoopbackState>: FromRef<S>,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let loopback_state = Arc::<LoopbackState>::from_ref(state);
        // A local gardend's address bound to one graph (`/o/{owner}/g/{graph}`,
        // `loopback_door`): the bound graph stands in for the body's, as a
        // cell's owner graph does, and a body naming another is refused.
        if !loopback_state.cell_graph.is_enabled() {
            if let Some(crate::loopback_door::DoorGraph(graph)) = request
                .extensions()
                .get::<crate::loopback_door::DoorGraph>()
                .cloned()
            {
                let Json(mut value) = Json::<serde_json::Value>::from_request(request, state)
                    .await
                    .map_err(|rejection| rejection.into_response())?;
                scope_graph_arguments(&graph, &mut value).map_err(|error| match error {
                    CellGraphBoundaryError::GraphMismatch => loopback_error(
                        StatusCode::FORBIDDEN,
                        &format!(
                            "this address is bound to the graph \"{graph}\"; the body names another graph"
                        ),
                    ),
                    other => other.http_response(),
                })?;
                return serde_json::from_value(value)
                    .map(CellGraphJson)
                    .map_err(|error| {
                        loopback_error(StatusCode::UNPROCESSABLE_ENTITY, &error.to_string())
                    });
            }
            return Json::<T>::from_request(request, state)
                .await
                .map(|Json(value)| CellGraphJson(value))
                .map_err(|rejection| rejection.into_response());
        }
        let method = request.method().clone();
        let headers = request.headers().clone();
        let matched_path = request
            .extensions()
            .get::<MatchedPath>()
            .map(|path| path.as_str().to_string())
            .ok_or_else(|| {
                CellGraphBoundaryError::InvalidRequest(
                    "graph-scoped request did not resolve a route".to_string(),
                )
                .http_response()
            })?;
        let Json(mut value) = Json::<serde_json::Value>::from_request(request, state)
            .await
            .map_err(|rejection| rejection.into_response())?;
        loopback_state.cell_graph.authorize_rest_effect(
            &method,
            &matched_path,
            &headers,
            &loopback_state,
            Some(&value),
        )?;
        let owner_graph_id = loopback_state
            .cell_graph
            .owner_graph_id()
            .expect("enabled cell has owner");
        scope_graph_arguments(owner_graph_id, &mut value).map_err(|error| error.http_response())?;
        if matches!(
            loopback_state
                .cell_graph
                .rest_policy(&method, &matched_path),
            Ok(RestPolicy::OperationGraph)
        ) {
            let object = value.as_object().expect("scoped graph JSON is an object");
            let kind = required_string(object, "kind", "CRDT operation kind")
                .map_err(|error| error.http_response())?;
            let graph_id =
                required_graph_selector(object).map_err(|error| error.http_response())?;
            let null_payload = serde_json::Value::Null;
            let payload = object.get("payload").unwrap_or(&null_payload);
            loopback_state
                .cell_graph
                .authorize_crdt_operation(kind, graph_id, payload)
                .map_err(|error| error.http_response())?;
        }
        serde_json::from_value(value)
            .map(CellGraphJson)
            .map_err(|error| loopback_error(StatusCode::UNPROCESSABLE_ENTITY, &error.to_string()))
    }
}

/// The idle clock moves for this request, now and at its end (see `CellLifecycle::admit_request_deferred`).
fn note_request_activity(state: &LoopbackState, request: &Request) {
    state.lifecycle.note_external_request();
    if let Some(verified) = request
        .extensions()
        .get::<crate::cell_lifecycle::RequestVerified>()
    {
        verified.set();
    }
}

pub async fn cell_graph_boundary_middleware(
    State(state): State<Arc<LoopbackState>>,
    mut request: Request,
    next: Next,
) -> Response {
    if !state.cell_graph.is_enabled() {
        return run_with_cell_lease(request, next).await;
    }
    // On a bound cell the activity layer admits a request without moving the idle clock
    // (`CellLifecycle::admit_request_deferred`): this layer moves it, once the lease is verified. A request whose lease
    // is refused is not activity (2026-12-11: refused requests kept a refusing engine awake).
    // CORS preflight never dispatches a graph operation. Keep it independent
    // of the method-specific ownership catalog even if layer ordering changes.
    if request.method() == Method::OPTIONS {
        note_request_activity(&state, &request);
        return run_with_cell_lease(request, next).await;
    }
    let Some(matched_path) = request.extensions().get::<MatchedPath>() else {
        // A fallback/404 has no handler and therefore cannot touch graph
        // state. Preserve the router's ordinary not-found semantics.
        if request.uri().path() != "/health" {
            note_request_activity(&state, &request);
        }
        return run_with_cell_lease(request, next).await;
    };
    let matched_path = matched_path.as_str().to_string();
    let anonymous_signed_image = matched_path == "/artifacts/{graph_id}/images/{image_id}"
        && bearer_token(request.headers()).is_none();
    if matched_path != "/health" && !anonymous_signed_image {
        let verified = request
            .headers()
            .get("x-sophia-cell-lease")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| LeaseRefusal::new(LeaseRefusalReason::Missing, "missing cell lease"))
            .and_then(|token| state.cell_graph.verify_cell_lease(token));
        let verified = match verified {
            Ok(verified) => verified,
            Err(error) => {
                log::warn!(target: "cell_lease", "request rejected: {error}");
                return cell_lease_refused_response(error.reason);
            }
        };
        note_request_activity(&state, &request);
        let method = if request.method() == Method::HEAD {
            Method::GET
        } else {
            request.method().clone()
        };
        let key = format!("{method} {matched_path}");
        if let Some(effect) = state.cell_graph.rest_effects.get(&key) {
            let minimum = minimum_role_for_effect(effect);
            if minimum.is_none_or(|minimum| verified.role < minimum) {
                return loopback_error(
                    StatusCode::FORBIDDEN,
                    "cell role does not permit this operation",
                );
            }
        }
        request.extensions_mut().insert(verified);
    } else if anonymous_signed_image {
        note_request_activity(&state, &request);
    }
    // Enabled, so the owner graph is there.
    let owner_graph_id = state.cell_graph.owner_graph_id().unwrap_or_default();
    let (policy, verdict) = match state.cell_graph.bind_rest(
        owner_graph_id,
        request.method(),
        &matched_path,
        request.uri().path(),
    ) {
        Ok(decision) => decision,
        Err(error) => return error.http_response(),
    };
    match policy {
        RestPolicy::Global | RestPolicy::BodyGraph | RestPolicy::OperationGraph => {
            run_with_cell_lease(request, next).await
        }
        RestPolicy::ProfileDenied => {
            if let Err(response) = state.cell_graph.authorize_rest_effect(
                request.method(),
                &matched_path,
                request.headers(),
                &state,
                None,
            ) {
                return response;
            }
            CellGraphBoundaryError::ProfileWideOperation(format!(
                "{} {matched_path}",
                request.method()
            ))
            .http_response()
        }
        RestPolicy::PathGraph => {
            if let Err(response) = state.cell_graph.authorize_rest_effect(
                request.method(),
                &matched_path,
                request.headers(),
                &state,
                None,
            ) {
                return response;
            }
            match verdict {
                Ok(()) => run_with_cell_lease(request, next).await,
                Err(_) if anonymous_signed_image => loopback_error(
                    StatusCode::UNAUTHORIZED,
                    "missing or invalid image access token",
                ),
                Err(error) => error.http_response(),
            }
        }
        RestPolicy::JobGraph => {
            if let Err(response) = state.cell_graph.authorize_rest_effect(
                request.method(),
                &matched_path,
                request.headers(),
                &state,
                None,
            ) {
                return response;
            }
            if let Err(error) = verdict {
                return error.http_response();
            }
            // Job records live in the profile job registry. Their handlers
            // call `authorize_job_id` after bearer/scope validation so an
            // unauthenticated request cannot turn the boundary into a job
            // existence oracle or force disk reads.
            run_with_cell_lease(request, next).await
        }
    }
}

async fn run_with_cell_lease(request: Request, next: Next) -> Response {
    match request.extensions().get::<VerifiedCellLease>().cloned() {
        Some(lease) => CURRENT_CELL_LEASE.scope(lease, next.run(request)).await,
        None => next.run(request).await,
    }
}

pub fn path_parameter<'a>(
    matched_path: &str,
    actual_path: &'a str,
    parameter: &str,
) -> Option<&'a str> {
    matched_path
        .trim_matches('/')
        .split('/')
        .zip(actual_path.trim_matches('/').split('/'))
        .find_map(|(template, actual)| (template == parameter).then_some(actual))
}

fn authorize_job_record(
    boundary: &CellGraphBoundary,
    record: &crate::local_jobs::LocalJobRecord,
) -> Result<(), CellGraphBoundaryError> {
    let matches = local_job_graph_id(record).as_deref() == boundary.owner_graph_id()
        && record.owner_principal.as_deref() == boundary.owner_principal()
        && record.graph_generation == boundary.graph_generation();
    matches
        .then_some(())
        .ok_or(CellGraphBoundaryError::JobNotOwned)
}

fn required_job_carriers<'a>(
    policy: &CellGraphBoundaryPolicy,
    tool_name: &str,
    arguments: &'a serde_json::Value,
) -> Result<Vec<&'a str>, CellGraphBoundaryError> {
    let object = arguments.as_object().ok_or_else(|| {
        CellGraphBoundaryError::InvalidRequest("MCP tool arguments must be an object".to_string())
    })?;
    let keys = policy
        .mcp_job_carriers
        .get(tool_name)
        .ok_or_else(|| CellGraphBoundaryError::UnclassifiedMcpTool(tool_name.to_string()))?;
    let mut selected: Option<(&str, &str)> = None;
    for key in keys {
        if let Some(value) = object.get(key) {
            let value = value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    CellGraphBoundaryError::InvalidRequest(format!(
                        "resource carrier {key} must be a non-empty string"
                    ))
                })?;
            if let Some((selected_key, selected_value)) = selected {
                if value != selected_value {
                    return Err(CellGraphBoundaryError::InvalidRequest(format!(
                        "resource carrier aliases {selected_key} and {key} disagree"
                    )));
                }
            } else {
                selected = Some((key.as_str(), value));
            }
        }
    }
    let selected = selected.map(|(_, value)| value).ok_or_else(|| {
        CellGraphBoundaryError::InvalidRequest(format!("one of {} is required", keys.join(", ")))
    })?;
    // Validate every conventional durable-resource carrier present, even if
    // it is not part of this tool's preferred alias set. This prevents a
    // permissive downstream schema from smuggling a second, foreign job id.
    let mut carriers = vec![selected];
    for key in ["job_id", "jobId", "operation_id", "operationId"] {
        let Some(value) = object.get(key) else {
            continue;
        };
        let value = value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                CellGraphBoundaryError::InvalidRequest(format!(
                    "resource carrier {key} must be a non-empty string"
                ))
            })?;
        if !carriers.contains(&value) {
            carriers.push(value);
        }
    }
    Ok(carriers)
}

/// How public mode (`public_mode`) classes a REST route: by where its graph
/// is named, with the scopes the effect registry gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicRouteClass {
    /// No graph (health, vocabularies, capabilities).
    Global,
    /// The graph is the `{graph_id}` of its path.
    PathGraph,
    /// The graph is named in its JSON body.
    BodyGraph,
    /// Jobs, CRDT operations, profile-wide routes: never a visitor's.
    Other,
}

#[derive(Debug, Clone)]
pub struct PublicRoute {
    pub class: PublicRouteClass,
    pub scopes: Vec<String>,
}

/// The class and scopes of `method matched_path`, from the same embedded
/// policy and effect registry a hosted cell enforces (parsed once). `None`
/// for a route either of them does not know: public mode refuses it.
pub fn public_route(method: &Method, matched_path: &str) -> Option<PublicRoute> {
    static TABLES: std::sync::OnceLock<
        Option<(CellGraphBoundaryPolicy, BTreeMap<String, EffectEntry>)>,
    > = std::sync::OnceLock::new();
    let (policy, effects) = TABLES
        .get_or_init(|| {
            let policy: CellGraphBoundaryPolicy = serde_json::from_str(POLICY_JSON).ok()?;
            let (effects, _) = parse_effect_registry().ok()?;
            Some((policy, effects))
        })
        .as_ref()?;
    let key = format!("{method} {matched_path}");
    let effect = effects.get(&key)?;
    let class = if policy.rest_profile_denied.contains(&key)
        || policy.rest_profile_denied_any_method.contains(matched_path)
        || policy.rest_job_graph.contains(&key)
        || policy.rest_operation_graph.contains(&key)
    {
        PublicRouteClass::Other
    } else if policy.rest_body_graph.contains(&key) {
        PublicRouteClass::BodyGraph
    } else if policy.rest_global.contains(&key) {
        PublicRouteClass::Global
    } else if policy.rest_path_graph.contains(&key) {
        PublicRouteClass::PathGraph
    } else {
        return None;
    };
    Some(PublicRoute {
        class,
        scopes: effect.scopes.clone(),
    })
}

/// Every graph a JSON body names (`graphId`, `graph_id`, `sourceGraphId`,
/// `targetGraphId`, `sceneGraphId`, at any depth), by the rules
/// [`authorize_json_graph_selectors`] applies in a cell: a new-graph selector
/// or any other `*GraphId(s)` key is refused.
pub fn json_graph_selectors(
    value: &serde_json::Value,
) -> Result<Vec<String>, CellGraphBoundaryError> {
    fn visit(
        value: &serde_json::Value,
        depth: usize,
        found: &mut Vec<String>,
    ) -> Result<(), CellGraphBoundaryError> {
        if depth > 64 {
            return Err(CellGraphBoundaryError::InvalidRequest(
                "graph-scoped JSON nesting exceeds the boundary limit".to_string(),
            ));
        }
        match value {
            serde_json::Value::Object(object) => {
                for (key, nested) in object {
                    let normalized = key
                        .chars()
                        .filter(|character| character.is_ascii_alphanumeric())
                        .flat_map(char::to_lowercase)
                        .collect::<String>();
                    match normalized.as_str() {
                        "newgraphid" => {
                            return Err(CellGraphBoundaryError::ProfileWideOperation(
                                "graph creation selector newGraphId".to_string(),
                            ))
                        }
                        "graphid" | "sourcegraphid" | "targetgraphid" | "scenegraphid" => {
                            found.push(require_selector_string(key, nested)?.to_string());
                        }
                        _ if normalized.ends_with("graphid")
                            || normalized.ends_with("graphids") =>
                        {
                            return Err(CellGraphBoundaryError::InvalidRequest(format!(
                                "unsupported graph selector {key}"
                            )));
                        }
                        _ => {}
                    }
                    visit(nested, depth + 1, found)?;
                }
            }
            serde_json::Value::Array(values) => {
                for nested in values {
                    visit(nested, depth + 1, found)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut found = Vec::new();
    visit(value, 0, &mut found)?;
    Ok(found)
}

fn authorize_json_graph_selectors(
    owner_graph_id: &str,
    value: &serde_json::Value,
) -> Result<(), CellGraphBoundaryError> {
    fn visit(
        owner_graph_id: &str,
        value: &serde_json::Value,
        depth: usize,
    ) -> Result<(), CellGraphBoundaryError> {
        if depth > 64 {
            return Err(CellGraphBoundaryError::InvalidRequest(
                "graph-scoped JSON nesting exceeds the cell boundary limit".to_string(),
            ));
        }
        match value {
            serde_json::Value::Object(object) => {
                for (key, nested) in object {
                    let normalized = key
                        .chars()
                        .filter(|character| character.is_ascii_alphanumeric())
                        .flat_map(char::to_lowercase)
                        .collect::<String>();
                    match normalized.as_str() {
                        "newgraphid" => {
                            require_selector_string(key, nested)?;
                            return Err(CellGraphBoundaryError::ProfileWideOperation(
                                "graph creation selector newGraphId".to_string(),
                            ));
                        }
                        "graphid" | "sourcegraphid" | "targetgraphid" | "scenegraphid" => {
                            let requested = require_selector_string(key, nested)?;
                            if requested != owner_graph_id {
                                return Err(CellGraphBoundaryError::GraphMismatch);
                            }
                        }
                        _ if normalized.ends_with("graphid")
                            || normalized.ends_with("graphids") =>
                        {
                            return Err(CellGraphBoundaryError::InvalidRequest(format!(
                                "unsupported graph selector {key}"
                            )));
                        }
                        _ => {}
                    }
                    visit(owner_graph_id, nested, depth + 1)?;
                }
            }
            serde_json::Value::Array(values) => {
                for nested in values {
                    visit(owner_graph_id, nested, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    visit(owner_graph_id, value, 0)
}

fn require_selector_string<'a>(
    key: &str,
    value: &'a serde_json::Value,
) -> Result<&'a str, CellGraphBoundaryError> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            CellGraphBoundaryError::InvalidRequest(format!(
                "graph selector {key} must be a non-empty string"
            ))
        })
}

fn scope_graph_arguments(
    owner_graph_id: &str,
    arguments: &mut serde_json::Value,
) -> Result<(), CellGraphBoundaryError> {
    authorize_json_graph_selectors(owner_graph_id, arguments)?;
    let object = arguments.as_object_mut().ok_or_else(|| {
        CellGraphBoundaryError::InvalidRequest(
            "graph-scoped request arguments must be an object".to_string(),
        )
    })?;
    if !object.contains_key("graphId") && !object.contains_key("graph_id") {
        object.insert(
            "graphId".to_string(),
            serde_json::Value::String(owner_graph_id.to_string()),
        );
    }
    Ok(())
}

/// [`scope_graph_arguments`] for a graph-bound caller on a multi-graph
/// gardend: any graph the arguments name must be `graph_id`, and when they
/// name none it is filled in under the name the tool's schema declares (a
/// tool such as `create_artifact_text` accepts `graph_id` only).
fn bind_graph_argument(
    graph_id: &str,
    tool_name: &str,
    arguments: &mut serde_json::Value,
) -> Result<(), CellGraphBoundaryError> {
    authorize_json_graph_selectors(graph_id, arguments)?;
    let object = arguments.as_object_mut().ok_or_else(|| {
        CellGraphBoundaryError::InvalidRequest(
            "graph-scoped request arguments must be an object".to_string(),
        )
    })?;
    if !object.contains_key("graphId") && !object.contains_key("graph_id") {
        object.insert(
            catalog_graph_argument(tool_name).to_string(),
            serde_json::Value::String(graph_id.to_string()),
        );
    }
    Ok(())
}

/// The graph argument a catalog tool's schema declares: `graphId` when it has
/// it, else `graph_id`.
pub fn catalog_graph_argument(tool_name: &str) -> &'static str {
    static SNAKE_ONLY: std::sync::OnceLock<BTreeSet<String>> = std::sync::OnceLock::new();
    let snake_only = SNAKE_ONLY.get_or_init(|| {
        let catalog: serde_json::Value =
            serde_json::from_str(MCP_CATALOG_JSON).unwrap_or(serde_json::Value::Null);
        catalog
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter(|tool| {
                tool.pointer("/inputSchema/properties")
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|properties| {
                        properties.contains_key("graph_id") && !properties.contains_key("graphId")
                    })
            })
            .filter_map(|tool| tool.get("name").and_then(serde_json::Value::as_str))
            .map(str::to_string)
            .collect()
    });
    if snake_only.contains(tool_name) {
        "graph_id"
    } else {
        "graphId"
    }
}

fn required_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
    label: &str,
) -> Result<&'a str, CellGraphBoundaryError> {
    object
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            CellGraphBoundaryError::InvalidRequest(format!("{label} must be a non-empty string"))
        })
}

fn required_graph_selector(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<&str, CellGraphBoundaryError> {
    for key in ["graphId", "graph_id"] {
        if let Some(value) = object.get(key) {
            return require_selector_string(key, value);
        }
    }
    Err(CellGraphBoundaryError::InvalidRequest(
        "graph selector is required".to_string(),
    ))
}

fn authorize_mcp_operation(
    tool_name: &str,
    owner_graph_id: &str,
    arguments: &serde_json::Value,
) -> Result<(), CellGraphBoundaryError> {
    let object = arguments.as_object().ok_or_else(|| {
        CellGraphBoundaryError::InvalidRequest("MCP tool arguments must be an object".to_string())
    })?;
    match tool_name {
        "delete" => {
            let delete_type = required_string(object, "type", "delete type")?.to_ascii_lowercase();
            if matches!(delete_type.as_str(), "graph" | "graphs") {
                return Err(CellGraphBoundaryError::ProfileWideOperation(
                    "MCP delete(type=graph)".to_string(),
                ));
            }
            Ok(())
        }
        "crdt_operation" => {
            let kind = required_string(object, "kind", "CRDT operation kind")?;
            let graph_id = required_graph_selector(object)?;
            let null_payload = serde_json::Value::Null;
            let payload = object.get("payload").unwrap_or(&null_payload);
            authorize_crdt_operation_for_owner(owner_graph_id, kind, graph_id, payload)
        }
        _ => Err(CellGraphBoundaryError::UnclassifiedMcpTool(
            tool_name.to_string(),
        )),
    }
}

fn authorize_crdt_operation_for_owner(
    owner_graph_id: &str,
    kind: &str,
    graph_id: &str,
    payload: &serde_json::Value,
) -> Result<(), CellGraphBoundaryError> {
    if graph_id.trim() != owner_graph_id {
        return Err(CellGraphBoundaryError::GraphMismatch);
    }
    if kind.trim() == "graph.importArchive" {
        return Err(CellGraphBoundaryError::ProfileWideOperation(
            "CRDT operation graph.importArchive".to_string(),
        ));
    }
    if kind.trim() == "graph.restoreArchive" {
        let object = payload.as_object().ok_or_else(|| {
            CellGraphBoundaryError::InvalidRequest(
                "graph.restoreArchive payload must be an object".to_string(),
            )
        })?;
        let new_graph_id = required_string(object, "newGraphId", "restore target graph")?;
        if new_graph_id != owner_graph_id {
            return Err(CellGraphBoundaryError::GraphMismatch);
        }
        for required in [
            "archiveSha256",
            "sourceGraphId",
            "sourceUserId",
            "planDigest",
        ] {
            required_string(object, required, required)?;
        }
        for required in [
            "targetGeneration",
            "expectedDocumentCount",
            "expectedRdfTripleCount",
        ] {
            if !object.get(required).is_some_and(serde_json::Value::is_u64) {
                return Err(CellGraphBoundaryError::InvalidRequest(format!(
                    "{required} must be a non-negative integer"
                )));
            }
        }
        let preservation_v2 = match object.get("formatVersion") {
            None => false,
            Some(value) if value.as_u64() == Some(2) => true,
            _ => {
                return Err(CellGraphBoundaryError::InvalidRequest(
                    "graph.restoreArchive unsupported explicit formatVersion".to_string(),
                ))
            }
        };
        if object
            .get("includesArtifacts")
            .and_then(serde_json::Value::as_bool)
            != Some(preservation_v2)
        {
            return Err(CellGraphBoundaryError::InvalidRequest(
                "graph.restoreArchive artifacts require explicit preservation formatVersion 2"
                    .to_string(),
            ));
        }
        // Consume exactly the validated top-level target. Descendants and
        // aliases still pass through the closed, recursive selector policy.
        let mut remainder = object.clone();
        remainder.remove("newGraphId");
        return authorize_json_graph_selectors(
            owner_graph_id,
            &serde_json::Value::Object(remainder),
        );
    }
    authorize_json_graph_selectors(owner_graph_id, payload)
}

fn require_effect_scopes(
    headers: &axum::http::HeaderMap,
    state: &LoopbackState,
    effect: &EffectEntry,
) -> Result<(), Response> {
    let required = effect.scopes.iter().map(String::as_str).collect::<Vec<_>>();
    require_loopback_scopes(headers, state, &required)
}

fn minimum_role_for_effect(effect: &EffectEntry) -> Option<CellRole> {
    let mut minimum = CellRole::Viewer;
    for scope in &effect.scopes {
        let role = match scope.as_str() {
            "artifacts.read"
            | "diagnostics.crdt-timings.read"
            | "documents.history.read"
            | "documents.read"
            | "entities.read"
            | "graphs.export"
            | "graphs.read"
            | "images.read"
            | "ingestion.config.read"
            | "jobs.read"
            | "loopback.manifest.read"
            | "loopback.openapi.read"
            | "mcp.tools.call"
            | "mcp.tools.read"
            | "memory.read"
            | "orientation.read"
            | "profile.read"
            | "rdf.dump"
            | "rdf.query"
            | "runtime.capabilities.read"
            | "salience.read"
            | "search.lexical.read"
            | "search.semantic.read"
            | "semantic.index.read"
            | "semantic.models.read"
            | "services.read"
            | "time-travel.read"
            | "wires.read"
            | "workspace.read" => CellRole::Viewer,
            "artifacts.delete"
            | "artifacts.ingest"
            | "artifacts.write"
            | "documents.delete.crdt"
            | "documents.snapshots.delete"
            | "documents.snapshots.write"
            | "documents.write.crdt"
            | "entities.delete"
            | "entities.write"
            | "graphs.delete"
            | "graphs.import"
            | "graphs.write"
            | "images.write"
            | "imports.web.write"
            | "ingestion.config.write"
            | "jobs.cancel"
            | "memory.write"
            | "rdf.load"
            | "rdf.update"
            | "rdf.update.grapevine"
            | "salience.write"
            | "semantic.index.cancel"
            | "semantic.index.write"
            | "semantic.models.write"
            | "operations.invoke"
            | "emporium.ingest.runs"
            | "sessions.drive"
            | "services.manage"
            | "services.proxy"
            | "time-travel.restore"
            | "time-travel.write"
            | "wires.delete"
            | "wires.write"
            | "workspace.delete.crdt"
            | "workspace.write.crdt" => CellRole::Editor,
            // source_pull also writes its ledger/checkpoint and repairs pending
            // effects and projections. Its sources.read scope is not a promise
            // of a read-only handler; viewers must not trigger those writes.
            "sources.read" | "sources.write" | "sources.rebuild" => CellRole::Editor,
            "graphs.restore" => CellRole::Owner,
            _ => return None,
        };
        minimum = minimum.max(role);
    }
    Some(minimum)
}

pub fn bound_cell_id(owner: &str, graph_id: &str, generation: u64) -> String {
    let digest = Sha256::digest(format!("{owner}\0{graph_id}\0{generation}").as_bytes());
    let mut hex = String::with_capacity(40);
    for byte in digest.iter().take(20) {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("c-{hex}")
}

fn validate_disjoint_policy_sets(policy: &CellGraphBoundaryPolicy) -> Result<(), String> {
    let rest_sets = [
        ("restGlobal", &policy.rest_global),
        ("restPathGraph", &policy.rest_path_graph),
        ("restBodyGraph", &policy.rest_body_graph),
        ("restOperationGraph", &policy.rest_operation_graph),
        ("restJobGraph", &policy.rest_job_graph),
        ("restProfileDenied", &policy.rest_profile_denied),
    ];
    for (index, (left_name, left)) in rest_sets.iter().enumerate() {
        for (right_name, right) in rest_sets.iter().skip(index + 1) {
            if let Some(overlap) = left.intersection(right).next() {
                return Err(format!(
                    "cell graph REST policy overlap between {left_name} and {right_name}: {overlap}"
                ));
            }
        }
    }
    let job_handler_operations = policy
        .rest_job_handlers
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    if job_handler_operations != policy.rest_job_graph {
        return Err("restJobHandlers keys must exactly match the restJobGraph policy".to_string());
    }
    let mcp_sets = [
        ("mcpGlobal", &policy.mcp_global),
        ("mcpJobGraph", &policy.mcp_job_graph),
        ("mcpOperationGuarded", &policy.mcp_operation_guarded),
        ("mcpProfileDenied", &policy.mcp_profile_denied),
        ("mcpGraphScoped", &policy.mcp_graph_scoped),
    ];
    for (index, (left_name, left)) in mcp_sets.iter().enumerate() {
        for (right_name, right) in mcp_sets.iter().skip(index + 1) {
            if let Some(overlap) = left.intersection(right).next() {
                return Err(format!(
                    "cell graph MCP policy overlap between {left_name} and {right_name}: {overlap}"
                ));
            }
        }
    }
    let carrier_tools = policy
        .mcp_job_carriers
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    if carrier_tools != policy.mcp_job_graph {
        return Err(
            "mcpJobCarriers keys must exactly match the mcpJobGraph policy set".to_string(),
        );
    }
    for (tool_name, keys) in &policy.mcp_job_carriers {
        if keys.is_empty() || keys.iter().any(|key| key.trim().is_empty()) {
            return Err(format!(
                "MCP job tool {tool_name} must declare non-empty resource carrier keys"
            ));
        }
    }
    Ok(())
}

fn validate_effect_registry(
    policy: &CellGraphBoundaryPolicy,
) -> Result<(BTreeMap<String, EffectEntry>, BTreeMap<String, EffectEntry>), String> {
    // Pin the authoritative artifact byte-for-byte. The original branch used
    // separate JS/Rust reconstructions of selected fields; those gates
    // disagreed on the same file and made every cell refuse to start. One raw
    // digest is language-neutral, while the structural checks below still
    // validate route/tool coverage and load-bearing effects semantically.
    let actual_registry_sha256 = format!("{:x}", Sha256::digest(EFFECT_REGISTRY_JSON.as_bytes()));
    if actual_registry_sha256 != policy.effect_registry_sha256 {
        return Err(format!(
            "loopback effect registry changed: policy pins {}, registry is {actual_registry_sha256}",
            policy.effect_registry_sha256
        ));
    }
    let (rest_effects, mcp_effects) = parse_effect_registry()?;

    for (operation, effect) in &rest_effects {
        let path = operation
            .split_once(' ')
            .map(|(_, path)| path)
            .unwrap_or_default();
        let has_service_effect = effect
            .scopes
            .iter()
            .any(|scope| matches!(scope.as_str(), "services.manage" | "services.proxy"));
        if has_service_effect
            && !policy.rest_profile_denied.contains(operation)
            && !policy.rest_profile_denied_any_method.contains(path)
        {
            return Err(format!(
                "REST operation {operation} has a child-service effect but is not denied in cell mode"
            ));
        }
        if effect.scopes.iter().any(|scope| scope == "graphs.delete")
            && !policy.rest_profile_denied.contains(operation)
        {
            return Err(format!(
                "REST operation {operation} can delete a graph but is not denied in cell mode"
            ));
        }
        if effect.scope_mode.as_deref() == Some("operation-kind")
            && !policy.rest_operation_graph.contains(operation)
        {
            return Err(format!(
                "REST operation {operation} has dynamic effects without an operation-aware cell guard"
            ));
        }
    }
    Ok((rest_effects, mcp_effects))
}

fn parse_effect_registry(
) -> Result<(BTreeMap<String, EffectEntry>, BTreeMap<String, EffectEntry>), String> {
    let registry: EffectRegistry = serde_json::from_str(EFFECT_REGISTRY_JSON)
        .map_err(|error| format!("parse embedded loopback effect registry: {error}"))?;
    let mut rest_effects = BTreeMap::new();
    for effect in registry.routes {
        let method = effect
            .method
            .as_deref()
            .ok_or_else(|| "REST effect is missing method".to_string())?;
        let path = effect
            .path
            .as_deref()
            .ok_or_else(|| "REST effect is missing path".to_string())?;
        let key = format!("{} {path}", method.to_ascii_uppercase());
        if rest_effects.insert(key.clone(), effect).is_some() {
            return Err(format!("duplicate REST effect entry {key}"));
        }
    }
    let mut mcp_effects = BTreeMap::new();
    for effect in registry.mcp_tools {
        let name = effect
            .name
            .clone()
            .ok_or_else(|| "MCP effect is missing name".to_string())?;
        if mcp_effects.insert(name.clone(), effect).is_some() {
            return Err(format!("duplicate MCP effect entry {name}"));
        }
    }

    Ok((rest_effects, mcp_effects))
}

fn known_catalog_tools() -> Result<BTreeSet<String>, String> {
    let catalog: serde_json::Value = serde_json::from_str(MCP_CATALOG_JSON)
        .map_err(|error| format!("parse embedded MCP tool catalog: {error}"))?;
    let tools = catalog
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "embedded MCP tool catalog has no tools array".to_string())?;
    tools
        .iter()
        .map(|tool| {
            tool.get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| "embedded MCP tool is missing a name".to_string())
        })
        .collect()
}

fn validate_and_classify_mcp_catalog(
    policy: &CellGraphBoundaryPolicy,
    effects: &BTreeMap<String, EffectEntry>,
) -> Result<BTreeSet<String>, String> {
    let catalog: serde_json::Value = serde_json::from_str(MCP_CATALOG_JSON)
        .map_err(|error| format!("parse embedded MCP tool catalog: {error}"))?;
    let tools = catalog
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "embedded MCP tool catalog has no tools array".to_string())?;
    let mut catalog_names = BTreeSet::new();
    let mut graph_scoped = BTreeSet::new();
    for tool in tools {
        let name = tool
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "embedded MCP tool is missing a name".to_string())?;
        if !catalog_names.insert(name.to_string()) {
            return Err(format!("duplicate MCP tool in embedded catalog: {name}"));
        }
        let effect = effects
            .get(name)
            .ok_or_else(|| format!("MCP tool {name} has no authoritative effect entry"))?;
        let has_service_effect = effect
            .scopes
            .iter()
            .any(|scope| matches!(scope.as_str(), "services.manage" | "services.proxy"));
        if has_service_effect && !policy.mcp_profile_denied.contains(name) {
            return Err(format!(
                "MCP tool {name} has a child-service effect but is not denied in cell mode"
            ));
        }
        if name == "upload_artifact" && !policy.mcp_profile_denied.contains(name) {
            return Err(
                "MCP upload_artifact reads arbitrary host paths and must be denied in cell mode"
                    .to_string(),
            );
        }
        if name == "swarm_load" && !policy.mcp_profile_denied.contains(name) {
            return Err(
                "MCP swarm_load reads arbitrary host paths and must be denied in cell mode"
                    .to_string(),
            );
        }
        if effect.scopes.iter().any(|scope| scope == "graphs.delete")
            && !policy.mcp_operation_guarded.contains(name)
            && !policy.mcp_profile_denied.contains(name)
        {
            return Err(format!(
                "MCP tool {name} can delete graphs without an operation-aware cell guard"
            ));
        }
        if effect.scopes.iter().any(|scope| scope == "graphs.import")
            && !policy.mcp_operation_guarded.contains(name)
            && !policy.mcp_profile_denied.contains(name)
        {
            return Err(format!(
                "MCP tool {name} can import graphs without an operation-aware cell guard"
            ));
        }
        let classes = [
            policy.mcp_global.contains(name),
            policy.mcp_job_graph.contains(name),
            policy.mcp_operation_guarded.contains(name),
            policy.mcp_profile_denied.contains(name),
            policy.mcp_graph_scoped.contains(name),
        ]
        .into_iter()
        .filter(|classified| *classified)
        .count();
        if classes != 1 {
            return Err(format!(
                "MCP tool {name} must have exactly one explicit cell-boundary policy (found {classes})"
            ));
        }
        if !policy.mcp_graph_scoped.contains(name) {
            continue;
        }
        let properties = tool
            .pointer("/inputSchema/properties")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| format!("MCP tool {name} has no inputSchema properties"))?;
        if !properties.contains_key("graphId") && !properties.contains_key("graph_id") {
            return Err(format!(
                "MCP tool {name} is unclassified by the cell graph boundary"
            ));
        }
        graph_scoped.insert(name.to_string());
    }
    for classified in policy
        .mcp_global
        .iter()
        .chain(policy.mcp_job_graph.iter())
        .chain(policy.mcp_operation_guarded.iter())
        .chain(policy.mcp_profile_denied.iter())
        .chain(policy.mcp_graph_scoped.iter())
    {
        if !catalog_names.contains(classified) {
            return Err(format!(
                "cell graph boundary classifies unknown MCP tool {classified}"
            ));
        }
    }
    let actual_sha256 = sha256_lines(catalog_names.iter().map(String::as_str));
    if actual_sha256 != policy.mcp_surface_sha256 {
        return Err(format!(
            "MCP surface changed: policy pins {}, catalog is {actual_sha256}",
            policy.mcp_surface_sha256
        ));
    }
    let effect_names = effects.keys().cloned().collect::<BTreeSet<_>>();
    if effect_names != catalog_names {
        return Err("MCP effect registry and catalog tool names differ".to_string());
    }
    Ok(graph_scoped)
}

fn validate_rest_openapi_surface(
    policy: &CellGraphBoundaryPolicy,
    effects: &BTreeMap<String, EffectEntry>,
) -> Result<(), String> {
    let openapi: serde_json::Value =
        serde_json::from_str(crate::runtime_config::LOCAL_OPENAPI_JSON)
            .map_err(|error| format!("parse embedded local OpenAPI: {error}"))?;
    let paths = openapi
        .get("paths")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "embedded local OpenAPI has no paths object".to_string())?;
    let mut operations = Vec::new();
    for (path, methods) in paths {
        let methods = methods
            .as_object()
            .ok_or_else(|| format!("local OpenAPI path {path} is not an object"))?;
        for method in methods.keys() {
            operations.push(format!("{} {path}", method.to_ascii_uppercase()));
        }
    }
    operations.sort();
    let actual_sha256 = sha256_lines(operations.iter().map(String::as_str));
    if actual_sha256 != policy.rest_surface_sha256 {
        return Err(format!(
            "REST surface changed: policy pins {}, OpenAPI is {actual_sha256}",
            policy.rest_surface_sha256
        ));
    }
    let operations = operations.into_iter().collect::<BTreeSet<_>>();
    let effect_operations = effects.keys().cloned().collect::<BTreeSet<_>>();
    if operations != effect_operations {
        return Err("REST effect registry and OpenAPI operations differ".to_string());
    }
    Ok(())
}

fn sha256_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    let mut hasher = Sha256::new();
    for line in lines {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_jobs::LocalJobRegistry;
    use base64::Engine as _;
    use hmac::{Hmac, Mac};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};
    use uuid::Uuid;

    fn sign_test_lease(secret: &[u8], claims: &serde_json::Value) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(claims).unwrap());
        let signing_input = format!("{header}.{payload}");
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(signing_input.as_bytes());
        let signature =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{signing_input}.{signature}")
    }

    #[test]
    fn desktop_mode_is_noop_and_cell_mode_hides_foreign_graphs() {
        let desktop = CellGraphBoundary::for_test(None);
        assert!(desktop.authorize_graph_id("graph-b").is_ok());
        assert!(desktop.mcp_tool_visible_for_role("get_workspace", CellRole::Owner));
        assert!(desktop.mcp_tool_visible_for_role("create_document", CellRole::Viewer));

        let cell = CellGraphBoundary::for_test(Some("graph-a"));
        assert!(cell.authorize_graph_id("graph-a").is_ok());
        assert_eq!(
            cell.authorize_graph_id("graph-b"),
            Err(CellGraphBoundaryError::GraphMismatch)
        );
        #[cfg(all(feature = "headless", not(feature = "desktop")))]
        {
            assert!(cell.authorize_graph_self_heal("graph-a").is_ok());
            assert_eq!(
                cell.authorize_graph_self_heal("graph-b"),
                Err("graph not found: graph-b".to_string())
            );
        }
        assert!(CellGraphBoundary::new(Some(String::new())).is_err());
    }

    #[test]
    fn artifact_text_signed_roles_and_exact_graph_authority() {
        let secret = b"html-lease-test-secret-at-least-32-bytes".to_vec();
        let cell = CellGraphBoundary::new_with_binding(
            Some("graph-a".into()),
            Some("user:owner".into()),
            Some(3),
            Some(9),
            Some(secret.clone()),
        )
        .unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for role in [CellRole::Viewer, CellRole::Editor, CellRole::Owner] {
            let claims = serde_json::json!({"iss":"pn-gateway","aud":"gardend-cell","sub":"user:html","owner":"user:owner","graphId":"graph-a","generation":3,"cellId":bound_cell_id("user:owner","graph-a",3),"role":role,"policyRevision":7,"registryRevision":9,"sessionId":"html-native-test","iat":now,"exp":now+60});
            let verified = cell
                .verify_cell_lease(&sign_test_lease(&secret, &claims))
                .unwrap();
            assert!(cell
                .authorize_mcp_role("read_artifact", verified.role)
                .is_ok());
            for tool in ["create_artifact_text", "write_artifact_text"] {
                assert_eq!(
                    cell.authorize_mcp_role(tool, verified.role).is_ok(),
                    role >= CellRole::Editor
                );
            }
            let mut wrong = claims.clone();
            wrong["graphId"] = serde_json::json!("foreign");
            assert!(cell
                .verify_cell_lease(&sign_test_lease(&secret, &wrong))
                .is_err());
        }
        assert!(matches!(
            cell.rest_policy(&Method::GET, "/artifacts/{graph_id}/{artifact_id}/text"),
            Ok(RestPolicy::PathGraph)
        ));
        assert!(cell
            .authorize_crdt_operation("artifact.mutateText", "foreign", &serde_json::json!({}))
            .is_err());
    }

    #[test]
    fn agent_status_signed_role_and_graph_refusals() {
        let secret = b"status-synthetic-lease-secret-at-least-32".to_vec();
        let cell = CellGraphBoundary::new_with_binding(
            Some("graph-a".into()),
            Some("user:owner".into()),
            Some(3),
            Some(9),
            Some(secret.clone()),
        )
        .unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for role in [CellRole::Viewer, CellRole::Editor, CellRole::Owner] {
            let claims = serde_json::json!({"iss":"pn-gateway","aud":"gardend-cell","sub":"user:status","owner":"user:owner","graphId":"graph-a","generation":3,"cellId":bound_cell_id("user:owner","graph-a",3),"role":role,"policyRevision":7,"registryRevision":9,"sessionId":"status-native-test","iat":now,"exp":now+60});
            let verified = cell
                .verify_cell_lease(&sign_test_lease(&secret, &claims))
                .unwrap();
            assert_eq!(verified.principal, "user:status");
            assert!(cell
                .authorize_mcp_role("agent_status", verified.role)
                .is_ok());
            assert_eq!(
                cell.authorize_mcp_role("status", verified.role).is_ok(),
                role >= CellRole::Editor
            );
            assert_eq!(
                cell.mcp_tool_visible_for_role("status", verified.role),
                role >= CellRole::Editor
            );
            let mut foreign = claims.clone();
            foreign["graphId"] = serde_json::json!("foreign");
            assert!(cell
                .verify_cell_lease(&sign_test_lease(&secret, &foreign))
                .is_err());
        }
        let jobs = LocalJobRegistry::new(
            std::env::temp_dir().join(format!("garden-status-jobs-{}", uuid::Uuid::new_v4())),
        )
        .unwrap();
        assert!(cell
            .scope_mcp_arguments("status", serde_json::json!({"graphId":"foreign"}), &jobs)
            .is_err());
        assert!(cell
            .scope_mcp_arguments(
                "agent_status",
                serde_json::json!({"graphId":"graph-a","graph_id":"foreign"}),
                &jobs
            )
            .is_err());
    }

    #[test]
    fn agent_self_image_is_editor_gated_and_graph_bound() {
        let secret = b"self-image-synthetic-lease-secret-at-least-32".to_vec();
        let cell = CellGraphBoundary::new_with_binding(
            Some("graph-a".into()),
            Some("user:owner".into()),
            Some(3),
            Some(9),
            Some(secret.clone()),
        )
        .unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for role in [CellRole::Viewer, CellRole::Editor, CellRole::Owner] {
            let claims = serde_json::json!({"iss":"pn-gateway","aud":"gardend-cell","sub":"user:self-image","owner":"user:owner","graphId":"graph-a","generation":3,"cellId":bound_cell_id("user:owner","graph-a",3),"role":role,"policyRevision":7,"registryRevision":9,"sessionId":"self-image-native-test","iat":now,"exp":now+60});
            let verified = cell
                .verify_cell_lease(&sign_test_lease(&secret, &claims))
                .unwrap();
            // It writes artifact bytes + RDF: Viewers neither see nor call it.
            assert_eq!(
                cell.authorize_mcp_role("agent_self_image", verified.role)
                    .is_ok(),
                role >= CellRole::Editor
            );
            assert_eq!(
                cell.mcp_tool_visible_for_role("agent_self_image", verified.role),
                role >= CellRole::Editor
            );
        }
        let jobs = LocalJobRegistry::new(
            std::env::temp_dir().join(format!("garden-self-image-jobs-{}", uuid::Uuid::new_v4())),
        )
        .unwrap();
        assert!(cell
            .scope_mcp_arguments(
                "agent_self_image",
                serde_json::json!({"graphId":"foreign"}),
                &jobs
            )
            .is_err());
        assert!(cell
            .scope_mcp_arguments(
                "agent_self_image",
                serde_json::json!({"graphId":"graph-a","graph_id":"foreign"}),
                &jobs
            )
            .is_err());
    }

    #[test]
    fn signed_cell_lease_is_exactly_bound_and_roles_filter_discovery() {
        let secret = b"test-cell-lease-secret-at-least-32-bytes".to_vec();
        let cell = CellGraphBoundary::new_with_binding(
            Some("graph-a".to_string()),
            Some("user:test-owner".to_string()),
            Some(3),
            Some(9),
            Some(secret.clone()),
        )
        .unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = serde_json::json!({
            "iss": "pn-gateway",
            "aud": "gardend-cell",
            "sub": "user:reader",
            "owner": "user:test-owner",
            "graphId": "graph-a",
            "generation": 3,
            "cellId": bound_cell_id("user:test-owner", "graph-a", 3),
            "role": "viewer",
            "policyRevision": 7,
            "registryRevision": 9,
            "sessionId": "session-1",
            "iat": now,
            "exp": now + 60,
        });
        let verified = cell
            .verify_cell_lease(&sign_test_lease(&secret, &claims))
            .unwrap();
        assert_eq!(verified.principal, "user:reader");
        assert_eq!(verified.role, CellRole::Viewer);
        assert!(cell.mcp_tool_visible_for_role("search_documents", CellRole::Viewer));
        assert!(!cell.mcp_tool_visible_for_role("create_document", CellRole::Viewer));
        assert!(cell.mcp_tool_visible_for_role("create_document", CellRole::Editor));
        assert_eq!(
            cell.authorize_mcp_role("create_document", CellRole::Viewer),
            Err(CellGraphBoundaryError::InsufficientRole(
                "MCP tool create_document".to_string()
            ))
        );

        for (field, wrong) in [
            ("owner", serde_json::json!("user:other")),
            ("graphId", serde_json::json!("graph-b")),
            ("generation", serde_json::json!(4)),
            ("registryRevision", serde_json::json!(8)),
            ("cellId", serde_json::json!("c-wrong")),
            (
                "exp",
                serde_json::json!(now.saturating_sub(CELL_LEASE_EXP_LEEWAY_SECS + 30)),
            ),
        ] {
            let mut poisoned = claims.clone();
            poisoned[field] = wrong;
            assert!(
                cell.verify_cell_lease(&sign_test_lease(&secret, &poisoned))
                    .is_err(),
                "poisoned {field} lease must fail closed"
            );
        }
        let mut token = sign_test_lease(&secret, &claims);
        token.push('x');
        assert!(cell.verify_cell_lease(&token).is_err());
    }

    /// A bound cell (owner user:owner, graph-a, generation 3, registry revision 9) and a signer for it.
    fn lease_fixture() -> (CellGraphBoundary, Vec<u8>, serde_json::Value) {
        let secret = b"lease-refusal-unit-secret-at-least-32-bytes".to_vec();
        let cell = CellGraphBoundary::new_with_binding(
            Some("graph-a".into()),
            Some("user:owner".into()),
            Some(3),
            Some(9),
            Some(secret.clone()),
        )
        .unwrap();
        let claims = serde_json::json!({"iss":"pn-gateway","aud":"gardend-cell","sub":"user:u","owner":"user:owner","graphId":"graph-a","generation":3,"cellId":bound_cell_id("user:owner","graph-a",3),"role":"editor","policyRevision":7,"registryRevision":9,"sessionId":"s-1","iat":1_000_000u64,"exp":1_000_060u64});
        (cell, secret, claims)
    }

    fn refusal_of(
        cell: &CellGraphBoundary,
        secret: &[u8],
        claims: &serde_json::Value,
        now: u64,
    ) -> Option<LeaseRefusalReason> {
        cell.verify_cell_lease_at(&sign_test_lease(secret, claims), now)
            .err()
            .map(|refusal| refusal.reason)
    }

    #[test]
    fn a_refused_lease_names_one_reason_per_failed_claim() {
        use LeaseRefusalReason as R;
        let (cell, secret, claims) = lease_fixture();
        let now = 1_000_010;
        assert_eq!(refusal_of(&cell, &secret, &claims, now), None);
        let with = |field: &str, value: serde_json::Value| {
            let mut c = claims.clone();
            c[field] = value;
            c
        };
        for (field, value, reason) in [
            ("iss", serde_json::json!("other"), R::Issuer),
            ("aud", serde_json::json!("other"), R::Issuer),
            ("owner", serde_json::json!("user:other"), R::Binding),
            ("graphId", serde_json::json!("graph-b"), R::Binding),
            ("generation", serde_json::json!(4), R::Binding),
            ("cellId", serde_json::json!("c-wrong"), R::Binding),
            ("registryRevision", serde_json::json!(8), R::Revision),
            ("sub", serde_json::json!(""), R::Principal),
            ("sessionId", serde_json::json!(" "), R::Principal),
            ("policyRevision", serde_json::json!(0), R::Principal),
        ] {
            assert_eq!(
                refusal_of(&cell, &secret, &with(field, value), now),
                Some(reason),
                "{field}"
            );
        }
        // a higher revision than the cell booted with is fine (the registry moved on)
        assert_eq!(
            refusal_of(
                &cell,
                &secret,
                &with("registryRevision", serde_json::json!(10)),
                now
            ),
            None
        );
        // not signed with this cell's secret, and not a token
        assert_eq!(
            refusal_of(
                &cell,
                b"another-secret-at-least-32-bytes-long",
                &claims,
                now
            ),
            Some(R::Signature)
        );
        assert_eq!(
            cell.verify_cell_lease_at("x.y", now)
                .err()
                .map(|e| e.reason),
            Some(R::Malformed)
        );
    }

    #[test]
    fn the_clock_allowances_are_30_seconds_each_way_and_a_clock_refusal_logs_both_clocks() {
        use LeaseRefusalReason as R;
        assert_eq!(CELL_LEASE_IAT_LEEWAY_SECS, 30);
        assert_eq!(CELL_LEASE_EXP_LEEWAY_SECS, 30);
        let (cell, secret, claims) = lease_fixture(); // iat 1_000_000, exp 1_000_060
                                                      // the engine's clock behind the minting clock: iat ahead of it by 8 s (the incident), 30 s (the edge), 31 s
        assert_eq!(refusal_of(&cell, &secret, &claims, 1_000_000 - 8), None);
        assert_eq!(refusal_of(&cell, &secret, &claims, 1_000_000 - 30), None);
        assert_eq!(
            refusal_of(&cell, &secret, &claims, 1_000_000 - 31),
            Some(R::ClockAhead)
        );
        // the engine's clock ahead: exp behind it by 30 s (the edge) and 31 s
        assert_eq!(refusal_of(&cell, &secret, &claims, 1_000_060 + 30), None);
        assert_eq!(
            refusal_of(&cell, &secret, &claims, 1_000_060 + 31),
            Some(R::Expired)
        );
        // the log line carries the engine's clock and the claim's iat and exp, the response carries neither
        let refusal = cell
            .verify_cell_lease_at(&sign_test_lease(&secret, &claims), 1_000_000 - 90)
            .unwrap_err();
        let line = refusal.to_string();
        assert!(line.starts_with("clock_ahead:"), "{line}");
        for part in ["engine_now=999910", "iat=1000000", "exp=1000060"] {
            assert!(line.contains(part), "{line}");
        }
    }

    #[tokio::test]
    async fn a_refused_lease_answers_401_with_the_distinct_code_and_only_the_coarse_reason() {
        let response = cell_lease_refused_response(LeaseRefusalReason::ClockAhead);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], CELL_LEASE_REFUSED_CODE);
        assert_eq!(body["code"], "cell_lease_refused");
        assert_eq!(body["reason"], "clock_ahead");
        assert_eq!(body["error"], "invalid cell authorization lease");
        assert_eq!(
            body.as_object().unwrap().len(),
            4,
            "ok, error, code, reason and nothing else"
        );
    }

    #[test]
    fn bound_cell_boots_with_zero_surface_drift() {
        // The embedded policy pins must match the embedded artifacts exactly:
        // any drift here reaches production as a boot-time
        // `cell_surface_drift` error on every gardend cell. The parity gate
        // checks the same invariants in CI; this unit makes `cargo test`
        // sufficient to catch a surface change that forgot the policy.
        let cell = CellGraphBoundary::for_test(Some("graph-a"));
        assert_eq!(
            cell.surface_drift(),
            &[] as &[String],
            "embedded cell-boundary policy has drifted from the embedded surface artifacts"
        );
    }

    #[test]
    fn source_tools_allow_signed_editors_and_owners_but_not_viewers() {
        let secret = b"source-role-test-secret-at-least-32-bytes".to_vec();
        let cell = CellGraphBoundary::new_with_binding(
            Some("graph-a".to_string()),
            Some("user:test-owner".to_string()),
            Some(3),
            Some(9),
            Some(secret.clone()),
        )
        .unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for role in [CellRole::Viewer, CellRole::Editor, CellRole::Owner] {
            let claims = serde_json::json!({
                "iss": "pn-gateway",
                "aud": "gardend-cell",
                "sub": "user:source-caller",
                "owner": "user:test-owner",
                "graphId": "graph-a",
                "generation": 3,
                "cellId": bound_cell_id("user:test-owner", "graph-a", 3),
                "role": role,
                "policyRevision": 7,
                "registryRevision": 9,
                "sessionId": "source-session",
                "iat": now,
                "exp": now + 60,
            });
            let verified = cell
                .verify_cell_lease(&sign_test_lease(&secret, &claims))
                .unwrap();
            assert_eq!(verified.role, role);
            for (tool, scope) in [
                ("source_pull", "sources.read"),
                ("source_push", "sources.write"),
                ("source_rebuild", "sources.rebuild"),
            ] {
                // Use the embedded effect registry and the same discovery and
                // dispatch gates as hosted MCP, not a separate role table.
                let effect = cell.mcp_effects.get(tool).expect("registered source tool");
                assert!(effect.scopes.iter().any(|value| value == scope));
                assert_eq!(cell.mcp_policy(tool), Ok(McpPolicy::GraphScoped));
                assert_eq!(minimum_role_for_effect(effect), Some(CellRole::Editor));
                let permitted = role >= CellRole::Editor;
                assert_eq!(
                    cell.mcp_tool_visible_for_role(tool, verified.role),
                    permitted
                );
                assert_eq!(
                    cell.authorize_mcp_role(tool, verified.role).is_ok(),
                    permitted
                );
            }

            // Making sources reachable must not turn a valid signature for
            // another graph/incarnation into authority over this cell.
            for (field, wrong) in [
                ("graphId", serde_json::json!("graph-b")),
                ("generation", serde_json::json!(4)),
                ("owner", serde_json::json!("user:other")),
            ] {
                let mut foreign = claims.clone();
                foreign[field] = wrong;
                assert!(cell
                    .verify_cell_lease(&sign_test_lease(&secret, &foreign))
                    .is_err());
            }
        }
    }

    #[test]
    fn source_tools_still_fail_closed_for_an_unclassified_effect() {
        let mut cell = CellGraphBoundary::for_test(Some("graph-a"));
        Arc::make_mut(&mut cell.mcp_effects)
            .get_mut("source_pull")
            .expect("registered source pull")
            .scopes
            .push("sources.future".to_string());
        for role in [CellRole::Viewer, CellRole::Editor, CellRole::Owner] {
            assert!(!cell.mcp_tool_visible_for_role("source_pull", role));
            assert!(matches!(
                cell.authorize_mcp_role("source_pull", role),
                Err(CellGraphBoundaryError::InsufficientRole(_))
            ));
        }
    }

    #[test]
    fn create_once_signed_roles_graph_binding_and_closed_surface_negatives() {
        let secret = b"create-once-role-test-secret-at-least-32-bytes".to_vec();
        let cell = CellGraphBoundary::new_with_binding(
            Some("graph-a".into()),
            Some("user:test-owner".into()),
            Some(3),
            Some(9),
            Some(secret.clone()),
        )
        .unwrap();
        assert!(cell.surface_drift.is_empty());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for role in [CellRole::Viewer, CellRole::Editor, CellRole::Owner] {
            let claims = serde_json::json!({
                "iss":"pn-gateway", "aud":"gardend-cell", "sub":"user:caller", "owner":"user:test-owner",
                "graphId":"graph-a", "generation":3, "cellId":bound_cell_id("user:test-owner","graph-a",3),
                "role":role, "policyRevision":7, "registryRevision":9, "sessionId":"create-once-test", "iat":now, "exp":now+60,
            });
            let verified = cell
                .verify_cell_lease(&sign_test_lease(&secret, &claims))
                .unwrap();
            assert_eq!(
                cell.authorize_mcp_role("create_document_once", verified.role)
                    .is_ok(),
                role >= CellRole::Editor
            );
            assert_eq!(
                cell.mcp_tool_visible_for_role("create_document_once", verified.role),
                role >= CellRole::Editor
            );
            let mut foreign = claims.clone();
            foreign["graphId"] = serde_json::json!("graph-b");
            assert!(cell
                .verify_cell_lease(&sign_test_lease(&secret, &foreign))
                .is_err());
        }
        let jobs_dir = std::env::temp_dir().join(format!(
            "garden-create-once-boundary-{}",
            uuid::Uuid::new_v4()
        ));
        let jobs = crate::local_jobs::LocalJobRegistry::new(jobs_dir.clone()).unwrap();
        assert!(cell
            .scope_mcp_arguments(
                "create_document_once",
                serde_json::json!({"graph_id":"graph-b"}),
                &jobs
            )
            .is_err());
        assert!(cell
            .authorize_crdt_operation("document.createOnce", "graph-b", &serde_json::json!({}))
            .is_err());
        assert!(cell
            .authorize_mcp_role("create_document_once_future", CellRole::Owner)
            .is_err());
        assert!(
            crate::loopback_scopes::crdt_operation_scopes("document.createOnceFuture").is_none()
        );
        let mut policy: CellGraphBoundaryPolicy = serde_json::from_str(POLICY_JSON).unwrap();
        policy.effect_registry_sha256 = "stale".into();
        assert!(validate_effect_registry(&policy).is_err());
        let mut policy: CellGraphBoundaryPolicy = serde_json::from_str(POLICY_JSON).unwrap();
        policy.mcp_surface_sha256 = "stale".into();
        assert!(validate_and_classify_mcp_catalog(&policy, &cell.mcp_effects).is_err());
        let mut unclassified = cell.clone();
        Arc::make_mut(&mut unclassified.mcp_effects)
            .get_mut("create_document_once")
            .unwrap()
            .scopes
            .push("future.unknown".into());
        assert!(unclassified
            .authorize_mcp_role("create_document_once", CellRole::Owner)
            .is_err());
        drop(jobs);
        let _ = std::fs::remove_dir_all(jobs_dir);
    }

    #[test]
    fn route_policy_is_closed_and_lifecycle_routes_are_denied() {
        let cell = CellGraphBoundary::for_test(Some("graph-a"));
        assert_eq!(
            cell.rest_policy(&Method::GET, "/documents/{graph_id}"),
            Ok(RestPolicy::PathGraph)
        );
        assert_eq!(
            cell.rest_policy(&Method::POST, "/api/sparql/query"),
            Ok(RestPolicy::BodyGraph)
        );
        assert_eq!(
            cell.rest_policy(&Method::POST, "/api/crdt/operations"),
            Ok(RestPolicy::OperationGraph)
        );
        assert_eq!(
            cell.rest_policy(&Method::GET, "/health"),
            Ok(RestPolicy::Global)
        );
        assert_eq!(
            cell.rest_policy(&Method::DELETE, "/graphs/{graph_id}"),
            Ok(RestPolicy::ProfileDenied)
        );
        assert_eq!(
            cell.rest_policy(&Method::PATCH, "/graphs"),
            Ok(RestPolicy::Global)
        );
        assert!(matches!(
            cell.rest_policy(&Method::GET, "/new-profile-wide-route"),
            Err(CellGraphBoundaryError::UnclassifiedRestRoute(_))
        ));
    }

    #[test]
    fn boundary_error_statuses_are_stable_and_owner_free() {
        let mismatch = CellGraphBoundaryError::GraphMismatch.http_response();
        assert_eq!(mismatch.status(), StatusCode::NOT_FOUND);
        assert!(!CellGraphBoundaryError::GraphMismatch
            .mcp_message()
            .contains("graph-a"));
        assert_eq!(CellGraphBoundaryError::GraphMismatch.mcp_code(), -32004);
        assert_eq!(
            CellGraphBoundaryError::InvalidRequest("bad".to_string()).mcp_code(),
            -32602
        );

        let denied =
            CellGraphBoundaryError::ProfileWideOperation("GET /graphs".to_string()).http_response();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        let unclassified =
            CellGraphBoundaryError::UnclassifiedRestRoute("GET /new".to_string()).http_response();
        assert_eq!(unclassified.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn path_parameter_extracts_graph_and_job_without_decoding_data() {
        assert_eq!(
            path_parameter(
                "/navigation/{graph_id}/job-result/{job_id}",
                "/navigation/graph-a/job-result/job-1",
                "{graph_id}",
            ),
            Some("graph-a")
        );
        assert_eq!(
            path_parameter(
                "/navigation/{graph_id}/job-result/{job_id}",
                "/navigation/graph-a/job-result/job-1",
                "{job_id}",
            ),
            Some("job-1")
        );
    }

    #[test]
    fn cell_openapi_hides_disabled_operations_without_changing_desktop() {
        let source = serde_json::json!({
            "paths": {
                "/graphs": {"get": {}, "post": {}},
                "/graphs/{graph_id}": {"get": {}, "put": {}, "delete": {}},
                "/documents/{graph_id}": {"get": {}},
            }
        });
        let mut desktop_openapi = source.clone();
        CellGraphBoundary::for_test(None).filter_openapi(&mut desktop_openapi);
        assert_eq!(desktop_openapi, source);

        let mut cell_openapi = source;
        CellGraphBoundary::for_test(Some("graph-a")).filter_openapi(&mut cell_openapi);
        assert!(cell_openapi["paths"].get("/graphs").is_none());
        assert!(cell_openapi["paths"]["/graphs/{graph_id}"]
            .get("delete")
            .is_none());
        assert!(cell_openapi["paths"]["/graphs/{graph_id}"]
            .get("get")
            .is_some());
        assert_eq!(
            cell_openapi["x-sophia-cellGraphBoundary"],
            "single-graph-v1"
        );
    }

    #[test]
    fn mcp_scope_injects_owner_and_rejects_alias_and_wire_target_mismatches() {
        let jobs_dir =
            std::env::temp_dir().join(format!("garden-cell-boundary-jobs-{}", Uuid::new_v4()));
        let jobs = LocalJobRegistry::new(jobs_dir.clone()).expect("job registry");
        let cell = CellGraphBoundary::for_test(Some("graph-a"));

        for tool in [
            "read_document",
            "source_pull",
            "source_push",
            "source_rebuild",
        ] {
            assert_eq!(
                cell.scope_mcp_arguments(tool, serde_json::json!({}), &jobs)
                    .unwrap()
                    .get("graphId"),
                Some(&serde_json::json!("graph-a"))
            );
            assert_eq!(
                cell.scope_mcp_arguments(tool, serde_json::json!({"graph_id": "graph-b"}), &jobs,),
                Err(CellGraphBoundaryError::GraphMismatch)
            );
        }
        assert_eq!(
            cell.scope_mcp_arguments(
                "create_wires",
                serde_json::json!({
                    "graphId": "graph-a",
                    "wires": [{"targetGraphId": "graph-b"}],
                }),
                &jobs,
            ),
            Err(CellGraphBoundaryError::GraphMismatch)
        );
        assert!(matches!(
            cell.scope_mcp_arguments("list_graphs", serde_json::json!({}), &jobs),
            Err(CellGraphBoundaryError::ProfileWideOperation(_))
        ));

        let valid_restore = serde_json::json!({
            "newGraphId": "graph-a",
            "archiveSha256": "a".repeat(64),
            "sourceGraphId": "graph-a",
            "sourceUserId": "test-owner",
            "targetGeneration": 1,
            "planDigest": "b".repeat(64),
            "expectedDocumentCount": 1,
            "expectedRdfTripleCount": 2,
            "includesArtifacts": false,
        });
        assert!(cell
            .authorize_crdt_operation("graph.restoreArchive", "graph-a", &valid_restore)
            .is_ok());
        let mut foreign_restore = valid_restore.clone();
        foreign_restore["newGraphId"] = serde_json::json!("graph-b");
        assert_eq!(
            cell.authorize_crdt_operation("graph.restoreArchive", "graph-a", &foreign_restore,),
            Err(CellGraphBoundaryError::GraphMismatch)
        );
        let mut artifact_restore = valid_restore;
        artifact_restore["includesArtifacts"] = serde_json::json!(true);
        assert!(matches!(
            cell.authorize_crdt_operation("graph.restoreArchive", "graph-a", &artifact_restore,),
            Err(CellGraphBoundaryError::InvalidRequest(_))
        ));

        let _ = fs::remove_dir_all(jobs_dir);
    }

    /// A delegation token binds one MCP call to its graph on a multi-graph
    /// gardend, with the hosted cell's policy classes: the graph is filled in
    /// under the schema's own argument name, another graph is refused anywhere
    /// in the arguments, profile-wide and unclassified tools are refused, and
    /// a job tool reaches only the graph's jobs.
    #[test]
    fn a_graph_bound_call_gets_its_graph_and_reaches_no_other() {
        let jobs_dir =
            std::env::temp_dir().join(format!("garden-bound-call-jobs-{}", Uuid::new_v4()));
        let jobs = LocalJobRegistry::new(jobs_dir.clone()).expect("job registry");
        let gardend = CellGraphBoundary::for_test(None);
        assert!(!gardend.is_enabled(), "a multi-graph gardend, not a cell");
        let bind = |tool: &str, arguments: serde_json::Value| {
            gardend.bind_mcp_call_to_graph("notes", tool, arguments, &jobs)
        };

        let bound = bind("search_documents", serde_json::json!({"query": "buck"})).unwrap();
        assert_eq!(
            bound,
            serde_json::json!({"query": "buck", "graphId": "notes"})
        );
        let bound = bind("create_artifact_text", serde_json::json!({"text": "x"})).unwrap();
        assert_eq!(
            bound,
            serde_json::json!({"text": "x", "graph_id": "notes"}),
            "the schema's own spelling: this tool refuses graphId"
        );
        assert_eq!(catalog_graph_argument("create_artifact_text"), "graph_id");
        assert_eq!(catalog_graph_argument("write_document"), "graphId");
        assert_eq!(
            bind(
                "read_document",
                serde_json::json!({"graphId": "notes", "documentId": "d"})
            )
            .unwrap()["graphId"],
            "notes",
            "naming the bound graph is fine"
        );
        for foreign in [
            serde_json::json!({"graphId": "other"}),
            serde_json::json!({"graph_id": "other"}),
            serde_json::json!({"wires": [{"targetGraphId": "other"}]}),
        ] {
            assert_eq!(
                bind("create_wires", foreign.clone()),
                Err(CellGraphBoundaryError::GraphMismatch),
                "{foreign}"
            );
        }
        for wide in [
            "list_graphs",
            "create_graph",
            "manage_graph",
            "upload_artifact",
            "workflow_run_start",
        ] {
            assert!(
                matches!(
                    bind(wide, serde_json::json!({})),
                    Err(CellGraphBoundaryError::ProfileWideOperation(_))
                ),
                "{wide}"
            );
            assert!(!gardend.mcp_tool_bindable(wide), "{wide}");
        }
        assert!(matches!(
            bind(
                "delete",
                serde_json::json!({"type": "graph", "id": "notes"})
            ),
            Err(CellGraphBoundaryError::ProfileWideOperation(_))
        ));
        assert_eq!(
            bind(
                "delete",
                serde_json::json!({"type": "wires", "wireId": "w-1"})
            )
            .unwrap()["graphId"],
            "notes"
        );
        assert_eq!(
            bind("list_artifact_kinds", serde_json::json!({})).unwrap(),
            serde_json::json!({}),
            "a global tool is left as it is"
        );
        // emporium_vocab reads the graph's own types (typed objects D3), so it
        // is graph-bound: the graph is filled in, another graph is refused.
        assert_eq!(
            bind("emporium_vocab", serde_json::json!({})).unwrap()["graphId"],
            "notes"
        );
        assert_eq!(
            bind("emporium_vocab", serde_json::json!({"graphId": "other"})),
            Err(CellGraphBoundaryError::GraphMismatch)
        );
        assert_eq!(
            bind(
                "get_job_status",
                serde_json::json!({"jobId": "job-of-nobody"})
            ),
            Err(CellGraphBoundaryError::JobNotOwned)
        );
        assert!(matches!(
            bind("no_such_tool", serde_json::json!({})),
            Err(CellGraphBoundaryError::UnclassifiedMcpTool(_))
        ));
        for reader in [
            "read_document",
            "datasheet_facts",
            "search_blocks",
            "delete",
            "get_job_status",
        ] {
            assert!(gardend.mcp_tool_bindable(reader), "{reader}");
        }
        let _ = fs::remove_dir_all(jobs_dir);
    }

    #[test]
    fn recursive_selectors_fail_closed_without_desktop_regression() {
        let desktop = CellGraphBoundary::for_test(None);
        assert!(desktop
            .authorize_json_graph_references(&serde_json::json!({
                "graphId": 7,
                "payload": {"destinationGraphId": "graph-b"},
            }))
            .is_ok());

        let cell = CellGraphBoundary::for_test(Some("graph-a"));
        assert!(cell
            .authorize_json_graph_references(&serde_json::json!({
                "payload": [{"nested": {"scene_graph_id": "graph-a"}}],
            }))
            .is_ok());
        assert!(matches!(
            cell.authorize_json_graph_references(&serde_json::json!({"graphId": 7})),
            Err(CellGraphBoundaryError::InvalidRequest(_))
        ));
        assert_eq!(
            cell.authorize_json_graph_references(&serde_json::json!({
                "payload": [{"nested": {"sceneGraphId": "graph-b"}}],
            })),
            Err(CellGraphBoundaryError::GraphMismatch)
        );
        assert!(matches!(
            cell.authorize_json_graph_references(&serde_json::json!({
                "payload": {"newGraphId": "graph-a"},
            })),
            Err(CellGraphBoundaryError::ProfileWideOperation(_))
        ));
        assert!(matches!(
            cell.authorize_json_graph_references(&serde_json::json!({
                "destinationGraphId": "graph-a",
            })),
            Err(CellGraphBoundaryError::InvalidRequest(_))
        ));
    }

    #[test]
    fn operation_effects_cannot_delete_import_read_host_files_or_spawn_services() {
        let jobs_dir =
            std::env::temp_dir().join(format!("garden-cell-boundary-jobs-{}", Uuid::new_v4()));
        let jobs = LocalJobRegistry::new(jobs_dir.clone()).expect("job registry");
        let cell = CellGraphBoundary::for_test(Some("graph-a"));

        assert!(matches!(
            cell.scope_mcp_arguments(
                "delete",
                serde_json::json!({"graphId": "graph-a", "type": "graph"}),
                &jobs,
            ),
            Err(CellGraphBoundaryError::ProfileWideOperation(_))
        ));
        assert!(cell
            .scope_mcp_arguments(
                "delete",
                serde_json::json!({
                    "graphId": "graph-a",
                    "type": "documents",
                    "documentId": "doc-a",
                }),
                &jobs,
            )
            .is_ok());
        assert!(matches!(
            cell.scope_mcp_arguments(
                "crdt_operation",
                serde_json::json!({
                    "graphId": "graph-a",
                    "kind": "graph.importArchive",
                    "payload": {"newGraphId": "graph-b"},
                }),
                &jobs,
            ),
            Err(CellGraphBoundaryError::ProfileWideOperation(_))
        ));
        // source_pull/source_push/source_rebuild are deliberately NOT in this
        // denied loop: main's 0db7586 blanket-fenced them (mcpProfileDenied)
        // as a stopgap the day it discovered them unclassified, but its own
        // commit message named proper role mapping "a deliberate future
        // decision" — the engine line's 6e70030 ("fix(cell): authorize graph
        // source tools for editors") made exactly that decision, reclassifying
        // them mcpGraphScoped with sources.read/write/rebuild mapped to
        // CellRole::Editor in `minimum_role_for_effect`. Their Viewer-excluded,
        // Editor+-admitted property is asserted directly by
        // `source_tools_allow_signed_editors_and_owners_but_not_viewers` below.
        for denied in [
            "upload_artifact",
            "workflow_authoring_session",
            "workflow_run_start",
            "workflow_run_monitor",
            "graph_intuition",
        ] {
            assert!(matches!(
                cell.scope_mcp_arguments(
                    denied,
                    serde_json::json!({
                        "graphId": "graph-a",
                        "file_path": "/etc/passwd",
                    }),
                    &jobs,
                ),
                Err(CellGraphBoundaryError::ProfileWideOperation(_))
            ));
        }
        assert_eq!(
            cell.authorize_crdt_operation("document.write", "graph-b", &serde_json::json!({}),),
            Err(CellGraphBoundaryError::GraphMismatch)
        );
        assert!(matches!(
            cell.authorize_crdt_operation(
                "graph.importArchive",
                "graph-a",
                &serde_json::json!({"newGraphId": "graph-a"}),
            ),
            Err(CellGraphBoundaryError::ProfileWideOperation(_))
        ));

        let _ = fs::remove_dir_all(jobs_dir);
    }

    #[tokio::test]
    async fn job_tools_require_owned_generation_bound_submission_metadata() {
        let jobs_dir =
            std::env::temp_dir().join(format!("garden-cell-boundary-jobs-{}", Uuid::new_v4()));
        let cell = CellGraphBoundary::for_test(Some("graph-a"));
        let jobs = LocalJobRegistry::new_bound(jobs_dir.clone(), &cell).expect("job registry");
        let lease = VerifiedCellLease {
            principal: "user:reader".to_string(),
            role: CellRole::Editor,
            policy_revision: 7,
        };
        let owned = CURRENT_CELL_LEASE
            .scope(lease.clone(), async {
                jobs.insert_queued("test", Some("graph-a".to_string()), serde_json::json!({}))
            })
            .await
            .unwrap();
        assert!(CURRENT_CELL_LEASE
            .scope(lease, async {
                jobs.insert_queued("test", Some("graph-b".to_string()), serde_json::json!({}))
            })
            .await
            .is_err());

        assert!(cell
            .scope_mcp_arguments(
                "get_job_status",
                serde_json::json!({"jobId": owned.job_id}),
                &jobs,
            )
            .is_ok());
        let mut stale = owned.clone();
        stale.graph_generation = Some(0);
        let mut foreign = owned.clone();
        foreign.job_id = "job-from-another-generation".to_string();
        foreign.graph_generation = Some(owned.graph_generation.unwrap_or(1) + 1);
        assert_eq!(
            authorize_job_record(&cell, &stale),
            Err(CellGraphBoundaryError::JobNotOwned)
        );
        assert!(cell
            .scope_mcp_arguments(
                "get_restore_operation",
                serde_json::json!({"graphId": "graph-a", "operationId": owned.job_id}),
                &jobs,
            )
            .is_ok());
        assert_eq!(
            cell.scope_mcp_arguments(
                "get_restore_operation",
                serde_json::json!({
                    "graphId": "graph-a",
                    "operationId": foreign.job_id,
                    "jobId": owned.job_id,
                }),
                &jobs,
            ),
            Err(CellGraphBoundaryError::JobNotOwned)
        );
        assert!(matches!(
            cell.scope_mcp_arguments(
                "get_restore_operation",
                serde_json::json!({
                    "graphId": "graph-a",
                    "operationId": owned.job_id,
                    "operation_id": foreign.job_id,
                }),
                &jobs,
            ),
            Err(CellGraphBoundaryError::InvalidRequest(_))
        ));
        assert_eq!(
            cell.scope_mcp_arguments(
                "get_restore_operation",
                serde_json::json!({"graphId": "graph-b", "operationId": owned.job_id}),
                &jobs,
            ),
            Err(CellGraphBoundaryError::GraphMismatch)
        );
        assert_eq!(
            cell.scope_mcp_arguments(
                "cancel_restore_operation",
                serde_json::json!({"graphId": "graph-a", "operationId": foreign.job_id}),
                &jobs,
            ),
            Err(CellGraphBoundaryError::JobNotOwned)
        );
        assert!(matches!(
            cell.scope_mcp_arguments(
                "get_restore_operation",
                serde_json::json!({"graphId": "graph-a"}),
                &jobs,
            ),
            Err(CellGraphBoundaryError::InvalidRequest(_))
        ));

        let _ = fs::remove_dir_all(jobs_dir);
    }
}

#[cfg(test)]
mod one_rest_policy_tests {
    use super::*;

    /// The cell middleware and the local door decide a REST request's graph
    /// with the same `bind_rest`; this walks every classified route and fails
    /// if the two could disagree, or if the cell's answer moved from the
    /// owner-graph check it had before (`authorize_graph_id`).
    #[test]
    fn the_cell_and_the_door_bind_every_rest_route_the_same_way() {
        let cell = CellGraphBoundary::for_test(Some("g"));
        let local = CellGraphBoundary::for_test(None);
        let policy = &cell.policy;
        let routes: Vec<&String> = [
            &policy.rest_global,
            &policy.rest_path_graph,
            &policy.rest_body_graph,
            &policy.rest_operation_graph,
            &policy.rest_job_graph,
            &policy.rest_profile_denied,
        ]
        .into_iter()
        .flatten()
        .collect();
        assert!(routes.len() > 100, "{} routes", routes.len());
        let mut path_routes = 0;
        for route in routes {
            let (method, matched) = route.split_once(' ').unwrap();
            let method: Method = method.parse().unwrap();
            for graph in ["g", "other"] {
                let actual: String = matched
                    .split('/')
                    .map(|segment| match segment {
                        "{graph_id}" => graph,
                        s if s.starts_with('{') => "x",
                        s => s,
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                let (cell_policy, cell_verdict) =
                    cell.bind_rest("g", &method, matched, &actual).unwrap();
                let door = local.authorize_door_rest("g", &method, matched, &actual);
                match cell_policy {
                    RestPolicy::PathGraph | RestPolicy::JobGraph => {
                        path_routes += 1;
                        assert_eq!(cell_verdict.is_ok(), door.is_ok(), "{route} as {actual}");
                        let before = match path_parameter(matched, &actual, "{graph_id}") {
                            Some(named) => cell.authorize_graph_id(named).is_ok(),
                            None => cell_policy == RestPolicy::JobGraph,
                        };
                        assert_eq!(cell_verdict.is_ok(), before, "{route} as {actual}");
                        assert_eq!(
                            cell_verdict.is_ok(),
                            !matched.contains("{graph_id}") || graph == "g",
                            "{route} as {actual}"
                        );
                    }
                    RestPolicy::Global => assert!(door.is_ok(), "{route}"),
                    _ => assert!(door.is_err(), "{route}: refused under the door"),
                }
            }
        }
        assert!(path_routes > 100, "{path_routes}");
    }
}

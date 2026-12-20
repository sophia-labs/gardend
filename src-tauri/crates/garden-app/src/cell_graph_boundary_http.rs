//! The HTTP half of the single-graph cell boundary (`cell_graph_boundary`): the lease and route middleware every request
//! to a bound cell passes, the [`CellGraphJson`] body extractor, and the REST effect checks they make against the
//! loopback credentials. The decisions (the policy tables, lease verification, graph binding) stay the boundary's; this
//! module asks them for one request and answers it.
//!
//! Split out of `cell_graph_boundary` (S5 cut-prep): it names the loopback state and credentials, which are
//! garden-app's, while the boundary is the engine's (its jobs, queue and rooms consult it). The bodies are unchanged;
//! `authorize_rest_effect` keeps its method form through a trait local to this module, as the type is the engine's.

use crate::cell_graph_boundary::{
    cell_lease_refused_response, minimum_role_for_effect, required_graph_selector, required_string,
    run_with_cell_lease, scope_graph_arguments, CellGraphBoundary, CellGraphBoundaryError,
    EffectEntry, LeaseRefusal, LeaseRefusalReason, RestPolicy,
};
use crate::{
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
use std::sync::Arc;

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

/// A bound request marked as background still requires admission,
/// a verified lease and its normal scopes. Keep the in-flight guard
/// through EOF or cancellation, but do not restart the idle interval
/// at either end. Match the hosted GraphCell's exact header value.
/// Ambiguous or duplicate fields count as foreground activity.
fn background_request(headers: &axum::http::HeaderMap) -> bool {
    let mut values = headers.get_all("x-sophia-activity").iter();
    values
        .next()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("background"))
        && values.next().is_none()
}

/// The idle clock moves for a foreground request at both ends (see `CellLifecycle::admit_request_deferred`).
fn note_request_activity(state: &LoopbackState, request: &Request) {
    if background_request(request.headers()) {
        return;
    }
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
    // (`CellLifecycle::admit_request_deferred`): this layer moves it for verified foreground requests. A request whose lease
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

/// `CellGraphBoundary::authorize_rest_effect`, as it was: a method of the boundary, here through a trait local to this
/// module because the boundary's type is the engine's.
trait AuthorizeRestEffect {
    fn authorize_rest_effect(
        &self,
        method: &Method,
        matched_path: &str,
        headers: &axum::http::HeaderMap,
        state: &LoopbackState,
        body: Option<&serde_json::Value>,
    ) -> Result<(), Response>;
}

impl AuthorizeRestEffect for CellGraphBoundary {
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
}

fn require_effect_scopes(
    headers: &axum::http::HeaderMap,
    state: &LoopbackState,
    effect: &EffectEntry,
) -> Result<(), Response> {
    let required = effect.scopes.iter().map(String::as_str).collect::<Vec<_>>();
    require_loopback_scopes(headers, state, &required)
}

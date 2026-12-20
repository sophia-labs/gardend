//! The SPARQL Protocol endpoint is an authenticated read of one Garden.
//! The path binds the Garden. Protocol dataset parameters select RDF graphs
//! inside that store. They never change the path or select a remote store.

mod accept;
mod address;
mod input;

use crate::{
    loopback_door::DoorGraph,
    loopback_http::{authorized_loopback_caller, loopback_app_error, loopback_error},
    loopback_state::LoopbackState,
};
use axum::{
    body::to_bytes,
    extract::{Path, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use garden_engine::sparql_protocol::{self, ProtocolQuery, Read, Reply};
use std::sync::Arc;

pub(super) const ROUTE: &str = "/api/rdf/{graph_id}/sparql";

pub(super) const DATA_ROUTE: &str = "/api/rdf/{graph_id}/data";

#[derive(Clone, Copy)]
enum Route {
    Query,
    Graph,
}

pub(super) async fn loopback_protocol_query(
    State(state): State<Arc<LoopbackState>>,
    Path(graph): Path<String>,
    request: Request,
) -> Response {
    private_response(respond(&state, graph, request, Route::Query).await)
}

pub(super) async fn loopback_graph_store_read(
    State(state): State<Arc<LoopbackState>>,
    Path(graph): Path<String>,
    request: Request,
) -> Response {
    private_response(respond(&state, graph, request, Route::Graph).await)
}

fn private_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.append(header::VARY, HeaderValue::from_static("Accept"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn respond(state: &LoopbackState, graph: String, request: Request, route: Route) -> Response {
    // Authenticate and bind the address before polling a potentially large
    // form body. Neither Host nor the dataset parameters select a cell.
    let Some(uri) = address::endpoint(state, request.headers(), &graph) else {
        return loopback_error(StatusCode::FORBIDDEN, "private graph access required");
    };
    let scope = match route {
        Route::Query => "rdf.query",
        Route::Graph => "rdf.dump",
    };
    let caller = match authorized_loopback_caller(request.headers(), state, &[scope]) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if caller.is_public()
        || !caller.reaches_graph(&graph)
        || request
            .extensions()
            .get::<DoorGraph>()
            .is_some_and(|bound| bound.0 != graph)
    {
        return loopback_error(
            StatusCode::FORBIDDEN,
            "caller or address does not grant this graph",
        );
    }
    if let Err(message) = crate::ids::validate_local_id(&graph, "graph_id") {
        return loopback_error(StatusCode::BAD_REQUEST, &message);
    }

    let Ok(endpoint) = oxigraph::model::NamedNode::new(uri) else {
        return loopback_error(StatusCode::INTERNAL_SERVER_ERROR, "invalid service URL");
    };
    let (parts, body) = request.into_parts();
    let search = parts.uri.query().unwrap_or_default();
    let max = input::MAX_REQUEST_BYTES.saturating_sub(search.len());
    let Ok(body) = to_bytes(body, max).await else {
        return loopback_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "expected a SPARQL request up to 1 MiB",
        );
    };
    let method = if parts.method == Method::HEAD {
        Method::GET
    } else {
        parts.method
    };
    let choices = accept::negotiate(&parts.headers);
    let request = match route {
        Route::Graph => match input::graph(search, &body) {
            Ok(name) => Read::Graph {
                name,
                format: choices.graph,
            },
            Err((status, message)) => return loopback_error(status, message),
        },
        Route::Query if method == Method::GET && search.is_empty() && body.is_empty() => {
            Read::Description {
                endpoint,
                format: choices.graph,
            }
        }
        Route::Query => {
            let input = match input::parse(&method, &parts.headers, search, &body) {
                Ok(input) => input,
                Err((status, message)) => return loopback_error(status, message),
            };
            Read::Query(ProtocolQuery {
                // SPARQL Protocol §2.3. The service supplies a base before
                // the prologue. Any client BASE then takes precedence. Use
                // only the checked endpoint, never Host, search or request
                // text. Its serialized IRI is part of the exact cache key.
                text: format!("BASE {endpoint}\n{}", input.text),
                dataset: input.dataset,
                solutions: choices.solutions,
                graph: choices.graph,
            })
        }
    };
    match sparql_protocol::read(state.app.clone(), graph, request).await {
        Ok(Reply::Absent) => loopback_error(StatusCode::NOT_FOUND, "named graph does not exist"),
        Ok(Reply::Complete { media_type, body }) => ([(header::CONTENT_TYPE, media_type)], body).into_response(),
        Ok(Reply::NotAcceptable) => loopback_error(StatusCode::NOT_ACCEPTABLE,
            "no acceptable representation for this SPARQL result"),
        Ok(Reply::OverLimit) => loopback_error(StatusCode::UNPROCESSABLE_ENTITY,
            "query result exceeds the row or byte limit. Narrow the query or use Garden's paged SELECT API"),
        Err(error) => loopback_app_error(error),
    }
}

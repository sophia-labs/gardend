//! A SPARQL dataset parameter selects an RDF graph, never a Sophia
//! workspace. Resolve and authenticate the latter before reading the body.
use crate::{
    cell_graph_boundary::current_cell_lease, loopback_door::door_enabled,
    loopback_state::LoopbackState,
};
use axum::http::HeaderMap;

pub(super) fn endpoint(state: &LoopbackState, headers: &HeaderMap, graph: &str) -> Option<String> {
    if crate::public_request::current_public_request().is_some() {
        return None;
    }
    let cell = &state.cell_graph;
    if !cell.is_enabled() {
        if !door_enabled(state) {
            return None;
        }
        return Some(format!(
            "{}/api/rdf/{graph}/sparql",
            state.manifest.api_url.trim_end_matches('/')
        ));
    }
    let lease = current_cell_lease()?;
    // This header is always removed at ingress and re-issued only for a
    // private alias. In particular, a direct engine path lacks the marker.
    hosted_endpoint(
        headers.get("x-pn-rdf-origin")?.to_str().ok()?,
        &lease.principal,
        cell.owner_principal()?,
        cell.owner_graph_id()?,
        graph,
    )
}

fn private_principal(value: &str) -> bool {
    let Some((kind, subject)) = value.split_once(':') else {
        return false;
    };
    matches!(kind, "user" | "agent" | "service" | "organization")
        && !value.starts_with("service:legacy-public:")
        && !subject.is_empty()
        && subject.len() <= 192
        && subject
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.@:".contains(&c))
}

fn hosted_endpoint(
    origin: &str,
    reader: &str,
    owner: &str,
    bound: &str,
    graph: &str,
) -> Option<String> {
    if graph != bound || !private_principal(reader) || !private_principal(owner) {
        return None;
    }
    let url = url::Url::parse(origin).ok()?;
    if url.origin().ascii_serialization() != origin
        || !(url.scheme() == "https"
            || url.scheme() == "http" && url.host_str() == Some("127.0.0.1"))
    {
        return None;
    }
    Some(format!("{origin}/o/{owner}/g/{graph}/sparql"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_description_keeps_owner_even_when_reader_has_own_copy() {
        let endpoint =
            |origin, reader, owner, graph| hosted_endpoint(origin, reader, owner, "shared", graph);
        let origin = "https://api.example.org";
        let reader = "user:viewer";
        let owner = "user:librarian";
        assert_eq!(
            endpoint(origin, reader, owner, "shared").as_deref(),
            Some("https://api.example.org/o/user:librarian/g/shared/sparql")
        );
        assert!(endpoint("http://127.0.0.1:8787", reader, owner, "shared").is_some());
        assert!(endpoint(origin, reader, owner, "elsewhere").is_none());
        for invalid in [
            "",
            "http://example.org",
            "https://example.org/path",
            "https://a@b",
            "https://a?b",
            "file:///tmp",
        ] {
            assert!(endpoint(invalid, reader, owner, "shared").is_none());
        }
        for denied in [
            "",
            "share:1",
            "everyone:authenticated",
            "service:legacy-public:token",
            "user:",
            "user:x/y",
            "user:abc%2f",
        ] {
            assert!(endpoint(origin, denied, owner, "shared").is_none());
            assert!(endpoint(origin, reader, denied, "shared").is_none());
        }
    }
}

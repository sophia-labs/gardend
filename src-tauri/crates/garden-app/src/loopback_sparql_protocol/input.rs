//! Parse one SPARQL Protocol query request (W3C, §2.1). Dataset IRIs
//! select local names. They are never dereferenced or used as paths.

use axum::http::{header::CONTENT_TYPE, HeaderMap, Method, StatusCode};
use spargebra::{algebra::QueryDataset, term::NamedNode};
use std::collections::BTreeSet;

pub(super) const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_GRAPH_NAMES: usize = 1024;
type Problem = (StatusCode, &'static str);
const MALFORMED: Problem = (StatusCode::BAD_REQUEST, "invalid UTF-8 or percent encoding");
const QUERY: Problem = (
    StatusCode::BAD_REQUEST,
    "expected exactly one nonempty SPARQL query",
);
const MEDIA: Problem = (
    StatusCode::UNSUPPORTED_MEDIA_TYPE,
    "use application/sparql-query or application/x-www-form-urlencoded with UTF-8",
);

#[derive(Debug)]
pub(super) struct Input {
    pub text: String,
    pub dataset: Option<QueryDataset>,
}

fn content_type(headers: &HeaderMap) -> Result<&str, Problem> {
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let value = values.next().ok_or(MEDIA)?.to_str().map_err(|_| MEDIA)?;
    if values.next().is_some() {
        return Err(MEDIA);
    }
    let mut parts = value.split(';');
    let name = parts.next().ok_or(MEDIA)?.trim();
    if let Some(part) = parts.next() {
        let (key, value) = part.split_once('=').ok_or(MEDIA)?;
        let value = value.trim();
        if !key.trim().eq_ignore_ascii_case("charset")
            || !(value.eq_ignore_ascii_case("utf-8") || value.eq_ignore_ascii_case("\"utf-8\""))
            || parts.next().is_some()
        {
            return Err(MEDIA);
        }
    }
    Ok(name)
}

fn unescape(text: &str) -> Result<String, Problem> {
    // Reject incomplete escapes and invalid UTF-8 instead of introducing
    // replacement characters into a graph name or a quoted literal.
    let mut data = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        let decoded = match b {
            b'+' => b' ',
            b'%' => {
                let mut hex = || {
                    bytes
                        .next()
                        .and_then(|n| char::from(n).to_digit(16))
                        .ok_or(MALFORMED)
                };
                (hex()? * 16 + hex()?) as u8
            }
            _ => b,
        };
        data.push(decoded);
    }
    String::from_utf8(data).map_err(|_| MALFORMED)
}

pub(super) fn parse(
    method: &Method,
    headers: &HeaderMap,
    search: &str,
    body: &[u8],
) -> Result<Input, Problem> {
    if search.len().saturating_add(body.len()) > MAX_REQUEST_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "SPARQL request exceeds 1 MiB",
        ));
    }
    let body = std::str::from_utf8(body).map_err(|_| MALFORMED)?;
    let (form, mut text) = if *method == Method::GET {
        if !body.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "GET does not accept a request body",
            ));
        }
        ("", None)
    } else if *method == Method::POST {
        let media = content_type(headers)?;
        if media.eq_ignore_ascii_case("application/sparql-query") {
            ("", Some(body.to_owned()))
        } else if media.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
            // The W3C query_post_form case supplies its dataset in the
            // URI and its query in the form. Never accept query= in both.
            (body, None)
        } else {
            return Err(MEDIA);
        }
    } else {
        return Err((StatusCode::METHOD_NOT_ALLOWED, "use GET or POST"));
    };

    let (mut default, mut named) = (BTreeSet::new(), BTreeSet::new());
    for (params, query_here) in [(search, *method == Method::GET), (form, true)] {
        for pair in params.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair
                .split_once('=')
                .ok_or((StatusCode::BAD_REQUEST, "missing parameter value"))?;
            let k = unescape(k)?;
            let v = unescape(v)?;
            match k.as_str() {
                "query" if query_here => {
                    if text.replace(v).is_some() {
                        return Err(QUERY);
                    }
                }
                "default-graph-uri" | "named-graph-uri" => {
                    let name = NamedNode::new(v)
                        .map_err(|_| (StatusCode::BAD_REQUEST, "expected an absolute graph IRI"))?;
                    if k == "default-graph-uri" {
                        default.insert(name);
                    } else {
                        named.insert(name);
                    }
                    if default.len() + named.len() > MAX_GRAPH_NAMES {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "too many graph names in the protocol dataset",
                        ));
                    }
                }
                // SPARQLWrapper can send all three compatibility hints. Accept
                // alone selects the representation, including any exclusions.
                "format" | "output" | "results" => {}
                _ => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "unsupported SPARQL query parameter",
                    ))
                }
            }
        }
    }
    let text = text.filter(|s| !s.trim().is_empty()).ok_or(QUERY)?;
    // Some(empty) here is essential. With only a default graph parameter
    // there are no visible named graphs, even if the store has many.
    let dataset = (!default.is_empty() || !named.is_empty()).then(|| QueryDataset {
        default: default.into_iter().collect(),
        named: Some(named.into_iter().collect()),
    });
    Ok(Input { text, dataset })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(media: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(CONTENT_TYPE, media.parse().unwrap());
        h
    }

    #[test]
    fn all_three_transports_preserve_terms_and_graph_names() {
        let q = "ASK { <urn:x> <urn:información> \"A+B & C=é\" }";
        let ds =
            "named-graph-uri=urn%3Ag%23x&default-graph-uri=urn%3Ag&named-graph-uri=urn%3Ag%23x";
        let params = format!(
            "{ds}&query={}&format=json&output=json&results=json",
            url::form_urlencoded::byte_serialize(q.as_bytes()).collect::<String>()
        );
        let form = headers("application/x-www-form-urlencoded");
        let direct = headers("Application/SPARQL-Query; charset=\"UTF-8\"");
        for result in [
            parse(&Method::GET, &HeaderMap::new(), &params, b""),
            parse(&Method::POST, &form, "", params.as_bytes()),
            parse(&Method::POST, &direct, ds, q.as_bytes()),
        ] {
            let parsed = result.unwrap();
            assert_eq!(parsed.text, q);
            let ds = parsed.dataset.unwrap();
            assert_eq!(ds.default, [NamedNode::new("urn:g").unwrap()]);
            assert_eq!(ds.named.unwrap(), [NamedNode::new("urn:g#x").unwrap()]);
        }
        let query = b"ASK {}";
        assert!(parse(&Method::POST, &direct, "", query)
            .unwrap()
            .dataset
            .is_none());
        let ds = parse(&Method::POST, &direct, "default-graph-uri=urn:a", query)
            .unwrap()
            .dataset
            .unwrap();
        assert_eq!(ds.named, Some(vec![]));
        let ds = parse(&Method::POST, &direct, "named-graph-uri=urn:b", query)
            .unwrap()
            .dataset
            .unwrap();
        assert!(ds.default.is_empty());
    }

    #[test]
    fn form_query_can_have_dataset_parameters_on_the_uri() {
        let form = headers("application/x-www-form-urlencoded");
        let input = parse(
            &Method::POST,
            &form,
            "default-graph-uri=urn%3Aa",
            b"query=ASK+%7B%7D&named-graph-uri=urn%3Ab",
        )
        .unwrap();
        assert_eq!(input.text, "ASK {}");
        let dataset = input.dataset.unwrap();
        assert_eq!(dataset.default[0].as_str(), "urn:a");
        assert_eq!(dataset.named.unwrap()[0].as_str(), "urn:b");
        assert!(parse(&Method::POST, &form, "query=ASK+%7B%7D", b"").is_err());
    }

    #[test]
    fn ambiguous_or_lossy_requests_do_not_run() {
        let direct = headers("application/sparql-query");
        for params in [
            "query=%",
            "query=%A",
            "query=%C0%AF",
            "query=%fg",
            "query=+",
            "update=INSERT",
            "query=x&qu%65ry=y",
            "query=x&graphId=other",
            "query=x&named-graph-uri=relative",
            "query=x&default-graph-uri=",
        ] {
            assert!(
                parse(&Method::GET, &HeaderMap::new(), params, &[]).is_err(),
                "{params}"
            );
        }
        assert!(parse(&Method::GET, &HeaderMap::new(), "query=x", b"ASK {}").is_err());
        assert!(parse(&Method::POST, &direct, "query=x", b"ASK {}").is_err());
        assert!(parse(&Method::POST, &direct, "", &[0xC0]).is_err());
        assert!(parse(
            &Method::POST,
            &headers("application/x-www-form-urlencoded"),
            "query=x",
            b"query=y"
        )
        .is_err());
        for media in [
            "text/plain",
            "application/sparql-update",
            "application/sparql-query; charset=utf-16",
        ] {
            assert_eq!(
                parse(&Method::POST, &headers(media), "", b"ASK {}")
                    .unwrap_err()
                    .0,
                StatusCode::UNSUPPORTED_MEDIA_TYPE
            );
        }
    }
}
/// Graph Store indirect identification. A bare ?default is distinct from
/// the absence of a selector. Never let an empty or duplicate graph IRI
/// turn into a request for the default graph.
pub(super) fn graph(search: &str, body: &[u8]) -> Result<oxigraph::model::GraphName, Problem> {
    use oxigraph::model::GraphName;
    let error = (
        StatusCode::BAD_REQUEST,
        "select one graph with ?default or ?graph=IRI",
    );
    if search.len() > MAX_REQUEST_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "graph selector exceeds 1 MiB",
        ));
    }
    if !body.is_empty() || search.contains('&') {
        return Err(error);
    }
    let (name, value) = search.split_once('=').unwrap_or((search, ""));
    match unescape(name)?.as_str() {
        "default" if value.is_empty() => Ok(GraphName::DefaultGraph),
        "graph" => NamedNode::new(unescape(value)?)
            .map(GraphName::NamedNode)
            .map_err(|_| error),
        _ => Err(error),
    }
}

#[cfg(test)]
#[test]
fn graph_selector_is_exact_and_does_not_alias_the_default_graph() {
    use oxigraph::model::GraphName;
    assert!(graph("default", &[]).unwrap().is_default_graph());
    assert!(graph("default=", &[]).unwrap().is_default_graph());
    assert_eq!(
        graph("graph=urn%3Ax%2By%26z", &[]).unwrap(),
        GraphName::NamedNode(NamedNode::new("urn:x+y&z").unwrap())
    );
    for bad in [
        "",
        "graph=",
        "graph=a",
        "graph=%00",
        "default=1",
        "default&graph=urn:x",
        "graph=urn:x&graph=urn:x",
        "other=urn:x",
    ] {
        assert!(graph(bad, &[]).is_err(), "{bad}");
    }
    assert!(graph("default", b"new data").is_err());
}

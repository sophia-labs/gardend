//! HTTP Semantics §12.5.1. Each offered format gets the weight of its
//! most specific matching range. Thus a wildcard never cancels q=0 on
//! an exact type. Use server preference to break otherwise equal ties.

use axum::http::{header::ACCEPT, HeaderMap};
use garden_engine::sparql_protocol::{GRAPH_FORMATS, RESULT_FORMATS};
use oxigraph::{io::RdfFormat, sparql::results::QueryResultsFormat};

#[derive(Default, Debug)]
pub(super) struct Choices {
    pub solutions: Option<QueryResultsFormat>,
    pub graph: Option<RdfFormat>,
}

struct Range<'a> {
    kind: &'a str,
    subtype: &'a str,
    weight: u16,
    charset: bool,
}

fn weight(q: &str) -> Option<u16> {
    let (whole, decimal) = q.split_once('.').unwrap_or((q, ""));
    if decimal.len() > 3 || !decimal.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n = decimal
        .bytes()
        .fold(0u16, |n, c| n * 10 + u16::from(c - b'0'));
    match whole {
        "1" if n == 0 => Some(1000),
        "0" => Some(n * 10u16.pow(3 - decimal.len() as u32)),
        _ => None,
    }
}

/// A quoted parameter in an unrelated range can include a comma. Never
/// interpret the bytes inside it as an additional Accept range.
fn split(s: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    s.split(move |c| {
        if escaped {
            escaped = false;
            return false;
        }
        if quoted && c == '\\' {
            escaped = true;
            return false;
        }
        if c == '"' {
            quoted = !quoted;
        }
        !quoted && c == separator
    })
}

fn parse(raw: &str) -> Option<Range<'_>> {
    let mut parts = split(raw, ';');
    let (kind, subtype) = parts.next()?.trim().split_once('/')?;
    let mut q = None;
    let mut charset = false;
    for parameter in parts {
        let (name, value) = parameter.trim().split_once('=')?;
        let value = value.trim();
        if name.trim().eq_ignore_ascii_case("q") && q.is_none() {
            q = Some(weight(value)?);
        } else if name.trim().eq_ignore_ascii_case("charset")
            && !charset
            && (value.eq_ignore_ascii_case("utf-8") || value.eq_ignore_ascii_case("\"utf-8\""))
        {
            charset = true;
        } else {
            return None;
        }
    }
    Some(Range {
        kind,
        subtype,
        weight: q.unwrap_or(1000),
        charset,
    })
}

fn choose<F: Copy>(
    ranges: &[Range<'_>],
    formats: &[F],
    media_type: fn(F) -> &'static str,
) -> Option<F> {
    let mut best = None;
    let mut score = (0, 0);
    for &format in formats {
        let (kind, subtype) = media_type(format).split(';').next()?.split_once('/')?;
        let mut preference = (0u8, 0u16);
        for r in ranges {
            let specificity = if r.kind == "*" && r.subtype == "*" {
                1
            } else if !r.kind.eq_ignore_ascii_case(kind) {
                continue;
            } else if r.subtype == "*" {
                2
            } else if r.subtype.eq_ignore_ascii_case(subtype) {
                3
            } else {
                continue;
            };
            preference = preference.max((2 * specificity + u8::from(r.charset), r.weight));
        }
        let (specificity, quality) = preference;
        if quality > 0 && (quality, specificity) > score {
            score = (quality, specificity);
            best = Some(format);
        }
    }
    best
}

pub(super) fn negotiate(headers: &HeaderMap) -> Choices {
    use QueryResultsFormat as S;
    use RdfFormat as G;
    let ranges: Vec<_> = if headers.contains_key(ACCEPT) {
        headers
            .get_all(ACCEPT)
            .iter()
            .filter_map(|h| h.to_str().ok())
            .flat_map(|s| split(s, ','))
            .filter_map(parse)
            .collect()
    } else {
        vec![Range {
            kind: "*",
            subtype: "*",
            weight: 1000,
            charset: false,
        }]
    };
    Choices {
        solutions: choose(&ranges, &RESULT_FORMATS, S::media_type),
        graph: choose(&ranges, &GRAPH_FORMATS, G::media_type),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use QueryResultsFormat as S;
    use RdfFormat as G;

    fn offers(values: &[&str]) -> Choices {
        let mut headers = HeaderMap::new();
        for v in values {
            headers.append(ACCEPT, v.parse().unwrap());
        }
        negotiate(&headers)
    }

    #[test]
    fn priorities_and_exclusions_are_per_representation() {
        assert_eq!(offers(&[]).solutions, Some(S::Json));
        assert_eq!(offers(&[]).graph, Some(G::NTriples));
        for (input, expect) in [
            ("application/sparql-results+json;q=0, */*", Some(S::Xml)),
            (
                "application/*;q=0.2, text/csv;q=0.985, text/*;q=0.9",
                Some(S::Csv),
            ),
            ("application/*;q=0.1, */*;q=0.3", Some(S::Tsv)),
            ("TEXT/CSV;CHARSET=\"UTF-8\"", Some(S::Csv)),
            ("text/csv;q=0, */*;q=0", None),
            ("text/turtle", None),
            ("text/csv;q=2", None),
            ("text/csv;q=0.5555", None),
            ("text/tab-separated-values; charset=utf-16", None),
            ("application/x-other; x=\"x,text/csv,x\"", None),
        ] {
            assert_eq!(offers(&[input]).solutions, expect, "{input}");
        }
        let mixed = offers(&[
            "application/rdf+xml;q=0.7, text/*;q=0",
            "text/turtle;q=1.000",
        ]);
        assert_eq!(mixed.graph, Some(G::Turtle));
        assert_eq!(mixed.solutions, None);
    }

    #[test]
    fn exact_range_overrides_wildcards_at_every_permitted_quality() {
        for n in 0..=1000 {
            let q = format!("{}.{:03}", n / 1000, n % 1000);
            let accept = format!("*/*;q=1,application/*;q=0,text/*;q=0,text/csv;q={q}");
            assert_eq!(offers(&[&accept]).solutions, (n != 0).then_some(S::Csv));
        }
    }
}

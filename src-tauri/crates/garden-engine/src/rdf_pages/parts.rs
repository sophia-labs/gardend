//! Optional hash join for a wide classic reification scan. Point probes
//! win for the first few records and very selective patterns. For a larger
//! question, read rdf:subject and rdf:object once each from their contiguous
//! predicate ranges. There is no extra write, column family or durable index.
use super::{Scan, Traversal};
use oxigraph::{
    model::{vocab::rdf, GraphName, NamedNodeRef, NamedOrBlankNode, Quad, Term},
    store::{NamedGraphRange, NamedGraphSnapshot},
};
use std::collections::HashMap;

const START_AFTER: usize = 64;
const MAX_VALUES: usize = 16_384;
const MAX_GRAPHS: usize = 1_024;
const MAX_RECORDS: usize = 8_192;
const MAX_TEXT: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Parts(HashMap<GraphName, HashMap<NamedOrBlankNode, Fields>>);

pub(super) struct Fields {
    pub subjects: Vec<Term>,
    pub objects: Vec<Term>,
}

impl Fields {
    fn new() -> Self {
        Self {
            subjects: Vec::with_capacity(1),
            objects: Vec::with_capacity(1),
        }
    }
}

fn text(quad: &Quad) -> Option<usize> {
    let name = match &quad.graph_name {
        GraphName::DefaultGraph => return None,
        GraphName::NamedNode(x) => x.as_str(),
        GraphName::BlankNode(x) => x.as_str(),
    };
    let subject = match &quad.subject {
        NamedOrBlankNode::NamedNode(x) => x.as_str(),
        NamedOrBlankNode::BlankNode(x) => x.as_str(),
    };
    let value = match &quad.object {
        Term::NamedNode(x) => x.as_str().len(),
        Term::BlankNode(x) => x.as_str().len(),
        Term::Literal(x) => {
            x.value().len() + x.datatype().as_str().len() + x.language().map_or(0, str::len)
        }
        // Keep the probe path for arbitrarily nested values.
        Term::Triple(_) => return None,
    };
    Some(name.len() + subject.len() + value)
}

impl Parts {
    pub(super) fn eligible(plan: &Scan, limit: usize, resumed: bool) -> bool {
        matches!(*super::MODE, super::Mode::Local)
            && plan.join.is_some()
            && !resumed
            && plan.graphs.len() == 1
            && plan.object.iri().is_none()
            && plan.take.unwrap_or(usize::MAX).min(limit) >= 1024
    }

    pub(super) fn trigger(anchors: usize) -> bool {
        anchors == START_AFTER
    }

    pub(super) fn at(&self, anchor: &Quad) -> Option<&Fields> {
        self.0.get(&anchor.graph_name)?.get(&anchor.subject)
    }

    // For a fixed (graph, report, predicate), POSG and GPOS visit the
    // remaining objects in exactly the same binary order as GSPO. We
    // iterate no hash table to emit solutions. This matters on the next
    // page, which can freely switch back to point probes.
    pub(super) fn read(
        request: &Traversal<'_>,
        snapshot: &NamedGraphSnapshot,
        graph: Option<NamedNodeRef<'_>>,
    ) -> Result<Option<Self>, String> {
        let mut table = Self::default();
        let (mut seen, mut bytes, mut records) = (0usize, 0usize, 0usize);
        let limit = MAX_VALUES.min(request.limit.saturating_mul(4));
        for property in [rdf::SUBJECT, rdf::OBJECT] {
            let range = NamedGraphRange {
                graph,
                predicate: Some(property),
                ..Default::default()
            };
            let Some(rows) = snapshot.quads_after(range, None) else {
                return Ok(None);
            };
            for row in rows {
                request.check()?;
                let (item, _) = row.map_err(|e| format!("read reification terms: {e}"))?;
                let Some(size) = text(&item) else {
                    return Ok(None);
                };
                seen += 1;
                bytes += size;
                if seen > limit || bytes > MAX_TEXT {
                    // Never interpret absence from an incomplete index as
                    // a missing value. Discard everything and resume probing.
                    return Ok(None);
                }
                if property == rdf::SUBJECT {
                    table
                        .0
                        .entry(item.graph_name)
                        .or_default()
                        .entry(item.subject)
                        .or_insert_with(|| {
                            records += 1;
                            Fields::new()
                        })
                        .subjects
                        .push(item.object);
                    if table.0.len() > MAX_GRAPHS || records > MAX_RECORDS {
                        return Ok(None);
                    }
                } else if let Some(fields) = table
                    .0
                    .get_mut(&item.graph_name)
                    .and_then(|records| records.get_mut(&item.subject))
                {
                    fields.objects.push(item.object);
                }
            }
            if table.0.is_empty() {
                break;
            }
        }
        Ok(Some(table))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rdf_pages::{revision, Cache, Mode, Request},
        rdf_query_service::execute_sparql_query,
        rdf_store_service::open_graph_store,
    };
    use oxigraph::{
        model::{Literal, NamedNode, Triple},
        sparql::{CancellationToken, SparqlEvaluator},
        store::Store,
    };

    const QUERY: &str = "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
        SELECT ?g ?r ?s ?p ?o WHERE {
          GRAPH ?g { ?r rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o }
        }";

    fn pages(store: &Store, text: &str, expected: usize) {
        let mut reference = execute_sparql_query(store, text).unwrap().rows;
        assert_eq!(reference.len(), expected);
        reference.sort();
        let rev = revision(store, false).unwrap();
        let mut order = None;
        // A cold page with no bookmark, crossing the hash/probe boundary,
        // followed by a strict seek into a partial product.
        for limit in [213, 1024, 2049, 8192] {
            let cache = Cache::default();
            let mut answer = Vec::new();
            loop {
                let token = CancellationToken::new();
                let page = Request {
                    store,
                    graph_id: "reports",
                    revision: &rev,
                    query: text,
                    offset: answer.len(),
                    limit,
                    cancel: &token,
                }
                .evaluate(|| panic!("expected the report scan"), &cache, Mode::Seek)
                .unwrap();
                let more = page.truncated;
                answer.extend(page.rows);
                if !more {
                    break;
                }
                assert!(answer.len() < expected);
            }
            assert_eq!(order.get_or_insert_with(|| answer.clone()), &answer);
            answer.sort();
            assert_eq!(answer, reference);
        }
    }

    #[test]
    fn lookup_matches_probe_order_and_multiplicity_even_across_scopes_and_pages() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_graph_store(dir.path()).unwrap();
        let records: String = (0..112)
            .map(|i| {
                format!(
                    r#"
            GRAPH <urn:a> {{
              <urn:r{i}> rdf:subject <urn:s>, _:a ; rdf:predicate <urn:p>, <urn:q> ;
                rdf:object "x"@fr, "1", <urn:w> .
            }}
            GRAPH <urn:b> {{
              <urn:r{i}> rdf:subject <urn:b> ; rdf:predicate <urn:p> ; rdf:object "x"@en .
            }}"#
                )
            })
            .collect();
        let data = format!(
            "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> INSERT DATA {{
            {records}
            GRAPH <urn:c> {{ <urn:r0> rdf:subject <urn:noObject> ; rdf:predicate <urn:p> .
                <urn:r1> rdf:predicate <urn:q> ; rdf:object <urn:noSubject> . }}
        }}"
        );
        SparqlEvaluator::new()
            .parse_update(&data)
            .unwrap()
            .on_store(&store)
            .execute()
            .unwrap();
        pages(&store, QUERY, 112 * 13);
        pages(
            &store,
            &QUERY
                .replace("?g ?r", "?r")
                .replace("GRAPH ?g", "GRAPH <urn:a>"),
            112 * 12,
        );
        let token = CancellationToken::new();
        let request = Traversal {
            store: &store,
            offset: 0,
            limit: 2048,
            cancel: &token,
        };
        let snapshot = store.named_graph_snapshot().unwrap();
        let parts = Parts::read(&request, &snapshot, None).unwrap().unwrap();
        for item in snapshot
            .quads_after(
                NamedGraphRange {
                    predicate: Some(rdf::PREDICATE),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
        {
            let (quad, pos) = item.unwrap();
            let subjects: Vec<_> = snapshot
                .objects(&pos, rdf::SUBJECT)
                .collect::<Result<_, _>>()
                .unwrap();
            let objects: Vec<_> = snapshot
                .objects(&pos, rdf::OBJECT)
                .collect::<Result<_, _>>()
                .unwrap();
            match parts.at(&quad) {
                Some(f) => {
                    assert_eq!(subjects, f.subjects);
                    assert_eq!(objects, f.objects);
                }
                None => assert!(subjects.is_empty()),
            }
        }
        token.cancel();
        assert!(Parts::read(&request, &snapshot, None).is_err());
    }

    #[test]
    fn incomplete_parts_are_never_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_graph_store(dir.path()).unwrap();
        let graph = NamedNode::new("urn:a").unwrap();
        let s = NamedNode::new("urn:s").unwrap();
        let p = NamedNode::new("urn:p").unwrap();
        let quad =
            |prop: NamedNodeRef<'_>, value: Term| Quad::new(s.clone(), prop, value, graph.clone());
        store
            .insert(quad(rdf::SUBJECT, s.clone().into()).as_ref())
            .unwrap();
        let cancel = CancellationToken::new();
        let request = Traversal {
            store: &store,
            offset: 0,
            limit: 2048,
            cancel: &cancel,
        };
        for value in [
            Term::Triple(Box::new(Triple::new(s.clone(), p.clone(), graph.clone()))),
            Term::Literal(Literal::new_simple_literal("a".repeat(MAX_TEXT + 1))),
        ] {
            let item = quad(rdf::OBJECT, value);
            store.insert(item.as_ref()).unwrap();
            let snapshot = store.named_graph_snapshot().unwrap();
            assert!(Parts::read(&request, &snapshot, None).unwrap().is_none());
            store.remove(item.as_ref()).unwrap();
        }
    }
}

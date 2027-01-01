use super::*;
use crate::rdf_query_service::{execute_sparql_query, execute_sparql_query_capped_with_control};
use crate::rdf_store_service::{evict_graph_store, open_graph_store};
use oxigraph::sparql::SparqlEvaluator;
use std::sync::Arc;

const SCAN: &str = "SELECT ?g ?s ?p ?o WHERE {
    VALUES ?g { <urn:absent> <urn:a> <urn:b> <urn:absent> <urn:a> }
    GRAPH ?g { ?s ?p ?o }
}";
const A: &str = "SELECT ?p ?o ?s { GRAPH <urn:a> { ?s ?p ?o }}";

fn put(store: &Store, triples: &str) {
    SparqlEvaluator::new()
        .parse_update(&format!("INSERT DATA {{ {triples} }}"))
        .unwrap()
        .on_store(store)
        .execute()
        .unwrap();
}

fn fixture(n: usize) -> (tempfile::TempDir, Arc<Store>) {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    let records: String = (0..n)
        .map(|i| format!("<urn:x{i}> <urn:p> \"Línea {i}\"@es .\n"))
        .collect();
    put(
        &store,
        &format!(
            r#"
        <urn:default> <urn:p> <urn:invisible> .
        GRAPH <urn:a> {{
            {records}
            _:x <urn:link> <urn:iri> ; <urn:n> -7 ;
                 <urn:cost> "1.25"^^<http://www.w3.org/2001/XMLSchema#decimal> .
        }}
        GRAPH <urn:b> {{ <urn:other> <urn:label> "二" . }}
        GRAPH <urn:outside> {{ <urn:other> <urn:label> "out" . }}
    "#
        ),
    );
    (dir, store)
}

fn request<'a>(
    store: &'a Store,
    rev: &'a str,
    query: &'a str,
    offset: usize,
    limit: usize,
    cancel: &'a CancellationToken,
) -> Request<'a> {
    Request {
        store,
        revision: rev,
        graph_id: "garden",
        query,
        offset,
        limit,
        cancel,
    }
}

fn no_fallback() -> Answer {
    panic!("unexpected fallback")
}

#[test]
fn selective_count_starts_with_the_smaller_graph_but_preserves_the_join() {
    let (dir, store) = fixture(256);
    put(
        &store,
        r#"
        GRAPH <urn:checked> {
            <urn:x1> <urn:p> "Línea 1"@es .
            <urn:x2> <urn:p> "mismatch" .
            <urn:x3> <urn:p> "Línea 3"@es .
        }
        GRAPH <urn:labels> {
            <urn:x1> <urn:tag> "a", "b" .
            <urn:x2> <urn:tag> "b" .
            <urn:x3> <urn:tag> "a" .
        }
    "#,
    );
    let query = "SELECT ?tag (COUNT(*) AS ?n) WHERE {
        GRAPH <urn:a> { ?s <urn:p> ?v }
        GRAPH <urn:labels> { ?s <urn:tag> ?tag }
        GRAPH <urn:checked> { ?s <urn:p> ?v }
    } GROUP BY ?tag ORDER BY ?tag";
    let token = CancellationToken::new();
    fn parse(q: &str) -> spargebra::Query {
        crate::named_graph_algebra::parse(q).unwrap()
    }
    let mut planned = parse(query);
    // No COUNT replacement. Only the internal order of the join changes.
    assert!(!reduce_counts(&store, &mut planned, query.len(), &token).unwrap());
    let order = planned.to_string();
    assert!(order.find("urn:checked").unwrap() < order.find("urn:a").unwrap());
    for q in [
        query.to_string(),
        query.replace("urn:checked", "urn:empty"),
        query.replace("COUNT(*)", "COUNT(?v)"),
        query.replace("?s <urn:p> ?v", "?s <urn:p> ?unused"),
    ] {
        let reference = execute_sparql_query(&store, &q).unwrap();
        let result = execute_sparql_query_capped_with_control(
            &store,
            &q,
            100,
            0,
            CancellationToken::new(),
            &[],
        )
        .unwrap();
        assert_eq!(reference.rows, result.rows, "{q}");
    }
    for q in [
        query.replace("WHERE", "FROM NAMED <urn:a> WHERE"),
        query.replace("COUNT(*)", "COUNT(DISTINCT ?s)"),
        query.replace(
            "GRAPH <urn:checked> { ?s <urn:p> ?v }",
            "OPTIONAL { GRAPH <urn:checked> { ?s <urn:p> ?v } }",
        ),
        query.replace("GRAPH <urn:checked>", "GRAPH ?g"),
        query.replace("?s <urn:tag>", "?other <urn:tag>"),
        query
            .replace("urn:checked", "urn:a")
            .replace("urn:labels", "urn:a")
            .replace("urn:tag", "urn:p"),
    ] {
        let mut parsed = parse(&q);
        let before = parsed.to_string();
        assert!(!reduce_counts(&store, &mut parsed, q.len(), &token).unwrap());
        assert_eq!(parsed.to_string(), before);
    }
    token.cancel();
    let mut interrupted = parse(query);
    // The parser generates fresh internal variables for each aggregate.
    let before = interrupted.to_string();
    assert!(reduce_counts(&store, &mut interrupted, query.len(), &token)
        .unwrap_err()
        .contains("cancelled"));
    assert_eq!(interrupted.to_string(), before);
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn only_independent_named_graph_patterns_can_seek() {
    for query in [
        A,
        SCAN,
        "SELECT * { GRAPH <urn:a> { ?s ?p ?o } } LIMIT 1",
        "SELECT * FROM NAMED <urn:g> WHERE { GRAPH ?g { ?s ?p ?o }}",
        "SELECT ?s WHERE { GRAPH <urn:a> { ?s ?p ?o } }",
        "SELECT * { GRAPH <urn:a> { ?s a ?o } }",
        "SELECT * { GRAPH ?g { ?s ?p ?o } }",
        "PREFIX g: <urn:> SELECT * WHERE { GRAPH g:x { ?a ?b ?c }}",
        "SELECT * { GRAPH ?g { ?a ?b ?c } VALUES ?g { <urn:g> }}",
    ] {
        assert!(matches!(plan::plan(query), Some(Plan::Scan(_))), "{query}");
    }
    for query in [
        "SELECT ?s ?missing WHERE { GRAPH <urn:a> { ?s ?p ?o } }",
        "SELECT * { GRAPH ?g { ?s ?p ?g } VALUES ?g { <urn:a> } }",
        "SELECT * { GRAPH ?g { ?s ?p ?o } VALUES ?g { UNDEF } }",
        "SELECT * { GRAPH ?g { ?s ?p ?o } VALUES ?x { <urn:a> } }",
        "SELECT * { GRAPH <urn:a> { ?s ?p ?s } }",
        "SELECT * { GRAPH <urn:a> { ?s <urn:p> \"literal\" } }",
        "SELECT * { GRAPH <urn:a> { ?s ?p ?o ; <urn:p> ?label } }",
    ] {
        assert!(
            matches!(plan::plan(query), Some(Plan::CompleteOnly)),
            "{query}"
        );
    }
    for query in [
        "ASK { GRAPH ?g { ?s ?p ?o } }",
        "SELECT ?s { GRAPH ?g { ?s ?p ?o } FILTER(rand() < .5) }",
        "SELECT (UUID() AS ?x) { GRAPH ?g { ?s ?p ?o }}",
        "SELECT DISTINCT ?g { GRAPH ?g {} }",
        "SELECT * { GRAPH <urn:a> { ?s ?p ?o } } ORDER BY ?p",
        "SELECT * { SERVICE <urn:a> { GRAPH <urn:b> { ?s ?p ?o } }}",
        "SELECT * { ?s ?p ?o } # GRAPH <urn:a> { ?s ?p ?o }",
        "SELECT * FROM <urn:a> FROM NAMED <urn:g> { GRAPH ?g { ?s ?p ?o } } LIMIT 1",
        "SELECT * { GRAPH ?g { ?s ?p ?o } } ORDER BY ?s LIMIT 2 OFFSET 1",
        "SELECT * { GRAPH ?g { ?s ?p ?o FILTER (RAND() < 0.5) } } LIMIT 3",
        "not SPARQL",
    ] {
        assert!(plan::plan(query).is_none(), "{query}");
    }
}

#[test]
fn page_boundaries_bags_and_evicted_positions_match_the_evaluator() {
    let (dir, store) = fixture(13);
    let rev = revision(&store, false).unwrap();
    for q in [
        SCAN,
        A,
        "SELECT * { GRAPH ?g { ?s ?p ?o } }",
        "SELECT * { GRAPH <urn:absent> { ?s ?p ?o }}",
    ] {
        let mut reference = execute_sparql_query(&store, q).unwrap();
        reference.rows.sort();
        let mut ordered = None;
        for size in [1, 2, 5, 15, 16, 17, 32, 33, 34, 50] {
            let cache = Cache::default();
            let mut rows = Vec::new();
            loop {
                let token = CancellationToken::new();
                let r = request(&store, &rev, q, rows.len(), size, &token);
                let page = r.evaluate(no_fallback, &cache, Mode::Seek).unwrap();
                assert_eq!(page.variables, reference.variables);
                assert_eq!(page.truncated, token.is_cancelled());
                assert!(page.rows.len() <= size);
                if page.truncated {
                    assert_eq!(page.rows.len(), size);
                }
                // Eviction needs no surviving iterator, offset table or disk.
                let cold_token = CancellationToken::new();
                let cold = request(&store, &rev, q, rows.len(), size, &cold_token)
                    .evaluate(no_fallback, &Cache::default(), Mode::Seek)
                    .unwrap();
                assert_eq!(page.rows, cold.rows);
                rows.extend(page.rows);
                if !page.truncated {
                    break;
                }
                assert!(rows.len() <= reference.rows.len());
            }
            assert_eq!(&rows, ordered.get_or_insert_with(|| rows.clone()));
            rows.sort();
            assert_eq!(rows, reference.rows, "page size {size}");
        }
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn files_can_be_lost_and_are_bound_to_request_and_store_incarnation() {
    let (dir, store) = fixture(257);
    let rev = revision(&store, false).unwrap();
    assert_ne!(Some(rev.clone()), revision(&store, true));
    let cache = Cache::default();
    let token = CancellationToken::new();
    let r = request(&store, &rev, A, 0, 128, &token);
    let first = r.evaluate(no_fallback, &cache, Mode::Local).unwrap();
    let key = r.key();
    let next = Key {
        offset: 128,
        ..key.clone()
    };
    assert!(cache.resume(&next).is_some());
    assert!(cache.read(&next).is_none());
    for other in [
        Key {
            graph_id: "other".into(),
            ..key.clone()
        },
        Key {
            limit: 127,
            ..key.clone()
        },
        Key {
            query: SCAN.into(),
            ..key.clone()
        },
        Key {
            revision: revision(&store, true).unwrap(),
            ..key.clone()
        },
    ] {
        assert!(cache.read(&other).is_none());
    }
    assert_eq!(cache.read(&key).unwrap().rows, first.rows);
    let cancelled = request(&store, &rev, A, 0, 128, &token);
    assert!(cancelled
        .evaluate(no_fallback, &cache, Mode::Local)
        .is_err());
    cache.damage(&key);
    assert!(cache.read(&key).is_none());
    let token = CancellationToken::new();
    let recovered = request(&store, &rev, A, 0, 128, &token)
        .evaluate(no_fallback, &cache, Mode::Local)
        .unwrap();
    assert_eq!(first.rows, recovered.rows);
    assert_eq!(cache.read(&key).unwrap().rows, first.rows);
    // An unmarked physical write still advances the revision.
    put(&store, "GRAPH <urn:a> { <urn:edit> <urn:p> 1 }");
    let newer = revision(&store, false).unwrap();
    assert_ne!(newer, rev);
    assert!(cache
        .read(&Key {
            revision: newer.clone(),
            ..key
        })
        .is_none());
    assert!(cache
        .resume(&Key {
            revision: newer.clone(),
            ..next
        })
        .is_none());
    let weak = Arc::downgrade(&store);
    evict_graph_store(dir.path()).unwrap();
    drop(store);
    assert!(weak.upgrade().is_none(), "cache held a live store");
    let reopened = open_graph_store(dir.path()).unwrap();
    assert_ne!(revision(&reopened, false), Some(newer));
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn only_complete_bgp_answers_may_reuse_general_evaluator_rows() {
    let (dir, store) = fixture(150);
    let q = "SELECT ?s { GRAPH <urn:a> { ?s <urn:p> ?o ; <urn:p> ?also } }";
    assert!(matches!(plan::plan(q), Some(Plan::CompleteOnly)));
    let rev = revision(&store, false).unwrap();
    let cache = Cache::default();
    for limit in [128, 200] {
        let token = CancellationToken::new();
        let r = request(&store, &rev, q, 0, limit, &token);
        let fallback =
            || execute_sparql_query_capped_with_control(&store, q, limit, 0, token.clone(), &[]);
        let first = r.evaluate(fallback, &cache, Mode::Local).unwrap();
        assert_eq!(cache.read(&r.key()).is_some(), !first.truncated);
        if !first.truncated {
            let second = r.evaluate(no_fallback, &cache, Mode::Local).unwrap();
            assert_eq!(first.rows, second.rows);
            assert_eq!(first.variables, second.variables);
        }
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn every_iri_binding_pattern_matches_stock_oxigraph() {
    let (dir, store) = fixture(2);
    put(
        &store,
        r#"
        <urn:x> <urn:p> <urn:z> .
        GRAPH <urn:a> {
            <urn:x> <urn:p> <urn:z>, <urn:y> ; <urn:q> <urn:z> .
            <urn:y> <urn:p> <urn:z> .
            <urn:r> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>
                <<( <urn:x> <urn:p> <urn:z> )>> .
        }
        GRAPH <urn:b> {
            <urn:x> <urn:p> <urn:z>, <urn:y> ; <urn:q> <urn:z> .
            <urn:y> <urn:p> <urn:z> .
            <urn:r> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>
                <<( <urn:never> <urn:p> <urn:z> )>> .
        }
    "#,
    );
    let rev = revision(&store, false).unwrap();
    let cache = Cache::default();
    let before = store.storage_sequence();
    for g in ["?g", "<urn:a>"] {
        for s in ["?s", "<urn:x>"] {
            for p in ["?p", "<urn:p>"] {
                for o in ["?o", "<urn:z>"] {
                    let q = format!("SELECT * WHERE {{ GRAPH {g} {{ {s} {p} {o} }} }}");
                    let mut expected = execute_sparql_query(&store, &q).unwrap();
                    if expected.variables.is_empty() {
                        continue;
                    }
                    let mut rows = Vec::new();
                    loop {
                        let token = CancellationToken::new();
                        let page = request(&store, &rev, &q, rows.len(), 1, &token)
                            .evaluate(no_fallback, &cache, Mode::Seek)
                            .unwrap();
                        assert_eq!(expected.variables, page.variables, "{q}");
                        rows.extend(page.rows);
                        assert!(rows.len() <= expected.rows.len(), "{q}");
                        if !page.truncated {
                            break;
                        }
                    }
                    rows.sort();
                    expected.rows.sort();
                    assert_eq!(rows, expected.rows, "{q}");
                }
            }
        }
    }
    assert_eq!(
        store.storage_sequence(),
        before,
        "a read changed the database"
    );
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn no_foreign_positions_or_cross_snapshot_reads() {
    use oxigraph::{model::NamedNodeRef, store::NamedGraphRange};
    let (dir, store) = fixture(2);
    let a = NamedGraphRange {
        graph: Some(NamedNodeRef::new("urn:a").unwrap()),
        ..Default::default()
    };
    let b = NamedGraphRange {
        graph: Some(NamedNodeRef::new("urn:b").unwrap()),
        ..Default::default()
    };
    let snapshot = store.named_graph_snapshot().unwrap();
    let (_, after) = snapshot
        .quads_after(a, None)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert!(snapshot.quads_after(b, Some(&after)).is_none());
    put(&store, "GRAPH <urn:a> { <urn:add> <urn:p> <urn:added> }");
    assert_eq!(snapshot.quads_after(a, Some(&after)).unwrap().count(), 4);
    assert_eq!(
        store
            .named_graph_snapshot()
            .unwrap()
            .quads_after(a, None)
            .unwrap()
            .count(),
        6
    );
    assert!(Store::new().unwrap().named_graph_snapshot().is_none());
    evict_graph_store(dir.path()).unwrap();
}

const RDF: &str = "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> ";

#[test]
fn described_is_not_asserted_even_when_the_triple_occurs_elsewhere() {
    let (dir, store) = fixture(1);
    let input = r#"INSERT DATA {
        GRAPH <urn:a> {
            <urn:one> a rdf:Statement ; rdf:subject <urn:author> ;
                rdf:predicate <urn:says> ; rdf:object "word"@de .
            <urn:other> a rdf:Statement ; rdf:subject <urn:author> ;
                rdf:predicate <urn:says> ; rdf:object "word"@de .
            <urn:ambiguous> a rdf:Statement ; rdf:subject <urn:x>, <urn:y> ;
                rdf:predicate <urn:says>, <urn:p> ; rdf:object "yes", "no", "perhaps" .
            <urn:bad> a rdf:Statement ; rdf:subject "invalid" ;
                rdf:predicate "literal" ; rdf:object <urn:e> .
            <urn:x> <urn:says> "yes", "perhaps" .
            <urn:y> <urn:p> "no" .
            <urn:split> rdf:subject <urn:author> .
            <urn:untyped> rdf:subject _:x ; rdf:predicate <urn:p> ; rdf:object 5 .
            _:x <urn:p> 5 .
        }
        GRAPH <urn:b> {
            <urn:author> <urn:says> "word"@de .
            <urn:split> rdf:predicate <urn:says> ; rdf:object "word"@de .
        }
    }"#;
    SparqlEvaluator::new()
        .parse_update(&format!("{RDF}{input}"))
        .unwrap()
        .on_store(&store)
        .execute()
        .unwrap();
    let rev = revision(&store, false).unwrap();
    let patterns = "?r rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o .";
    for (subject, count) in [
        (patterns.to_owned(), 16),
        (format!("?r a rdf:Statement . {patterns}"), 15),
        (format!("{patterns} ?s ?p ?o"), 4),
        (format!("{patterns} ?r a rdf:Statement . ?s ?p ?o"), 3),
        (
            format!("{patterns} ?s ?p ?o").replace("?p", "<urn:says>"),
            2,
        ),
    ] {
        for (from, factor) in [("", 1), ("VALUES ?g { <urn:a> <urn:b> <urn:a> } ", 2)] {
            let q = format!("{RDF}SELECT * {{ {from} GRAPH ?g {{ {subject} }} }}");
            let mut expected = execute_sparql_query(&store, &q).unwrap();
            assert_eq!(expected.rows.len(), count * factor, "{q}");
            expected.rows.sort();
            for size in [1, 2, 5, 8, count] {
                let cache = Cache::default();
                let mut rows = Vec::new();
                loop {
                    let token = CancellationToken::new();
                    let req = request(&store, &rev, &q, rows.len(), size, &token);
                    let page = req.evaluate(no_fallback, &cache, Mode::Seek).unwrap();
                    let without = request(
                        &store,
                        &rev,
                        &q,
                        rows.len(),
                        size,
                        &CancellationToken::new(),
                    )
                    .evaluate(no_fallback, &Cache::default(), Mode::Seek)
                    .unwrap();
                    assert_eq!(page.rows, without.rows, "{q}");
                    assert_eq!(page.variables, expected.variables);
                    rows.extend(page.rows);
                    assert!(rows.len() <= count * factor);
                    if !page.truncated {
                        break;
                    }
                }
                rows.sort();
                assert_eq!(rows, expected.rows, "{q}");
            }
        }
    }
    for extra in [
        "?s ?x ?o",
        "?s ?p ?s",
        "?x ?p ?o",
        "?r a <urn:WrongType>",
        "?s ?p ?o . ?x ?p ?o",
    ] {
        let q = format!("{RDF}SELECT * {{ GRAPH ?g {{ {patterns} {extra} }} }}");
        assert!(matches!(plan::plan(&q), Some(Plan::CompleteOnly)), "{q}");
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn bulk_ingest_invalidates_pages_without_a_write_tap() {
    use oxigraph::model::{NamedNode, Quad};
    let (dir, store) = fixture(1);
    let before = revision(&store, false).unwrap();
    let (_, ingests) = store.storage_sequence().unwrap();
    let n = |s: &str| NamedNode::new(s).unwrap();
    let mut loader = store.bulk_loader();
    loader
        .load_quads([Quad::new(n("urn:new"), n("urn:p"), n("urn:y"), n("urn:a"))])
        .unwrap();
    loader.commit().unwrap();
    assert_ne!(revision(&store, false), Some(before));
    assert!(store.storage_sequence().unwrap().1 > ingests);
    assert_eq!(execute_sparql_query(&store, A).unwrap().rows.len(), 5);
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn embedded_triple_terms_keep_their_graph_and_resume_order() {
    let (dir, store) = fixture(2);
    let updates = r#"
        INSERT DATA {
            GRAPH <urn:here> {
                <urn:r1> rdf:reifies <<( <urn:x> <urn:date> "1857" )>> .
                <urn:r2> rdf:reifies <<( <urn:x> <urn:date> "1857" )>> .
                <urn:r3> rdf:reifies <<( <urn:x> <urn:date> "1856" )>> .
                <urn:r4> rdf:reifies <<( <urn:x> <urn:p> "cuatro"@es )>> .
                <urn:r5> rdf:reifies <<( _:b <urn:q> 5 )>> .
                <urn:r6> rdf:reifies <<( <urn:x> <urn:q> <<( <urn:m> <urn:n> "ß" )>> )>> .
                <urn:r7> rdf:reifies <urn:other> .
                <urn:r8> <urn:quotes> <<( <urn:x> <urn:date> "1856" )>> .
                <urn:x> <urn:date> "1857" .
                _:b <urn:q> 5 .
            }
            GRAPH <urn:there> {
                <urn:x> <urn:date> "1856" .
                <urn:r7> rdf:reifies <<( <urn:x> <urn:date> "1857" )>> .
            }
        }
    "#;
    SparqlEvaluator::new()
        .parse_update(&format!("{RDF}{updates}"))
        .unwrap()
        .on_store(&store)
        .execute()
        .unwrap();
    let rev = revision(&store, false).unwrap();
    for (patterns, count) in [
        ("?r rdf:reifies <<( ?s ?p ?o )>>", 7),
        ("?r rdf:reifies <<( ?s <urn:date> ?o )>>", 4),
        ("?r ?kind <<( ?s ?p ?o )>>", 8),
        ("?r rdf:reifies <<( ?s ?p ?o )>> . ?s ?p ?o", 3),
        (
            "?s <urn:date> ?o . ?r rdf:reifies <<( ?s <urn:date> ?o )>>",
            2,
        ),
    ] {
        for copies in [
            "",
            "VALUES ?g { <urn:there> <urn:here> <urn:there> <urn:here> }",
        ] {
            let q = format!("{RDF}SELECT * {{ {copies} GRAPH ?g {{ {patterns} }} }}");
            let mut expected = execute_sparql_query(&store, &q).unwrap();
            assert_eq!(
                expected.rows.len(),
                if copies.is_empty() { count } else { 2 * count },
                "{q}"
            );
            expected.rows.sort();
            for size in 1..=4 {
                let mut rows = Vec::new();
                let cache = Cache::default();
                loop {
                    let token = CancellationToken::new();
                    let get = request(&store, &rev, &q, rows.len(), size, &token);
                    let page = get.evaluate(no_fallback, &cache, Mode::Seek).unwrap();
                    let cold_token = CancellationToken::new();
                    let cold = request(&store, &rev, &q, rows.len(), size, &cold_token)
                        .evaluate(no_fallback, &Cache::default(), Mode::Seek)
                        .unwrap();
                    assert_eq!(page.variables, expected.variables);
                    assert_eq!(page.rows, cold.rows);
                    assert_eq!(page.truncated, cold.truncated);
                    rows.extend(page.rows);
                    if !page.truncated {
                        break;
                    }
                    assert!(rows.len() < expected.rows.len());
                }
                rows.sort();
                assert_eq!(rows, expected.rows, "{q}");
            }
        }
    }
    for patterns in [
        "?r rdf:reifies <<( ?r ?p ?o )>>",
        "?r rdf:reifies <<( ?s ?p ?o )>> . ?s ?p ?other",
        "?r rdf:reifies <<( ?s ?p ?o )>> . ?s ?other ?o",
        "?r rdf:reifies <<( ?s ?p ?o )>> . ?other ?p ?o",
        "?r rdf:reifies <<( ?s ?g ?o )>>",
    ] {
        let q = format!("{RDF}SELECT * {{ GRAPH ?g {{ {patterns} }} }}");
        assert!(matches!(plan::plan(&q), Some(Plan::CompleteOnly)), "{q}");
    }
    evict_graph_store(dir.path()).unwrap();
}

mod w3c;

/// Selected guard laws also run without downloading the external test set.
#[test]
fn scoped_groups_use_the_effective_dataset_and_bind_the_name_last() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    put(
        &store,
        r#"
       GRAPH <urn:a> {
         <urn:u> <urn:main> 1, 2 .
         <urn:u> <urn:optional> <urn:b> .
         <urn:v> <urn:main> 3 .
         <urn:w> <urn:main> 4 .
         <urn:w> <urn:optional> <urn:a> .
       }
       GRAPH <urn:b> {
         <urn:x> <urn:main> 5 .
       }
    "#,
    );
    let read = |query: &str, hidden: &[String]| {
        execute_sparql_query_capped_with_control(
            &store,
            query,
            100,
            0,
            CancellationToken::new(),
            hidden,
        )
        .unwrap()
    };
    let table = "SELECT ?g ?x WHERE { GRAPH ?g { VALUES (?g ?x) {
        (UNDEF 1) (<urn:b> 2) (<urn:b> 2) (<urn:absent> 3)
    } } }";
    let all = read(table, &[]);
    assert_eq!(all.rows.len(), 4);
    assert_eq!(all.rows.iter().filter(|r| r["g"] == "<urn:b>").count(), 3);
    let hidden = &["urn:b".to_string()];
    let visible = read(table, hidden);
    assert_eq!(visible.rows.len(), 1);
    assert_eq!(visible.rows[0]["g"], "<urn:a>");
    for q in [
        "ASK { GRAPH <urn:absent> { VALUES ?x { 1 } } }",
        "ASK FROM NAMED <urn:a> { GRAPH <urn:b> { VALUES ?x { 1 } } }",
        "ASK { GRAPH ?g { FILTER(BOUND(?g)) } }",
        "ASK { GRAPH <urn:b> { GRAPH <urn:a> { ?s ?p ?o } } }",
        "ASK { GRAPH <urn:b> { BIND(1 AS ?x) } }",
    ] {
        assert_eq!(read(q, hidden).boolean, Some(false), "{q}");
    }
    let nested = "SELECT ?outer ?inner { GRAPH ?outer {
        GRAPH ?inner { ?s <urn:main> ?o }
    } }";
    let both = read(nested, &[]);
    assert_eq!(both.rows.len(), 10);
    assert!(both
        .rows
        .iter()
        .all(|r| r.contains_key("outer") && r.contains_key("inner")));
    assert_eq!(read(nested, hidden).rows.len(), 4);
    let optional = "SELECT * WHERE {
        VALUES $__garden_active_0 { 99 }
        GRAPH ?g { ?s <urn:main> ?o OPTIONAL { ?s <urn:optional> ?g } }
    }";
    let checked = read(optional, &[]);
    // u's OPTIONAL bound a conflicting graph. That *successful* match
    // cannot revert to the unextended left row after the outer join.
    assert_eq!(checked.rows.len(), 3);
    assert_eq!(checked.variables.len(), 4);
    assert!(checked
        .rows
        .iter()
        .all(|r| r.contains_key("__garden_active_0") && !r.contains_key("__garden_active_1")));
    let mut subjects = checked
        .rows
        .iter()
        .map(|r| r["s"].as_str())
        .collect::<Vec<_>>();
    subjects.sort_unstable();
    assert_eq!(subjects, ["<urn:v>", "<urn:w>", "<urn:x>"]);
    assert_eq!(read(optional, hidden).rows.len(), 2);
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn grouping_is_valid_for_graph_and_boolean_results() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    put(
        &store,
        r#"
        GRAPH <urn:a> { <urn:work> <urn:source> <urn:book>, <urn:archive> . }
        GRAPH <urn:b> { <urn:work> <urn:source> <urn:paper> . }
        "#,
    );
    let evidence = "WHERE { GRAPH ?g { ?work <urn:source> ?source } } GROUP BY ?g";
    let read = |query: &str| execute_sparql_query(&store, query).unwrap();
    for (n, expected) in [(1, true), (2, true), (3, false)] {
        let query = format!("ASK {evidence} HAVING(COUNT(DISTINCT ?source) >= {n})");
        assert_eq!(read(&query).boolean, Some(expected));
    }
    let constructed = read(&format!(
        "CONSTRUCT {{ ?g <urn:rank> ?rank }} {evidence}
        HAVING(COUNT(?source) > 1)
        VALUES (?g ?rank) {{ (<urn:a> <urn:first>) (<urn:b> <urn:second>) }}"
    ));
    assert_eq!(
        constructed.graph.unwrap().trim(),
        "<urn:a> <urn:rank> <urn:first> ."
    );
    for query in [
        format!("SELECT * {evidence}"),
        format!("SELECT ?source {evidence}"),
        "ASK { ?s ?p ?o FILTER(COUNT(?p) > 0) }".to_owned(),
        format!("SELECT ?g WHERE {{ {{ SELECT * {evidence} }} }}"),
    ] {
        assert!(
            crate::named_graph_algebra::parse(&query).is_err(),
            "{query}"
        );
    }
    for query in [
        format!("DESCRIBE * {evidence} HAVING(COUNT(?source) > 1)"),
        format!("DESCRIBE ?g {evidence} ORDER BY COUNT(?source)"),
        format!("ASK {{ {{ SELECT ?g {evidence} }} }} GROUP BY ?g HAVING(COUNT(*) > 0)"),
        "CONSTRUCT WHERE { ?s ?p ?o } GROUP BY ?s ?p ?o".to_owned(),
    ] {
        assert!(crate::named_graph_algebra::parse(&query).is_ok(), "{query}");
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn data_targets_preserve_prefixes_and_use_resolved_authority() {
    use crate::rdf_query_service::execute_prepared_update;
    use crate::rdf_update_targets::{default_data_into_user_rdf_graph, prepare};
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    let insert = "PREFIX ed: <urn:ed:> INSERT DATA {
        GRAPH ed:letters { ed:r ed:reports <<( ed:a ed:b ed:c )>> }
        GRAPH ed:print { ed:a ed:b ed:c }
    }";
    let deletion = "BASE <https://books.example/> PREFIX : <urn:ed:> DELETE DATA {
        GRAPH # exact only
        :print { :a :b :c }
    }";
    let bare = r#"# prelude
        PREFIX : <urn:ed:> INSERT DATA { :n :label "GRAPH <urn:q> {test}" }"#;
    let multi = "PREFIX : <urn:ed:> INSERT DATA { :s :p 1 }; INSERT DATA { :s :p 2 }";
    let mixed = "PREFIX : <urn:ed:> INSERT DATA { :s :p 1 . GRAPH :b { :s :p 2 } }";
    for text in [insert, deletion, multi, mixed] {
        assert_eq!(default_data_into_user_rdf_graph("book", text), text);
    }
    for text in [insert, bare] {
        let parsed = prepare("book", text).unwrap();
        let shown = default_data_into_user_rdf_graph("book", text);
        assert_eq!(
            parsed,
            spargebra::SparqlParser::new().parse_update(&shown).unwrap()
        );
        execute_prepared_update(&store, parsed).unwrap();
    }
    let ask = |graph: &str, pattern: &str| {
        execute_sparql_query(
            &store,
            &format!("PREFIX : <urn:ed:> ASK {{ GRAPH <{graph}> {{ {pattern} }} }}"),
        )
        .unwrap()
        .boolean
        .unwrap()
    };
    assert!(ask("urn:ed:letters", ":r :reports <<( :a :b :c )>>"));
    assert!(!ask("urn:ed:letters", ":a :b :c"));
    assert!(ask("urn:ed:print", ":a :b :c"));
    assert!(ask(
        "urn:mnemosyne:local:graph:book:user:rdf",
        ":n :label ?t"
    ));
    execute_prepared_update(&store, prepare("book", deletion).unwrap()).unwrap();
    assert!(!ask("urn:ed:print", ":a :b :c"));
    assert!(ask("urn:ed:letters", ":r :reports <<( :a :b :c )>>"));
    for form in [
        "INSERT DATA { GRAPH ed:notes { <urn:s> <urn:p> 1 } }",
        "DELETE DATA { GRAPH ed:notes { <urn:s> <urn:p> 1 } }",
        "CREATE GRAPH ed:notes",
        "CLEAR GRAPH ed:notes",
        "DROP GRAPH ed:notes",
    ] {
        let text = format!("PREFIX ed: <urn:mnemosyne:local:graph:book:projection:> {form}");
        let message = prepare("book", &text).unwrap_err().message();
        assert!(message.contains("reserved"), "{message}");
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn facet_counts_cache_only_complete_answers_for_the_same_snapshot() {
    let (dir, store) = fixture(173);
    let rev = revision(&store, false).unwrap();
    let cache = Cache::default();
    let facet = "SELECT ?item (COUNT(DISTINCT ?s) AS ?n) WHERE {
        { SELECT ?item ?s WHERE { VALUES ?g { <urn:a> <urn:b> }
          GRAPH ?g { ?s ?item ?o .
            FILTER(!isLiteral(?o) && ?item != <urn:other>)
            FILTER(isIRI(?s))
          } } LIMIT 25000 }
        } GROUP BY ?item ORDER BY DESC(?n) ?item LIMIT 60";
    let groups = "SELECT ?g (COUNT(*) AS ?n) { GRAPH ?g { ?s ?p ?o } }
        GROUP BY ?g ORDER BY DESC(?n) ?g";
    let types = "SELECT ?item (COUNT(DISTINCT ?s) AS ?n) WHERE {
        { SELECT ?item ?s WHERE { VALUES ?g { <urn:a> <urn:b> }
          GRAPH ?g { ?s a ?item . FILTER(isIRI(?item)) FILTER(isIRI(?s)) } } LIMIT 25000 }
        } GROUP BY ?item ORDER BY DESC(?n) ?item LIMIT 60";
    for q in [
        groups,
        facet,
        types,
        "SELECT (COUNT(*) AS ?n) { GRAPH ?g { ?s ?p ?o } }",
    ] {
        assert!(matches!(plan::plan(q), Some(Plan::Counts)), "{q}");
        let token = CancellationToken::new();
        let r = request(&store, &rev, q, 0, 100, &token);
        let first = r
            .evaluate(
                || execute_sparql_query_capped_with_control(&store, q, 100, 0, token.clone(), &[]),
                &cache,
                Mode::Local,
            )
            .unwrap();
        assert!(!first.truncated);
        let hit = r.evaluate(no_fallback, &cache, Mode::Local).unwrap();
        assert_eq!(hit.rows, first.rows);
        assert_eq!(hit.variables, first.variables);
    }
    for q in [
        "SELECT (SAMPLE(?s) AS ?n) { GRAPH ?g { ?s ?p ?o } }",
        "SELECT (COUNT(UUID()) AS ?n) { GRAPH ?g { ?s ?p ?o } }",
        "SELECT (COUNT(*) AS ?n) { SERVICE <urn:endpoint> { GRAPH ?g { ?s ?p ?o } } }",
        "SELECT (COUNT(*) AS ?n) { GRAPH ?g { ?s ?p ?o FILTER(RAND() > 0) } }",
        "SELECT (COUNT(*) AS ?n) { GRAPH ?g { ?s ?p ?o } FILTER(EXISTS { ?s ?p ?o }) }",
        "SELECT (COUNT(*) AS ?n) { GRAPH ?g { ?s ?p ?o } } ORDER BY RAND()",
        "SELECT (COUNT(*) AS ?n) (NOW() AS ?time) { GRAPH ?g { ?s ?p ?o } }",
        "SELECT (COUNT(*) AS ?n) { ?s ?p ?o } # GRAPH ?g",
    ] {
        assert!(plan::plan(q).is_none(), "{q}");
    }
    let token = CancellationToken::new();
    let r = request(&store, &rev, groups, 0, 1, &token);
    let short = r
        .evaluate(
            || execute_sparql_query_capped_with_control(&store, groups, 1, 0, token.clone(), &[]),
            &cache,
            Mode::Local,
        )
        .unwrap();
    assert!(short.truncated);
    assert!(cache.read(&r.key()).is_none());
    put(&store, "GRAPH <urn:c> { <urn:s> <urn:p> <urn:o> }");
    let current = revision(&store, false).unwrap();
    let r = request(&store, &current, groups, 0, 100, &token);
    assert!(cache.read(&r.key()).is_none());
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn multi_page_files_keep_exact_offsets_and_verify_frames_independently() {
    let (dir, store) = fixture(12 * 128);
    let rev = revision(&store, false).unwrap();
    let cache = Cache::default();
    let mut pages = Vec::new();
    // Store pages out of order. A later request may resume with a
    // different limit or come back to a previous page.
    for n in [5, 0, 3, 2, 1, 4, 6, 7, 8, 11, 9, 10] {
        let token = CancellationToken::new();
        let r = request(&store, &rev, A, 128 * n, 128, &token);
        let result = r.evaluate(no_fallback, &cache, Mode::Local).unwrap();
        assert_eq!(result.rows.len(), 128);
        pages.push((r.key(), result.rows));
    }
    assert_eq!(cache.descriptors(), 2);
    for (key, rows) in &pages {
        let page = cache.read(key).unwrap();
        assert_eq!(&page.rows, rows);
        let changed = Key {
            offset: key.offset + 1,
            ..key.clone()
        };
        assert!(cache.read(&changed).is_none());
    }
    cache.damage(&pages[1].0);
    for (i, (k, rows)) in pages.iter().enumerate() {
        assert_eq!(
            cache.read(k).as_ref().map(|p| &p.rows),
            (i != 1).then_some(rows)
        );
    }
    let token = CancellationToken::new();
    let r = request(&store, &rev, A, 0, 128, &token);
    assert_eq!(
        r.evaluate(no_fallback, &cache, Mode::Local).unwrap().rows,
        pages[1].1
    );
    assert_eq!(cache.read(&pages[1].0).unwrap().rows, pages[1].1);
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn dropping_unprojected_terms_keeps_every_coincident_binding() {
    let (dir, store) = fixture(0);
    for graph in ["urn:a", "urn:b"] {
        SparqlEvaluator::new()
            .parse_update(&format!(
                r#"{RDF} INSERT DATA {{
            GRAPH <{graph}> {{
                <urn:record> rdf:subject <urn:s>, <urn:t> ;
                    rdf:predicate <urn:rel> ; rdf:object "x", "y" ;
                    rdf:reifies <<( <urn:s> <urn:rel> "x" )>>, <<( <urn:t> <urn:rel> "y" )>> .
                <urn:s> <urn:rel> "x" .
                <urn:t> <urn:rel> "y" .
            }} }}"#
            ))
            .unwrap()
            .on_store(&store)
            .execute()
            .unwrap();
    }
    let rev = revision(&store, false).unwrap();
    for (vars, pattern, count) in [
        ("?s", "?s <urn:rel> ?o", 6),
        (
            "?p",
            "?r rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o",
            12,
        ),
        (
            "?o ?s",
            "?r rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o . ?s ?p ?o",
            6,
        ),
        ("?s ?p", "?r rdf:reifies <<( ?s ?p ?o )>>", 6),
        (
            "?g",
            "?r rdf:reifies <<( ?s <urn:rel> ?o )>> . ?s <urn:rel> ?o",
            6,
        ),
    ] {
        let q = format!("{RDF} SELECT {vars} {{ VALUES ?g {{ <urn:a> <urn:b> <urn:a> }} GRAPH ?g {{ {pattern} }} }}");
        let mut expected = execute_sparql_query(&store, &q).unwrap();
        assert_eq!(expected.rows.len(), count);
        expected.rows.sort();
        for limit in [1, 2, 5] {
            let mut rows = Vec::new();
            let cache = Cache::default();
            loop {
                let token = CancellationToken::new();
                let r = request(&store, &rev, &q, rows.len(), limit, &token);
                let page = r.evaluate(no_fallback, &cache, Mode::Seek).unwrap();
                assert_eq!(page.variables, expected.variables);
                rows.extend(page.rows);
                if !page.truncated {
                    break;
                }
                assert!(rows.len() < count);
            }
            rows.sort();
            assert_eq!(rows, expected.rows, "{q}");
        }
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn expression_grammar_respects_group_scope_iri_tokens_and_triple_subjects() {
    for query in [
        "SELECT (COUNT(*) + COUNT(*) AS ?c) WHERE {}",
        "SELECT (SUM(?x) AS ?c) { { SELECT (COUNT(*) AS ?x) WHERE {} } }",
        "SELECT * { FILTER (?x < ?a && ?b > ?y) }",
        "SELECT * { FILTER (?x<=?a && ?b>?y) }",
        "SELECT * { BIND(<<(?s <urn:p> <<(<urn:t> <urn:q> 4)>>)>> AS ?t) }",
    ] {
        spargebra::SparqlParser::new()
            .parse_query(query)
            .unwrap_or_else(|e| panic!("{query}: {e}"));
    }
    for query in [
        "SELECT (COUNT(COUNT(*)) AS ?c) WHERE {}",
        "SELECT (SUM(COALESCE(COUNT(*), 0)) AS ?c) WHERE {}",
        "SELECT * { FILTER (?x<?a&&?b>?y) }",
        "SELECT * { BIND(<<(7 <urn:p> ?o)>> AS ?t) }",
        "SELECT * { BIND(<<(<<(?s <urn:p> ?o)>> <urn:q> 4)>> AS ?t) }",
    ] {
        assert!(
            spargebra::SparqlParser::new().parse_query(query).is_err(),
            "{query}"
        );
    }
}

#[test]
fn subquery_solution_modifiers_apply_per_visible_graph() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    put(
        &store,
        r#"
        GRAPH <urn:a> {
          <urn:s1> <urn:p> <urn:x> .
          <urn:s2> <urn:p> <urn:x> .
          <urn:s3> <urn:p> <urn:y> .
          <urn:source> <urn:name> <urn:b> .
        }
        GRAPH <urn:b> {
          <urn:s2> <urn:p> <urn:x> .
          <urn:s3> <urn:p> <urn:x> .
          <urn:source> <urn:name> <urn:b> .
        }
        GRAPH <urn:c> { <urn:other> <urn:q> 1 }
    "#,
    );
    SparqlEvaluator::new()
        .parse_update("CREATE GRAPH <urn:empty>")
        .unwrap()
        .on_store(&store)
        .execute()
        .unwrap();
    let query = |text: &str, hidden: &[String]| {
        execute_sparql_query_capped_with_control(
            &store,
            text,
            100,
            0,
            CancellationToken::new(),
            hidden,
        )
        .unwrap_or_else(|e| panic!("{text}: {e}"))
    };
    let sliced = "SELECT * WHERE { GRAPH ?g { SELECT ?s {
        ?s <urn:p> ?o
    } ORDER BY ?s OFFSET 1 LIMIT 1 } } ORDER BY ?g";
    let result = query(sliced, &[]);
    assert_eq!(result.variables, ["g", "s"]);
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.rows[0]["g"], "<urn:a>");
    assert_eq!(result.rows[0]["s"], "<urn:s2>");
    assert_eq!(result.rows[1]["g"], "<urn:b>");
    assert_eq!(result.rows[1]["s"], "<urn:s3>");
    let hidden = &["urn:b".to_owned()];
    assert_eq!(query(sliced, hidden).rows, result.rows[..1]);
    // The projection used to drop the name on the other side of
    // ORDER BY STR(?s). A later join with VALUES could assign a's
    // first row to both sources. A source's own order is decisive.
    let selected = sliced.replace(
        "WHERE { GRAPH",
        "WHERE { VALUES ?g { <urn:a> <urn:b> } GRAPH",
    );
    for order in [
        "STR(?s)",
        "LCASE(STR(?s))",
        "IF(BOUND(?s), ?s, ?o)",
        "ASC(STRLEN(STR(?s)) + 1) STR(?s)",
        "COALESCE(?missing, ?s)",
    ] {
        for text in [sliced, selected.as_str()] {
            let ordered = text.replace("ORDER BY ?s", &format!("ORDER BY {order}"));
            assert_eq!(query(&ordered, &[]).rows, result.rows, "{ordered}");
            assert_eq!(query(&ordered, hidden).rows, result.rows[..1], "{ordered}");
        }
    }
    let scalar = selected
        .replace("SELECT ?s {", "SELECT ?s (STR(?s) AS ?label) {")
        .replace(
            "?s <urn:p> ?o",
            "?s <urn:p> ?o FILTER(isIRI(?s) && STR(?o) IN (\"urn:x\", \"urn:y\"))",
        )
        .replace("ORDER BY ?s", "ORDER BY STR(?s)");
    let rows = query(&scalar, &[]).rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["label"], "\"urn:s2\"");
    assert_eq!(rows[1]["label"], "\"urn:s3\"");
    assert_eq!(
        query(
            &sliced.replace("* WHERE", "* FROM NAMED <urn:b> WHERE"),
            &[]
        )
        .rows,
        result.rows[1..]
    );
    let joined = sliced.replace(
        "WHERE { GRAPH",
        "WHERE { VALUES ?s { <urn:s2> <urn:s2> } GRAPH",
    );
    let rows = query(&joined, &[]).rows;
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|r| r["g"] == "<urn:a>" && r["s"] == "<urn:s2>"));
    let collision = sliced.replace(
        "WHERE { GRAPH",
        "WHERE { VALUES $__garden_active_0 { 3 } GRAPH",
    );
    let projected = query(&collision, &[]).rows;
    assert_eq!(projected.len(), 2);
    assert!(projected
        .iter()
        .all(|r| r.len() == 3 && r.contains_key("__garden_active_0")));

    let count = "SELECT ?g ?n WHERE { GRAPH ?g {
        SELECT (COUNT(*) AS ?n) WHERE { ?s <urn:p> ?o FILTER (?o != <urn:y>) }
    } } ORDER BY ?g";
    let rows = query(count, &[]).rows;
    assert_eq!(rows.len(), 4, "{rows:?}");
    for (row, (g, n)) in rows
        .iter()
        .zip([("a", 2), ("b", 2), ("c", 0), ("empty", 0)])
    {
        assert_eq!(row.get("g"), Some(&format!("<urn:{g}>")), "{rows:?}");
        assert_eq!(row["n"], oxigraph::model::Literal::from(n).to_string());
    }
    let mixed = query(
        "SELECT ?g ?n ?terms ?all WHERE { GRAPH ?g {
        SELECT (COUNT(?s) AS ?n) (COUNT(DISTINCT ?o) AS ?terms) (COUNT(DISTINCT *) AS ?all)
        WHERE { ?s <urn:p> ?o }
    } } ORDER BY ?g",
        &[],
    )
    .rows;
    assert_eq!(mixed.len(), 4, "{mixed:?}");
    for (row, (g, n, terms)) in
        mixed
            .iter()
            .zip([("a", 3, 2), ("b", 2, 1), ("c", 0, 0), ("empty", 0, 0)])
    {
        assert_eq!(row.get("g"), Some(&format!("<urn:{g}>")), "{mixed:?}");
        assert_eq!(row["n"], oxigraph::model::Literal::from(n).to_string());
        assert_eq!(row["n"], row["all"]);
        assert_eq!(
            row["terms"],
            oxigraph::model::Literal::from(terms).to_string()
        );
    }
    let grouped = query(
        "SELECT ?g ?o ?n WHERE { GRAPH ?g {
        SELECT ?o (COUNT(*) AS ?n) WHERE { ?s <urn:p> ?o }
        GROUP BY ?o ORDER BY ?o LIMIT 1
    } } ORDER BY ?g",
        &[],
    )
    .rows;
    assert_eq!(grouped.len(), 2, "{grouped:?}");
    for (row, g) in grouped.iter().zip(["a", "b"]) {
        assert_eq!(row.get("g"), Some(&format!("<urn:{g}>")), "{grouped:?}");
        assert_eq!(row["o"], "<urn:x>");
        assert_eq!(row["n"], oxigraph::model::Literal::from(2).to_string());
    }
    let masked = query(count, hidden);
    assert_eq!(masked.rows.len(), 3);
    assert!(!masked.rows.iter().any(|r| r["g"] == "<urn:b>"));
    let missing =
        "ASK { GRAPH <urn:not-here> { SELECT (COUNT(*) AS ?n) WHERE { ?s <urn:p> ?o } } }";
    assert_eq!(query(missing, &[]).boolean, Some(false));
    assert_eq!(
        query(&missing.replace("not-here", "empty"), &[]).boolean,
        Some(true)
    );

    for (text,n) in [
        ("SELECT * { GRAPH ?g { SELECT DISTINCT ?o { ?s <urn:p> ?o } } }",3),
        ("SELECT ?x { GRAPH ?g { SELECT ?x { VALUES ?x { 1 2 3 } } ORDER BY ?x LIMIT 1 OFFSET 1 } }",4),
        ("SELECT ?g { GRAPH ?g { SELECT ?g { ?s <urn:name> ?g } } }",1),
        ("SELECT * { GRAPH ?g { ?a <urn:p> ?v MINUS { ?b <urn:p> ?w } } }",5),
        ("SELECT * { GRAPH ?g { ?a <urn:p> ?v MINUS { ?a <urn:p> ?w } } }",0),
        ("SELECT * { GRAPH ?g { ?a <urn:p> ?v MINUS { ?b <urn:p> ?v } } }",0),
    ] {
        assert_eq!(query(text,&[]).rows.len(),n,"{text}");
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn grouped_select_exposes_earlier_aliases_in_order_only() {
    let source = " WHERE { VALUES ?v { 1 2 2 } }";
    let store = Store::new().unwrap();
    let result = execute_sparql_query_capped_with_control(
        &store,
        &format!("SELECT (COUNT(DISTINCT ?v) AS ?k) (?k + 1 AS ?n) (?n * ?k AS ?m){source}"),
        5,
        0,
        CancellationToken::new(),
        &[],
    )
    .unwrap();
    assert_eq!(result.rows.len(), 1);
    for (column, answer) in [("k", 2), ("n", 3), ("m", 6)] {
        assert_eq!(
            result.rows[0][column],
            format!("\"{answer}\"^^<http://www.w3.org/2001/XMLSchema#integer>")
        );
    }
    for bad in [
        "(?k + 1 AS ?n) (COUNT(?v) AS ?k)",
        "(COUNT(?v) AS ?k) (?k + 1 AS ?k)",
        "(COUNT(?v) AS ?k) (?v + 1 AS ?m)",
    ] {
        assert!(
            crate::named_graph_algebra::parse(&format!("SELECT {bad}{source}")).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn zero_step_path_needs_a_visible_graph_but_no_incident_edge() {
    let store = Store::new().unwrap();
    put(
        &store,
        r#"GRAPH <urn:a> {
            <urn:x> <urn:p> <urn:y> .
            <urn:x> <urn:p> <urn:x> .
            <urn:y> <urn:p> <urn:x> .
        } GRAPH <urn:b> { <urn:z> <urn:p> 1 }"#,
    );
    store
        .insert_named_graph(oxigraph::model::NamedNodeRef::new("urn:empty").unwrap())
        .unwrap();
    let run = |pat: &str, hidden: &[String]| {
        execute_sparql_query_capped_with_control(
            &store,
            &format!("SELECT * WHERE {{ {pat} }}"),
            100,
            0,
            CancellationToken::new(),
            hidden,
        )
        .unwrap_or_else(|error| panic!("{pat}: {error}"))
        .rows
    };
    for suffix in ["*", "?"] {
        let p = format!("<urn:p>{suffix}");
        for pattern in [format!("<urn:x> {p} ?t"), format!("?t {p} <urn:x>")] {
            let path = |name: &str| format!("GRAPH {name} {{ {pattern} }}");
            let rows = run(&pattern, &[]);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["t"], "<urn:x>");
            assert!(run(&path("<urn:absent>"), &[]).is_empty());
            assert_eq!(run(&path("<urn:empty>"), &[]), rows);
            let all = run(&path("?g"), &[]);
            assert_eq!(all.len(), 4);
            assert_eq!(
                all.iter()
                    .filter(|r| r["t"] == "<urn:y>" && r["g"] == "<urn:a>")
                    .count(),
                1
            );
            assert_eq!(all.iter().filter(|r| r["t"] == "<urn:x>").count(), 3);
            assert_eq!(run(&path("?g"), &["urn:a".into()]).len(), 2);
            assert!(run(&path("<urn:a>"), &["urn:a".into()]).is_empty());
            assert_eq!(
                run(
                    &format!("VALUES ?t {{ <urn:x> <urn:x> }} {}", path("?g")),
                    &[]
                )
                .len(),
                6
            );
        }
        assert!(run(&format!("?s {p} ?o"), &[]).is_empty());
        assert_eq!(
            run(&format!("GRAPH ?g {{ <urn:x> {p} <urn:x> }}"), &[]).len(),
            3
        );
        assert!(run(&format!("GRAPH ?g {{ <urn:x> {p} ?g }}"), &[]).is_empty());
    }
}

#[test]
fn visitor_visibility_uses_exact_names_in_both_dataset_lists() {
    let store = Store::new().unwrap();
    let mut hidden: Vec<String> = (0..257).rev().map(|i| format!("urn:g-{i}")).collect();
    hidden.push("urn:g-10".to_owned());
    put(
        &store,
        r#"
      GRAPH <urn:g-10> { <urn:hidden> <urn:p> 1 }
      GRAPH <urn:g-1000> { <urn:visible> <urn:p> 2 }
      GRAPH <urn:g-256> { <urn:hidden> <urn:p> 3 }
    "#,
    );
    for q in [
        "SELECT ?s { GRAPH ?g { ?s <urn:p> ?o } }",
        "SELECT ?s FROM NAMED <urn:g-10> FROM NAMED <urn:g-1000> FROM NAMED <urn:g-256> { GRAPH ?g { ?s <urn:p> ?o } }",
        "SELECT ?s FROM <urn:g-256> FROM <urn:g-1000> FROM <urn:g-10> { ?s <urn:p> ?o }",
    ] {
        let rows = execute_sparql_query_capped_with_control(
            &store, q, 10, 0, CancellationToken::new(), &hidden,
        ).unwrap().rows;
        assert_eq!(rows.len(), 1, "{q}");
        assert_eq!(rows[0]["s"], "<urn:visible>");
    }
}

#[test]
fn dataset_membership_is_a_set_while_values_are_a_bag() {
    let store = Store::new().unwrap();
    put(&store, "GRAPH <urn:g> { <urn:s> <urn:p> <urn:o> }");
    let dataset = "FROM <urn:g> FROM NAMED <urn:g> FROM <urn:g> FROM NAMED <urn:g>";
    for (pattern, n) in [
        ("GRAPH ?g {}", 1),
        ("?s ?p ?o", 1),
        ("GRAPH ?g { ?s ?p ?o }", 1),
        ("?s ?p ?o . GRAPH ?g { ?s ?p ?o }", 1),
        ("VALUES ?g { <urn:g> <urn:g> } GRAPH ?g { ?s ?p ?o }", 2),
    ] {
        let query = format!("SELECT * {dataset} WHERE {{ {pattern} }}");
        let rows = execute_sparql_query_capped_with_control(
            &store,
            &query,
            10,
            0,
            CancellationToken::new(),
            &[],
        )
        .unwrap()
        .rows;
        assert_eq!(rows.len(), n, "{query}");
    }
}

#[test]
fn a_visitor_replays_only_an_unmasked_order_and_never_opens_the_private_cache() {
    let (dir, store) = fixture(257);
    let rev = revision(&store, false).unwrap();
    let cache = Cache::default();
    let private = CancellationToken::new();
    let full = request(&store, &rev, SCAN, 0, 1000, &private)
        .evaluate(no_fallback, &cache, Mode::Local)
        .unwrap();
    let denied = || -> &'static Cache { panic!("a visitor consulted the private cache") };
    for (offset, size) in [(0, 128), (128, 100), (228, 1000)] {
        let token = CancellationToken::new();
        let answer = request(&store, &rev, SCAN, offset, size, &token)
            .scoped(Some(&[]), no_fallback, Mode::Local, denied)
            .unwrap();
        assert_eq!(
            answer.rows,
            full.rows[offset..(offset + size).min(full.rows.len())]
        );
        assert_eq!(answer.truncated, offset + size < full.rows.len());
        assert_eq!(token.is_cancelled(), answer.truncated);
    }
    let visitor = CancellationToken::new();
    let r = request(&store, &rev, SCAN, 0, 128, &visitor);
    let masked = || Err("use the masked evaluator".to_string());
    assert_eq!(
        r.scoped(Some(&["urn:a".to_string()]), masked, Mode::Local, denied)
            .unwrap_err(),
        "use the masked evaluator"
    );
    assert_eq!(
        r.scoped(Some(&[]), masked, Mode::Off, denied).unwrap_err(),
        "use the masked evaluator"
    );
    drop(store);
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn string_filters_depend_on_emptiness_across_the_inline_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    let titles = [
        "",
        " ",
        "000000000000000",
        "0000000000000000",
        "Die Geburt der Tragödie aus dem Geiste der Musik",
        "東京にある図書館",
    ];
    let mut triples = String::new();
    for (i, title) in titles.iter().enumerate() {
        triples += &format!(r#"<urn:s{i}> <urn:title> "{title}" . "#);
    }
    put(&store, &format!("GRAPH <urn:titles> {{ {triples} }}"));
    for (i, title) in titles.iter().enumerate() {
        for expr in ["?t", "?t && true", "false || ?t", "STRLEN(?t) > 0"] {
            let q = format!(
                "ASK {{ GRAPH <urn:titles> {{ <urn:s{i}> <urn:title> ?t }} FILTER({expr}) }}"
            );
            assert_eq!(
                execute_sparql_query(&store, &q).unwrap().boolean,
                Some(!title.is_empty()),
                "{q}"
            );
        }
    }
    evict_graph_store(dir.path()).unwrap();
}

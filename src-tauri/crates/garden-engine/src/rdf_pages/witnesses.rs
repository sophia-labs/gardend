//! A description, an assertion in its source and an assertion anywhere
//! in the named dataset are three independent predicates. In particular
//! a single report can contribute more than one row to a single page.
use super::*;
use crate::rdf_query_service::execute_sparql_query;
use crate::rdf_store_service::{evict_graph_store, open_graph_store};
use oxigraph::{
    model::{BlankNode, Literal, NamedNode, Quad},
    sparql::SparqlEvaluator,
};

const RDF: &str = "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>";
const STAR: &str = "?r a rdf:Statement ; rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o";
const TERM: &str = "?r rdf:reifies <<( ?s ?p ?o )>>";

fn populate(store: &Store) {
    let data = r#"
    <urn:x> <urn:p> "default only" .
    GRAPH <urn:catalogue> {
        <urn:r> a rdf:Statement ; rdf:subject <urn:x>, <urn:y>, "illegal" ;
            rdf:predicate <urn:p>, "invalid" ; rdf:object "A", "B", "default only" ;
            rdf:reifies <<( <urn:x> <urn:p> "A" )>>, <<( <urn:x> <urn:p> "B" )>>,
                <<( <urn:y> <urn:p> "A" )>>, <<( <urn:y> <urn:p> "B" )>>,
                <<( <urn:x> <urn:p> "default only" )>> .
        <urn:incomplete> a rdf:Statement ; rdf:subject <urn:x> ; rdf:predicate <urn:p> .
        <urn:untyped> rdf:subject <urn:y> ; rdf:predicate <urn:p> ; rdf:object "B" .
        <urn:x> <urn:p> "A" .
    }
    GRAPH <urn:a> {
        <urn:x> <urn:p> "A", "B", "B" .
        <urn:y> <urn:p> "B" .
    }
    GRAPH <urn:b> {
        <urn:x> <urn:p> "A", "B"@fr .
        <urn:y> <urn:other> "B" .
    }
    GRAPH <urn:c> {
        <urn:r> a rdf:Statement ; rdf:subject <urn:x> ; rdf:predicate <urn:p> ;
            rdf:object "B" ; rdf:reifies <<( <urn:x> <urn:p> "B" )>> .
    }"#;
    SparqlEvaluator::new()
        .parse_update(&format!("{RDF} INSERT DATA {{ {data} }}"))
        .unwrap()
        .on_store(store)
        .execute()
        .unwrap();
    // Blank graph names are legal in a stored dataset. SPARQL INSERT
    // DATA only admits an IRI here, so add this quad through the store.
    store
        .insert(&Quad::new(
            NamedNode::new("urn:x").unwrap(),
            NamedNode::new("urn:p").unwrap(),
            Literal::new_simple_literal("A"),
            BlankNode::default(),
        ))
        .unwrap();
}

fn compare(store: &Store, query: &str, expected: usize) {
    assert!(matches!(plan::plan(query), Some(Plan::Scan(_))), "{query}");
    let mut reference = execute_sparql_query(store, query).unwrap();
    assert_eq!(reference.rows.len(), expected, "{query}");
    reference.rows.sort();
    let revision = revision(store, false).unwrap();
    let mut order = None;
    for size in [1, 2, 3, 7, 16] {
        let cache = Cache::default();
        let mut rows = Vec::new();
        loop {
            let cancel = CancellationToken::new();
            let request = Request {
                store,
                graph_id: "witnesses",
                query,
                revision: &revision,
                offset: rows.len(),
                limit: size,
                cancel: &cancel,
            };
            let fallback = || panic!("unexpected fallback for {query}");
            let page = request.evaluate(fallback, &cache, Mode::Seek).unwrap();
            // Truncation cancels the admission token. The replay is a
            // separate request, with no bookmark and a fresh token.
            assert_eq!(cancel.is_cancelled(), page.truncated);
            let cold_cancel = CancellationToken::new();
            let cold = Request {
                cancel: &cold_cancel,
                ..request
            }
            .evaluate(fallback, &Cache::default(), Mode::Seek)
            .unwrap();
            assert_eq!(page.variables, reference.variables, "{query}");
            assert_eq!(page.rows, cold.rows, "{query}");
            assert_eq!(
                page.truncated,
                rows.len() + page.rows.len() < expected,
                "{query}"
            );
            if page.truncated {
                assert_eq!(page.rows.len(), size);
            }
            rows.extend(page.rows);
            if !page.truncated {
                break;
            }
        }
        assert_eq!(&rows, order.get_or_insert_with(|| rows.clone()), "{query}");
        rows.sort();
        assert_eq!(rows, reference.rows, "{query} at size {size}");
    }
}

#[test]
fn source_join_matches_both_reifications_with_or_without_a_local_assertion() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    populate(&store);
    // Four graphs assert x p "A" and one asserts each of x p "B" and
    // y p "B". A second report describes x p "B" in a different graph.
    for body in [STAR, TERM] {
        for (condition, count) in [("", 7), (" . ?s ?p ?o", 4)] {
            let report = format!("GRAPH ?g {{ {body}{condition} }}");
            let check = "GRAPH ?w { ?s ?p ?o }";
            compare(
                &store,
                &format!("{RDF} SELECT * {{ {report} {check} }}"),
                count,
            );
            compare(
                &store,
                &format!("{RDF} SELECT ?r {{ {check} {report} }}"),
                count,
            );
            let fixed = format!("{RDF} SELECT ?w ?o {{ {report} {check} }}")
                .replace("?g", "<urn:catalogue>")
                .replace("?p", "<urn:p>");
            compare(&store, &fixed, if condition.is_empty() { 6 } else { 4 });
        }
    }
    let untyped = STAR.replace("a rdf:Statement ; ", "");
    compare(
        &store,
        &format!("{RDF} SELECT ?r ?g ?w {{ GRAPH ?g {{ {untyped} }} GRAPH ?w {{ ?s ?p ?o }} }}"),
        8,
    );
    evict_graph_store(dir.path()).unwrap();
}

fn add_attributes(store: &Store) {
    SparqlEvaluator::new()
        .parse_update(
            r#"INSERT DATA {
            GRAPH <urn:catalogue> {
              <urn:r> <urn:source> <urn:edition>, "citation"@en .
              <urn:other> <urn:source> <urn:no_report> .
            }
            GRAPH <urn:c> { <urn:r> <urn:source> <urn:archive> . }
            GRAPH <urn:a> { <urn:r> <urn:source> <urn:no_report> . }
            <urn:r> <urn:source> <urn:not_named> .
        }"#,
        )
        .unwrap()
        .on_store(store)
        .execute()
        .unwrap();
}

#[test]
fn attribution_preserves_report_scope_and_multiplies_witnesses_even_when_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    populate(&store);
    add_attributes(&store);
    for (body, descriptions) in [(STAR, 37), (TERM, 11)] {
        let report = format!("GRAPH ?g {{ ?r <urn:source> ?src . {body} }}");
        let check = "GRAPH ?w { ?s ?p ?o }";
        compare(
            &store,
            &format!("{RDF} SELECT * {{ {report} }}"),
            descriptions,
        );
        // Six assertion matches for the catalogue report × two attributions,
        // and one for the other report. Same IRI in a third graph has none.
        compare(
            &store,
            &format!("{RDF} SELECT * {{ {report} {check} }}"),
            13,
        );
        compare(
            &store,
            &format!("{RDF} SELECT ?r {{ {check} {report} }}"),
            13,
        );
        compare(&store, &format!("{RDF} SELECT ?o FROM NAMED <urn:catalogue> FROM NAMED <urn:a> {{ {report} {check} }}"), 8);
        let local = format!("GRAPH ?g {{ {body} ; <urn:source> ?src . ?s ?p ?o }}");
        compare(&store, &format!("{RDF} SELECT ?src ?g {{ {local} }}"), 2);
        compare(
            &store,
            &format!("{RDF} SELECT ?w ?src {{ {local} {check} }}"),
            8,
        );
        compare(
            &store,
            &format!(
                "{RDF} SELECT ?src {{ VALUES ?g {{ <urn:catalogue> <urn:catalogue> }} {local} }}"
            ),
            4,
        );
        for extra in [
            "?r <urn:source> ?w . ?r <urn:other> ?w",
            "?r <urn:source> ?s",
            "?r <urn:source> ?g",
            "?x <urn:source> ?src",
            "?r ?meta ?src",
            "?r <urn:source> <urn:edition>",
            "?r <urn:source> ?src . ?r <urn:date> ?when",
        ] {
            let q = format!("{RDF} SELECT ?r {{ GRAPH ?g {{ {body} . {extra} }} {check} }}");
            assert!(!matches!(plan::plan(&q), Some(Plan::Scan(_))), "{q}");
        }
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn a_citation_can_bind_the_witness_but_only_the_cited_graph_counts() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    populate(&store);
    // The same report name in c cites b for B, but only a says B.
    // A citation to a literal, triple term or absent graph has no match.
    SparqlEvaluator::new()
        .parse_update(
            r#"INSERT DATA {
            GRAPH <urn:catalogue> {
                <urn:r> <urn:source> <urn:a>, <urn:b>, <urn:none>, "urn:a",
                    <<( <urn:x> <urn:p> "A" )>> .
            }
            GRAPH <urn:c> { <urn:r> <urn:source> <urn:b> . }
            GRAPH <urn:a> { <urn:r> <urn:source> <urn:a> . }
        }"#,
        )
        .unwrap()
        .on_store(&store)
        .execute()
        .unwrap();
    let blank = BlankNode::default();
    let iri = |name: &str| NamedNode::new(name).unwrap();
    store
        .insert(&Quad::new(
            iri("urn:r"),
            iri("urn:source"),
            blank.clone(),
            iri("urn:catalogue"),
        ))
        .unwrap();
    store
        .insert(&Quad::new(
            iri("urn:x"),
            iri("urn:p"),
            Literal::new_simple_literal("A"),
            blank,
        ))
        .unwrap();
    let names = "FROM NAMED <urn:catalogue> FROM NAMED <urn:a> FROM NAMED <urn:a>";
    for report in [STAR, TERM] {
        let desc = format!("GRAPH ?g {{ {report} ; <urn:source> ?w }}");
        let check = "GRAPH ?w { ?s ?p ?o }";
        // a contributes three rows, b contributes one and a cited blank node one.
        // The other (uncited) blank graph in populate() also asserts A.
        for (query, rows) in [
            (format!("SELECT * {{ {desc} {check} }}"), 5),
            (format!("SELECT ?r {{ {check} {desc} }}"), 5),
            (format!("SELECT ?w ?r {names} {{ {desc} {check} }}"), 3),
            (format!("SELECT ?w FROM NAMED <urn:c> FROM NAMED <urn:a> FROM NAMED <urn:b> {{ {desc} {check} }}"), 0),
        ] {
            compare(&store, &format!("{RDF} {query}"), rows);
        }
        let local = format!("GRAPH ?g {{ {report} ; <urn:source> ?w . ?s ?p ?o }}");
        compare(&store, &format!("{RDF} SELECT ?w {{ {local} {check} }}"), 3);
        for (name, rows, restricted) in [("urn:a", 4, 3), ("urn:b", 1, 0), ("urn:none", 0, 0)] {
            let check = format!("GRAPH <{name}> {{ ?s ?p ?o }}");
            let body = format!("{{ GRAPH ?g {{ {report} }} {check} }}");
            compare(&store, &format!("{RDF} SELECT ?r {body}"), rows);
            compare(
                &store,
                &format!("{RDF} SELECT * {names} {body}"),
                restricted,
            );
        }
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn a_source_probe_never_drops_extra_conditions_or_correlation() {
    for report in [STAR, TERM] {
        for check in [
            "GRAPH ?g { ?s ?p ?o }",
            "GRAPH ?r { ?s ?p ?o }",
            "GRAPH ?s { ?s ?p ?o }",
            "GRAPH ?w { ?o ?p ?s }",
            "GRAPH ?w { ?s <urn:other> ?o }",
            "GRAPH ?w { ?s ?p ?o . ?s ?a ?x }",
            "GRAPH ?w { ?s ?p ?o } FILTER(?w != ?g)",
            "OPTIONAL { GRAPH ?w { ?s ?p ?o } }",
            "GRAPH ?w { ?s ?p ?o } VALUES ?w { <urn:a> }",
        ] {
            let query = format!("{RDF} SELECT * {{ GRAPH ?g {{ {report} }} {check} }}");
            assert!(
                !matches!(plan::plan(&query), Some(Plan::Scan(_))),
                "{query}"
            );
        }
    }
}

#[test]
fn named_dataset_restricts_the_report_and_the_witness_before_projection() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    populate(&store);
    let names =
        "FROM NAMED <urn:catalogue> FROM NAMED <urn:a> FROM NAMED <urn:a> FROM NAMED <urn:none>";
    for body in [STAR, TERM] {
        let join = format!("GRAPH ?g {{ {body} }} GRAPH ?w {{ ?s ?p ?o }}");
        // g=c, w=b and the witness with a blank name are all out of scope.
        // The four survivors are in the catalogue once and in a three times.
        compare(&store, &format!("{RDF} SELECT * {names} {{ {join} }}"), 4);
        compare(
            &store,
            &format!("{RDF} SELECT ?r {names} FROM NAMED <urn:c> {{ {join} }}"),
            5,
        );
        let fixed = join.replace("?g", "<urn:c>");
        compare(&store, &format!("{RDF} SELECT ?w {names} {{ {fixed} }}"), 0);
        compare(
            &store,
            &format!("{RDF} SELECT ?g FROM NAMED <urn:c> {{ {join} }}"),
            0,
        );
    }
    compare(
        &store,
        &format!(
            "{RDF} SELECT ?g {names} {{
            VALUES ?g {{ <urn:catalogue> <urn:a> <urn:b> <urn:a> }}
            GRAPH ?g {{ ?s <urn:p> ?o }}
        }}"
        ),
        7,
    );
    evict_graph_store(dir.path()).unwrap();
}

/// LIMIT without ORDER BY is allowed to select a different prefix from
/// another engine. Its pages must compose to exactly the same slice of
/// our own complete scan after projection (including identical bindings).
#[test]
fn a_slice_has_no_cursor_after_its_own_end_even_in_the_middle_of_one_report() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    populate(&store);
    let revision = revision(&store, false).unwrap();
    for body in [STAR, TERM] {
        let base =
            format!("{RDF} SELECT ?r ?w {{ GRAPH ?g {{ {body} }} GRAPH ?w {{ ?s ?p ?o }} }}");
        let read = |text: &str, offset, limit, cache: &Cache| {
            let cancel = CancellationToken::new();
            let request = Request {
                store: &store,
                graph_id: "witnesses",
                query: text,
                revision: &revision,
                offset,
                limit,
                cancel: &cancel,
            };
            let page = request
                .evaluate(|| panic!("fallback for {text}"), cache, Mode::Seek)
                .unwrap();
            assert_eq!(page.truncated, cancel.is_cancelled());
            page
        };
        let all = read(&base, 0, 100, &Cache::default());
        assert_eq!(all.rows.len(), 7);
        for (skip, take) in [
            (0, 0),
            (0, 1),
            (1, 3),
            (2, 4),
            (4, 3),
            (5, 8),
            (8, 5),
            (2, usize::MAX),
        ] {
            let mut text = format!("{base} OFFSET {skip}");
            if take != usize::MAX {
                text.push_str(&format!(" LIMIT {take}"));
            }
            let expected: Vec<_> = all.rows.iter().skip(skip).take(take).cloned().collect();
            for size in [1, 2, 4, 8] {
                let cache = Cache::default();
                let mut rows = Vec::new();
                loop {
                    let part = read(&text, rows.len(), size, &cache);
                    let cold = read(&text, rows.len(), size, &Cache::default());
                    assert_eq!(part.rows, cold.rows, "{text}");
                    assert_eq!(part.variables, all.variables);
                    rows.extend(part.rows);
                    assert_eq!(part.truncated, rows.len() < expected.len(), "{text}");
                    if !part.truncated {
                        break;
                    }
                    assert_eq!(rows.len() % size, 0);
                }
                assert_eq!(rows, expected, "{text}");
            }
        }
    }
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn count_reduction_observes_bag_keys_scope_cancellation_and_empty_groups() {
    use crate::rdf_query_service::execute_sparql_query_capped_with_control as external;
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    populate(&store);
    add_attributes(&store);
    let check = |body: &str, expected: bool| {
        let query = format!("{RDF} {body}");
        let mut parsed = crate::named_graph_algebra::parse(&query).unwrap();
        let token = CancellationToken::new();
        assert_eq!(
            reduce_counts(&store, &mut parsed, query.len(), &token).unwrap(),
            expected,
            "{query}"
        );
        let mut reference = execute_sparql_query(&store, &query).unwrap();
        let mut result = external(&store, &query, 100, 0, token, &[]).unwrap();
        assert_eq!(reference.variables, result.variables, "{query}");
        reference.rows.sort();
        result.rows.sort();
        assert_eq!(reference.rows, result.rows, "{query}");
        result.rows
    };
    for form in [STAR, TERM] {
        let description = format!("GRAPH ?g {{ {form} }}");
        let join = format!("{description} GRAPH ?w {{ ?s ?p ?o }}");
        let attributed =
            format!("GRAPH ?g {{ {form} ; <urn:source> ?src }} GRAPH ?w {{ ?s ?p ?o }}");
        for text in [
            format!(
                "SELECT ?g ?src (COUNT(?r) AS ?n) WHERE {{ {} }} GROUP BY ?g ?src",
                attributed.replace("?w", "?src")
            ),
            format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ {} }}",
                join.replace("?w", "<urn:a>")
            ),
            format!("SELECT (COUNT(*) AS ?n) WHERE {{ {description} }}"),
            format!("SELECT ?g (COUNT(?o) AS ?n) WHERE {{ {description} }} GROUP BY ?g"),
            format!(
                "SELECT ?g (COUNT(?w) AS ?n) WHERE {{ {join} }} GROUP BY ?g ORDER BY ?g LIMIT 1"
            ),
            format!("SELECT (COUNT(?g) AS ?n) WHERE {{ {join} }}"),
            format!("SELECT (COUNT(?src) AS ?n) WHERE {{ {attributed} }}"),
            format!("SELECT ?g (COUNT(*) AS ?n) WHERE {{ {attributed} }} GROUP BY ?g"),
        ] {
            check(&text, true);
        }
        let pairs = format!("SELECT ?w ?g (COUNT(?r) AS ?n) WHERE {{ {join} }} GROUP BY ?w ?g ORDER BY DESC(?n) ?w ?g");
        check(&pairs, false); // Blank graph name in the key.
    }
    let basic = "GRAPH ?g { ?s <urn:p> ?o }";
    let grouped = format!("SELECT ?g (COUNT(*) AS ?n) WHERE {{ {basic} }} GROUP BY ?g");
    check(&grouped, false);
    let repeated = format!("VALUES ?g {{ <urn:a> <urn:a> <urn:missing> }} {basic}");
    let counts = check(
        &format!("SELECT ?g (COUNT(?s) AS ?n) WHERE {{ {repeated} }} GROUP BY ?g"),
        true,
    );
    assert_eq!(counts.len(), 1);
    assert!(counts[0]["n"].starts_with("\"6\""));
    for no_matches in [
        "GRAPH ?g { ?s <urn:missing> ?o }",
        "VALUES ?g {} GRAPH ?g { ?s ?p ?o }",
    ] {
        let counts = check(
            &format!("SELECT (COUNT(*) AS ?n) WHERE {{ {no_matches} }}"),
            true,
        );
        assert_eq!(counts.len(), 1);
        assert!(counts[0]["n"].starts_with("\"0\""));
        assert!(check(
            &format!("SELECT ?g (COUNT(*) AS ?n) WHERE {{ {no_matches} }} GROUP BY ?g"),
            true
        )
        .is_empty());
    }
    for body in [
        "SELECT (COUNT(?missing) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }",
        "SELECT (COUNT(DISTINCT *) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }",
        "SELECT (COUNT(*) AS ?n) FROM NAMED <urn:b> WHERE { GRAPH ?g { ?s ?p ?o } }",
        "SELECT ?p (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } } GROUP BY ?p",
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?s } }",
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } FILTER(?s = ?g) }",
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } } HAVING (COUNT(*) > 0)",
    ] {
        check(body, false);
    }
    let masked = external(
        &store,
        &format!("SELECT (COUNT(*) AS ?n) WHERE {{ {repeated} }}"),
        5,
        0,
        CancellationToken::new(),
        &["urn:a".to_owned()],
    )
    .unwrap();
    assert!(masked.rows[0]["n"].starts_with("\"0\""));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut parsed = crate::named_graph_algebra::parse(&grouped).unwrap();
    assert!(reduce_counts(&store, &mut parsed, grouped.len(), &cancel)
        .unwrap_err()
        .contains("cancelled"));
    // The same grouping is reducible once the blank graph is no longer present.
    for name in store.named_graphs().collect::<Result<Vec<_>, _>>().unwrap() {
        if let oxigraph::model::NamedOrBlankNode::BlankNode(b) = name {
            store.remove_named_graph(&b).unwrap();
        }
    }
    check(&grouped, true);
    for form in [STAR, TERM] {
        let join = format!("GRAPH ?w {{ ?s ?p ?o }} GRAPH ?g {{ {form} }}");
        let pairs = format!("SELECT ?w ?g (COUNT(?r) AS ?n) WHERE {{ {join} }} GROUP BY ?w ?g ORDER BY DESC(?n) ?w ?g");
        assert!(!check(&pairs, true).is_empty());
        assert!(!check(&format!("{pairs} LIMIT 1 OFFSET 1"), true).is_empty());
    }
    drop(store);
    evict_graph_store(dir.path()).unwrap();
}

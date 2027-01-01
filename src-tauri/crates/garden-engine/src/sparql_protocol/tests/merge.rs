use super::*;

// Noise, exact copies, literal objects and blank-bearing statements must
// not make the first two contributing graphs depend on their positions.
fn check_sparse(store: &Store) {
    let mut body = String::from(
        "GRAPH <urn:outside> { <urn:s1> <urn:p> <urn:o> . <urn:hidden> <urn:p> <urn:o> }",
    );
    for i in 0..32 {
        body += &format!(" GRAPH <urn:d{i}> {{ <urn:s{i}> <urn:noise> {i} . ");
        for j in match i {
            4 | 12 => &[1, 2][..],
            17 => &[2, 3],
            20 => &[3, 4],
            28 => &[1, 2, 3, 4, 5],
            _ => &[],
        } {
            body += &format!(
                "<urn:s{j}> <urn:p> <urn:o> ; <urn:l> \"word\" ; \
                <urn:terms> <<( <urn:s{j}> <urn:p> <urn:o> )>> . "
            );
        }
        if matches!(i, 1 | 4 | 14 | 21) {
            body += &format!(
                "_:b{i} <urn:p> <urn:o> . <urn:reader> <urn:terms> <<( _:b{i} <urn:p> <urn:o> )>> . "
            );
        }
        body += "}";
    }
    SparqlEvaluator::new()
        .parse_update(&format!("INSERT DATA {{ {body} }}"))
        .unwrap()
        .on_store(store)
        .execute()
        .unwrap();

    for start in [0, 4, 6, 13, 19, 26, 31] {
        let sources = (start..start + 32)
            .map(|i| format!("FROM <urn:d{}> ", i % 32))
            .collect::<String>();
        for (pattern, n) in [
            ("?s <urn:p> ?o", 9),
            ("?s <urn:l> ?o", 5),
            ("?s <urn:terms> ?o", 9),
            ("?s <urn:p> ?o . ?s <urn:l> ?v", 5),
            ("?s <urn:p> <urn:o> . ?s <urn:p> ?o", 9),
            ("VALUES ?s { <urn:s1> <urn:s1> } ?s <urn:p> ?o", 2),
            ("?s <urn:terms> <<( ?b <urn:p> ?o )>> . ?b <urn:p> ?o", 9),
            ("{ ?s <urn:p> <urn:o> } UNION { ?s <urn:p> <urn:o> }", 18),
        ] {
            let text = format!("SELECT (COUNT(*) AS ?n) {sources} FROM <urn:d4> {{ {pattern} }}");
            let rows = bindings(store, &request(&text));
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["n"]["value"], n.to_string(), "{text}");
        }
    }
}

#[test]
fn empty_and_redundant_sources_preserve_ground_matches_and_blank_scope() {
    check_sparse(&Store::new().unwrap());
    let dir = tempfile::tempdir().unwrap();
    check_sparse(&crate::rdf_store_service::open_graph_store(dir.path()).unwrap());
}

// More distinct IRI triples than the query-wide witness budget. Check
// every subject before and after the table fills, including nested scans.
#[test]
fn saturated_merge_rechecks_uncached_iris_and_keeps_repeated_matches() {
    use oxigraph::model::Quad;
    let store = Store::new().unwrap();
    let iri = |i: usize| NamedNode::new(format!("urn:x{i}")).unwrap();
    let predicate = NamedNode::new("urn:p").unwrap();
    let object = NamedNode::new("urn:o").unwrap();
    let n = 4357;
    for g in 0..5 {
        let graph = NamedNode::new(format!("urn:g{g}")).unwrap();
        let present = |&i: &usize| g == 0 || g == 4 || i % 3 + 1 == g;
        store
            .extend(
                (0..n)
                    .filter(present)
                    .map(|i| Quad::new(iri(i), predicate.clone(), object.clone(), graph.clone())),
            )
            .unwrap();
    }
    let query = request(
        "SELECT ?s FROM <urn:g1> FROM <urn:g2> FROM <urn:g3> FROM <urn:g0> FROM <urn:g4>
         WHERE { { ?s <urn:p> <urn:o> } UNION { ?s <urn:p> <urn:o> } }",
    );
    let Reply::Complete { body, .. } = answer(&store, &query, n * 2, 2_000_000).unwrap() else {
        panic!("the complete bag should fit");
    };
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let mut hits = vec![0; n];
    for row in json["results"]["bindings"].as_array().unwrap() {
        let i: usize = row["s"]["value"]
            .as_str()
            .unwrap()
            .strip_prefix("urn:x")
            .unwrap()
            .parse()
            .unwrap();
        hits[i] += 1;
    }
    assert!(hits.iter().all(|&count| count == 2));
}

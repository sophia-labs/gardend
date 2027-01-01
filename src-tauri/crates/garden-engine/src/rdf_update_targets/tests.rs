use super::*;
use oxigraph::{
    model::{NamedNodeRef, QuadRef},
    sparql::SparqlEvaluator,
    store::Store,
};

fn update(store: &Store, text: &str) {
    // Deliberately test the private storage layer in an isolated directory.
    // External requests must first pass prepare().
    SparqlEvaluator::new()
        .parse_update(text)
        .unwrap()
        .on_store(store)
        .execute()
        .unwrap();
}

fn names(store: &Store) -> Vec<String> {
    let mut actual: Vec<_> = store
        .named_graphs()
        .map(|result| result.unwrap().to_string())
        .collect();
    actual.sort_unstable();
    actual
}

#[test]
fn empty_graphs_survive_clear_and_reopen_but_do_not_survive_drop() {
    for command in ["CLEAR ALL", "CLEAR NAMED", "DROP ALL", "DROP NAMED"] {
        assert!(prepare("garden", command).is_err());
    }
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let expected = ["<urn:empty>", "<urn:live>"];
    let put =
        "INSERT DATA { <urn:s> <urn:p> <urn:o> . GRAPH <urn:live> { <urn:s> <urn:p> <urn:o> } }";
    update(&store, "CREATE GRAPH <urn:empty>");
    update(&store, put);
    assert_eq!(names(&store), expected);
    update(&store, "CLEAR ALL"); // write-only transaction
    assert!(store.is_empty().unwrap());
    assert_eq!(names(&store), expected);
    drop(store);

    let store = Store::open(dir.path()).unwrap();
    assert_eq!(names(&store), expected);
    update(&store, &format!("{put}; CLEAR NAMED"));
    assert_eq!(store.len().unwrap(), 1);
    assert_eq!(names(&store), expected);
    // CREATE (without SILENT) requires a readable transaction.
    update(
        &store,
        &format!("CREATE GRAPH <urn:third>; {put}; CLEAR NAMED"),
    );
    assert_eq!(store.len().unwrap(), 1);
    assert_eq!(names(&store), ["<urn:empty>", "<urn:live>", "<urn:third>"]);
    update(&store, &format!("DROP GRAPH <urn:third>; {put}; CLEAR ALL"));
    assert!(store.is_empty().unwrap());
    assert_eq!(names(&store), expected);
    update(&store, put);
    update(&store, "DROP NAMED");
    assert_eq!(store.len().unwrap(), 1);
    assert!(names(&store).is_empty());
    update(&store, put);
    update(&store, "DROP ALL");
    assert!(store.is_empty().unwrap());
    assert!(names(&store).is_empty());
}

#[test]
#[ignore = "large on-disk transaction crossing the 100,000-row RocksDB batch boundary"]
fn readable_clear_drains_quads_even_when_graph_names_fill_a_batch() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut tx = store.start_transaction().unwrap();
    let node = NamedNodeRef::new("urn:n").unwrap();
    for i in 0..100_001 {
        let name = NamedNode::new(format!("urn:source:{i}")).unwrap();
        tx.insert(QuadRef::new(node, node, node, name.as_ref()));
    }
    tx.commit().unwrap();
    assert_eq!(store.len().unwrap(), 100_001);
    update(&store, "CREATE GRAPH <urn:empty>; CLEAR NAMED");
    assert!(store.is_empty().unwrap());
    assert_eq!(names(&store).len(), 100_002);
}

#[test]
fn booleans_are_keywords_outside_quoted_terms() {
    let store = Store::new().unwrap();
    update(
        &store,
        r#"INSERT DATA { <urn:s> <urn:p> TRUE, False, "TRUE" }"#,
    );
    let query = SparqlEvaluator::new()
        .parse_query(r#"ASK { <urn:s> <urn:p> tRuE, FALSE, "TRUE" }"#)
        .unwrap();
    assert!(matches!(
        query.on_store(&store).execute().unwrap(),
        oxigraph::sparql::QueryResults::Boolean(true)
    ));
    assert_eq!(store.len().unwrap(), 3);
    assert!(SparqlParser::new().parse_query("ASK { ?s A ?o }").is_err());
    assert!(SparqlParser::new()
        .parse_query("ASK { ?s ?p TRUEish }")
        .is_err());
}

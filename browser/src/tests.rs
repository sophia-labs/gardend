use super::*;
use serde_json::{json, Value};

const NQ: &str = "application/n-quads";
const DATA: &str = r#"
<urn:a> <urn:p> "value" <urn:g> .
<urn:b> <urn:p> "value" <urn:g> .
<urn:c> <urn:p> "value" <urn:h> .
<urn:d> <urn:p> "value" <urn:h> .
"#;

fn parsed(text: &str, format: &str) -> Value {
    serde_json::from_str(&parse(text, format).unwrap()).unwrap()
}

fn answer(store: &Index, query: &str) -> Value {
    serde_json::from_str(&store.query(query).unwrap()).unwrap()
}

#[test]
fn lexical_dictionary_separates_sources_and_preserves_spelling() {
    let data = r#"
        <urn:x> <urn:p> "01"^^<http://www.w3.org/2001/XMLSchema#integer> .
        <urn:x> <urn:p> "1"^^<http://www.w3.org/2001/XMLSchema#integer> .
        <urn:x> <urn:p> "1"^^<http://www.w3.org/2001/XMLSchema#integer> .
        _:b <urn:p> "title"@EN _:source .
        _:b <urn:p> "title"@en <urn:g> .
    "#;
    let file = parsed(data, NQ);
    assert_eq!(
        file["graphs"],
        json!([["", 2], ["_:source", 1], ["urn:g", 1]])
    );
    assert_eq!(
        file["rows"],
        json!([[0, 1, 2, 0], [0, 1, 3, 0], [4, 1, 5, 1], [4, 1, 5, 2]])
    );
    assert_eq!(file["terms"][2][1], "01");
    assert_eq!(file["terms"][5][2], "en");
    // Detect an existing normalization, never silently drop it.
    assert_eq!(Index::new(data).unwrap().size().unwrap(), 3);
    let sample = r#"<urn:t:7> <urn:form> "001"^^<http://www.w3.org/2001/XMLSchema#integer> ."#;
    let probes: Value = serde_json::from_str(&forms(sample).unwrap()).unwrap();
    assert_eq!(probes[0][0], 7);
    assert_eq!(probes[0][1][1], "1");
}

#[test]
fn triple_terms_retain_direction_escaping_and_blank_scope() {
    let data = r#"_:r <urn:quotes> <<( _:x <urn:title> <<( <urn:x> <urn:p> "a\"\nb"@ar--rtl )>> )>> _:proof ."#;
    let file = parsed(data, NQ);
    assert_eq!(
        file["terms"][2],
        json!([
            "t",
            r#"<<( _:x <urn:title> <<( <urn:x> <urn:p> "a\"\nb"@ar--rtl )>> )>>"#
        ])
    );
    let store = Index::new(data).unwrap();
    assert_eq!(store.size().unwrap(), 1);
    assert_eq!(
        answer(&store, "ASK { GRAPH ?g { ?s <urn:p> ?o } }")["boolean"],
        false
    );
    assert_eq!(
        answer(
            &store,
            "ASK { GRAPH ?g { ?r <urn:quotes> <<( ?b ?p ?o )>> } }"
        )["boolean"],
        true
    );
}

#[test]
fn group_and_slice_stay_inside_the_active_named_graph() {
    let store = Index::new(DATA).unwrap();
    let rows = answer(
        &store,
        r#"SELECT ?g ?r WHERE {
        VALUES ?g { <urn:g> <urn:h> }
        GRAPH ?g { SELECT ?r WHERE { ?r <urn:p> ?o } ORDER BY STR(?r) LIMIT 1 }
    } ORDER BY ?g"#,
    );
    let rows = rows["results"]["bindings"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["r"]["value"], "urn:a");
    assert_eq!(rows[1]["r"]["value"], "urn:c");
    let counts = answer(
        &store,
        r#"SELECT ?g ?n WHERE {
        VALUES ?g { <urn:g> <urn:h> }
        GRAPH ?g { SELECT (COUNT(*) AS ?n) WHERE { ?r <urn:p> ?o } }
    }"#,
    );
    let rows = counts["results"]["bindings"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["n"]["value"] == "2"));
    assert_eq!(answer(&store, "ASK { ?s ?p ?o }")["boolean"], false);
}

#[test]
fn merged_default_suppresses_only_common_ground_triples() {
    let store = Index::new(
        r#"
        <urn:a> <urn:p> "x" <urn:g> .
        <urn:a> <urn:p> "x" <urn:h> .
        _:a <urn:p> "x" <urn:g> .
        _:a <urn:p> "x" <urn:h> .
    "#,
    )
    .unwrap();
    let result = answer(
        &store,
        "SELECT * FROM <urn:g> FROM <urn:h> FROM <urn:g> WHERE { ?s ?p ?o }",
    );
    assert_eq!(result["results"]["bindings"].as_array().unwrap().len(), 3);
}

#[test]
fn reads_are_bounded_and_never_an_update_or_remote_lookup() {
    let store = Index::new(DATA).unwrap();
    assert!(store.query("INSERT DATA { <urn:a> <urn:p> 1 }").is_err());
    assert!(store.query("CONSTRUCT WHERE { ?s ?p ?o }").is_err());
    assert!(store
        .query("ASK { SERVICE <urn:offline> { ?s ?p ?o } }")
        .is_err());
    assert_eq!(store.size().unwrap(), 4);
    let mut sink = bounded(4);
    sink.write_all(b"1234").unwrap();
    assert!(sink.write_all(b"56").is_err());
    assert_eq!(sink.finish().unwrap(), "1234");
    for input in ["", "<urn:s> <urn:p> \"partial\" .\ninvalid"] {
        assert!(parse(input, NQ).is_err());
    }
    assert!(forms("<urn:x> <urn:p> 2 .").is_err());
    assert!(parse(DATA, "application/n-triples").is_err());
    assert!(parse(DATA, "text/csv").is_err());
    assert_eq!(
        parsed("@prefix t: <urn:t:> . t:a t:b t:c .", "text/turtle")["graphs"],
        json!([["", 1]])
    );
    assert_eq!(
        parsed("<urn:g> { <urn:a> <urn:p> 1 }", "application/trig")["graphs"],
        json!([["urn:g", 1]])
    );
}

#[test]
fn filter_nonempty_string_survives_an_index_lookup() {
    let index = Index::new(
        r#"
        <urn:blank> <urn:title> "" <urn:g> .
        <urn:book> <urn:title> "The Birth of Tragedy" <urn:g> .
        "#,
    )
    .unwrap();
    let q = "SELECT ?s { GRAPH ?g { ?s <urn:title> ?title } FILTER(?title) }";
    assert_eq!(
        answer(&index, q)["results"]["bindings"],
        json!([{"s":{"type":"uri","value":"urn:book"}}])
    );
}

#[test]
fn optional_distinguishes_a_local_filter_from_a_join_condition() {
    let index = Index::new(DATA).unwrap();
    let direct = "GRAPH <urn:g> { ?s <urn:p> ?v } FILTER (?tag = 1)";
    for (body, hits) in [(direct.to_owned(), 2), (format!("{{ {direct} }}"), 0)] {
        let query = format!("SELECT ?tag ?s {{ VALUES ?tag {{ 1 2 }} OPTIONAL {{ {body} }} }}");
        let result = answer(&index, &query);
        let rows = result["results"]["bindings"].as_array().unwrap();
        assert_eq!(rows.len(), if hits == 0 { 2 } else { 3 }, "{query}");
        assert_eq!(rows.iter().filter(|r| r.get("s").is_some()).count(), hits);
        for row in rows.iter().filter(|r| r.get("s").is_some()) {
            assert_eq!(row["tag"]["value"], "1");
        }
    }
}

mod pages;

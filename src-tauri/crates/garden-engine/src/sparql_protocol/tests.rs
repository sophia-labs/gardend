mod merge;
mod scope;

use super::*;
use oxigraph::{
    io::RdfParser,
    model::NamedNode,
    sparql::results::{QueryResultsParser, ReaderQueryResultsParserOutput},
};

fn data() -> Store {
    let store = Store::new().unwrap();
    SparqlEvaluator::new()
        .parse_update(
            r#"INSERT DATA {
        <urn:default> <http://example/name> "root" .
        GRAPH <urn:a> {
            <urn:item> <http://example/name> "Cádiz"@es .
            <urn:item> <http://example/value> 2 .
        }
        GRAPH <urn:b> { <urn:item> <http://example/name> "別"@ja . }
    }"#,
        )
        .unwrap()
        .on_store(&store)
        .execute()
        .unwrap();
    store
}

fn request(text: &str) -> ProtocolQuery {
    ProtocolQuery {
        text: text.to_string(),
        dataset: None,
        solutions: Some(QueryResultsFormat::Json),
        graph: Some(RdfFormat::NTriples),
    }
}

fn answer(store: &Store, req: &ProtocolQuery, rows: usize, bytes: usize) -> AppResult<Reply> {
    evaluate(store, req, rows, bytes, CancellationToken::new())
}

fn complete(store: &Store, req: &ProtocolQuery) -> (&'static str, Vec<u8>) {
    let Reply::Complete { media_type, body } = answer(store, req, 12, 65536).unwrap() else {
        panic!("no complete answer for {}", req.text)
    };
    (media_type, body)
}

fn bindings(store: &Store, req: &ProtocolQuery) -> Vec<serde_json::Value> {
    let (_, bytes) = complete(store, req);
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["results"]["bindings"].as_array().unwrap().clone()
}

#[test]
fn protocol_dataset_replaces_the_query_dataset_on_both_sides() {
    let store = data();
    let a = NamedNode::new("urn:a").unwrap();
    let b = NamedNode::new("urn:b").unwrap();
    let mut req = request(
        "SELECT ?n ?g FROM <urn:b> FROM NAMED <urn:a> {
        { ?s <http://example/name> ?n }
        UNION { GRAPH ?g { ?s <http://example/name> ?n } }
    }",
    );
    let rows = bindings(&store, &req);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row["g"]["value"] == "urn:a"));
    assert!(rows
        .iter()
        .any(|row| row["g"].is_null() && row["n"]["value"] == "別"));

    req.dataset = Some(QueryDataset {
        default: vec![a],
        named: Some(vec![]),
    });
    let rows = bindings(&store, &req);
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["g"].is_null());
    assert_eq!(rows[0]["n"]["value"], "Cádiz");
    req.dataset = Some(QueryDataset {
        default: vec![],
        named: Some(vec![b]),
    });
    let rows = bindings(&store, &req);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["g"]["value"], "urn:b");
    assert_eq!(rows[0]["n"]["xml:lang"], "ja");

    req.text = "SELECT ?n WHERE { ?s <http://example/name> ?n }".into();
    assert!(bindings(&store, &req).is_empty());
    req.dataset = None;
    assert_eq!(bindings(&store, &req)[0]["n"]["value"], "root");
}

#[test]
fn native_serializers_preserve_term_kinds_unbound_positions_and_duplicates() {
    let store = data();
    let mut req = request(
        "SELECT ?s ?n ?missing WHERE {
        VALUES ?v { 1 1 }
        GRAPH <urn:a> { ?s <http://example/name> ?n }
    }",
    );
    for format in [
        QueryResultsFormat::Json,
        QueryResultsFormat::Xml,
        QueryResultsFormat::Tsv,
    ] {
        req.solutions = Some(format);
        let (mime, bytes) = complete(&store, &req);
        assert_eq!(mime, format.media_type());
        let ReaderQueryResultsParserOutput::Solutions(rows) =
            QueryResultsParser::from_format(format)
                .for_reader(bytes.as_slice())
                .unwrap()
        else {
            panic!("expected solution rows")
        };
        assert_eq!(rows.variables().len(), 3);
        let rows = rows.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.get("s").unwrap().to_string(), "<urn:item>");
            assert_eq!(row.get("n").unwrap().to_string(), "\"Cádiz\"@es");
            assert!(row.get("missing").is_none());
        }
    }
    req.solutions = Some(QueryResultsFormat::Csv);
    let (_, bytes) = complete(&store, &req);
    assert_eq!(
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["s,n,missing", "urn:item,Cádiz,", "urn:item,Cádiz,"]
    );

    let mut statement = request("SELECT (<<(<urn:item> <urn:p> 42)>> AS ?claim) WHERE {}");
    let rows = bindings(&store, &statement);
    assert_eq!(rows[0]["claim"]["type"], "triple");
    assert_eq!(rows[0]["claim"]["value"]["object"]["value"], "42");
    statement.solutions = None;
    assert!(matches!(
        answer(&store, &statement, 1, 65536),
        Ok(Reply::NotAcceptable)
    ));
}

#[test]
fn graph_formats_round_trip_and_ask_uses_the_table_family() {
    let store = data();
    let mut req = request("CONSTRUCT { ?s ?p ?o } WHERE { GRAPH <urn:a> { ?s ?p ?o } }");
    req.solutions = None;
    for format in [RdfFormat::NTriples, RdfFormat::Turtle, RdfFormat::RdfXml] {
        req.graph = Some(format);
        let (mime, bytes) = complete(&store, &req);
        assert_eq!(mime, format.media_type());
        let quads = RdfParser::from_format(format)
            .for_reader(bytes.as_slice())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(quads.len(), 2);
        assert!(quads.iter().any(|q| q.object.to_string() == "\"Cádiz\"@es"));
    }
    req.graph = None;
    req.solutions = Some(QueryResultsFormat::Json);
    assert!(matches!(
        answer(&store, &req, 12, 65536),
        Ok(Reply::NotAcceptable)
    ));
    req.text = "ASK { GRAPH <urn:b> { ?s ?p ?o } }".into();
    let body: serde_json::Value = serde_json::from_slice(&complete(&store, &req).1).unwrap();
    assert_eq!(body["boolean"], true);
    req.text = "DESCRIBE <urn:item> FROM <urn:a>".into();
    req.graph = Some(RdfFormat::NTriples);
    assert!(String::from_utf8(complete(&store, &req).1)
        .unwrap()
        .contains("Cádiz"));
}

#[test]
fn refuse_whole_reply_on_overflow_including_header_or_trailer() {
    let store = data();
    for query in [
        "SELECT * { GRAPH <urn:a> { ?s ?p ?o } }",
        "CONSTRUCT { ?s ?p ?o } WHERE { GRAPH <urn:a> { ?s ?p ?o } }",
    ] {
        let req = request(query);
        let n = complete(&store, &req).1.len();
        assert!(matches!(
            answer(&store, &req, 2, n),
            Ok(Reply::Complete { .. })
        ));
        for (rows, bytes) in [(2, n - 1), (1, n), (12, 0)] {
            assert!(matches!(
                answer(&store, &req, rows, bytes),
                Ok(Reply::OverLimit)
            ));
        }
    }
    let req = request("ASK {}");
    assert!(matches!(answer(&store, &req, 1, 2), Ok(Reply::OverLimit)));
    let token = CancellationToken::new();
    token.cancel();
    assert!(evaluate(&store, &req, 1, 65536, token).is_err());
}

#[test]
fn no_updates_or_external_services() {
    let store = data();
    for query in [
        "CLEAR ALL",
        "INSERT DATA { <urn:x> <urn:p> 1 }",
        "SELECT ?s WHERE {",
        "SELECT * { SERVICE <urn:disabled> { ?s ?p ?o } }",
    ] {
        let e = answer(&store, &request(query), 10, 65536).unwrap_err();
        assert_eq!(
            e.kind(),
            crate::app_error::AppErrorKind::Validation,
            "{query}"
        );
    }
    assert_eq!(store.len().unwrap(), 4);
}

#[test]
fn graph_export_keeps_one_snapshot_through_drop_and_replacement() {
    let store = data();
    let a = NamedNode::new("urn:a").unwrap();
    let name = GraphName::NamedNode(a.clone());
    let empty = GraphName::NamedNode(NamedNode::new("urn:missing").unwrap());
    let before = store.graph_quads(name.as_ref()).unwrap().unwrap();
    store.remove_named_graph(&a).unwrap();
    assert!(store.graph_quads(name.as_ref()).unwrap().is_none());
    store.insert_named_graph(&a).unwrap();
    let get = |which, cap| {
        read_graph(
            &store,
            "a",
            which,
            Some(RdfFormat::NTriples),
            cap,
            CancellationToken::new(),
        )
        .unwrap()
    };
    assert!(matches!(get(&empty, 3), Reply::Absent));
    assert!(matches!(get(&name, 3), Reply::Complete { body, .. } if body.is_empty()));
    store
        .insert(
            oxigraph::model::Quad::new(
                NamedNode::new("urn:x").unwrap(),
                NamedNode::new("urn:p").unwrap(),
                NamedNode::new("urn:y").unwrap(),
                name.clone(),
            )
            .as_ref(),
        )
        .unwrap();
    let quads = before.collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(quads.len(), 2);
    assert!(quads
        .iter()
        .all(|q| q.graph_name == name && q.subject.to_string() == "<urn:item>"));
    assert!(
        matches!(get(&name, 3), Reply::Complete { body, .. } if body == b"<urn:x> <urn:p> <urn:y> .\n")
    );
    assert!(matches!(get(&name, 0), Reply::OverLimit));
    assert!(
        matches!(get(&GraphName::DefaultGraph, 1), Reply::Complete { body, .. } if String::from_utf8_lossy(&body).contains("urn:default"))
    );
    store
        .clear_graph(oxigraph::model::GraphNameRef::DefaultGraph)
        .unwrap();
    assert!(
        matches!(get(&GraphName::DefaultGraph, 1), Reply::Complete { body, .. } if body.is_empty())
    );
}

#[test]
fn service_description_identifies_only_the_local_read_service() {
    let endpoint = NamedNode::new("http://127.0.0.1:3433/api/rdf/sample/sparql").unwrap();
    let Reply::Complete { body, .. } =
        describe(&endpoint, Some(RdfFormat::Turtle), CancellationToken::new()).unwrap()
    else {
        panic!("missing description")
    };
    let quads = RdfParser::from_format(RdfFormat::Turtle)
        .for_reader(body.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(quads.len(), 3 + RESULT_FORMATS.len() + GRAPH_FORMATS.len());
    assert!(quads
        .iter()
        .all(|q| q.subject == quads[0].subject && q.graph_name.is_default_graph()));
    assert!(quads
        .iter()
        .any(|q| q.predicate.as_str().ends_with("#endpoint")
            && q.object.to_string() == endpoint.to_string()));
    assert!(matches!(
        describe(&endpoint, None, CancellationToken::new()).unwrap(),
        Reply::NotAcceptable
    ));
}

fn merged_data(store: &Store) {
    SparqlEvaluator::new().parse_update(r#"INSERT DATA {
        GRAPH <urn:outside> { <urn:a> <urn:p> <urn:b> . <urn:only-here> <urn:p> <urn:c> }
        GRAPH <urn:g0> {
            <urn:a> <urn:p> <urn:b> .
            _:w <urn:reported> <urn:b> ; <urn:credited> <urn:r> .
            <urn:r> <urn:describes> <<( _:w <urn:reported> <urn:b> )>> .
            <urn:r> <urn:further> <<( <urn:r> <urn:describes> <<( _:w <urn:reported> <urn:b> )>> )>> .
        }
        GRAPH <urn:g1> {
            <urn:a> <urn:p> <urn:b> .
            <urn:b> <urn:q> <urn:c> .
            _:w <urn:reported> <urn:b> ; <urn:published> <urn:press> .
            <urn:r> <urn:describes> <<( _:w <urn:reported> <urn:b> )>> .
            <urn:r> <urn:further> <<( <urn:r> <urn:describes> <<( _:w <urn:reported> <urn:b> )>> )>> .
        }
        GRAPH <urn:g2> { <urn:a> <urn:p> <urn:b> . <urn:other> <urn:p> <urn:b> }
        GRAPH <urn:g3> { <urn:a> <urn:p> <urn:b> . <urn:last> <urn:p> <urn:c> }
    }"#).unwrap().on_store(store).execute().unwrap();
}

const DEFAULTS: &str = "FROM <urn:g0> FROM <urn:g1> FROM <urn:g2> FROM <urn:g3>";

fn check_merge(store: &Store) {
    merged_data(store);
    for (pattern, n) in [
        ("<urn:a> <urn:p> ?o", 1),
        ("?s <urn:p> ?o", 3),
        ("?s ?p <urn:b>", 4),
        ("<urn:a> <urn:p>/<urn:q> ?o", 1),
        ("?s <urn:credited> ?who ; <urn:published> ?press", 0),
        ("?s <urn:credited> ?who ; <urn:reported> ?title", 1),
        ("?s <urn:reported> ?title", 2),
        (
            "?r <urn:describes> <<( ?s <urn:reported> ?title )>> . ?s <urn:reported> ?title",
            2,
        ),
        (
            "?r <urn:further> <<( ?r <urn:describes> ?t )>> . ?r <urn:describes> ?t",
            2,
        ),
        ("?r <urn:further> ?t", 2),
        ("VALUES ?s { <urn:a> <urn:a> } ?s <urn:p> ?o", 2),
        ("GRAPH ?g { ?s <urn:p> ?o }", 0),
    ] {
        let text = format!("SELECT * {DEFAULTS} WHERE {{ {pattern} }}");
        let rows = bindings(store, &request(&text));
        assert_eq!(rows.len(), n, "{text}: {rows:?}");
    }
    let projection = format!("SELECT ?o {DEFAULTS} {{ ?s <urn:p> ?o }}");
    let rows = bindings(store, &request(&projection));
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows.iter().filter(|r| r["o"]["value"] == "urn:b").count(),
        2
    );
    let req = request(&format!("SELECT ?s {DEFAULTS} {{ ?s <urn:reported> ?o }}"));
    let rows = bindings(store, &req);
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["s"]["value"], rows[1]["s"]["value"]);
    assert!(rows.iter().all(|r| r["s"]["type"] == "bnode"));

    let dataset = format!("{DEFAULTS} FROM NAMED <urn:g0> FROM NAMED <urn:g1>");
    for (pattern, n) in [
        ("GRAPH ?g { <urn:a> <urn:p> ?o }", 2),
        (
            "GRAPH <urn:g0> { ?s <urn:credited> ?x } GRAPH <urn:g1> { ?s <urn:published> ?y }",
            1,
        ),
        (
            "GRAPH <urn:g0> { ?s <urn:credited> ?x } ?s <urn:reported> ?o",
            0,
        ),
    ] {
        let text = format!("SELECT * {dataset} WHERE {{ {pattern} }}");
        assert_eq!(bindings(store, &request(&text)).len(), n, "{text}");
    }
    // Protocol parameters replace the FROM clauses even with repeats.
    let mut req = request("SELECT ?o FROM <urn:outside> { <urn:a> <urn:p> ?o }");
    req.dataset = Some(QueryDataset {
        default: ["urn:g1", "urn:g0", "urn:g1"]
            .map(|g| NamedNode::new(g).unwrap())
            .to_vec(),
        named: Some(vec![]),
    });
    assert_eq!(bindings(store, &req).len(), 1);
    let hidden = ["urn:g3".to_owned()];
    let visible = crate::rdf_query_service::execute_sparql_query_capped_with_control(
        store,
        &projection,
        16,
        0,
        CancellationToken::new(),
        &hidden,
    )
    .unwrap();
    assert_eq!(visible.rows.len(), 2);
    assert!(visible.rows.iter().all(|r| r["o"] == "<urn:b>"));
}

#[test]
fn multiple_from_sources_merge_before_pattern_evaluation() {
    check_merge(&Store::new().unwrap());
    let dir = tempfile::tempdir().unwrap();
    check_merge(&crate::rdf_store_service::open_graph_store(dir.path()).unwrap());
}

#[test]
fn merged_iterator_owns_one_snapshot_and_checks_cancellation() {
    let store = Store::new().unwrap();
    merged_data(&store);
    let text = format!("SELECT ?s ?o {DEFAULTS} {{ ?s <urn:p> ?o }}");
    let bound = SparqlEvaluator::new()
        .parse_query(&text)
        .unwrap()
        .on_store_with_default_merge(&store, None);
    store.clear().unwrap();
    let QueryResults::Solutions(rows) = bound.execute().unwrap() else {
        panic!("solutions")
    };
    assert_eq!(rows.collect::<Result<Vec<_>, _>>().unwrap().len(), 3);
    assert!(bindings(&store, &request(&text)).is_empty());
    merged_data(&store);
    let token = CancellationToken::new();
    let bound = SparqlEvaluator::new()
        .parse_query(&text)
        .unwrap()
        .on_store_with_default_merge(&store, Some(token.clone()));
    token.cancel();
    let result = bound.execute();
    match result {
        Err(_) => (),
        Ok(QueryResults::Solutions(mut rows)) => assert!(matches!(rows.next(), Some(Err(_)))),
        _ => panic!("cancelled merge succeeded"),
    }
}

#[test]
fn admitted_representations_do_not_cross_datasets_formats_rows_or_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::rdf_store_service::open_graph_store(dir.path()).unwrap();
    let triples: String = (0..240)
        .map(|i| format!("<urn:item{i}> <urn:p> <urn:title{i}> .\n"))
        .collect();
    SparqlEvaluator::new()
        .parse_update(&format!("INSERT DATA {{ GRAPH <urn:a> {{ {triples} }} }}"))
        .unwrap()
        .on_store(&store)
        .execute()
        .unwrap();
    let mut req = request("SELECT ?s ?o { GRAPH ?g { ?s <urn:p> ?o } }");
    let read =
        |q: &ProtocolQuery, n| read_query(&store, "a", q, n, CancellationToken::new()).unwrap();
    let bytes = |q: &ProtocolQuery| {
        let Reply::Complete { body, media_type } = read(q, 500) else {
            panic!("expected complete result")
        };
        assert_eq!(media_type, q.solutions.unwrap().media_type());
        body
    };
    let first = bytes(&req);
    assert!(first.len() > 8192);
    assert_eq!(first, bytes(&req));
    assert!(matches!(read(&req, 100), Reply::OverLimit));

    req.solutions = Some(QueryResultsFormat::Xml);
    assert!(String::from_utf8(bytes(&req)).unwrap().contains("<sparql"));
    req.solutions = Some(QueryResultsFormat::Json);
    req.dataset = Some(QueryDataset {
        default: vec![],
        named: Some(vec![]),
    });
    let empty: serde_json::Value = serde_json::from_slice(&bytes(&req)).unwrap();
    assert!(empty["results"]["bindings"].as_array().unwrap().is_empty());
    req.dataset = None;
    assert_eq!(first, bytes(&req));
    store.clear().unwrap();
    let empty: serde_json::Value = serde_json::from_slice(&bytes(&req)).unwrap();
    assert!(empty["results"]["bindings"].as_array().unwrap().is_empty());
    crate::rdf_store_service::evict_graph_store(dir.path()).unwrap();
}

#[test]
fn concatenation_discards_language_after_distinct_and_before_having() {
    let store = data();
    for (group, expected) in [
        (r#""one"@en"#, "one"),
        (r#""one"@en "one"@fr "one"@en"#, "one|one"),
        (r#""one"@en "one"@en"#, "one"),
        ("", ""),
    ] {
        let req = request(&format!(
            r#"SELECT (GROUP_CONCAT(DISTINCT ?v; SEPARATOR="|") AS ?labels)
                (LANG(GROUP_CONCAT(?v)) AS ?lang)
                (COUNT(?v) AS ?__garden_active_0)
                WHERE {{ VALUES ?v {{ {group} }} }}
                HAVING (LANG(GROUP_CONCAT(DISTINCT ?v; SEPARATOR="|")) = "")"#
        ));
        let rows = bindings(&store, &req);
        assert_eq!(rows.len(), 1, "{group}");
        let row = &rows[0];
        assert_eq!(row["labels"]["value"], expected, "{group}");
        assert!(row["labels"].get("xml:lang").is_none());
        assert_eq!(row["lang"]["value"], "");
        assert_eq!(
            row["__garden_active_0"]["value"],
            group.split_whitespace().count().to_string()
        );
        assert_eq!(row.as_object().unwrap().len(), 3);
    }
    let req = request("SELECT ?g (GROUP_CONCAT(?v) AS ?labels) WHERE { GRAPH ?g { ?s <http://example/name> ?v } } GROUP BY ?g");
    let rows = bindings(&store, &req);
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|row| row["labels"].get("xml:lang").is_none()));
    assert!(rows.iter().any(|row| row["labels"]["value"] == "Cádiz"));
    assert!(rows.iter().any(|row| row["labels"]["value"] == "別"));
}

#[test]
fn direct_range_output_keeps_projection_order_language_triple_terms_and_bounds() {
    use crate::rdf_pages::Representation;
    let dir = tempfile::tempdir().unwrap();
    let store = crate::rdf_store_service::open_graph_store(dir.path()).unwrap();
    let rdf = "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>";
    SparqlEvaluator::new()
        .parse_update(&format!(
            r#"{rdf} INSERT DATA {{
        GRAPH <urn:letter> {{
            _:r rdf:subject <urn:s> ; rdf:predicate <urn:p> ; rdf:object "北,南"@zh ;
                rdf:reifies <<( <urn:s> <urn:p> "北,南"@zh )>> .
        }}
        GRAPH <urn:edition> {{ <urn:s> <urn:p> "北,南"@zh . }}
        GRAPH <urn:other> {{ <urn:s> <urn:p> "北,南"@zh . }}
    }}"#
        ))
        .unwrap()
        .on_store(&store)
        .execute()
        .unwrap();

    // One solution per query so every byte (including column order)
    // must agree with the general path, independent of plan order.
    for query in [
        "SELECT ?o ?s FROM NAMED <urn:edition> { GRAPH ?g { ?s <urn:p> ?o } }",
        "SELECT ?o ?r { GRAPH <urn:letter> { ?r rdf:reifies ?o } }",
        "SELECT ?p ?o ?r ?s ?g { GRAPH ?g { ?r rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o } }",
        "SELECT ?p ?o ?r ?s ?g { GRAPH ?g { ?r rdf:reifies <<( ?s ?p ?o )>> } }",
        "SELECT ?w ?g ?o ?r FROM NAMED <urn:letter> FROM NAMED <urn:edition> {
            GRAPH ?g { ?r rdf:reifies <<( ?s ?p ?o )>> } GRAPH ?w { ?s ?p ?o } }",
    ] {
        let mut q = request(&format!("{rdf} {query}"));
        for format in RESULT_FORMATS {
            q.solutions = Some(format);
            let (_, expected) = complete(&store, &q);
            let plan = Representation::for_select(&store, "a", &q.text, 1, format.media_type()).unwrap();
            let cols = plan.columns().expect("planned range");
            let result = |size| stream_range(&plan, cols, format, size, CancellationToken::new()).unwrap();
            let Reply::Complete { body, media_type } = result(expected.len()) else {
                panic!("no complete response for {query} {format:?}")
            };
            assert_eq!(media_type, format.media_type());
            assert_eq!(String::from_utf8(body).unwrap(), String::from_utf8(expected.clone()).unwrap(), "{query}");
            assert!(matches!(result(expected.len()-1), Reply::OverLimit));
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            assert!(stream_range(&plan, cols, format, 65536, cancelled).is_err());
        }
    }

    let both = format!("{rdf} SELECT ?w {{ GRAPH ?g {{ ?r rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o }} GRAPH ?w {{ ?s ?p ?o }} }}");
    let read =
        |text: &str| read_query(&store, "a", &request(text), 1, CancellationToken::new()).unwrap();
    assert!(matches!(read(&both), Reply::OverLimit));
    for slice in ["LIMIT 0", "LIMIT 1", "OFFSET 1", "LIMIT 1 OFFSET 1"] {
        let text = format!("{both} {slice}");
        let Reply::Complete { body, .. } = read(&text) else {
            panic!("bad slice {slice}")
        };
        let result: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            result["results"]["bindings"].as_array().unwrap().len(),
            if slice == "LIMIT 0" { 0 } else { 1 }
        );
    }
    crate::rdf_store_service::evict_graph_store(dir.path()).unwrap();
}

#[test]
fn graph_counts_and_wire_limits_obey_the_protocol_dataset() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::rdf_store_service::open_graph_store(dir.path()).unwrap();
    SparqlEvaluator::new()
        .parse_update(
            r#"INSERT DATA {
        GRAPH <urn:a> { <urn:a> <urn:p> "a", "b" }
        GRAPH <urn:b> { <urn:b> <urn:p> "c" }
        <urn:d> <urn:p> "d"
    }"#,
        )
        .unwrap()
        .on_store(&store)
        .execute()
        .unwrap();
    let mut req = request("SELECT ?g (COUNT(*) AS ?count) WHERE { GRAPH ?g { ?s ?p ?o } } GROUP BY ?g ORDER BY DESC(?count)");
    let all = bindings(&store, &req);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0]["count"]["value"], "2");
    assert_eq!(all[1]["count"]["value"], "1");
    assert!(matches!(
        answer(&store, &req, 1, 65536).unwrap(),
        Reply::OverLimit
    ));
    assert!(matches!(
        answer(&store, &req, 10, 16).unwrap(),
        Reply::OverLimit
    ));
    req.dataset = Some(QueryDataset {
        default: vec![],
        named: Some(vec![NamedNode::new("urn:b").unwrap()]),
    });
    assert_eq!(bindings(&store, &req), all[1..]);
    req.dataset = Some(QueryDataset {
        default: vec![],
        named: Some(vec![]),
    });
    assert!(bindings(&store, &req).is_empty());
    req.dataset = None;
    assert_eq!(bindings(&store, &req), all);
    // Statically and dynamically empty bags have the same aggregate.
    for pattern in [
        "VALUES ?o {}",
        "GRAPH <urn:missing> { ?s ?p ?o }",
        "FILTER(false)",
    ] {
        let q = request(&format!("SELECT (COUNT(*) AS ?n) WHERE {{ {pattern} }}"));
        let rows = bindings(&store, &q);
        assert_eq!(rows.len(), 1, "{pattern}");
        assert_eq!(rows[0]["n"]["value"], "0");
        let keyed = request(&format!(
            "SELECT ?o (COUNT(*) AS ?n) WHERE {{ {pattern} }} GROUP BY ?o"
        ));
        assert!(bindings(&store, &keyed).is_empty());
    }
    drop(store);
    crate::rdf_store_service::evict_graph_store(dir.path()).unwrap();
}

#[test]
fn an_export_never_substitutes_for_another_graph_or_a_later_revision() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::rdf_store_service::open_graph_store(dir.path()).unwrap();
    let triples: String = (0..320)
        .map(|i| format!("<urn:item{i}> <urn:p> <urn:title{i}> .\n"))
        .collect();
    let run = |text: &str| {
        SparqlEvaluator::new()
            .parse_update(text)
            .unwrap()
            .on_store(&store)
            .execute()
            .unwrap();
    };
    run(&format!(
        "INSERT DATA {{ GRAPH <urn:a> {{ {triples} }} <urn:x> <urn:p> <urn:default> }}"
    ));
    let name = GraphName::NamedNode(NamedNode::new("urn:a").unwrap());
    let read = |graph: &GraphName, format, cap| {
        read_graph(
            &store,
            "books",
            graph,
            Some(format),
            cap,
            CancellationToken::new(),
        )
        .unwrap()
    };
    let get = |graph: &GraphName, format| {
        let Reply::Complete { media_type, body } = read(graph, format, 500) else {
            panic!("expected complete export")
        };
        assert_eq!(media_type, format.media_type());
        String::from_utf8(body).unwrap()
    };
    let nt = RdfFormat::NTriples;
    let first = get(&name, nt);
    assert!(first.len() > 8192 && first.lines().count() == 320);
    assert_eq!(first, get(&name, nt));
    assert!(matches!(read(&name, nt, 10), Reply::OverLimit));
    assert!(matches!(
        read_graph(&store, "books", &name, None, 500, CancellationToken::new()).unwrap(),
        Reply::NotAcceptable
    ));
    assert!(get(&GraphName::DefaultGraph, nt).contains("<urn:default>"));
    assert!(get(&name, RdfFormat::RdfXml).contains("rdf:RDF"));
    let other = GraphName::NamedNode(NamedNode::new("urn:b").unwrap());
    assert!(matches!(read(&other, nt, 500), Reply::Absent));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(read_graph(&store, "books", &name, Some(nt), 500, cancelled).is_err());
    run("CLEAR GRAPH <urn:a>");
    assert!(get(&name, nt).is_empty());
    run("DROP GRAPH <urn:a>");
    assert!(matches!(read(&name, nt, 500), Reply::Absent));
    run("INSERT DATA { GRAPH <urn:a> { <urn:y> <urn:z> <urn:new> } }");
    assert_eq!(get(&name, nt), "<urn:y> <urn:z> <urn:new> .\n");
    crate::rdf_store_service::evict_graph_store(dir.path()).unwrap();
}

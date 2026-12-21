use super::*;
use crate::rdf_query_service::dump_rdf_from_store;
use crate::rdf_store_service::evict_graph_store;
use oxigraph::{sparql::SparqlEvaluator, store::Store};

fn request(name: &str) -> RdfDumpInput {
    RdfDumpInput {
        graph_id: "study".into(),
        format: "application/n-triples".into(),
        source_graph_iri: Some(name.to_owned()),
    }
}

fn write(store: &Store, text: &str) {
    SparqlEvaluator::new()
        .parse_update(text)
        .unwrap()
        .on_store(store)
        .execute()
        .unwrap();
}

#[test]
fn rejects_ambiguous_or_unbounded_sets_before_opening() {
    let request = request("urn:a");
    let empty = json!({"alsoGraphIris":[]});
    assert_eq!(selection(&request, &empty).unwrap().names.len(), 1);
    let good = json!({"alsoGraphIris":(1..16).map(|i|format!("urn:{i}")).collect::<Vec<_>>()});
    assert_eq!(selection(&request, &good).unwrap().names.len(), 16);
    for args in [
        json!({}),
        json!({"alsoGraphIris":null}),
        json!({"alsoGraphIris":"urn:b"}),
        json!({"alsoGraphIris":[3]}),
        json!({"alsoGraphIris":["../relative"]}),
        json!({"alsoGraphIris":["urn:a"]}),
        json!({"alsoGraphIris":["urn:b","urn:b"]}),
        json!({"alsoGraphIris":["urn:with a space"]}),
        json!({"alsoGraphIris":["urn:".to_owned()+&"x".repeat(MAX_IRI)]}),
        json!({"alsoGraphIris":(0..16).map(|i|format!("urn:{i}")).collect::<Vec<_>>()}),
        json!({"alsoGraphIris":[],"ifGraphSetTag":"old"}),
        json!({"alsoGraphIris":[],"ifGraphSetTag":false}),
        json!({"alsoGraphIris":[],"ifGraphSetTag":"F".repeat(64)}),
    ] {
        assert!(selection(&request, &args).is_err());
    }
    let mut missing = request;
    missing.format = "trig".into();
    assert!(selection(&missing, &empty).is_err());
    missing.format = "nt".into();
    missing.source_graph_iri = None;
    assert!(selection(&missing, &empty).is_err());
}

#[test]
fn one_snapshot_even_if_every_graph_changes_and_an_empty_one_fills() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    write(
        &store,
        r#"INSERT DATA {
        <urn:d> <urn:p> "default" .
        GRAPH <urn:a> { <urn:1> <urn:p> "Old\nstage"@en . _:r <urn:at> "京" . }
        GRAPH <urn:b> { <urn:1> <urn:p> "Old speech" . }
        GRAPH <urn:private> { <urn:s> <urn:p> "unrequested" . }
    }; CREATE GRAPH <urn:empty>"#,
    );
    let req = request("urn:b");
    let args = json!({"alsoGraphIris":["urn:empty", "urn:a","urn:absent"]});
    let selected = selection(&req, &args).unwrap();
    let before = store.named_graph_snapshot().unwrap();
    let expected = groups(&before, "study", &selected, MAX_NT).unwrap();
    let rows = expected["graphs"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for ((row, iri), count) in rows.iter().zip(&selected.names).zip([1, 0, 2, 0]) {
        let reference = dump_rdf_from_store(&store, "nt", Some(iri.as_str()), None).unwrap();
        assert_eq!(row["data"], reference.data);
        assert_eq!(row["sourceGraphIri"], iri.as_str());
        assert_eq!(row["tripleCount"], count);
    }
    assert!(!expected.to_string().contains("unrequested"));
    assert!(!expected.to_string().contains("default"));
    let size = rows
        .iter()
        .map(|r| r["data"].as_str().unwrap().len())
        .sum::<usize>();
    assert_eq!(groups(&before, "study", &selected, size).unwrap(), expected);
    assert_eq!(
        groups(&before, "study", &selected, size - 1).unwrap(),
        split()
    );

    let again =
        json!({"alsoGraphIris":args["alsoGraphIris"],"ifGraphSetTag":expected["graphSetTag"]});
    let cached = selection(&req, &again).unwrap();
    let unchanged = json!({"unchanged":true,"graphSetTag":expected["graphSetTag"]});
    assert_eq!(
        groups(&before, "study", &cached, MAX_NT).unwrap(),
        unchanged
    );
    assert_ne!(
        groups(&before, "other", &cached, MAX_NT).unwrap(),
        unchanged
    );
    let reorder = json!({"alsoGraphIris":["urn:absent","urn:a","urn:empty"],"ifGraphSetTag":expected["graphSetTag"]});
    let swapped = selection(&req, &reorder).unwrap();
    assert_ne!(
        groups(&before, "study", &swapped, MAX_NT).unwrap(),
        unchanged
    );
    write(
        &store,
        r#"INSERT DATA { GRAPH <urn:other> { <urn:w> <urn:p> "else" . } }"#,
    );
    assert_eq!(
        groups(
            &store.named_graph_snapshot().unwrap(),
            "study",
            &cached,
            MAX_NT
        )
        .unwrap(),
        unchanged
    );
    write(
        &store,
        r#"CLEAR GRAPH <urn:b>; CLEAR GRAPH <urn:a>;
          INSERT DATA { GRAPH <urn:empty> { <urn:s> <urn:p> "Filled" . } }"#,
    );
    assert_eq!(
        groups(&before, "study", &selected, MAX_NT).unwrap(),
        expected
    );
    let actual = groups(
        &store.named_graph_snapshot().unwrap(),
        "study",
        &cached,
        MAX_NT,
    )
    .unwrap();
    assert_ne!(actual["graphSetTag"], expected["graphSetTag"]);
    assert_eq!(actual["graphs"][0]["tripleCount"], 0);
    assert_eq!(actual["graphs"][1]["tripleCount"], 1);
    assert_eq!(actual["graphs"][2]["tripleCount"], 0);
    drop(before);
    drop(store);
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn budget_covers_all_members_and_a_valid_empty_set_has_a_validator() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    let req = request("urn:x");
    let args = json!({"alsoGraphIris":["urn:y"]});
    let selected = selection(&req, &args).unwrap();
    let empty = groups(
        &store.named_graph_snapshot().unwrap(),
        "study",
        &selected,
        0,
    )
    .unwrap();
    assert!(empty["graphSetTag"].as_str().is_some_and(|s| s.len() == 64));
    assert_eq!(empty["graphs"][0]["data"], "");
    assert_eq!(empty["graphs"][1]["data"], "");
    let triple = r#"<urn:i> <urn:p> "witness" ."#;
    write(
        &store,
        &format!("INSERT DATA {{ GRAPH <urn:x> {{ {triple} }} GRAPH <urn:y> {{ {triple} }} }}"),
    );
    let count = dump_rdf_from_store(&store, "nt", Some("urn:x"), None)
        .unwrap()
        .data
        .len();
    let view = store.named_graph_snapshot().unwrap();
    assert_eq!(groups(&view, "study", &selected, count).unwrap(), split());
    let exact = groups(&view, "study", &selected, count * 2).unwrap();
    assert_eq!(exact["graphs"][0]["data"], exact["graphs"][1]["data"]);
    assert_eq!(exact["graphs"][1]["tripleCount"], 1);
    drop(view);
    drop(store);
    evict_graph_store(dir.path()).unwrap();
}

#[test]
fn even_an_unmarked_native_write_forces_fresh_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    let req = request("urn:a");
    let args = json!({"alsoGraphIris":["urn:b"]});
    let selection = selection(&req, &args).unwrap();
    let observe = || recent::Key::observe(&store, "study", &selection).unwrap();
    let cached = groups(
        &store.named_graph_snapshot().unwrap(),
        "study",
        &selection,
        MAX_NT,
    )
    .unwrap();
    let old = cached["graphSetTag"].as_str().unwrap();
    let read = observe();
    // A write can race a slow materialization even if no Garden-level
    // generation moved. An old publisher cannot bless the new version.
    write(
        &store,
        r#"INSERT DATA { GRAPH <urn:a> { <urn:x> <urn:p> 1 } }"#,
    );
    read.publish(&store, old);
    assert!(!observe().confirms(&store, old));
    let current = groups(
        &store.named_graph_snapshot().unwrap(),
        "study",
        &selection,
        MAX_NT,
    )
    .unwrap();
    let tag = current["graphSetTag"].as_str().unwrap();
    assert_ne!(tag, old);
    observe().publish(&store, tag);
    let previous = observe();
    write(&store, "CLEAR GRAPH <urn:a>");
    assert!(!previous.confirms(&store, tag));
    assert!(!observe().confirms(&store, tag));
    assert!(recent::Key::observe(&store, &"g".repeat(4097), &selection).is_none());
    assert!(recent::Key::observe(&Store::new().unwrap(), "study", &selection).is_none());
    drop(store);
    evict_graph_store(dir.path()).unwrap();
}

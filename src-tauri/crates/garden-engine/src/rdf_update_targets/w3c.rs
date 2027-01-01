//! Offline fixtures prepared by scripts/check-sparql-updates.py.
//! No server, user profile or production store is involved.
use super::*;
use crate::{
    rdf_query_service::execute_prepared_update,
    rdf_store_service::{evict_graph_store, open_graph_store},
};
use oxigraph::{io::RdfFormat, store::Store};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, path::Path};

#[derive(Deserialize)]
struct Fixture {
    cases: BTreeMap<String, Case>,
    syntax: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Case {
    update: String,
    before: Dataset,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
struct Dataset {
    data: String,
    names: Vec<String>,
}

fn snapshot(store: &Store) -> Dataset {
    let mut names = store
        .named_graphs()
        .map(|result| match result.unwrap() {
            oxigraph::model::NamedOrBlankNode::NamedNode(iri) => iri.into_string(),
            _ => panic!("fixture graph names are IRIs"),
        })
        .collect::<Vec<_>>();
    names.sort();
    // Neither iteration order nor statement order is part of the contract.
    let dump = store.dump_to_writer(RdfFormat::NQuads, Vec::new()).unwrap();
    let dump = String::from_utf8(dump).unwrap();
    let mut lines = dump.lines().collect::<Vec<_>>();
    lines.sort_unstable();
    Dataset {
        data: lines.join("\n"),
        names,
    }
}

fn run(before: &Dataset, update: Option<Update>) -> Dataset {
    let dir = tempfile::tempdir().unwrap();
    let store = open_graph_store(dir.path()).unwrap();
    for name in &before.names {
        store
            .insert_named_graph(&NamedNode::new(name.clone()).unwrap())
            .unwrap();
    }
    store
        .load_from_slice(RdfFormat::NQuads, before.data.as_bytes())
        .unwrap();
    if let Some(update) = update {
        execute_prepared_update(&store, update).unwrap();
    }
    let expected = snapshot(&store);
    drop(store);
    evict_graph_store(dir.path()).unwrap();
    let reopened = open_graph_store(dir.path()).unwrap();
    assert_eq!(snapshot(&reopened), expected);
    drop(reopened);
    evict_graph_store(dir.path()).unwrap();
    expected
}

#[test]
#[ignore = "Uses local W3C fixtures from scripts/check-sparql-updates.py"]
fn published_update_results() {
    let root = std::env::var_os("GARDEN_W3C_FIXTURE").expect("missing W3C input directory");
    let root = Path::new(&root);
    let source = File::open(root.join("updates.json")).unwrap();
    let fixture: Fixture = serde_json::from_reader(source).unwrap();
    assert_eq!(fixture.cases.len(), 92);
    assert_eq!(fixture.syntax.len(), 8);
    let mut cases = BTreeMap::new();
    for (key, case) in fixture.cases {
        let raw = SparqlParser::new().parse_update(&case.update).unwrap();
        assert!(!raw
            .operations
            .iter()
            .any(|op| matches!(op, Op::Load { .. })));
        assert!(!case.update.to_ascii_uppercase().contains("SERVICE"));
        let engine = run(&case.before, Some(raw.clone()));
        let prepared = prepare("w3c", &case.update);
        let policy = match &prepared {
            Err(error) => {
                assert!(format!("{error:?}").contains("authority mode"));
                "refuse"
            }
            Ok(update)
                if matches!(
                    raw.operations.as_slice(),
                    [Op::InsertData { .. } | Op::DeleteData { .. }]
                ) && update.operations != raw.operations =>
            {
                "route"
            }
            Ok(_) => "ordinary",
        };
        let garden = run(&case.before, prepared.ok());
        cases.insert(
            key,
            serde_json::json!({"engine": engine, "policy": policy, "garden": garden}),
        );
    }
    let syntax = fixture
        .syntax
        .into_iter()
        .map(|(key, text)| (key, SparqlParser::new().parse_update(&text).is_err()))
        .collect::<BTreeMap<_, _>>();
    let file = File::create_new(root.join("updates-out.json")).unwrap();
    serde_json::to_writer(file, &serde_json::json!({"cases": cases, "syntax": syntax})).unwrap();
}

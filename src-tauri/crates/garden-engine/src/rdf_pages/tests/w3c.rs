//! Input and published results are selected by scripts/w3c-rdf-pages.py.
//! Use a real, fresh, on-disk store per manifest entry. Nothing is loaded
//! into a running Garden. The driver checks results against the manifest.

use super::*;
use oxigraph::io::RdfFormat;
use std::fs::File;
use std::path::Path;

#[derive(serde::Deserialize)]
struct Case {
    name: String,
    query: String,
    data: String,
}

fn check(case: &Case) -> Result<serde_json::Value, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let store = open_graph_store(dir.path())?;
    let run = || {
        store
            .load_from_slice(RdfFormat::NQuads, case.data.as_bytes())
            .map_err(|e| e.to_string())?;
        let rev = revision(&store, false).ok_or("missing revision")?;
        let plan = match plan::plan(&case.query) {
            Some(Plan::Scan(_)) => "scan",
            Some(Plan::CompleteOnly) => "complete",
            Some(Plan::Counts) => "counts",
            None => "evaluator",
        };
        let mut answers = Vec::new();
        for mode in [Mode::Off, Mode::Local] {
            let cancel = CancellationToken::new();
            let result = request(&store, &rev, &case.query, 0, 10_000, &cancel).evaluate(
                || {
                    execute_sparql_query_capped_with_control(
                        &store,
                        &case.query,
                        10_000,
                        0,
                        cancel.clone(),
                        &[],
                    )
                },
                &Cache::default(),
                mode,
            )?;
            if result.truncated {
                return Err("truncated test answer".into());
            }
            answers.push(result);
        }
        Ok(serde_json::json!({"plan":plan,"answers":answers}))
    };
    let answer = run();
    evict_graph_store(dir.path())?;
    answer
}

#[test]
#[ignore = "Requires the local W3C manifest fixture prepared by scripts/w3c-rdf-pages.py"]
fn published_query_results() {
    let root = std::env::var_os("GARDEN_W3C_FIXTURE").expect("missing W3C input directory");
    let source = File::open(Path::new(&root).join("queries.json")).unwrap();
    let tests: Vec<Case> = serde_json::from_reader(source).unwrap();
    assert!(!tests.is_empty());
    let mut results = BTreeMap::new();
    for case in tests {
        let answer = check(&case).unwrap_or_else(|error| serde_json::json!({"error":error}));
        assert!(results.insert(case.name, answer).is_none());
    }
    let file = File::create_new(Path::new(&root).join("answers.json")).unwrap();
    serde_json::to_writer(file, &results).unwrap();
}

/// Parse only. Includes negative tests, SERVICE syntax, update grammar,
/// and relative IRIs. No data, remote requests or update execution.
#[test]
#[ignore = "Requires the local W3C grammar cases from scripts/w3c-rdf-pages.py"]
fn published_syntax() {
    #[derive(serde::Deserialize)]
    struct Syntax {
        name: String,
        base: String,
        text: String,
        update: bool,
    }
    let root = std::env::var_os("GARDEN_W3C_FIXTURE").expect("missing W3C input directory");
    let source = File::open(Path::new(&root).join("syntax.json")).unwrap();
    let tests: Vec<Syntax> = serde_json::from_reader(source).unwrap();
    let mut results = BTreeMap::new();
    for case in tests {
        let parser = spargebra::SparqlParser::new()
            .with_base_iri(case.base)
            .unwrap();
        let parsed = if case.update {
            parser.parse_update(&case.text).is_ok()
        } else {
            parser.parse_query(&case.text).is_ok()
        };
        assert!(results.insert(case.name, parsed).is_none());
    }
    let output = File::create_new(Path::new(&root).join("parsed.json")).unwrap();
    serde_json::to_writer(output, &results).unwrap();
}

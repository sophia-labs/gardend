use super::*;
use oxigraph::sparql::{QueryEvaluationError, QuerySolutionIter};

fn round_trip(index: &Index, query: &str, len: u32) {
    let complete = answer(index, query);
    let pages = index.pages(query).unwrap();
    assert_eq!(pages.total(), Some(len));
    assert_eq!(pages.length(), (len as usize).div_ceil(100).max(1));
    assert!(pages.page(pages.length()).is_err());
    assert!(pages.page(usize::MAX).is_err());
    for i in (0..pages.length()).rev() {
        let page: Value = serde_json::from_str(&pages.page(i).unwrap()).unwrap();
        let mut expected = complete.clone();
        let bindings = expected["results"]["bindings"].as_array_mut().unwrap();
        bindings.truncate((i + 1) * 100);
        bindings.drain(..i * 100);
        assert_eq!(page, expected, "page {i} of {len}");
    }
}

fn query(count: usize) -> String {
    let values = (0..count)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"SELECT ?n ?missing (IF(?n=100, "Карл,{{\"東京\"}}]}}}}\n", "Ω") AS ?label)
        WHERE {{ VALUES ?n {{ {values} }} }} ORDER BY ?n"#
    )
}

#[test]
fn boundaries_escapes_unbound_columns_and_nested_triples_are_preserved() {
    let index = Index::new(DATA).unwrap();
    for n in [0, 1, 99, 100, 101, 199, 200, 201, 322] {
        round_trip(&index, &query(n), n as u32);
    }
    let quoted = r#"_:r <urn:claims> <<( _:speaker <urn:says> "مسرح"@ar--rtl )>> <urn:g> ."#;
    let index = Index::new(quoted).unwrap();
    let values = "1 ".repeat(230);
    round_trip(
        &index,
        &format!("SELECT ?o {{ GRAPH ?g {{ ?s ?p ?o }} VALUES ?v {{ {values} }} }}"),
        230,
    );
    round_trip(
        &index,
        &format!("SELECT * {{ VALUES ?v {{ {} }} }}", "UNDEF ".repeat(234)),
        234,
    );
}

#[test]
fn a_return_visit_keeps_the_same_uuid_and_boolean_answers_have_no_count() {
    let index = Index::new(DATA).unwrap();
    let pages = index
        .pages(&format!(
            "SELECT (UUID() AS ?id) {{ VALUES ?v {{ {} }} }}",
            "1 ".repeat(201)
        ))
        .unwrap();
    let first = pages.page(0).unwrap();
    assert_ne!(pages.page(1).unwrap(), first);
    assert_eq!(pages.page(0).unwrap(), first);
    drop(index);
    assert_eq!(pages.page(0).unwrap(), first);
    assert_eq!(pages.total(), Some(201));
    let index = Index::new(DATA).unwrap();
    for text in ["ASK {}", "ASK { FILTER(false) }"] {
        let pages = index.pages(text).unwrap();
        assert_eq!(pages.total(), None);
        assert_eq!(pages.length(), 1);
        assert_eq!(pages.page(0).unwrap(), index.query(text).unwrap());
        assert!(pages.page(1).is_err());
    }
    assert!(index.pages("DROP ALL").is_err());
}

#[test]
fn exact_budget_or_first_page_and_exact_total_or_error() {
    let index = Index::new(DATA).unwrap();
    let text = query(235);
    let json = index.query(&text).unwrap();
    let first = index.pages(&text).unwrap().page(0).unwrap();
    let collect = |cap| Pages::from_result(index.evaluate(&text).unwrap(), cap);
    assert_eq!(collect(json.len()).unwrap().length(), 3);
    assert!(collect(first.len() - 1).is_err());
    for cap in [
        first.len(),
        first.len() + 20,
        json.len() - 3,
        json.len() - 2,
        json.len() - 1,
    ] {
        let pages = collect(cap).unwrap();
        assert_eq!(pages.length(), 1);
        assert_eq!(pages.total(), Some(235));
        assert_eq!(pages.page(0).unwrap(), first);
        assert!(pages.page(1).is_err());
    }
    // A late error must invalidate an answer even after retention stopped.
    let QueryResults::Solutions(rows) = index.evaluate(&text).unwrap() else {
        unreachable!()
    };
    let late = QueryEvaluationError::Unexpected(io::Error::other("late failure").into());
    let faulty = QuerySolutionIter::new(rows.variables().to_vec().into(), rows.chain([Err(late)]));
    let answer = Pages::from_result(faulty.into(), first.len());
    assert!(answer.err().unwrap().contains("late failure"));
}

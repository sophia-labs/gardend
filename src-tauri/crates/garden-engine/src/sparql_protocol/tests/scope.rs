//! W3C optional-filter/expr-5.rq and controls for the group boundary.
//! Independent named graphs make a value leaking from the outside visible.
use super::*;

fn check(store: &Store) {
    SparqlEvaluator::new()
        .parse_update(
            r#"INSERT DATA {
            GRAPH <urn:catalogue> {
              <urn:a> <urn:title> "I" . <urn:b> <urn:title> "II" . <urn:c> <urn:title> "III"
            }
            GRAPH <urn:offers> { <urn:a> <urn:price> 10 . <urn:b> <urn:price> 20 }
        }"#,
        )
        .unwrap()
        .on_store(store)
        .execute()
        .unwrap();

    // ?title is in scope for the condition of the left join. The inner
    // group, even when it is the only child, must evaluate independently.
    let offers = "GRAPH <urn:offers> { ?s <urn:price> ?price }";
    let two = r#"FILTER (?title = "II")"#;
    let unbound = "FILTER (!BOUND(?title))";
    let low = "FILTER (?price < 15)";
    let neither = [None, None, None];
    let a = [Some("10"), None, None];
    let b = [None, Some("20"), None];
    let both = [Some("10"), Some("20"), None];
    for (group, expected) in [
        (format!("{offers} {two}"), b),
        (format!("{{ {offers} {two} }}"), neither),
        (format!("{{ {{ {offers} {two} }} }}"), neither),
        (format!("{{ {offers} }} {two}"), b),
        (format!("{offers} {unbound}"), neither),
        (format!("{{ {offers} {unbound} }}"), both),
        (format!("{{ {offers} {unbound} }} {two}"), b),
        (format!("{{ {offers} {unbound} }} {two} {low}"), neither),
        (format!("{two} {{ {offers} {unbound} }}"), b),
        (format!("{{ {offers} {low} }}"), a),
        (format!("{{ {offers} {two} }} VALUES ?v {{ 1 }}"), neither),
        (format!("VALUES ?v {{ 1 }} {{ {offers} {two} }}"), neither),
        (format!("{{ {offers} {two} }} BIND(1 AS ?v)"), neither),
        (
            format!("SELECT ?s ?price WHERE {{ {offers} {two} }}"),
            neither,
        ),
        (
            format!("{{ {offers} {two} }} UNION {{ {offers} {low} }}"),
            a,
        ),
    ] {
        let text = format!(
            "SELECT ?title ?price WHERE {{
                GRAPH <urn:catalogue> {{ ?s <urn:title> ?title }}
                OPTIONAL {{ {group} }}
            }} ORDER BY ?title"
        );
        let parsed = spargebra::SparqlParser::new().parse_query(&text).unwrap();
        let printed = parsed.to_string();
        assert_eq!(
            spargebra::SparqlParser::new()
                .parse_query(&printed)
                .unwrap(),
            parsed,
            "{text} printed as {printed}"
        );
        for query in [text, printed] {
            let rows = bindings(store, &request(&query));
            assert_eq!(rows.len(), 3, "{query}");
            for ((row, title), price) in rows.iter().zip(["I", "II", "III"]).zip(expected) {
                assert_eq!(row["title"]["value"], title, "{query}");
                assert_eq!(
                    row.get("price").map(|p| p["value"].as_str().unwrap()),
                    price,
                    "{query} for {title}: {row}"
                );
            }
        }
    }
}

#[test]
fn optional_lifts_only_its_own_filters_even_after_printing() {
    check(&Store::new().unwrap());
    let dir = tempfile::tempdir().unwrap();
    check(&crate::rdf_store_service::open_graph_store(dir.path()).unwrap());
}

use crate::app_runtime::AppHandle;
use crate::{
    app_error::{AppError, AppResult},
    document_service::read_graph_document_summaries,
    graph_rdf_terms::{rdf_count_literal, rdf_friendly_label, rdf_node_kind, rdf_term_lexical},
    graph_service::read_graph_record,
    paths::existing_graph_dir,
    rdf_service::SparqlInput,
    sparql_admission::{count_workspace_resources, run_workspace_query},
};
use std::collections::{BTreeMap, BTreeSet};

mod connected;

pub(super) use crate::graph_catalog_projection::{
    hosted_graph_entries_service, hosted_graph_entry_from_record,
};

pub(super) async fn hosted_workspace_summary(
    app: AppHandle,
    graph_id: &str,
) -> AppResult<serde_json::Value> {
    let (_, graph) = read_graph_record(&app, graph_id)?;
    let (node_count, edge_count) =
        count_workspace_resources(app.clone(), graph_id.to_string()).await?;
    // The inventory rechecks trash and tombstones on every walk. Reuse
    // unchanged manifest summaries and never hydrate document histories.
    let graph_dir = existing_graph_dir(&app, graph_id).map_err(AppError::storage)?;
    let documents = tokio::task::spawn_blocking(move || read_graph_document_summaries(&graph_dir))
        .await
        .map_err(|error| AppError::internal(format!("read workspace inventory: {error}")))?
        .map_err(AppError::storage)?;
    let last_updated_at = documents
        .first()
        .map(|document| document.updated_at.clone())
        .unwrap_or(graph.updated_at);
    Ok(serde_json::json!({
        "graph_id": graph_id,
        "node_count": node_count,
        "edge_count": edge_count,
        "document_count": documents.len(),
        "last_updated_at": last_updated_at,
    }))
}

pub(super) async fn hosted_workspace_properties(
    app: AppHandle,
    graph_id: &str,
) -> AppResult<serde_json::Value> {
    read_graph_record(&app, graph_id)?;
    let result = run_workspace_query(
        app,
        SparqlInput {
            graph_id: graph_id.to_string(),
            query: r#"
SELECT ?p (COUNT(*) AS ?count) (COUNT(DISTINCT ?s) AS ?distinct_subjects) (COUNT(DISTINCT ?o) AS ?distinct_objects)
WHERE { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }
GROUP BY ?p
ORDER BY DESC(?count) ?p
"#
            .to_string(),
        },
    )
    .await?;
    let properties = result
        .rows
        .iter()
        .filter_map(|row| {
            let iri = rdf_term_lexical(row.get("p")?)?;
            let label = rdf_friendly_label(&iri);
            Some(serde_json::json!({
                "iri": iri,
                "label": label,
                "count": rdf_count_literal(row.get("count")).unwrap_or(0),
                "distinct_subjects": rdf_count_literal(row.get("distinct_subjects")).unwrap_or(0),
                "distinct_objects": rdf_count_literal(row.get("distinct_objects")).unwrap_or(0),
            }))
        })
        .collect::<Vec<_>>();
    let mut response = serde_json::json!({
        "graph_id": graph_id,
        "properties": properties,
    });
    if result.truncated {
        response["truncated"] = true.into();
    }
    Ok(response)
}

pub(super) async fn hosted_workspace_viz(
    app: AppHandle,
    graph_id: &str,
    limit_nodes: Option<usize>,
    edge_limit: usize,
    sample_connected: bool,
) -> AppResult<serde_json::Value> {
    read_graph_record(&app, graph_id)?;
    let result = run_workspace_query(
        app,
        SparqlInput {
            graph_id: graph_id.to_string(),
            query: format!(
                r#"
SELECT ?s ?p ?o
WHERE {{
  {{ ?s ?p ?o }} UNION {{ GRAPH ?g {{ ?s ?p ?o }} }}
  FILTER(isIRI(?s))
  FILTER(isIRI(?o))
}}
LIMIT {edge_limit}
"#
            ),
        },
    )
    .await?;
    let mut node_degrees: BTreeMap<String, usize> = BTreeMap::new();
    let mut candidates = Vec::new();

    for row in &result.rows {
        let Some(source) = row.get("s").and_then(rdf_term_lexical) else {
            continue;
        };
        let Some(target) = row.get("o").and_then(rdf_term_lexical) else {
            continue;
        };
        let Some(predicate) = row.get("p").and_then(rdf_term_lexical) else {
            continue;
        };
        node_degrees.entry(source.clone()).or_default();
        node_degrees.entry(target.clone()).or_default();
        candidates.push((source, target, predicate));
    }

    // Keep lexical trimming as the default. Sampling is limited to these
    // admitted rows. Both paths derive stats from the retained edges below.
    if let Some(limit) = limit_nodes.filter(|limit| *limit > 0) {
        if sample_connected && node_degrees.len() > limit {
            let selected = connected::select_nodes(&candidates, limit);
            node_degrees.retain(|iri, _| selected.contains(iri.as_str()));
        } else {
            while node_degrees.len() > limit {
                node_degrees.pop_last();
            }
        }
    }
    let mut predicate_iris = BTreeSet::new();
    let mut edges = Vec::new();
    for (source, target, predicate) in candidates {
        if !node_degrees.contains_key(&source) || !node_degrees.contains_key(&target) {
            continue;
        }
        *node_degrees.get_mut(&source).expect("included source") += 1;
        *node_degrees.get_mut(&target).expect("included target") += 1;
        predicate_iris.insert(predicate.clone());
        let predicate_label = rdf_friendly_label(&predicate);
        edges.push(serde_json::json!({
            "id": format!("edge:{}", edges.len()),
            "source": source,
            "target": target,
            "predicate": predicate,
            "label": predicate_label,
            "weight": null,
        }));
    }

    let max_degree = node_degrees.values().copied().max().unwrap_or(0);
    let nodes = node_degrees
        .iter()
        .map(|(iri, degree)| {
            let importance = if max_degree > 0 {
                Some((*degree as f64 / max_degree as f64 * 1000.0).round() / 1000.0)
            } else {
                None
            };
            serde_json::json!({
                "id": iri,
                "iri": iri,
                "types": [],
                "label": rdf_friendly_label(iri),
                "kind": rdf_node_kind(iri),
                "degree": degree,
                "importance": importance,
            })
        })
        .collect::<Vec<_>>();

    Ok(serde_json::json!({
        "graph_id": graph_id,
        "nodes": nodes,
        "edges": edges,
        "stats": {
            "node_count": nodes.len(),
            "edge_count": edges.len(),
            "distinct_predicates": predicate_iris.len(),
        },
    }))
}

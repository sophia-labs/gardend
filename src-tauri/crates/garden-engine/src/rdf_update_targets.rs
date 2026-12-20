//! Resolve a user update before selecting its destination. Prefixes, BASE,
//! comments and literal text are the parser's responsibility. Garden only
//! supplies a destination for a single graph-less DATA operation. Internal
//! projection writers keep their own authority and do not call this module.

use crate::{
    app_error::{AppError, AppResult},
    rdf_authority::{
        is_reserved_rdf_graph_iri, user_rdf_graph_iri, validate_sparql_update_authority,
    },
};
use spargebra::{
    algebra::GraphTarget,
    term::{GraphName, GraphNamePattern, NamedNode},
    GraphUpdateOperation as Op, SparqlParser, Update,
};
use std::collections::BTreeSet;

fn user_data_graph(graph_id: &str) -> Result<GraphName, String> {
    NamedNode::new(user_rdf_graph_iri(graph_id))
        .map(GraphName::NamedNode)
        .map_err(|e| format!("invalid user RDF graph IRI: {e}"))
}

/// An explicit graph on even one quad keeps the entire operation as sent.
/// This also leaves mixed or multi-operation requests alone.
fn route_data(graph_id: &str, parsed: &mut Update) -> Result<bool, String> {
    fn route<T>(
        graph_id: &str,
        data: &mut [T],
        name: impl Fn(&mut T) -> &mut GraphName,
    ) -> Result<bool, String> {
        if data.is_empty()
            || !data
                .iter_mut()
                .all(|q| matches!(name(q), GraphName::DefaultGraph))
        {
            return Ok(false);
        }
        let target = user_data_graph(graph_id)?;
        for quad in data {
            *name(quad) = target.clone();
        }
        Ok(true)
    }
    match parsed.operations.as_mut_slice() {
        [Op::InsertData { data }] => route(graph_id, data, |q| &mut q.graph_name),
        [Op::DeleteData { data }] => route(graph_id, data, |q| &mut q.graph_name),
        _ => Ok(false),
    }
}

fn validate_targets(graph_id: &str, update: &Update) -> Result<(), String> {
    let mut names = BTreeSet::new();
    fn explicit(g: &GraphNamePattern) -> Result<Option<&NamedNode>, String> {
        match g {
            GraphNamePattern::NamedNode(node) => Ok(Some(node)),
            GraphNamePattern::DefaultGraph => Ok(None),
            GraphNamePattern::Variable(_) => Err(
                "SPARQL updates with variable GRAPH/WITH targets are not allowed \
                 in local RDF authority mode"
                    .to_owned(),
            ),
        }
    }
    for op in &update.operations {
        match op {
            Op::InsertData { data } => {
                for q in data {
                    if let GraphName::NamedNode(node) = &q.graph_name {
                        names.insert(node);
                    }
                }
            }
            Op::DeleteData { data } => {
                for q in data {
                    if let GraphName::NamedNode(node) = &q.graph_name {
                        names.insert(node);
                    }
                }
            }
            Op::DeleteInsert { delete, insert, .. } => {
                for name in delete
                    .iter()
                    .map(|q| &q.graph_name)
                    .chain(insert.iter().map(|q| &q.graph_name))
                {
                    if let Some(node) = explicit(name)? {
                        names.insert(node);
                    }
                }
            }
            Op::Clear { graph, .. } | Op::Drop { graph, .. } => match graph {
                GraphTarget::NamedNode(node) => {
                    names.insert(node);
                }
                GraphTarget::DefaultGraph => {}
                GraphTarget::NamedGraphs | GraphTarget::AllGraphs => {
                    return Err(
                        "clearing every named graph is not allowed in local RDF authority mode"
                            .into(),
                    );
                }
            },
            Op::Create { graph, .. } => {
                names.insert(graph);
            }
            Op::Load { destination, .. } => {
                if let GraphName::NamedNode(node) = destination {
                    names.insert(node);
                }
            }
        }
    }
    if names
        .iter()
        .any(|iri| is_reserved_rdf_graph_iri(graph_id, iri.as_str()))
    {
        return Err("SPARQL update targets a reserved local RDF authority graph".to_owned());
    }
    Ok(())
}

/// Check the existing policy and the fully resolved destinations. Execute
/// that exact AST, so no other parse can change the authorized graph.
pub(super) fn prepare(graph_id: &str, text: &str) -> AppResult<Update> {
    validate_sparql_update_authority(graph_id, text).map_err(AppError::validation)?;
    let mut parsed = SparqlParser::new()
        .parse_update(text)
        .map_err(|error| AppError::rdf(format!("parse SPARQL update: {error}")))?;
    route_data(graph_id, &mut parsed).map_err(AppError::validation)?;
    validate_targets(graph_id, &parsed).map_err(AppError::validation)?;
    Ok(parsed)
}

/// Text form for callers that inspect both the original and routed write.
/// Preserve the source prelude and spelling where possible. Even an empty
/// explicit GRAPH inside a DATA block must not create nested GRAPH syntax.
pub fn default_data_into_user_rdf_graph(graph_id: &str, update: &str) -> String {
    let Ok(mut parsed) = SparqlParser::new().parse_update(update) else {
        return update.to_owned();
    };
    if route_data(graph_id, &mut parsed) != Ok(true) {
        return update.to_owned();
    }
    if let (Some(open), Some(close)) = (update.find('{'), update.rfind('}')) {
        if open < close {
            let graph = user_rdf_graph_iri(graph_id);
            let text = format!(
                "{} GRAPH <{graph}> {{\n{}\n}} {}",
                &update[..=open],
                &update[open + 1..close],
                &update[close..]
            );
            if SparqlParser::new()
                .parse_update(&text)
                .is_ok_and(|actual| actual == parsed)
            {
                return text;
            }
        }
    }
    parsed.to_string()
}

#[cfg(test)]
mod w3c;

#[cfg(test)]
mod tests;

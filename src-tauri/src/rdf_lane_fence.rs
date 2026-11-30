//! The grapevine lanes: the SPARQL updates a Grapevine (chat bridge) token may
//! run, and nothing else.
//!
//! Grapevine records chat as testimony and enforces conduct rules the owner
//! keeps in the graph's `:user:rdf`. Its token must read those rules, never
//! write them: a compromised chat edge must not loosen the rules it enforces,
//! nor rewrite anything else the owner keeps there. So the `grapevine` grant
//! holds [`GRAPEVINE_UPDATE_SCOPE`], not `rdf.update`, and the SPARQL update
//! routes run an update under that scope only when every graph it names is one
//! of [`GRAPEVINE_LANES`] in the route's own graph.
//!
//! The update is parsed with the algebra the store itself parses with
//! (spargebra, the version oxigraph uses), so the fence sees what the store
//! will execute: `WITH` is already pushed into the quads it governs, and a
//! quad with no `GRAPH` is in the default graph, which is refused.

use crate::rdf::graph_subject;
use spargebra::algebra::{GraphTarget, QueryDataset};
use spargebra::term::{GraphName, GraphNamePattern, NamedNode};
use spargebra::{GraphUpdateOperation, SparqlParser};

/// The scope of the grapevine lanes (`loopback_graph_job_routes`).
pub(crate) const GRAPEVINE_UPDATE_SCOPE: &str = "rdf.update.grapevine";

/// Grapevine's own named graphs, as suffixes of the graph's subject:
/// its testimony lanes (one per chat backend it bridges), the derived
/// conversation projection it maintains, and the breaker trips it keeps.
pub(crate) const GRAPEVINE_LANES: [&str; 4] = [
    ":source:zulip",
    ":source:matrix",
    ":derived:grapevine",
    ":grapevine:conduct",
];

/// The lanes' IRIs in `graph_id`.
pub(crate) fn grapevine_lane_iris(graph_id: &str) -> Vec<String> {
    let root = graph_subject(graph_id);
    GRAPEVINE_LANES
        .iter()
        .map(|suffix| format!("{root}{suffix}"))
        .collect()
}

/// `Ok` when every graph `update` writes, clears, creates or reads by a
/// `USING` clause is one of the grapevine lanes of `graph_id`; else why not.
/// A `WHERE` pattern may still read other graphs (the grant reads the whole
/// graph through `rdf.query` anyway); it can change only the lanes.
pub(crate) fn validate_update_within_grapevine_lanes(
    graph_id: &str,
    update: &str,
) -> Result<(), String> {
    let lanes = grapevine_lane_iris(graph_id);
    let parsed = SparqlParser::new()
        .parse_update(update)
        .map_err(|error| format!("the update does not parse: {error}"))?;
    let lane = |node: &NamedNode| -> Result<(), String> {
        if lanes.iter().any(|lane| lane == node.as_str()) {
            Ok(())
        } else {
            Err(format!("it names the graph <{}>", node.as_str()))
        }
    };
    let graph_name = |name: &GraphName| match name {
        GraphName::NamedNode(node) => lane(node),
        GraphName::DefaultGraph => Err("it writes the default graph".to_string()),
    };
    let graph_pattern = |name: &GraphNamePattern| match name {
        GraphNamePattern::NamedNode(node) => lane(node),
        GraphNamePattern::DefaultGraph => Err("it writes the default graph".to_string()),
        GraphNamePattern::Variable(variable) => {
            Err(format!("it writes a variable graph ?{}", variable.as_str()))
        }
    };
    let dataset = |using: &QueryDataset| -> Result<(), String> {
        for node in using.default.iter().chain(using.named.iter().flatten()) {
            lane(node)?;
        }
        Ok(())
    };
    for operation in &parsed.operations {
        match operation {
            GraphUpdateOperation::InsertData { data } => {
                for quad in data {
                    graph_name(&quad.graph_name)?;
                }
            }
            GraphUpdateOperation::DeleteData { data } => {
                for quad in data {
                    graph_name(&quad.graph_name)?;
                }
            }
            GraphUpdateOperation::DeleteInsert {
                delete,
                insert,
                using,
                ..
            } => {
                for quad in delete {
                    graph_pattern(&quad.graph_name)?;
                }
                for quad in insert {
                    graph_pattern(&quad.graph_name)?;
                }
                if let Some(using) = using {
                    dataset(using)?;
                }
            }
            GraphUpdateOperation::Clear { graph, .. }
            | GraphUpdateOperation::Drop { graph, .. } => match graph {
                GraphTarget::NamedNode(node) => lane(node)?,
                GraphTarget::DefaultGraph => return Err("it clears the default graph".to_string()),
                GraphTarget::NamedGraphs | GraphTarget::AllGraphs => {
                    return Err("it clears every named graph".to_string())
                }
            },
            GraphUpdateOperation::Create { graph, .. } => lane(graph)?,
            GraphUpdateOperation::Load { .. } => {
                return Err("LOAD is not an update of a lane".to_string())
            }
        }
    }
    Ok(())
}

/// The refusal a fenced caller gets: names the fence, the reason, and the lanes.
pub(crate) fn grapevine_lane_refusal(graph_id: &str, reason: &str) -> String {
    format!(
        "the grapevine lanes ({GRAPEVINE_UPDATE_SCOPE}) refuse this update: {reason}; \
         this token may update only {}",
        grapevine_lane_iris(graph_id)
            .iter()
            .map(|iri| format!("<{iri}>"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: &str = "g1";

    fn lane(suffix: &str) -> String {
        format!("urn:mnemosyne:local:graph:{G}{suffix}")
    }

    fn admits(update: &str) -> bool {
        validate_update_within_grapevine_lanes(G, update).is_ok()
    }

    #[test]
    fn each_lane_admits_data_and_patterned_updates() {
        for suffix in GRAPEVINE_LANES {
            let iri = lane(suffix);
            assert!(admits(&format!(
                "INSERT DATA {{ GRAPH <{iri}> {{ <urn:s> <urn:p> \"o\" }} }}"
            )));
            assert!(admits(&format!(
                "DELETE DATA {{ GRAPH <{iri}> {{ <urn:s> <urn:p> \"o\" }} }} ;\n\
                 INSERT DATA {{ GRAPH <{iri}> {{ <urn:s> <urn:p> \"n\" }} }}"
            )));
            assert!(admits(&format!(
                "WITH <{iri}> DELETE {{ ?s ?p ?o }} WHERE {{ ?s ?p ?o }}"
            )));
            assert!(admits(&format!("CLEAR GRAPH <{iri}>")));
        }
        // Reading the owner's rules while writing a lane changes only the lane.
        let user = lane(":user:rdf");
        let conduct = lane(":grapevine:conduct");
        assert!(admits(&format!(
            "INSERT {{ GRAPH <{conduct}> {{ ?s <urn:seen> true }} }} \
             WHERE {{ GRAPH <{user}> {{ ?s ?p ?o }} }}"
        )));
    }

    #[test]
    fn everything_outside_the_lanes_is_refused() {
        let user = lane(":user:rdf");
        let derived = lane(":derived:grapevine");
        let other = "urn:mnemosyne:local:graph:g2:source:zulip".to_string();
        for update in [
            format!("INSERT DATA {{ GRAPH <{user}> {{ <urn:s> <urn:p> 1 }} }}"),
            format!(
                "INSERT DATA {{ GRAPH <{}> {{ <urn:s> <urn:p> 1 }} }}",
                lane(":projection:session")
            ),
            format!(
                "INSERT DATA {{ GRAPH <{}> {{ <urn:s> <urn:p> 1 }} }}",
                lane(":projection:api")
            ),
            format!(
                "INSERT DATA {{ GRAPH <{}> {{ <urn:s> <urn:p> 1 }} }}",
                lane(":source:discord")
            ),
            format!("INSERT DATA {{ GRAPH <{other}> {{ <urn:s> <urn:p> 1 }} }}"),
            "INSERT DATA { <urn:s> <urn:p> 1 }".to_string(),
            // One lane quad does not carry another graph's quad.
            format!(
                "INSERT DATA {{ GRAPH <{derived}> {{ <urn:s> <urn:p> 1 }} \
                 GRAPH <{user}> {{ <urn:s> <urn:p> 1 }} }}"
            ),
            format!("INSERT DATA {{ GRAPH <{derived}> {{ <urn:s> <urn:p> 1 }} }} ; DROP ALL"),
            format!("WITH <{user}> DELETE {{ ?s ?p ?o }} WHERE {{ ?s ?p ?o }}"),
            format!(
                "DELETE {{ GRAPH <{derived}> {{ ?s ?p ?o }} }} USING <{user}> WHERE {{ ?s ?p ?o }}"
            ),
            format!(
                "DELETE {{ GRAPH <{derived}> {{ ?s ?p ?o }} }} USING NAMED <{user}> \
                 WHERE {{ GRAPH ?g {{ ?s ?p ?o }} }}"
            ),
            "DELETE { GRAPH ?g { ?s ?p ?o } } WHERE { GRAPH ?g { ?s ?p ?o } }".to_string(),
            "DELETE WHERE { ?s ?p ?o }".to_string(),
            "CLEAR DEFAULT".to_string(),
            "CLEAR NAMED".to_string(),
            "DROP ALL".to_string(),
            format!("CREATE GRAPH <{user}>"),
            format!("LOAD <http://example.com/x> INTO GRAPH <{derived}>"),
            "this is not sparql".to_string(),
        ] {
            assert!(!admits(&update), "admitted: {update}");
        }
        let refusal = grapevine_lane_refusal(G, "it names the graph <x>");
        assert!(refusal.contains("rdf.update.grapevine"), "{refusal}");
        assert!(refusal.contains(&derived), "{refusal}");
    }
}

//! Semantic allowlist. A lexical match may rule a query out, never in.
//! Require a projection of one named-graph triple pattern or the
//! reification join in statements.rs (including triple terms). Other algebra stays with Oxigraph.

use spargebra::algebra::GraphPattern::{self, Bgp, Graph, Join, Project, Values};
use spargebra::term::{GroundTerm, NamedNode, NamedNodePattern, TermPattern};
use spargebra::{Query, SparqlParser};

pub(super) enum Plan {
    Scan(Scan),
    /// A stable SELECT over a BGP can be reused only if the whole answer
    /// fits in one page. The general evaluator owns its continuation order.
    CompleteOnly,
    /// An inventory can be expensive even when the result is just one row.
    Counts,
}

pub(super) struct Scan {
    /// One None denotes all named graphs. An empty VALUES yields no ranges.
    pub graphs: Vec<Option<NamedNode>>,
    pub variables: Vec<String>,
    pub project_all: bool,
    pub graph: Option<String>,
    pub subject: Slot,
    pub predicate: Slot,
    pub object: Object,
    pub join: Option<super::statements::Join>,
}

/// An RDF 1.2 triple term is unpacked at the existing index position.
/// The extra BGP triple (when present) checks the same named graph.
pub(super) enum Object {
    Simple(Slot),
    Triple(super::statements::Embedded),
}

impl Object {
    pub fn iri(&self) -> Option<oxigraph::model::NamedNodeRef<'_>> {
        match self {
            Self::Simple(slot) => slot.iri(),
            Self::Triple(_) => None,
        }
    }
}

pub(super) enum Slot {
    Bind(String),
    Iri(NamedNode),
}

impl Slot {
    fn term(term: &TermPattern) -> Option<Self> {
        match term {
            TermPattern::Variable(v) => Some(Self::Bind(v.as_str().to_owned())),
            TermPattern::NamedNode(iri) => Some(Self::Iri(iri.clone())),
            _ => None,
        }
    }
    pub fn iri(&self) -> Option<oxigraph::model::NamedNodeRef<'_>> {
        match self {
            Self::Iri(iri) => Some(iri.as_ref()),
            Self::Bind(_) => None,
        }
    }
    pub fn bind(&self, row: &mut super::Bindings<'_>, value: impl ToString) {
        if let Self::Bind(name) = self {
            row.put(name, value);
        }
    }
}

pub(super) fn plan(query: &str) -> Option<Plan> {
    if query.len() > 16 * 1024
        || !query
            .as_bytes()
            .windows(5)
            .any(|b| b.eq_ignore_ascii_case(b"graph"))
    {
        return None;
    }
    let Query::Select {
        dataset: None,
        pattern,
        ..
    } = SparqlParser::new().parse_query(query).ok()?
    else {
        return None;
    };
    if super::counts::inventory(&pattern) {
        return Some(Plan::Counts);
    }
    let Project { inner, variables } = pattern else {
        return None;
    };
    let (graph, values) = match inner.as_ref() {
        graph @ Graph { .. } => (graph, None),
        Join { left, right } => match (left.as_ref(), right.as_ref()) {
            (graph @ Graph { .. }, values @ Values { .. })
            | (values @ Values { .. }, graph @ Graph { .. }) => (graph, Some(values)),
            _ => return None,
        },
        _ => return None,
    };
    let Graph { name, inner } = graph else {
        return None;
    };
    let Bgp { patterns } = inner.as_ref() else {
        return None;
    };
    if patterns.is_empty() {
        return None;
    }
    Some(
        scan(
            name,
            patterns,
            values,
            variables.iter().map(|v| v.as_str().to_owned()).collect(),
        )
        .map_or(Plan::CompleteOnly, Plan::Scan),
    )
}

fn scan(
    name: &NamedNodePattern,
    patterns: &[spargebra::term::TriplePattern],
    values: Option<&GraphPattern>,
    variables: Vec<String>,
) -> Option<Scan> {
    use super::statements::{Embedded, Join as Reification};
    let (pattern, join, asserted) = match patterns {
        [t] => (t, None, false),
        [a, b] if Embedded::describes(a, b) => (a, None, true),
        [a, b] if Embedded::describes(b, a) => (b, None, true),
        _ => {
            let (anchor, checks) = Reification::recognize(patterns)?;
            (anchor, Some(checks), false)
        }
    };
    let subject = Slot::term(&pattern.subject)?;
    let object = match &pattern.object {
        TermPattern::Triple(t) => Object::Triple(Embedded::recognize(t, asserted)?),
        other => Object::Simple(Slot::term(other)?),
    };
    let predicate = match &pattern.predicate {
        NamedNodePattern::Variable(v) => Slot::Bind(v.as_str().to_owned()),
        NamedNodePattern::NamedNode(iri) => Slot::Iri(iri.clone()),
    };
    let (graphs, graph) = match (name, values) {
        (NamedNodePattern::NamedNode(iri), None) => (vec![Some(iri.clone())], None),
        (NamedNodePattern::Variable(g), None) => (vec![None], Some(g.as_str().to_owned())),
        (
            NamedNodePattern::Variable(g),
            Some(Values {
                variables,
                bindings,
            }),
        ) if variables.as_slice() == std::slice::from_ref(g) && bindings.len() <= 1024 => {
            let mut graphs = Vec::with_capacity(bindings.len());
            for row in bindings {
                let [Some(GroundTerm::NamedNode(iri))] = row.as_slice() else {
                    return None;
                };
                // VALUES is a bag. Two occurrences of an IRI produce two ranges.
                graphs.push(Some(iri.clone()));
            }
            (graphs, Some(g.as_str().to_owned()))
        }
        _ => return None,
    };
    let mut expected = Vec::with_capacity(4);
    for position in [&subject, &predicate] {
        if let Slot::Bind(v) = position {
            expected.push(v.as_str());
        }
    }
    match &object {
        Object::Simple(Slot::Bind(v)) => expected.push(v.as_str()),
        Object::Simple(_) => (),
        Object::Triple(t) => t.variables(&mut expected),
    }
    if let Some(g) = graph.as_deref() {
        expected.push(g);
    }
    if let Some(join) = &join {
        expected.extend([join.subject.as_str(), join.object.as_str()]);
    }
    // Repeated pattern variables encode equality. An unbound projection
    // belongs to the general evaluator. Omitting a bound variable preserves
    // the bag (including collisions), so it also preserves page positions.
    expected.sort_unstable();
    let mut projected: Vec<_> = variables.iter().map(String::as_str).collect();
    projected.sort_unstable();
    if projected.is_empty()
        || expected.windows(2).any(|w| w[0] == w[1])
        || projected.windows(2).any(|w| w[0] == w[1])
        || !projected.iter().all(|v| expected.binary_search(v).is_ok())
    {
        return None;
    }
    Some(Scan {
        project_all: projected.len() == expected.len(),
        graphs,
        variables,
        graph,
        subject,
        predicate,
        object,
        join,
    })
}

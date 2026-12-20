//! Semantic allowlist. A lexical match may rule a query out, never in.
//! Require a projection of one named-graph triple pattern or the
//! reification join in statements.rs (including triple terms). Other algebra stays with Oxigraph.

use spargebra::algebra::GraphPattern::{self, Bgp, Graph, Join, Project, Values};
use spargebra::term::{GroundTerm, NamedNode, NamedNodePattern, TermPattern};
use spargebra::{Query, SparqlParser};
use std::collections::HashSet;

pub(super) enum Plan {
    Scan(Scan),
    /// A stable SELECT over a BGP can be reused only if the whole answer
    /// fits in one page. The general evaluator owns its continuation order.
    CompleteOnly,
    /// An inventory can be expensive even when the result is just one row.
    Counts,
}

pub(super) enum Witness {
    /// Enumerate all graphs that assert this triple, binding a fresh variable.
    Any(String),
    /// The query supplies the graph, with no additional binding.
    Exact(NamedNode),
    /// The report's attribute already binds this variable. Require that graph.
    Cited(String),
}

impl Witness {
    pub(super) fn column(&self) -> Option<&str> {
        match self {
            Self::Any(name) | Self::Cited(name) => Some(name),
            Self::Exact(_) => None,
        }
    }
}

pub(super) struct Scan {
    /// One None denotes all named graphs. An empty VALUES yields no ranges.
    pub graphs: Vec<Option<NamedNode>>,
    pub variables: Vec<String>,
    pub graph: Option<String>,
    pub witness: Option<Witness>,
    /// Explicit FROM NAMED restricts both graph patterns independently.
    pub witness_names: Option<HashSet<String>>,
    /// User OFFSET/LIMIT apply to solutions after all joins. An HTTP
    /// continuation is an offset *inside* this slice.
    pub skip: usize,
    pub take: Option<usize>,
    pub subject: Slot,
    pub predicate: Slot,
    pub object: Object,
    pub join: Option<super::statements::Join>,
    pub attribute: Option<super::statements::Attribute>,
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
    pub fn bind<'a>(
        &self,
        row: &mut super::Bindings<'a>,
        value: impl Into<oxigraph::model::TermRef<'a>>,
    ) {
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
        dataset, pattern, ..
    } = SparqlParser::new().parse_query(query).ok()?
    else {
        return None;
    };
    if dataset.is_none() && super::counts::inventory(&pattern) {
        return Some(Plan::Counts);
    }
    let (inner, skip, take) = match pattern {
        GraphPattern::Slice {
            inner,
            start,
            length,
        } => (*inner, start, length),
        plain => (plain, 0, None),
    };
    let candidate = projection(inner)?;
    let Plan::Scan(mut scan) = candidate else {
        // Do not enlarge the set of reusable arbitrary evaluator results.
        return (dataset.is_none() && skip == 0 && take.is_none()).then_some(candidate);
    };
    scan.skip = skip;
    scan.take = take;
    if let Some(ds) = dataset {
        // Keep default merges, protocol overrides and implicit sets on
        // their original path. A FROM NAMED list is a set. VALUES is a
        // bag: filter the latter without losing order or multiplicity.
        if !ds.default.is_empty() {
            return None;
        }
        let names = ds.named?;
        let mut allowed = HashSet::new();
        let mut unique = Vec::new();
        for name in names {
            if allowed.insert(name.clone()) {
                unique.push(Some(name));
            }
        }
        if matches!(scan.graphs.as_slice(), [None]) {
            scan.graphs = unique;
        } else {
            scan.graphs
                .retain(|g| g.as_ref().is_some_and(|iri| allowed.contains(iri)));
        }
        if scan.witness.is_some() {
            scan.witness_names = Some(allowed.into_iter().map(NamedNode::into_string).collect());
        }
    }
    Some(Plan::Scan(scan))
}

fn projection(pattern: GraphPattern) -> Option<Plan> {
    let Project { inner, variables } = pattern else {
        return None;
    };
    projected(&inner, &variables)
}

/// Check a non-aggregate projection or the bound group/count columns
/// of an inventory against exactly the same admissible graph patterns.
pub(super) fn projected(
    inner: &GraphPattern,
    variables: &[spargebra::term::Variable],
) -> Option<Plan> {
    let (graph, values) = match inner {
        graph @ Graph { .. } => (graph, None),
        Join { left, right } => match (left.as_ref(), right.as_ref()) {
            (a @ Graph { .. }, b @ Graph { .. }) => {
                return witnesses(a, b, variables).or_else(|| witnesses(b, a, variables));
            }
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
            None,
        )
        .map_or(Plan::CompleteOnly, Plan::Scan),
    )
}

/// The second GRAPH must consist of the exact described triple. The
/// graph can be supplied by an IRI, a fresh variable or the report's
/// attribute value. A projection may omit either name.
/// No filter, optional, graph list or additional join can be ignored.
fn witnesses(
    description: &GraphPattern,
    assertion: &GraphPattern,
    variables: &[spargebra::term::Variable],
) -> Option<Plan> {
    let Graph { name, inner } = description else {
        return None;
    };
    let Bgp { patterns } = inner.as_ref() else {
        return None;
    };
    let Graph {
        name: witness,
        inner,
    } = assertion
    else {
        return None;
    };
    let Bgp { patterns: checks } = inner.as_ref() else {
        return None;
    };
    let [triple] = checks.as_slice() else {
        return None;
    };
    scan(
        name,
        patterns,
        None,
        variables.iter().map(|v| v.as_str().to_owned()).collect(),
        Some((witness, triple)),
    )
    .map(Plan::Scan)
}

fn scan(
    name: &NamedNodePattern,
    patterns: &[spargebra::term::TriplePattern],
    values: Option<&GraphPattern>,
    variables: Vec<String>,
    assertion: Option<(&NamedNodePattern, &spargebra::term::TriplePattern)>,
) -> Option<Scan> {
    use super::statements::{Embedded, Shape};
    let Shape {
        anchor: pattern,
        join,
        asserted,
        attribute,
    } = Shape::recognize(patterns)?;
    let witness = if let Some((variable, triple)) = assertion {
        let matches = match &join {
            Some(join) => join.describes(pattern, triple),
            None => Embedded::describes(pattern, triple),
        };
        if !matches {
            return None;
        }
        Some(match variable {
            NamedNodePattern::NamedNode(iri) => Witness::Exact(iri.clone()),
            NamedNodePattern::Variable(v)
                if attribute.as_ref().is_some_and(|a| a.variable == v.as_str()) =>
            {
                Witness::Cited(v.as_str().to_owned())
            }
            NamedNodePattern::Variable(v) => Witness::Any(v.as_str().to_owned()),
        })
    } else {
        None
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
    if let Some(a) = &attribute {
        expected.push(a.variable.as_str());
    }
    // The only permitted correlation is the graph supplied by the attribute.
    if let Some(Witness::Any(w)) = &witness {
        expected.push(w.as_str());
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
        || projected.len() > super::traverse::MAX_BINDINGS
        || expected.windows(2).any(|w| w[0] == w[1])
        || projected.windows(2).any(|w| w[0] == w[1])
        || !projected.iter().all(|v| expected.binary_search(v).is_ok())
    {
        return None;
    }
    Some(Scan {
        graphs,
        variables,
        graph,
        witness,
        witness_names: None,
        skip: 0,
        take: None,
        subject,
        predicate,
        object,
        join,
        attribute,
    })
}

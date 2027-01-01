//! Preserve GRAPH scope when lowering to Oxigraph 0.5.x. The optimizer
//! normally puts the current graph name on each quad pattern. VALUES
//! has no quad to carry that name and a nested GRAPH has its own name.
//! Also, the outer variable is joined *after* evaluating the group. It
//! cannot restrict the right side of an OPTIONAL before that join.
//!
//! SPARQL 1.1 §18.6, "Evaluation of Graph". See proofs/rdf/GraphScope.lean.
//! The fixes operate on parsed query algebra, including the original
//! dataset specification. SERVICE bodies and updates are never rewritten.

use spargebra::{
    algebra::{Expression as E, GraphPattern as P, OrderExpression},
    term::{NamedNodePattern, Variable},
    Query, SparqlParser, SparqlSyntaxError,
};
use std::collections::BTreeSet;

pub(crate) fn parse(text: &str) -> Result<Query, SparqlSyntaxError> {
    let mut query = SparqlParser::new().parse_query(text)?;
    if let Some(dataset) = query.dataset_mut() {
        // An IRI names a single local graph in each role (§13.2). Neither
        // listing an IRI twice nor its presence in both roles should
        // duplicate the graph within a role. VALUES rows remain a bag.
        for names in std::iter::once(&mut dataset.default).chain(dataset.named.iter_mut()) {
            if names.len() > 1 {
                let mut seen = BTreeSet::new();
                names.retain(|name| seen.insert(name.clone()));
            }
        }
    }
    // Collect reserved-looking names including '$', escapes and variables
    // hidden by projection. Ordinary queries never need the SSE string.
    let may_need_names = text.contains('\\') || text.contains("__garden_active_");
    let mut names = if may_need_names {
        query
            .to_sse()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|s| s.starts_with("__garden_active_"))
            .map(str::to_owned)
            .collect()
    } else {
        BTreeSet::new()
    };
    let (Query::Select { pattern, .. }
    | Query::Ask { pattern, .. }
    | Query::Describe { pattern, .. }
    | Query::Construct { pattern, .. }) = &mut query;
    normalize(pattern, &mut names, &mut 0, false);
    Ok(query)
}

/// SPARQL 1.1 §18.4. For an IRI endpoint, a zero-step path can
/// reach that IRI even if no triple mentions it. The evaluator already
/// returns any distinct non-self endpoints. Remove any self result and
/// add it exactly once. With two variables the graph's node set applies.
///
/// In a named graph, split at the GRAPH boundary only when the pattern
/// is a single path. Both branches must use the visible dataset.
fn restore_identity(p: &mut P, in_named: bool) -> bool {
    use spargebra::algebra::PropertyPathExpression as Path;
    use spargebra::term::{GroundTerm, TermPattern as T};
    let (path, graph) = match &*p {
        P::Graph { name, inner } => (inner.as_ref(), Some(name)),
        path @ P::Path { .. } if !in_named => (path, None),
        _ => return false,
    };
    let P::Path {
        subject,
        path: Path::ZeroOrMore(_) | Path::ZeroOrOne(_),
        object,
    } = path
    else {
        return false;
    };
    let presence = || match graph {
        Some(name) => P::Graph {
            name: name.clone(),
            inner: Box::default(),
        },
        None => P::default(),
    };
    let (start, variable) = match (subject, object) {
        (T::NamedNode(a), T::NamedNode(b)) if a == b => {
            *p = presence();
            return true;
        }
        (T::NamedNode(a), T::Variable(v)) | (T::Variable(v), T::NamedNode(a)) => (a, v),
        _ => return false,
    };
    let value = P::Values {
        variables: vec![variable.clone()],
        bindings: vec![vec![Some(GroundTerm::NamedNode(start.clone()))]],
    };
    let identity = if graph.is_some() {
        P::Join {
            left: Box::new(presence()),
            right: Box::new(value),
        }
    } else {
        value
    };
    let different = E::Not(Box::new(E::SameTerm(
        Box::new(E::Variable(variable.clone())),
        Box::new(E::NamedNode(start.clone())),
    )));
    *p = P::Union {
        left: Box::new(identity),
        right: Box::new(P::Filter {
            expr: different,
            inner: Box::new(std::mem::take(p)),
        }),
    };
    true
}

/// True only if the selected group is independent of the active graph.
/// Unknown operators keep their original scope. Recurse through ordinary
/// query modifiers so a nested pattern also gets the graph it declares.
fn normalize(p: &mut P, names: &mut BTreeSet<String>, next: &mut usize, in_named: bool) -> bool {
    let named = matches!(p, P::Graph { .. });
    if restore_identity(p, in_named) {
        return named;
    }
    match p {
        P::Bgp { patterns } => patterns.is_empty(),
        P::Values { .. } => true,
        P::Graph { name, inner } => {
            if disjoint_minus(inner) {
                if let P::Minus { left, .. } = inner.as_mut() {
                    *inner = std::mem::take(left);
                }
            }
            let independent = normalize(inner, names, next, true);
            if independent && !matches!(inner.as_ref(), P::Bgp { .. }) {
                // GRAPH <g> {} also enforces presence in the active dataset,
                // including when FROM NAMED selects only some graph names.
                *p = P::Join {
                    left: Box::new(P::Graph {
                        name: name.clone(),
                        inner: Box::default(),
                    }),
                    right: std::mem::take(inner),
                };
            } else if let Some(columns) = local_projection(inner) {
                match name {
                    NamedNodePattern::Variable(outer) => {
                        let fresh = fresh_name(names, next);
                        columns.push(fresh.clone());
                        carry_group_name(inner, &fresh, names, next);
                        *p = per_name(outer.clone(), fresh, std::mem::take(inner));
                    }
                    NamedNodePattern::NamedNode(_) => {
                        // An aggregate over no rows can still yield a solution.
                        // A missing or masked fixed graph cannot.
                        *p = P::Join {
                            left: Box::new(P::Graph {
                                name: name.clone(),
                                inner: Box::default(),
                            }),
                            right: Box::new(P::Graph {
                                name: name.clone(),
                                inner: std::mem::take(inner),
                            }),
                        };
                    }
                }
            } else if let NamedNodePattern::Variable(outer) = name {
                if let P::LeftJoin {
                    left,
                    right,
                    expression: None,
                } = inner.as_ref()
                {
                    if basic(left) && basic(right) && !binds(left, outer) && binds(right, outer) {
                        let fresh = fresh_name(names, next);
                        let tagged = P::Graph {
                            name: NamedNodePattern::Variable(fresh.clone()),
                            inner: std::mem::take(inner),
                        };
                        *p = expose(outer.clone(), fresh, tagged);
                    }
                }
            }
            true
        }
        P::Join { left, right } | P::Union { left, right } | P::Minus { left, right } => {
            let l = normalize(left, names, next, in_named);
            let r = normalize(right, names, next, in_named);
            l && r
        }
        P::LeftJoin {
            left,
            right,
            expression,
        } => {
            let l = normalize(left, names, next, in_named);
            let r = normalize(right, names, next, in_named);
            expression.is_none() && l && r
        }
        P::Filter { inner, expr } => {
            let independent = normalize(inner, names, next, in_named);
            independent && matches!(expr, E::Bound(_))
        }
        P::Extend {
            inner, expression, ..
        } => {
            let independent = normalize(inner, names, next, in_named);
            independent && matches!(expression, E::NamedNode(_) | E::Literal(_))
        }
        P::Project { inner, .. } | P::Distinct { inner } => normalize(inner, names, next, in_named),
        P::OrderBy { inner, expression } => {
            normalize(inner, names, next, in_named) && local_order(expression)
        }
        P::Reduced { inner } | P::Slice { inner, .. } => normalize(inner, names, next, in_named),
        P::Group {
            inner, aggregates, ..
        } => {
            normalize(inner, names, next, in_named);
            // SPARQL 1.1 §18.5.1.7 concatenates with an untagged
            // separator (even a singleton is concatenated with "").
            // spareval can return the input language on a whole group.
            // Apply STR to the aggregate output before HAVING or SELECT.
            // Converting its input would wrongly conflate DISTINCT
            // values with equal text but different languages.
            use spargebra::algebra::{AggregateExpression as A, AggregateFunction as F, Function};
            let mut labels = Vec::new();
            for (target, agg) in aggregates {
                if matches!(
                    agg,
                    A::FunctionCall {
                        name: F::GroupConcat { .. },
                        ..
                    }
                ) {
                    let temp = fresh_name(names, next);
                    labels.push((std::mem::replace(target, temp.clone()), temp));
                }
            }
            for (variable, temp) in labels {
                *p = P::Extend {
                    inner: Box::new(std::mem::take(p)),
                    variable,
                    expression: E::FunctionCall(Function::Str, vec![E::Variable(temp)]),
                };
            }
            false
        }
        // Paths and SERVICE stay with the evaluator.
        _ => false,
    }
}

fn binds(p: &P, name: &Variable) -> bool {
    let mut found = false;
    p.on_in_scope_variable(|v| found |= v == name);
    found
}

fn fresh_name(names: &mut BTreeSet<String>, next: &mut usize) -> Variable {
    loop {
        let candidate = format!("__garden_active_{}", *next);
        *next += 1;
        if names.insert(candidate.clone()) {
            return Variable::new_unchecked(candidate);
        }
    }
}

/// A MINUS on disjoint domains removes nothing. In particular the active
/// graph is not a shared *solution* variable of the two basic patterns.
/// Limit elimination to two local, nonempty basic patterns.
fn disjoint_minus(inner: &P) -> bool {
    let P::Minus { left, right } = inner else {
        return false;
    };
    if !(basic(left) && basic(right)) {
        return false;
    }
    let mut domain = BTreeSet::new();
    left.on_in_scope_variable(|v| {
        domain.insert(v);
    });
    let mut shared = false;
    right.on_in_scope_variable(|v| shared |= domain.contains(v));
    !shared
}

fn basic(p: &P) -> bool {
    matches!(p, P::Bgp { patterns } if !patterns.is_empty())
}

fn local_order(order: &[OrderExpression]) -> bool {
    use OrderExpression::{Asc, Desc};
    order.iter().all(|o| match o {
        Asc(expr) | Desc(expr) => local_scalar(expr),
    })
}

/// The outer GRAPH owns this SELECT and its modifiers. Accept a local
/// basic pattern with scalar filters, ordering, projection and counts.
/// A deeper SELECT, SERVICE, path or nested GRAPH has its own scope.
fn local_input(inner: &P) -> bool {
    use spargebra::algebra::{AggregateExpression as A, AggregateFunction as F};
    match inner {
        P::OrderBy { inner, expression } => local_order(expression) && local_input(inner),
        P::Extend {
            inner, expression, ..
        } => local_scalar(expression) && local_input(inner),
        P::Group {
            inner, aggregates, ..
        } => {
            aggregates.iter().all(|(_, a)| {
                matches!(
                    a,
                    A::CountSolutions { .. }
                        | A::FunctionCall {
                            name: F::Count,
                            expr: E::Variable(_),
                            ..
                        }
                )
            }) && local_input(inner)
        }
        P::Filter { inner, expr } => local_scalar(expr) && local_input(inner),
        _ => basic(inner),
    }
}

/// A scalar sees only the row supplied by this graph. The fresh private
/// carrier cannot occur in a client expression. Keep graph-dependent
/// EXISTS, volatile calls and extensions outside this rewrite. In particular
/// ORDER BY STR(?x) must retain its graph exactly like ORDER BY ?x.
fn local_scalar(e: &E) -> bool {
    use spargebra::algebra::Function;
    match e {
        E::Variable(_) | E::NamedNode(_) | E::Literal(_) | E::Bound(_) => true,
        E::Equal(a, b)
        | E::SameTerm(a, b)
        | E::Greater(a, b)
        | E::Less(a, b)
        | E::GreaterOrEqual(a, b)
        | E::LessOrEqual(a, b)
        | E::And(a, b)
        | E::Add(a, b)
        | E::Subtract(a, b)
        | E::Multiply(a, b)
        | E::Divide(a, b)
        | E::Or(a, b) => local_scalar(a) && local_scalar(b),
        E::Not(e) | E::UnaryPlus(e) | E::UnaryMinus(e) => local_scalar(e),
        E::In(value, list) => local_scalar(value) && list.iter().all(local_scalar),
        E::If(cond, yes, no) => local_scalar(cond) && local_scalar(yes) && local_scalar(no),
        E::Coalesce(list) => list.iter().all(local_scalar),
        E::FunctionCall(f, args) => {
            !matches!(
                f,
                Function::BNode
                    | Function::Rand
                    | Function::Now
                    | Function::Uuid
                    | Function::StrUuid
                    | Function::Custom(_)
            ) && args.iter().all(local_scalar)
        }
        E::Exists(_) => false,
    }
}

fn local_projection(inner: &mut P) -> Option<&mut Vec<Variable>> {
    match inner {
        P::Distinct { inner } | P::Reduced { inner } | P::Slice { inner, .. } => {
            local_projection(inner)
        }
        P::Project { inner, variables } if local_input(inner) => Some(variables),
        _ => None,
    }
}

/// The evaluator only copies the grouping keys and aggregate outputs.
/// Carry the graph through that boundary. An ungrouped count must still
/// emit one row for a visible graph with zero matches. Give it one
/// unbound row via OPTIONAL and count the marker on the real rows only.
fn carry_group_name(
    pattern: &mut P,
    carrier: &Variable,
    names: &mut BTreeSet<String>,
    next: &mut usize,
) {
    use spargebra::algebra::{AggregateExpression as A, AggregateFunction as F};
    match pattern {
        P::OrderBy { inner, .. }
        | P::Extend { inner, .. }
        | P::Filter { inner, .. }
        | P::Project { inner, .. }
        | P::Distinct { inner }
        | P::Reduced { inner }
        | P::Slice { inner, .. } => carry_group_name(inner, carrier, names, next),
        P::Group {
            inner,
            variables,
            aggregates,
        } => {
            if !variables.is_empty() {
                variables.push(carrier.clone());
                return;
            }
            variables.push(carrier.clone());
            let marker = fresh_name(names, next);
            *inner = Box::new(P::LeftJoin {
                left: Box::default(),
                right: Box::new(P::Extend {
                    inner: std::mem::take(inner),
                    variable: marker.clone(),
                    expression: E::Literal(true.into()),
                }),
                expression: None,
            });
            let count = A::FunctionCall {
                name: F::Count,
                expr: E::Variable(marker),
                distinct: false,
            };
            let mut corrections = Vec::new();
            for (target, aggregate) in aggregates.iter_mut() {
                match aggregate {
                    A::CountSolutions { distinct: false } => *aggregate = count.clone(),
                    A::CountSolutions { distinct: true } => {
                        // The marker is constant across all real solutions.
                        // COUNT(DISTINCT *) therefore changes only when the
                        // single fallback mapping was counted instead of zero.
                        let temp = fresh_name(names, next);
                        corrections.push((std::mem::replace(target, temp.clone()), temp));
                    }
                    _ => {}
                }
            }
            if !corrections.is_empty() {
                let size = fresh_name(names, next);
                aggregates.push((size.clone(), count));
                for (variable, temp) in corrections {
                    let zero = E::Literal(0_i64.into());
                    *pattern = P::Extend {
                        inner: Box::new(std::mem::take(pattern)),
                        variable,
                        expression: E::If(
                            Box::new(E::Equal(
                                Box::new(E::Variable(size.clone())),
                                Box::new(zero.clone()),
                            )),
                            Box::new(zero),
                            Box::new(E::Variable(temp)),
                        ),
                    };
                }
            }
        }
        _ => {}
    }
}

/// One evaluation per visible graph, in a single evaluator snapshot.
/// The projected private variable carries the active graph through the
/// subquery boundary. Without it the optimizer invents an unrelated name
/// and combines all sources before OFFSET, LIMIT, DISTINCT or aggregation.
fn per_name(outer: Variable, fresh: Variable, inner: Box<P>) -> P {
    let name = NamedNodePattern::Variable(fresh.clone());
    let per_graph = P::Lateral {
        left: Box::new(P::Graph {
            name: name.clone(),
            inner: Box::default(),
        }),
        right: Box::new(P::Graph { name, inner }),
    };
    expose(outer, fresh, per_graph)
}

/// Reject incompatible outer bindings *after* evaluating this graph.
/// Remove the private carrier without deduplicating any public column.
fn expose(outer: Variable, fresh: Variable, inner: P) -> P {
    let mut keep = BTreeSet::new();
    inner.on_in_scope_variable(|v| {
        if v != &outer && v != &fresh {
            keep.insert(v.clone());
        }
    });
    let mut public: Vec<_> = keep.into_iter().collect();
    if !binds(&inner, &outer) {
        public.push(outer.clone());
        return P::Project {
            inner: Box::new(P::Extend {
                inner: Box::new(inner),
                variable: outer,
                expression: E::Variable(fresh),
            }),
            variables: public,
        };
    }
    let mut inside = public.clone();
    inside.push(fresh.clone());
    public.push(outer.clone());
    let filter = P::Filter {
        expr: E::Or(
            Box::new(E::Not(Box::new(E::Bound(outer.clone())))),
            Box::new(E::SameTerm(
                Box::new(E::Variable(outer.clone())),
                Box::new(E::Variable(fresh.clone())),
            )),
        ),
        inner: Box::new(inner),
    };
    P::Project {
        inner: Box::new(P::Extend {
            inner: Box::new(P::Project {
                inner: Box::new(filter),
                variables: inside,
            }),
            variable: outer,
            expression: E::Variable(fresh),
        }),
        variables: public,
    }
}

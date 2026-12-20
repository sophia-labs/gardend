//! Complete COUNT answers for named graph inventories and Explorer's
//! subject facets can be tiny, even when they read thousands of quads.
//! tally.rs handles the bound graph keys. Ordering, slicing, expressions
//! and all other groups remain with the evaluator.
//! Reuse a whole answer only. No continuation depends on its row order.

use spargebra::algebra::{
    AggregateExpression as A, AggregateFunction as F, Expression as E, Function, GraphPattern as P,
    OrderExpression as O,
};

pub(super) fn inventory(pattern: &P) -> bool {
    match pattern {
        P::OrderBy { inner, expression } => {
            expression
                .iter()
                .all(|e| matches!(e, O::Asc(E::Variable(_)) | O::Desc(E::Variable(_))))
                && inventory(inner)
        }
        P::Extend {
            inner,
            expression: E::Variable(_),
            ..
        }
        | P::Project { inner, .. }
        | P::Distinct { inner }
        | P::Slice { inner, .. } => inventory(inner),
        P::Group {
            inner, aggregates, ..
        } => {
            !aggregates.is_empty()
                && aggregates.iter().all(|(_, a)| {
                    matches!(
                        a,
                        A::CountSolutions { .. }
                            | A::FunctionCall {
                                name: F::Count,
                                expr: E::Variable(_),
                                ..
                            }
                    )
                })
                && input(inner)
        }
        _ => false,
    }
}

fn input(pattern: &P) -> bool {
    match pattern {
        P::Graph { inner, .. } => graph(inner),
        P::Join { left, right } => match (left.as_ref(), right.as_ref()) {
            (P::Values { .. }, p) | (p, P::Values { .. }) => input(p),
            (P::Graph { inner: a, .. }, P::Graph { inner: b, .. }) => {
                matches!(a.as_ref(), P::Bgp { .. }) && matches!(b.as_ref(), P::Bgp { .. })
            }
            _ => false,
        },
        P::Project { inner, .. } | P::Slice { inner, .. } | P::Distinct { inner } => input(inner),
        P::Filter { inner, expr } => filter(expr) && input(inner),
        _ => false,
    }
}

fn graph(pattern: &P) -> bool {
    match pattern {
        P::Bgp { .. } => true,
        P::Filter { inner, expr } => filter(expr) && graph(inner),
        _ => false,
    }
}

fn filter(expr: &E) -> bool {
    match expr {
        E::Variable(_) | E::NamedNode(_) | E::Literal(_) | E::Bound(_) => true,
        E::Equal(a, b) | E::SameTerm(a, b) | E::And(a, b) | E::Or(a, b) => filter(a) && filter(b),
        E::Not(e) => filter(e),
        E::FunctionCall(Function::IsIri | Function::IsBlank | Function::IsLiteral, args) => {
            matches!(args.as_slice(), [E::Variable(_)])
        }
        _ => false,
    }
}

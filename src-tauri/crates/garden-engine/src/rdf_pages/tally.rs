//! Reduce an inventory in one store snapshot. A count observes solution
//! multiplicity, even when the projection loses the variable that varied.
//! The same planner validates bound variables and reification joins as for
//! pages. Only a GROUP below pure solution modifiers is replaced. Its result
//! is a small VALUES relation, so sorting, aliases and LIMIT are still SPARQL.

use super::{plan, Mode, Plan, Scan, Traversal, MODE};
use oxigraph::{
    model::{Literal, NamedNode, NamedOrBlankNode, TermRef},
    sparql::CancellationToken,
    store::{NamedGraphId, NamedGraphRange, Store},
};
use spargebra::{
    algebra::{
        AggregateExpression as A, AggregateFunction as F, Expression as E, GraphPattern as P,
        OrderExpression as O,
    },
    term::{GroundTerm, Variable},
    Query,
};
use std::collections::{BTreeMap, HashMap};

// Bound temporary materialization. A larger result keeps its ordinary plan.
// Neither the hash table nor its identifiers escape the read.
const MAX_GROUPS: usize = 8192;
const MAX_IRI_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn reduce_counts(
    store: &Store,
    query: &mut Query,
    size: usize,
    cancel: &CancellationToken,
) -> Result<bool, String> {
    if size > 16 * 1024 || matches!(*MODE, Mode::Off) {
        return Ok(false);
    }
    let Query::Select {
        dataset: None,
        pattern,
        ..
    } = query
    else {
        return Ok(false);
    };
    let Some(group) = aggregate(pattern) else {
        return Ok(false);
    };
    let P::Group {
        inner,
        variables,
        aggregates,
    } = group
    else {
        return Ok(false);
    };
    let [(target, agg)] = aggregates.as_slice() else {
        return Ok(false);
    };
    let mut projected = variables.clone();
    match agg {
        A::CountSolutions { distinct: false } => {
            if projected.is_empty() {
                inner.on_in_scope_variable(|v| {
                    if projected.is_empty() {
                        projected.push(v.clone());
                    }
                });
            }
        }
        A::FunctionCall {
            name: F::Count,
            expr: E::Variable(v),
            distinct: false,
        } => {
            if !projected.contains(v) {
                projected.push(v.clone());
            }
        }
        _ => return Ok(false),
    }
    let Some(Plan::Scan(plan)) = plan::projected(inner, &projected) else {
        return Ok(false);
    };
    if !variables.iter().all(|v| {
        plan.graph.as_deref() == Some(v.as_str())
            || plan.witness.as_ref().and_then(plan::Witness::column) == Some(v.as_str())
    }) || store.storage_sequence().is_none()
    {
        return Ok(false);
    }
    let read = Traversal {
        store,
        offset: 0,
        limit: usize::MAX,
        cancel,
    };
    read.check()?;
    let mut groups = Groups::default();
    if variables.is_empty() {
        // The implicit group exists even if the entire pattern is empty.
        groups.rows.insert(Vec::new(), 0);
    }
    let supported = if plan.join.is_none() && matches!(plan.object, plan::Object::Simple(_)) {
        simple(&read, &plan, variables, &mut groups)?
    } else {
        descriptions(&read, &plan, variables, &mut groups)?
    };
    read.check()?;
    if !supported {
        return Ok(false);
    }
    let mut columns = variables.clone();
    columns.push(target.clone());
    *group = P::Values {
        variables: columns,
        bindings: groups
            .rows
            .into_iter()
            .map(|(key, n)| {
                key.into_iter()
                    .map(|iri| Some(GroundTerm::NamedNode(NamedNode::new_unchecked(iri))))
                    .chain([Some(GroundTerm::Literal(Literal::from(n)))])
                    .collect()
            })
            .collect(),
    };
    Ok(true)
}

/// Nothing outside this group may inspect the graph. Otherwise evaluating
/// the remainder against a later snapshot could mix revisions.
fn aggregate(p: &mut P) -> Option<&mut P> {
    if matches!(p, P::Group { .. }) {
        return Some(p);
    }
    match p {
        P::OrderBy { inner, expression }
            if expression
                .iter()
                .all(|e| matches!(e, O::Asc(E::Variable(_)) | O::Desc(E::Variable(_)))) =>
        {
            aggregate(inner)
        }
        P::Project { inner, .. }
        | P::Distinct { inner }
        | P::Slice { inner, .. }
        | P::Extend {
            inner,
            expression: E::Variable(_),
            ..
        } => aggregate(inner),
        _ => None,
    }
}

#[derive(Default)]
struct Groups {
    rows: BTreeMap<Vec<String>, i64>,
    bytes: usize,
}

fn add(n: &mut i64, delta: i64) -> Result<(), String> {
    *n = n.checked_add(delta).ok_or("SPARQL COUNT overflow")?;
    Ok(())
}

impl Groups {
    fn record(&mut self, key: &[String], delta: i64) -> Result<bool, String> {
        if let Some(n) = self.rows.get_mut(key) {
            add(n, delta)?;
        } else {
            self.bytes += key.iter().map(String::len).sum::<usize>();
            if self.bytes > MAX_IRI_BYTES || self.rows.len() >= MAX_GROUPS {
                return Ok(false);
            }
            self.rows.insert(key.to_vec(), delta);
        }
        Ok(true)
    }
}

/// No bindings or term dictionary reads per quad. Identical VALUES ranges
/// are scanned once and contribute their multiplicity to each match.
fn simple(
    read: &Traversal<'_>,
    plan: &Scan,
    keys: &[Variable],
    out: &mut Groups,
) -> Result<bool, String> {
    let snapshot = read
        .store
        .named_graph_snapshot()
        .ok_or("missing named graph snapshot")?;
    let mut counts = HashMap::<NamedGraphId, i64>::new();
    let mut weights = HashMap::new();
    for graph in &plan.graphs {
        *weights.entry(graph.as_ref()).or_insert(0i64) += 1;
    }
    let mut total = 0;
    for (graph, weight) in weights {
        read.check()?;
        let range = NamedGraphRange {
            graph: graph.map(|iri| iri.as_ref()),
            subject: plan.subject.iri(),
            predicate: plan.predicate.iri(),
            object: plan.object.iri(),
        };
        for item in snapshot
            .matching_graphs(range)
            .ok_or("invalid named graph range")?
        {
            read.check()?;
            let id = item.map_err(|e| format!("count named graph: {e}"))?;
            if keys.is_empty() {
                add(&mut total, weight)?;
            } else {
                add(counts.entry(id).or_default(), weight)?;
                if counts.len() > MAX_GROUPS {
                    return Ok(false);
                }
            }
        }
    }
    if keys.is_empty() {
        return out.record(&[], total);
    }
    for (id, n) in counts {
        read.check()?;
        let name = snapshot
            .graph_name(&id)
            .map_err(|e| format!("read graph name: {e}"))?;
        let NamedOrBlankNode::NamedNode(name) = name else {
            // Blank nodes cannot be injected into VALUES as ground terms.
            return Ok(false);
        };
        if !out.record(&[name.into_string()], n)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Count the exact rows of the report or report × assertion traversal,
/// including every object of a multi-valued record. Group columns occupy
/// the leading slots. The counted column, if different, comes last.
fn descriptions(
    read: &Traversal<'_>,
    plan: &Scan,
    keys: &[Variable],
    out: &mut Groups,
) -> Result<bool, String> {
    let mut key = vec![String::new(); keys.len()];
    let mut fallback = false;
    let result = read.visit(plan, None, &mut |row| {
        let mut terms = row.iter();
        for (v, slot) in keys.iter().zip(&mut key) {
            let Some((name, TermRef::NamedNode(iri))) = terms.next() else {
                fallback = true;
                return Err("group needs the general evaluator".into());
            };
            if name != v.as_str() {
                return Err("SPARQL group projection mismatch".into());
            }
            if iri.as_str().len() > MAX_IRI_BYTES {
                fallback = true;
                return Err("graph name too large".into());
            }
            slot.clear();
            slot.push_str(iri.as_str());
        }
        if !out.record(&key, 1)? {
            fallback = true;
            return Err("group budget exceeded".into());
        }
        Ok(())
    });
    if fallback {
        return Ok(false);
    }
    if result?.0 {
        return Err("incomplete SPARQL COUNT".into());
    }
    Ok(true)
}

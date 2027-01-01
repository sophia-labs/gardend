//! Both the native cursor and SPARQL Protocol read these typed rows.
//! A projection can make many rows identical. Emit once per match, in
//! projection order, without a round trip through strings or a row buffer.

use super::{parts::Parts, plan, statements, Bookmark, Scan};
use oxigraph::{
    model::{GraphName, NamedOrBlankNodeRef, Term, TermRef},
    sparql::CancellationToken,
    store::{NamedGraphPosition, NamedGraphRange, Store},
};

// At most graph + subject + predicate + three embedded components + witness + attribute.
// The planner rejects any projection larger than this fixed array.
pub(super) const MAX_BINDINGS: usize = 8;

pub(crate) struct Bindings<'a> {
    scan: &'a Scan,
    values: [Option<TermRef<'a>>; MAX_BINDINGS],
}

impl<'a> Bindings<'a> {
    pub(super) fn put(&mut self, name: &str, value: impl Into<TermRef<'a>>) {
        if let Some(i) = self.scan.variables.iter().position(|v| v == name) {
            self.values[i] = Some(value.into());
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, TermRef<'_>)> {
        self.scan
            .variables
            .iter()
            .zip(self.values)
            .filter_map(|(k, v)| v.map(|term| (k.as_str(), term)))
    }
}

pub(super) struct Traversal<'a> {
    pub store: &'a Store,
    pub offset: usize,
    pub limit: usize,
    pub cancel: &'a CancellationToken,
}

impl Traversal<'_> {
    pub(super) fn check(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            Err("read SPARQL solution: query cancelled".into())
        } else {
            Ok(())
        }
    }

    /// Unordered SPARQL permits this deterministic order. It must be the
    /// same for resumed, cold and evicted pages. The first extra answer
    /// identifies the start of the next page, including within a join.
    pub(super) fn visit(
        &self,
        plan: &Scan,
        resume: Option<Bookmark>,
        write: &mut dyn FnMut(Bindings<'_>) -> Result<(), String>,
    ) -> Result<(bool, Option<Bookmark>), String> {
        self.check()?;
        let remaining = plan.take.map(|n| n.saturating_sub(self.offset));
        if remaining == Some(0) || plan.graphs.is_empty() {
            return Ok((false, None));
        }
        let snapshot = self
            .store
            .named_graph_snapshot()
            .ok_or("missing named graph snapshot")?;
        let start = resume.as_ref().map_or(0, |mark| mark.ordinal);
        // A saved position has already consumed both the user's OFFSET and
        // all previous pages. A cold replay pays for both exactly once.
        let mut skip = resume
            .as_ref()
            .map_or(plan.skip.saturating_add(self.offset), |mark| mark.in_group);
        // Only a plain anchor emits exactly one solution per physical row.
        // A join, embedded pattern or witness may emit zero or many, so
        // those still pay the offset inside emit after all checks.
        let one_to_one = matches!(plan.object, plan::Object::Simple(_))
            && plan.join.is_none()
            && plan.attribute.is_none()
            && plan.witness.is_none()
            && plan.witness_names.is_none();
        let consider_parts = Parts::eligible(plan, self.limit, resume.is_some());
        let mut parts = None;
        let mut emitted = 0;
        let mut failed = None;
        let mut next = None;
        let mut truncated = false;
        'ranges: for (ordinal, graph) in plan.graphs.iter().enumerate().skip(start) {
            self.check()?;
            let mut previous = resume
                .as_ref()
                .filter(|mark| mark.ordinal == ordinal)
                .and_then(|mark| mark.after.clone());
            let range = snapshot
                .positions_after(
                    NamedGraphRange {
                        graph: graph.as_ref().map(|g| g.as_ref()),
                        subject: plan.subject.iri(),
                        predicate: plan.predicate.iri(),
                        object: plan.object.iri(),
                    },
                    previous.as_ref(),
                )
                .ok_or("invalid named graph position")?;
            for (anchors, item) in range.enumerate() {
                if consider_parts && Parts::trigger(anchors) {
                    parts = Parts::read(self, &snapshot, graph.as_ref().map(|g| g.as_ref()))?;
                }
                self.check()?;
                let position = item.map_err(|e| format!("read SPARQL solution: {e}"))?;
                if one_to_one && skip > 0 {
                    skip -= 1;
                    previous = Some(position);
                    continue;
                }
                let quad = snapshot
                    .decode_position(&position)
                    .map_err(|e| format!("read SPARQL solution: {e}"))?;
                let embedded = match &plan.object {
                    plan::Object::Simple(_) => None,
                    plan::Object::Triple(pattern) => {
                        let Some(triple) = pattern.accept(&snapshot, &quad)? else {
                            continue;
                        };
                        Some((pattern, triple))
                    }
                };
                let source = match &quad.graph_name {
                    GraphName::NamedNode(iri) => TermRef::from(iri),
                    GraphName::BlankNode(blank) => TermRef::from(blank),
                    GraphName::DefaultGraph => return Err("default graph in named range".into()),
                };
                let mut in_group = 0;
                let mut emit =
                    |extra: Option<(
                        &statements::Join,
                        &oxigraph::model::Term,
                        &oxigraph::model::Term,
                    )>,
                     witness: Option<NamedOrBlankNodeRef<'_>>,
                     attr: Option<&oxigraph::model::Term>| {
                        if let Some(allowed) = &plan.witness_names {
                            let Some(NamedOrBlankNodeRef::NamedNode(name)) = witness else {
                                return true;
                            };
                            if !allowed.contains(name.as_str()) {
                                return true;
                            }
                        }
                        if emitted == self.limit {
                            return false;
                        }
                        in_group += 1;
                        if skip > 0 {
                            skip -= 1;
                            return true;
                        }
                        let mut row = Bindings {
                            scan: plan,
                            values: [None; MAX_BINDINGS],
                        };
                        plan.subject.bind(&mut row, &quad.subject);
                        plan.predicate.bind(&mut row, &quad.predicate);
                        if let Some((pattern, triple)) = embedded {
                            pattern.bind(&mut row, triple);
                        } else if let plan::Object::Simple(slot) = &plan.object {
                            slot.bind(&mut row, &quad.object);
                        }
                        if let Some(variable) = &plan.graph {
                            row.put(variable, source);
                        }
                        if let (Some(plan::Witness::Any(variable)), Some(source)) =
                            (&plan.witness, witness)
                        {
                            row.put(variable, source);
                        }
                        if let (Some(property), Some(value)) = (&plan.attribute, attr) {
                            row.put(&property.variable, value);
                        }
                        if let Some((join, s, o)) = extra {
                            row.put(&join.subject, s);
                            row.put(&join.object, o);
                        }
                        if let Err(error) = write(row) {
                            failed = Some(error);
                            return false;
                        }
                        emitted += 1;
                        // At the end of the user's LIMIT even a further
                        // valid solution cannot justify another cursor.
                        Some(emitted) != remaining
                    };
                // The cursor's in_group counts *emitted solutions*, across
                // both attribute values and witnesses of a single anchor.
                let mut expand = |attr: Option<&oxigraph::model::Term>| -> Result<bool, String> {
                    let witness = match &plan.witness {
                        None => None,
                        Some(plan::Witness::Any(_)) => Some(statements::Source::Any),
                        Some(plan::Witness::Exact(name)) => {
                            Some(statements::Source::Only(name.as_ref().into()))
                        }
                        Some(plan::Witness::Cited(_)) => {
                            let graph: NamedOrBlankNodeRef<'_> = match attr {
                                Some(Term::NamedNode(node)) => node.as_ref().into(),
                                Some(Term::BlankNode(node)) => node.as_ref().into(),
                                Some(Term::Literal(_) | Term::Triple(_)) => return Ok(true),
                                None => return Err("missing source binding".into()),
                            };
                            Some(statements::Source::Only(graph))
                        }
                    };
                    match (&plan.join, witness) {
                        (Some(join), _) => join.visit(
                            self,
                            &snapshot,
                            &position,
                            &quad,
                            witness,
                            parts.as_ref(),
                            |s, o, g| emit(Some((join, s, o)), g, attr),
                        ),
                        (None, Some(witness)) => {
                            let (_, triple) = embedded.ok_or("missing embedded statement")?;
                            statements::sources(self, &snapshot, triple.as_ref(), witness, |g| {
                                emit(None, Some(g), attr)
                            })
                        }
                        (None, None) => Ok(emit(None, None, attr)),
                    }
                };
                let consumed = if let Some(attr) = &plan.attribute {
                    let mut done = true;
                    for value in snapshot.objects(&position, attr.property.as_ref()) {
                        self.check()?;
                        let value = value.map_err(|e| format!("read SPARQL solution: {e}"))?;
                        if !expand(Some(&value))? {
                            done = false;
                            break;
                        }
                    }
                    done
                } else {
                    expand(None)?
                };
                if let Some(error) = failed.take() {
                    return Err(error);
                }
                if !consumed {
                    if Some(emitted) == remaining {
                        break 'ranges;
                    }
                    truncated = true;
                    if previous.as_ref().is_none_or(NamedGraphPosition::is_compact) {
                        next = Some(Bookmark {
                            ordinal,
                            after: previous,
                            in_group,
                        });
                    }
                    break 'ranges;
                }
                previous = Some(position);
            }
        }
        self.check()?;
        Ok((truncated, if truncated { next } else { None }))
    }
}

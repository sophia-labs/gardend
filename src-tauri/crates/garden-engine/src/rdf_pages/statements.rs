//! An exact star join, anchored on rdf:predicate. Reification can report
//! an unasserted triple. Only an explicit additional triple pattern asks
//! for an assertion in the same graph. Evaluate the SPARQL bag even for
//! incomplete or multi-valued records. Never synthesize a new RDF fact.

use super::{parts::Parts, Traversal};
use oxigraph::{
    model::{vocab::rdf, NamedOrBlankNodeRef, Quad, QuadRef, Term, TripleRef},
    store::{NamedGraphPosition, NamedGraphSnapshot, StorageError},
};
use spargebra::term::{NamedNode, NamedNodePattern, TermPattern, TriplePattern};

/// One additional fact about the report, e.g. prov:wasDerivedFrom ?source.
/// The report and its attributes always belong to the SAME named graph.
/// Distinct values matter even when the SELECT hides the attribution.
pub(super) struct Attribute {
    pub property: NamedNode,
    pub variable: String,
}

pub(super) struct Shape<'a> {
    pub anchor: &'a TriplePattern,
    pub join: Option<Join>,
    pub asserted: bool,
    pub attribute: Option<Attribute>,
}

impl<'a> Shape<'a> {
    pub fn recognize(patterns: &'a [TriplePattern]) -> Option<Self> {
        if let [anchor] = patterns {
            return Some(Self {
                anchor,
                join: None,
                asserted: false,
                attribute: None,
            });
        }
        if !(2..=6).contains(&patterns.len()) {
            return None;
        }
        if let Some(shape) = Self::statement(patterns.iter().collect()) {
            return Some(shape);
        }
        // Remove exactly one fixed-property/fresh-value pattern and
        // require the remainder to describe a statement. Reject aliases
        // with *all* other variables in plan.rs, including hidden ones.
        for (index, t) in patterns.iter().enumerate() {
            let (NamedNodePattern::NamedNode(iri), TermPattern::Variable(v)) =
                (&t.predicate, &t.object)
            else {
                continue;
            };
            if [rdf::TYPE, rdf::SUBJECT, rdf::PREDICATE, rdf::OBJECT].contains(&iri.as_ref()) {
                continue;
            }
            let mut rest: Vec<_> = patterns.iter().collect();
            rest.remove(index);
            if let Some(mut shape) = Self::statement(rest) {
                if shape.anchor.subject == t.subject {
                    shape.attribute = Some(Attribute {
                        property: iri.clone(),
                        variable: v.as_str().to_owned(),
                    });
                    return Some(shape);
                }
            }
        }
        None
    }

    fn statement(patterns: Vec<&'a TriplePattern>) -> Option<Self> {
        let (anchor, join, asserted) = match patterns.as_slice() {
            [t] if matches!(t.object, TermPattern::Triple(_)) => (*t, None, false),
            [a, b] if Embedded::describes(a, b) => (*a, None, true),
            [a, b] if Embedded::describes(b, a) => (*b, None, true),
            _ => {
                let (anchor, checks) = Join::recognize(patterns)?;
                (anchor, Some(checks), false)
            }
        };
        Some(Self {
            anchor,
            join,
            asserted,
            attribute: None,
        })
    }
}

pub(super) struct Join {
    pub subject: String,
    pub object: String,
    typed: bool,
    asserted: bool,
}

impl Join {
    /// Consume *every* pattern exactly once. Aliases and the final SELECT
    /// projection are checked with the other bound variables in plan.rs.
    fn recognize(mut rest: Vec<&TriplePattern>) -> Option<(&TriplePattern, Self)> {
        if !(3..=5).contains(&rest.len()) {
            return None;
        }
        let mut take = |predicate| {
            let i = rest.iter().position(|t| {
                matches!(&t.predicate, NamedNodePattern::NamedNode(iri) if iri.as_ref() == predicate)
            })?;
            Some(rest.remove(i))
        };
        let subject = take(rdf::SUBJECT)?;
        let anchor = take(rdf::PREDICATE)?;
        let object = take(rdf::OBJECT)?;
        let (TermPattern::Variable(_), TermPattern::Variable(s), TermPattern::Variable(o)) =
            (&anchor.subject, &subject.object, &object.object)
        else {
            return None;
        };
        if anchor.subject != subject.subject || anchor.subject != object.subject {
            return None;
        }
        let predicate = match &anchor.object {
            TermPattern::NamedNode(iri) => NamedNodePattern::NamedNode(iri.clone()),
            TermPattern::Variable(v) => NamedNodePattern::Variable(v.clone()),
            _ => return None,
        };
        let mut typed = false;
        let mut asserted = false;
        for t in rest {
            if !typed
                && t.subject == anchor.subject
                && matches!(&t.predicate, NamedNodePattern::NamedNode(iri) if iri.as_ref() == rdf::TYPE)
                && matches!(&t.object, TermPattern::NamedNode(iri) if iri.as_ref() == rdf::STATEMENT)
            {
                typed = true;
            } else if !asserted
                && t.subject == subject.object
                && t.predicate == predicate
                && t.object == object.object
            {
                asserted = true;
            } else {
                return None;
            }
        }
        Some((
            anchor,
            Self {
                subject: s.as_str().to_owned(),
                object: o.as_str().to_owned(),
                typed,
                asserted,
            },
        ))
    }

    pub fn describes(&self, anchor: &TriplePattern, triple: &TriplePattern) -> bool {
        matches!(&triple.subject, TermPattern::Variable(v) if v.as_str() == self.subject)
            && matches!(&triple.object, TermPattern::Variable(v) if v.as_str() == self.object)
            && match (&anchor.object, &triple.predicate) {
                (TermPattern::NamedNode(a), NamedNodePattern::NamedNode(b)) => a == b,
                (TermPattern::Variable(a), NamedNodePattern::Variable(b)) => a == b,
                _ => false,
            }
    }

    /// Stream the product with constant retained space and cancellation
    /// between probes. An RDF object in a description need not be a legal
    /// subject or predicate in an assertion.
    pub fn visit(
        &self,
        request: &Traversal<'_>,
        snapshot: &NamedGraphSnapshot,
        position: &NamedGraphPosition,
        record: &Quad,
        witness: Option<Source<'_>>,
        parts: Option<&Parts>,
        mut emit: impl FnMut(&Term, &Term, Option<NamedOrBlankNodeRef<'_>>) -> bool,
    ) -> Result<bool, String> {
        let graph = record.graph_name.as_ref();
        if self.typed
            && !snapshot
                .contains(QuadRef::new(
                    record.subject.as_ref(),
                    rdf::TYPE,
                    rdf::STATEMENT,
                    graph,
                ))
                .map_err(read_error)?
        {
            return Ok(true);
        }
        let mut pair = |subject: &Term, object: &Term| -> Result<bool, String> {
            request.check()?;
            if self.asserted || witness.is_some() {
                let Term::NamedNode(predicate) = &record.object else {
                    return Ok(true);
                };
                let s = match subject {
                    Term::NamedNode(node) => NamedOrBlankNodeRef::from(node.as_ref()),
                    Term::BlankNode(node) => NamedOrBlankNodeRef::from(node.as_ref()),
                    _ => return Ok(true),
                };
                if self.asserted
                    && !snapshot
                        .contains(QuadRef::new(s, predicate.as_ref(), object.as_ref(), graph))
                        .map_err(read_error)?
                {
                    return Ok(true);
                }
                if let Some(witness) = witness {
                    let triple = TripleRef::new(s, predicate.as_ref(), object.as_ref());
                    return sources(request, snapshot, triple, witness, |g| {
                        emit(subject, object, Some(g))
                    });
                }
            }
            Ok(emit(subject, object, None))
        };
        if let Some(parts) = parts {
            if let Some(fields) = parts.at(record) {
                for subject in &fields.subjects {
                    for object in &fields.objects {
                        if !pair(subject, object)? {
                            return Ok(false);
                        }
                    }
                }
            }
        } else {
            for subject in snapshot.objects(position, rdf::SUBJECT) {
                request.check()?;
                let subject = subject.map_err(read_error)?;
                for object in snapshot.objects(position, rdf::OBJECT) {
                    let object = object.map_err(read_error)?;
                    if !pair(&subject, &object)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Any,
    Only(NamedOrBlankNodeRef<'a>),
}

/// One solution per named graph that actually contains the triple.
/// A matching graph may be the very one that reported it.
pub(super) fn sources(
    request: &Traversal<'_>,
    snapshot: &NamedGraphSnapshot,
    triple: TripleRef<'_>,
    wanted: Source<'_>,
    mut emit: impl FnMut(NamedOrBlankNodeRef<'_>) -> bool,
) -> Result<bool, String> {
    if let Source::Only(name) = wanted {
        // An RDF graph is a set. One membership test is the entire
        // join for this report and name, even when other graphs agree.
        request.check()?;
        let quad = QuadRef::new(triple.subject, triple.predicate, triple.object, name);
        return Ok(!snapshot.contains(quad).map_err(read_error)? || emit(name));
    }
    for row in snapshot.assertion_sources(triple) {
        request.check()?;
        if !emit(row.map_err(read_error)?.as_ref()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_error(error: StorageError) -> String {
    format!("read SPARQL solution: {error}")
}

/// Match a triple term, e.g. ?report rdf:reifies <<( ?s ?p ?o )>>.
/// Other properties can also take a triple term as object. Only the
/// presence of another BGP pattern asks for an assertion.
pub(super) struct Embedded {
    subject: String,
    predicate: NamedNodePattern,
    object: String,
    asserted: bool,
}

impl Embedded {
    pub fn describes(anchor: &TriplePattern, assertion: &TriplePattern) -> bool {
        matches!(&anchor.object, TermPattern::Triple(t) if t.as_ref() == assertion)
    }

    pub fn recognize(t: &TriplePattern, asserted: bool) -> Option<Self> {
        let (TermPattern::Variable(s), TermPattern::Variable(o)) = (&t.subject, &t.object) else {
            return None;
        };
        Some(Self {
            subject: s.as_str().to_owned(),
            predicate: t.predicate.clone(),
            object: o.as_str().to_owned(),
            asserted,
        })
    }

    pub fn variables<'a>(&'a self, expected: &mut Vec<&'a str>) {
        expected.push(self.subject.as_str());
        if let NamedNodePattern::Variable(v) = &self.predicate {
            expected.push(v.as_str());
        }
        expected.push(self.object.as_str());
    }

    pub fn accept<'a>(
        &self,
        snapshot: &NamedGraphSnapshot,
        record: &'a Quad,
    ) -> Result<Option<&'a oxigraph::model::Triple>, String> {
        let Term::Triple(triple) = &record.object else {
            return Ok(None);
        };
        if matches!(&self.predicate, NamedNodePattern::NamedNode(iri) if iri != &triple.predicate) {
            return Ok(None);
        }
        if self.asserted
            && !snapshot
                .contains(QuadRef::new(
                    triple.subject.as_ref(),
                    triple.predicate.as_ref(),
                    triple.object.as_ref(),
                    record.graph_name.as_ref(),
                ))
                .map_err(read_error)?
        {
            return Ok(None);
        }
        Ok(Some(triple))
    }

    pub fn bind<'a>(&self, row: &mut super::Bindings<'a>, triple: &'a oxigraph::model::Triple) {
        row.put(&self.subject, &triple.subject);
        if let NamedNodePattern::Variable(v) = &self.predicate {
            row.put(v.as_str(), &triple.predicate);
        }
        row.put(&self.object, &triple.object);
    }
}

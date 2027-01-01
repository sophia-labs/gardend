//! A query-local RDF merge for multiple FROM sources, SPARQL §13.2.
//!
//! Use a small number of exact witnesses, then probe the earlier source
//! graphs. Keep one source scan open, plus a point or range lookup.
//! A blank's home is a single source. Its query-local representative
//! must be shared across patterns, including inside RDF 1.2 triple terms.
//! No term, dictionary entry or index key is written back to the store.

use crate::storage::numeric_encoder::{EncodedQuad, EncodedTerm as T, StrHash};
use crate::storage::{DecodingQuadIterator, StorageError, StorageReader};
use oxrdf::{BlankNode, GraphName};
use spareval::CancellationToken;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::rc::Rc;

#[derive(Default)]
struct BlankNames {
    forward: HashMap<(usize, T), T>,
    inverse: HashMap<T, (usize, T)>,
}

impl BlankNames {
    fn assign(&mut self, source: usize, node: &T) -> T {
        let key = (source, node.clone());
        if let Some(value) = self.forward.get(&key) {
            return value.clone();
        }
        // Use the same fresh-node facility as the SPARQL evaluator.
        let id = loop {
            let candidate = T::from(BlankNode::default().as_ref());
            if !self.inverse.contains_key(&candidate) {
                break candidate;
            }
        };
        self.inverse.insert(id.clone(), key.clone());
        self.forward.insert(key, id.clone());
        id
    }

    fn resolve(&self, source: usize, node: &T) -> Option<T> {
        let (home, raw) = self.inverse.get(node)?;
        (*home == source).then(|| raw.clone())
    }
}

fn has_blank(term: &T) -> bool {
    match term {
        T::NumericalBlankNode { .. } | T::SmallBlankNode(_) | T::BigBlankNode { .. } => true,
        #[cfg(feature = "rdf-12")]
        T::Triple(t) => has_blank(&t.subject) || has_blank(&t.object),
        _ => false,
    }
}

/// Return None when a bound blank is from a different graph. Predicates
/// in a stored triple or a triple term are always IRIs.
fn rename(term: &mut T, f: &mut impl FnMut(&T) -> Option<T>) -> Option<()> {
    match term {
        T::NumericalBlankNode { .. } | T::SmallBlankNode(_) | T::BigBlankNode { .. } => {
            *term = f(term)?;
        }
        #[cfg(feature = "rdf-12")]
        T::Triple(t) => {
            let t = std::sync::Arc::make_mut(t);
            rename(&mut t.subject, f)?;
            rename(&mut t.object, f)?;
        }
        _ => {}
    }
    Some(())
}

// One key holds three fixed-size store identifiers. Keep at most 256 KiB
// of keys and source indices per query, plus HashMap capacity and metadata.
// No strings or recursive triple terms are retained by this table.
const IRI_LIMIT: usize = 4096;
const _: () = assert!(IRI_LIMIT * size_of::<([StrHash; 3], usize)>() <= 256 * 1024);

pub(super) struct Merge {
    names: Vec<T>,
    iri_witness: RefCell<HashMap<[StrHash; 3], usize>>,
    rank: HashMap<T, usize>,
    blanks: RefCell<BlankNames>,
    cancellation: Option<CancellationToken>,
}

impl Merge {
    pub(super) fn new(names: &[GraphName], cancellation: Option<CancellationToken>) -> Rc<Self> {
        let mut rank = HashMap::new();
        let mut distinct = Vec::new();
        for name in names {
            let id = T::from(name.as_ref());
            if let std::collections::hash_map::Entry::Vacant(entry) = rank.entry(id.clone()) {
                entry.insert(distinct.len());
                distinct.push(id);
            }
        }
        Rc::new(Self {
            names: distinct,
            iri_witness: RefCell::default(),
            rank,
            blanks: RefCell::default(),
            cancellation,
        })
    }

    pub(super) fn scan<'a>(
        self: &Rc<Self>,
        reader: &Rc<StorageReader<'a>>,
        subject: Option<&T>,
        predicate: Option<&T>,
        object: Option<&T>,
    ) -> Box<Scan<'a>> {
        Box::new(Scan {
            reader: Rc::clone(reader),
            dataset: Rc::clone(self),
            subject: subject.cloned(),
            predicate: predicate.cloned(),
            object: object.cloned(),
            next_source: 0,
            first_sources: [0; 2],
            contributors: 0,
            new_ground: false,
            current: None,
            done: false,
        })
    }

    // All scans share this snapshot and the same ordered source list.
    // A previous scan proves a duplicate only with a strictly earlier
    // witness. Finding this same source again (e.g. in a join) proves
    // nothing. Use the ordinary index check then.
    fn known_iri(&self, source: usize, q: &EncodedQuad) -> Option<bool> {
        if self.names.len() <= 2 {
            return None;
        }
        let (T::NamedNode { iri_id: s }, T::NamedNode { iri_id: p }, T::NamedNode { iri_id: o }) =
            (&q.subject, &q.predicate, &q.object)
        else {
            return None;
        };
        let mut seen = self.iri_witness.borrow_mut();
        let key = [*s, *p, *o];
        if let Some(&earlier) = seen.get(&key) {
            return (earlier < source).then_some(true);
        }
        // Until saturation every fully IRI match enters this table before
        // any other duplicate check. An earlier occurrence in this scan
        // would already be here. Never evict, even between scans.
        if seen.len() < IRI_LIMIT {
            seen.insert(key, source);
            Some(false)
        } else {
            None
        }
    }

    fn check(&self) -> Result<(), StorageError> {
        if self
            .cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "SPARQL merge cancelled").into(),
            );
        }
        Ok(())
    }
}

pub(super) enum Quads<'a> {
    Stored(DecodingQuadIterator<'a>),
    Merged(Box<Scan<'a>>),
    Deferred(Box<dyn Iterator<Item = Result<EncodedQuad, StorageError>> + 'a>),
}

impl Iterator for Quads<'_> {
    type Item = Result<EncodedQuad, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Stored(quads) => quads.next(),
            Self::Merged(scan) => scan.next(),
            Self::Deferred(scan) => scan.next(),
        }
    }
}

pub(super) struct Scan<'a> {
    reader: Rc<StorageReader<'a>>,
    dataset: Rc<Merge>,
    subject: Option<T>,
    predicate: Option<T>,
    object: Option<T>,
    next_source: usize,
    // Per pattern, never shared between scans. Keep just the first two
    // sources to contribute a previously unseen ground triple. Once a
    // third contributes, SPOG handles the full prefix as before.
    first_sources: [usize; 2],
    contributors: usize,
    new_ground: bool,
    current: Option<DecodingQuadIterator<'a>>,
    done: bool,
}

impl<'a> Scan<'a> {
    fn open(&self, source: usize) -> Option<DecodingQuadIterator<'a>> {
        let mut s = self.subject.clone();
        let mut o = self.object.clone();
        for term in [s.as_mut(), o.as_mut()].into_iter().flatten() {
            if has_blank(term) {
                let blanks = self.dataset.blanks.borrow();
                rename(term, &mut |node| blanks.resolve(source, node))?;
            }
        }
        Some(self.reader.quads_for_pattern(
            s.as_ref(),
            self.predicate.as_ref(),
            o.as_ref(),
            Some(&self.dataset.names[source]),
        ))
    }

    fn seen_earlier(&self, source: usize, q: &EncodedQuad) -> Result<bool, StorageError> {
        if let Some(answer) = self.dataset.known_iri(source, q) {
            return Ok(answer);
        }
        if self.contributors == 0 {
            return Ok(false);
        }
        // Within this pattern and snapshot the contributing sources cover
        // every earlier ground match, even if many names precede them.
        if let Some(prefix) = self.first_sources.get(..self.contributors) {
            let mut key = q.clone();
            for &index in prefix {
                key.graph_name = self.dataset.names[index].clone();
                if self.reader.contains(&key)? {
                    return Ok(true);
                }
            }
        } else {
            for other in self.reader.quads_for_pattern(
                Some(&q.subject),
                Some(&q.predicate),
                Some(&q.object),
                None,
            ) {
                self.dataset.check()?;
                if self
                    .dataset
                    .rank
                    .get(&other?.graph_name)
                    .is_some_and(|&i| i < source)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn read(&mut self) -> Result<Option<EncodedQuad>, StorageError> {
        loop {
            self.dataset.check()?;
            if let Some(quad) = self.current.as_mut().and_then(Iterator::next) {
                let mut q = quad?;
                let source = self.next_source - 1;
                if has_blank(&q.subject) || has_blank(&q.object) {
                    let mut blanks = self.dataset.blanks.borrow_mut();
                    let mut assign = |node: &T| Some(blanks.assign(source, node));
                    rename(&mut q.subject, &mut assign).expect("fresh names are total");
                    rename(&mut q.object, &mut assign).expect("fresh names are total");
                } else if self.seen_earlier(source, &q)? {
                    continue;
                } else {
                    self.new_ground = true;
                }
                q.graph_name = T::DefaultGraph;
                return Ok(Some(q));
            }
            self.current = None;
            // Publish a source only at exhaustion. Probing it sooner
            // would suppress its own second and subsequent matches.
            if self.new_ground {
                if let Some(slot) = self.first_sources.get_mut(self.contributors) {
                    *slot = self.next_source - 1;
                }
                self.contributors += 1;
                self.new_ground = false;
            }
            if self.next_source == self.dataset.names.len() {
                return Ok(None);
            }
            self.current = self.open(self.next_source);
            self.next_source += 1;
        }
    }
}

impl Iterator for Scan<'_> {
    type Item = Result<EncodedQuad, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let next = self.read();
        self.done = !matches!(next, Ok(Some(_)));
        next.transpose()
    }
}

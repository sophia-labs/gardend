//! Bounded reuse for admitted read requests. The signed cursor continues
//! to identify a logical offset. A local bookmark is only a way to reach
//! that offset faster, never an authority to read or a required session.

mod cache;
mod counts;
mod parts;
mod plan;
mod statements;
mod tally;
pub(crate) use tally::reduce_counts;
#[cfg(test)]
mod tests;
mod traverse;
#[cfg(test)]
mod witnesses;

use crate::rdf_query_service::{solutions_result, SparqlQueryResult};
use crate::rdf_store_service::{graph_store_cached_quad_count, graph_store_revision};
use cache::{Cache, LOCAL};
use oxigraph::{
    sparql::CancellationToken,
    store::{NamedGraphPosition, Store},
};
use plan::{Plan, Scan};
use std::{collections::BTreeMap, sync::LazyLock};
pub(crate) use traverse::Bindings;
use traverse::Traversal;

/// A cursor has a process-local signature. The store incarnation changes
/// on eviction, the generation on Garden writes, and the sequence on any
/// RocksDB commit (including a write outside Garden's marker paths).
pub(super) fn revision(store: &Store, masked: bool) -> Option<String> {
    let generation = graph_store_revision(store)?;
    let scope = if masked { "masked" } else { "full" };
    Some(match store.storage_sequence() {
        Some((seq, ingests)) => format!("{generation}.{seq}.{ingests}.{scope}"),
        None => format!("{generation}.{scope}"),
    })
}

#[derive(Clone, Copy)]
enum Mode {
    Off,
    Seek,
    Local,
}

// Fixed for the life of the process so a cursor cannot silently switch order.
static MODE: LazyLock<Mode> =
    LazyLock::new(|| match std::env::var("GARDEN_RDF_PAGES").as_deref() {
        Ok("off" | "0") => Mode::Off,
        Ok("seek") => Mode::Seek,
        _ => Mode::Local,
    });

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wire {
    Table(&'static str),
    Graph(&'static str),
}

#[derive(Clone, PartialEq, Eq)]
struct Key {
    graph_id: String,
    query: String,
    revision: String,
    offset: usize,
    limit: usize,
    media: Option<Wire>,
}

#[derive(Clone)]
struct Bookmark {
    ordinal: usize,
    // A join may have more than one answer at a physical key. Keep
    // the last fully consumed key plus the offset in the following group.
    after: Option<NamedGraphPosition>,
    in_group: usize,
}

pub(super) struct Request<'a> {
    pub store: &'a Store,
    pub graph_id: &'a str,
    pub revision: &'a str,
    pub query: &'a str,
    pub offset: usize,
    pub limit: usize,
    pub cancel: &'a CancellationToken,
}

type Answer = Result<SparqlQueryResult, String>;

fn cache_class(plan: &Plan) -> cache::Class {
    match plan {
        Plan::Counts => cache::Class::Counts,
        Plan::Scan(p) if p.join.is_none() && matches!(p.object, plan::Object::Simple(_)) => {
            cache::Class::Scan
        }
        _ => cache::Class::Join,
    }
}

/// Only complete, admitted HTTP responses. The representation family
/// separates a graph name from query text. No public or native lookup
/// has this key. Both families draw from the same file and byte budget.
pub(crate) struct WireFrame<'a> {
    store: &'a Store,
    key: Key,
    class: cache::Class,
}

impl<'a> WireFrame<'a> {
    fn new(
        store: &'a Store,
        graph_id: &str,
        text: &str,
        limit: usize,
        media: Wire,
        class: cache::Class,
    ) -> Option<Self> {
        if !matches!(*MODE, Mode::Local) || graph_id.len() > 4096 || text.len() > 16 * 1024 {
            return None;
        }
        Some(Self {
            store,
            class,
            key: Key {
                graph_id: graph_id.to_owned(),
                query: text.to_owned(),
                revision: revision(store, false)?,
                limit,
                offset: 0,
                media: Some(media),
            },
        })
    }

    pub(crate) fn for_graph(
        store: &'a Store,
        graph_id: &str,
        name: &oxigraph::model::GraphName,
        limit: usize,
        media: &'static str,
    ) -> Option<Self> {
        use oxigraph::model::GraphName;
        if !matches!(*MODE, Mode::Local) || store.storage_sequence().is_none() {
            return None;
        }
        // An empty string cannot denote a named graph IRI. A blank node
        // cannot be addressed by a Graph Store HTTP request.
        let iri = match name {
            GraphName::DefaultGraph => "",
            GraphName::NamedNode(n) if !n.as_str().is_empty() => n.as_str(),
            _ => return None,
        };
        Self::new(
            store,
            graph_id,
            iri,
            limit,
            Wire::Graph(media),
            cache::Class::Scan,
        )
    }

    pub(crate) fn read(&self) -> Option<Vec<u8>> {
        let bytes = LOCAL.read_response(&self.key)?;
        (revision(self.store, false)? == self.key.revision).then_some(bytes)
    }

    pub(crate) fn save(&self, body: &[u8]) {
        if revision(self.store, false).as_ref() == Some(&self.key.revision) {
            LOCAL.save_response(self.key.clone(), body, self.class);
        }
    }
}

pub(crate) struct Representation<'a> {
    store: &'a Store,
    pub(crate) frame: Option<WireFrame<'a>>,
    plan: Plan,
    limit: usize,
}

impl<'a> Representation<'a> {
    pub(crate) fn for_select(
        store: &'a Store,
        graph_id: &str,
        text: &str,
        max_rows: usize,
        media: &'static str,
    ) -> Option<Self> {
        if matches!(*MODE, Mode::Off) || graph_id.len() > 4096 {
            return None;
        }
        store.storage_sequence()?;
        let plan = plan::plan(text)?;
        let frame = WireFrame::new(
            store,
            graph_id,
            text,
            max_rows,
            Wire::Table(media),
            cache_class(&plan),
        );
        Some(Self {
            store,
            frame,
            plan,
            limit: max_rows,
        })
    }

    /// Only exact range plans can produce typed bindings without the
    /// general evaluator. Counts and other complete answers still use it.
    pub(crate) fn columns(&self) -> Option<&[String]> {
        match &self.plan {
            Plan::Scan(plan) => Some(&plan.variables),
            _ => None,
        }
    }

    /// Return false on the first extra solution. The protocol must then
    /// discard the whole buffer. Never retain a half-written response.
    pub(crate) fn stream(
        &self,
        cancel: &CancellationToken,
        write: &mut dyn FnMut(Bindings<'_>) -> Result<(), String>,
    ) -> Result<bool, String> {
        let Plan::Scan(plan) = &self.plan else {
            return Err("missing named-graph scan".into());
        };
        let traversal = Traversal {
            store: self.store,
            offset: 0,
            limit: self.limit,
            cancel,
        };
        let (truncated, _) = traversal.visit(plan, None, write)?;
        Ok(!truncated)
    }
}

impl Request<'_> {
    fn key(&self) -> Key {
        Key {
            graph_id: self.graph_id.to_owned(),
            revision: self.revision.to_owned(),
            query: self.query.to_owned(),
            offset: self.offset,
            limit: self.limit,
            media: None,
        }
    }

    fn check(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            Err("read SPARQL solution: query cancelled".into())
        } else {
            Ok(())
        }
    }

    fn current(&self) -> bool {
        revision(self.store, false).as_deref() == Some(self.revision)
    }

    fn plan(&self, mode: Mode) -> Result<Option<Plan>, String> {
        if matches!(mode, Mode::Off)
            || self.store.storage_sequence().is_none()
            || self.graph_id.len() > 4096
        {
            return Ok(None);
        }
        self.check()?;
        Ok(plan::plan(self.query))
    }

    pub fn run(
        &self,
        visitor_mask: Option<&[String]>,
        fallback: impl FnOnce() -> Answer,
    ) -> Answer {
        self.scoped(visitor_mask, fallback, *MODE, || &LOCAL)
    }

    fn scoped<'c>(
        &self,
        visitor_mask: Option<&[String]>,
        fallback: impl FnOnce() -> Answer,
        mode: Mode,
        cache: impl FnOnce() -> &'c Cache,
    ) -> Answer {
        match visitor_mask {
            None => self.evaluate(fallback, cache(), mode),
            // The cursor is portable between readers of the identical
            // dataset. Use the identical row order too, replaying from
            // the start without consulting or populating even a bookmark.
            Some([]) => match self.plan(mode)? {
                Some(Plan::Scan(scan)) => {
                    let (answer, _) = self.scan(scan, None)?;
                    self.check()?;
                    if answer.truncated {
                        self.cancel.cancel();
                    }
                    Ok(answer)
                }
                _ => fallback(),
            },
            Some(_) => fallback(),
        }
    }

    fn evaluate(&self, fallback: impl FnOnce() -> Answer, cache: &Cache, mode: Mode) -> Answer {
        let Some(plan) = self.plan(mode)? else {
            return fallback();
        };
        let class = cache_class(&plan);
        let scan = matches!(plan, Plan::Scan(_));
        let disk = matches!(mode, Mode::Local) && (scan || self.offset == 0);
        if !scan && !disk {
            return fallback();
        }
        let key = self.key();
        let (result, mark) = if let Some(page) = disk.then(|| cache.read(&key)).flatten() {
            self.check()?;
            let result = self.answer(page.variables, page.rows, page.truncated)?;
            if result.truncated {
                self.cancel.cancel();
            }
            return Ok(result);
        } else {
            match plan {
                Plan::CompleteOnly | Plan::Counts => {
                    let result = fallback()?;
                    if result.truncated || result.result_type != "solutions" {
                        return Ok(result);
                    }
                    (result, None)
                }
                Plan::Scan(plan) => self.scan(plan, cache.resume(&key))?,
            }
        };
        self.check()?;
        if self.current() {
            if let Some(mark) = mark {
                cache.remember(
                    Key {
                        offset: self.offset + result.rows.len(),
                        ..key.clone()
                    },
                    mark,
                );
            }
            if disk {
                cache.save(key, &result, class);
            }
        }
        if result.truncated {
            self.cancel.cancel();
        }
        Ok(result)
    }

    fn answer(
        &self,
        variables: Vec<String>,
        rows: Vec<BTreeMap<String, String>>,
        truncated: bool,
    ) -> Answer {
        solutions_result(
            Some(self.store),
            self.query,
            Some(self.limit),
            Some(self.offset),
            variables,
            rows,
            truncated,
            graph_store_cached_quad_count(self.store),
        )
    }

    fn scan(
        &self,
        plan: Scan,
        resume: Option<Bookmark>,
    ) -> Result<(SparqlQueryResult, Option<Bookmark>), String> {
        let traversal = Traversal {
            store: self.store,
            offset: self.offset,
            limit: self.limit,
            cancel: self.cancel,
        };
        let mut rows = Vec::with_capacity(self.limit.min(4096));
        let (truncated, next) = traversal.visit(&plan, resume, &mut |row| {
            rows.push(
                row.iter()
                    .map(|(name, term)| (name.to_owned(), term.to_string()))
                    .collect(),
            );
            Ok(())
        })?;
        Ok((self.answer(plan.variables, rows, truncated)?, next))
    }
}

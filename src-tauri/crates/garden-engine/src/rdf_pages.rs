//! Bounded reuse for admitted read requests. The signed cursor continues
//! to identify a logical offset. A local bookmark is only a way to reach
//! that offset faster, never an authority to read or a required session.

mod cache;
mod counts;
mod plan;
mod statements;
#[cfg(test)]
mod tests;

use crate::rdf_query_service::{solutions_result, SparqlQueryResult};
use crate::rdf_store_service::{graph_store_cached_quad_count, graph_store_revision};
use cache::{Cache, LOCAL};
use oxigraph::{
    sparql::CancellationToken,
    store::{NamedGraphPosition, NamedGraphRange, Store},
};
use plan::{Plan, Scan};
use std::{collections::BTreeMap, sync::LazyLock};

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

#[derive(Clone, PartialEq, Eq)]
struct Key {
    graph_id: String,
    query: String,
    revision: String,
    offset: usize,
    limit: usize,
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

/// A projection can make many rows identical. Always emit one row per
/// match, formatting only the variables needed for this result.
struct Bindings<'a> {
    scan: &'a Scan,
    values: BTreeMap<String, String>,
}

impl Bindings<'_> {
    fn put(&mut self, name: &str, value: impl ToString) {
        if self.scan.project_all || self.scan.variables.iter().any(|v| v == name) {
            self.values.insert(name.to_owned(), value.to_string());
        }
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
        let class = match &plan {
            Plan::Counts => cache::Class::Counts,
            Plan::Scan(p) if p.join.is_none() && matches!(p.object, plan::Object::Simple(_)) => {
                cache::Class::Scan
            }
            _ => cache::Class::Join,
        };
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
            self.store,
            self.query,
            Some(self.limit),
            Some(self.offset),
            variables,
            rows,
            truncated,
            graph_store_cached_quad_count(self.store),
        )
    }

    /// Unordered SPARQL permits this deterministic order. It must be the
    /// same for resumed, cold and evicted pages. The first extra answer
    /// identifies the start of the next page, including within a join.
    fn scan(
        &self,
        plan: Scan,
        resume: Option<Bookmark>,
    ) -> Result<(SparqlQueryResult, Option<Bookmark>), String> {
        let snapshot = self
            .store
            .named_graph_snapshot()
            .ok_or("missing named graph snapshot")?;
        let start = resume.as_ref().map_or(0, |mark| mark.ordinal);
        let mut skip = resume.as_ref().map_or(self.offset, |mark| mark.in_group);
        let mut rows = Vec::with_capacity(self.limit.min(4096));
        let mut next = None;
        let mut truncated = false;
        'ranges: for (ordinal, graph) in plan.graphs.iter().enumerate().skip(start) {
            self.check()?;
            let mut previous = resume
                .as_ref()
                .filter(|mark| mark.ordinal == ordinal)
                .and_then(|mark| mark.after.clone());
            let range = snapshot
                .quads_after(
                    NamedGraphRange {
                        graph: graph.as_ref().map(|g| g.as_ref()),
                        subject: plan.subject.iri(),
                        predicate: plan.predicate.iri(),
                        object: plan.object.iri(),
                    },
                    previous.as_ref(),
                )
                .ok_or("invalid named graph position")?;
            for item in range {
                self.check()?;
                let (quad, position) = item.map_err(|e| format!("read SPARQL solution: {e}"))?;
                let embedded = match &plan.object {
                    plan::Object::Simple(_) => None,
                    plan::Object::Triple(pattern) => {
                        let Some(triple) = pattern.accept(&snapshot, &quad)? else {
                            continue;
                        };
                        Some((pattern, triple))
                    }
                };
                let mut in_group = 0;
                let mut emit = |extra: Option<(
                    &statements::Join,
                    &oxigraph::model::Term,
                    &oxigraph::model::Term,
                )>| {
                    if rows.len() == self.limit {
                        return false;
                    }
                    in_group += 1;
                    if skip > 0 {
                        skip -= 1;
                        return true;
                    }
                    let mut row = Bindings {
                        scan: &plan,
                        values: BTreeMap::new(),
                    };
                    plan.subject.bind(&mut row, &quad.subject);
                    plan.predicate.bind(&mut row, &quad.predicate);
                    if let Some((pattern, triple)) = embedded {
                        pattern.bind(&mut row, triple);
                    } else if let plan::Object::Simple(slot) = &plan.object {
                        slot.bind(&mut row, &quad.object);
                    }
                    if let Some(variable) = &plan.graph {
                        row.put(variable, &quad.graph_name);
                    }
                    if let Some((join, s, o)) = extra {
                        row.put(&join.subject, s);
                        row.put(&join.object, o);
                    }
                    rows.push(row.values);
                    true
                };
                let consumed = match &plan.join {
                    Some(join) => join.visit(self, &snapshot, &position, &quad, |s, o| {
                        emit(Some((join, s, o)))
                    })?,
                    None => emit(None),
                };
                if !consumed {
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
        let result = self.answer(plan.variables, rows, truncated)?;
        Ok((result, if truncated { next } else { None }))
    }
}

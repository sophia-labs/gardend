//! Gardend's in-browser RDF reader. Load explicit bytes into a fresh
//! memory store, evaluate local queries and forget it with the worker.
//! No threads, filesystem, network, credentials or graph authority.
#![forbid(unsafe_code)]

mod compact;
mod pages;
pub use pages::Pages;

// Keep one implementation of active-graph semantics on both targets.
// This module uses only the SPARQL algebra and the standard library.
#[path = "../../src-tauri/crates/garden-engine/src/named_graph_algebra.rs"]
mod named_graph_algebra;

use oxigraph::{
    io::{RdfFormat, RdfParser},
    model::NamedOrBlankNode,
    sparql::{
        results::{QueryResultsFormat, QueryResultsSerializer},
        QueryResults, SparqlEvaluator,
    },
    store::Store,
};
use std::io::{self, Write};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

fn message(e: impl ToString) -> String {
    e.to_string()
}

struct Bounded {
    bytes: Vec<u8>,
    limit: usize,
}

fn bounded(limit: usize) -> Bounded {
    Bounded {
        bytes: Vec::new(),
        limit,
    }
}

impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other(
                "The result exceeds the browser limit. Use a smaller selection.",
            ));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Bounded {
    fn finish(self) -> Result<String, String> {
        String::from_utf8(self.bytes).map_err(message)
    }
}

/// Lexical source values and row indices for the reader. Does not round
/// trip through a numeric index. A failed read returns no partial graph.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn parse(text: &str, media: &str) -> Result<String, String> {
    compact::parse(text, media)
}

// Each load has exactly one blank-node scope and no preceding graph.
// Preserve blank labels, including inside reified triples and form probes.
fn load(text: &str, format: RdfFormat, limit: usize) -> Result<Store, String> {
    if text.len() > 128 << 20 {
        return Err("The expanded dataset exceeds 128 MiB.".into());
    }
    let store = Store::new().map_err(message)?;
    let mut tx = store.start_transaction().map_err(message)?;
    let rows = RdfParser::from_format(format).for_slice(text.as_bytes());
    for (position, parsed) in rows.enumerate() {
        if position >= limit {
            return Err("Too many statements for the browser index.".into());
        }
        tx.insert(parsed.map_err(message)?.as_ref());
    }
    tx.commit().map_err(message)?;
    Ok(store)
}

/// Form probes name each source term with its own synthetic subject. The
/// caller compares these indexed values against the original source terms.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn forms(text: &str) -> Result<String, String> {
    let index = load(text, RdfFormat::NTriples, 512)?;
    let mut results = Vec::new();
    for row in index.iter() {
        let row = row.map_err(message)?;
        let NamedOrBlankNode::NamedNode(name) = row.subject else {
            return Err("Expected a form probe IRI.".into());
        };
        let id = name
            .as_str()
            .strip_prefix("urn:t:")
            .and_then(|id| id.parse::<u32>().ok())
            .ok_or("Expected a source term index.")?;
        results.push((id, compact::value(&row.object)?));
    }
    let mut bytes = bounded(64 << 20);
    serde_json::to_writer(&mut bytes, &results).map_err(message)?;
    bytes.finish()
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct Index {
    store: Store,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl Index {
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(constructor))]
    pub fn new(nquads: &str) -> Result<Self, String> {
        Ok(Self {
            store: load(nquads, RdfFormat::NQuads, 120_000)?,
        })
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(getter))]
    pub fn size(&self) -> Result<usize, String> {
        self.store.len().map_err(message)
    }

    /// SELECT or ASK, always SPARQL Results JSON. This crate has no HTTP
    /// client feature. No query or term can initiate network access.
    pub fn query(&self, text: &str) -> Result<String, String> {
        let result = self.evaluate(text)?;
        let format = QueryResultsSerializer::from_format(QueryResultsFormat::Json);
        let mut bytes = bounded(16 << 20);
        match result {
            QueryResults::Boolean(value) => {
                format
                    .serialize_boolean_to_writer(&mut bytes, value)
                    .map_err(message)?;
            }
            QueryResults::Solutions(rows) => {
                let mut writer = format
                    .serialize_solutions_to_writer(&mut bytes, rows.variables().to_vec())
                    .map_err(message)?;
                for row in rows {
                    writer.serialize(&row.map_err(message)?).map_err(message)?;
                }
                writer.finish().map_err(message)?;
            }
            QueryResults::Graph(_) => return Err("Use SELECT or ASK.".into()),
        }
        bytes.finish()
    }

    /// One evaluation and a bounded set of addressable 100-row pages.
    pub fn pages(&self, text: &str) -> Result<Pages, String> {
        Pages::from_result(self.evaluate(text)?, 16 << 20)
    }
}

impl Index {
    fn evaluate(&self, text: &str) -> Result<QueryResults<'static>, String> {
        if text.len() > 1 << 20 {
            return Err("Choose a query of at most 1 MiB.".into());
        }
        let plan = named_graph_algebra::parse(text).map_err(message)?;
        if !matches!(
            plan,
            spargebra::Query::Select { .. } | spargebra::Query::Ask { .. }
        ) {
            return Err("Use SELECT or ASK to inspect this dataset.".into());
        }
        SparqlEvaluator::new()
            .for_query(plan)
            .on_store_with_default_merge(&self.store, None)
            .execute()
            .map_err(message)
    }
}

#[cfg(test)]
mod tests;

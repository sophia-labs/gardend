//! One snapshot and one bounded response for related named graphs.
//! The singular source remains mandatory. A pre-extension engine sees a
//! normal request for that one graph, never a whole-dataset fallback.
mod recent;

use super::{
    ensure_graph_store_seeded, existing_graph_dir, open_graph_store, AppError, AppHandle,
    AppResult, RdfDumpInput,
};
use oxigraph::{
    io::{RdfFormat, RdfSerializer},
    model::NamedNodeRef,
    store::{NamedGraphRange, NamedGraphSnapshot},
};
use serde_json::{json, Value};
use std::io::{self, Write};

const MAX_GRAPHS: usize = 16;
const MAX_IRI: usize = 4096;
const MAX_NT: usize = 8 << 20;

struct Selection<'a> {
    names: Vec<NamedNodeRef<'a>>,
    previous: Option<&'a str>,
}

fn selection<'a>(input: &'a RdfDumpInput, args: &'a Value) -> Result<Selection<'a>, &'static str> {
    if !matches!(
        crate::rdf::parse_rdf_format(&input.format),
        Ok(RdfFormat::NTriples)
    ) {
        return Err("alsoGraphIris requires application/n-triples");
    }
    let more = args["alsoGraphIris"]
        .as_array()
        .filter(|v| v.len() < MAX_GRAPHS)
        .ok_or("alsoGraphIris must be an array of at most 15 graph IRIs")?;
    let first = input
        .source_graph_iri
        .as_deref()
        .ok_or("alsoGraphIris requires sourceGraphIri")?;
    let mut names = Vec::with_capacity(1 + more.len());
    for s in std::iter::once(Some(first)).chain(more.iter().map(Value::as_str)) {
        let iri = s
            .filter(|s| s.len() <= MAX_IRI)
            .and_then(|s| NamedNodeRef::new(s).ok())
            .ok_or("expected an absolute graph IRI of at most 4096 bytes")?;
        if names.contains(&iri) {
            return Err("select each graph only once");
        }
        names.push(iri);
    }
    let previous = if let Some(value) = args.get("ifGraphSetTag") {
        Some(
            value
                .as_str()
                .filter(|s| {
                    s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
                })
                .ok_or("invalid ifGraphSetTag")?,
        )
    } else {
        None
    };
    Ok(Selection { names, previous })
}

struct Limited {
    bytes: Vec<u8>,
    remaining: usize,
    full: bool,
}

impl Write for Limited {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.remaining {
            self.full = true;
            return Err(io::Error::other("graph set too large"));
        }
        self.bytes.extend_from_slice(data);
        self.remaining -= data.len();
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn field(tag: &mut blake3::Hasher, bytes: &[u8]) {
    tag.update(&(bytes.len() as u64).to_le_bytes());
    tag.update(bytes);
}

fn split() -> Value {
    json!({"splitRequired":true})
}

fn groups(
    snapshot: &NamedGraphSnapshot,
    graph_id: &str,
    selected: &Selection<'_>,
    budget: usize,
) -> Result<Value, String> {
    // Only actual authorized content determines the validator. A store
    // sequence number would be ambiguous across a cold reopen.
    let mut tag = blake3::Hasher::new();
    tag.update(b"garden-graph-set-nt-v1\0");
    field(&mut tag, graph_id.as_bytes());
    let mut graphs = Vec::with_capacity(selected.names.len());
    let mut out = Limited {
        bytes: Vec::new(),
        remaining: budget,
        full: false,
    };
    for &iri in &selected.names {
        let rows = snapshot
            .quads_after(
                NamedGraphRange {
                    graph: Some(iri),
                    ..NamedGraphRange::default()
                },
                None,
            )
            .ok_or("the store cannot read this graph range")?;
        let mut triples = 0usize;
        {
            let mut serializer =
                RdfSerializer::from_format(RdfFormat::NTriples).for_writer(&mut out);
            for item in rows {
                let (quad, _) = item.map_err(|e| format!("read graph set: {e}"))?;
                if let Err(e) = serializer.serialize_triple(quad.as_ref()) {
                    drop(serializer);
                    if out.full {
                        return Ok(split());
                    }
                    return Err(format!("encode graph set: {e}"));
                }
                triples += 1;
            }
            if let Err(e) = serializer.finish() {
                if out.full {
                    return Ok(split());
                }
                return Err(format!("finish graph set: {e}"));
            }
        }
        field(&mut tag, iri.as_str().as_bytes());
        field(&mut tag, &out.bytes);
        let data = String::from_utf8(std::mem::take(&mut out.bytes))
            .map_err(|e| format!("invalid UTF-8 in graph set: {e}"))?;
        graphs.push(json!({"sourceGraphIri":iri.as_str(), "tripleCount":triples, "data":data}));
    }
    let tag = tag.finalize().to_hex().to_string();
    if selected.previous == Some(tag.as_str()) {
        Ok(json!({"unchanged":true, "graphSetTag":tag}))
    } else {
        Ok(json!({"mediaType":"application/n-triples", "graphSetTag":tag, "graphs":graphs}))
    }
}

pub(super) fn dump(app: AppHandle, input: &RdfDumpInput, args: &Value) -> AppResult<Value> {
    let selected = selection(input, args).map_err(AppError::validation)?;
    let dir = existing_graph_dir(&app, &input.graph_id).map_err(AppError::storage)?;
    ensure_graph_store_seeded(&dir).map_err(AppError::rdf)?;
    let store = open_graph_store(&dir).map_err(AppError::rdf)?;
    let key = recent::Key::observe(&store, &input.graph_id, &selected);
    if let (Some(known), Some(tag)) = (&key, selected.previous) {
        if known.confirms(&store, tag) {
            return Ok(json!({"unchanged":true, "graphSetTag":tag}));
        }
    }
    let Some(snapshot) = store.named_graph_snapshot() else {
        // The in-memory backend lacks physical ranges. Never assemble
        // what looks like one answer from independent snapshots.
        return Ok(split());
    };
    let answer = groups(&snapshot, &input.graph_id, &selected, MAX_NT).map_err(AppError::rdf)?;
    if let (Some(key), Some(tag)) = (key, answer["graphSetTag"].as_str()) {
        key.publish(&store, tag);
    }
    Ok(answer)
}

#[cfg(test)]
mod tests;

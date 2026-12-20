//! Make one pass over the RDF parser, then cross the WASM boundary once.
//! Intern the *parsed* terms before Oxigraph's value-oriented indexing.
use crate::bounded;
use oxigraph::{
    io::{RdfFormat, RdfParser},
    model::{GraphName, Literal, NamedOrBlankNode, Term},
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

const MAX_INPUT: usize = 16_000_000;
const MAX_ROWS: usize = 120_000;
const MAX_TEXT: usize = 48 << 20;
const MAX_WIRE: usize = 64 << 20;

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Value {
    Node(&'static str, String),
    Literal(&'static str, String, String, String),
}

fn language(literal: &Literal) -> String {
    let mut tag = literal.language().unwrap_or("").to_owned();
    if let Some(direction) = literal.direction() {
        tag.push_str("--");
        tag.push_str(&direction.to_string());
    }
    tag
}

// The file reader uses the same canonical spelling in JS (rdf-terms.ts).
// A triple term describes a triple. It never adds a row of its own.
fn spelling(term: &Term, depth: usize) -> Result<String, String> {
    Ok(match term {
        Term::Triple(t) => {
            if depth >= 32 {
                return Err("A triple term has more than 32 levels.".into());
            }
            format!(
                "<<( {} {} {} )>>",
                t.subject,
                t.predicate,
                spelling(&t.object, depth + 1)?
            )
        }
        Term::Literal(lit) => {
            let mut s = serde_json::to_string(lit.value()).map_err(|e| e.to_string())?;
            if lit.language().is_some() {
                s.push('@');
                s.push_str(&language(lit));
            } else if lit.datatype().as_str() != "http://www.w3.org/2001/XMLSchema#string" {
                s.push_str("^^");
                s.push_str(&lit.datatype().to_string());
            }
            s
        }
        _ => term.to_string(),
    })
}

pub(crate) fn value(term: &Term) -> Result<Value, String> {
    Ok(match term {
        Term::NamedNode(n) => Value::Node("i", n.as_str().to_owned()),
        Term::BlankNode(b) => Value::Node("b", b.as_str().to_owned()),
        Term::Literal(lit) => Value::Literal(
            "l",
            lit.value().to_owned(),
            language(lit),
            lit.datatype().as_str().to_owned(),
        ),
        Term::Triple(_) => Value::Node("t", spelling(term, 0)?),
    })
}

#[derive(Default, Serialize)]
struct File {
    terms: Vec<Value>,
    graphs: Vec<(String, u32)>,
    rows: Vec<[u32; 4]>,
}

#[derive(Default)]
struct Interner {
    terms: HashMap<Term, u32>,
    names: HashMap<GraphName, u32>,
    text: usize,
    file: File,
}

impl Interner {
    fn charge(&mut self, n: usize) -> Result<(), String> {
        self.text = self.text.saturating_add(n);
        if self.text > MAX_TEXT {
            return Err("Expanded RDF terms exceed 48 MiB. Open a smaller selection.".into());
        }
        Ok(())
    }

    fn intern(&mut self, term: Term) -> Result<u32, String> {
        if let Some(&id) = self.terms.get(&term) {
            return Ok(id);
        }
        let atom = value(&term)?;
        self.charge(match &atom {
            Value::Node(_, s) => s.len(),
            Value::Literal(_, s, lang, dt) => s.len() + lang.len() + dt.len(),
        })?;
        let id = self.file.terms.len() as u32;
        self.file.terms.push(atom);
        self.terms.insert(term, id);
        Ok(id)
    }

    fn graph(&mut self, g: GraphName) -> Result<u32, String> {
        if let Some(&id) = self.names.get(&g) {
            return Ok(id);
        }
        let name = match &g {
            GraphName::DefaultGraph => String::new(),
            GraphName::BlankNode(b) => b.to_string(),
            GraphName::NamedNode(n) => n.as_str().to_owned(),
        };
        self.charge(name.len())?;
        let id = self.file.graphs.len() as u32;
        self.file.graphs.push((name, 0));
        self.names.insert(g, id);
        Ok(id)
    }
}

pub(crate) fn parse(text: &str, media: &str) -> Result<String, String> {
    if text.len() > MAX_INPUT {
        return Err("Choose a file up to 16 MB.".into());
    }
    let format = match media {
        "application/n-quads" => RdfFormat::NQuads,
        "application/n-triples" => RdfFormat::NTriples,
        "text/turtle" => RdfFormat::Turtle,
        "application/trig" => RdfFormat::TriG,
        _ => return Err("Choose N-Quads, N-Triples, Turtle or TriG.".into()),
    };
    let mut index = Interner::default();
    let mut seen = HashSet::new();
    for item in RdfParser::from_format(format).for_slice(text.as_bytes()) {
        let q = item.map_err(|e| e.to_string())?;
        let graph = index.graph(q.graph_name)?;
        let row = [
            index.intern(match q.subject {
                NamedOrBlankNode::NamedNode(n) => Term::NamedNode(n),
                NamedOrBlankNode::BlankNode(b) => Term::BlankNode(b),
            })?,
            index.intern(Term::NamedNode(q.predicate))?,
            index.intern(q.object)?,
            graph,
        ];
        if seen.insert(row) {
            if index.file.rows.len() >= MAX_ROWS {
                return Err("Choose a file with at most 120,000 statements.".into());
            }
            index.file.rows.push(row);
            index.file.graphs[graph as usize].1 += 1;
        }
    }
    if index.file.rows.is_empty() {
        return Err("The file contains no statements.".into());
    }
    let file = index.file;
    drop(index.terms);
    drop(index.names);
    drop(seen);
    let mut bytes = bounded(MAX_WIRE);
    serde_json::to_writer(&mut bytes, &file).map_err(|e| e.to_string())?;
    bytes.finish()
}

//! Read-only SPARQL Protocol responses. One blocking worker owns admission,
//! the snapshot and serialization. An oversized answer is refused before
//! the first HTTP byte. The native JSON API retains its cursors.

#[cfg(test)]
mod tests;

use crate::{
    app_error::{AppError, AppResult},
    app_runtime::AppHandle,
    sparql_admission::{run_admitted_graph_read, ExternalSparqlOptions},
};
use oxigraph::{
    io::{RdfFormat, RdfSerializer},
    model::{BlankNode, GraphName, NamedNode, Triple},
    sparql::{
        results::{QueryResultsFormat, QueryResultsSerializer},
        CancellationToken, QueryResults, SparqlEvaluator,
    },
    store::Store,
};
use spargebra::{algebra::QueryDataset, Query};
use std::io::{self, Write};

pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// The HTTP layer resolves Accept preferences separately for each family.
/// None means that none of our representations in this family is acceptable.
pub struct ProtocolQuery {
    pub text: String,
    pub dataset: Option<QueryDataset>,
    pub solutions: Option<QueryResultsFormat>,
    pub graph: Option<RdfFormat>,
}

pub const RESULT_FORMATS: [QueryResultsFormat; 4] = [
    QueryResultsFormat::Json,
    QueryResultsFormat::Xml,
    QueryResultsFormat::Tsv,
    QueryResultsFormat::Csv,
];
pub const GRAPH_FORMATS: [RdfFormat; 3] =
    [RdfFormat::NTriples, RdfFormat::Turtle, RdfFormat::RdfXml];

pub enum Read {
    Query(ProtocolQuery),
    Graph {
        name: GraphName,
        format: Option<RdfFormat>,
    },
    Description {
        endpoint: NamedNode,
        format: Option<RdfFormat>,
    },
}

#[derive(Debug)]
pub enum Reply {
    Absent,
    Complete {
        media_type: &'static str,
        body: Vec<u8>,
    },
    NotAcceptable,
    OverLimit,
}

pub async fn read(app: AppHandle, graph_id: String, request: Read) -> AppResult<Reply> {
    // The public evaluator has a separate graph mask. Public requests
    // must use the native service, even if they currently hide no graphs.
    if crate::public_request::current_public_request().is_some() {
        return Err(AppError::validation(
            "SPARQL Protocol requires private graph access",
        ));
    }
    let source = graph_id.clone();
    run_admitted_graph_read(
        app,
        graph_id,
        ExternalSparqlOptions::default(),
        move |store, max_rows, token| match &request {
            Read::Query(q) => read_query(store, &source, q, max_rows, token),
            Read::Graph { name, format } => {
                read_graph(store, &source, name, *format, max_rows, token)
            }
            Read::Description { endpoint, format } => describe(endpoint, *format, token),
        },
    )
    .await
}

#[derive(Clone, Copy)]
enum Output {
    Table(QueryResultsFormat),
    Graph(RdfFormat),
}

impl Output {
    fn media_type(self) -> &'static str {
        match self {
            Self::Table(format) => format.media_type(),
            Self::Graph(format) => format.media_type(),
        }
    }
}

/// A protocol dataset overrides the text. Without an override the same
/// allowlist as the native reader may reuse a complete, bounded SELECT.
/// No operation that changes the meaning of Accept or the byte ceiling
/// can be added here without also accounting for it in the cache key.
fn read_query(
    store: &Store,
    graph_id: &str,
    q: &ProtocolQuery,
    max_rows: usize,
    token: CancellationToken,
) -> AppResult<Reply> {
    let Some(format) = q.solutions.filter(|_| q.dataset.is_none()) else {
        return evaluate(store, q, max_rows, MAX_RESPONSE_BYTES, token);
    };
    let media_type = format.media_type();
    let Some(plan) = crate::rdf_pages::Representation::for_select(
        store, graph_id, &q.text, max_rows, media_type,
    ) else {
        return evaluate(store, q, max_rows, MAX_RESPONSE_BYTES, token);
    };
    complete_response(plan.frame.as_ref(), media_type, token, |token| {
        if let Some(columns) = plan.columns() {
            stream_range(&plan, columns, format, MAX_RESPONSE_BYTES, token)
        } else {
            evaluate(store, q, max_rows, MAX_RESPONSE_BYTES, token)
        }
    })
}
fn complete_response(
    frame: Option<&crate::rdf_pages::WireFrame<'_>>,
    media_type: &'static str,
    token: CancellationToken,
    generate: impl FnOnce(CancellationToken) -> AppResult<Reply>,
) -> AppResult<Reply> {
    if token.is_cancelled() {
        return Err(AppError::rdf("SPARQL query cancelled"));
    }
    let Some(frame) = frame else {
        return generate(token);
    };
    if let Some(body) = frame.read() {
        if token.is_cancelled() {
            return Err(AppError::rdf("SPARQL query cancelled"));
        }
        return Ok(Reply::Complete { media_type, body });
    }
    let reply = generate(token.clone())?;
    if let Reply::Complete {
        media_type: actual,
        body,
    } = &reply
    {
        if *actual == media_type && !token.is_cancelled() {
            frame.save(body);
        }
    }
    Ok(reply)
}

/// Pass borrowed terms directly to the same W3C serializer as the
/// evaluator. The only retained rows are bytes in the bounded response.
fn stream_range(
    plan: &crate::rdf_pages::Representation<'_>,
    columns: &[String],
    format: QueryResultsFormat,
    max_bytes: usize,
    token: CancellationToken,
) -> AppResult<Reply> {
    use oxigraph::model::{Variable, VariableRef};
    bounded(Output::Table(format), max_bytes, token.clone(), |buffer| {
        let variables = columns
            .iter()
            .cloned()
            .map(Variable::new_unchecked)
            .collect();
        let write_error =
            |e: io::Error| AppError::serialization(format!("write SPARQL results: {e}"));
        let mut writer = QueryResultsSerializer::from_format(format)
            .serialize_solutions_to_writer(buffer, variables)
            .map_err(write_error)?;
        let complete = plan
            .stream(&token, &mut |row| {
                writer
                    .serialize(
                        row.iter()
                            .map(|(name, term)| (VariableRef::new_unchecked(name), term)),
                    )
                    .map_err(|e| format!("write SPARQL result: {e}"))
            })
            .map_err(AppError::rdf)?;
        if complete {
            writer.finish().map_err(write_error)?;
        }
        Ok(complete)
    })
}

fn evaluate(
    store: &Store,
    request: &ProtocolQuery,
    max_rows: usize,
    max_bytes: usize,
    token: CancellationToken,
) -> AppResult<Reply> {
    let mut parsed = crate::named_graph_algebra::parse(&request.text)
        .map_err(|e| AppError::validation(format!("parse SPARQL query: {e}")))?;
    let (dataset, output) = match &mut parsed {
        Query::Select { dataset, .. } | Query::Ask { dataset, .. } => {
            (dataset, request.solutions.map(Output::Table))
        }
        Query::Construct { dataset, .. } | Query::Describe { dataset, .. } => {
            (dataset, request.graph.map(Output::Graph))
        }
    };
    let Some(output) = output else {
        return Ok(Reply::NotAcceptable);
    };
    // W3C SPARQL Protocol §2.1.4. A protocol dataset replaces both lists,
    // including an explicitly empty side. Never splice user IRIs into text.
    if let Some(override_set) = &request.dataset {
        *dataset = Some(override_set.clone());
    }
    crate::rdf_pages::reduce_counts(store, &mut parsed, request.text.len(), &token)
        .map_err(AppError::rdf)?;
    // The SHACL toolkit enables Oxigraph's HTTP client in this build.
    // The private data endpoint still has no federation or egress.
    let answer = SparqlEvaluator::new()
        .without_default_http_service_handler()
        .with_cancellation_token(token.clone())
        .for_query(parsed)
        .on_store_with_default_merge(store, Some(token.clone()))
        .execute()
        .map_err(query_error)?;
    bounded(output, max_bytes, token, |buffer| {
        serialize(answer, output, max_rows, buffer)
    })
}

fn bounded(
    output: Output,
    max_bytes: usize,
    token: CancellationToken,
    encode: impl FnOnce(&mut Bounded<'_>) -> AppResult<bool>,
) -> AppResult<Reply> {
    let mut buffer = Bounded {
        bytes: Vec::new(),
        max_bytes,
        overflow: false,
        token: &token,
    };
    let outcome = encode(&mut buffer);
    if buffer.overflow || matches!(outcome, Ok(false)) {
        token.cancel();
        return Ok(Reply::OverLimit);
    }
    outcome?;
    Ok(Reply::Complete {
        media_type: output.media_type(),
        body: buffer.bytes,
    })
}

/// Standard clients receive a single complete result. Keep only the
/// bounded wire representation, never a second table of lexical strings.
struct Bounded<'a> {
    bytes: Vec<u8>,
    max_bytes: usize,
    overflow: bool,
    token: &'a CancellationToken,
}

impl Write for Bounded<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.token.is_cancelled() {
            return Err(io::Error::other("SPARQL query cancelled"));
        }
        if bytes.len() > self.max_bytes - self.bytes.len() {
            self.overflow = true;
            return Err(io::Error::other("SPARQL response exceeds byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn query_error(error: oxigraph::sparql::QueryEvaluationError) -> AppError {
    use oxigraph::sparql::QueryEvaluationError::*;
    match error {
        UnsupportedService(_) | InvalidServiceName(_) | UnboundService => {
            AppError::validation("external SERVICE is disabled on this endpoint")
        }
        _ => AppError::rdf(format!("execute SPARQL query: {error}")),
    }
}

fn serialize(
    answer: QueryResults<'_>,
    output: Output,
    max_rows: usize,
    buffer: &mut Bounded<'_>,
) -> AppResult<bool> {
    let write_error = |e: io::Error| AppError::serialization(format!("write SPARQL results: {e}"));
    match (answer, output) {
        (QueryResults::Boolean(value), Output::Table(format)) => {
            QueryResultsSerializer::from_format(format)
                .serialize_boolean_to_writer(buffer, value)
                .map_err(write_error)?;
        }
        (QueryResults::Solutions(rows), Output::Table(format)) => {
            let mut writer = QueryResultsSerializer::from_format(format)
                .serialize_solutions_to_writer(buffer, rows.variables().to_vec())
                .map_err(write_error)?;
            for (i, row) in rows.enumerate() {
                let row = row.map_err(query_error)?;
                if i >= max_rows {
                    return Ok(false);
                }
                writer.serialize(&row).map_err(write_error)?;
            }
            writer.finish().map_err(write_error)?;
        }
        (QueryResults::Graph(triples), Output::Graph(format)) => {
            return serialize_graph(
                triples.map(|r| r.map_err(query_error)),
                format,
                max_rows,
                buffer,
            );
        }
        _ => return Err(AppError::internal("SPARQL response family changed")),
    }
    Ok(true)
}

fn read_graph(
    store: &Store,
    graph_id: &str,
    name: &GraphName,
    format: Option<RdfFormat>,
    max_rows: usize,
    token: CancellationToken,
) -> AppResult<Reply> {
    let Some(format) = format else {
        return Ok(Reply::NotAcceptable);
    };
    let media = format.media_type();
    let frame = crate::rdf_pages::WireFrame::for_graph(store, graph_id, name, max_rows, media);
    complete_response(frame.as_ref(), media, token, |token| {
        let error = |e| AppError::rdf(format!("read RDF graph: {e}"));
        let Some(quads) = store.graph_quads(name.as_ref()).map_err(error)? else {
            return Ok(Reply::Absent);
        };
        let triples = quads.map(|q| q.map(Triple::from).map_err(error));
        bounded(Output::Graph(format), MAX_RESPONSE_BYTES, token, |buffer| {
            serialize_graph(triples, format, max_rows, buffer)
        })
    })
}

// A small, fixed service description. Never enumerate graph names or
// advertise update, federation, a union default graph or general inference.
fn describe(
    endpoint: &NamedNode,
    format: Option<RdfFormat>,
    token: CancellationToken,
) -> AppResult<Reply> {
    let Some(format) = format else {
        return Ok(Reply::NotAcceptable);
    };
    let subject = BlankNode::default();
    let sd = |suffix: &str| {
        NamedNode::new_unchecked(format!(
            "http://www.w3.org/ns/sparql-service-description#{suffix}"
        ))
    };
    let mut triples = vec![
        Triple::new(
            subject.clone(),
            oxigraph::model::vocab::rdf::TYPE,
            sd("Service"),
        ),
        Triple::new(subject.clone(), sd("endpoint"), endpoint.clone()),
        Triple::new(
            subject.clone(),
            sd("supportedLanguage"),
            sd("SPARQL11Query"),
        ),
    ];
    for iri in RESULT_FORMATS
        .map(QueryResultsFormat::iri)
        .into_iter()
        .chain(GRAPH_FORMATS.map(RdfFormat::iri))
    {
        triples.push(Triple::new(
            subject.clone(),
            sd("resultFormat"),
            NamedNode::new_unchecked(iri),
        ));
    }
    // Metadata has a fixed cost independent of the store's query row cap.
    let size = triples.len();
    bounded(Output::Graph(format), MAX_RESPONSE_BYTES, token, |buffer| {
        serialize_graph(triples.into_iter().map(Ok), format, size, buffer)
    })
}

fn serialize_graph(
    rows: impl Iterator<Item = AppResult<Triple>>,
    format: RdfFormat,
    max_rows: usize,
    buffer: &mut Bounded<'_>,
) -> AppResult<bool> {
    let error = |e: io::Error| AppError::serialization(format!("write RDF graph: {e}"));
    let mut writer = RdfSerializer::from_format(format).for_writer(buffer);
    for (i, triple) in rows.enumerate() {
        let triple = triple?;
        if i >= max_rows {
            return Ok(false);
        }
        writer.serialize_triple(&triple).map_err(error)?;
    }
    writer.finish().map_err(error)?;
    Ok(true)
}

//! Opt-in dataset placement and literal fidelity for user RDF loads.
//!
//! Leave the single-graph loader and its default target intact. The dataset
//! loader already checks every inline destination before seeding and again
//! before opening the write transaction. Loading a dataset adds quads to
//! each supplied graph. It neither replaces a graph nor creates empty names.

use super::{
    load_rdf_dataset_service, load_rdf_service, AppError, AppHandle, AppResult, MutationResult,
    RdfLoadInput,
};
use crate::rdf::parse_rdf_format;
use oxigraph::{
    io::RdfParser,
    model::{vocab::rdf, BlankNode, GraphName, Literal, NamedOrBlankNode, Quad, Term},
    store::{StorageError, Store},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RdfLoadOptions {
    pub preserve_graphs: bool,
    pub reject_normalized_literals: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdfLoadReceipt {
    #[serde(flatten)]
    pub result: MutationResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dataset_mode: Option<bool>,
    /// Occurrences in the parser's stream, before RDF set deduplication.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_literals: Option<usize>,
}

impl RdfLoadOptions {
    fn preflight(self, input: &RdfLoadInput) -> AppResult<Option<usize>> {
        if self.preserve_graphs && input.target_graph_iri.is_some() {
            return Err(AppError::validation(
                "preserveGraphs and targetGraphIri are mutually exclusive",
            ));
        }
        self.reject_normalized_literals
            .then(|| check_literals(input, self.preserve_graphs))
            .transpose()
    }

    pub fn load(self, app: AppHandle, input: RdfLoadInput) -> AppResult<RdfLoadReceipt> {
        let checked_literals = self.preflight(&input)?;
        let result = if self.preserve_graphs {
            load_rdf_dataset_service(app, input)?
        } else {
            load_rdf_service(app, input)?
        };
        Ok(RdfLoadReceipt {
            result,
            dataset_mode: self.preserve_graphs.then_some(true),
            checked_literals,
        })
    }
}

const MAX_BATCH: usize = 256;
const MAX_TEXT: usize = 256 * 1024;

fn check_literals(input: &RdfLoadInput, dataset: bool) -> AppResult<usize> {
    let format = parse_rdf_format(&input.format).map_err(AppError::validation)?;
    let mut parser = RdfParser::from_format(format);
    if let Some(base) = input.base_iri.as_deref().filter(|v| !v.trim().is_empty()) {
        parser = parser
            .with_base_iri(base)
            .map_err(|e| AppError::validation(format!("invalid base IRI: {e}")))?;
    }
    if !dataset {
        parser = parser.without_named_graphs();
    }
    let mut batch = Vec::new();
    let mut bytes = 0;
    let mut checked = 0;
    for (index, quad) in parser.for_slice(input.data.as_bytes()).enumerate() {
        let quad = quad.map_err(|e| AppError::validation(format!("parse RDF: {e}")))?;
        let mut term = quad.object;
        // Subjects and predicates cannot be literals. A nested object
        // chain can end in at most one. Preserve the outer quad position.
        while let Term::Triple(t) = term {
            term = t.object;
        }
        if let Term::Literal(value) = term {
            bytes += value.value().len()
                + value.datatype().as_str().len()
                + value.language().map_or(0, str::len);
            batch.push((index + 1, value));
            checked += 1;
            if batch.len() >= MAX_BATCH || bytes >= MAX_TEXT {
                probe(&batch)?;
                batch.clear();
                bytes = 0;
            }
        }
    }
    probe(&batch)?;
    Ok(checked)
}

fn storage(error: StorageError) -> AppError {
    AppError::rdf(format!("check literal storage: {error}"))
}

/// Feed only literals into the same Oxigraph term encoder as the durable
/// indexes. Unique subjects prevent two different inputs from silently
/// collapsing. The probe has no connection to the user's graph or journal.
/// Each batch has a bounded number of literals and a text budget, plus at
/// most one input term. Sorted input order determines the first error.
fn probe(batch: &[(usize, Literal)]) -> AppResult<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let store = Store::new().map_err(storage)?;
    store
        .extend(batch.iter().enumerate().map(|(i, (_, value))| {
            Quad::new(
                BlankNode::new_from_unique_id(i as u128 + 1),
                rdf::OBJECT,
                value.clone(),
                GraphName::DefaultGraph,
            )
        }))
        .map_err(storage)?;
    let invalid = || AppError::rdf("unexpected literal validation result");
    let mut seen = [false; MAX_BATCH];
    let mut first = None;
    for item in store.iter() {
        let quad = item.map_err(storage)?;
        let (NamedOrBlankNode::BlankNode(node), Term::Literal(actual)) =
            (quad.subject, quad.object)
        else {
            return Err(invalid());
        };
        let position = node
            .as_ref()
            .unique_id()
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|n| n.checked_sub(1))
            .ok_or_else(invalid)?;
        let (line, expected) = batch.get(position).ok_or_else(invalid)?;
        if std::mem::replace(&mut seen[position], true) {
            return Err(invalid());
        }
        if *expected != actual && first.is_none_or(|i| *line < i) {
            first = Some(*line);
        }
    }
    if !seen[..batch.len()].iter().all(|v| *v) {
        return Err(invalid());
    }
    if let Some(line) = first {
        return Err(AppError::validation(format!(
            "storage would change the parsed literal in quad {line}. No input quads were loaded. Check spelling and datatype or disable rejectNormalizedLiterals to allow normalization."
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input(data: &str) -> RdfLoadInput {
        RdfLoadInput {
            graph_id: "editions".into(),
            data: data.into(),
            format: "nq".into(),
            base_iri: None,
            target_graph_iri: None,
        }
    }

    const STRICT: RdfLoadOptions = RdfLoadOptions {
        preserve_graphs: true,
        reject_normalized_literals: true,
    };

    #[test]
    fn load_flags_are_opt_in_and_never_coerce_strings() {
        let old = RdfLoadOptions::deserialize(&json!({"graphId": "x", "data":"junk"})).unwrap();
        assert!(!old.preserve_graphs);
        assert_eq!(old.preflight(&input("junk")).unwrap(), None);
        assert!(RdfLoadOptions::deserialize(&json!({"preserveGraphs": "false"})).is_err());
        assert!(RdfLoadOptions::deserialize(&json!({"rejectNormalizedLiterals": 1})).is_err());
        let mut conflict = input("");
        conflict.target_graph_iri = Some("urn:destination".into());
        assert!(STRICT.preflight(&conflict).is_err());
        let receipt = RdfLoadReceipt {
            result: MutationResult {
                ok: true,
                quad_count: 7,
            },
            dataset_mode: None,
            checked_literals: None,
        };
        assert_eq!(
            serde_json::to_value(receipt).unwrap(),
            json!({"ok":true,"quadCount":7})
        );
    }

    #[test]
    fn one_bad_literal_refuses_the_input_including_in_nested_triples() {
        let start = r#"<urn:s> <urn:p> <urn:o> <urn:photo> .
<urn:b> <urn:p> "1"^^<http://www.w3.org/2001/XMLSchema#integer> <urn:letter> ."#;
        assert_eq!(STRICT.preflight(&input(start)).unwrap(), Some(1));
        for changed in [
            r#""001"^^<http://www.w3.org/2001/XMLSchema#integer>"#,
            r#""1"^^<http://www.w3.org/2001/XMLSchema#positiveInteger>"#,
            r#""1"^^<http://www.w3.org/2001/XMLSchema#boolean>"#,
            r#"<<( <urn:r> <urn:term> <<( <urn:y> <urn:p> "01.0"^^<http://www.w3.org/2001/XMLSchema#decimal> )>> )>>"#,
        ] {
            let data = format!("{start}\n<urn:b> <urn:p> {changed} <urn:letter> .");
            let error = STRICT.preflight(&input(&data)).unwrap_err();
            assert!(error.message_ref().contains("quad 3"), "{error:?}");
            assert!(!error.message_ref().contains(changed));
        }
    }

    #[test]
    fn batch_edges_and_rdf_set_collapse_do_not_hide_changes() {
        let row = "<urn:a> <urn:p> \"x\"@en <urn:w> .\n";
        let large = format!("<urn:a> <urn:p> \"{}\" .\n", "x".repeat(MAX_TEXT + 1));
        let mut source = row.repeat(2 * MAX_BATCH + 1);
        source.push_str(&large);
        assert_eq!(
            STRICT.preflight(&input(&source)).unwrap(),
            Some(2 * MAX_BATCH + 2)
        );
        source.push_str("<urn:x> <urn:p> \"00\"^^<http://www.w3.org/2001/XMLSchema#integer> .");
        let error = STRICT.preflight(&input(&source)).unwrap_err();
        assert!(error
            .message_ref()
            .contains(&format!("quad {}", 2 * MAX_BATCH + 3)));
    }

    #[test]
    fn literal_guard_is_orthogonal_to_graph_placement() {
        let single = RdfLoadOptions {
            preserve_graphs: false,
            ..STRICT
        };
        let named = input("<urn:s> <urn:p> \"001\" <urn:g> .");
        assert!(single.preflight(&named).is_err());
        assert_eq!(STRICT.preflight(&named).unwrap(), Some(1));
        let mut turtle = input("<s> <p> \"001\" .");
        turtle.format = "turtle".into();
        turtle.base_iri = Some("https://example.org/".into());
        assert_eq!(single.preflight(&turtle).unwrap(), Some(1));
        assert!(single.preflight(&input("malformed")).is_err());
    }
}

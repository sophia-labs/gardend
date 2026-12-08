//! Write-time discipline for the values of typed objects (E1 of the
//! humanities revision, plans/2026-12-08-tragoedie-trauerspiel): controlled
//! values (`oneOf` on a `string` field) and typed links (`datatype: "link"`
//! with `to`).
//!
//! Both run on the generic plan path every generic write shares
//! (`spine::gather_and_plan`): [`one_of_problems`] inside
//! `planner::plan_generic_compute`, [`check_links`] right after it, where the
//! store is open. `emporium_write` plans before it branches on `dry_run`, so a
//! dry run and a real write reach the same verdict. Every problem of a batch
//! is named at once, each with the record, the field, what was given and
//! what would do.

use std::collections::{BTreeMap, BTreeSet};

use oxigraph::model::{NamedNode, NamedNodeRef};
use oxigraph::store::Store;
use serde_json::{Map, Value as Json};

use crate::emporium::contract::{ClassSpec, Datatype, PredicateSpec, VocabularyContract};
use crate::emporium::schemas::GenericRecordIn;
use crate::emporium::terms::{PlanError, Term, Triple, RETRACTED_AT_PRED};
use crate::emporium::type_catalog::{class_iri, predicate_key};

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
/// At most this many problems are listed in one refusal; the rest are counted.
const MAX_LISTED: usize = 40;

/// Levenshtein distance, by characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1)
                .min(row[j] + 1)
                .min(diagonal + usize::from(ca != *cb));
            diagonal = above;
        }
    }
    row[b.len()]
}

/// The candidate closest to `given`, when it is close enough to be a slip:
/// the same word in another case, or at most two edits away (a third of the
/// word, for a long one). The first of equally close candidates wins.
pub(crate) fn nearest<'a, S: AsRef<str>>(given: &str, candidates: &'a [S]) -> Option<&'a str> {
    let given = given.trim().to_lowercase();
    candidates
        .iter()
        .map(|candidate| {
            let candidate = candidate.as_ref();
            (edit_distance(&given, &candidate.to_lowercase()), candidate)
        })
        .filter(|(distance, candidate)| *distance <= 2usize.max(candidate.chars().count() / 3))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

/// `"… (did you mean \"x\"?)"` when one candidate is close, else nothing.
pub(crate) fn did_you_mean<S: AsRef<str>>(given: &str, candidates: &[S]) -> String {
    nearest(given, candidates)
        .map(|near| format!(" (did you mean {near:?}?)"))
        .unwrap_or_default()
}

/// What an agent reads when `value` is not one of a field's allowed values.
pub(crate) fn one_of_problem(key: &str, value: &str, allowed: &[String]) -> String {
    format!(
        "{key} {value:?} is not one of its allowed values: {}{}",
        allowed.join(", "),
        did_you_mean(value, allowed)
    )
}

/// A record field by predicate CURIE or local name (the generic lane's two
/// key forms, as `planner::field_for_predicate` reads them).
fn field_value<'a>(fields: &'a Map<String, Json>, curie: &str) -> Option<&'a Json> {
    fields.get(curie).or_else(|| {
        let local = curie.split_once(':').map(|(_, l)| l).unwrap_or(curie);
        fields.get(local)
    })
}

/// The non-null values a record gives one field (a list, or one value).
fn values_of(raw: &Json) -> Vec<&Json> {
    match raw {
        Json::Array(list) => list.iter().filter(|v| !v.is_null()).collect(),
        Json::Null => Vec::new(),
        one => vec![one],
    }
}

/// The text a `string` field would store for a JSON value (text, or the
/// JSON of a number or boolean, as the generic coercion does).
fn text_of(value: &Json) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

/// The `oneOf` problems of one generic record of `class`: each value of a
/// controlled field that is not one of its allowed values, as
/// `"<key> \"<value>\" is not one of …"`.
pub(crate) fn one_of_problems(class: &ClassSpec, fields: &Map<String, Json>) -> Vec<String> {
    let mut problems = Vec::new();
    for (curie, spec) in &class.predicates {
        let Some(allowed) = spec.one_of.as_ref().filter(|allowed| !allowed.is_empty()) else {
            continue;
        };
        let Some(raw) = field_value(fields, curie) else {
            continue;
        };
        for value in values_of(raw) {
            let text = text_of(value);
            if !allowed.iter().any(|a| *a == text) {
                problems.push(one_of_problem(predicate_key(curie), &text, allowed));
            }
        }
    }
    problems
}

/// "a Passage", "an Edition".
fn with_article(name: &str) -> String {
    let vowel = name
        .chars()
        .next()
        .is_some_and(|c| "AEIOUaeiou".contains(c));
    format!("{} {name}", if vowel { "an" } else { "a" })
}

/// What a link field wants, in words: "a Passage", "a Work or an Edition",
/// "an object of any class of this ontology".
pub(crate) fn link_wanted(spec: &PredicateSpec) -> String {
    match spec.to.as_ref().and_then(|to| to.classes()) {
        Some(names) => names
            .iter()
            .map(|name| with_article(name))
            .collect::<Vec<_>>()
            .join(" or "),
        None => "an object of any class of this ontology".to_string(),
    }
}

/// The `rdf:type`s a subject has anywhere in the store, and whether it is
/// retracted (an Emporium retraction event on it).
fn store_types(store: &Store, subject: &NamedNode) -> Result<(Vec<String>, bool), PlanError> {
    let fault =
        |e: oxigraph::store::StorageError| PlanError(format!("link check: read store: {e}"));
    let rdf_type = NamedNodeRef::new_unchecked(RDF_TYPE);
    let mut types = BTreeSet::new();
    for quad in store.quads_for_pattern(Some(subject.as_ref().into()), Some(rdf_type), None, None) {
        if let oxigraph::model::Term::NamedNode(node) = quad.map_err(fault)?.object {
            types.insert(node.into_string());
        }
    }
    let retracted = store
        .quads_for_pattern(
            Some(subject.as_ref().into()),
            Some(NamedNodeRef::new_unchecked(RETRACTED_AT_PRED)),
            None,
            None,
        )
        .next()
        .transpose()
        .map_err(fault)?
        .is_some();
    Ok((types.into_iter().collect(), retracted))
}

/// One link value's problem, if it has one.
#[allow(clippy::too_many_arguments)]
fn link_problem(
    store: &Store,
    graph_id: &str,
    contract: &VocabularyContract,
    names_by_iri: &BTreeMap<String, &str>,
    batch: &BTreeMap<&str, Vec<String>>,
    key: &str,
    spec: &PredicateSpec,
    value: &Json,
) -> Result<Option<String>, PlanError> {
    let wanted = link_wanted(spec);
    let Some(iri) = value.as_str() else {
        return Ok(Some(format!(
            "{key} must be the IRI of {wanted}, not {value}"
        )));
    };
    let Ok(node) = NamedNode::new(iri) else {
        return Ok(Some(format!(
            "{key} {iri:?} is not an IRI; it must be the IRI of {wanted}"
        )));
    };
    let (types, retracted) = match batch.get(iri) {
        Some(types) => (types.clone(), false),
        None => store_types(store, &node)?,
    };
    if types.is_empty() {
        return Ok(Some(format!(
            "{key} <{iri}> names nothing in graph '{graph_id}' (no typed object has that IRI, \
             in the graph or in this batch); {key} links to {wanted}: write the target first, \
             or in the same batch"
        )));
    }
    let found = types
        .iter()
        .map(|t| match names_by_iri.get(t) {
            Some(name) => with_article(name),
            None => format!("an object of type <{t}>"),
        })
        .collect::<Vec<_>>()
        .join(" and ");
    if retracted {
        return Ok(Some(format!(
            "{key} <{iri}> is {found} that was retracted; a link points at a live object \
             ({key} links to {wanted})"
        )));
    }
    // "any" is any class of this ontology: a document, a block or a memory
    // has an rdf:type too, but it is not a typed object.
    let allowed: BTreeSet<String> = match spec.to.as_ref().and_then(|to| to.classes()) {
        Some(names) => names
            .iter()
            .filter_map(|name| class_iri(contract, name))
            .collect(),
        None => names_by_iri.keys().cloned().collect(),
    };
    if types.iter().any(|t| allowed.contains(t)) {
        Ok(None)
    } else {
        Ok(Some(format!("{key} <{iri}> is {found}, not {wanted}")))
    }
}

/// Check every `link` value of a generic batch: the target must be a typed
/// object of this graph (in the store, or written by a record of the same
/// batch, wherever it stands in the batch) of a class the field's `to`
/// allows (`"any"`: any class of this ontology), and not retracted. `desired` is the batch's planned triples (its
/// `rdf:type`s say what each record will be). `Err` names every problem.
pub(crate) fn check_links(
    store: &Store,
    graph_id: &str,
    contract: &VocabularyContract,
    records: &[GenericRecordIn],
    desired: &[Triple],
) -> Result<(), PlanError> {
    let has_links = records.iter().any(|record| {
        contract.classes.get(&record.kind).is_some_and(|class| {
            class
                .predicates
                .values()
                .any(|spec| spec.datatype == Datatype::link)
        })
    });
    if !has_links {
        return Ok(());
    }
    let names_by_iri: BTreeMap<String, &str> = contract
        .classes
        .keys()
        .filter_map(|name| class_iri(contract, name).map(|iri| (iri, name.as_str())))
        .collect();
    let mut batch: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (subject, predicate, object) in desired {
        if predicate == RDF_TYPE {
            if let Term::Uri(node) = object {
                batch
                    .entry(subject.as_str())
                    .or_default()
                    .push(node.as_str().to_string());
            }
        }
    }
    let mut problems = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let Some(class) = contract.classes.get(&record.kind) else {
            continue;
        };
        let local_id = record
            .fields
            .get("localId")
            .and_then(Json::as_str)
            .unwrap_or("?");
        for (curie, spec) in &class.predicates {
            if spec.datatype != Datatype::link {
                continue;
            }
            let Some(raw) = field_value(&record.fields, curie) else {
                continue;
            };
            for value in values_of(raw) {
                if let Some(problem) = link_problem(
                    store,
                    graph_id,
                    contract,
                    &names_by_iri,
                    &batch,
                    predicate_key(curie),
                    spec,
                    value,
                )? {
                    problems.push(format!(
                        "records[{index}] ({} {local_id}): {problem}",
                        record.kind
                    ));
                }
            }
        }
    }
    refusal(
        "link value(s) do not point at what their field links to",
        problems,
    )
}

/// `Ok` for no problems, else one refusal listing them (at most
/// [`MAX_LISTED`], the rest counted).
pub(crate) fn refusal(what: &str, problems: Vec<String>) -> Result<(), PlanError> {
    if problems.is_empty() {
        return Ok(());
    }
    let total = problems.len();
    let mut text = format!("the batch was refused, nothing written: {total} {what}:");
    for problem in problems.iter().take(MAX_LISTED) {
        text.push_str("\n- ");
        text.push_str(problem);
    }
    if total > MAX_LISTED {
        text.push_str(&format!("\n… and {} more", total - MAX_LISTED));
    }
    Err(PlanError(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_names_a_likely_slip_and_nothing_else() {
        let modes: Vec<String> = ["names", "quotes", "paraphrases", "alludes", "unnamed"]
            .map(String::from)
            .to_vec();
        assert_eq!(nearest("nams", &modes), Some("names"));
        assert_eq!(nearest("Quotes", &modes), Some("quotes"));
        assert_eq!(nearest("paraphrase", &modes), Some("paraphrases"));
        assert_eq!(nearest("cites", &modes), None);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(
            one_of_problem("mode", "nams", &modes),
            "mode \"nams\" is not one of its allowed values: names, quotes, paraphrases, \
             alludes, unnamed (did you mean \"names\"?)"
        );
    }
}

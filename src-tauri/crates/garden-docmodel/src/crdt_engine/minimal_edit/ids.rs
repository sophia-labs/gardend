//! The id uniqueness pass (W3 design §3.5, §2 rule 2): after a write, every block id occurs once in the
//! document, at every depth. The first occurrence in document order keeps its id, later ones are given fresh
//! ones: the editor's own rule (`block-id.ts`), so gardend and an open editor never fight over an id.
//!
//! The write path runs this in the emitting transaction, after `emit_fragment`. It also catches a minted id
//! that happens to collide with an existing one (ids are 32 bits).

use std::collections::BTreeSet;

use yrs::{
    Any, Out, ReadTxn, TransactionMut, Xml, XmlElementRef, XmlFragment, XmlFragmentRef, XmlOut,
};

use crate::crdt_engine::content_parse::deterministic_block_id;

fn string_attr<T: ReadTxn>(txn: &T, element: &XmlElementRef, key: &str) -> Option<String> {
    match element.get_attribute(txn, key) {
        Some(Out::Any(Any::String(text))) if !text.is_empty() => Some(text.to_string()),
        _ => None,
    }
}

/// `data-block-id`, else `blockId`, as `model::block_id` reads them.
fn element_id<T: ReadTxn>(txn: &T, element: &XmlElementRef) -> Option<String> {
    string_attr(txn, element, "data-block-id").or_else(|| string_attr(txn, element, "blockId"))
}

/// Every element below `parent`, in document order (parents before their children).
fn collect<T: ReadTxn, P: XmlFragment>(
    txn: &T,
    parent: &P,
    out: &mut Vec<(XmlElementRef, Option<String>)>,
) {
    for child in parent.children(txn) {
        if let XmlOut::Element(element) = child {
            let id = element_id(txn, &element);
            out.push((element.clone(), id));
            collect(txn, &element, out);
        }
    }
}

/// Re-mint every repeated block id under `fragment`. Returns `(old id, new id)` for each element changed, in
/// document order. New ids are `deterministic_block_id(seed + "#dedupe", n)` for the lowest `n` that collides
/// with nothing in the document, so the same inputs give the same ids. Writes nothing when ids are unique.
pub fn dedupe_block_ids(
    txn: &mut TransactionMut<'_>,
    fragment: &XmlFragmentRef,
    seed: &str,
) -> Vec<(String, String)> {
    let mut elements: Vec<(XmlElementRef, Option<String>)> = Vec::new();
    collect(&*txn, fragment, &mut elements);

    let mut taken: BTreeSet<String> = elements.iter().filter_map(|(_, id)| id.clone()).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let operation = format!("{seed}#dedupe");
    let mut ordinal: u64 = 0;
    let mut changes: Vec<(XmlElementRef, String, String)> = Vec::new();
    for (element, id) in elements {
        let Some(id) = id else { continue };
        if seen.insert(id.clone()) {
            continue;
        }
        let fresh = loop {
            let candidate = deterministic_block_id(&operation, ordinal);
            ordinal += 1;
            if !taken.contains(&candidate) {
                break candidate;
            }
        };
        taken.insert(fresh.clone());
        seen.insert(fresh.clone());
        changes.push((element, id, fresh));
    }

    let mut report = Vec::with_capacity(changes.len());
    for (element, old, fresh) in changes {
        let has_legacy = element.get_attribute(&*txn, "blockId").is_some();
        element.insert_attribute(txn, "data-block-id".to_string(), Any::from(fresh.as_str()));
        if has_legacy {
            element.insert_attribute(txn, "blockId".to_string(), Any::from(fresh.as_str()));
        }
        report.push((old, fresh));
    }
    report
}

//! Tests for `minimal_edit::ids` (W3 design A8, A9; step A7). Real yrs documents from the production builder.

use serde_json::{json, Value};
use yrs::{Doc, ReadTxn, Transact};

use super::ids::dedupe_block_ids;
use crate::crdt_engine::builder::ydoc_from_tiptap_json;
use crate::crdt_engine::content_parse::deterministic_block_id;
use crate::crdt_engine::projection::ydoc_to_tiptap_json;

fn para(id: &str, word: &str) -> Value {
    json!({"type": "paragraph", "attrs": {"data-block-id": id},
           "content": [{"type": "text", "text": word}]})
}

fn doc_of(nodes: Vec<Value>) -> Doc {
    ydoc_from_tiptap_json(&json!({"type": "doc", "content": nodes}))
}

fn collect_ids(node: &Value, out: &mut Vec<String>) {
    for key in ["data-block-id", "blockId"] {
        if let Some(id) = node["attrs"][key].as_str() {
            out.push(id.to_string());
            break;
        }
    }
    for child in node["content"].as_array().into_iter().flatten() {
        collect_ids(child, out);
    }
}

fn ids_of(doc: &Doc) -> Vec<String> {
    let json = ydoc_to_tiptap_json(doc);
    let mut out = Vec::new();
    collect_ids(&json, &mut out);
    out
}

fn dedupe(doc: &Doc, seed: &str) -> Vec<(String, String)> {
    let fragment = doc.get_or_insert_xml_fragment("content");
    let mut txn = doc.transact_mut();
    dedupe_block_ids(&mut txn, &fragment, seed)
}

#[test]
fn a8_a_duplicate_id_at_any_depth_is_repaired_first_wins() {
    let doc = doc_of(vec![
        para("x", "first"),
        json!({"type": "blockquote", "attrs": {"data-block-id": "q"},
               "content": [para("x", "nested"), para("y", "inner")]}),
        para("x", "third"),
        para("y", "fourth"),
    ]);
    let report = dedupe(&doc, "op-1");
    assert_eq!(report.len(), 3);
    let ids = ids_of(&doc);
    let unique: std::collections::BTreeSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "{ids:?}");
    // Document order: "first" keeps x, the nested paragraph and the third lose it; "inner" keeps y.
    assert_eq!(ids[0], "x");
    assert_eq!(ids[1], "q");
    assert_eq!(ids[3], "y");
    assert_eq!(report[0].0, "x");
    assert_eq!(report[1].0, "x");
    assert_eq!(report[2].0, "y");
    // Each fresh id in the report is the one now in the document.
    for (_, fresh) in &report {
        assert!(ids.contains(fresh));
    }
}

#[test]
fn unique_ids_write_nothing() {
    let doc = doc_of(vec![para("a", "one"), para("b", "two")]);
    let fragment = doc.get_or_insert_xml_fragment("content");
    let before = doc.transact().state_vector();
    let mut txn = doc.transact_mut();
    assert!(dedupe_block_ids(&mut txn, &fragment, "op").is_empty());
    assert_eq!(txn.state_vector(), before);
}

#[test]
fn a9_a_minted_id_that_collides_with_an_existing_one_is_remade() {
    // Force the first candidate the pass would draw to be an id that is already in the document.
    let forced = deterministic_block_id("op-9#dedupe", 0);
    let doc = doc_of(vec![
        para(&forced, "existing"),
        para("dup", "one"),
        para("dup", "two"),
    ]);
    let report = dedupe(&doc, "op-9");
    assert_eq!(report.len(), 1);
    assert_ne!(report[0].1, forced);
    assert_eq!(report[0].1, deterministic_block_id("op-9#dedupe", 1));
    let ids = ids_of(&doc);
    let unique: std::collections::BTreeSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), 3, "{ids:?}");
}

#[test]
fn the_pass_is_deterministic_and_idempotent() {
    let nodes = vec![para("x", "a"), para("x", "b"), para("x", "c")];
    let first = doc_of(nodes.clone());
    let second = doc_of(nodes);
    assert_eq!(dedupe(&first, "same"), dedupe(&second, "same"));
    assert_eq!(ids_of(&first), ids_of(&second));
    assert!(dedupe(&first, "same").is_empty());
}

#[test]
fn a_legacy_block_id_follows_the_new_id() {
    let legacy = |text: &str| {
        json!({"type": "paragraph", "attrs": {"blockId": "old"},
               "content": [{"type": "text", "text": text}]})
    };
    let doc = doc_of(vec![legacy("one"), legacy("two")]);
    let report = dedupe(&doc, "op-l");
    assert_eq!(report.len(), 1);
    let json = ydoc_to_tiptap_json(&doc);
    let second = &json["content"][1]["attrs"];
    assert_eq!(second["data-block-id"], report[0].1.as_str());
    assert_eq!(second["blockId"], report[0].1.as_str());
    assert_eq!(json["content"][0]["attrs"]["blockId"], "old");
}

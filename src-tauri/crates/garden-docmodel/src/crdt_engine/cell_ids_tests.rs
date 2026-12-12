//! Step A10: gardend mints ids on `tableCell` and `tableHeader`, as the editor does (Vera, 2026-12-11).

use std::collections::BTreeSet;

use serde_json::{json, Value};
use yrs::{Doc, Transact};

use super::block_contract::{self, is_block_id_minted};
use super::builder;
use super::content_parse::parse_write_content_for_operation;
use super::minimal_edit::emit::emit_fragment;
use super::minimal_edit::model::{desired_from_tiptap_nodes, read_fragment};
use super::minimal_edit::plan::plan_fragment;
use super::minimal_edit::{IdPolicy, SourceFormat, WritePolicy};
use super::projection::ydoc_to_tiptap_json;

fn collect(node: &Value, tag: &str, out: &mut Vec<Option<String>>) {
    if node["type"] == tag {
        out.push(node["attrs"]["data-block-id"].as_str().map(str::to_string));
    }
    for child in node["content"].as_array().into_iter().flatten() {
        collect(child, tag, out);
    }
}

fn all_ids(node: &Value, out: &mut Vec<String>) {
    if let Some(id) = node["attrs"]["data-block-id"].as_str() {
        out.push(id.to_string());
    }
    for child in node["content"].as_array().into_iter().flatten() {
        all_ids(child, out);
    }
}

#[test]
fn cells_and_headers_are_minted_types() {
    assert!(is_block_id_minted("tableCell"));
    assert!(is_block_id_minted("tableHeader"));
    // The table and its rows carry none, and the query block's id is still only carried.
    assert!(!is_block_id_minted("table"));
    assert!(!is_block_id_minted("tableRow"));
    assert!(!is_block_id_minted("queryBlock"));
}

#[test]
fn the_committed_contract_file_says_so_and_its_digest_holds() {
    assert_eq!(
        block_contract::CONTRACT_FILE_TEXT,
        block_contract::contract_file_text(),
        "block-contract.v1.json is stale: regenerate with BLOCK_CONTRACT_WRITE=1"
    );
    let file: Value = serde_json::from_str(block_contract::CONTRACT_FILE_TEXT).unwrap();
    for node in file["nodes"].as_array().unwrap() {
        let name = node["name"].as_str().unwrap();
        if name == "tableCell" || name == "tableHeader" {
            assert_eq!(node["blockId"], "minted", "{name}");
        }
    }
}

#[test]
fn a_markdown_table_arrives_with_an_id_on_every_cell_and_header() {
    let markdown = "| a | b |\n|---|---|\n| one | two |\n| three | four |\n";
    let parsed = parse_write_content_for_operation(markdown, Some("markdown"), "op-cells").unwrap();
    let (nodes, _) = block_contract::normalise_doc_content(
        parsed.tiptap_json["content"].as_array().unwrap(),
        "op-cells",
    );
    let (mut cells, mut headers) = (Vec::new(), Vec::new());
    for node in &nodes {
        collect(node, "tableCell", &mut cells);
        collect(node, "tableHeader", &mut headers);
    }
    assert_eq!(headers.len(), 2);
    assert_eq!(cells.len(), 4);
    assert!(cells.iter().chain(headers.iter()).all(Option::is_some));
    let mut ids = Vec::new();
    for node in &nodes {
        all_ids(node, &mut ids);
    }
    let unique: BTreeSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "ids repeat: {ids:?}");
}

#[test]
fn an_id_less_cell_is_minted_and_a_present_one_is_kept() {
    let mut nodes = vec![
        json!({"type": "table", "content": [{"type": "tableRow", "content": [
        {"type": "tableCell", "attrs": {"data-block-id": "keep-me"}, "content": [
            {"type": "paragraph", "attrs": {"data-block-id": "p1"}, "content": [
                {"type": "text", "text": "x"}]}]},
        {"type": "tableCell", "content": [
            {"type": "paragraph", "attrs": {"data-block-id": "p2"}, "content": [
                {"type": "text", "text": "y"}]}]}]}]}),
    ];
    block_contract::mint_missing_block_ids(&mut nodes, "op-cells", "content");
    let mut cells = Vec::new();
    collect(&nodes[0], "tableCell", &mut cells);
    assert_eq!(cells[0].as_deref(), Some("keep-me"));
    assert!(cells[1]
        .as_deref()
        .is_some_and(|id| id.starts_with("block-")));
}

#[test]
fn an_edited_table_keeps_every_cell_id() {
    let cell = |id: &str, text: &str| {
        json!({"type": "tableCell", "attrs": {"data-block-id": id}, "content": [
            {"type": "paragraph", "attrs": {"data-block-id": format!("{id}p")}, "content": [
                {"type": "text", "text": text}]}]})
    };
    let table = |id: &str, words: [&str; 4]| {
        json!({"type": "table", "attrs": {"data-block-id": id}, "content": [
            {"type": "tableRow", "content": [cell(&format!("{id}c0"), words[0]), cell(&format!("{id}c1"), words[1])]},
            {"type": "tableRow", "content": [cell(&format!("{id}c2"), words[2]), cell(&format!("{id}c3"), words[3])]}]})
    };
    let current = vec![table("t", ["alpha", "beta", "gamma", "delta"])];
    // A markdown-style write: every id is minted, one cell is edited.
    let wanted = vec![table("m", ["alpha", "beta changed", "gamma", "delta"])];
    let mut minted = Vec::new();
    for node in &wanted {
        all_ids(node, &mut minted);
    }
    let policy = WritePolicy {
        format: SourceFormat::Markdown,
        ids: IdPolicy::Adopt {
            minted: minted.into_iter().collect(),
        },
    };
    let doc = Doc::with_client_id(7);
    let fragment = doc.get_or_insert_xml_fragment("content");
    {
        let mut txn = doc.transact_mut();
        builder::append_nodes(&mut txn, &fragment, &current);
    }
    {
        let mut txn = doc.transact_mut();
        let model = read_fragment(&txn, &fragment, &policy);
        let want = desired_from_tiptap_nodes(&wanted, &policy);
        let plan = plan_fragment(&model, &want, &policy);
        emit_fragment(&mut txn, &fragment, &model, &plan).unwrap();
    }
    let mut before = Vec::new();
    for node in &current {
        all_ids(node, &mut before);
    }
    let mut after = Vec::new();
    all_ids(&ydoc_to_tiptap_json(&doc), &mut after);
    assert_eq!(after, before);
    let after_json = ydoc_to_tiptap_json(&doc);
    assert!(after_json.to_string().contains("beta changed"));
}

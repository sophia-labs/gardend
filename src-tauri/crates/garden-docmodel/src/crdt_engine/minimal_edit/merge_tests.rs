//! Tests for `minimal_edit::merge` (W3 design §4.2; step A8). The six cases of `rebase_tests` are ported under
//! `OnConflict::Theirs` with the same expectations, then A16-A18 and the merge laws (P10). Real yrs documents
//! read by the production reader; the merge itself is pure.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use yrs::{Doc, Transact};

use super::merge::{
    merge_onto_current, with_id, Conflict, ConflictKind, MergeConflicts, MergeOutcome, OnConflict,
};
use super::model::{desired_from_tiptap_nodes, read_fragment};
use super::types::{
    CurrentFragment, DesiredChild, DesiredFragment, IdPolicy, SourceFormat, WritePolicy,
};
use crate::crdt_engine::block_contract::normalise_doc_content;
use crate::crdt_engine::builder::ydoc_from_tiptap_json;
use crate::crdt_engine::content_parse::parse_write_content_for_operation;

fn json_policy() -> WritePolicy {
    WritePolicy {
        format: SourceFormat::TiptapJson,
        ids: IdPolicy::Bound,
    }
}

fn para(id: &str, text: &str) -> Value {
    json!({"type": "paragraph", "attrs": {"data-block-id": id},
           "content": [{"type": "text", "text": text}]})
}

fn embed(id: &str) -> Value {
    json!({"type": "objectEmbed", "attrs": {
        "data-block-id": id,
        "iri": "https://example.com/o/1",
        "classLabel": "Person",
        "label": "Ada",
    }})
}

fn desired_of(nodes: &[Value], policy: &WritePolicy) -> DesiredFragment {
    desired_from_tiptap_nodes(nodes, policy)
}

fn current_of(nodes: &[Value], policy: &WritePolicy) -> CurrentFragment {
    let doc: Doc = ydoc_from_tiptap_json(&json!({"type": "doc", "content": nodes}));
    let fragment = doc.get_or_insert_xml_fragment("content");
    let txn = doc.transact();
    read_fragment(&txn, &fragment, policy)
}

fn hashes(fragment: &DesiredFragment) -> Vec<u64> {
    fragment
        .children
        .iter()
        .map(|child| match child {
            DesiredChild::Element(node) => node.hash,
            DesiredChild::Text(_) => panic!("top-level text"),
        })
        .collect()
}

fn ids(fragment: &DesiredFragment) -> Vec<String> {
    fragment
        .children
        .iter()
        .map(|child| match child {
            DesiredChild::Element(node) => node.id.clone().unwrap_or_default(),
            DesiredChild::Text(_) => panic!("top-level text"),
        })
        .collect()
}

fn element_json(fragment: &DesiredFragment, index: usize) -> String {
    match &fragment.children[index] {
        DesiredChild::Element(node) => node.json.to_string(),
        DesiredChild::Text(_) => panic!("top-level text"),
    }
}

fn tag(fragment: &DesiredFragment, index: usize) -> &str {
    match &fragment.children[index] {
        DesiredChild::Element(node) => &node.tag,
        DesiredChild::Text(_) => panic!("top-level text"),
    }
}

fn json_of(fragment: &DesiredFragment) -> Vec<Value> {
    fragment
        .children
        .iter()
        .map(|child| match child {
            DesiredChild::Element(node) => node.json.clone(),
            DesiredChild::Text(_) => panic!("top-level text"),
        })
        .collect()
}

fn theirs(
    base: &[Value],
    current: &[Value],
    wanted: &[Value],
    policy: &WritePolicy,
) -> MergeOutcome {
    merge_onto_current(
        &desired_of(base, policy),
        &current_of(current, policy),
        desired_of(wanted, policy),
        policy,
        OnConflict::Theirs,
    )
    .expect("OnConflict::Theirs never refuses")
}

fn conflict(id: &str, kind: ConflictKind) -> Conflict {
    Conflict {
        block_id: id.to_string(),
        kind,
    }
}

// The six cases of rebase_tests.rs, same expectations. `kept` became `theirs`.

#[test]
fn untouched_block_keeps_live_edit() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let live_nodes = vec![para("p1", "alpha typed by a person"), para("p2", "beta")];
    let out = theirs(&base_nodes, &live_nodes, &base_nodes, &policy);
    assert_eq!(out.merged.children.len(), 2);
    assert!(element_json(&out.merged, 0).contains("typed by a person"));
    assert_eq!(out.report.theirs, vec!["p1".to_string()]);
    assert!(out.report.conflicts.is_empty());
}

#[test]
fn agent_change_applies_when_live_unchanged() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let wanted = vec![
        para("p1", "alpha"),
        para("p2", "beta rewritten by the agent"),
    ];
    let out = theirs(&base_nodes, &base_nodes, &wanted, &policy);
    assert_eq!(out.merged.children.len(), 2);
    assert!(element_json(&out.merged, 1).contains("rewritten by the agent"));
    assert!(out.report.theirs.is_empty());
    assert!(out.report.conflicts.is_empty());
}

#[test]
fn both_changed_keeps_current_and_reports_conflict() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let live_nodes = vec![para("p1", "alpha from the person"), para("p2", "beta")];
    let wanted = vec![para("p1", "alpha from the agent"), para("p2", "beta")];
    let out = theirs(&base_nodes, &live_nodes, &wanted, &policy);
    let first = element_json(&out.merged, 0);
    assert!(first.contains("from the person"), "{first}");
    assert!(!first.contains("from the agent"), "{first}");
    assert_eq!(
        out.report.conflicts,
        vec![conflict("p1", ConflictKind::BothChanged)]
    );
    assert!(out.report.theirs.is_empty());
}

#[test]
fn base_equal_current_is_identity() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let wanted = vec![
        para("p1", "alpha"),
        para("p2", "beta changed"),
        para("p3", "gamma added"),
    ];
    let expected = hashes(&desired_of(&wanted, &policy));
    let out = theirs(&base_nodes, &base_nodes, &wanted, &policy);
    assert_eq!(hashes(&out.merged), expected);
    assert!(out.report.theirs.is_empty());
    assert!(out.report.conflicts.is_empty());
}

#[test]
fn live_added_block_survives_in_place() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let live_nodes = vec![
        para("p1", "alpha"),
        para("p9", "typed in between"),
        para("p2", "beta"),
    ];
    let out = theirs(&base_nodes, &live_nodes, &base_nodes, &policy);
    assert_eq!(out.merged.children.len(), 3);
    assert!(element_json(&out.merged, 1).contains("typed in between"));
    assert_eq!(out.report.theirs, vec!["p9".to_string()]);
    assert!(out.report.conflicts.is_empty());
}

#[test]
fn markdown_desired_against_json_base_uses_images() {
    let policy_md_ids = |nodes: &[Value]| {
        let minted: BTreeSet<String> = nodes
            .iter()
            .filter_map(|n| n["attrs"]["data-block-id"].as_str().map(str::to_string))
            .collect();
        WritePolicy {
            format: SourceFormat::Markdown,
            ids: IdPolicy::Adopt { minted },
        }
    };
    let markdown =
        "intro\n\n> ⧉ Person — Ada <https://example.com/o/1>\n\noutro changed by the agent";
    let parsed =
        parse_write_content_for_operation(markdown, Some("markdown"), "merge-test").unwrap();
    let blocks = parsed.tiptap_json["content"].as_array().unwrap().clone();
    let blocks = normalise_doc_content(&blocks, "merge-test").0;
    let policy = policy_md_ids(&blocks);

    let base_nodes = vec![para("p1", "intro"), embed("e1"), para("p3", "outro")];
    let live_nodes = vec![
        para("p1", "intro, and a person kept typing"),
        embed("e1"),
        para("p3", "outro"),
    ];
    let out = theirs(&base_nodes, &live_nodes, &blocks, &policy);
    assert_eq!(out.merged.children.len(), 3);
    assert!(element_json(&out.merged, 0).contains("a person kept typing"));
    // Matched by image: the live objectEmbed stays, not the quote the markdown parsed to.
    assert_eq!(tag(&out.merged, 1), "objectEmbed");
    assert!(element_json(&out.merged, 2).contains("changed by the agent"));
    assert_eq!(out.report.theirs, vec!["p1".to_string()]);
    assert!(out.report.conflicts.is_empty());
}

// A16: deletions and identical edits

#[test]
fn a16_others_deleted_a_block_the_caller_edited() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let live_nodes = vec![para("p1", "alpha")];
    let wanted = vec![
        para("p1", "alpha"),
        para("p2", "beta, edited by the caller"),
    ];
    let refused = merge_onto_current(
        &desired_of(&base_nodes, &policy),
        &current_of(&live_nodes, &policy),
        desired_of(&wanted, &policy),
        &policy,
        OnConflict::Refuse,
    );
    assert_eq!(
        refused.unwrap_err(),
        MergeConflicts(vec![conflict("p2", ConflictKind::ChangedDeleted)])
    );
    let out = theirs(&base_nodes, &live_nodes, &wanted, &policy);
    assert_eq!(ids(&out.merged), vec!["p1".to_string()]);
    assert_eq!(
        out.report.conflicts,
        vec![conflict("p2", ConflictKind::ChangedDeleted)]
    );
}

#[test]
fn a16_others_changed_a_block_the_caller_deleted() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let live_nodes = vec![para("p1", "alpha"), para("p2", "beta, edited by a person")];
    let wanted = vec![para("p1", "alpha")];
    let refused = merge_onto_current(
        &desired_of(&base_nodes, &policy),
        &current_of(&live_nodes, &policy),
        desired_of(&wanted, &policy),
        &policy,
        OnConflict::Refuse,
    );
    assert_eq!(
        refused.unwrap_err(),
        MergeConflicts(vec![conflict("p2", ConflictKind::DeletedChanged)])
    );
    let out = theirs(&base_nodes, &live_nodes, &wanted, &policy);
    assert_eq!(ids(&out.merged), vec!["p1".to_string(), "p2".to_string()]);
    assert!(element_json(&out.merged, 1).contains("edited by a person"));
}

#[test]
fn a16_both_edited_identically_is_no_conflict() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let same = vec![para("p1", "alpha, the same words"), para("p2", "beta")];
    let out = merge_onto_current(
        &desired_of(&base_nodes, &policy),
        &current_of(&same, &policy),
        desired_of(&same, &policy),
        &policy,
        OnConflict::Refuse,
    )
    .expect("an identical change is not a conflict");
    assert_eq!(hashes(&out.merged), hashes(&desired_of(&same, &policy)));
    assert!(out.report.conflicts.is_empty());
}

#[test]
fn a_block_the_caller_deleted_and_others_left_alone_goes() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta"), para("p3", "gamma")];
    let wanted = vec![para("p1", "alpha"), para("p3", "gamma")];
    let out = theirs(&base_nodes, &base_nodes, &wanted, &policy);
    assert_eq!(ids(&out.merged), vec!["p1".to_string(), "p3".to_string()]);
}

// A17, A18

#[test]
fn a17_both_insert_at_the_same_place_theirs_then_the_callers() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p3", "gamma")];
    let live_nodes = vec![
        para("p1", "alpha"),
        para("px", "theirs, typed meanwhile"),
        para("p3", "gamma"),
    ];
    let wanted = vec![
        para("p1", "alpha"),
        para("py", "the caller's new block"),
        para("p3", "gamma"),
    ];
    let out = theirs(&base_nodes, &live_nodes, &wanted, &policy);
    assert_eq!(
        ids(&out.merged),
        vec!["p1", "px", "py", "p3"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    assert_eq!(out.report.theirs, vec!["px".to_string()]);
}

#[test]
fn a18_others_reordered_and_the_caller_edited_one_paragraph() {
    let policy = json_policy();
    let base_nodes = vec![
        para("a", "first"),
        para("b", "second"),
        para("c", "third"),
        para("d", "fourth"),
    ];
    // Others moved the last two sections to the top.
    let live_nodes = vec![
        para("c", "third"),
        para("d", "fourth"),
        para("a", "first"),
        para("b", "second"),
    ];
    let wanted = vec![
        para("a", "first"),
        para("b", "second, edited by the caller"),
        para("c", "third"),
        para("d", "fourth"),
    ];
    let out = theirs(&base_nodes, &live_nodes, &wanted, &policy);
    assert_eq!(
        ids(&out.merged),
        vec!["c", "d", "a", "b"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    assert!(element_json(&out.merged, 3).contains("edited by the caller"));
    assert!(out.report.conflicts.is_empty());
}

#[test]
fn a_caller_move_applies_to_the_current_order() {
    let policy = json_policy();
    let base_nodes = vec![para("a", "one"), para("b", "two"), para("c", "three")];
    let live_nodes = vec![
        para("a", "one"),
        para("b", "two, typed on"),
        para("c", "three"),
    ];
    let wanted = vec![para("c", "three"), para("a", "one"), para("b", "two")];
    let out = theirs(&base_nodes, &live_nodes, &wanted, &policy);
    assert_eq!(
        ids(&out.merged),
        vec!["c", "a", "b"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    // The person's edit to b survives the move.
    assert!(element_json(&out.merged, 2).contains("typed on"));
    assert_eq!(out.report.moved, vec!["c".to_string()]);
}

#[test]
fn with_id_sets_every_face_of_the_id() {
    let policy = json_policy();
    let fragment = desired_of(
        &[
            json!({"type": "paragraph", "attrs": {"data-block-id": "x", "blockId": "x"},
                 "content": [{"type": "text", "text": "words"}]}),
        ],
        &policy,
    );
    let DesiredChild::Element(node) = &fragment.children[0] else {
        panic!("element expected");
    };
    let renamed = with_id(node, "y");
    assert_eq!(renamed.id.as_deref(), Some("y"));
    assert_eq!(renamed.attrs["data-block-id"], "y");
    assert_eq!(renamed.attrs["blockId"], "y");
    assert_eq!(renamed.json["attrs"]["data-block-id"], "y");
    assert_eq!(renamed.json["attrs"]["blockId"], "y");
    assert_eq!(renamed.hash, node.hash);
}

// P10: the merge laws

#[test]
fn p10_no_concurrent_change_is_a_plain_replace() {
    let policy = json_policy();
    let base_nodes = vec![
        para("p1", "alpha"),
        para("p2", "beta"),
        para("p3", "gamma"),
        para("p4", "delta"),
    ];
    // p3 moves to the front, p2 changes, p4 goes, p5 arrives.
    let wanted = vec![
        para("p3", "gamma"),
        para("p1", "alpha"),
        para("p2", "beta, changed"),
        para("p5", "epsilon, new"),
    ];
    let out = theirs(&base_nodes, &base_nodes, &wanted, &policy);
    assert_eq!(hashes(&out.merged), hashes(&desired_of(&wanted, &policy)));
    assert_eq!(
        ids(&out.merged),
        vec!["p3", "p1", "p2", "p5"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
}

#[test]
fn p10_a_caller_that_changed_nothing_changes_nothing() {
    let policy = json_policy();
    let base_nodes = vec![para("p1", "alpha"), para("p2", "beta")];
    let live_nodes = vec![
        para("p2", "beta, moved up by a person"),
        para("p1", "alpha"),
        para("p9", "and one more"),
    ];
    let out = theirs(&base_nodes, &live_nodes, &base_nodes, &policy);
    assert_eq!(
        hashes(&out.merged),
        hashes(&desired_of(&live_nodes, &policy))
    );
    assert_eq!(
        ids(&out.merged),
        vec!["p2", "p1", "p9"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
}

#[test]
fn p10_disjoint_changes_compose_and_a_replay_changes_nothing() {
    let policy = json_policy();
    let base_nodes = vec![para("a", "one"), para("b", "two"), para("c", "three")];
    let live_nodes = vec![
        para("a", "one, edited by a person"),
        para("b", "two"),
        para("c", "three"),
    ];
    let wanted = vec![
        para("a", "one"),
        para("b", "two"),
        para("c", "three, edited by the caller"),
    ];
    let first = theirs(&base_nodes, &live_nodes, &wanted, &policy);
    assert_eq!(
        hashes(&first.merged),
        hashes(&desired_of(
            &[
                para("a", "one, edited by a person"),
                para("b", "two"),
                para("c", "three, edited by the caller"),
            ],
            &policy
        ))
    );
    // The same merge again, now against the merged document, changes nothing.
    let merged_nodes = json_of(&first.merged);
    let second = theirs(&base_nodes, &merged_nodes, &wanted, &policy);
    assert_eq!(hashes(&second.merged), hashes(&first.merged));
    assert!(second.report.conflicts.is_empty());
}

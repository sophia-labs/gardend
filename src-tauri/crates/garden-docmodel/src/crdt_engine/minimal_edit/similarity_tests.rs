//! Tests for `minimal_edit::similarity` (W3 design §3.2, step A2). Pure text in, scores out; the model-node
//! profiles are checked through the real builder and reader.

use serde_json::{json, Value};
use yrs::{Doc, Transact};

use super::model::{desired_from_tiptap_nodes, read_fragment};
use super::similarity::{
    pair_class, profile_current, profile_desired, similarity, Candidates, Item, PairClass, Profile,
    MAX_CANDIDATES, TAU_FAR, TAU_NEAR,
};
use super::types::{
    CurrentChild, DesiredChild, DesiredNode, IdPolicy, SourceFormat, WritePolicy,
};
use crate::crdt_engine::builder::ydoc_from_tiptap_json;

fn text_profile(text: &str) -> Profile {
    Profile::from_text(&PairClass::Text, text)
}

fn two_places(score: f64) -> f64 {
    (score * 100.0).round() / 100.0
}

#[test]
fn b29_scores_match_the_design() {
    // The live B29 pair (design §3.2): X and Y swapped and both reworded.
    let x = text_profile("Point two, about mountains, reworded.");
    let y = text_profile("Point one, about rivers.");
    let y2 = text_profile("Point one, about rivers, reworded.");
    let x2 = text_profile("Point two, about mountains, reworded again.");
    assert_eq!(two_places(similarity(&x, &x2)), 0.91);
    assert_eq!(two_places(similarity(&y, &y2)), 0.89);
    assert_eq!(two_places(similarity(&x, &y2)), 0.60);
    assert_eq!(two_places(similarity(&y, &x2)), 0.40);
}

#[test]
fn short_blocks_score_on_character_bigrams() {
    // "one" and "one edited" share ^o, on, ne of 4 and 11 bigrams: 6 / 15.
    let score = similarity(&text_profile("one"), &text_profile("one edited"));
    assert_eq!(two_places(score), 0.40);
    // The adopt-shrink case: "only one now" against "one" is 6 / 17, just over TAU_NEAR.
    let score = similarity(&text_profile("only one now"), &text_profile("one"));
    assert_eq!(two_places(score), 0.35);
    assert!(score >= TAU_NEAR);
    // Unrelated short words share nothing.
    assert_eq!(similarity(&text_profile("zero"), &text_profile("two")), 0.0);
    // Case and spacing do not matter.
    assert_eq!(
        similarity(&text_profile("Hello   World"), &text_profile("hello world")),
        1.0
    );
}

#[test]
fn empty_profiles() {
    assert_eq!(similarity(&text_profile(""), &text_profile("   ")), 1.0);
    assert_eq!(similarity(&text_profile(""), &text_profile("word")), 0.0);
    assert_eq!(similarity(&text_profile("word"), &text_profile("")), 0.0);
}

#[test]
fn code_blocks_are_tokenised_by_line() {
    let class = PairClass::Code;
    let a = Profile::from_text(&class, "let a = 1;\nlet b = 2;\nlet c = 3;\nlet d = 4;\n");
    let b = Profile::from_text(&class, "let a = 1;\nlet b = 2;\nlet c = 3;\nlet e = 5;\n");
    assert_eq!(a.token_count(), 4);
    assert_eq!(similarity(&a, &b), 0.75);
    // Fewer than three lines: ordinary words.
    let short = Profile::from_text(&class, "fn main() {}\n");
    assert_eq!(short.token_count(), 2);
    // Indentation does not matter.
    let indented = Profile::from_text(&class, "  let a = 1;\n\tlet b = 2;\nlet c = 3;\nlet d = 4;");
    assert_eq!(similarity(&a, &indented), 1.0);
}

#[test]
fn ideographic_characters_are_tokens_of_their_own() {
    let a = text_profile("你好世界");
    assert_eq!(a.token_count(), 4);
    let b = text_profile("你好世");
    assert_eq!(b.token_count(), 3);
    // 2 * 3 / (4 + 3)
    assert_eq!(two_places(similarity(&a, &b)), 0.86);
    // Kana and hangul too; Latin words around them stay words.
    assert_eq!(text_profile("カタカナ").token_count(), 4);
    assert_eq!(text_profile("한글 abc").token_count(), 3);
    // Disjoint short texts share no bigram.
    assert_eq!(similarity(&a, &text_profile("再见")), 0.0);
}

#[test]
fn atoms_are_known_by_their_name() {
    let one = Profile::from_atom("urn:sophia:thing#1");
    let same = Profile::from_atom("urn:sophia:thing#1");
    assert_eq!(similarity(&one, &same), 1.0);
    let other = Profile::from_atom("urn:sophia:thing#2");
    // Two bigrams of nineteen differ: close, but never 1.0.
    let score = similarity(&one, &other);
    assert!(score > 0.8 && score < 1.0, "{score}");
}

#[test]
fn pair_classes() {
    assert_eq!(pair_class("paragraph"), PairClass::Text);
    assert_eq!(pair_class("heading"), PairClass::Text);
    assert_eq!(pair_class("tableCell"), PairClass::Cell);
    assert_eq!(pair_class("tableHeader"), PairClass::Cell);
    assert_eq!(pair_class("#inline"), PairClass::Inline);
    assert_eq!(
        pair_class("objectEmbed"),
        PairClass::Atom("objectEmbed".to_string())
    );
    assert_ne!(pair_class("image"), pair_class("objectEmbed"));
}

fn policy() -> WritePolicy {
    WritePolicy {
        format: SourceFormat::TiptapJson,
        ids: IdPolicy::Bound,
    }
}

fn desired_element(node: &Value) -> DesiredNode {
    let fragment = desired_from_tiptap_nodes(std::slice::from_ref(node), &policy());
    match fragment.children.into_iter().next() {
        Some(DesiredChild::Element(node)) => node,
        other => panic!("not an element: {other:?}"),
    }
}

#[test]
fn model_profiles_agree_between_current_and_desired() {
    let nodes = vec![
        json!({"type": "paragraph", "content": [
            {"type": "text", "text": "Hello "},
            {"type": "hardBreak"},
            {"type": "text", "text": "world of the model"}]}),
        json!({"type": "objectEmbed", "attrs": {"iri": "urn:x:1", "label": "One"}}),
        json!({"type": "blockquote", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "first line here"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "second line there"}]}]}),
    ];
    let doc: Doc = ydoc_from_tiptap_json(&json!({"type": "doc", "content": nodes}));
    let fragment = doc.get_or_insert_xml_fragment("content");
    let txn = doc.transact();
    let current = read_fragment(&txn, &fragment, &policy());
    for (index, node) in nodes.iter().enumerate() {
        let CurrentChild::Element(cur) = &current.children[index] else {
            panic!("element expected");
        };
        let des = desired_element(node);
        let (a, b) = (profile_current(cur), profile_desired(&des));
        assert_eq!(a.tokens(), b.tokens(), "block {index}");
        assert_eq!(similarity(&a, &b), 1.0, "block {index}");
    }
    // The hard break counts as one object-replacement character, so it splits no word.
    let CurrentChild::Element(first) = &current.children[0] else {
        panic!("element expected");
    };
    assert_eq!(profile_current(first).token_count(), 5);
}

fn item<'p>(seg: usize, gap: usize, profile: &'p Profile) -> Item<'p> {
    Item {
        seg,
        gap,
        class: PairClass::Text,
        profile,
    }
}

#[test]
fn candidates_respect_near_and_far_thresholds() {
    // 0.4: clears TAU_NEAR, not TAU_FAR.
    let a = text_profile("point two about mountains reworded");
    let b = text_profile("point one about rivers");
    assert!(similarity(&a, &b) >= TAU_NEAR && similarity(&a, &b) < TAU_FAR);
    let same_gap = Candidates::build(&[item(0, 0, &a)], &[item(0, 0, &b)]);
    assert_eq!(same_gap.0.len(), 1);
    assert!(same_gap.0[0].near);
    let other_gap = Candidates::build(&[item(0, 0, &a)], &[item(0, 1, &b)]);
    assert!(other_gap.0.is_empty(), "{other_gap:?}");
    // A far pair at 0.6 or more is kept.
    let c = text_profile("point two about mountains reworded again");
    let far = Candidates::build(&[item(0, 0, &a)], &[item(3, 1, &c)]);
    assert_eq!(far.0.len(), 1);
    assert!(!far.0[0].near);
}

#[test]
fn candidates_are_sorted_best_first_and_deterministic() {
    let x = text_profile("Point two, about mountains, reworded.");
    let y = text_profile("Point one, about rivers.");
    let y2 = text_profile("Point one, about rivers, reworded.");
    let x2 = text_profile("Point two, about mountains, reworded again.");
    let a_items = [item(0, 0, &x), item(1, 0, &y)];
    let b_items = [item(0, 0, &y2), item(1, 0, &x2)];
    let first = Candidates::build(&a_items, &b_items);
    let second = Candidates::build(&a_items, &b_items);
    assert_eq!(first, second);
    let pairs: Vec<(usize, usize)> = first.0.iter().map(|c| (c.a, c.b)).collect();
    // X-X' 0.91, Y-Y' 0.89, X-Y' 0.60, Y-X' 0.40
    assert_eq!(pairs, vec![(0, 1), (1, 0), (0, 0), (1, 1)]);
    let scores: Vec<f64> = first.0.iter().map(|c| two_places(c.score)).collect();
    assert_eq!(scores, vec![0.91, 0.89, 0.60, 0.40]);
}

#[test]
fn classes_never_cross() {
    let a = text_profile("same words in both blocks");
    let b = text_profile("same words in both blocks");
    let list_item = Item {
        seg: 0,
        gap: 0,
        class: PairClass::ListItem,
        profile: &b,
    };
    let found = Candidates::build(&[item(0, 0, &a)], &[list_item]);
    assert!(found.0.is_empty());
}

#[test]
fn candidate_search_is_bounded() {
    // 200 current blocks and one desired block in a single gap: at most MAX_CANDIDATES are scored, the nearest.
    let profiles: Vec<Profile> = (0..200)
        .map(|i| text_profile(&format!("block number {i} shares words")))
        .collect();
    let a_items: Vec<Item> = profiles
        .iter()
        .enumerate()
        .map(|(i, p)| item(i, 0, p))
        .collect();
    let wanted = text_profile("block number 150 shares words");
    let found = Candidates::build(&a_items, &[item(150, 0, &wanted)]);
    assert!(found.0.len() <= MAX_CANDIDATES);
    // The true mate is the best candidate.
    assert_eq!((found.0[0].a, found.0[0].b), (150, 150));
    assert_eq!(found.0[0].score, 1.0);
}

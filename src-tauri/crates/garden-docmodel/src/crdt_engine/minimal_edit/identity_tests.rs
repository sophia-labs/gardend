//! The block-identity properties P1-P9 and P11 (W3 design §6; step A9), over the generator in `identity_gen`.
//!
//! Every case runs the real engine end to end: build the current Y.Doc with the production builder (fixed
//! client id), read it, plan against the desired JSON, emit, optionally run the uniqueness pass, and read the
//! result back through the production projection. A failure names the seed, so it reproduces.
//!
//! The design asks for documents of 1-200 blocks and 300 seeds per property; documents here are 2-40 blocks (a
//! 40-block table-heavy document is already a few thousand Yjs items) and the seed count is `SEEDS`.

use std::collections::BTreeSet;

use serde_json::Value;
use yrs::{Doc, Transact};

use super::emit::emit_fragment;
use super::identity_gen::{evolve, gen_items, id_set, ids_of, render, render_all, Item, Ops, Seed};
use super::ids::dedupe_block_ids;
use super::model::{desired_from_tiptap_nodes, read_fragment};
use super::plan::plan_fragment;
use super::types::{CurrentChild, FragmentPlan, IdPolicy, SourceFormat, Step, WritePolicy};
use crate::crdt_engine::builder;
use crate::crdt_engine::projection::ydoc_to_tiptap_json;

const SEEDS: u64 = 300;

/// A way of writing: the source format the planner is told, and whether the generated documents hold embeds.
/// Agents write Markdown, editors and the door write TipTap JSON; every property runs under both. Under Markdown
/// an `objectEmbed` has no attributes to tell it from another (they have one markdown image), so those runs
/// generate no embeds.
#[derive(Clone, Copy)]
struct Mode {
    name: &'static str,
    format: SourceFormat,
    embeds: bool,
}

const MODES: [Mode; 2] = [
    Mode {
        name: "tiptap",
        format: SourceFormat::TiptapJson,
        embeds: true,
    },
    Mode {
        name: "markdown",
        format: SourceFormat::Markdown,
        embeds: false,
    },
];
const CLIENT_ID: u64 = 7;

struct Applied {
    plan: FragmentPlan,
    result: Vec<Value>,
    update: Vec<u8>,
    conserved: bool,
}

fn conserves(children: &[CurrentChild], steps: &[Step]) -> bool {
    let mut idx = 0usize;
    for step in steps {
        match step {
            Step::Keep | Step::Text(_) => idx += 1,
            Step::Patch(patch) => {
                if let (Some(sub), Some(CurrentChild::Element(node))) =
                    (&patch.children, children.get(idx))
                {
                    if !conserves(&node.children, sub) {
                        return false;
                    }
                }
                idx += 1;
            }
            Step::Remove(n) => idx += *n as usize,
            Step::InsertNode(_) | Step::InsertText(_) | Step::Rebuild(_) => {}
        }
    }
    idx == children.len()
}

/// Plan and emit `desired` over `current` under Adopt with every id of `desired` minted.
fn apply(
    mode: Mode,
    current: &[Value],
    desired: &[Value],
    dedupe: bool,
) -> Result<Applied, String> {
    let doc = Doc::with_client_id(CLIENT_ID);
    let fragment = doc.get_or_insert_xml_fragment("content");
    {
        let mut txn = doc.transact_mut();
        builder::append_nodes(&mut txn, &fragment, current);
    }
    let policy = WritePolicy {
        format: mode.format,
        ids: IdPolicy::Adopt {
            minted: id_set(desired),
        },
    };
    let (plan, update, conserved) = {
        let mut txn = doc.transact_mut();
        let model = read_fragment(&txn, &fragment, &policy);
        let want = desired_from_tiptap_nodes(desired, &policy);
        let plan = plan_fragment(&model, &want, &policy);
        let conserved = conserves(&model.children, &plan.steps);
        emit_fragment(&mut txn, &fragment, &model, &plan)?;
        if dedupe {
            dedupe_block_ids(&mut txn, &fragment, "identity-test");
        }
        (plan, txn.encode_update_v1(), conserved)
    };
    let result = ydoc_to_tiptap_json(&doc)["content"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Ok(Applied {
        plan,
        result,
        update,
        conserved,
    })
}

fn top_id(node: &Value) -> String {
    node["attrs"]["data-block-id"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

fn size(seed: &mut Seed) -> usize {
    2 + seed.below(39)
}

/// The properties every result must satisfy: it has the desired blocks (P11: conserved), no block holds an
/// id that continues another block (P7), and every strict block kept its id and its nested ids.
fn check(
    label: &str,
    n: u64,
    before: &[Item],
    after: &[Item],
    applied: &Applied,
    promise_ids: bool,
) {
    let tag = format!("{label}, seed {n}");
    assert!(
        applied.conserved,
        "{tag}: the step stream does not consume the children once"
    );
    assert_eq!(
        applied.result.len(),
        after.len(),
        "{tag}: {} blocks, wanted {}",
        applied.result.len(),
        after.len()
    );
    let existing: BTreeSet<String> = id_set(&render_all(before, ""));
    for (index, (node, item)) in applied.result.iter().zip(after).enumerate() {
        let id = top_id(node);
        if existing.contains(&id) && Some(&id) != item.origin.as_ref() {
            // The only other way to hold an existing id is to be an exact copy of the block that had it.
            let copy_of_owner = before
                .iter()
                .find(|candidate| candidate.id == id)
                .is_some_and(|owner| {
                    (owner.words == item.words && owner.kind == item.kind)
                        // Or the block carries all of the owner's text: a merge whose first block is new (a split
                        // half) holds the id of the block merged into it by similarity (W3 deviation, 2026-12-11).
                        || (owner.words.len() >= 8
                            && owner.words.iter().all(|word| item.words.contains(word)))
                });
            // Or an exact copy of the block that continues it (an edited block and its copy are the same text; which
            // of the two keeps the id is arbitrary).
            let copy_of_continuer = after.iter().any(|other| {
                other.origin.as_deref() == Some(id.as_str())
                    && other.words == item.words
                    && other.kind == item.kind
            });
            // Or text that came from the owner: its words overlap the owner's by a Dice score of 0.3 (the planner's
            // own near threshold). A split's halves and a merge's parts tie on score, so which keeps the id is
            // arbitrary; what P7 forbids is an id on text that shares nothing with it.
            let derived = before
                .iter()
                .find(|candidate| candidate.id == id)
                .is_some_and(|owner| dice(&owner.words, &item.words) >= 0.3);
            // Or the owner's block ended (deleted, merged away, or rewritten completely) and this block took its
            // place: the in-place rule (W3 §2 rule 3, F14; Vera's Q3 answer is yes) lets the lone block between the
            // owner's two neighbours keep the id. So the block's neighbours in `after` must continue the owner's
            // neighbours in `before` (a side with no neighbour matches a side with none: the same end of the
            // document). A continuer that is not strict, a block rewritten completely or a half of a split, is not
            // promised the id either: it counts as ended.
            let owner_ended = !after
                .iter()
                .any(|other| other.strict && other.origin.as_deref() == Some(id.as_str()))
                && before
                    .iter()
                    .position(|candidate| candidate.id == id)
                    .is_some_and(|owner_at| in_the_owners_place(before, after, owner_at, index));
            assert!(
                copy_of_owner || copy_of_continuer || derived || owner_ended,
                "{tag}: block {index} holds {id}, which continues {:?} (theft)",
                item.origin
            );
        }
        if item.strict && promise_ids {
            let origin = item.origin.clone().expect("a strict item has an origin");
            assert_eq!(id, origin, "{tag}: block {index} lost its id");
            // The nested ids (list paragraph, quote paragraphs, cell paragraphs) stay too.
            let original = before
                .iter()
                .find(|candidate| candidate.id == origin)
                .unwrap();
            let mut wanted = ids_of(&[render(original, "")]);
            let mut got = ids_of(std::slice::from_ref(node));
            wanted.sort();
            got.sort();
            assert_eq!(
                got, wanted,
                "{tag}: block {index} ({origin}) lost nested ids"
            );
        }
    }
}

/// The Dice score of two word lists (as multisets): twice the words in common over the words in both.
fn dice(a: &[String], b: &[String]) -> f64 {
    let mut pool = a.to_vec();
    let mut common = 0usize;
    for word in b {
        if let Some(at) = pool.iter().position(|w| w == word) {
            pool.swap_remove(at);
            common += 1;
        }
    }
    2.0 * common as f64 / (a.len() + b.len()).max(1) as f64
}

/// Whether `after[at]` stands where `before[owner_at]` stood: the lone block between the owner's two neighbours.
///
/// The neighbours are the blocks that stayed in order (the longest increasing run of the blocks that kept their
/// ids, the planner's chain); a block that moved is a landmark of neither place, so it does not count as a
/// neighbour on either side. Between the chain neighbour on the left and the one on the right, `before` must
/// hold no unmatched block but the owner and `after` none but this one. A side with no neighbour is the end of
/// the document, and matches the same end.
fn in_the_owners_place(before: &[Item], after: &[Item], owner_at: usize, at: usize) -> bool {
    // Equally long chains exist when blocks swap places; the planner takes one of them, and either is a fair reading.
    [false, true]
        .into_iter()
        .any(|late| in_the_owners_place_by(before, after, owner_at, at, late))
}

fn in_the_owners_place_by(
    before: &[Item],
    after: &[Item],
    owner_at: usize,
    at: usize,
    prefer_late: bool,
) -> bool {
    // Matched pairs (before index, after index): the blocks that kept their ids. The ids of a markdown or JSON write
    // are never trusted, so the planner pairs blocks by content, and of two near-identical blocks (a block and its
    // copy, one of them edited since) it may pair either: both are candidates for the pair (Dice 0.6, the planner's
    // far threshold).
    let continued = |id: &str| {
        after
            .iter()
            .any(|item| item.strict && item.origin.as_deref() == Some(id))
    };
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (ai, item) in after.iter().enumerate() {
        if ai == at {
            // The block under test is the question, not an answer: it is the one unmatched block of its gap.
            continue;
        }
        for (bi, owner) in before.iter().enumerate() {
            let continues = item.strict && item.origin.as_deref() == Some(owner.id.as_str());
            let copy = continued(&owner.id)
                && owner.kind == item.kind
                && dice(&owner.words, &item.words) >= 0.6;
            if continues || copy {
                pairs.push((bi, ai));
            }
        }
    }
    // Longest strictly increasing run of before indices, in after order.
    let mut best = vec![1usize; pairs.len()];
    let mut back = vec![usize::MAX; pairs.len()];
    for k in 0..pairs.len() {
        for j in 0..k {
            if pairs[j].0 < pairs[k].0
                && pairs[j].1 < pairs[k].1
                && (best[j] + 1 > best[k] || (prefer_late && best[j] + 1 == best[k]))
            {
                best[k] = best[j] + 1;
                back[k] = j;
            }
        }
    }
    let mut chain: Vec<(usize, usize)> = Vec::new();
    if let Some(mut k) = (0..pairs.len()).max_by_key(|&k| (best[k], std::cmp::Reverse(k))) {
        loop {
            chain.push(pairs[k]);
            if back[k] == usize::MAX {
                break;
            }
            k = back[k];
        }
    }
    chain.reverse();
    let matched_before: BTreeSet<usize> = pairs.iter().map(|pair| pair.0).collect();
    let matched_after: BTreeSet<usize> = pairs.iter().map(|pair| pair.1).collect();
    let left = chain.iter().rev().find(|pair| pair.0 < owner_at);
    let right = chain.iter().find(|pair| pair.0 > owner_at);
    let before_from = left.map_or(0, |pair| pair.0 + 1);
    let before_to = right.map_or(before.len(), |pair| pair.0);
    let after_from = left.map_or(0, |pair| pair.1 + 1);
    let after_to = right.map_or(after.len(), |pair| pair.1);
    let unmatched_before: Vec<usize> = (before_from..before_to)
        .filter(|bi| !matched_before.contains(bi))
        .collect();
    let unmatched_after: Vec<usize> = (after_from..after_to)
        .filter(|ai| !matched_after.contains(ai))
        .collect();
    if unmatched_before == [owner_at] && unmatched_after == [at] {
        return true;
    }
    // A gap of several old blocks and several new ones where the owner's own rewritten continuer (a block rewritten
    // completely: no word in common, no promise of the id) stands beside this one: nothing in the text says which
    // of the two replaced the owner, and the planner pairs the gap's blocks by order. Either may hold the id.
    unmatched_before.contains(&owner_at)
        && unmatched_after.contains(&at)
        && unmatched_after.iter().any(|&ai| {
            ai != at
                && !after[ai].strict
                && after[ai].origin.as_deref() == Some(before[owner_at].id.as_str())
        })
}

fn run(mode: Mode, label: &str, ops: Ops, strict_keep: bool) {
    let label = format!("{label} [{}]", mode.name);
    let label = label.as_str();
    for n in 0..SEEDS {
        let mut seed = Seed::new(n + 1);
        let blocks = size(&mut seed);
        let before = gen_items(&mut seed, blocks, mode.embeds);
        let after = evolve(&mut seed, &before, ops);
        let applied = apply(
            mode,
            &render_all(&before, ""),
            &render_all(&after, "m:"),
            false,
        )
        .unwrap_or_else(|error| panic!("{label}, seed {n}: {error}"));
        // P7 only (`strict_keep` false): the id promise is not made once blocks are rewritten, split or merged at
        // random, but the theft rule still is.
        check(label, n, &before, &after, &applied, strict_keep);
    }
}

#[test]
fn p1_a_document_written_back_unchanged_is_a_noop_and_keeps_every_id() {
    for mode in MODES {
        for n in 0..SEEDS {
            let mut seed = Seed::new(n + 1);
            let blocks = size(&mut seed);
            let before = gen_items(&mut seed, blocks, mode.embeds);
            let current = render_all(&before, "");
            let applied = apply(mode, &current, &render_all(&before, "m:"), false).unwrap();
            assert!(applied.plan.is_noop(), "seed {n}: {:?}", applied.plan.steps);
            assert_eq!(ids_of(&applied.result), ids_of(&current), "seed {n}");
        }
    }
}

#[test]
fn p2_reordering_unchanged_blocks_keeps_every_id_with_its_text() {
    for mode in MODES {
        let ops = Ops {
            moves: true,
            ..Ops::default()
        };
        run(mode, "P2", ops, true);
        // Chain blocks are Keep; moved ones are Rebuild: nothing is inserted from the desired JSON.
        for n in 0..SEEDS {
            let mut seed = Seed::new(n + 1);
            let blocks = size(&mut seed);
            let before = gen_items(&mut seed, blocks, mode.embeds);
            let after = evolve(&mut seed, &before, ops);
            let applied = apply(
                mode,
                &render_all(&before, ""),
                &render_all(&after, "m:"),
                false,
            )
            .unwrap();
            assert!(
                !applied
                    .plan
                    .steps
                    .iter()
                    .any(|step| matches!(step, Step::InsertNode(_))),
                "P2, seed {n}: a moved block was inserted from JSON"
            );
        }
    }
}

#[test]
fn p3_small_edits_keep_each_edited_blocks_id() {
    for mode in MODES {
        run(
            mode,
            "P3",
            Ops {
                edit: true,
                ..Ops::default()
            },
            true,
        );
    }
}

#[test]
fn p4_reorder_plus_small_edits_keep_every_blocks_origin_id() {
    for mode in MODES {
        run(
            mode,
            "P4",
            Ops {
                edit: true,
                moves: true,
                retag: true,
                ..Ops::default()
            },
            true,
        );
    }
}

#[test]
fn p5_split_keeps_the_id_on_the_first_part() {
    for mode in MODES {
        run(
            mode,
            "P5 split",
            Ops {
                split: true,
                ..Ops::default()
            },
            true,
        );
    }
}

#[test]
fn p5_merge_keeps_the_first_blocks_id() {
    for mode in MODES {
        run(
            mode,
            "P5 merge",
            Ops {
                merge: true,
                ..Ops::default()
            },
            true,
        );
    }
}

#[test]
fn p6_a_duplicated_block_leaves_the_original_in_place_and_ids_unique() {
    for mode in MODES {
        let ops = Ops {
            dup: true,
            ..Ops::default()
        };
        run(mode, "P6", ops, true);
        for n in 0..SEEDS {
            let mut seed = Seed::new(n + 1);
            let blocks = size(&mut seed);
            let before = gen_items(&mut seed, blocks, mode.embeds);
            let after = evolve(&mut seed, &before, ops);
            let applied = apply(
                mode,
                &render_all(&before, ""),
                &render_all(&after, "m:"),
                false,
            )
            .unwrap();
            let ids = ids_of(&applied.result);
            let unique: BTreeSet<&String> = ids.iter().collect();
            assert_eq!(unique.len(), ids.len(), "P6, seed {n}: a duplicate id");
        }
    }
}

#[test]
fn p7_no_theft_across_every_mix_of_operations() {
    for mode in MODES {
        run(mode, "P7", Ops::all(), false);
        // And every strict subset of the operations taken one at a time, with the strict promise where it holds.
        for flag in 0..9 {
            let mut ops = Ops::default();
            match flag {
                0 => ops.delete = true,
                1 => ops.edit = true,
                2 => ops.retag = true,
                3 => ops.heavy = true,
                4 => ops.split = true,
                5 => ops.merge = true,
                6 => ops.dup = true,
                7 => ops.insert = true,
                _ => ops.moves = true,
            }
            run(mode, &format!("P7 op {flag}"), ops, true);
        }
    }
}

#[test]
fn p8_ids_are_unique_at_every_depth_even_from_a_document_with_duplicates() {
    for mode in MODES {
        for n in 0..SEEDS {
            let mut seed = Seed::new(n + 1);
            let blocks = 3 + size(&mut seed);
            let before = gen_items(&mut seed, blocks, mode.embeds);
            let mut current = render_all(&before, "");
            // Seed duplicates: a later top-level block takes an earlier block's id; a nested paragraph takes one too.
            let later = 1 + seed.below(current.len() - 1);
            let earlier = seed.below(later);
            let earlier_id = top_id(&current[earlier]);
            current[later]["attrs"]["data-block-id"] = Value::String(earlier_id.clone());
            // A nested paragraph of a later block takes it too (a list item's, a quote's first paragraph).
            let target = later + seed.below(current.len() - later);
            if current[target]["content"][0]["attrs"]["data-block-id"].is_string() {
                current[target]["content"][0]["attrs"]["data-block-id"] =
                    Value::String(earlier_id.clone());
            }
            let applied = apply(mode, &current, &render_all(&before, "m:"), true).unwrap();
            let ids = ids_of(&applied.result);
            let unique: BTreeSet<&String> = ids.iter().collect();
            assert_eq!(unique.len(), ids.len(), "P8, seed {n}: {ids:?}");
            // First wins: the earlier block still holds its id.
            assert_eq!(top_id(&applied.result[earlier]), earlier_id, "P8, seed {n}");
        }
    }
}

#[test]
fn p9_the_same_inputs_give_the_same_plan_and_the_same_bytes() {
    for mode in MODES {
        for n in 0..SEEDS {
            let mut seed = Seed::new(n + 1);
            let blocks = size(&mut seed);
            let before = gen_items(&mut seed, blocks, mode.embeds);
            let after = evolve(&mut seed, &before, Ops::all());
            let current = render_all(&before, "");
            let desired = render_all(&after, "m:");
            let first = apply(mode, &current, &desired, true).unwrap();
            let second = apply(mode, &current, &desired, true).unwrap();
            assert_eq!(first.plan, second.plan, "P9, seed {n}");
            assert_eq!(
                first.update, second.update,
                "P9, seed {n}: update bytes differ"
            );
            assert_eq!(first.result, second.result, "P9, seed {n}");
        }
    }
}

#[test]
fn p11_every_plan_consumes_the_current_children_exactly_once() {
    for mode in MODES {
        for n in 0..SEEDS {
            let mut seed = Seed::new(n + 1);
            let blocks = size(&mut seed);
            let before = gen_items(&mut seed, blocks, mode.embeds);
            let after = evolve(&mut seed, &before, Ops::all());
            let applied = apply(
                mode,
                &render_all(&before, ""),
                &render_all(&after, "m:"),
                false,
            )
            .unwrap();
            assert!(applied.conserved, "P11, seed {n}");
        }
    }
}

//! Apply the caller's diff onto the current document (W3 design §4.2). Pure: nothing here touches a Doc.
//!
//! The caller read the document at a revision (the *base*) and sent the document it wants (*desired*). The
//! document may have moved on (*current*). The merge takes the difference from base to desired, and applies it to
//! current: blocks the caller left alone follow current, blocks only the caller changed take the caller's
//! version, and a block both changed is a conflict. The result is a desired fragment in which every carried block
//! bears its current id, so planning current against it anchors by id and patches.
//!
//! `rebase.rs` (the three-way rebase it replaces) stays until the engine stops calling it; the merge reuses its
//! `BaseSide` and `lineage`.

use super::model::current_child_to_desired;
use super::plan::{align, DesSide};
use super::rebase::{lineage, BaseSide};
use super::types::{
    CurrentChild, CurrentFragment, DesiredChild, DesiredFragment, DesiredNode, Pair, Seg,
    WritePolicy,
};

/// What to do with a block both sides changed, or that one changed and the other deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnConflict {
    /// Write nothing and report every conflict.
    Refuse,
    /// Apply everything else; the block stays as it is in the current document.
    Theirs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// Both sides changed the block, differently.
    BothChanged,
    /// The caller changed a block that has since been deleted.
    ChangedDeleted,
    /// The caller deleted a block that has since been changed.
    DeletedChanged,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub block_id: String,
    pub kind: ConflictKind,
}

/// The refusal: nothing was merged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeConflicts(pub Vec<Conflict>);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeReport {
    /// Blocks others changed or added since the base that the caller left alone (they stand).
    pub theirs: Vec<String>,
    /// Conflicts left to the current document (`OnConflict::Theirs`).
    pub conflicts: Vec<Conflict>,
    /// Blocks the caller moved.
    pub moved: Vec<String>,
    /// Caller moves of blocks others deleted: not applied.
    pub dropped: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct MergeOutcome {
    /// Plan current against this: every carried block bears its current id (not minted), added blocks keep the
    /// ids the caller's write minted.
    pub merged: DesiredFragment,
    pub report: MergeReport,
}

/// `node` with `id` as its block id, on the struct, in `attrs` and in `json` (and `blockId` where present).
pub fn with_id(node: &DesiredNode, id: &str) -> DesiredNode {
    let mut out = node.clone();
    out.id = Some(id.to_string());
    let set = |attrs: &mut serde_json::Map<String, serde_json::Value>| {
        attrs.insert(
            "data-block-id".to_string(),
            serde_json::Value::String(id.to_string()),
        );
        if attrs.contains_key("blockId") {
            attrs.insert(
                "blockId".to_string(),
                serde_json::Value::String(id.to_string()),
            );
        }
    };
    set(&mut out.attrs);
    if let Some(object) = out.json.as_object_mut() {
        let entry = object
            .entry("attrs".to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let Some(attrs) = entry.as_object_mut() {
            set(attrs);
        }
    }
    out
}

/// The base element behind base segment `a`, with its index in the base children.
fn base_node_of<'a>(
    side: &BaseSide<'_>,
    base: &'a DesiredFragment,
    a: usize,
) -> Option<(&'a DesiredNode, usize)> {
    let index = side.child_index(a)?;
    match base.children.get(index)? {
        DesiredChild::Element(node) => Some((node, index)),
        DesiredChild::Text(_) => None,
    }
}

/// The desired element behind desired segment `b`.
fn des_node_of<'a>(
    side: &DesSide<'_>,
    desired: &'a DesiredFragment,
    b: usize,
) -> Option<&'a DesiredNode> {
    match side.segs.get(b)? {
        Seg::Node(index) => match desired.children.get(*index)? {
            DesiredChild::Element(node) => Some(node),
            DesiredChild::Text(_) => None,
        },
        Seg::Inline(_) => None,
    }
}

struct Entry {
    child: DesiredChild,
    /// The current child it carries; `None` for a block the caller added.
    cur: Option<usize>,
}

fn position(order: &[usize], entry: usize) -> Option<usize> {
    order.iter().position(|&e| e == entry)
}

pub fn merge_onto_current(
    base: &DesiredFragment,
    current: &CurrentFragment,
    desired: DesiredFragment,
    policy: &WritePolicy,
    on_conflict: OnConflict,
) -> Result<MergeOutcome, MergeConflicts> {
    let base_side = BaseSide::new(&base.children, policy);
    let des_side = DesSide::new(&desired.children, policy);
    let pairs = align(&base_side, &des_side, policy);
    let (found, claimed) = lineage(&base.children, &current.children);

    let mut entries: Vec<Entry> = current
        .children
        .iter()
        .enumerate()
        .map(|(index, child)| Entry {
            child: current_child_to_desired(child, policy),
            cur: Some(index),
        })
        .collect();
    let mut order: Vec<usize> = (0..entries.len()).collect();
    let mut report = MergeReport::default();
    let mut conflicts: Vec<Conflict> = Vec::new();
    let mut last: Option<usize> = None;

    // The base element behind base segment `a`, with its index in the base children.
    let base_node = |a: usize| base_node_of(&base_side, base, a);
    let des_node = |b: usize| des_node_of(&des_side, &desired, b);
    let des_children = |b: usize| -> Vec<DesiredChild> {
        match des_side.segs.get(b) {
            Some(Seg::Node(index)) => desired.children[*index..*index + 1].to_vec(),
            Some(Seg::Inline(range)) => desired.children[range.clone()].to_vec(),
            None => Vec::new(),
        }
    };
    let cur_node = |ci: usize| match &current.children[ci] {
        CurrentChild::Element(node) => Some(node),
        CurrentChild::Text(_) => None,
    };
    let label = |node: &DesiredNode, index: usize| -> String {
        node.id.clone().unwrap_or_else(|| format!("block@{index}"))
    };

    // Where a block the caller adds goes: right after `last`, and after any blocks others added there.
    let insert_position = |order: &[usize], entries: &[Entry], last: Option<usize>| -> usize {
        let mut at = match last.and_then(|entry| position(order, entry)) {
            Some(pos) => pos + 1,
            None => 0,
        };
        while at < order.len() {
            let entry = &entries[order[at]];
            match entry.cur {
                Some(ci) if !claimed[ci] => at += 1,
                _ => break,
            }
        }
        at
    };

    for pair in &pairs {
        match pair {
            Pair::Equal(a, _) | Pair::EqualImage { a, .. } | Pair::KeptUnstated(a) => {
                let Some((node, index)) = base_node(*a) else {
                    continue;
                };
                if let Some(ci) = found[index] {
                    if let Some(cur) = cur_node(ci) {
                        if cur.hash != node.hash {
                            report.theirs.push(label(node, index));
                        }
                    }
                    if !matches!(pair, Pair::KeptUnstated(_)) {
                        last = Some(ci);
                    }
                }
            }
            Pair::Modified(a, b) | Pair::MovedTo { a, b } => {
                let moved = matches!(pair, Pair::MovedTo { .. });
                let (Some((node, index)), Some(wanted)) = (base_node(*a), des_node(*b)) else {
                    continue;
                };
                let id = label(node, index);
                let edited = node.hash != wanted.hash || node.tag != wanted.tag;
                let Some(ci) = found[index] else {
                    // Others deleted the block.
                    if edited {
                        conflicts.push(Conflict {
                            block_id: id,
                            kind: ConflictKind::ChangedDeleted,
                        });
                    } else {
                        report.dropped.push(id);
                    }
                    continue;
                };
                let Some(cur) = cur_node(ci) else { continue };
                let mut blocked = false;
                if edited {
                    if cur.hash == node.hash {
                        // Nobody else touched it: take the caller's version, under the current id.
                        // A caller that states an id (Bound) keeps it; ids the parser minted mean nothing.
                        let states_id = wanted
                            .id
                            .as_deref()
                            .is_some_and(|id| !policy.id_is_minted(id));
                        entries[ci].child = DesiredChild::Element(match cur.id.as_deref() {
                            Some(current_id) if !states_id => with_id(wanted, current_id),
                            _ => wanted.clone(),
                        });
                    } else if cur.hash == wanted.hash && cur.tag == wanted.tag {
                        // Both made the same change.
                    } else {
                        conflicts.push(Conflict {
                            block_id: id.clone(),
                            kind: ConflictKind::BothChanged,
                        });
                        blocked = true;
                    }
                }
                if moved && !blocked {
                    if let Some(pos) = position(&order, ci) {
                        order.remove(pos);
                    }
                    let at = match last.and_then(|entry| position(&order, entry)) {
                        Some(pos) => pos + 1,
                        None => 0,
                    };
                    order.insert(at, ci);
                    report.moved.push(id);
                }
                last = Some(ci);
            }
            Pair::Removed(a) => {
                let Some((node, index)) = base_node(*a) else {
                    continue;
                };
                let Some(ci) = found[index] else { continue };
                let Some(cur) = cur_node(ci) else { continue };
                if cur.hash == node.hash {
                    if let Some(pos) = position(&order, ci) {
                        order.remove(pos);
                    }
                } else {
                    conflicts.push(Conflict {
                        block_id: label(node, index),
                        kind: ConflictKind::DeletedChanged,
                    });
                }
            }
            Pair::Added(b) => {
                for child in des_children(*b) {
                    let at = insert_position(&order, &entries, last);
                    entries.push(Entry { child, cur: None });
                    let entry = entries.len() - 1;
                    order.insert(at, entry);
                    last = Some(entry);
                }
            }
            Pair::MovedFrom(_) => {}
        }
    }

    for (index, child) in current.children.iter().enumerate() {
        if let CurrentChild::Element(node) = child {
            if !claimed[index] {
                if let Some(id) = node.id.clone() {
                    report.theirs.push(id);
                }
            }
        }
    }

    if !conflicts.is_empty() {
        match on_conflict {
            OnConflict::Refuse => return Err(MergeConflicts(conflicts)),
            OnConflict::Theirs => report.conflicts = conflicts,
        }
    }
    // Under `Theirs` a block both changed keeps its current content (nothing replaced it), and a block the
    // caller deleted but others changed stays, because only unchanged blocks were removed from `order`.
    let children = order
        .into_iter()
        .map(|entry| entries[entry].child.clone())
        .collect();
    Ok(MergeOutcome {
        merged: DesiredFragment { children },
        report,
    })
}

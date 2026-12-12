//! Minimal CRDT edits: a write states the document it wants, and the engine changes only what differs.
//!
//! `write_document` used to delete the whole `content` fragment and append a new one (document_ops.rs at
//! 524c824, lines 417-421), so every agent write destroyed Yjs item identity, comment marks, the editor's
//! cursor and any concurrent edit. Here a write is planned, then emitted:
//!
//! ```text
//!  desired TipTap JSON ──model::desired_from_tiptap_nodes──▶ DesiredFragment ─┐
//!                                                                              ├─ plan::plan_fragment ─▶ FragmentPlan
//!  room Y.Doc (txn) ────model::read_fragment────────────────▶ CurrentFragment ─┘                            │
//!                                                                                emit::emit_fragment (same txn) ◀┘
//! ```
//!
//! The planner is pure (no yrs mutation) and decides everything; the emitter only executes. Both run inside
//! one `Room::update_doc` transaction, so a live room and a room opened just for the write take the same path.
//! Restore (crdt_engine/forward_restore.rs) reuses the same planner with `WritePolicy::restore()`.
//! Design and invariants: plans/2026-10-21-minimal-edits/DESIGN.md in the hub (§2, §2.14).

pub mod attrs;
pub mod emit;
pub mod ids;
pub mod md_image;
pub mod merge;
pub mod model;
pub mod plan;
pub mod rebase;
pub mod seqdiff;
pub mod similarity;
pub mod types;
pub mod ytree;

#[cfg(test)]
mod attrs_tests;
#[cfg(test)]
mod emit_tests;
#[cfg(test)]
mod identity_gen;
#[cfg(test)]
mod identity_tests;
#[cfg(test)]
mod ids_tests;
#[cfg(test)]
mod md_image_tests;
#[cfg(test)]
mod merge_tests;
#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod oracle_tests;
#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod rebase_tests;
#[cfg(test)]
mod seqdiff_tests;
#[cfg(test)]
mod similarity_tests;
#[cfg(test)]
mod ytree_tests;

pub use types::*;

/// Three-way rebase of an `expectedRevision` write onto live edits the agent did not see (DESIGN §2.8).
/// The validation run may set this to `false` if the rebase misbehaves; the two-way path stays correct.
pub const REBASE_ON_LIVE_EDITS: bool = true;
/// Markdown images: a markdown write that sends back the markdown rendering of a node keeps the node
/// (objectEmbed, wikilink, math, tables, footnotes; DESIGN §2.4). Off = carry rules only.
pub const MARKDOWN_IMAGES: bool = true;
/// Myers is O((n+m)·d). Past this edit distance an inline run is replaced whole (bounded worst case).
pub const MAX_INLINE_EDIT_DISTANCE: usize = 4_096;
/// Past this edit distance a gap of children is replaced whole (no positional pairing).
pub const MAX_CHILDREN_EDIT_DISTANCE: usize = 2_048;
/// Inline runs longer than this many units (both sides together) skip Myers and are replaced whole.
pub const MAX_INLINE_UNITS: usize = 200_000;
/// The lone-slot rule (W3 design §3.1 stage 8): a gap left with one current and one desired block of the same pair
/// class pairs them whatever their text, so a block rewritten in place keeps its id, as in the editor. Vera ruled
/// it on 2026-12-11. Set to `false` and only blocks that score `TAU_NEAR` or better keep an id in place.
pub const LONE_SLOT_RULE: bool = true;

//! Block similarity for the matcher (W3 design §3.2): which unmatched current block does an unmatched desired
//! block most likely continue? Pure: text in, a score out.
//!
//! A block's *profile* is the text it carries, as a sorted multiset of hashed word tokens (code: trimmed lines)
//! plus, for short blocks, character bigrams. The score is the Dice coefficient of two profiles. Candidate pairs
//! are found through a small signature index (each block's rarest tokens), so a total rewrite of a large
//! document does not score every pair against every other.
//!
//! Deviation from the design: tokens are hashed to `u64` (FNV-1a of the lowercased word) instead of being
//! interned to `u32` per `align` call. Each side builds its profiles lazily and on its own, so a shared interner
//! would have to be threaded through `Side`; the hash needs none and is deterministic.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::attrs::Fnv64;
use super::model::is_inline_tag;
use super::types::{CurrentChild, CurrentNode, DesiredChild, DesiredNode};

/// A block pairs with another across a gap (a move or a heavy edit) only when it scores at least this.
pub const TAU_FAR: f64 = 0.6;
/// Two blocks between the same two anchors pair when they score at least this.
pub const TAU_NEAR: f64 = 0.3;
/// How many of its rarest tokens identify a block in the signature index.
pub const SIGNATURE_TOKENS: usize = 4;
/// At most this many current blocks are scored against one desired block.
pub const MAX_CANDIDATES: usize = 64;
/// A block with fewer word tokens than this is *short*: it is scored on character bigrams.
pub const SHORT_TOKENS: usize = 3;
/// A code block with at least this many non-empty lines is tokenised by line.
pub const CODE_LINE_MIN: usize = 3;

/// Which tags may pair with each other (design §3.2).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PairClass {
    /// paragraph, heading
    Text,
    ListItem,
    Code,
    Quote,
    Table,
    Row,
    /// tableCell, tableHeader
    Cell,
    /// A run of top-level inline children (`Seg::Inline`).
    Inline,
    /// Any other tag pairs only with itself: image, objectEmbed, mathBlock, horizontalRule, opaqueBlock, ...
    Atom(String),
}

/// The pair class of an element tag; `"#inline"` is the tag the alignment sides give a `Seg::Inline`.
pub fn pair_class(tag: &str) -> PairClass {
    match tag {
        "paragraph" | "heading" => PairClass::Text,
        "listItem" => PairClass::ListItem,
        "codeBlock" => PairClass::Code,
        "blockquote" => PairClass::Quote,
        "table" => PairClass::Table,
        "tableRow" => PairClass::Row,
        "tableCell" | "tableHeader" => PairClass::Cell,
        "#inline" => PairClass::Inline,
        other => PairClass::Atom(other.to_string()),
    }
}

/// What a block says, ready to be compared.
#[derive(Clone, Debug)]
pub struct Profile {
    /// Hashed tokens, sorted (a multiset).
    tokens: Vec<u64>,
    /// Lowercased, whitespace-collapsed text (the atom's token for an atom).
    norm: String,
    /// Character bigrams of `norm` with `^` and `$` sentinels, sorted. Built on first use.
    bigrams: OnceCell<Vec<u64>>,
}

fn hash_token(token: &str) -> u64 {
    let mut hash = Fnv64::new();
    hash.write_str(token);
    hash.finish()
}

/// Han, Hiragana, Katakana and Hangul characters are one token each (they have no spaces between words).
fn is_ideographic(ch: char) -> bool {
    matches!(ch as u32,
        0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0x20000..=0x2A6DF
        | 0x3040..=0x309F
        | 0x30A0..=0x30FF
        | 0x31F0..=0x31FF
        | 0x1100..=0x11FF
        | 0x3130..=0x318F
        | 0xAC00..=0xD7AF)
}

/// Maximal alphanumeric runs, lowercased; an ideographic character is a token by itself.
fn word_tokens(raw: &str) -> Vec<u64> {
    let mut out = Vec::new();
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut Vec<u64>| {
        if !word.is_empty() {
            out.push(hash_token(&word.to_lowercase()));
            word.clear();
        }
    };
    for ch in raw.chars() {
        if is_ideographic(ch) {
            flush(&mut word, &mut out);
            out.push(hash_token(&ch.to_string()));
        } else if ch.is_alphanumeric() {
            word.push(ch);
        } else {
            flush(&mut word, &mut out);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn normalise(raw: &str) -> String {
    let mut norm = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            pending_space = !norm.is_empty();
        } else {
            if pending_space {
                norm.push(' ');
                pending_space = false;
            }
            for lower in ch.to_lowercase() {
                norm.push(lower);
            }
        }
    }
    norm
}

impl Profile {
    /// The profile of a text block of `class` carrying `raw` text.
    pub fn from_text(class: &PairClass, raw: &str) -> Profile {
        let mut tokens = Vec::new();
        if *class == PairClass::Code {
            let lines: Vec<&str> = raw
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            if lines.len() >= CODE_LINE_MIN {
                tokens = lines.iter().map(|line| hash_token(line)).collect();
            }
        }
        if tokens.is_empty() {
            tokens = word_tokens(raw);
        }
        tokens.sort_unstable();
        Profile {
            tokens,
            norm: normalise(raw),
            bigrams: OnceCell::new(),
        }
    }

    /// The profile of an atom: one token, so two atoms agree only when they name the same thing.
    pub fn from_atom(token: &str) -> Profile {
        Profile {
            tokens: vec![hash_token(token)],
            norm: normalise(token),
            bigrams: OnceCell::new(),
        }
    }

    /// Fewer than `SHORT_TOKENS` word tokens: scored on bigrams.
    pub fn is_short(&self) -> bool {
        self.tokens.len() < SHORT_TOKENS
    }

    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }

    pub fn tokens(&self) -> &[u64] {
        &self.tokens
    }

    /// True when the block carries no text at all.
    pub fn is_empty(&self) -> bool {
        self.norm.is_empty()
    }

    fn bigrams(&self) -> &[u64] {
        self.bigrams.get_or_init(|| {
            let chars: Vec<char> = std::iter::once('^')
                .chain(self.norm.chars())
                .chain(std::iter::once('$'))
                .collect();
            let mut out: Vec<u64> = chars
                .windows(2)
                .map(|pair| (u64::from(pair[0] as u32) << 32) | u64::from(pair[1] as u32))
                .collect();
            out.sort_unstable();
            out
        })
    }
}

/// Dice coefficient of two sorted multisets: `2·|A ∩ B| / (|A| + |B|)`.
fn dice(a: &[u64], b: &[u64]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut common) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            }
        }
    }
    (2 * common) as f64 / (a.len() + b.len()) as f64
}

/// How alike two blocks are, from 0.0 to 1.0. Two blocks with no text score 1.0; one empty and one not, 0.0.
/// When either block is short the score is over character bigrams, otherwise over word tokens.
pub fn similarity(a: &Profile, b: &Profile) -> f64 {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return 1.0,
        (true, false) | (false, true) => return 0.0,
        (false, false) => {}
    }
    if a.is_short() || b.is_short() {
        dice(a.bigrams(), b.bigrams())
    } else {
        dice(&a.tokens, &b.tokens)
    }
}

// ---------------------------------------------------------------------------------------------
// Profiles of the model's nodes
// ---------------------------------------------------------------------------------------------

/// A line break unless the text already ends in one (nested blocks are joined with `\n`).
fn break_line(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn text_of_current(children: &[CurrentChild], out: &mut String) {
    for child in children {
        match child {
            CurrentChild::Text(text) => {
                for run in &text.runs {
                    out.push_str(&run.text);
                }
            }
            CurrentChild::Element(node) => {
                if is_inline_tag(&node.tag) {
                    out.push('\u{FFFC}');
                } else {
                    break_line(out);
                    text_of_current(&node.children, out);
                }
            }
        }
    }
}

fn text_of_desired(children: &[DesiredChild], out: &mut String) {
    for child in children {
        match child {
            DesiredChild::Text(runs) => {
                for run in runs {
                    out.push_str(&run.text);
                }
            }
            DesiredChild::Element(node) => {
                if is_inline_tag(&node.tag) {
                    out.push('\u{FFFC}');
                } else {
                    break_line(out);
                    text_of_desired(&node.children, out);
                }
            }
        }
    }
}

/// The one token an atom is known by: its `iri` (objectEmbed), `src` (image), `latex` or `src` (mathBlock),
/// else its tag.
fn atom_token(tag: &str, attrs: &Map<String, Value>) -> String {
    let attr = |key: &str| -> Option<String> {
        match attrs.get(key) {
            Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
            _ => None,
        }
    };
    let found = match tag {
        "objectEmbed" => attr("iri"),
        "image" => attr("src"),
        "mathBlock" => attr("latex").or_else(|| attr("src")),
        _ => None,
    };
    found.unwrap_or_else(|| tag.to_string())
}

pub fn profile_current(node: &CurrentNode) -> Profile {
    let class = pair_class(&node.tag);
    if matches!(class, PairClass::Atom(_)) {
        return Profile::from_atom(&atom_token(&node.tag, &node.attrs));
    }
    let mut raw = String::new();
    text_of_current(&node.children, &mut raw);
    Profile::from_text(&class, &raw)
}

pub fn profile_desired(node: &DesiredNode) -> Profile {
    let class = pair_class(&node.tag);
    if matches!(class, PairClass::Atom(_)) {
        return Profile::from_atom(&atom_token(&node.tag, &node.attrs));
    }
    let mut raw = String::new();
    text_of_desired(&node.children, &mut raw);
    Profile::from_text(&class, &raw)
}

/// The profile of a run of top-level inline children (a `Seg::Inline`).
pub fn profile_inline_current(children: &[CurrentChild]) -> Profile {
    let mut raw = String::new();
    text_of_current(children, &mut raw);
    Profile::from_text(&PairClass::Inline, &raw)
}

pub fn profile_inline_desired(children: &[DesiredChild]) -> Profile {
    let mut raw = String::new();
    text_of_desired(children, &mut raw);
    Profile::from_text(&PairClass::Inline, &raw)
}

// ---------------------------------------------------------------------------------------------
// Candidate pairs
// ---------------------------------------------------------------------------------------------

/// One unmatched segment offered to the candidate search.
#[derive(Clone, Debug)]
pub struct Item<'p> {
    /// The segment index on its side.
    pub seg: usize,
    /// The gap (between two consecutive chain anchors) the segment sits in.
    pub gap: usize,
    pub class: PairClass,
    pub profile: &'p Profile,
}

/// A scored pair that clears its threshold.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// Current (or base) segment.
    pub a: usize,
    /// Desired segment.
    pub b: usize,
    pub score: f64,
    /// Both segments are in the same gap (threshold `TAU_NEAR`); otherwise `TAU_FAR`.
    pub near: bool,
}

/// Every pair worth pairing, best first: score descending, near before far, nearer position, then segment
/// indices. A greedy pass over this order yields mutual-best pairs and is deterministic.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Candidates(pub Vec<Candidate>);

/// Scanning the gap for candidates stops after this many entries, so a huge gap of other classes stays cheap.
const GAP_SCAN_LIMIT: usize = 4 * MAX_CANDIDATES;

fn signature(profile: &Profile, df: &BTreeMap<u64, u32>) -> Vec<u64> {
    let mut distinct: Vec<u64> = profile.tokens().to_vec();
    distinct.dedup();
    // A token held by one block only can never lead to another block: the signature is drawn from the tokens
    // that two or more unmatched blocks share, rarest first (the changed words are the rare ones).
    distinct.retain(|token| df.get(token).copied().unwrap_or(0) >= 2);
    distinct.sort_by_key(|token| (df.get(token).copied().unwrap_or(0), *token));
    distinct.truncate(SIGNATURE_TOKENS);
    distinct
}

fn distance(a: usize, b: usize) -> usize {
    a.abs_diff(b)
}

impl Candidates {
    /// Score the plausible pairs between `a_items` and `b_items` (same class only).
    ///
    /// A desired item is offered the current items that share one of its rarest shared tokens (the most shared
    /// first), then the nearest current items in its own gap, at most `MAX_CANDIDATES` in all.
    pub fn build(a_items: &[Item<'_>], b_items: &[Item<'_>]) -> Candidates {
        let mut a_order: Vec<usize> = (0..a_items.len()).collect();
        a_order.sort_by_key(|&i| a_items[i].seg);

        // Document frequency of each token over the unmatched items of both sides.
        let mut df: BTreeMap<u64, u32> = BTreeMap::new();
        for item in a_items.iter().chain(b_items.iter()) {
            let mut distinct: Vec<u64> = item.profile.tokens().to_vec();
            distinct.dedup();
            for token in distinct {
                *df.entry(token).or_insert(0) += 1;
            }
        }

        // token -> current items whose signature holds it
        let mut index: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for &i in &a_order {
            for token in signature(a_items[i].profile, &df) {
                index.entry(token).or_default().push(i);
            }
        }
        // gap -> current items in segment order
        let mut by_gap: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &i in &a_order {
            by_gap.entry(a_items[i].gap).or_default().push(i);
        }

        let mut found: Vec<Candidate> = Vec::new();
        for b_item in b_items {
            let mut hits: BTreeMap<usize, u32> = BTreeMap::new();
            for token in signature(b_item.profile, &df) {
                if let Some(list) = index.get(&token) {
                    for &i in list {
                        if a_items[i].class == b_item.class {
                            *hits.entry(i).or_insert(0) += 1;
                        }
                    }
                }
            }
            let mut ranked: Vec<(usize, u32)> = hits.into_iter().collect();
            ranked.sort_by(|x, y| {
                y.1.cmp(&x.1)
                    .then(
                        distance(a_items[x.0].seg, b_item.seg)
                            .cmp(&distance(a_items[y.0].seg, b_item.seg)),
                    )
                    .then(a_items[x.0].seg.cmp(&a_items[y.0].seg))
            });
            ranked.truncate(MAX_CANDIDATES);
            let mut chosen: Vec<usize> = ranked.into_iter().map(|(i, _)| i).collect();
            let mut seen: BTreeSet<usize> = chosen.iter().copied().collect();

            if let Some(list) = by_gap.get(&b_item.gap) {
                let pos = list.partition_point(|&i| a_items[i].seg < b_item.seg);
                let (mut lo, mut hi) = (pos, pos);
                let mut scanned = 0usize;
                while chosen.len() < MAX_CANDIDATES
                    && scanned < GAP_SCAN_LIMIT
                    && (lo > 0 || hi < list.len())
                {
                    let take_low = match (lo > 0, hi < list.len()) {
                        (true, true) => {
                            let low = distance(a_items[list[lo - 1]].seg, b_item.seg);
                            let high = distance(a_items[list[hi]].seg, b_item.seg);
                            low <= high
                        }
                        (true, false) => true,
                        _ => false,
                    };
                    let i = if take_low {
                        lo -= 1;
                        list[lo]
                    } else {
                        let i = list[hi];
                        hi += 1;
                        i
                    };
                    scanned += 1;
                    if a_items[i].class == b_item.class && seen.insert(i) {
                        chosen.push(i);
                    }
                }
            }

            for i in chosen {
                let a_item = &a_items[i];
                let score = similarity(a_item.profile, b_item.profile);
                let near = a_item.gap == b_item.gap;
                let threshold = if near { TAU_NEAR } else { TAU_FAR };
                if score >= threshold {
                    found.push(Candidate {
                        a: a_item.seg,
                        b: b_item.seg,
                        score,
                        near,
                    });
                }
            }
        }

        found.sort_by(|x, y| {
            y.score
                .partial_cmp(&x.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(y.near.cmp(&x.near))
                // Equal scores (a block and its exact copy): the earlier desired block takes the match, so the copy
                // is the new one. Raw index distance cannot decide this, because the two sides' indices shift
                // differently after deletions.
                .then(x.b.cmp(&y.b))
                // For one desired block, equal scores go to the earlier current block: the first block of a merge, or
                // the original of a copy, keeps its id.
                .then(x.a.cmp(&y.a))
                .then(distance(x.a, x.b).cmp(&distance(y.a, y.b)))
        });
        Candidates(found)
    }
}

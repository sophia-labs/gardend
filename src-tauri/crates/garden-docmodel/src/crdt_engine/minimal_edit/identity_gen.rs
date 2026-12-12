//! The generator behind the block-identity properties (W3 design §6; step A9). Test-only.
//!
//! A document is a list of `Item`s. Every item has an id, a kind and a list of words (the first word is a token
//! unique to the item, so no two items share a text). `render` turns an item into TipTap JSON with every nested
//! id derived from the item's id, so "the same block" has the same nested ids wherever it appears. Operations
//! turn the current items into the desired items and record each desired item's *origin*: the id it continues,
//! or none when it is new. The properties then ask whether the engine kept ids with their origins.
//!
//! The seeded xorshift is the one in `plan_tests.rs` (private there, so repeated here).

use std::collections::BTreeSet;

use serde_json::{json, Value};

pub struct Seed(pub u64);

impl Seed {
    pub fn new(n: u64) -> Seed {
        Seed(n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

const CJK: &[&str] = &["你", "好", "世", "界", "日", "本", "語"];
const EMOJI: &[&str] = &["🌙", "🌊", "🔥"];

/// One word of the 500-word vocabulary; some are single CJK characters, some carry an emoji.
pub fn word(seed: &mut Seed) -> String {
    match seed.below(100) {
        0..=9 => CJK[seed.below(CJK.len())].to_string(),
        10..=14 => format!("w{}{}", seed.below(500), EMOJI[seed.below(EMOJI.len())]),
        _ => format!("w{}", seed.below(500)),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Para,
    Heading(u8),
    List { indent: u8 },
    Code,
    Quote(usize),
    Table { rows: usize, cols: usize },
    Embed,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub id: String,
    pub kind: Kind,
    pub words: Vec<String>,
    /// The id this item continues (`None`: a new block).
    pub origin: Option<String>,
    /// The id must survive in the result (light edits, moves, retags, the first part of a split).
    pub strict: bool,
}

impl Item {
    fn is_text(&self) -> bool {
        matches!(self.kind, Kind::Para | Kind::Heading(_))
    }
}

/// A random document of `blocks` items with unique ids `b0`, `b1`, ...
/// `embeds`: whether `objectEmbed` blocks are generated. A markdown write cannot carry an embed's attributes, so
/// every embed has the same markdown image and the planner cannot tell two apart: markdown runs leave them out.
pub fn gen_items(seed: &mut Seed, blocks: usize, embeds: bool) -> Vec<Item> {
    (0..blocks)
        .map(|k| {
            let id = format!("b{k}");
            let (kind, count) = match seed.below(100) {
                0..=44 => (Kind::Para, 10 + seed.below(30)),
                45..=54 => (Kind::Heading(1 + seed.below(3) as u8), 10 + seed.below(10)),
                55..=69 => (
                    Kind::List {
                        indent: seed.below(4) as u8,
                    },
                    10 + seed.below(20),
                ),
                70..=76 => (Kind::Code, 20 + seed.below(20)),
                77..=84 => {
                    let n = 1 + seed.below(3);
                    (Kind::Quote(n), n * 8)
                }
                85..=92 => {
                    let rows = 2 + seed.below(3);
                    let cols = 2 + seed.below(2);
                    (Kind::Table { rows, cols }, rows * cols * 4)
                }
                93..=99 if embeds => (Kind::Embed, 3),
                _ => (Kind::Para, 10 + seed.below(30)),
            };
            let mut words = vec![format!("u{k}")];
            for _ in 1..count {
                words.push(word(seed));
            }
            Item {
                origin: Some(id.clone()),
                id,
                kind,
                words,
                strict: true,
            }
        })
        .collect()
}

fn text_node(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn paragraph(id: String, text: &str) -> Value {
    json!({"type": "paragraph", "attrs": {"data-block-id": id}, "content": [text_node(text)]})
}

/// The TipTap JSON of one item; every id is `prefix` + the item's own derived id.
pub fn render(item: &Item, prefix: &str) -> Value {
    let id = format!("{prefix}{}", item.id);
    let text = item.words.join(" ");
    match &item.kind {
        Kind::Para => paragraph(id, &text),
        Kind::Heading(level) => json!({"type": "heading",
            "attrs": {"data-block-id": id, "level": level}, "content": [text_node(&text)]}),
        Kind::List { indent } => json!({"type": "listItem",
            "attrs": {"data-block-id": id, "listType": "bullet", "indent": indent},
            "content": [paragraph(format!("{id}.p"), &text)]}),
        Kind::Code => {
            let lines: Vec<String> = item.words.chunks(5).map(|chunk| chunk.join(" ")).collect();
            json!({"type": "codeBlock", "attrs": {"data-block-id": id},
                   "content": [text_node(&lines.join("\n"))]})
        }
        Kind::Quote(n) => {
            let per = (item.words.len() / n).max(1);
            let children: Vec<Value> = (0..*n)
                .map(|j| {
                    let from = (j * per).min(item.words.len());
                    let to = if j + 1 == *n {
                        item.words.len()
                    } else {
                        ((j + 1) * per).min(item.words.len())
                    };
                    paragraph(format!("{id}.q{j}"), &item.words[from..to].join(" "))
                })
                .collect();
            json!({"type": "blockquote", "attrs": {"data-block-id": id}, "content": children})
        }
        Kind::Table { rows, cols } => {
            let row_nodes: Vec<Value> = (0..*rows)
                .map(|r| {
                    let cells: Vec<Value> = (0..*cols)
                        .map(|c| {
                            let from = ((r * cols + c) * 4).min(item.words.len());
                            let to = (from + 4).min(item.words.len());
                            json!({"type": "tableCell", "content": [
                                paragraph(format!("{id}.r{r}c{c}"), &item.words[from..to].join(" "))]})
                        })
                        .collect();
                    json!({"type": "tableRow", "content": cells})
                })
                .collect();
            json!({"type": "table", "attrs": {"data-block-id": id}, "content": row_nodes})
        }
        Kind::Embed => json!({"type": "objectEmbed", "attrs": {
            "data-block-id": id, "iri": format!("urn:gen:{}", item.id),
            "label": text, "classLabel": "Thing", "slot": "card"}}),
    }
}

pub fn render_all(items: &[Item], prefix: &str) -> Vec<Value> {
    items.iter().map(|item| render(item, prefix)).collect()
}

/// Every block id in `nodes`, at every depth, in document order.
pub fn collect_ids(node: &Value, out: &mut Vec<String>) {
    if let Some(id) = node["attrs"]["data-block-id"].as_str() {
        out.push(id.to_string());
    }
    for child in node["content"].as_array().into_iter().flatten() {
        collect_ids(child, out);
    }
}

pub fn ids_of(nodes: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for node in nodes {
        collect_ids(node, &mut out);
    }
    out
}

pub fn id_set(nodes: &[Value]) -> BTreeSet<String> {
    ids_of(nodes).into_iter().collect()
}

// ---------------------------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct Ops {
    pub delete: bool,
    pub edit: bool,
    pub retag: bool,
    pub heavy: bool,
    pub split: bool,
    pub merge: bool,
    pub dup: bool,
    pub insert: bool,
    pub moves: bool,
}

impl Ops {
    pub fn all() -> Ops {
        Ops {
            delete: true,
            edit: true,
            retag: true,
            heavy: true,
            split: true,
            merge: true,
            dup: true,
            insert: true,
            moves: true,
        }
    }
}

/// A light edit: replace at most 30% of the words (never the unique first one) by words of their own.
/// `cells`: the words are a table's cells of four words each, and a cell takes at most one change (a cell of four
/// words with three of them changed is a rewritten cell, whose id the matcher may end: W3 §3.1).
pub fn edit_words(seed: &mut Seed, words: &mut [String], one_only: bool, cells: bool) {
    let n = words.len();
    if n < 4 {
        return;
    }
    // Code is compared line by line (five words each): one changed word is one changed line.
    let most = if one_only { 1 } else { (n * 3 / 10).max(1) };
    let k = 1 + seed.below(most);
    let k = if cells { k.min(n / 4) } else { k.min(n - 1) };
    let mut done = BTreeSet::new();
    let mut cells_done = BTreeSet::new();
    while done.len() < k {
        let at = 1 + seed.below(n - 1);
        if cells && !cells_done.insert(at / 4) {
            continue;
        }
        if done.insert(at) {
            words[at] = format!("e{}x{}", seed.below(100_000), at);
        }
    }
}

/// Turn the current items into the desired items. `strict` and `origin` follow the operations.
pub fn evolve(seed: &mut Seed, current: &[Item], ops: Ops) -> Vec<Item> {
    let mut items: Vec<Item> = current.to_vec();
    let mut counter = 0usize;
    let mut fresh = |prefix: &str| {
        counter += 1;
        format!("{prefix}{counter}")
    };

    if ops.delete && items.len() > 3 {
        for _ in 0..seed.below(4) {
            let at = seed.below(items.len());
            items.remove(at);
        }
    }
    if ops.edit {
        let tries = 1 + seed.below((items.len() / 4).max(1));
        // A block is edited at most once: edits compound otherwise, and a block whose words are 40% new is a
        // rewrite, not a light edit (the planner pairs a moved block only from a score of `TAU_FAR`, 0.6).
        let mut edited = BTreeSet::new();
        for _ in 0..tries {
            let at = seed.below(items.len());
            if !matches!(items[at].kind, Kind::Embed) && edited.insert(at) {
                let mut words = std::mem::take(&mut items[at].words);
                let one_only = matches!(items[at].kind, Kind::Code);
                let cells = matches!(items[at].kind, Kind::Table { .. });
                edit_words(seed, &mut words, one_only, cells);
                items[at].words = words;
            }
        }
    }
    if ops.retag {
        for _ in 0..seed.below(3) {
            let at = seed.below(items.len());
            items[at].kind = match items[at].kind {
                Kind::Para => Kind::Heading(1 + seed.below(3) as u8),
                Kind::Heading(_) => Kind::Para,
                ref other => other.clone(),
            };
        }
    }
    if ops.heavy {
        for _ in 0..seed.below(3) {
            let at = seed.below(items.len());
            if items[at].is_text() {
                let len = items[at].words.len();
                items[at].words = (0..len)
                    .map(|_| format!("z{}", seed.below(1_000_000)))
                    .collect();
                items[at].strict = false;
            }
        }
    }
    if ops.split {
        let candidates: Vec<usize> = (0..items.len())
            .filter(|&i| items[i].is_text() && items[i].words.len() >= 12)
            .collect();
        if !candidates.is_empty() {
            let at = candidates[seed.below(candidates.len())];
            let cut = (items[at].words.len() + 1) / 2;
            let second_words = items[at].words.split_off(cut);
            let second = Item {
                id: fresh("s"),
                kind: Kind::Para,
                words: second_words,
                origin: None,
                strict: false,
            };
            items.insert(at + 1, second);
        }
    }
    if ops.merge {
        let candidates: Vec<usize> = (0..items.len().saturating_sub(1))
            .filter(|&i| {
                matches!(items[i].kind, Kind::Para)
                    && matches!(items[i + 1].kind, Kind::Para)
                    && items[i].words.len() >= items[i + 1].words.len()
            })
            .collect();
        if !candidates.is_empty() {
            let at = candidates[seed.below(candidates.len())];
            let tail = items.remove(at + 1).words;
            items[at].words.extend(tail);
        }
    }
    if ops.dup {
        let at = seed.below(items.len());
        let mut copy = items[at].clone();
        copy.id = fresh("d");
        copy.origin = None;
        copy.strict = false;
        items.insert(at + 1, copy);
    }
    if ops.insert {
        for _ in 0..seed.below(4) {
            let at = seed.below(items.len() + 1);
            let mut words = vec![format!("n{}", seed.below(1_000_000))];
            for _ in 0..(8 + seed.below(10)) {
                words.push(word(seed));
            }
            let id = fresh("n");
            items.insert(
                at,
                Item {
                    id,
                    kind: Kind::Para,
                    words,
                    origin: None,
                    strict: false,
                },
            );
        }
    }
    if ops.moves {
        for _ in 0..(1 + seed.below((items.len() / 3).max(1))) {
            let from = seed.below(items.len());
            let item = items.remove(from);
            let to = seed.below(items.len() + 1);
            items.insert(to, item);
        }
    }
    items
}

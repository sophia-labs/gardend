//! Blocks from an (X)HTML body.
//!
//! A block is a leaf of the block structure: a `p`, a heading, a list item, a `div` that holds
//! only inline content, the inline run beside block children in a mixed container, or one of the
//! elements read whole (a note, a table, a figure). Containers (`section`, `div`, `blockquote`,
//! `ol`, ...) are walked through; their kind passes to what they contain (a `p` in a `blockquote`
//! is a `blockquote` block, in an `li` a `list-item`).

use crate::dom::{Elem, Node};
use crate::normalize::{collapse, TextBuf};
use crate::{BlockKind, MarkKind, RawBlock};
use std::collections::HashMap;

/// The elements that make or contain blocks. Everything else is inline.
fn is_blockish(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "body"
            | "caption"
            | "center"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "legend"
            | "li"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

/// Elements whose content is never text of the book.
fn is_skipped(name: &str) -> bool {
    matches!(
        name,
        "head"
            | "script"
            | "style"
            | "template"
            | "noscript"
            | "svg"
            | "iframe"
            | "object"
            | "embed"
            | "audio"
            | "video"
            | "canvas"
            | "rt"
            | "rp"
            | "select"
            | "textarea"
            | "button"
            | "input"
            | "title"
            | "meta"
            | "link"
    )
}

fn heading_level(name: &str) -> Option<u8> {
    match name {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

/// A note: `epub:type` footnote/endnote/rearnote/note, or `role` doc-footnote/doc-endnote.
pub(crate) fn is_note(elem: &Elem) -> bool {
    elem.has_any_token("epub:type", &["footnote", "endnote", "rearnote", "note"])
        || elem.has_any_token("role", &["doc-footnote", "doc-endnote"])
}

/// A note call.
pub(crate) fn is_noteref(elem: &Elem) -> bool {
    elem.has_token("epub:type", "noteref") || elem.has_token("role", "doc-noteref")
}

fn is_backlink(elem: &Elem) -> bool {
    elem.has_token("epub:type", "backlink") || elem.has_token("role", "doc-backlink")
}

fn is_verse(elem: &Elem) -> bool {
    elem.has_any_token(
        "epub:type",
        &[
            "z3998:poem",
            "z3998:verse",
            "z3998:song",
            "z3998:hymn",
            "z3998:lyrics",
        ],
    ) || elem.has_any_token("class", &["poem", "verse", "stanza", "poetry"])
}

#[derive(Clone, Default)]
struct Ctx {
    path: Vec<(usize, Option<String>)>,
    blockquote: bool,
    list_item: bool,
    verse: bool,
    note: bool,
    sections: Vec<String>,
    /// The container's own id, offered to its first inline run.
    container_id: Option<String>,
}

/// The blocks of one document.
#[derive(Debug, Default)]
pub(crate) struct DocBlocks {
    pub blocks: Vec<RawBlock>,
    /// Every element id in the body, mapped to the block it is in or, for a container, the first
    /// block at or after it (`blocks.len()` when nothing follows).
    pub ids: HashMap<String, usize>,
    pub title: Option<String>,
    pub language: Option<String>,
    /// Whether any `section`/`article` element has an id (single files make divisions of them).
    pub has_sections: bool,
}

struct Walker {
    out: DocBlocks,
    track_sections: bool,
}

/// Walk a document's root element. `track_sections` records `section`/`article` ids on blocks.
pub(crate) fn walk_document(root: &Elem, track_sections: bool) -> DocBlocks {
    let mut walker = Walker {
        out: DocBlocks::default(),
        track_sections,
    };
    walker.out.language = root
        .attr("xml:lang")
        .or_else(|| root.attr("lang"))
        .map(str::trim)
        .filter(|lang| !lang.is_empty())
        .map(str::to_string);
    if let Some(title) = root.child("head").and_then(|head| head.child("title")) {
        let title = collapse(&title.text_content());
        if !title.is_empty() {
            walker.out.title = Some(title);
        }
    }
    let body = root
        .elements()
        .enumerate()
        .find(|(_, elem)| elem.name == "body");
    match body {
        Some((index, body)) => {
            let ctx = Ctx {
                path: vec![(index, body.id().map(str::to_string))],
                ..Ctx::default()
            };
            if let Some(id) = body.id() {
                walker.out.ids.entry(id.to_string()).or_insert(0);
            }
            walker.container(body, &ctx);
        }
        None => walker.container(root, &Ctx::default()),
    }
    walker.out
}

impl Walker {
    /// Walk a container: block children recurse, runs of inline children become blocks.
    fn container(&mut self, elem: &Elem, ctx: &Ctx) {
        let mut run: Vec<&Node> = Vec::new();
        let mut first_run = true;
        let mut index = 0usize;
        for node in &elem.children {
            match node {
                Node::Text(_) => run.push(node),
                Node::Elem(child) => {
                    let position = index;
                    index += 1;
                    if is_skipped(&child.name) {
                        continue;
                    }
                    if is_blockish(&child.name) {
                        self.flush_run(&mut run, ctx, &mut first_run);
                        let mut inner = ctx.clone();
                        inner.path.push((position, child.id().map(str::to_string)));
                        inner.container_id = None;
                        self.block(child, inner);
                    } else {
                        run.push(node);
                    }
                }
            }
        }
        self.flush_run(&mut run, ctx, &mut first_run);
    }

    fn flush_run(&mut self, run: &mut Vec<&Node>, ctx: &Ctx, first_run: &mut bool) {
        if run.is_empty() {
            return;
        }
        let mut buf = TextBuf::new();
        let mut inner_ids = Vec::new();
        for node in run.drain(..) {
            self.inline(node, &mut buf, &mut inner_ids, 0);
        }
        if buf.is_blank() {
            // Whitespace between blocks; its ids (rare) point at what follows.
            for id in inner_ids {
                let next = self.out.blocks.len();
                self.out.ids.entry(id).or_insert(next);
            }
            return;
        }
        let element_id = if *first_run {
            ctx.container_id.clone()
        } else {
            None
        };
        *first_run = false;
        let kind = context_kind(ctx);
        self.emit(buf, element_id, kind, None, ctx, inner_ids);
    }

    fn block(&mut self, elem: &Elem, mut ctx: Ctx) {
        let next = self.out.blocks.len();
        if let Some(id) = elem.id() {
            self.out.ids.entry(id.to_string()).or_insert(next);
        }
        if self.track_sections && matches!(elem.name.as_str(), "section" | "article") {
            if let Some(id) = elem.id() {
                self.out.has_sections = true;
                ctx.sections.push(id.to_string());
            }
        }
        if elem.name == "hr" {
            return;
        }
        if is_note(elem) {
            ctx.note = true;
            return self.leaf(elem, &ctx, BlockKind::Note, None);
        }
        match elem.name.as_str() {
            "table" => return self.leaf(elem, &ctx, BlockKind::Table, None),
            "figure" => return self.figure(elem, &ctx),
            _ => {}
        }
        if let Some(level) = heading_level(&elem.name) {
            return self.leaf(elem, &ctx, BlockKind::Heading, Some(level));
        }
        match elem.name.as_str() {
            "blockquote" => ctx.blockquote = true,
            "li" => ctx.list_item = true,
            _ => {}
        }
        if is_verse(elem) {
            ctx.verse = true;
        }
        let has_block_children = elem
            .elements()
            .any(|child| is_blockish(&child.name) && !is_skipped(&child.name));
        if has_block_children {
            ctx.container_id = elem.id().map(str::to_string);
            self.container(elem, &ctx);
        } else {
            let kind = context_kind(&ctx);
            self.leaf(elem, &ctx, kind, None);
        }
    }

    /// One block from an element's whole content.
    fn leaf(&mut self, elem: &Elem, ctx: &Ctx, kind: BlockKind, level: Option<u8>) {
        let mut buf = TextBuf::new();
        let mut inner_ids = Vec::new();
        if elem.name == "pre" {
            buf.pre += 1;
        }
        for node in &elem.children {
            self.inline(node, &mut buf, &mut inner_ids, 0);
        }
        let element_id = elem.id().map(str::to_string);
        if buf.is_blank() && element_id.is_none() && kind != BlockKind::Figure {
            for id in inner_ids {
                let next = self.out.blocks.len();
                self.out.ids.entry(id).or_insert(next);
            }
            return;
        }
        self.emit(buf, element_id, kind, level, ctx, inner_ids);
    }

    /// A figure: its caption's text, else the first image's alt text.
    fn figure(&mut self, elem: &Elem, ctx: &Ctx) {
        let mut buf = TextBuf::new();
        let mut inner_ids = Vec::new();
        if let Some(caption) = elem.find("figcaption") {
            for node in &caption.children {
                self.inline(node, &mut buf, &mut inner_ids, 0);
            }
        }
        if buf.is_blank() {
            if let Some(alt) = elem.find("img").and_then(|img| img.attr("alt")) {
                buf.push_text(alt);
            }
        }
        let element_id = elem.id().map(str::to_string);
        self.emit(buf, element_id, BlockKind::Figure, None, ctx, inner_ids);
    }

    fn emit(
        &mut self,
        buf: TextBuf,
        element_id: Option<String>,
        kind: BlockKind,
        level: Option<u8>,
        ctx: &Ctx,
        inner_ids: Vec<String>,
    ) {
        let index = self.out.blocks.len();
        for id in inner_ids {
            self.out.ids.entry(id).or_insert(index);
        }
        if let Some(id) = &element_id {
            self.out.ids.entry(id.clone()).or_insert(index);
        }
        let (text, marks) = buf.finish();
        self.out.blocks.push(RawBlock {
            element_id,
            kind,
            level,
            text,
            marks,
            path: ctx.path.clone(),
            line: None,
            sections: ctx.sections.clone(),
        });
    }

    /// Inline content into `buf`. Block elements met here (inside a note, a table cell, ...)
    /// become line breaks; table cells become tabs.
    fn inline(&mut self, node: &Node, buf: &mut TextBuf, ids: &mut Vec<String>, depth: usize) {
        let elem = match node {
            Node::Text(text) => return buf.push_text(text),
            Node::Elem(elem) => elem,
        };
        if is_skipped(&elem.name) || depth > crate::MAX_DEPTH {
            return;
        }
        if let Some(id) = elem.id() {
            ids.push(id.to_string());
        }
        match elem.name.as_str() {
            "br" => return buf.push_newline(),
            "img" => return,
            "a" if is_backlink(elem) => return,
            _ => {}
        }
        let blockish = is_blockish(&elem.name);
        match elem.name.as_str() {
            "td" | "th" => buf.push_cell(),
            _ if blockish => buf.push_boundary(),
            _ => {}
        }
        let mark = match elem.name.as_str() {
            "em" | "i" | "cite" | "dfn" | "var" => Some((MarkKind::Emphasis, None)),
            "strong" | "b" => Some((MarkKind::Strong, None)),
            "sup" => Some((MarkKind::Superscript, None)),
            "sub" => Some((MarkKind::Subscript, None)),
            "code" | "kbd" | "samp" | "tt" => Some((MarkKind::Code, None)),
            "a" => elem.attr("href").map(|href| {
                let kind = if is_noteref(elem) {
                    MarkKind::Noteref
                } else {
                    MarkKind::Link
                };
                (kind, Some(href.trim().to_string()))
            }),
            _ => None,
        };
        let pre = elem.name == "pre";
        if pre {
            buf.pre += 1;
        }
        let start = buf.open();
        for child in &elem.children {
            self.inline(child, buf, ids, depth + 1);
        }
        if pre {
            buf.pre -= 1;
        }
        if let Some((kind, href)) = mark {
            buf.close(kind, start, href, None);
        }
        if blockish && !matches!(elem.name.as_str(), "td" | "th") {
            buf.push_boundary();
        }
    }
}

fn context_kind(ctx: &Ctx) -> BlockKind {
    if ctx.note {
        BlockKind::Note
    } else if ctx.verse {
        BlockKind::Verse
    } else if ctx.list_item {
        BlockKind::ListItem
    } else if ctx.blockquote {
        BlockKind::Blockquote
    } else {
        BlockKind::Paragraph
    }
}

/// An EPUB CFI path for a block's element, from the document's root element (`/4[body]/...`).
pub(crate) fn cfi_path(path: &[(usize, Option<String>)]) -> String {
    let mut out = String::new();
    for (index, id) in path {
        out.push('/');
        out.push_str(&((index + 1) * 2).to_string());
        if let Some(id) = id {
            out.push('[');
            out.push_str(&cfi_escape(id));
            out.push(']');
        }
    }
    out
}

/// CFI assertions escape `^ [ ] ( ) , ; =` with a circumflex.
pub(crate) fn cfi_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '^' | '[' | ']' | '(' | ')' | ',' | ';' | '=') {
            out.push('^');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::parse_markup;

    fn blocks(markup: &str) -> DocBlocks {
        let (root, _) = parse_markup(markup, true).unwrap();
        walk_document(&root, true)
    }

    #[test]
    fn paragraphs_quotes_lists_and_mixed_containers() {
        let doc = blocks(
            r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>T</title></head><body>
            <h2 id="h">Title</h2>
            <p id="p1">One <em>two</em> three</p>
            <blockquote><p>Quoted</p></blockquote>
            <ul><li id="li1">Item <b>one</b></li><li>Lead<ol><li>Nested</li></ol></li></ul>
            <div id="d">Stray text<p>Para in div</p></div>
            </body></html>"#,
        );
        let got: Vec<(BlockKind, &str, Option<&str>)> = doc
            .blocks
            .iter()
            .map(|b| (b.kind, b.text.as_str(), b.element_id.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                (BlockKind::Heading, "Title", Some("h")),
                (BlockKind::Paragraph, "One two three", Some("p1")),
                (BlockKind::Blockquote, "Quoted", None),
                (BlockKind::ListItem, "Item one", Some("li1")),
                (BlockKind::ListItem, "Lead", None),
                (BlockKind::ListItem, "Nested", None),
                (BlockKind::Paragraph, "Stray text", Some("d")),
                (BlockKind::Paragraph, "Para in div", None),
            ]
        );
        assert_eq!(doc.title.as_deref(), Some("T"));
        let em = &doc.blocks[1].marks[0];
        assert_eq!((em.kind, em.start, em.end), (MarkKind::Emphasis, 4, 7));
    }

    #[test]
    fn notes_tables_and_figures_are_read_whole() {
        let doc = blocks(
            r##"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><body>
            <p id="c">Call<a epub:type="noteref" href="#n1">1</a> here.</p>
            <aside epub:type="footnote" id="n1"><p>First para.</p><p>Second <a epub:type="backlink" href="#c">back</a></p></aside>
            <table id="t"><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>
            <figure id="f"><img src="x.png" alt="Alt"/><figcaption>Caption <em>it</em></figcaption></figure>
            </body></html>"##,
        );
        let texts: Vec<&str> = doc.blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "Call1 here.",
                "First para.\nSecond",
                "A\tB\n1\t2",
                "Caption it"
            ]
        );
        assert_eq!(doc.blocks[1].kind, BlockKind::Note);
        assert_eq!(doc.blocks[2].kind, BlockKind::Table);
        assert_eq!(doc.blocks[3].kind, BlockKind::Figure);
        let call = &doc.blocks[0].marks[0];
        assert_eq!((call.kind, call.start, call.end), (MarkKind::Noteref, 4, 5));
        assert_eq!(call.href.as_deref(), Some("#n1"));
        assert_eq!(doc.ids["n1"], 1);
    }

    #[test]
    fn html_that_is_not_xml_falls_back_to_the_html5_parser() {
        let (root, xml) = parse_markup("<p id=a>Caf&eacute; &nbsp;<i>x</i><p>Next", true).unwrap();
        assert!(!xml);
        let doc = walk_document(&root, false);
        assert_eq!(doc.blocks[0].text, "Café \u{a0}x");
        assert_eq!(doc.blocks[1].text, "Next");
    }

    #[test]
    fn cfi_steps_count_elements_and_assert_ids() {
        assert_eq!(
            cfi_path(&[(1, None), (3, Some("p[1]".into()))]),
            "/4/8[p^[1^]]"
        );
    }
}

//! Markdown (CommonMark with tables, footnotes and `{#id}` heading attributes).
//!
//! A heading's `{#id}` is its address; every other block is minted. A footnote definition is one
//! `note` block (its paragraphs joined by a newline) and `[^label]` is a call to it. Raw HTML is
//! not read: its tags are dropped, a warning says how many blocks had some.

use crate::normalize::TextBuf;
use crate::single::{assemble, finish, heading_divisions, resolve_notes};
use crate::{decode_text, BlockKind, Format, MarkKind, Metadata, RawBlock, TextError, TextLayer};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::collections::HashMap;

struct Open {
    buf: TextBuf,
    kind: BlockKind,
    level: Option<u8>,
    id: Option<String>,
    line: u32,
    /// Footnote label, when this block is a footnote definition.
    footnote: Option<String>,
}

pub(crate) fn parse(bytes: &[u8]) -> Result<TextLayer, TextError> {
    let text = decode_text(bytes)?;
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_HEADING_ATTRIBUTES
        | Options::ENABLE_STRIKETHROUGH;
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    let line_of = |offset: usize| line_starts.partition_point(|&start| start <= offset) as u32;

    let mut raw: Vec<RawBlock> = Vec::new();
    let mut footnote_blocks: HashMap<String, usize> = HashMap::new();
    let mut open: Option<Open> = None;
    // Context: how deep in quotes, items and footnotes we are.
    let mut quotes = 0u32;
    let mut items = 0u32;
    let mut footnote: Option<String> = None;
    let mut in_table = false;
    let mut first_cell = true;
    let mut html_blocks = 0usize;
    // Inline marks being built: (kind, start, href, label).
    let mut marks: Vec<(MarkKind, usize, Option<String>)> = Vec::new();

    let context_kind = |quotes: u32, items: u32, footnote: &Option<String>| {
        if footnote.is_some() {
            BlockKind::Note
        } else if items > 0 {
            BlockKind::ListItem
        } else if quotes > 0 {
            BlockKind::Blockquote
        } else {
            BlockKind::Paragraph
        }
    };
    let flush = |open: &mut Option<Open>,
                 raw: &mut Vec<RawBlock>,
                 footnotes: &mut HashMap<String, usize>| {
        let Some(block) = open.take() else { return };
        if block.buf.is_blank() && block.id.is_none() {
            return;
        }
        let (text, marks) = block.buf.finish();
        if let Some(label) = block.footnote {
            footnotes.insert(label, raw.len());
        }
        raw.push(RawBlock {
            element_id: block.id,
            kind: block.kind,
            level: block.level,
            text,
            marks,
            path: Vec::new(),
            line: Some(block.line),
            sections: Vec::new(),
        });
    };
    let start_block = |open: &mut Option<Open>, kind, level, id, line, footnote: Option<String>| {
        *open = Some(Open {
            buf: TextBuf::new(),
            kind,
            level,
            id,
            line,
            footnote,
        });
    };

    for (event, range) in Parser::new_ext(&text, options).into_offset_iter() {
        let line = line_of(range.start);
        match event {
            Event::Start(Tag::Paragraph) => {
                if footnote.is_some() && open.as_ref().is_some_and(|o| o.footnote.is_some()) {
                    open.as_mut().unwrap().buf.push_boundary();
                } else {
                    flush(&mut open, &mut raw, &mut footnote_blocks);
                    start_block(
                        &mut open,
                        context_kind(quotes, items, &footnote),
                        None,
                        None,
                        line,
                        None,
                    );
                }
            }
            Event::End(TagEnd::Paragraph) => {
                if footnote.is_none() {
                    flush(&mut open, &mut raw, &mut footnote_blocks);
                }
            }
            Event::Start(Tag::Heading { level, id, .. }) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                let level = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                let id = id
                    .map(|id| id.to_string())
                    .filter(|id| !id.trim().is_empty());
                start_block(&mut open, BlockKind::Heading, Some(level), id, line, None);
            }
            Event::End(TagEnd::Heading(_)) => flush(&mut open, &mut raw, &mut footnote_blocks),
            Event::Start(Tag::BlockQuote(_)) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                quotes += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                quotes = quotes.saturating_sub(1);
            }
            Event::Start(Tag::List(_)) => flush(&mut open, &mut raw, &mut footnote_blocks),
            Event::End(TagEnd::List(_)) => flush(&mut open, &mut raw, &mut footnote_blocks),
            Event::Start(Tag::Item) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                items += 1;
                // A tight item's text comes without a paragraph around it.
                start_block(&mut open, BlockKind::ListItem, None, None, line, None);
            }
            Event::End(TagEnd::Item) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                items = items.saturating_sub(1);
            }
            Event::Start(Tag::FootnoteDefinition(label)) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                footnote = Some(label.to_string());
                start_block(
                    &mut open,
                    BlockKind::Note,
                    None,
                    None,
                    line,
                    Some(label.to_string()),
                );
            }
            Event::End(TagEnd::FootnoteDefinition) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                footnote = None;
            }
            Event::Start(Tag::CodeBlock(_)) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                start_block(
                    &mut open,
                    context_kind(quotes, items, &footnote),
                    None,
                    None,
                    line,
                    None,
                );
                if let Some(block) = open.as_mut() {
                    block.buf.pre += 1;
                }
                marks.push((MarkKind::Code, 0, None));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((kind, start, href)) = marks.pop() {
                    if let Some(block) = open.as_mut() {
                        block.buf.close(kind, start, href, None);
                    }
                }
                flush(&mut open, &mut raw, &mut footnote_blocks);
            }
            Event::Start(Tag::Table(_)) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                in_table = true;
                start_block(&mut open, BlockKind::Table, None, None, line, None);
            }
            Event::End(TagEnd::Table) => {
                in_table = false;
                flush(&mut open, &mut raw, &mut footnote_blocks);
            }
            Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => {
                if let Some(block) = open.as_mut() {
                    block.buf.push_boundary();
                }
                first_cell = true;
            }
            Event::Start(Tag::TableCell) => {
                if let Some(block) = open.as_mut() {
                    if !first_cell {
                        block.buf.push_cell();
                    }
                }
                first_cell = false;
            }
            Event::Start(Tag::HtmlBlock) => {
                flush(&mut open, &mut raw, &mut footnote_blocks);
                html_blocks += 1;
            }
            Event::Start(Tag::Emphasis) => open_mark(&open, &mut marks, MarkKind::Emphasis, None),
            Event::Start(Tag::Strong) => open_mark(&open, &mut marks, MarkKind::Strong, None),
            Event::Start(Tag::Superscript) => {
                open_mark(&open, &mut marks, MarkKind::Superscript, None)
            }
            Event::Start(Tag::Subscript) => open_mark(&open, &mut marks, MarkKind::Subscript, None),
            Event::Start(Tag::Link { dest_url, .. }) => open_mark(
                &open,
                &mut marks,
                MarkKind::Link,
                Some(dest_url.to_string()),
            ),
            Event::End(TagEnd::Emphasis)
            | Event::End(TagEnd::Strong)
            | Event::End(TagEnd::Superscript)
            | Event::End(TagEnd::Subscript)
            | Event::End(TagEnd::Link) => {
                if let Some((kind, start, href)) = marks.pop() {
                    if let Some(block) = open.as_mut() {
                        block.buf.close(kind, start, href, None);
                    }
                }
            }
            Event::Text(text) => {
                ensure_open(&mut open, context_kind(quotes, items, &footnote), line);
                if let Some(block) = open.as_mut() {
                    block.buf.push_verbatim(&text);
                }
            }
            Event::Code(code) => {
                ensure_open(&mut open, context_kind(quotes, items, &footnote), line);
                if let Some(block) = open.as_mut() {
                    let start = block.buf.open();
                    block.buf.push_verbatim(&code);
                    block.buf.close(MarkKind::Code, start, None, None);
                }
            }
            Event::SoftBreak => {
                if let Some(block) = open.as_mut() {
                    block.buf.push_verbatim(" ");
                }
            }
            Event::HardBreak => {
                if let Some(block) = open.as_mut() {
                    block.buf.push_newline();
                }
            }
            Event::FootnoteReference(label) => {
                ensure_open(&mut open, context_kind(quotes, items, &footnote), line);
                if let Some(block) = open.as_mut() {
                    let start = block.buf.open();
                    block.buf.push_verbatim(&label);
                    block
                        .buf
                        .close(MarkKind::Noteref, start, None, Some(label.to_string()));
                }
            }
            Event::Html(_) | Event::InlineHtml(_) => {
                if !in_table {
                    html_blocks += 1;
                }
            }
            _ => {}
        }
    }
    flush(&mut open, &mut raw, &mut footnote_blocks);

    let mut warnings = Vec::new();
    if html_blocks > 0 {
        warnings.push(format!("{html_blocks} pieces of raw HTML were not read"));
    }
    let labels: Vec<Vec<(usize, String)>> = raw
        .iter()
        .map(|block| {
            block
                .marks
                .iter()
                .enumerate()
                .filter_map(|(m, mark)| mark.label.clone().map(|label| (m, label)))
                .collect()
        })
        .collect();
    let (mut blocks, _links) = assemble(raw, &mut warnings);
    for (g, block_labels) in labels.into_iter().enumerate() {
        for (m, label) in block_labels {
            if let Some(&t) = footnote_blocks.get(&label) {
                let note = blocks[t].address.clone();
                blocks[g].marks[m].note = Some(note);
            }
        }
    }
    resolve_notes(&mut blocks, &mut warnings);
    let mut divisions = heading_divisions(&mut blocks);
    crate::count_divisions(&mut divisions, &blocks);
    Ok(finish(
        Format::Markdown,
        Metadata::default(),
        divisions,
        blocks,
        warnings,
    ))
}

fn ensure_open(open: &mut Option<Open>, kind: BlockKind, line: u32) {
    if open.is_none() {
        *open = Some(Open {
            buf: TextBuf::new(),
            kind,
            level: None,
            id: None,
            line,
            footnote: None,
        });
    }
}

fn open_mark(
    open: &Option<Open>,
    marks: &mut Vec<(MarkKind, usize, Option<String>)>,
    kind: MarkKind,
    href: Option<String>,
) {
    let start = open.as_ref().map(|block| block.buf.open()).unwrap_or(0);
    marks.push((kind, start, href));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_blocks_ids_footnotes_and_lists() {
        let source = "# Title {#top}\n\nOne *two* three[^n].\n\n> Quoted\n\n- a\n- b\n\n[^n]: The note.\n\n    second para\n";
        let layer = parse(source.as_bytes()).unwrap();
        let got: Vec<(&str, BlockKind, &str)> = layer
            .blocks
            .iter()
            .map(|b| (b.address.as_str(), b.kind, b.text.as_str()))
            .collect();
        assert_eq!(got[0], ("top", BlockKind::Heading, "Title"));
        assert_eq!(got[1].2, "One two threen.");
        assert_eq!(got[2], ("text~3", BlockKind::Blockquote, "Quoted"));
        assert_eq!(got[3].1, BlockKind::ListItem);
        assert_eq!(got[4].2, "b");
        assert_eq!(got[5].1, BlockKind::Note);
        assert_eq!(got[5].2, "The note.\nsecond para");
        assert_eq!(layer.blocks[1].notes, vec![layer.blocks[5].address.clone()]);
        assert_eq!(layer.blocks[1].source.line, Some(3));
        assert_eq!(layer.divisions[0].address, "top");
    }
}

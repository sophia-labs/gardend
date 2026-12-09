//! Blocks as markdown, for reading. Each block is preceded by an HTML comment holding its address
//! (`<!-- gt-05-p05 -->`), so a reader can cite what it reads; a note call is written as a
//! footnote reference to the note's address, and a note as its definition.

use crate::{Block, BlockKind, MarkKind};

fn escape_inline(text: &str, out: &mut String) {
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '_' | '`' | '[' | ']' | '<') {
            out.push('\\');
        }
        out.push(c);
    }
}

/// The block's text with its marks as markdown.
fn inline(block: &Block) -> String {
    let chars: Vec<char> = block.text.chars().collect();
    let len = chars.len();
    // Positions that a note call's label covers are replaced by the footnote reference.
    let mut hidden = vec![false; len];
    let mut opens: Vec<Vec<(u32, String)>> = vec![Vec::new(); len + 1];
    let mut closes: Vec<Vec<(u32, String)>> = vec![Vec::new(); len + 1];
    let mut code = vec![false; len];
    for mark in &block.marks {
        let (start, end) = (mark.start as usize, (mark.end as usize).min(len));
        if start > len {
            continue;
        }
        let (open, close) = match mark.kind {
            MarkKind::Emphasis => ("*".to_string(), "*".to_string()),
            MarkKind::Strong => ("**".to_string(), "**".to_string()),
            MarkKind::Code => {
                code[start..end].iter_mut().for_each(|c| *c = true);
                ("`".to_string(), "`".to_string())
            }
            MarkKind::Superscript => ("<sup>".to_string(), "</sup>".to_string()),
            MarkKind::Subscript => ("<sub>".to_string(), "</sub>".to_string()),
            MarkKind::Link => match (&mark.address, &mark.href) {
                (Some(address), _) => ("[".to_string(), format!("](#{address})")),
                (None, Some(href)) => ("[".to_string(), format!("]({href})")),
                _ => continue,
            },
            MarkKind::Noteref => match &mark.note {
                Some(note) => {
                    hidden[start..end].iter_mut().for_each(|h| *h = true);
                    (format!("[^{note}]"), String::new())
                }
                None => continue,
            },
        };
        // Longer marks open first and close last.
        opens[start].push((mark.end, open));
        closes[end].push((mark.start, close));
    }
    let mut out = String::new();
    for position in 0..=len {
        let mut ending = std::mem::take(&mut closes[position]);
        ending.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, close) in ending {
            out.push_str(&close);
        }
        let mut starting = std::mem::take(&mut opens[position]);
        starting.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, open) in starting {
            out.push_str(&open);
        }
        if position == len {
            break;
        }
        if hidden[position] {
            continue;
        }
        let c = chars[position];
        if c == '\n' {
            out.push_str("  \n");
        } else if code[position] {
            out.push(c);
        } else {
            escape_inline(&c.to_string(), &mut out);
        }
    }
    out
}

/// A line that markdown would read as structure (`# `, `> `, `- `, `1. `) is escaped.
fn guard_line_starts(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let digits = line.chars().take_while(char::is_ascii_digit).count();
            if digits > 0 && line[digits..].starts_with(". ") {
                format!("{}\\{}", &line[..digits], &line[digits..])
            } else if line.starts_with('#')
                || line.starts_with('>')
                || line.starts_with("- ")
                || line.starts_with("+ ")
            {
                format!("\\{line}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn table(block: &Block) -> Option<String> {
    let rows: Vec<Vec<&str>> = block
        .text
        .split('\n')
        .map(|row| row.split('\t').collect())
        .collect();
    let width = rows.first()?.len();
    if width < 2 || rows.iter().any(|row| row.len() != width) {
        return None;
    }
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        out.push('|');
        for cell in row {
            out.push(' ');
            out.push_str(&cell.replace('|', "\\|"));
            out.push_str(" |");
        }
        out.push('\n');
        if i == 0 {
            out.push('|');
            out.push_str(&" --- |".repeat(width));
            out.push('\n');
        }
    }
    out.pop();
    Some(out)
}

fn render_block(block: &Block) -> String {
    let body = guard_line_starts(&inline(block));
    match block.kind {
        BlockKind::Heading => format!(
            "{} {}",
            "#".repeat(block.level.unwrap_or(1).clamp(1, 6) as usize),
            body.replace("  \n", " ")
        ),
        BlockKind::Paragraph => body,
        BlockKind::Blockquote => body
            .split('\n')
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
        BlockKind::Verse => body,
        BlockKind::ListItem => format!("- {}", body.replace('\n', "\n  ")),
        BlockKind::Note => format!("[^{}]: {}", block.address, body.replace('\n', "\n    ")),
        BlockKind::Table => table(block).unwrap_or(body),
        BlockKind::Figure => format!("*Figure:* {body}"),
    }
}

/// Markdown for `blocks` (then `notes`, if any), each under a comment with its address.
pub fn render_markdown(blocks: &[&Block], notes: &[&Block]) -> String {
    let mut parts = Vec::with_capacity(blocks.len() + notes.len());
    for block in blocks.iter().chain(notes.iter()) {
        parts.push(format!(
            "<!-- {} -->\n{}",
            block.address,
            render_block(block)
        ));
    }
    let mut out = parts.join("\n\n");
    out.push('\n');
    out
}

/// The whole layer as one markdown document, in reading order and without the address comments:
/// what an ingest into a Sophia document takes (notes stay footnote definitions where the book put
/// them).
pub fn render_document_markdown(layer: &crate::TextLayer) -> String {
    let parts: Vec<String> = layer.blocks.iter().map(render_block).collect();
    let mut out = parts.join("\n\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{derive_as, Format};

    #[test]
    fn marks_notes_and_structure_render() {
        let layer = derive_as(
            br##"<html><body><h2 id="h">Title</h2><p id="p">A <em>b</em> c*<a role="doc-noteref" href="#n">1</a></p><p id="n" role="doc-footnote">1. Note</p><blockquote><p id="q">Q1<br/>Q2</p></blockquote></body></html>"##,
            Format::Html,
        )
        .unwrap();
        let blocks: Vec<&Block> = layer.blocks.iter().collect();
        let markdown = render_markdown(&blocks, &[]);
        assert_eq!(
            markdown,
            "<!-- h -->\n## Title\n\n<!-- p -->\nA *b* c\\*[^n]\n\n<!-- n -->\n[^n]: 1\\. Note\n\n<!-- q -->\n> Q1  \n> Q2\n"
        );
    }
}

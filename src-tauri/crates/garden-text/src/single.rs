//! A single file: XHTML or HTML (this module), markdown and plain text (their own modules), all
//! assembled here. Minted addresses have the scope `text`. Divisions: in (X)HTML, the `section`
//! and `article` elements that have ids, when there are any; otherwise, as in markdown, each
//! heading opens a division that runs to the next heading of its level or higher, and takes the
//! heading's address.

use crate::html::walk_document;
use crate::{
    address_summary, count_divisions, decode_text, unique, AddressSource, Block, BlockKind,
    Division, DivisionOrigin, Format, Mark, Metadata, RawBlock, SourceLocator, TextError,
    TextLayer, LAYER_SCHEMA, PARSER_VERSION,
};
use std::collections::{HashMap, HashSet};

pub(crate) const SCOPE: &str = "text";

pub(crate) fn parse_markup(bytes: &[u8], format: Format) -> Result<TextLayer, TextError> {
    let text = decode_text(bytes)?;
    let (root, _) = crate::dom::parse_markup(&text, format == Format::Xhtml || looks_xml(&text))?;
    let doc = walk_document(&root, true);
    let metadata = Metadata {
        title: doc.title.clone(),
        language: doc.language.clone(),
        ..Metadata::default()
    };
    let mut warnings = Vec::new();
    let (mut blocks, links) = assemble(doc.blocks.clone(), &mut warnings);

    // Links inside the file: `#id` lands on the block holding that id.
    let by_index: Vec<String> = blocks.iter().map(|block| block.address.clone()).collect();
    for (g, block) in blocks.iter_mut().enumerate() {
        for (m, href) in &links[g] {
            let Some(fragment) = href.strip_prefix('#') else {
                continue;
            };
            let fragment = percent_encoding::percent_decode_str(fragment).decode_utf8_lossy();
            if let Some(&t) = doc.ids.get(fragment.as_ref()) {
                if t < by_index.len() && t != g {
                    if block.marks[*m].kind == crate::MarkKind::Noteref {
                        block.marks[*m].note = Some(by_index[t].clone());
                    } else {
                        block.marks[*m].address = Some(by_index[t].clone());
                    }
                }
            }
        }
    }
    resolve_notes(&mut blocks, &mut warnings);

    let mut divisions = if doc.has_sections {
        section_divisions(&mut blocks, &doc.blocks)
    } else {
        heading_divisions(&mut blocks)
    };
    count_divisions(&mut divisions, &blocks);
    Ok(finish(format, metadata, divisions, blocks, warnings))
}

fn looks_xml(text: &str) -> bool {
    let head = text.trim_start_matches('\u{feff}').trim_start();
    head.starts_with("<?xml") || head.contains("xmlns=\"http://www.w3.org/1999/xhtml\"")
}

/// Raw blocks to blocks: addresses (own id first, else `text~n`), ordinals, marks. Returns, per
/// block, the marks that carry an href (index into `marks`, href) for the caller to resolve.
pub(crate) fn assemble(
    raw: Vec<RawBlock>,
    _warnings: &mut Vec<String>,
) -> (Vec<Block>, Vec<Vec<(usize, String)>>) {
    let mut taken: HashSet<String> = HashSet::new();
    let mut addresses: Vec<Option<String>> = vec![None; raw.len()];
    for (i, block) in raw.iter().enumerate() {
        if let Some(id) = &block.element_id {
            if taken.insert(id.clone()) {
                addresses[i] = Some(id.clone());
            }
        }
    }
    for (i, block) in raw.iter().enumerate() {
        if addresses[i].is_some() {
            continue;
        }
        let candidate = match &block.element_id {
            Some(id) => format!("{SCOPE}~{id}"),
            None => format!("{SCOPE}~{}", i + 1),
        };
        let address = unique(candidate, &taken);
        taken.insert(address.clone());
        addresses[i] = Some(address);
    }
    let mut links = Vec::with_capacity(raw.len());
    let blocks = raw
        .into_iter()
        .zip(addresses)
        .enumerate()
        .map(|(i, (block, address))| {
            let mut hrefs = Vec::new();
            let marks = block
                .marks
                .iter()
                .enumerate()
                .map(|(m, mark)| {
                    if let Some(href) = &mark.href {
                        hrefs.push((m, href.clone()));
                    }
                    Mark {
                        kind: mark.kind,
                        start: mark.start as u32,
                        end: mark.end as u32,
                        href: mark.href.clone(),
                        address: None,
                        note: None,
                    }
                })
                .collect();
            links.push(hrefs);
            Block {
                address: address.expect("every block has an address"),
                kind: block.kind,
                level: block.level,
                division: Vec::new(),
                ordinal: (i + 1) as u32,
                text: block.text,
                marks,
                notes: Vec::new(),
                source: SourceLocator {
                    spine_href: None,
                    element_id: block.element_id,
                    cfi: None,
                    line: block.line,
                },
            }
        })
        .collect();
    (blocks, links)
}

/// Note calls whose `note` is set: the target becomes a note (when it is a plain paragraph) and
/// the caller lists it.
pub(crate) fn resolve_notes(blocks: &mut [Block], warnings: &mut Vec<String>) {
    let index: HashMap<String, usize> = blocks
        .iter()
        .enumerate()
        .map(|(i, block)| (block.address.clone(), i))
        .collect();
    let mut unresolved = 0usize;
    let mut calls = Vec::new();
    for (g, block) in blocks.iter().enumerate() {
        for (m, mark) in block.marks.iter().enumerate() {
            if mark.kind != crate::MarkKind::Noteref {
                continue;
            }
            match mark.note.as_ref().and_then(|note| index.get(note)) {
                Some(&t) => calls.push((g, m, t)),
                None => unresolved += 1,
            }
        }
    }
    for (g, m, t) in calls {
        if matches!(
            blocks[t].kind,
            BlockKind::Paragraph | BlockKind::ListItem | BlockKind::Blockquote | BlockKind::Verse
        ) {
            blocks[t].kind = BlockKind::Note;
        }
        if blocks[t].kind != BlockKind::Note {
            blocks[g].marks[m].note = None;
            unresolved += 1;
            continue;
        }
        let note = blocks[t].address.clone();
        if !blocks[g].notes.contains(&note) {
            blocks[g].notes.push(note);
        }
    }
    if unresolved > 0 {
        warnings.push(format!("{unresolved} note calls lead to no note"));
    }
}

/// Divisions from headings: a heading of level L opens a division that runs until the next
/// heading of level L or higher. Blocks before the first heading are in no division.
pub(crate) fn heading_divisions(blocks: &mut [Block]) -> Vec<Division> {
    let mut roots: Vec<Division> = Vec::new();
    // The open divisions: (level, path of child indices from the roots).
    let mut stack: Vec<(u8, Vec<usize>)> = Vec::new();
    let mut taken: HashSet<String> = HashSet::new();
    for block in blocks.iter_mut() {
        if block.kind == BlockKind::Heading {
            let level = block.level.unwrap_or(1);
            while stack.last().is_some_and(|(open, _)| *open >= level) {
                stack.pop();
            }
            let address = unique(block.address.clone(), &taken);
            taken.insert(address.clone());
            let division = Division {
                address: address.clone(),
                label: block.text.replace('\n', " "),
                origin: DivisionOrigin::Heading,
                address_source: if block.source.element_id.as_deref() == Some(address.as_str()) {
                    AddressSource::Book
                } else {
                    AddressSource::Minted
                },
                spine_href: None,
                first: None,
                last: None,
                blocks: 0,
                notes: 0,
                children: Vec::new(),
            };
            let path = match stack.last() {
                Some((_, parent)) => {
                    let siblings = &mut node_at(&mut roots, parent).children;
                    siblings.push(division);
                    let mut path = parent.clone();
                    path.push(siblings.len() - 1);
                    path
                }
                None => {
                    roots.push(division);
                    vec![roots.len() - 1]
                }
            };
            stack.push((level, path));
        }
        block.division = stack
            .iter()
            .map(|(_, path)| node_at(&mut roots, path).address.clone())
            .collect();
    }
    roots
}

fn node_at<'a>(roots: &'a mut [Division], path: &[usize]) -> &'a mut Division {
    let mut node = &mut roots[path[0]];
    for &i in &path[1..] {
        node = &mut node.children[i];
    }
    node
}

/// Divisions from `section`/`article` elements with ids, nested as the elements nest.
fn section_divisions(blocks: &mut [Block], raw: &[RawBlock]) -> Vec<Division> {
    let mut roots: Vec<Division> = Vec::new();
    let mut positions: HashMap<String, Vec<usize>> = HashMap::new();
    for (block, raw) in blocks.iter_mut().zip(raw) {
        for depth in 0..raw.sections.len() {
            let id = &raw.sections[depth];
            if positions.contains_key(id) {
                continue;
            }
            let division = Division {
                address: id.clone(),
                label: id.clone(),
                origin: DivisionOrigin::Section,
                address_source: AddressSource::Book,
                spine_href: None,
                first: None,
                last: None,
                blocks: 0,
                notes: 0,
                children: Vec::new(),
            };
            let path = if depth == 0 {
                roots.push(division);
                vec![roots.len() - 1]
            } else {
                let parent = positions[&raw.sections[depth - 1]].clone();
                let siblings = &mut node_at(&mut roots, &parent).children;
                siblings.push(division);
                let mut path = parent;
                path.push(siblings.len() - 1);
                path
            };
            positions.insert(id.clone(), path);
        }
        block.division = raw.sections.clone();
    }
    // A section's label is its first heading.
    for block in blocks.iter() {
        if block.kind != BlockKind::Heading {
            continue;
        }
        if let Some(section) = block.division.last() {
            let node = node_at(&mut roots, &positions[section]);
            if node.label == node.address {
                node.label = block.text.replace('\n', " ");
            }
        }
    }
    roots
}

pub(crate) fn finish(
    format: Format,
    metadata: Metadata,
    divisions: Vec<Division>,
    blocks: Vec<Block>,
    warnings: Vec<String>,
) -> TextLayer {
    let (address_source, address_counts) = address_summary(&blocks);
    TextLayer {
        schema: LAYER_SCHEMA.to_string(),
        parser: PARSER_VERSION.to_string(),
        format,
        address_source,
        address_counts,
        metadata,
        divisions,
        blocks,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_nest_into_divisions() {
        let layer = parse_markup(
            br#"<html><body><p>Before</p><h1 id="a">A</h1><p>a1</p><h2 id="b">B</h2><p>b1</p><h1>C</h1><p>c1</p></body></html>"#,
            Format::Html,
        )
        .unwrap();
        let paths: Vec<(String, Vec<String>)> = layer
            .blocks
            .iter()
            .map(|b| (b.text.clone(), b.division.clone()))
            .collect();
        assert_eq!(paths[0], ("Before".into(), vec![]));
        assert_eq!(paths[2], ("a1".into(), vec!["a".to_string()]));
        assert_eq!(
            paths[4],
            ("b1".into(), vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(paths[6], ("c1".into(), vec!["text~6".to_string()]));
        assert_eq!(layer.divisions.len(), 2);
        assert_eq!(layer.divisions[0].children[0].address, "b");
        assert_eq!(layer.divisions[0].blocks, 4);
        assert_eq!(layer.address_source, AddressSource::Mixed);
    }

    #[test]
    fn sections_with_ids_are_the_divisions_when_present() {
        let layer = parse_markup(
            br#"<html><body><section id="gt-05"><h1 id="gt-05-h">5</h1><p id="gt-05-p01">Text</p></section></body></html>"#,
            Format::Html,
        )
        .unwrap();
        assert_eq!(layer.divisions[0].address, "gt-05");
        assert_eq!(layer.divisions[0].label, "5");
        assert_eq!(layer.blocks[1].division, vec!["gt-05".to_string()]);
        assert_eq!(layer.address_source, AddressSource::Book);
    }
}

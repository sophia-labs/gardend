//! The two books of the drama project, read whole. The expected addresses come from a plain scan
//! of each spine file for the ids on `p`, `h1` and `h2` elements, not from the parser under test.

use garden_text::{
    derive, derive_as, render_document_markdown, render_markdown, select, AddressSource, Block,
    BlockKind, Format, MarkKind, Query, TextError, TextLayer,
};
use std::io::{Cursor, Read, Write};

const GT: &[u8] = include_bytes!("fixtures/nietzsche-geburt-der-tragoedie.epub");
const UDT: &[u8] = include_bytes!("fixtures/benjamin-ursprung-des-deutschen-trauerspiels.epub");

/// The ids of `p`, `h1` and `h2` start tags, file by file in spine order.
fn scanned_ids(epub: &[u8]) -> Vec<String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(epub)).unwrap();
    let mut opf = String::new();
    zip.by_name("OEBPS/content.opf")
        .unwrap()
        .read_to_string(&mut opf)
        .unwrap();
    let mut ids = Vec::new();
    for itemref in opf.split("<itemref idref=\"").skip(1) {
        let idref = &itemref[..itemref.find('"').unwrap()];
        let mut xhtml = String::new();
        zip.by_name(&format!("OEBPS/{idref}.xhtml"))
            .unwrap()
            .read_to_string(&mut xhtml)
            .unwrap();
        for (at, _) in xhtml.match_indices('<') {
            let tag = &xhtml[at + 1..at + 1 + xhtml[at + 1..].find('>').unwrap()];
            let name = tag.split(|c: char| c.is_whitespace()).next().unwrap();
            if !matches!(name, "p" | "h1" | "h2") {
                continue;
            }
            if let Some(start) = tag.find(" id=\"") {
                let rest = &tag[start + 5..];
                ids.push(rest[..rest.find('"').unwrap()].to_string());
            }
        }
    }
    ids
}

fn book_addressed(layer: &TextLayer) -> Vec<String> {
    layer
        .blocks
        .iter()
        .filter(|block| block.source.element_id.as_deref() == Some(block.address.as_str()))
        .map(|block| block.address.clone())
        .collect()
}

fn gt() -> TextLayer {
    derive(
        GT,
        Some("Nietzsche - Die Geburt der Tragoedie.epub"),
        Some("application/epub+zip"),
    )
    .unwrap()
}

fn udt() -> TextLayer {
    derive(
        UDT,
        Some("Benjamin - Ursprung des deutschen Trauerspiels.epub"),
        Some("application/epub+zip"),
    )
    .unwrap()
}

#[test]
fn geburt_der_tragoedie_has_the_books_addresses_in_the_books_order() {
    let layer = gt();
    let expected = scanned_ids(GT);
    assert_eq!(expected.len(), 206);
    assert_eq!(book_addressed(&layer), expected);
    // The title page and the colophon carry no ids: their blocks are minted.
    assert_eq!(layer.address_counts.book, 206);
    assert_eq!(layer.address_counts.minted, 9);
    assert_eq!(layer.blocks.len(), 215);
    assert_eq!(layer.address_source, AddressSource::Mixed);
    let minted: Vec<&str> = layer
        .blocks
        .iter()
        .filter(|block| block.source.element_id.is_none())
        .map(|block| block.address.as_str())
        .collect();
    assert_eq!(
        minted,
        vec![
            "title~1",
            "title~2",
            "title~3",
            "title~4",
            "colophon~1",
            "colophon~2",
            "colophon~3",
            "colophon~4",
            "colophon~5"
        ]
    );
    assert_eq!(layer.note_count(), 0);
    assert_eq!(layer.format, Format::Epub);
    assert_eq!(
        layer.metadata.title.as_deref(),
        Some("Die Geburt der Tragödie")
    );
    assert_eq!(layer.metadata.language.as_deref(), Some("de"));
    assert_eq!(
        layer.metadata.creators,
        vec!["Friedrich Nietzsche".to_string()]
    );
    assert!(layer.warnings.is_empty(), "{:?}", layer.warnings);

    let p05 = layer.block("gt-05-p05").unwrap();
    assert_eq!(p05.kind, BlockKind::Paragraph);
    assert_eq!(
        p05.division,
        vec!["toc~10".to_string(), "gt-05".to_string()]
    );
    assert_eq!(p05.source.spine_href.as_deref(), Some("gt-05.xhtml"));
    assert_eq!(p05.source.element_id.as_deref(), Some("gt-05-p05"));
    assert_eq!(
        p05.source.cfi.as_deref(),
        Some("epubcfi(/6/28[gt-05]!/4/12[gt-05-p05])")
    );
    assert!(
        p05.text
            .contains("dass die ganze Kunstkomödie durchaus nicht für uns"),
        "{}",
        p05.text
    );
    let heading = layer.block("gt-05-h").unwrap();
    assert_eq!(
        (heading.kind, heading.level, heading.text.as_str()),
        (BlockKind::Heading, Some(1), "5")
    );
}

#[test]
fn geburt_der_tragoedie_divisions_follow_the_table_of_contents() {
    let layer = gt();
    let top: Vec<(&str, &str, u32)> = layer
        .divisions
        .iter()
        .map(|d| (d.address.as_str(), d.label.as_str(), d.blocks))
        .collect();
    assert_eq!(top[0], ("title", "Die Geburt der Tragödie", 4));
    assert_eq!(top[1].0, "toc~1");
    assert_eq!(top[1].1, "Versuch einer Selbstkritik (1886)");
    assert_eq!(top[2].0, "gt-vorwort");
    assert_eq!(top[3].0, "toc~10");
    assert_eq!(top[3].1, "Die Geburt der Tragödie");
    assert_eq!(top[4], ("colophon", "About this text", 5));
    assert_eq!(top.len(), 5);
    let chapters: Vec<&str> = layer.divisions[3]
        .children
        .iter()
        .map(|d| d.address.as_str())
        .collect();
    assert_eq!(chapters.len(), 25);
    assert_eq!(chapters[4], "gt-05");
    let gt05 = layer.division("gt-05").unwrap();
    let ids_in_file = scanned_ids(GT)
        .iter()
        .filter(|id| id.starts_with("gt-05-"))
        .count() as u32;
    assert_eq!(gt05.blocks, ids_in_file);
    assert_eq!(gt05.spine_href.as_deref(), Some("gt-05.xhtml"));
    assert_eq!(gt05.address_source, AddressSource::Book);
    // Every block of the book is in exactly one top-level division.
    let total: u32 = layer.divisions.iter().map(|d| d.blocks).sum();
    assert_eq!(total as usize, layer.blocks.len());
}

#[test]
fn ursprung_has_its_addresses_and_its_notes() {
    let layer = udt();
    let expected = scanned_ids(UDT);
    assert_eq!(expected.len(), 610);
    assert_eq!(book_addressed(&layer), expected);
    assert_eq!(layer.address_counts.book, 610);
    assert_eq!(layer.address_counts.minted, 8);
    assert!(layer.warnings.is_empty(), "{:?}", layer.warnings);

    let notes: Vec<&Block> = layer
        .blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Note)
        .collect();
    assert_eq!(notes.len(), 503);
    assert!(notes
        .iter()
        .all(|note| note.address.contains("-n")
            && note.address.ends_with(|c: char| c.is_ascii_digit())));
    // Every note is called, once, from the text of its own part.
    let mut called: Vec<&str> = layer
        .blocks
        .iter()
        .flat_map(|b| b.notes.iter().map(String::as_str))
        .collect();
    assert_eq!(called.len(), 503);
    called.sort();
    called.dedup();
    assert_eq!(called.len(), 503);

    let p01 = layer.block("udt-tt-2-p01").unwrap();
    assert!(
        p01.notes.contains(&"udt-tt-2-n002".to_string()),
        "{:?}",
        p01.notes
    );
    let call = p01
        .marks
        .iter()
        .find(|mark| {
            mark.kind == MarkKind::Noteref && mark.note.as_deref() == Some("udt-tt-2-n002")
        })
        .unwrap();
    let label: String = p01
        .text
        .chars()
        .skip(call.start as usize)
        .take((call.end - call.start) as usize)
        .collect();
    assert_eq!(label, "2");
    let motto = layer.block("udt-tt-2-m02").unwrap();
    assert_eq!(motto.kind, BlockKind::Blockquote);
    assert_eq!(motto.notes, vec!["udt-tt-2-n001".to_string()]);
    let note = layer.block("udt-tt-2-n001").unwrap();
    assert!(note.text.starts_with("1. "), "{}", note.text);
    assert_eq!(
        note.division,
        vec!["toc~2".to_string(), "udt-tt-2".to_string()]
    );
    let tt2 = layer.division("udt-tt-2").unwrap();
    assert_eq!(tt2.notes, 92);
}

#[test]
fn a_layer_is_the_same_on_every_parse() {
    for bytes in [GT, UDT] {
        let first = serde_json::to_vec(&derive_as(bytes, Format::Epub).unwrap()).unwrap();
        let second = serde_json::to_vec(&derive_as(bytes, Format::Epub).unwrap()).unwrap();
        assert_eq!(first, second);
        let back: TextLayer = serde_json::from_slice(&first).unwrap();
        assert_eq!(serde_json::to_vec(&back).unwrap(), first);
    }
}

/// An EPUB 2 with an NCX, no ids anywhere, built here.
fn epub_without_ids() -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let stored =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let files: &[(&str, &str)] = &[
        ("mimetype", "application/epub+zip"),
        (
            "META-INF/container.xml",
            r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OPS/book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        ),
        (
            "OPS/book.opf",
            r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="u"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="u">x</dc:identifier><dc:title>Plain</dc:title></metadata><manifest><item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/><item id="c1" href="text/one.xhtml" media-type="application/xhtml+xml"/><item id="c2" href="text/two%20b.xhtml" media-type="application/xhtml+xml"/></manifest><spine toc="ncx"><itemref idref="c1"/><itemref idref="c2"/></spine></package>"#,
        ),
        (
            "OPS/toc.ncx",
            r#"<?xml version="1.0"?><ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1"><navMap><navPoint id="a" playOrder="1"><navLabel><text>One</text></navLabel><content src="text/one.xhtml"/></navPoint><navPoint id="b" playOrder="2"><navLabel><text>Two</text></navLabel><content src="text/two%20b.xhtml"/></navPoint></navMap></ncx>"#,
        ),
        (
            "OPS/text/one.xhtml",
            r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>One</title></head><body><h1>One</h1><p>Erste Zeile mit »Guillemets« und ß.</p><p>Zweite.</p></body></html>"#,
        ),
        (
            "OPS/text/two b.xhtml",
            "<html><body><h1>Two</h1><p>Not XML&nbsp;at all<p>Still read</body></html>",
        ),
    ];
    for (name, body) in files {
        zip.start_file(*name, stored).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn an_epub_without_ids_gets_minted_addresses_that_hold_across_parses() {
    let bytes = epub_without_ids();
    let first = derive(&bytes, Some("plain.epub"), None).unwrap();
    let second = derive(&bytes, Some("plain.epub"), None).unwrap();
    assert_eq!(first, second);
    let addresses: Vec<&str> = first.blocks.iter().map(|b| b.address.as_str()).collect();
    assert_eq!(
        addresses,
        vec!["c1~1", "c1~2", "c1~3", "c2~1", "c2~2", "c2~3"]
    );
    assert_eq!(first.address_source, AddressSource::Minted);
    assert_eq!(first.blocks[4].text, "Not XML\u{a0}at all");
    let divisions: Vec<(&str, &str)> = first
        .divisions
        .iter()
        .map(|d| (d.address.as_str(), d.label.as_str()))
        .collect();
    assert_eq!(divisions, vec![("c1", "One"), ("c2", "Two")]);
    assert_eq!(first.blocks[3].division, vec!["c2".to_string()]);
    // The format is found from the bytes when nothing else says it.
    assert_eq!(derive(&bytes, None, None).unwrap(), first);
}

#[test]
fn offsets_count_unicode_scalar_values() {
    let html =
        "<html><body><p id=\"x\">𝔊ott »sagt« Fuß: <em>Wort</em> 🌱 <b>Ende</b></p></body></html>";
    let layer = derive_as(html.as_bytes(), Format::Html).unwrap();
    let block = &layer.blocks[0];
    assert_eq!(block.text, "𝔊ott »sagt« Fuß: Wort 🌱 Ende");
    let at = |needle: &str| -> u32 {
        let byte = block.text.find(needle).unwrap();
        block.text[..byte].chars().count() as u32
    };
    let em = block
        .marks
        .iter()
        .find(|m| m.kind == MarkKind::Emphasis)
        .unwrap();
    assert_eq!((em.start, em.end), (at("Wort"), at("Wort") + 4));
    assert_eq!(em.start, 17);
    let strong = block
        .marks
        .iter()
        .find(|m| m.kind == MarkKind::Strong)
        .unwrap();
    assert_eq!((strong.start, strong.end), (at("Ende"), at("Ende") + 4));
    assert_eq!(strong.start, 24);
    // In UTF-16 the same place would be 18 and 26: 𝔊 and 🌱 are two units each.
    assert_eq!(
        block.text.encode_utf16().count() - block.text.chars().count(),
        2
    );
}

#[test]
fn the_text_is_nfc() {
    // "Fuß" and "ü" written decomposed (u + COMBINING DIAERESIS).
    let html = "<html><body><p>Mu\u{308}de <em>Glu\u{308}ck</em></p></body></html>";
    let layer = derive_as(html.as_bytes(), Format::Html).unwrap();
    assert_eq!(layer.blocks[0].text, "Müde Glück");
    let em = &layer.blocks[0].marks[0];
    assert_eq!((em.start, em.end), (5, 10));
}

#[test]
fn malformed_input_is_refused_with_a_reason() {
    let cases: Vec<(&str, Vec<u8>, Format)> = vec![
        ("empty", Vec::new(), Format::Epub),
        (
            "random bytes",
            (0..4096u32)
                .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
                .collect(),
            Format::Epub,
        ),
        ("truncated", GT[..GT.len() / 2].to_vec(), Format::Epub),
        (
            "zip without container",
            {
                let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
                zip.start_file("mimetype", zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(b"application/epub+zip").unwrap();
                zip.finish().unwrap().into_inner()
            },
            Format::Epub,
        ),
        (
            "not UTF-8",
            vec![b'a', 0xff, 0xfe, b'b', b'c'],
            Format::Text,
        ),
        (
            "deep nesting",
            format!("<html><body>{}x</body></html>", "<span>".repeat(400)).into_bytes(),
            Format::Xhtml,
        ),
    ];
    for (name, bytes, format) in cases {
        let result = std::panic::catch_unwind(|| derive_as(&bytes, format));
        let outcome = result.unwrap_or_else(|_| panic!("{name}: the parser panicked"));
        match outcome {
            Err(TextError::Malformed(message)) | Err(TextError::TooLarge(message)) => {
                assert!(!message.is_empty(), "{name}");
            }
            other => panic!("{name}: expected a refusal, got {other:?}"),
        }
    }
    assert!(matches!(
        derive(b"%PDF-1.7", Some("scan.pdf"), Some("application/pdf")),
        Err(TextError::Unsupported(_))
    ));
}

#[test]
fn reading_a_book_by_address_division_and_page() {
    let layer = gt();
    let page = select(
        &layer,
        &Query {
            address: Some("gt-05-p05".into()),
            limit: 10,
            ..Query::default()
        },
    )
    .unwrap();
    assert_eq!(page.blocks.len(), 1);
    let markdown = render_markdown(&page.blocks, &page.notes);
    assert!(markdown.starts_with("<!-- gt-05-p05 -->\n"));
    let division = select(
        &layer,
        &Query {
            division: Some("gt-05".into()),
            limit: 5,
            ..Query::default()
        },
    )
    .unwrap();
    assert_eq!(division.blocks[0].address, "gt-05-h");
    assert_eq!(division.blocks.len(), 5);
    let mut cursor = division.next_cursor.clone();
    let mut read = division.blocks.len();
    while let Some(next) = cursor {
        let page = select(
            &layer,
            &Query {
                division: Some("gt-05".into()),
                limit: 5,
                cursor: Some(next),
                ..Query::default()
            },
        )
        .unwrap();
        read += page.blocks.len();
        cursor = page.next_cursor.clone();
    }
    assert_eq!(read as u32, layer.division("gt-05").unwrap().blocks);

    let udt = udt();
    let with_notes = select(
        &udt,
        &Query {
            address: Some("udt-tt-2-p01".into()),
            limit: 1,
            include_notes: true,
            ..Query::default()
        },
    )
    .unwrap();
    assert_eq!(
        with_notes.notes.len(),
        udt.block("udt-tt-2-p01").unwrap().notes.len()
    );
    let markdown = render_markdown(&with_notes.blocks, &with_notes.notes);
    assert!(markdown.contains("[^udt-tt-2-n002]"));
    // The note's number links back to the paragraph that calls it (the book's back-link has no
    // backlink role, so it is kept; its target, the noteref, is inside udt-tt-2-p01).
    assert!(
        markdown.contains(
            "<!-- udt-tt-2-n002 -->\n[^udt-tt-2-n002]: [2](#udt-tt-2-p01). Johannes Volkelt"
        ),
        "{markdown}"
    );
    let n002 = udt.block("udt-tt-2-n002").unwrap();
    let back = n002
        .marks
        .iter()
        .find(|m| m.kind == MarkKind::Link)
        .unwrap();
    assert_eq!(back.address.as_deref(), Some("udt-tt-2-p01"));
}

#[test]
fn a_whole_book_renders_as_one_markdown_document() {
    let layer = udt();
    let markdown = render_document_markdown(&layer);
    assert!(!markdown.contains("<!--"));
    assert!(
        markdown.starts_with("Walter Benjamin"),
        "{}",
        &markdown[..200]
    );
    // Every note is defined once, and called where its paragraph calls it.
    assert_eq!(markdown.matches("\n[^udt-tt-2-n002]: ").count(), 1);
    assert!(markdown.contains("[^udt-tt-2-n002]"));
    assert_eq!(markdown.matches("]: ").count() >= 503, true);
    let gt = render_document_markdown(&gt());
    assert!(gt.contains("\n# 5\n"), "the heading of section 5");
}

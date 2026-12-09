//! EPUB 2 and 3: `META-INF/container.xml` names the package document; its spine gives the
//! reading order; each spine item's body gives blocks; the table of contents (the EPUB 3 nav
//! document, else the EPUB 2 NCX) gives the divisions.
//!
//! Divisions. Every table-of-contents entry is a division. It starts at its target (a spine item,
//! or the element a fragment names) and runs to the start of the next entry that is not inside it,
//! but never past the end of the last spine item it or its children start in; a block belongs to
//! the deepest entry whose range holds it. So "Die Geburt der Tragödie" spans its 25 chapters and
//! the colophon after the last of them stays outside. A spine item with blocks no entry holds is a
//! division of its own (the title page, the colophon). An entry's address is the spine item's id
//! when the entry is exactly one whole spine item, else the fragment it points at, else minted as
//! `toc~<n>` (n = its position in the table of contents, counted depth first from 1).

use crate::dom::{parse_markup, parse_xml, Elem};
use crate::html::{cfi_escape, cfi_path, walk_document, DocBlocks};
use crate::normalize::collapse;
use crate::{
    address_summary, count_divisions, unique, AddressSource, Block, BlockKind, Division,
    DivisionOrigin, Format, Mark, MarkKind, Metadata, SourceLocator, TextError, TextLayer,
    LAYER_SCHEMA, MAX_BOOK_BYTES, MAX_ENTRY_BYTES, PARSER_VERSION,
};
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};

const MAX_ENTRIES: usize = 20_000;

/// A ZIP whose first entry is `mimetype` reading `application/epub+zip`.
pub(crate) fn looks_like_epub(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04")
        && bytes.len() > 58
        && &bytes[30..38] == b"mimetype"
        && bytes[38..].starts_with(b"application/epub+zip")
}

struct Zip<'a> {
    archive: zip::ZipArchive<Cursor<&'a [u8]>>,
    read_total: u64,
}

impl<'a> Zip<'a> {
    fn open(bytes: &'a [u8]) -> Result<Self, TextError> {
        let archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| {
            TextError::Malformed(format!("not an EPUB (not a ZIP archive: {error})"))
        })?;
        if archive.len() > MAX_ENTRIES {
            return Err(TextError::TooLarge(format!(
                "{} entries in the archive (at most {MAX_ENTRIES})",
                archive.len()
            )));
        }
        Ok(Zip {
            archive,
            read_total: 0,
        })
    }

    fn has(&mut self, path: &str) -> bool {
        self.archive.index_for_name(path).is_some()
    }

    fn read(&mut self, path: &str) -> Result<Vec<u8>, TextError> {
        let entry = self
            .archive
            .by_name(path)
            .map_err(|error| TextError::Malformed(format!("{path}: {error}")))?;
        let mut bytes = Vec::new();
        entry
            .take(MAX_ENTRY_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| TextError::Malformed(format!("{path}: {error}")))?;
        if bytes.len() as u64 > MAX_ENTRY_BYTES {
            return Err(TextError::TooLarge(format!(
                "{path} is larger than {} MiB uncompressed",
                MAX_ENTRY_BYTES / (1024 * 1024)
            )));
        }
        self.read_total += bytes.len() as u64;
        if self.read_total > MAX_BOOK_BYTES {
            return Err(TextError::TooLarge(format!(
                "the book is larger than {} MiB uncompressed",
                MAX_BOOK_BYTES / (1024 * 1024)
            )));
        }
        Ok(bytes)
    }

    fn read_text(&mut self, path: &str) -> Result<String, TextError> {
        let bytes = self.read(path)?;
        crate::decode_text(&bytes).map_err(|error| match error {
            TextError::Malformed(message) => TextError::Malformed(format!("{path}: {message}")),
            other => other,
        })
    }
}

/// The directory part of a path inside the archive ("" for the root).
fn dir_of(path: &str) -> &str {
    path.rfind('/').map(|at| &path[..at]).unwrap_or("")
}

/// Resolve `href` against the directory `base`: drop the query, percent-decode, fold `.` and `..`.
/// Returns the archive path and the fragment.
fn resolve(base: &str, href: &str) -> (String, Option<String>) {
    let (rest, fragment) = match href.split_once('#') {
        Some((rest, fragment)) => (
            rest,
            Some(percent_decode(fragment)).filter(|fragment| !fragment.is_empty()),
        ),
        None => (href, None),
    };
    let rest = rest.split('?').next().unwrap_or("");
    if rest.is_empty() {
        return (String::new(), fragment);
    }
    let decoded = percent_decode(rest);
    let mut parts: Vec<&str> = if decoded.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').filter(|part| !part.is_empty()).collect()
    };
    for part in decoded.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    (parts.join("/"), fragment)
}

fn percent_decode(text: &str) -> String {
    percent_encoding::percent_decode_str(text)
        .decode_utf8_lossy()
        .into_owned()
}

fn is_external(href: &str) -> bool {
    let lower = href.trim().to_ascii_lowercase();
    lower.contains("://") || lower.starts_with("mailto:") || lower.starts_with("data:")
}

struct ManifestItem {
    id: String,
    href: String,
    path: String,
    media_type: String,
    properties: String,
}

struct Package {
    path: String,
    metadata: Metadata,
    manifest: Vec<ManifestItem>,
    spine: Vec<String>,
    spine_step: usize,
    ncx_id: Option<String>,
}

fn read_package(zip: &mut Zip<'_>) -> Result<Package, TextError> {
    if !zip.has("META-INF/container.xml") {
        return Err(TextError::Malformed(
            "not an EPUB: META-INF/container.xml is missing".into(),
        ));
    }
    let container = zip.read_text("META-INF/container.xml")?;
    let container = parse_xml(&container)
        .map_err(|error| TextError::Malformed(format!("META-INF/container.xml: {error}")))?;
    let mut rootfiles = Vec::new();
    container.find_all("rootfile", &mut rootfiles);
    let rootfile = rootfiles
        .iter()
        .find(|rootfile| rootfile.attr("media-type") == Some("application/oebps-package+xml"))
        .or_else(|| rootfiles.first())
        .and_then(|rootfile| rootfile.attr("full-path"))
        .ok_or_else(|| {
            TextError::Malformed("META-INF/container.xml names no package document".into())
        })?;
    let (opf_path, _) = resolve("", rootfile);
    if !zip.has(&opf_path) {
        return Err(TextError::Malformed(format!(
            "the package document {opf_path} is missing"
        )));
    }
    let opf = zip.read_text(&opf_path)?;
    let package =
        parse_xml(&opf).map_err(|error| TextError::Malformed(format!("{opf_path}: {error}")))?;
    if package.name != "package" {
        return Err(TextError::Malformed(format!(
            "{opf_path}: the root element is {}, not package",
            package.name
        )));
    }
    let opf_dir = dir_of(&opf_path).to_string();

    let mut metadata = Metadata::default();
    if let Some(meta) = package.child("metadata") {
        let unique_id = package.attr("unique-identifier");
        for elem in meta.elements() {
            let text = collapse(&elem.text_content());
            if text.is_empty() {
                continue;
            }
            match elem.name.as_str() {
                "title" if metadata.title.is_none() => metadata.title = Some(text),
                "language" if metadata.language.is_none() => metadata.language = Some(text),
                "identifier" => {
                    if metadata.identifier.is_none()
                        || (unique_id.is_some() && elem.attr("id") == unique_id)
                    {
                        metadata.identifier = Some(text);
                    }
                }
                "creator" => metadata.creators.push(text),
                _ => {}
            }
        }
    }

    let manifest_elem = package
        .child("manifest")
        .ok_or_else(|| TextError::Malformed(format!("{opf_path}: no manifest")))?;
    let manifest = manifest_elem
        .elements()
        .filter(|item| item.name == "item")
        .filter_map(|item| {
            let id = item.attr("id")?.trim().to_string();
            let href = item.attr("href")?.trim().to_string();
            let (path, _) = resolve(&opf_dir, &href);
            Some(ManifestItem {
                id,
                href,
                path,
                media_type: item
                    .attr("media-type")
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase(),
                properties: item.attr("properties").unwrap_or("").to_string(),
            })
        })
        .collect();
    let (spine_step, spine_elem) = package
        .elements()
        .enumerate()
        .find(|(_, elem)| elem.name == "spine")
        .ok_or_else(|| TextError::Malformed(format!("{opf_path}: no spine")))?;
    let spine = spine_elem
        .elements()
        .filter(|itemref| itemref.name == "itemref")
        .filter_map(|itemref| itemref.attr("idref").map(|idref| idref.trim().to_string()))
        .collect();
    Ok(Package {
        path: opf_path,
        metadata,
        manifest,
        spine,
        spine_step: (spine_step + 1) * 2,
        ncx_id: spine_elem.attr("toc").map(str::to_string),
    })
}

struct TocEntry {
    label: String,
    target: Option<(String, Option<String>)>,
    children: Vec<TocEntry>,
}

fn nav_entries(list: &Elem, base: &str) -> Vec<TocEntry> {
    let mut entries = Vec::new();
    for item in list.elements().filter(|elem| elem.name == "li") {
        let label_elem = item
            .elements()
            .find(|elem| elem.name == "a" || elem.name == "span");
        let label = label_elem
            .map(|elem| collapse(&elem.text_content()))
            .unwrap_or_default();
        let target = label_elem
            .filter(|elem| elem.name == "a")
            .and_then(|elem| elem.attr("href"))
            .filter(|href| !is_external(href))
            .map(|href| resolve(base, href));
        let children = item
            .elements()
            .find(|elem| elem.name == "ol" || elem.name == "ul")
            .map(|list| nav_entries(list, base))
            .unwrap_or_default();
        entries.push(TocEntry {
            label,
            target,
            children,
        });
    }
    entries
}

fn ncx_entries(parent: &Elem, base: &str) -> Vec<TocEntry> {
    parent
        .elements()
        .filter(|elem| elem.name == "navpoint")
        .map(|point| {
            let label = point
                .child("navlabel")
                .map(|label| collapse(&label.text_content()))
                .unwrap_or_default();
            let target = point
                .child("content")
                .and_then(|content| content.attr("src"))
                .filter(|src| !is_external(src))
                .map(|src| resolve(base, src));
            TocEntry {
                label,
                target,
                children: ncx_entries(point, base),
            }
        })
        .collect()
}

fn read_toc(zip: &mut Zip<'_>, package: &Package, warnings: &mut Vec<String>) -> Vec<TocEntry> {
    if let Some(nav) = package
        .manifest
        .iter()
        .find(|item| item.properties.split_ascii_whitespace().any(|p| p == "nav"))
    {
        match zip
            .read_text(&nav.path)
            .and_then(|text| parse_markup(&text, true).map(|(root, _)| root))
        {
            Ok(root) => {
                let mut navs = Vec::new();
                root.find_all("nav", &mut navs);
                let toc = navs
                    .iter()
                    .find(|nav| {
                        nav.has_token("epub:type", "toc") || nav.has_token("role", "doc-toc")
                    })
                    .or_else(|| navs.first());
                if let Some(list) = toc.and_then(|nav| nav.find("ol")) {
                    return nav_entries(list, dir_of(&nav.path));
                }
                warnings.push(format!("{}: no table of contents list", nav.path));
            }
            Err(error) => warnings.push(format!("navigation document: {error}")),
        }
    }
    let ncx = package
        .ncx_id
        .as_deref()
        .and_then(|id| package.manifest.iter().find(|item| item.id == id))
        .or_else(|| {
            package
                .manifest
                .iter()
                .find(|item| item.media_type == "application/x-dtbncx+xml")
        });
    if let Some(ncx) = ncx {
        match zip
            .read_text(&ncx.path)
            .and_then(|text| parse_xml(&text).map_err(TextError::Malformed))
        {
            // NCX names are camel case (`navPoint`); the tree lower-cases element names.
            Ok(root) => {
                if let Some(map) = root.find("navmap") {
                    return ncx_entries(map, dir_of(&ncx.path));
                }
            }
            Err(error) => warnings.push(format!("NCX: {error}")),
        }
    }
    Vec::new()
}

struct SpineDoc {
    idref: String,
    href: String,
    path: String,
    cfi_prefix: String,
    blocks: DocBlocks,
}

pub(crate) fn parse(bytes: &[u8]) -> Result<TextLayer, TextError> {
    let mut zip = Zip::open(bytes)?;
    let package = read_package(&mut zip)?;
    let mut warnings = Vec::new();
    let toc = read_toc(&mut zip, &package, &mut warnings);

    let mut docs: Vec<SpineDoc> = Vec::new();
    for (position, idref) in package.spine.iter().enumerate() {
        let Some(item) = package.manifest.iter().find(|item| &item.id == idref) else {
            warnings.push(format!("spine item {idref} is not in the manifest"));
            continue;
        };
        if !matches!(
            item.media_type.as_str(),
            "application/xhtml+xml" | "text/html" | "application/x-dtbook+xml" | ""
        ) {
            warnings.push(format!(
                "spine item {idref} ({}) has no text",
                item.media_type
            ));
            continue;
        }
        if !zip.has(&item.path) {
            warnings.push(format!("spine item {idref}: {} is missing", item.path));
            continue;
        }
        let text = zip.read_text(&item.path)?;
        let (root, _) = parse_markup(&text, true)
            .map_err(|error| TextError::Malformed(format!("{}: {error}", item.path)))?;
        let blocks = walk_document(&root, false);
        docs.push(SpineDoc {
            idref: idref.clone(),
            href: item.href.clone(),
            path: item.path.clone(),
            cfi_prefix: format!(
                "/{}/{}[{}]!",
                package.spine_step,
                (position + 1) * 2,
                cfi_escape(idref)
            ),
            blocks,
        });
    }
    if docs.is_empty() {
        return Err(TextError::Malformed(format!(
            "{}: the spine has no readable item",
            package.path
        )));
    }

    // Global positions: offsets[d] is the ordinal (from 0) of document d's first block.
    let mut offsets = vec![0usize];
    for doc in &docs {
        offsets.push(offsets.last().unwrap() + doc.blocks.blocks.len());
    }
    let total = *offsets.last().unwrap();
    let doc_of_path: HashMap<&str, usize> = docs
        .iter()
        .enumerate()
        .map(|(index, doc)| (doc.path.as_str(), index))
        .collect();

    // Addresses: the element's own id where it has one (first use wins), else minted.
    let mut taken: HashSet<String> = HashSet::new();
    let mut addresses: Vec<Option<String>> = vec![None; total];
    for (d, doc) in docs.iter().enumerate() {
        for (i, block) in doc.blocks.blocks.iter().enumerate() {
            if let Some(id) = &block.element_id {
                if taken.insert(id.clone()) {
                    addresses[offsets[d] + i] = Some(id.clone());
                }
            }
        }
    }
    for (d, doc) in docs.iter().enumerate() {
        for (i, block) in doc.blocks.blocks.iter().enumerate() {
            let slot = &mut addresses[offsets[d] + i];
            if slot.is_some() {
                continue;
            }
            let candidate = match &block.element_id {
                Some(id) => format!("{}~{id}", doc.idref),
                None => format!("{}~{}", doc.idref, i + 1),
            };
            let address = unique(candidate, &taken);
            taken.insert(address.clone());
            *slot = Some(address);
        }
    }
    let addresses: Vec<String> = addresses.into_iter().map(Option::unwrap).collect();

    // Resolve a link from document `d` to a global block index.
    let locate = |d: usize, href: &str| -> Option<usize> {
        if is_external(href) {
            return None;
        }
        let (path, fragment) = resolve(dir_of(&docs[d].path), href);
        let target = if path.is_empty() {
            d
        } else {
            *doc_of_path.get(path.as_str())?
        };
        let local = match fragment {
            Some(fragment) => *docs[target].blocks.ids.get(&fragment)?,
            None => 0,
        };
        (local < docs[target].blocks.blocks.len()).then_some(offsets[target] + local)
    };

    let mut blocks: Vec<Block> = Vec::with_capacity(total);
    let mut kinds: Vec<BlockKind> = Vec::with_capacity(total);
    let mut calls: Vec<Vec<(usize, usize)>> = vec![Vec::new(); total];
    let mut unresolved = 0usize;
    for (d, doc) in docs.iter().enumerate() {
        for (i, raw) in doc.blocks.blocks.iter().enumerate() {
            let g = offsets[d] + i;
            let mut marks = Vec::with_capacity(raw.marks.len());
            for (m, mark) in raw.marks.iter().enumerate() {
                let mut out = Mark {
                    kind: mark.kind,
                    start: mark.start as u32,
                    end: mark.end as u32,
                    href: mark.href.clone(),
                    address: None,
                    note: None,
                };
                if let Some(href) = &mark.href {
                    let target = locate(d, href).filter(|&t| t != g);
                    match (mark.kind, target) {
                        (MarkKind::Noteref, Some(t)) => calls[g].push((m, t)),
                        (MarkKind::Noteref, None) => unresolved += 1,
                        (_, Some(t)) => out.address = Some(addresses[t].clone()),
                        _ => {}
                    }
                }
                marks.push(out);
            }
            kinds.push(raw.kind);
            blocks.push(Block {
                address: addresses[g].clone(),
                kind: raw.kind,
                level: raw.level,
                division: Vec::new(),
                ordinal: (g + 1) as u32,
                text: raw.text.clone(),
                marks,
                notes: Vec::new(),
                source: SourceLocator {
                    spine_href: Some(doc.href.clone()),
                    element_id: raw.element_id.clone(),
                    cfi: Some(format!(
                        "epubcfi({}{})",
                        doc.cfi_prefix,
                        cfi_path(&raw.path)
                    )),
                    line: None,
                },
            });
        }
    }
    // Note calls: the target is a note (a plain paragraph becomes one); the caller lists it.
    for g in 0..total {
        for &(m, t) in &calls[g] {
            if matches!(
                kinds[t],
                BlockKind::Paragraph
                    | BlockKind::ListItem
                    | BlockKind::Blockquote
                    | BlockKind::Verse
            ) {
                kinds[t] = BlockKind::Note;
            }
            if kinds[t] != BlockKind::Note {
                unresolved += 1;
                continue;
            }
            let note = addresses[t].clone();
            blocks[g].marks[m].note = Some(note.clone());
            if !blocks[g].notes.contains(&note) {
                blocks[g].notes.push(note);
            }
        }
    }
    for (block, kind) in blocks.iter_mut().zip(kinds) {
        block.kind = kind;
    }
    if unresolved > 0 {
        warnings.push(format!("{unresolved} note calls lead to no note"));
    }

    let mut divisions = divisions(&docs, &offsets, &toc, &mut blocks, &mut warnings);
    count_divisions(&mut divisions, &blocks);
    let (address_source, address_counts) = address_summary(&blocks);
    Ok(TextLayer {
        schema: LAYER_SCHEMA.to_string(),
        parser: PARSER_VERSION.to_string(),
        format: Format::Epub,
        address_source,
        address_counts,
        metadata: package.metadata,
        divisions,
        blocks,
        warnings,
    })
}

struct Flat {
    label: String,
    fragment: Option<String>,
    doc: Option<usize>,
    start: usize,
    parent: Option<usize>,
    depth: usize,
    /// Preorder index just past this entry's subtree.
    subtree_end: usize,
}

fn flatten(
    entries: &[TocEntry],
    parent: Option<usize>,
    depth: usize,
    docs: &[SpineDoc],
    offsets: &[usize],
    out: &mut Vec<Flat>,
    warnings: &mut Vec<String>,
) {
    for entry in entries {
        let own = entry.target.as_ref().and_then(|(path, fragment)| {
            let Some(d) = docs.iter().position(|doc| &doc.path == path) else {
                warnings.push(format!(
                    "table of contents entry \"{}\" points at {path}, which is not in the spine",
                    entry.label
                ));
                return None;
            };
            let local = match fragment {
                Some(fragment) => match docs[d].blocks.ids.get(fragment) {
                    Some(&local) => local,
                    None => {
                        warnings.push(format!(
                            "table of contents entry \"{}\": no element {fragment} in {path}",
                            entry.label
                        ));
                        0
                    }
                },
                None => 0,
            };
            Some((d, fragment.clone(), offsets[d] + local))
        });
        let index = out.len();
        out.push(Flat {
            label: entry.label.clone(),
            fragment: own.as_ref().and_then(|(_, fragment, _)| fragment.clone()),
            doc: own.as_ref().map(|(d, _, _)| *d),
            start: own
                .as_ref()
                .map(|(_, _, start)| *start)
                .unwrap_or(usize::MAX),
            parent,
            depth,
            subtree_end: 0,
        });
        flatten(
            &entry.children,
            Some(index),
            depth + 1,
            docs,
            offsets,
            out,
            warnings,
        );
        out[index].subtree_end = out.len();
        if out[index].doc.is_none() {
            // A heading entry with no link starts where its first child starts.
            let first = out[index + 1..]
                .iter()
                .take(out[index].subtree_end - index - 1)
                .filter(|child| child.start != usize::MAX)
                .min_by_key(|child| child.start)
                .map(|child| (child.start, child.doc));
            if let Some((start, doc)) = first {
                out[index].start = start;
                out[index].doc = doc;
            }
        }
    }
}

fn divisions(
    docs: &[SpineDoc],
    offsets: &[usize],
    toc: &[TocEntry],
    blocks: &mut [Block],
    warnings: &mut Vec<String>,
) -> Vec<Division> {
    let mut flat = Vec::new();
    flatten(toc, None, 0, docs, offsets, &mut flat, warnings);
    let n = flat.len();
    let total = blocks.len();
    let doc_of_block = |g: usize| offsets.partition_point(|&offset| offset <= g) - 1;

    // The last spine item each entry or one of its children starts in.
    let mut last_doc = vec![None::<usize>; n];
    for i in (0..n).rev() {
        let mut last = flat[i].doc;
        for j in i + 1..flat[i].subtree_end {
            if flat[j].parent == Some(i) {
                last = last.max(last_doc[j]);
            }
        }
        last_doc[i] = last;
    }
    let mut ends = vec![0usize; n];
    for i in 0..n {
        if flat[i].start == usize::MAX {
            continue;
        }
        let mut end = last_doc[i].map(|d| offsets[d + 1]).unwrap_or(flat[i].start);
        for later in &flat[flat[i].subtree_end..] {
            if later.start != usize::MAX && later.start >= flat[i].start {
                end = end.min(later.start);
            }
        }
        ends[i] = end.max(flat[i].start);
    }

    // The deepest entry holding each block.
    let mut owner = vec![None::<usize>; total];
    for (g, slot) in owner.iter_mut().enumerate() {
        let mut best: Option<usize> = None;
        for i in 0..n {
            if flat[i].start != usize::MAX && flat[i].start <= g && g < ends[i] {
                if best.is_none_or(|b| flat[i].depth >= flat[b].depth) {
                    best = Some(i);
                }
            }
        }
        *slot = best;
    }

    // Addresses, children first so a chapter takes its file's id before the part around it.
    let mut taken: HashSet<String> = HashSet::new();
    let mut division_address = vec![String::new(); n];
    let mut division_source = vec![AddressSource::Minted; n];
    for i in (0..n).rev() {
        let entry = &flat[i];
        let mut candidate = None;
        if let Some(d) = entry.doc {
            let whole = entry.fragment.is_none()
                && entry.start == offsets[d]
                && ends[i] == offsets[d + 1]
                && offsets[d + 1] > offsets[d];
            if whole && !taken.contains(&docs[d].idref) {
                candidate = Some(docs[d].idref.clone());
            }
        }
        if candidate.is_none() {
            if let Some(fragment) = &entry.fragment {
                if !taken.contains(fragment) {
                    candidate = Some(fragment.clone());
                }
            }
        }
        match candidate {
            Some(address) => {
                division_source[i] = AddressSource::Book;
                taken.insert(address.clone());
                division_address[i] = address;
            }
            None => {
                let address = unique(format!("toc~{}", i + 1), &taken);
                taken.insert(address.clone());
                division_address[i] = address;
            }
        }
    }

    // Spine items with blocks no entry holds are divisions of their own.
    let mut spine_division: HashMap<usize, String> = HashMap::new();
    for g in 0..total {
        if owner[g].is_some() {
            continue;
        }
        let d = doc_of_block(g);
        spine_division.entry(d).or_insert_with(|| {
            let address = unique(docs[d].idref.clone(), &taken);
            taken.insert(address.clone());
            address
        });
    }

    // Each block's path.
    for (g, block) in blocks.iter_mut().enumerate() {
        block.division = match owner[g] {
            Some(mut i) => {
                let mut path = vec![division_address[i].clone()];
                while let Some(parent) = flat[i].parent {
                    path.push(division_address[parent].clone());
                    i = parent;
                }
                path.reverse();
                path
            }
            None => vec![spine_division[&doc_of_block(g)].clone()],
        };
    }

    // The tree: entries in table-of-contents order, spine divisions placed by where they start.
    fn build(
        i: usize,
        flat: &[Flat],
        docs: &[SpineDoc],
        offsets: &[usize],
        ends: &[usize],
        address: &[String],
        source: &[AddressSource],
    ) -> Division {
        let entry = &flat[i];
        let children = (i + 1..entry.subtree_end)
            .filter(|&j| flat[j].parent == Some(i))
            .map(|j| build(j, flat, docs, offsets, ends, address, source))
            .collect();
        let whole_doc = entry.doc.filter(|&d| {
            entry.fragment.is_none() && entry.start == offsets[d] && ends[i] == offsets[d + 1]
        });
        Division {
            address: address[i].clone(),
            label: entry.label.clone(),
            origin: DivisionOrigin::Toc,
            address_source: source[i],
            spine_href: whole_doc.map(|d| docs[d].href.clone()),
            first: None,
            last: None,
            blocks: 0,
            notes: 0,
            children,
        }
    }
    let mut top: Vec<(usize, Division)> = (0..n)
        .filter(|&i| flat[i].parent.is_none())
        .map(|i| {
            (
                flat[i].start,
                build(
                    i,
                    &flat,
                    docs,
                    offsets,
                    &ends,
                    &division_address,
                    &division_source,
                ),
            )
        })
        .collect();
    let mut spine: Vec<(&usize, &String)> = spine_division.iter().collect();
    spine.sort();
    for (&d, address) in spine {
        let first = (offsets[d]..offsets[d + 1])
            .find(|&g| owner[g].is_none())
            .unwrap_or(offsets[d]);
        let label = docs[d]
            .blocks
            .title
            .clone()
            .or_else(|| {
                blocks[offsets[d]..offsets[d + 1]]
                    .iter()
                    .find(|block| block.kind == BlockKind::Heading)
                    .map(|block| block.text.clone())
            })
            .unwrap_or_else(|| docs[d].href.clone());
        top.push((
            first,
            Division {
                address: address.clone(),
                label,
                origin: DivisionOrigin::Spine,
                address_source: if address == &docs[d].idref {
                    AddressSource::Book
                } else {
                    AddressSource::Minted
                },
                spine_href: Some(docs[d].href.clone()),
                first: None,
                last: None,
                blocks: 0,
                notes: 0,
                children: Vec::new(),
            },
        ));
    }
    top.sort_by_key(|(start, _)| *start);
    top.into_iter().map(|(_, division)| division).collect()
}

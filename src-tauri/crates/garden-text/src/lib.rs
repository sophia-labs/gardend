//! The text layer of an artifact: its text as blocks, each with a stable address.
//!
//! One function, [`derive`], reads the bytes of a file (EPUB, XHTML, HTML, markdown or plain
//! text) and returns a [`TextLayer`]: blocks in reading order, each with an address, a kind, a
//! division path, an ordinal, its plain text in NFC, inline marks with offsets counted in Unicode
//! scalar values, the notes it calls, and where it came from in the file; plus the division tree.
//! Nothing else goes in: the same bytes and the same [`PARSER_VERSION`] give the same layer, byte
//! for byte once serialized. That is what lets the engine bind a layer to the SHA-256 of an
//! artifact's issue and re-derive it when the stored copy is missing.
//!
//! # Addresses
//!
//! A block's address is the file's own element id where the block's element has one (`gt-05-p05`).
//! Otherwise it is minted from where the block sits: `<scope>~<n>`, the n-th block (counting every
//! block, from 1) of a spine item, `<scope>` being the item's manifest id; for a single file the
//! scope is `text`. A minted address always contains `~`. If an id is used by two spine items (ids
//! are unique per file, not per book), the first keeps it and later ones become `<scope>~<id>`. Any
//! collision left over gets a `~2`, `~3` suffix. All of this is a function of the bytes, which an
//! issue never changes, so the addresses are stable; but they are a function of the parser too:
//! a parser that segments blocks differently mints different addresses, which is why
//! [`PARSER_VERSION`] is recorded in every layer and must change when the output for some input
//! would.
//!
//! # Notes
//!
//! A note is recognised from explicit markup only, never from looks:
//! - an element whose `epub:type` has `footnote`, `endnote`, `rearnote` or `note`, or whose `role`
//!   is `doc-footnote` or `doc-endnote`, is one block of kind `note` (its paragraphs joined by a
//!   newline);
//! - a link whose `epub:type` has `noteref`, or whose `role` is `doc-noteref`, is a note call: its
//!   target's block is listed in the calling block's `notes`, the call gets a `noteref` mark, and a
//!   target block that is a plain paragraph becomes a `note`;
//! - in markdown, a footnote definition is a note and `[^label]` is a call.
//!
//! The books built by `build_epub.py` mark every note `epub:type="footnote"` and every call
//! `epub:type="noteref"`. A call keeps its label in the text (`… bringt«. 2 So jene …`) under its
//! `noteref` mark, so the text is what a reader sees; a quote matcher can skip the mark.
//! A back-link (`epub:type="backlink"`, `role="doc-backlink"`) is navigation, not text, and is left
//! out.

mod dom;
mod epub;
mod html;
mod markdown;
mod normalize;
mod plain;
mod render;
mod select;
mod single;

use serde::{Deserialize, Serialize};

pub use render::{render_document_markdown, render_markdown};
pub use select::{select, Page, Query, SelectError};

/// The shape of a serialized layer.
pub const LAYER_SCHEMA: &str = "sophia.text-layer/1";

/// The parser that made a layer. Bump it whenever the layer of some input would change.
pub const PARSER_VERSION: &str = "garden-text/1";

/// Bytes of one entry of an EPUB the parser will read; more is refused.
pub const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// Bytes of all the entries of an EPUB the parser will read together.
pub const MAX_BOOK_BYTES: u64 = 512 * 1024 * 1024;

/// How deeply elements may nest before the file is refused.
pub const MAX_DEPTH: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Epub,
    Xhtml,
    Html,
    Markdown,
    Text,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Epub => "epub",
            Format::Xhtml => "xhtml",
            Format::Html => "html",
            Format::Markdown => "markdown",
            Format::Text => "text",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AddressSource {
    /// Every address is the file's own id.
    Book,
    /// Every address was minted by the parser.
    Minted,
    /// Some of each.
    Mixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlockKind {
    Heading,
    Paragraph,
    Blockquote,
    Verse,
    Note,
    ListItem,
    Table,
    Figure,
}

impl BlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockKind::Heading => "heading",
            BlockKind::Paragraph => "paragraph",
            BlockKind::Blockquote => "blockquote",
            BlockKind::Verse => "verse",
            BlockKind::Note => "note",
            BlockKind::ListItem => "list-item",
            BlockKind::Table => "table",
            BlockKind::Figure => "figure",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarkKind {
    Emphasis,
    Strong,
    Superscript,
    Subscript,
    Code,
    Link,
    Noteref,
}

/// An inline mark over `text[start..end]`, offsets in Unicode scalar values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    #[serde(rename = "type")]
    pub kind: MarkKind,
    pub start: u32,
    pub end: u32,
    /// A link's target as written in the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    /// A link inside the file: the address of the block it lands on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// A note call: the address of the note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Where a block came from in the file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceLocator {
    /// EPUB: the spine item's `href` as the package document writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spine_href: Option<String>,
    /// The element id the address was taken from; absent when the address was minted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_id: Option<String>,
    /// EPUB: a canonical fragment identifier for the block's element (EPUB CFI 1.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfi: Option<String>,
    /// Markdown and text: the 1-based line the block starts on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Block {
    pub address: String,
    pub kind: BlockKind,
    /// Headings only: 1 to 6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    /// Addresses of the divisions the block is in, outermost first.
    pub division: Vec<String>,
    /// Position in reading order, from 1.
    pub ordinal: u32,
    pub text: String,
    pub marks: Vec<Mark>,
    /// Addresses of the notes this block calls, in the order it calls them.
    pub notes: Vec<String>,
    pub source: SourceLocator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DivisionOrigin {
    /// An entry of the EPUB's table of contents.
    Toc,
    /// An EPUB spine item no table-of-contents entry covers.
    Spine,
    /// A `section` or `article` element with an id.
    Section,
    /// A heading and what follows it up to the next heading of its level or higher.
    Heading,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Division {
    /// Unique among divisions (a division and a block may share an address: they are read with
    /// different parameters).
    pub address: String,
    pub label: String,
    pub origin: DivisionOrigin,
    /// `book` when the address is the file's own id (an element id or a spine item id).
    pub address_source: AddressSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spine_href: Option<String>,
    /// Ordinals of the first and last block in the division, children included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<u32>,
    /// Blocks in the division, children and notes included.
    pub blocks: u32,
    /// Notes among them.
    pub notes: u32,
    pub children: Vec<Division>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub creators: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressCounts {
    pub book: u32,
    pub minted: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextLayer {
    /// [`LAYER_SCHEMA`].
    pub schema: String,
    /// [`PARSER_VERSION`] of the parser that made it.
    pub parser: String,
    pub format: Format,
    pub address_source: AddressSource,
    pub address_counts: AddressCounts,
    pub metadata: Metadata,
    pub divisions: Vec<Division>,
    pub blocks: Vec<Block>,
    /// Things the parser passed over (a missing spine item, an unresolved note call, ...).
    pub warnings: Vec<String>,
}

impl TextLayer {
    pub fn block(&self, address: &str) -> Option<&Block> {
        self.blocks.iter().find(|block| block.address == address)
    }

    pub fn division(&self, address: &str) -> Option<&Division> {
        fn find<'a>(divisions: &'a [Division], address: &str) -> Option<&'a Division> {
            for division in divisions {
                if division.address == address {
                    return Some(division);
                }
                if let Some(found) = find(&division.children, address) {
                    return Some(found);
                }
            }
            None
        }
        find(&self.divisions, address)
    }

    pub fn note_count(&self) -> usize {
        self.blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Note)
            .count()
    }
}

/// Why a file has no text layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextError {
    /// The format is not one this parser reads (PDF, images, ...).
    Unsupported(String),
    /// The file says it is one of the formats but cannot be read as it.
    Malformed(String),
    /// The file is bigger than the parser will read.
    TooLarge(String),
}

impl std::fmt::Display for TextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TextError::Unsupported(message) => write!(f, "no text layer for this file: {message}"),
            TextError::Malformed(message) => write!(f, "cannot read this file: {message}"),
            TextError::TooLarge(message) => write!(f, "file too large for a text layer: {message}"),
        }
    }
}

impl std::error::Error for TextError {}

fn extension(filename: &str) -> Option<String> {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty()).then(|| ext.to_ascii_lowercase())
}

/// The format a file is read as: its MIME type when that names one, else its filename's
/// extension, else (for a ZIP whose `mimetype` entry says so) EPUB. `None` means no text layer.
pub fn detect_format(
    bytes: &[u8],
    filename: Option<&str>,
    mime_type: Option<&str>,
) -> Option<Format> {
    let mime = mime_type
        .map(|m| {
            m.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    let by_mime = match mime.as_str() {
        "application/epub+zip" => Some(Format::Epub),
        "application/xhtml+xml" => Some(Format::Xhtml),
        "text/html" => Some(Format::Html),
        "text/markdown" | "text/x-markdown" => Some(Format::Markdown),
        "text/plain" => Some(Format::Text),
        _ => None,
    };
    if by_mime.is_some() {
        return by_mime;
    }
    let generic =
        mime.is_empty() || mime == "application/octet-stream" || mime == "application/zip";
    if !generic {
        return None;
    }
    let by_extension = filename
        .and_then(extension)
        .and_then(|ext| match ext.as_str() {
            "epub" => Some(Format::Epub),
            "xhtml" | "xht" => Some(Format::Xhtml),
            "html" | "htm" => Some(Format::Html),
            "md" | "markdown" => Some(Format::Markdown),
            "txt" | "text" => Some(Format::Text),
            _ => None,
        });
    by_extension.or_else(|| epub::looks_like_epub(bytes).then_some(Format::Epub))
}

/// Whether a file of this name and type gets a text layer (without reading it).
pub fn supports(filename: Option<&str>, mime_type: Option<&str>) -> bool {
    detect_format(&[], filename, mime_type).is_some()
}

/// Derive the text layer of a file.
pub fn derive(
    bytes: &[u8],
    filename: Option<&str>,
    mime_type: Option<&str>,
) -> Result<TextLayer, TextError> {
    let Some(format) = detect_format(bytes, filename, mime_type) else {
        return Err(TextError::Unsupported(format!(
            "{} is not EPUB, XHTML, HTML, markdown or plain text",
            match (mime_type, filename) {
                (Some(mime), _) if !mime.trim().is_empty() => mime.to_string(),
                (_, Some(name)) => name.to_string(),
                _ => "the file".to_string(),
            }
        )));
    };
    derive_as(bytes, format)
}

/// Stack for the parser's own thread. Reading nested markup recurses (in `roxmltree`, and in the
/// walk over the tree); a caller's thread may have as little as 2 MiB (tokio's workers, test
/// threads), which a debug build exhausts at about 150 levels. Depth is bounded by [`MAX_DEPTH`];
/// this stack holds that bound with a wide margin.
const PARSER_STACK_BYTES: usize = 64 * 1024 * 1024;

/// Derive the text layer of a file read as `format`. The work runs on a thread of its own with a
/// large stack; a panic in it (a bug, or a library meeting input it cannot take) is returned as a
/// refusal, never propagated.
pub fn derive_as(bytes: &[u8], format: Format) -> Result<TextLayer, TextError> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("garden-text".to_string())
            .stack_size(PARSER_STACK_BYTES)
            .spawn_scoped(scope, || match format {
                Format::Epub => epub::parse(bytes),
                Format::Xhtml | Format::Html => single::parse_markup(bytes, format),
                Format::Markdown => markdown::parse(bytes),
                Format::Text => plain::parse(bytes),
            })
            .map_err(|error| {
                TextError::Malformed(format!("could not start the parser: {error}"))
            })?;
        worker.join().unwrap_or_else(|panic| {
            let message = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "no message".to_string());
            Err(TextError::Malformed(format!(
                "the parser failed on this file (a bug in {PARSER_VERSION}): {message}"
            )))
        })
    })
}

/// UTF-8 text of a single-file input: a UTF-8 BOM is dropped, UTF-16 with a BOM is decoded, and
/// anything else that is not UTF-8 is refused (a lossy decode would put text in the layer that is
/// not in the file).
pub(crate) fn decode_text(bytes: &[u8]) -> Result<String, TextError> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return std::str::from_utf8(rest)
            .map(str::to_owned)
            .map_err(|error| TextError::Malformed(format!("not UTF-8: {error}")));
    }
    let utf16 = |rest: &[u8], big_endian: bool| -> Result<String, TextError> {
        if rest.len() % 2 != 0 {
            return Err(TextError::Malformed(
                "UTF-16 with an odd number of bytes".into(),
            ));
        }
        let units = rest.chunks_exact(2).map(|pair| {
            if big_endian {
                u16::from_be_bytes([pair[0], pair[1]])
            } else {
                u16::from_le_bytes([pair[0], pair[1]])
            }
        });
        char::decode_utf16(units)
            .collect::<Result<String, _>>()
            .map_err(|error| TextError::Malformed(format!("invalid UTF-16: {error}")))
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, false);
    }
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|error| {
            TextError::Malformed(format!(
                "not UTF-8 ({error}); only UTF-8 and UTF-16 with a byte-order mark are read"
            ))
        })
}

/// The internal shape every reader produces before addresses are assigned.
#[derive(Debug, Clone)]
pub(crate) struct RawBlock {
    pub element_id: Option<String>,
    pub kind: BlockKind,
    pub level: Option<u8>,
    pub text: String,
    pub marks: Vec<RawMark>,
    /// Steps from the document's root element to the block's element: (index among element
    /// children, id).
    pub path: Vec<(usize, Option<String>)>,
    pub line: Option<u32>,
    /// Ids of the enclosing `section`/`article` elements that have one, outermost first.
    pub sections: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RawMark {
    pub kind: MarkKind,
    pub start: usize,
    pub end: usize,
    pub href: Option<String>,
    /// Markdown footnote label, resolved after the parse.
    pub label: Option<String>,
}

/// Count of book and minted addresses, and the summary of them.
pub(crate) fn address_summary(blocks: &[Block]) -> (AddressSource, AddressCounts) {
    let book = blocks
        .iter()
        .filter(|block| block.source.element_id.as_deref() == Some(block.address.as_str()))
        .count() as u32;
    let minted = blocks.len() as u32 - book;
    let source = match (book, minted) {
        (_, 0) => AddressSource::Book,
        (0, _) => AddressSource::Minted,
        _ => AddressSource::Mixed,
    };
    (source, AddressCounts { book, minted })
}

/// Fill a division tree's counts and ordinal ranges from the blocks' division paths.
pub(crate) fn count_divisions(divisions: &mut [Division], blocks: &[Block]) {
    use std::collections::HashMap;
    let mut stats: HashMap<&str, (u32, u32, u32, u32)> = HashMap::new();
    for block in blocks {
        for address in &block.division {
            let entry = stats.entry(address.as_str()).or_insert((0, 0, u32::MAX, 0));
            entry.0 += 1;
            if block.kind == BlockKind::Note {
                entry.1 += 1;
            }
            entry.2 = entry.2.min(block.ordinal);
            entry.3 = entry.3.max(block.ordinal);
        }
    }
    fn fill(divisions: &mut [Division], stats: &HashMap<&str, (u32, u32, u32, u32)>) {
        for division in divisions {
            if let Some(&(blocks, notes, first, last)) = stats.get(division.address.as_str()) {
                division.blocks = blocks;
                division.notes = notes;
                division.first = Some(first);
                division.last = Some(last);
            } else {
                division.blocks = 0;
                division.notes = 0;
                division.first = None;
                division.last = None;
            }
            fill(&mut division.children, stats);
        }
    }
    fill(divisions, &stats);
}

/// A `~`-suffixed variant of `candidate` that `taken` does not hold yet.
pub(crate) fn unique(candidate: String, taken: &std::collections::HashSet<String>) -> String {
    if !taken.contains(&candidate) {
        return candidate;
    }
    (2..)
        .map(|n| format!("{candidate}~{n}"))
        .find(|attempt| !taken.contains(attempt))
        .expect("an unbounded range always finds a free suffix")
}

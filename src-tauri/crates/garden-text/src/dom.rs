//! A small element tree both readers build: XHTML through `roxmltree` (strict XML, as EPUB
//! content documents are), HTML through `scraper`'s HTML5 parser, which also takes any XHTML that
//! is not well-formed XML. Attribute names keep the prefixes the walker asks for (`epub:type`,
//! `xml:lang`); element names are lower case.

use crate::{TextError, MAX_DEPTH};

const OPS_NS: &str = "http://www.idpf.org/2007/ops";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

#[derive(Debug)]
pub(crate) enum Node {
    Elem(Elem),
    Text(String),
}

#[derive(Debug)]
pub(crate) struct Elem {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
}

impl Elem {
    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// The element's id, when it has a non-empty one.
    pub fn id(&self) -> Option<&str> {
        self.attr("id").map(str::trim).filter(|id| !id.is_empty())
    }

    /// Whether a whitespace-separated attribute (`epub:type`, `role`, `class`) has `token`.
    pub fn has_token(&self, key: &str, token: &str) -> bool {
        self.attr(key).is_some_and(|value| {
            value
                .split_ascii_whitespace()
                .any(|part| part.eq_ignore_ascii_case(token))
        })
    }

    pub fn has_any_token(&self, key: &str, tokens: &[&str]) -> bool {
        tokens.iter().any(|token| self.has_token(key, token))
    }

    pub fn elements(&self) -> impl Iterator<Item = &Elem> {
        self.children.iter().filter_map(|node| match node {
            Node::Elem(elem) => Some(elem),
            Node::Text(_) => None,
        })
    }

    pub fn child(&self, name: &str) -> Option<&Elem> {
        self.elements().find(|elem| elem.name == name)
    }

    /// The first descendant (or self) named `name`, depth first.
    pub fn find(&self, name: &str) -> Option<&Elem> {
        if self.name == name {
            return Some(self);
        }
        self.elements().find_map(|elem| elem.find(name))
    }

    pub fn find_all<'a>(&'a self, name: &str, out: &mut Vec<&'a Elem>) {
        if self.name == name {
            out.push(self);
        }
        for elem in self.elements() {
            elem.find_all(name, out);
        }
    }

    /// All the text under the element, concatenated as it stands.
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        fn walk(elem: &Elem, out: &mut String) {
            for node in &elem.children {
                match node {
                    Node::Text(text) => out.push_str(text),
                    Node::Elem(child) => walk(child, out),
                }
            }
        }
        walk(self, &mut out);
        out
    }
}

/// Whether the elements of an XML text nest deeper than `limit`. `roxmltree` recurses as elements
/// nest, so a hostile file could exhaust the stack before any check of ours ran; this scan of the
/// tags runs first. It is exact for well-formed XML and only ever errs high for HTML.
pub(crate) fn xml_nests_deeper_than(text: &str, limit: usize) -> bool {
    let bytes = text.as_bytes();
    let find = |from: usize, needle: &[u8]| -> usize {
        bytes[from.min(bytes.len())..]
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|at| from + at + needle.len())
            .unwrap_or(bytes.len())
    };
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &bytes[i + 1..];
        if rest.starts_with(b"!--") {
            i = find(i + 4, b"-->");
        } else if rest.starts_with(b"![CDATA[") {
            i = find(i + 9, b"]]>");
        } else if rest.starts_with(b"?") {
            i = find(i + 2, b"?>");
        } else if rest.starts_with(b"!") {
            // A doctype, perhaps with an internal subset.
            let close = find(i + 2, b">");
            let subset = rest.iter().take(close - i - 1).position(|&b| b == b'[');
            i = if subset.is_some() {
                find(i + 2, b"]>")
            } else {
                close
            };
        } else if rest.starts_with(b"/") {
            depth = depth.saturating_sub(1);
            i = find(i + 2, b">");
        } else {
            let mut quote = None;
            let mut j = i + 1;
            while j < bytes.len() {
                match (quote, bytes[j]) {
                    (None, b'"' | b'\'') => quote = Some(bytes[j]),
                    (Some(q), b) if b == q => quote = None,
                    (None, b'>') => break,
                    _ => {}
                }
                j += 1;
            }
            if j < bytes.len() && bytes[j - 1] != b'/' {
                depth += 1;
                if depth > limit {
                    return true;
                }
            }
            i = j + 1;
        }
    }
    false
}

/// Parse a document as XML. `Err` carries the parser's message.
pub(crate) fn parse_xml(text: &str) -> Result<Elem, String> {
    if xml_nests_deeper_than(text, MAX_DEPTH) {
        return Err(format!("elements nest more than {MAX_DEPTH} deep"));
    }
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..roxmltree::ParsingOptions::default()
    };
    let document = roxmltree::Document::parse_with_options(text, options)
        .map_err(|error| error.to_string())?;
    convert_xml(document.root_element(), 0)
}

fn convert_xml(node: roxmltree::Node<'_, '_>, depth: usize) -> Result<Elem, String> {
    if depth > MAX_DEPTH {
        return Err(format!("elements nest more than {MAX_DEPTH} deep"));
    }
    let attrs = node
        .attributes()
        .map(|attribute| {
            let name = match attribute.namespace() {
                Some(OPS_NS) => format!("epub:{}", attribute.name()),
                Some(XML_NS) => format!("xml:{}", attribute.name()),
                _ => attribute.name().to_string(),
            };
            (name, attribute.value().to_string())
        })
        .collect();
    let mut children = Vec::new();
    for child in node.children() {
        if child.is_element() {
            children.push(Node::Elem(convert_xml(child, depth + 1)?));
        } else if child.is_text() {
            if let Some(text) = child.text() {
                children.push(Node::Text(text.to_string()));
            }
        }
    }
    Ok(Elem {
        name: node.tag_name().name().to_ascii_lowercase(),
        attrs,
        children,
    })
}

/// An estimate of how deep an HTML text nests, made before the HTML5 parser sees it: that parser
/// does not recurse, but its scope checks walk the stack of open elements, so a file nesting tens
/// of thousands of elements costs it time quadratic in the depth. The estimate models what makes
/// HTML shallower than its tags (void elements, `/>`, the end tags HTML implies for `p`, `li`,
/// `td` and the like, the raw text of `script` and `style`), so a sloppy but ordinary file is not
/// refused on it; the exact limit is applied to the parsed tree.
pub(crate) fn html_nests_deeper_than(text: &str, limit: usize) -> bool {
    const VOID: &[&str] = &[
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    const SIBLING_CLOSED: &[&str] = &[
        "p", "li", "dt", "dd", "tr", "td", "th", "option", "rt", "rp",
    ];
    const CLOSES_P: &[&str] = &[
        "address",
        "article",
        "aside",
        "blockquote",
        "div",
        "dl",
        "fieldset",
        "figure",
        "footer",
        "form",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hr",
        "main",
        "nav",
        "ol",
        "p",
        "pre",
        "section",
        "table",
        "ul",
    ];
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut stack: Vec<&str> = Vec::new();
    let mut i = 0usize;
    while let Some(offset) = bytes[i..].iter().position(|&b| b == b'<') {
        let at = i + offset + 1;
        if lower[at..].starts_with("!--") {
            i = lower[at..]
                .find("-->")
                .map(|end| at + end + 3)
                .unwrap_or(bytes.len());
            continue;
        }
        let closing = bytes.get(at) == Some(&b'/');
        let name_start = at + usize::from(closing);
        let name_len = bytes[name_start..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'-' || **b == b':')
            .count();
        let end = bytes[name_start..]
            .iter()
            .position(|&b| b == b'>')
            .map(|p| name_start + p)
            .unwrap_or(bytes.len());
        i = (end + 1).min(bytes.len());
        if name_len == 0 {
            continue;
        }
        let name = &lower[name_start..name_start + name_len];
        if closing {
            if let Some(found) = stack.iter().rev().take(64).position(|open| *open == name) {
                stack.truncate(stack.len() - 1 - found);
            }
            continue;
        }
        if matches!(name, "script" | "style") {
            let close = format!("</{name}");
            i = lower[i..]
                .find(&close)
                .map(|p| i + p)
                .unwrap_or(bytes.len());
            continue;
        }
        if VOID.contains(&name) || (end > 0 && bytes.get(end - 1) == Some(&b'/')) {
            continue;
        }
        if SIBLING_CLOSED.contains(&name) && stack.last() == Some(&name) {
            stack.pop();
        }
        if CLOSES_P.contains(&name) && stack.last() == Some(&"p") {
            stack.pop();
        }
        stack.push(name);
        if stack.len() > limit {
            return true;
        }
    }
    false
}

/// Parse a document with the HTML5 algorithm (malformed markup is repaired the way browsers
/// repair it). Returns the `html` element.
pub(crate) fn parse_html(text: &str) -> Result<Elem, String> {
    if html_nests_deeper_than(text, MAX_DEPTH * 4) {
        return Err(format!("elements nest more than {MAX_DEPTH} deep"));
    }
    let html = scraper::Html::parse_document(text);
    convert_html(html.root_element(), 0)
}

fn convert_html(element: scraper::ElementRef<'_>, depth: usize) -> Result<Elem, String> {
    if depth > MAX_DEPTH {
        return Err(format!("elements nest more than {MAX_DEPTH} deep"));
    }
    let value = element.value();
    let attrs = value
        .attrs()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
        .collect();
    let mut children = Vec::new();
    for child in element.children() {
        match child.value() {
            scraper::Node::Element(_) => {
                if let Some(child) = scraper::ElementRef::wrap(child) {
                    children.push(Node::Elem(convert_html(child, depth + 1)?));
                }
            }
            scraper::Node::Text(text) => children.push(Node::Text(text.to_string())),
            _ => {}
        }
    }
    Ok(Elem {
        name: value.name().to_ascii_lowercase(),
        attrs,
        children,
    })
}

/// Parse markup: as XML first when `prefer_xml` (XHTML), with the HTML5 parser as the fallback
/// for files that are not well-formed. Returns the root element and whether XML parsing held.
pub(crate) fn parse_markup(text: &str, prefer_xml: bool) -> Result<(Elem, bool), TextError> {
    // Too deep for the XML parser goes to the HTML5 parser, which does not recurse and whose
    // tree is refused below past the same depth.
    if prefer_xml {
        if let Ok(root) = parse_xml(text) {
            return Ok((root, true));
        }
    }
    parse_html(text)
        .map(|root| (root, false))
        .map_err(TextError::Malformed)
}

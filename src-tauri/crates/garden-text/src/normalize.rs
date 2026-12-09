//! Building a block's text: HTML whitespace collapsing, marks with offsets in Unicode scalar
//! values, and NFC at the end with the offsets carried through it.

use crate::{MarkKind, RawMark};
use icu_normalizer::ComposingNormalizerBorrowed;

/// HTML's ASCII whitespace (space, tab, LF, FF, CR). U+00A0 and other spaces are text.
pub(crate) fn is_html_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{0C}' | '\r')
}

/// Collapse every run of HTML whitespace to one space and trim the ends.
pub(crate) fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = true;
    for c in text.chars() {
        if is_html_space(c) {
            if !space {
                out.push(' ');
                space = true;
            }
        } else {
            out.push(c);
            space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// The text of one block as it is built.
#[derive(Debug, Default)]
pub(crate) struct TextBuf {
    text: String,
    chars: usize,
    /// The last character pushed was collapsible space (or nothing has been pushed).
    after_space: bool,
    /// Inside `pre`: whitespace is kept.
    pub pre: u32,
    pub marks: Vec<RawMark>,
}

impl TextBuf {
    pub fn new() -> Self {
        TextBuf {
            after_space: true,
            ..TextBuf::default()
        }
    }

    pub fn is_blank(&self) -> bool {
        self.text.chars().all(|c| c.is_whitespace())
    }

    fn push_char(&mut self, c: char) {
        self.text.push(c);
        self.chars += 1;
    }

    /// Text from the file, collapsed as HTML renders it (kept as is inside `pre`).
    pub fn push_text(&mut self, text: &str) {
        if self.pre > 0 {
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\r' {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    self.push_char('\n');
                } else {
                    self.push_char(c);
                }
            }
            self.after_space = self.text.ends_with(char::is_whitespace);
            return;
        }
        for c in text.chars() {
            if is_html_space(c) {
                if !self.after_space {
                    self.push_char(' ');
                    self.after_space = true;
                }
            } else {
                self.push_char(c);
                self.after_space = false;
            }
        }
    }

    /// Text that is not collapsed (markdown, where the source already decided).
    pub fn push_verbatim(&mut self, text: &str) {
        for c in text.chars() {
            self.push_char(c);
        }
        self.after_space = self.text.ends_with(char::is_whitespace);
    }

    /// Remove one trailing space, shifting any mark that reached past it.
    fn pop_trailing_space(&mut self) -> bool {
        if self.pre > 0 || !self.text.ends_with(' ') {
            return false;
        }
        self.text.pop();
        self.chars -= 1;
        let at = self.chars;
        for mark in &mut self.marks {
            if mark.start > at {
                mark.start -= 1;
            }
            if mark.end > at {
                mark.end -= 1;
            }
        }
        true
    }

    /// A line break the file asked for (`<br/>`, a hard break).
    pub fn push_newline(&mut self) {
        if self.chars == 0 {
            return;
        }
        while self.pop_trailing_space() {}
        self.push_char('\n');
        self.after_space = true;
    }

    /// The boundary between two blocks flattened into one (the paragraphs of a note, the rows
    /// of a table): one newline, never two in a row.
    pub fn push_boundary(&mut self) {
        if self.chars == 0 || self.text.ends_with('\n') {
            return;
        }
        self.push_newline();
    }

    /// The boundary between two table cells.
    pub fn push_cell(&mut self) {
        if self.chars == 0 || self.text.ends_with('\n') {
            return;
        }
        while self.pop_trailing_space() {}
        self.push_char('\t');
        self.after_space = true;
    }

    pub fn open(&self) -> usize {
        self.chars
    }

    pub fn close(
        &mut self,
        kind: MarkKind,
        start: usize,
        href: Option<String>,
        label: Option<String>,
    ) {
        let end = self.chars;
        if end > start || kind == MarkKind::Noteref {
            self.marks.push(RawMark {
                kind,
                start,
                end,
                href,
                label,
            });
        }
    }

    /// The finished text: trailing whitespace trimmed, marks clamped, then NFC.
    pub fn finish(mut self) -> (String, Vec<RawMark>) {
        let keep = self.pre > 0;
        while !keep
            && self
                .text
                .ends_with(|c: char| c == ' ' || c == '\n' || c == '\t')
        {
            self.text.pop();
            self.chars -= 1;
        }
        if keep {
            // A `pre` block keeps inner whitespace but not trailing newlines.
            while self.text.ends_with('\n') {
                self.text.pop();
                self.chars -= 1;
            }
        }
        let len = self.chars;
        let mut marks: Vec<RawMark> = self
            .marks
            .into_iter()
            .map(|mut mark| {
                mark.start = mark.start.min(len);
                mark.end = mark.end.min(len);
                mark
            })
            .filter(|mark| mark.end > mark.start || mark.kind == MarkKind::Noteref)
            .collect();
        let text = nfc(self.text, &mut marks);
        marks.sort_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
        (text, marks)
    }
}

/// NFC of `text`, with every mark offset (in scalar values) moved to where it lands in the
/// normalized text. Text that is already NFC (nearly all of it) is returned unchanged.
pub(crate) fn nfc(text: String, marks: &mut [RawMark]) -> String {
    let normalizer = ComposingNormalizerBorrowed::new_nfc();
    if normalizer.is_normalized(&text) {
        return text;
    }
    let normalized = normalizer.normalize(&text).into_owned();
    let total = normalized.chars().count();
    let byte_offsets: Vec<usize> = text
        .char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(text.len()))
        .collect();
    let mut cache = std::collections::HashMap::new();
    let mut map = |position: usize| -> usize {
        *cache.entry(position).or_insert_with(|| {
            let byte = byte_offsets[position.min(byte_offsets.len() - 1)];
            normalizer
                .normalize(&text[..byte])
                .chars()
                .count()
                .min(total)
        })
    };
    for mark in marks.iter_mut() {
        mark.start = map(mark.start);
        mark.end = map(mark.end).max(mark.start);
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_collapses_and_trims_like_html() {
        let mut buf = TextBuf::new();
        buf.push_text("  Hello\n\t world ");
        let start = buf.open();
        buf.push_text(" again  ");
        buf.close(MarkKind::Emphasis, start, None, None);
        let (text, marks) = buf.finish();
        assert_eq!(text, "Hello world again");
        assert_eq!((marks[0].start, marks[0].end), (12, 17));
    }

    #[test]
    fn a_line_break_drops_the_space_before_it_and_shifts_marks() {
        let mut buf = TextBuf::new();
        let start = buf.open();
        buf.push_text("word ");
        buf.close(MarkKind::Strong, start, None, None);
        buf.push_newline();
        buf.push_text(" next");
        let (text, marks) = buf.finish();
        assert_eq!(text, "word\nnext");
        assert_eq!((marks[0].start, marks[0].end), (0, 4));
    }

    #[test]
    fn nfc_composes_and_moves_offsets() {
        // "e" + COMBINING ACUTE ACCENT, then a marked word.
        let mut buf = TextBuf::new();
        buf.push_text("Caf\u{65}\u{301} ");
        let start = buf.open();
        buf.push_text("noir");
        buf.close(MarkKind::Emphasis, start, None, None);
        let (text, marks) = buf.finish();
        assert_eq!(text, "Caf\u{e9} noir");
        assert_eq!((marks[0].start, marks[0].end), (5, 9));
    }
}

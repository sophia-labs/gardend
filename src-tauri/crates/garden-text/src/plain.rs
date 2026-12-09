//! Plain text: a block is a run of lines between blank lines. Line breaks inside a block are kept
//! as `\n` (the file does not say whether they are the author's or the typesetter's); trailing
//! spaces are dropped and `\r\n` read as `\n`. Every address is minted (`text~n`); there are no
//! divisions.

use crate::normalize::nfc;
use crate::single::{assemble, finish};
use crate::{decode_text, BlockKind, Format, Metadata, RawBlock, TextError, TextLayer};

pub(crate) fn parse(bytes: &[u8]) -> Result<TextLayer, TextError> {
    let text = decode_text(bytes)?;
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut raw = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    let mut first_line = 0u32;
    let mut flush = |lines: &mut Vec<&str>, first_line: u32| {
        if lines.is_empty() {
            return;
        }
        let joined = lines.join("\n");
        lines.clear();
        raw.push(RawBlock {
            element_id: None,
            kind: BlockKind::Paragraph,
            level: None,
            text: nfc(joined, &mut []),
            marks: Vec::new(),
            path: Vec::new(),
            line: Some(first_line),
            sections: Vec::new(),
        });
    };
    for (number, line) in text.split('\n').enumerate() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            flush(&mut lines, first_line);
            continue;
        }
        if lines.is_empty() {
            first_line = number as u32 + 1;
        }
        lines.push(line);
    }
    flush(&mut lines, first_line);
    let mut warnings = Vec::new();
    let (blocks, _) = assemble(raw, &mut warnings);
    Ok(finish(
        Format::Text,
        Metadata::default(),
        Vec::new(),
        blocks,
        warnings,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_lines_separate_blocks() {
        let layer = parse(b"First line\r\nsecond line  \r\n\r\n\r\nNext block\n").unwrap();
        assert_eq!(layer.blocks.len(), 2);
        assert_eq!(layer.blocks[0].text, "First line\nsecond line");
        assert_eq!(layer.blocks[1].address, "text~2");
        assert_eq!(layer.blocks[1].source.line, Some(5));
        assert_eq!(layer.address_source, crate::AddressSource::Minted);
    }
}

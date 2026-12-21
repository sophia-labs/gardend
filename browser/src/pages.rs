//! One immutable answer. Read the serializer's output at whole solution
//! boundaries, keeping its header only once. Returning to an earlier page
//! never repeats the query, even for UUID(), blank nodes or ORDER BY RAND().
//! Only a requested block crosses into JS. No second JSON tree is built.

use super::*;
use miniz_oxide::{deflate::compress_to_vec, inflate::decompress_to_vec_with_limit};
use std::cell::{Cell, RefCell};

const PAGE: u32 = 100;
const END: &str = "]}}";
const FORMAT: &str = "Unexpected SPARQL results serializer output.";
const FIRST: &str = "The first page exceeds the browser limit. Narrow the query.";
const PACK_AFTER: usize = 4 << 20;
const EXPANDED: usize = 64 << 20;
const BLOCKS: usize = 16_384;

enum Block {
    Plain(Box<str>),
    Deflated(Box<[u8]>, usize),
}

impl Block {
    fn pack(data: &str, compress: bool) -> Self {
        if compress {
            let deflated = compress_to_vec(data.as_bytes(), 1);
            if deflated.len() < data.len() {
                return Self::Deflated(deflated.into(), data.len());
            }
        }
        Self::Plain(data.into())
    }

    fn size(&self) -> usize {
        match self {
            Self::Plain(s) => s.len(),
            Self::Deflated(b, _) => b.len(),
        }
    }

    fn append_to(&self, result: &mut String) -> Result<(), String> {
        match self {
            Self::Plain(s) => result.push_str(s),
            Self::Deflated(compressed, size) => {
                // The only producer is pack above. The caller cannot pass
                // compressed bytes, offsets or expansion limits.
                let data = decompress_to_vec_with_limit(compressed, *size)
                    .map_err(|_| "Could not read the saved page.")?;
                if data.len() != *size {
                    return Err("Incomplete saved page.".into());
                }
                result.push_str(std::str::from_utf8(&data).map_err(message)?);
            }
        }
        Ok(())
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct Pages {
    head: String,
    blocks: Vec<Block>,
    total: Option<u32>,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl Pages {
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(getter))]
    pub fn total(&self) -> Option<u32> {
        self.total
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(getter))]
    pub fn length(&self) -> usize {
        self.blocks.len().max(1)
    }

    /// Zero-based page number. An ASK or an empty SELECT has one page.
    pub fn page(&self, n: usize) -> Result<String, String> {
        if n >= self.length() {
            return Err("No such page in this answer.".into());
        }
        let mut json = self.head.clone();
        if self.total.is_some() {
            self.blocks[n].append_to(&mut json)?;
            json.push_str(END);
        }
        Ok(json)
    }
}

// The serializer holds its writer until the end. Between calls we can
// drain a completed block and reuse the same scratch allocation.
struct Buffer {
    output: RefCell<Bounded>,
    full: Cell<bool>,
}

impl Write for &Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut out = self.output.borrow_mut();
        if bytes.len() > out.limit - out.bytes.len() {
            self.full.set(true);
        }
        out.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Budget {
    stored: usize,
    expanded: usize,
    limit: usize,
}

impl Budget {
    fn keep(
        &mut self,
        buffer: &Buffer,
        blocks: &mut Vec<Block>,
        count: u32,
    ) -> Result<bool, String> {
        let mut out = buffer.output.borrow_mut();
        let raw = std::str::from_utf8(&out.bytes).map_err(message)?;
        // Check the pinned streaming serializer's delimiters at its own
        // boundaries. Never find separators by scanning inside literals.
        let data = if blocks.is_empty() {
            raw
        } else {
            raw.strip_prefix(',').ok_or(FORMAT)?
        };
        if count == 0 && !data.is_empty()
            || count != 0 && !(data.starts_with('{') && data.ends_with('}'))
        {
            return Err(FORMAT.into());
        }
        if blocks.len() >= BLOCKS || self.expanded + raw.len() > EXPANDED {
            return Ok(false);
        }
        // Leave small answers and the first page uncompressed. For larger
        // answers keep the shorter encoding, with an independent size cap.
        let block = Block::pack(
            data,
            !blocks.is_empty() && self.expanded + raw.len() > PACK_AFTER,
        );
        let size = self.stored + block.size() + usize::from(!blocks.is_empty());
        if size > self.limit {
            return Ok(false);
        }
        self.stored = size;
        self.expanded += raw.len();
        blocks.push(block);
        out.bytes.clear();
        Ok(true)
    }
}

impl Pages {
    pub(super) fn from_result(result: QueryResults<'_>, limit: usize) -> Result<Self, String> {
        let format = QueryResultsSerializer::from_format(QueryResultsFormat::Json);
        let mut rows = match result {
            QueryResults::Boolean(value) => {
                let mut out = bounded(limit);
                format
                    .serialize_boolean_to_writer(&mut out, value)
                    .map_err(message)?;
                return Ok(Self {
                    head: out.finish()?,
                    total: None,
                    blocks: Vec::new(),
                });
            }
            QueryResults::Solutions(rows) => rows,
            QueryResults::Graph(_) => return Err("Use SELECT or ASK.".into()),
        };
        let buffer = Buffer {
            output: RefCell::new(bounded(limit)),
            full: Cell::new(false),
        };
        let mut writer = format
            .serialize_solutions_to_writer(&buffer, rows.variables().to_vec())
            .map_err(message)?;
        let head = String::from_utf8(std::mem::take(&mut buffer.output.borrow_mut().bytes))
            .map_err(message)?;
        if !head.ends_with("\"bindings\":[") {
            return Err(FORMAT.into());
        }
        let base = head.len() + END.len();
        let mut budget = Budget {
            stored: base,
            expanded: base,
            limit,
        };
        let mut blocks = Vec::new();
        let mut count = 0_u32;
        let increment = |n: u32| n.checked_add(1).ok_or("Too many solutions to count.");
        let mut keep = true;
        for row in rows.by_ref() {
            count = increment(count)?;
            if let Err(e) = writer.serialize(&row.map_err(message)?) {
                if !buffer.full.get() {
                    return Err(message(e));
                }
                keep = false;
                break;
            }
            if count % PAGE == 0 && !budget.keep(&buffer, &mut blocks, count)? {
                keep = false;
                break;
            }
        }
        if keep && (count == 0 || count % PAGE != 0) {
            keep = budget.keep(&buffer, &mut blocks, count)?;
        }
        if keep {
            writer.finish().map_err(message)?;
            if buffer.output.borrow().bytes.as_slice() != END.as_bytes() {
                return Err(FORMAT.into());
            }
        } else {
            if blocks.is_empty() {
                return Err(FIRST.into());
            }
            // Keep only the first complete page. Count remaining solutions
            // even after a size limit. A late error invalidates the answer.
            drop(writer);
            drop(buffer);
            blocks.truncate(1);
            blocks.shrink_to_fit();
            for row in rows {
                row.map_err(message)?;
                count = increment(count)?;
            }
        }
        Ok(Self {
            head,
            blocks,
            total: Some(count),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_pages_have_bounded_expansion_and_short_rows_stay_plain() {
        let body = r#"{"v":{"type":"literal","value":"楔,]}}🙂"}}"#.repeat(1000);
        let block = Block::pack(&body, true);
        assert!(block.size() < body.len());
        let mut result = String::new();
        block.append_to(&mut result).unwrap();
        assert_eq!(result, body);
        let Block::Deflated(data, size) = block else {
            panic!("expected deflate")
        };
        assert!(Block::Deflated(data, size - 1)
            .append_to(&mut String::new())
            .is_err());
        assert!(matches!(Block::pack("{}", true), Block::Plain(_)));
    }
}

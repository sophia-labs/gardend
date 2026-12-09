//! Chunks: how a large file's bytes become objects, and how any object's
//! bytes are encoded (cloud-4 `design/storage.md` section 2.3).
//!
//! * Immutable files are cut at fixed [`Layout::fixed_chunk`] boundaries.
//! * Large mutable files are cut where the content says (a gear-hash
//!   content-defined chunker in the FastCDC style: at least [`CDC_MIN`], on
//!   average about [`CDC_AVG`], at most [`CDC_MAX`]), so an append or a local
//!   edit changes one or two chunks and the rest are found by hash.
//!
//! Boundaries only decide how much is deduplicated, never what is stored: the
//! manifest lists every chunk of every file, so a change to this algorithm is
//! not a format change.
//!
//! [`Layout::fixed_chunk`]: super::layout::Layout::fixed_chunk

use std::borrow::Cow;
use std::io::{self, Read};

use super::manifest::Encoding;

pub(crate) const CDC_MIN: usize = 256 * 1024;
pub(crate) const CDC_AVG: usize = 1024 * 1024;
pub(crate) const CDC_MAX: usize = 4 * 1024 * 1024;

/// Normalized chunking (FastCDC level 2): a harder mask before the average
/// size, an easier one after it. The masks take the hash's top bits, which
/// depend on the last 64 bytes read.
const MASK_HARD: u64 = !0u64 << (64 - 22);
const MASK_EASY: u64 = !0u64 << (64 - 18);

/// zstd level for objects: fast to compress, as fast as any level to read.
const ZSTD_LEVEL: i32 = 3;
/// Below this an object is stored as it is: compression cannot pay for the
/// frame.
const COMPRESS_MIN: usize = 128;

static GEAR: [u64; 256] = gear_table();

/// 256 fixed pseudo-random words (splitmix64 from a fixed seed). Fixed
/// forever so the same bytes always cut in the same places.
const fn gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut state: u64 = 0x5350_4f42_4a43_4443;
    let mut index = 0;
    while index < 256 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        table[index] = z ^ (z >> 31);
        index += 1;
    }
    table
}

/// The length of the first content-defined chunk of `data`. The caller passes
/// at least [`CDC_MAX`] bytes unless `data` is the end of the file.
pub(crate) fn content_defined_cut(data: &[u8]) -> usize {
    let len = data.len();
    if len <= CDC_MIN {
        return len;
    }
    let max = len.min(CDC_MAX);
    let normal = len.min(CDC_AVG);
    let mut hash: u64 = 0;
    let mut index = CDC_MIN;
    while index < normal {
        hash = (hash << 1).wrapping_add(GEAR[data[index] as usize]);
        if hash & MASK_HARD == 0 {
            return index + 1;
        }
        index += 1;
    }
    while index < max {
        hash = (hash << 1).wrapping_add(GEAR[data[index] as usize]);
        if hash & MASK_EASY == 0 {
            return index + 1;
        }
        index += 1;
    }
    max
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkMode {
    /// Chunks of exactly this many bytes, the last one shorter.
    Fixed(usize),
    ContentDefined,
}

/// Reads a file as a sequence of chunks, holding at most one chunk (fixed) or
/// [`CDC_MAX`] bytes plus one chunk (content-defined) in memory.
pub(crate) struct Chunker<R> {
    reader: R,
    mode: ChunkMode,
    buffer: Vec<u8>,
    eof: bool,
}

impl<R: Read> Chunker<R> {
    pub(crate) fn new(reader: R, mode: ChunkMode) -> Self {
        Self {
            reader,
            mode,
            buffer: Vec::new(),
            eof: false,
        }
    }

    /// The next chunk, or `None` at the end of the input.
    pub(crate) fn next_chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        match self.mode {
            ChunkMode::Fixed(size) => {
                let size = size.max(1);
                let mut chunk = Vec::new();
                if !self.eof {
                    let read = (&mut self.reader)
                        .take(size as u64)
                        .read_to_end(&mut chunk)?;
                    if read < size {
                        self.eof = true;
                    }
                }
                Ok((!chunk.is_empty()).then_some(chunk))
            }
            ChunkMode::ContentDefined => {
                if !self.eof && self.buffer.len() < CDC_MAX {
                    let want = CDC_MAX - self.buffer.len();
                    let read = (&mut self.reader)
                        .take(want as u64)
                        .read_to_end(&mut self.buffer)?;
                    if read < want {
                        self.eof = true;
                    }
                }
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let cut = content_defined_cut(&self.buffer);
                let rest = self.buffer.split_off(cut);
                Ok(Some(std::mem::replace(&mut self.buffer, rest)))
            }
        }
    }
}

/// Encode an object's bytes: zstd when `compress` and it saves at least a
/// sixteenth, otherwise the bytes as they are.
pub(crate) fn encode_object(
    raw: &[u8],
    compress: bool,
) -> Result<(Cow<'_, [u8]>, Encoding), String> {
    if compress && raw.len() >= COMPRESS_MIN {
        let packed = zstd::stream::encode_all(raw, ZSTD_LEVEL)
            .map_err(|error| format!("zstd compress {} bytes: {error}", raw.len()))?;
        if packed.len() <= raw.len() - raw.len() / 16 {
            return Ok((Cow::Owned(packed), Encoding::Zstd));
        }
    }
    Ok((Cow::Borrowed(raw), Encoding::Raw))
}

/// Decode an object's bytes, refusing more than `raw_size` bytes of output
/// (a corrupt or hostile frame cannot exhaust memory).
pub(crate) fn decode_object(
    stored: &[u8],
    encoding: Encoding,
    raw_size: u64,
) -> Result<Cow<'_, [u8]>, String> {
    match encoding {
        Encoding::Raw => Ok(Cow::Borrowed(stored)),
        Encoding::Zstd => zstd_decode_bounded(stored, raw_size).map(Cow::Owned),
    }
}

/// zstd-decode `stored`, failing if the output passes `limit` bytes.
pub(crate) fn zstd_decode_bounded(stored: &[u8], limit: u64) -> Result<Vec<u8>, String> {
    let decoder =
        zstd::stream::read::Decoder::new(stored).map_err(|error| format!("zstd frame: {error}"))?;
    let mut out = Vec::new();
    decoder
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|error| format!("zstd decode: {error}"))?;
    if out.len() as u64 > limit {
        return Err(format!(
            "zstd frame decodes to more than the {limit} bytes it is declared to hold"
        ));
    }
    Ok(out)
}

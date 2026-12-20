//! Optional local materializations. Every file is anonymous, outside the
//! store, and disposable. In particular, no durable write is made on a read.
//! A bad read, a full disk or contention for the file budget is a miss.

use super::{Bookmark, Key};
use crate::rdf_query_service::SparqlQueryResult;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

const MAX_MARKS: usize = 128;
const MAX_FILES: usize = 16;
const MAX_PAGES: usize = 8;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_RAW: usize = 8 * MAX_BYTES;
const MIN_ROWS: usize = 128;

static OPEN: AtomicUsize = AtomicUsize::new(0);

/// Includes readers still holding an evicted file and concurrent writers.
struct Permit;

impl Permit {
    fn get() -> Option<Self> {
        OPEN.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < MAX_FILES).then_some(n + 1)
        })
        .ok()?;
        Some(Self)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Scan,
    Join,
    Counts,
}

/// A descriptor outlives its slot while an earlier reader finishes.
/// Only the writer that removed the slot can append. The bytes below
/// 'used' never change, even for readers overtaken by that append.
struct Handle {
    file: Mutex<File>,
    _permit: Permit,
}

struct PageFile {
    class: Class,
    handle: Arc<Handle>,
    used: usize,
    pages: Vec<(usize, Span)>,
}

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    len: usize,
    raw_len: usize,
    checksum: blake3::Hash,
}

struct Reader(Arc<Handle>, Span);

struct Bounded(Vec<u8>);

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.len() + bytes.len() > MAX_RAW {
            return Err(io::Error::other("page exceeds local cache budget"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Deserialize)]
pub(super) struct Page {
    pub variables: Vec<String>,
    pub rows: Vec<BTreeMap<String, String>>,
    pub truncated: bool,
}

#[derive(Serialize)]
struct BorrowedPage<'a> {
    variables: &'a [String],
    rows: &'a [BTreeMap<String, String>],
    truncated: bool,
}

impl PageFile {
    fn pack(result: &SparqlQueryResult, class: Class) -> Option<(Vec<u8>, usize)> {
        if class != Class::Counts && result.rows.len() < MIN_ROWS {
            return None;
        }
        let mut raw = Bounded(Vec::new());
        serde_json::to_writer(
            &mut raw,
            &BorrowedPage {
                variables: &result.variables,
                rows: &result.rows,
                truncated: result.truncated,
            },
        )
        .ok()?;
        Self::compress(&raw.0)
    }

    fn compress(raw: &[u8]) -> Option<(Vec<u8>, usize)> {
        if raw.len() > MAX_RAW {
            return None;
        }
        let compressed = zstd::bulk::compress(raw, 1).ok()?;
        (compressed.len() <= MAX_BYTES).then_some((compressed, raw.len()))
    }

    fn empty(class: Class) -> Option<Self> {
        let permit = Permit::get()?;
        let file = tempfile::tempfile().ok()?;
        Some(Self {
            class,
            handle: Arc::new(Handle {
                file: Mutex::new(file),
                _permit: permit,
            }),
            used: 0,
            pages: Vec::new(),
        })
    }

    fn fits(&self, size: usize) -> bool {
        self.pages.len() < MAX_PAGES && size <= MAX_BYTES - self.used
    }

    fn append(&mut self, offset: usize, bytes: &[u8], raw_len: usize) -> Option<()> {
        if !self.fits(bytes.len()) {
            return None;
        }
        let span = Span {
            start: self.used,
            len: bytes.len(),
            raw_len,
            checksum: blake3::hash(bytes),
        };
        {
            let mut file = self.handle.file.lock().ok()?;
            file.seek(SeekFrom::Start(self.used as u64)).ok()?;
            file.write_all(bytes).ok()?;
        }
        self.used += bytes.len();
        self.pages.push((offset, span));
        Some(())
    }

    fn span(&self, offset: usize) -> Option<Span> {
        self.pages
            .iter()
            .find(|(k, _)| *k == offset)
            .map(|(_, span)| *span)
    }
}

impl Reader {
    fn read(&self) -> Option<Page> {
        serde_json::from_slice(&self.bytes()?).ok()
    }

    fn bytes(&self) -> Option<Vec<u8>> {
        let Self(handle, span) = self;
        let mut bytes = vec![0; span.len];
        {
            let mut file = handle.file.lock().ok()?;
            file.seek(SeekFrom::Start(span.start as u64)).ok()?;
            file.read_exact(&mut bytes).ok()?;
        }
        if span.checksum != blake3::hash(&bytes) {
            return None;
        }
        let raw = zstd::bulk::decompress(&bytes, span.raw_len).ok()?;
        if raw.len() != span.raw_len {
            return None;
        }
        Some(raw)
    }
}

type Entries<T> = Mutex<VecDeque<(Key, T)>>;

fn get<T: Clone>(entries: &Entries<T>, key: &Key) -> Option<T> {
    let mut entries = entries.lock().ok()?;
    let i = entries.iter().position(|(candidate, _)| candidate == key)?;
    let entry = entries.remove(i)?;
    let value = entry.1.clone();
    entries.push_back(entry);
    Some(value)
}

/// Lend a file to one writer. Files never mix graph, query, revision
/// or row ceiling. A logical offset addresses one independently verified
/// frame. A simultaneous lookup may miss and evaluate the query itself.
fn take_writer(
    entries: &Entries<PageFile>,
    key: &Key,
    offset: usize,
    size: usize,
    class: Class,
) -> Option<PageFile> {
    let mut entries = entries.lock().ok()?;
    // A miss on an existing frame may mean it failed verification.
    let retired = if let Some(i) = entries
        .iter()
        .position(|(k, f)| k == key && f.span(offset).is_some())
    {
        entries.remove(i)
    } else if let Some(i) = entries.iter().rposition(|(k, f)| k == key && f.fits(size)) {
        return entries.remove(i).map(|(_, value)| value);
    } else if entries.len() < MAX_FILES {
        None
    } else {
        let i = entries
            .iter()
            .position(|(candidate, _)| {
                candidate.graph_id == key.graph_id && candidate.revision != key.revision
            })
            .unwrap_or_else(|| victim(entries.iter().map(|(_, f)| f.class), MAX_FILES));
        entries.remove(i)
    };
    // No file operation (even close) under the shared index lock.
    drop(entries);
    drop(retired);
    PageFile::empty(class)
}

/// A single forward scan used to evict every answer on the homepage.
/// Protect at most half of the slots for recent joins and inventories.
/// With one kind of request the policy reduces to LRU.
fn victim(classes: impl DoubleEndedIterator<Item = Class>, size: usize) -> usize {
    let mut kept = 0;
    let mut oldest = 0;
    for (age, class) in classes.rev().enumerate() {
        if kept < size / 2 && class != Class::Scan {
            kept += 1;
        } else {
            oldest = size - 1 - age;
        }
    }
    oldest
}

#[test]
fn inventory_and_join_pages_survive_a_long_scan_with_bounded_protection() {
    use Class::*;
    for (slots, expected) in [
        ([Counts, Join, Scan, Scan], 2),
        ([Counts, Join, Scan, Join], 0),
        ([Scan, Counts, Join, Scan], 0),
        ([Counts, Scan, Scan, Join], 1),
        ([Join; 4], 0),
        ([Scan; 4], 0),
    ] {
        assert_eq!(victim(slots.into_iter(), slots.len()), expected);
    }
}

#[derive(Default)]
pub(super) struct Cache {
    marks: Entries<Bookmark>,
    files: Entries<PageFile>,
}

pub(super) static LOCAL: LazyLock<Cache> = LazyLock::new(Cache::default);

impl Cache {
    pub fn resume(&self, key: &Key) -> Option<Bookmark> {
        get(&self.marks, key)
    }

    pub fn remember(&self, key: Key, mark: Bookmark) {
        if let Ok(mut marks) = self.marks.lock() {
            if !marks.iter().any(|(k, _)| k == &key) {
                if marks.len() >= MAX_MARKS {
                    marks.pop_front();
                }
                marks.push_back((key, mark));
            }
        }
    }

    fn reader(&self, key: &Key) -> Option<Reader> {
        let mut series = key.clone();
        let offset = std::mem::take(&mut series.offset);
        let mut files = self.files.lock().ok()?;
        let (i, span) = files.iter().enumerate().find_map(|(i, (k, file))| {
            if k != &series {
                return None;
            }
            file.span(offset).map(|span| (i, span))
        })?;
        let entry = files.remove(i)?;
        let reader = Reader(entry.1.handle.clone(), span);
        files.push_back(entry);
        Some(reader)
    }

    pub fn read(&self, key: &Key) -> Option<Page> {
        self.reader(key)?.read()
    }

    pub fn read_response(&self, key: &Key) -> Option<Vec<u8>> {
        key.media?;
        self.reader(key)?.bytes()
    }

    pub fn save_response(&self, key: Key, body: &[u8], class: Class) {
        if key.media.is_none() || (body.len() < 8192 && class != Class::Counts) {
            return;
        }
        if let Some((frame, len)) = PageFile::compress(body) {
            self.save_frame(key, &frame, len, class);
        }
    }

    pub fn save(&self, key: Key, result: &SparqlQueryResult, class: Class) {
        let Some((bytes, raw_len)) = PageFile::pack(result, class) else {
            return;
        };
        self.save_frame(key, &bytes, raw_len, class);
    }

    fn save_frame(&self, mut key: Key, bytes: &[u8], raw_len: usize, class: Class) {
        let offset = std::mem::take(&mut key.offset);
        let Some(mut file) = take_writer(&self.files, &key, offset, bytes.len(), class) else {
            return;
        };
        if file.append(offset, bytes, raw_len).is_none() {
            return;
        }
        if let Ok(mut files) = self.files.lock() {
            files.push_back((key, file));
        }
    }

    #[cfg(test)]
    pub fn descriptors(&self) -> usize {
        self.files.lock().unwrap().len()
    }

    #[cfg(test)]
    pub fn damage(&self, key: &Key) {
        let Reader(handle, span) = self.reader(key).expect("disk page");
        let mut file = handle.file.lock().unwrap();
        file.seek(SeekFrom::Start(span.start as u64)).unwrap();
        file.write_all(b"invalid!").unwrap();
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;

    #[test]
    fn every_full_priority_pattern_matches_the_oldest_eligible_slot() {
        // Bit zero names the oldest slot, a set bit is a join or count.
        for mask in 0..(1u32 << MAX_FILES) {
            let high = |i: usize| mask & (1 << i) != 0;
            let classes = (0..MAX_FILES).map(|i| if high(i) { Class::Join } else { Class::Scan });
            let expected = (0..MAX_FILES)
                .find(|&i| !high(i) || (mask >> (i + 1)).count_ones() as usize >= MAX_FILES / 2)
                .unwrap();
            assert_eq!(victim(classes, MAX_FILES), expected, "{mask}");
        }
    }

    #[test]
    fn a_borrowed_frame_survives_the_last_byte_append_and_retirement() {
        let mut f = PageFile::empty(Class::Join).unwrap();
        let raw = br#"{"variables":["s"],"rows":[{"s":"<urn:first>"}],"truncated":false}"#;
        let compressed = zstd::bulk::compress(raw, 1).unwrap();
        f.append(100, &compressed, raw.len()).unwrap();
        let reader = Reader(f.handle.clone(), f.span(100).unwrap());
        f.append(0, &vec![0x77; MAX_BYTES - compressed.len() - 1], 1)
            .unwrap();
        f.append(1, &[0x7F], 1).unwrap();
        assert!(f.append(2, &[0x33], 1).is_none());
        assert_eq!(
            f.handle.file.lock().unwrap().metadata().unwrap().len(),
            MAX_BYTES as u64
        );
        drop(f);
        assert_eq!(reader.read().unwrap().rows[0]["s"], "<urn:first>");
    }
}

//! The object plane's tests. Real directories, real object files, a real
//! pointer file, real RocksDB stores, and (for the HTTP protocol) a real
//! loopback route that serves the documented protocol over a real directory
//! store; nothing is mocked. A "kill" is the checkpoint stopping at a named
//! step exactly as a killed process would, after which a fresh plane (a new
//! process: no memory of the old one) wakes on a fresh disk.
//!
//! Groups, for the validator (`cargo test --lib durable_plane::object::`):
//! `transport_*`, `manifest_*`, `chunking_*`, `capture_*`, `kill_*`,
//! `verify_*`, `gc_*`, `cold_*`, `trait_*`, `config_*`. `cold_measure_*` is
//! `#[ignore]`d: the cold tier's size measurement, run on purpose.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::time::Duration;

use super::chunk::{ChunkMode, Chunker, CDC_MAX, CDC_MIN};
use super::manifest::{
    blob_key, empty_hash, hash_hex, pack_key, ChunkRef, Encoding, FileClass, Location, PackRecord,
    PackSlice,
};
use super::pack::{plan_repack, RepackPolicy};
use super::store::{ByteRange, PutOutcome};
use super::*;
use crate::cell_durability::FlushAttemptOutcome;
use crate::cell_durability_trace::FlushTrigger;
use crate::durable_plane::PlaneSelection;

// ------------------------------------------------------------------ helpers

struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Self {
        Self(std::env::temp_dir().join(format!(
            "garden-object-plane-{name}-{}",
            uuid::Uuid::new_v4()
        )))
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl std::ops::Deref for Root {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn serial() -> std::sync::MutexGuard<'static, ()> {
    crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

/// Deterministic incompressible bytes (xorshift).
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Compressible text.
fn text(len: usize) -> Vec<u8> {
    b"the quick brown fox jumps over the lazy dog; "
        .iter()
        .copied()
        .cycle()
        .take(len)
        .collect()
}

fn graph() -> GraphBinding {
    GraphBinding {
        owner: "owner-test".into(),
        graph_id: "g1".into(),
        generation: 1,
    }
}

fn config(root: &Path, epoch: u64, layout: Layout) -> ObjectPlaneConfig {
    ObjectPlaneConfig {
        store: Endpoint::Local(root.join("objects")),
        store_token: None,
        pointer: Endpoint::Local(root.join("pointer.json")),
        pointer_token: None,
        graph: graph(),
        epoch,
        holder: format!("holder-{epoch}"),
        state_dir: None,
        layout,
        cold_hydrate: Default::default(),
    }
}

/// A plane as a fresh process builds it: its own memory, over the shared
/// objects and pointer.
fn plane(root: &Path, epoch: u64) -> ObjectPlane {
    plane_with(root, epoch, Layout::default())
}

fn plane_with(root: &Path, epoch: u64, layout: Layout) -> ObjectPlane {
    ObjectPlane::from_config(config(root, epoch, layout)).expect("a local object plane")
}

/// One forced checkpoint through the real flush funnel and capture.
fn checkpoint(
    plane: &ObjectPlane,
    profile: &Path,
) -> Result<(FlushOutcome, FlushAttemptOutcome), String> {
    crate::cell_durability::checkpoint_forced_through(plane, profile, FlushTrigger::ManualForced)
}

fn pointer_file(root: &Path) -> FilePointer {
    FilePointer::new(root.join("pointer.json"))
}

fn dir_store(root: &Path) -> DirObjectStore {
    DirObjectStore::new(root.join("objects"))
}

fn current(root: &Path) -> Option<PointerRecord> {
    pointer_file(root).read().expect("read the pointer")
}

fn committed_manifest(root: &Path) -> Manifest {
    let record = current(root).expect("a committed checkpoint");
    gc::fetch_manifest(&dir_store(root), &record, &graph()).expect("the committed manifest")
}

/// Every object key in the store.
fn object_keys(root: &Path) -> BTreeSet<String> {
    let store = dir_store(root);
    let mut keys = BTreeSet::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = store
            .list("", cursor.as_deref(), 1000)
            .expect("list objects");
        keys.extend(page.objects.into_iter().map(|object| object.key));
        match page.cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    keys
}

/// Every regular file under `root` that a plane carries, as (path, bytes),
/// sorted (no `.lock`, temp files or top-level `models/`).
fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                if !(dir == root && name == "models") {
                    walk(root, &path, out);
                }
            } else if kind.is_file()
                && name != ".lock"
                && !name.ends_with(".tmp")
                && !name.contains(".tmp-")
            {
                let rel = rel_string(path.strip_prefix(root).unwrap()).unwrap();
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// [`tree`] without RocksDB store directories (a live store's files differ
/// from its checkpoint's; the store is compared by opening it).
fn files_outside_stores(root: &Path) -> Vec<(String, Vec<u8>)> {
    tree(root)
        .into_iter()
        .filter(|(rel, _)| !rel.split('/').any(|part| part.ends_with(".oxigraph")))
        .collect()
}

/// A profile with every class of file the design names.
fn seed_profile(profile: &Path) {
    write(&profile.join("profile.json"), b"{\"profile\":1}");
    write(&profile.join("metadata.turso"), b"turso-db");
    write(
        &profile.join("worklog/operation-completion.jsonl"),
        b"{\"op\":1}\n",
    );
    write(&profile.join("graphs/g1/graph.json"), b"{\"graph\":\"g1\"}");
    write(
        &profile.join("graphs/g1/documents/doc-1/document.json"),
        b"{\"doc\":1}",
    );
    write(
        &profile.join("graphs/g1/documents/doc-1/history/history.json"),
        &text(900),
    );
    write(
        &profile.join("graphs/g1/documents/doc-1/history/snapshots/s1.json"),
        &text(3000),
    );
    write(&profile.join("graphs/g1/restore-points/index.json"), b"[]");
    write(
        &profile.join("graphs/g1/restore-points/rp1/manifest.json"),
        b"{}",
    );
    write(
        &profile.join("graphs/g1/restore-points/rp1/workspace.bin"),
        &noise(2, 5000),
    );
    write(&profile.join("graphs/g1/.migration/c1/claim.json"), b"{}");
    write(
        &profile.join("graphs/g1/.migration/c1/archive.tar.gz"),
        &noise(3, 7000),
    );
    write(
        &profile.join("graphs/g1/ydocs/documents/doc-1/update-v1.bin"),
        b"\x00\x01\x02",
    );
    // At least 1 MiB: content-defined chunks; compressible, so stored zstd.
    write(
        &profile.join("graphs/g1/ydocs/workspace/update-v1.bin"),
        &text(1_300_000),
    );
    write(
        &profile.join("graphs/g1/ledger/test/cell-a.log"),
        b"frame;frame;",
    );
    // At least 1 MiB and incompressible: raw chunks.
    write(
        &profile.join("graphs/g1/indexes/semantic/blocks.json"),
        &noise(4, 1_600_000),
    );
    write(&profile.join("graphs/g1/empty.json"), b"");
    // What no plane carries.
    write(&profile.join(".lock"), b"");
    write(&profile.join("models/semantic/model.onnx"), b"model");
    write(
        &profile.join("graphs/g1/.document.json.tmp-1-2"),
        b"partial",
    );
}

const INSERT_ONE_QUAD: &str =
    "INSERT DATA { <http://example.com/s> <http://example.com/p> <http://example.com/o> . }";

fn chunk_all(reader: impl Read, mode: ChunkMode) -> Vec<Vec<u8>> {
    let mut chunker = Chunker::new(reader, mode);
    let mut chunks = Vec::new();
    while let Some(chunk) = chunker.next_chunk().expect("chunk") {
        chunks.push(chunk);
    }
    chunks
}

fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    move |name: &str| map.get(name).cloned()
}

// ---------------------------------------------------------------- transport

/// The directory store: put-if-absent never overwrites, reads honour ranges
/// and limits, absent is `None`, bad keys are refused, and listing pages by
/// prefix in key order.
#[test]
fn transport_directory_store_never_overwrites_and_reads_ranges() {
    let root = Root::new("dir-store");
    let store = dir_store(&root);
    assert_eq!(
        store.put_if_absent("b/ab/abc", b"first").unwrap(),
        PutOutcome::Created
    );
    assert_eq!(
        store.put_if_absent("b/ab/abc", b"second").unwrap(),
        PutOutcome::Exists
    );
    assert_eq!(store.get("b/ab/abc", None, 100).unwrap().unwrap(), b"first");
    let range = ByteRange { offset: 1, len: 3 };
    assert_eq!(
        store.get("b/ab/abc", Some(range), 3).unwrap().unwrap(),
        b"irs"
    );
    let past_end = ByteRange { offset: 3, len: 5 };
    assert!(store.get("b/ab/abc", Some(past_end), 5).is_err());
    assert!(
        store.get("b/ab/abc", None, 2).is_err(),
        "longer than the limit"
    );
    assert_eq!(store.head("b/ab/abc").unwrap().unwrap().size, 5);
    assert_eq!(store.get("b/ab/missing", None, 10).unwrap(), None);
    assert_eq!(store.head("b/ab/missing").unwrap(), None);
    for bad in [
        "",
        "/abs",
        "a//b",
        "../x",
        "a/../b",
        "b/.hidden",
        "_list",
        "UPPER",
        "a b",
    ] {
        assert!(
            store.put_if_absent(bad, b"x").is_err(),
            "{bad:?} must be refused"
        );
    }
    store.delete("b/ab/abc").unwrap();
    store.delete("b/ab/abc").unwrap();
    assert_eq!(store.head("b/ab/abc").unwrap(), None);
    assert_eq!(store.put_calls(), 2);
    assert_eq!(store.created(), 1);

    for index in 0..25 {
        store.put_if_absent(&format!("p/{index:03}"), b"x").unwrap();
    }
    store
        .put_if_absent("m/000000000001-e0000000001.mf", b"m")
        .unwrap();
    let mut keys = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = store.list("p/", cursor.as_deref(), 10).unwrap();
        assert!(page.objects.len() <= 10);
        keys.extend(page.objects.into_iter().map(|object| object.key));
        match page.cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let expected: Vec<String> = (0..25).map(|index| format!("p/{index:03}")).collect();
    assert_eq!(keys, expected);
}

/// The HTTP object protocol and pointer protocol, end to end against the
/// loopback reference route (`docs/object-plane.md`), and a whole plane over
/// them: checkpoint, then hydrate a fresh disk.
#[test]
fn transport_http_store_and_pointer_speak_the_documented_protocol() {
    let _serial = serial();
    let root = Root::new("http");
    let objects = Arc::new(dir_store(&root));
    let file_pointer = Arc::new(pointer_file(&root));
    let route = route::ReferenceRoute::start(
        Arc::clone(&objects),
        Arc::clone(&file_pointer),
        "capability-1",
    );
    let store = HttpObjectStore::new(&route.objects_url, Some("capability-1".into())).unwrap();

    assert_eq!(
        store.put_if_absent("b/ab/abc", b"first").unwrap(),
        PutOutcome::Created
    );
    assert_eq!(
        store.put_if_absent("b/ab/abc", b"second").unwrap(),
        PutOutcome::Exists
    );
    assert_eq!(store.get("b/ab/abc", None, 100).unwrap().unwrap(), b"first");
    let range = ByteRange { offset: 1, len: 3 };
    assert_eq!(
        store.get("b/ab/abc", Some(range), 3).unwrap().unwrap(),
        b"irs"
    );
    assert_eq!(store.head("b/ab/abc").unwrap().unwrap().size, 5);
    assert_eq!(store.get("b/ab/missing", None, 10).unwrap(), None);
    assert_eq!(store.head("b/ab/missing").unwrap(), None);
    for index in 0..5 {
        store.put_if_absent(&format!("p/{index:03}"), b"x").unwrap();
    }
    let first = store.list("p/", None, 3).unwrap();
    assert_eq!(first.objects.len(), 3);
    let rest = store.list("p/", first.cursor.as_deref(), 3).unwrap();
    assert_eq!(rest.objects.len(), 2);
    assert_eq!(rest.cursor, None);
    store.delete("b/ab/abc").unwrap();
    assert_eq!(
        objects.head("b/ab/abc").unwrap(),
        None,
        "deleted on the route's disk"
    );
    let stranger = HttpObjectStore::new(&route.objects_url, Some("wrong".into())).unwrap();
    let refused = stranger.get("p/000", None, 10).unwrap_err();
    assert!(refused.contains("refused"), "{refused}");

    // A whole plane over HTTP.
    let profile = root.join("profile");
    seed_profile(&profile);
    let http_config = |epoch: u64| ObjectPlaneConfig {
        store: Endpoint::Http(route.objects_url.clone()),
        store_token: Some("capability-1".into()),
        pointer: Endpoint::Http(route.pointer_url.clone()),
        pointer_token: Some("capability-1".into()),
        graph: graph(),
        epoch,
        holder: format!("holder-{epoch}"),
        state_dir: None,
        layout: Layout::default(),
        cold_hydrate: Default::default(),
    };
    let writer = ObjectPlane::from_config(http_config(5)).unwrap();
    let (outcome, attempt) = checkpoint(&writer, &profile).expect("checkpoint over HTTP");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert_eq!(outcome.sequence, 1);
    let reader = ObjectPlane::from_config(http_config(6)).unwrap();
    let hydrated = root.join("hydrated");
    assert_eq!(
        reader.hydrate(&hydrated).unwrap().mode,
        HydrateMode::Restored
    );
    reader
        .materialize(&hydrated)
        .expect("fetch the cold files over HTTP");
    assert_eq!(tree(&hydrated), tree(&profile));

    // The pointer protocol's answers.
    let pointer = HttpPointer::new(&route.pointer_url, Some("capability-1".into())).unwrap();
    let committed = pointer.read().unwrap().expect("the plane's commit");
    assert_eq!(committed.seq, 1);
    assert_eq!(committed.epoch, 5);
    let repeat = CommitRequest {
        epoch: 5,
        holder: "holder-5".into(),
        parent_seq: 0,
        seq: 1,
        manifest_key: committed.manifest_key.clone(),
        manifest_b3: committed.manifest_b3.clone(),
        manifest_size: committed.manifest_size,
        journal_watermark: committed.journal_watermark,
    };
    assert_eq!(
        pointer.commit(&repeat).unwrap(),
        committed,
        "a repeat answers with it"
    );
    let stale = CommitRequest {
        seq: 2,
        manifest_key: manifest_key(2, 5),
        ..repeat.clone()
    };
    match pointer.commit(&stale) {
        Err(CommitError::Refused {
            reason: Refusal::Stale,
            current: Some(current),
        }) => assert_eq!(current.seq, 1),
        other => panic!("expected a stale refusal, got {other:?}"),
    }
    file_pointer.claim(7, "holder-7").unwrap();
    let fenced = CommitRequest {
        parent_seq: 1,
        ..stale.clone()
    };
    assert!(matches!(
        pointer.commit(&fenced),
        Err(CommitError::Refused {
            reason: Refusal::Epoch,
            ..
        })
    ));
    assert_eq!(pointer.recent(10).unwrap(), vec![committed]);
    let stranger = HttpPointer::new(&route.pointer_url, Some("wrong".into())).unwrap();
    assert!(stranger.read().is_err());
}

// ----------------------------------------------------------------- manifest

fn sample_manifest() -> Manifest {
    Manifest {
        format: MANIFEST_FORMAT,
        graph: graph(),
        seq: 2,
        epoch: 5,
        parent: Some(ParentRef {
            seq: 1,
            b3: hash_hex(b"parent"),
        }),
        created_ms: 1,
        engine: EngineStamp::current(),
        journal_watermark: Some(9),
        stores: vec![StoreRecord {
            path: "graphs/g1/store.oxigraph".into(),
            covered_write_epoch: 3,
            rocks_sequence: None,
        }],
        packs: vec![PackRecord {
            b3: hash_hex(b"pack"),
            size: 10,
            class: FileClass::Hot,
        }],
        files: vec![
            FileEntry {
                path: "a.json".into(),
                size: 4,
                b3: hash_hex(b"abcd"),
                mtime_ns: 1,
                class: FileClass::Hot,
                loc: Location::Pack(PackSlice {
                    pack: hash_hex(b"pack"),
                    offset: 0,
                    size: 4,
                    encoding: Encoding::Raw,
                }),
            },
            FileEntry {
                path: "b/empty".into(),
                size: 0,
                b3: empty_hash(),
                mtime_ns: 0,
                class: FileClass::Hot,
                loc: Location::Empty,
            },
            FileEntry {
                path: "c/big.bin".into(),
                size: 5,
                b3: hash_hex(b"hello"),
                mtime_ns: 2,
                class: FileClass::Cold,
                loc: Location::Chunks(vec![ChunkRef {
                    b3: hash_hex(b"hello"),
                    size: 5,
                    raw_b3: hash_hex(b"hello"),
                    raw_size: 5,
                    encoding: Encoding::Raw,
                }]),
            },
        ],
    }
}

/// A manifest decodes to itself, names its own hash, and encodes to the same
/// bytes again.
#[test]
fn manifest_round_trips_and_names_its_own_hash() {
    let manifest = sample_manifest();
    let encoded = manifest.encode().unwrap();
    let (decoded, b3) = Manifest::decode(&encoded.bytes, Some(&encoded.b3)).unwrap();
    assert_eq!(decoded, manifest);
    assert_eq!(b3, encoded.b3);
    assert_eq!(Manifest::decode(&encoded.bytes, None).unwrap().0, manifest);
    assert_eq!(decoded.encode().unwrap().bytes, encoded.bytes);
    assert_eq!(
        manifest.referenced_keys(),
        [pack_key(&hash_hex(b"pack")), blob_key(&hash_hex(b"hello"))]
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
}

/// Every alteration is refused: of the stored bytes, of the body under its
/// header, of the header, against the pointer's hash, and of every
/// structural rule.
#[test]
fn manifest_tampering_is_detected() {
    let manifest = sample_manifest();
    let encoded = manifest.encode().unwrap();

    let mut flipped = encoded.bytes.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 0x40;
    assert!(
        Manifest::decode(&flipped, None).is_err(),
        "a flipped stored byte"
    );

    let framed = super::chunk::zstd_decode_bounded(&encoded.bytes, 1 << 20).unwrap();
    let body_edit = String::from_utf8(framed.clone())
        .unwrap()
        .replacen("\"seq\":2", "\"seq\":3", 1)
        .into_bytes();
    assert_ne!(body_edit, framed);
    let restored = zstd::stream::encode_all(&body_edit[..], 3).unwrap();
    let error = Manifest::decode(&restored, None).unwrap_err();
    assert!(error.contains("altered"), "{error}");

    let header_edit = String::from_utf8(framed.clone())
        .unwrap()
        .replacen(" 1 ", " 2 ", 1)
        .into_bytes();
    let restored = zstd::stream::encode_all(&header_edit[..], 3).unwrap();
    assert!(Manifest::decode(&restored, None)
        .unwrap_err()
        .contains("format"));

    let error = Manifest::decode(&encoded.bytes, Some(&hash_hex(b"another"))).unwrap_err();
    assert!(error.contains("pointer names"), "{error}");

    let mut broken: Vec<(&str, Manifest)> = Vec::new();
    let mut bad = manifest.clone();
    bad.files.swap(0, 1);
    broken.push(("unsorted", bad));
    let mut bad = manifest.clone();
    bad.files[0].path = "../escape".into();
    broken.push(("escape", bad));
    let mut bad = manifest.clone();
    bad.files[0].path = "/etc/x".into();
    broken.push(("absolute", bad));
    let mut bad = manifest.clone();
    bad.files[2].size = 6;
    broken.push(("short chunks", bad));
    let mut bad = manifest.clone();
    bad.files[1].size = 1;
    broken.push(("empty with bytes", bad));
    let mut bad = manifest.clone();
    if let Location::Pack(slice) = &mut bad.files[0].loc {
        slice.offset = 8;
    }
    broken.push(("slice outside its pack", bad));
    let mut bad = manifest.clone();
    bad.packs.clear();
    broken.push(("unknown pack", bad));
    let mut bad = manifest.clone();
    bad.files[0].b3 = "xyz".into();
    broken.push(("bad hash", bad));
    let mut bad = manifest.clone();
    bad.graph.graph_id.clear();
    broken.push(("no graph", bad));
    let mut bad = manifest.clone();
    if let Some(parent) = bad.parent.as_mut() {
        parent.seq = 2;
    }
    broken.push(("parent after", bad));
    for (name, bad) in &broken {
        assert!(bad.validate().is_err(), "{name} must not validate");
        assert!(bad.encode().is_err(), "{name} must not encode");
    }
}

// ----------------------------------------------------------------- chunking

/// Content-defined chunks stay within their bounds, reassemble the input,
/// and resynchronise after an insertion: one or two chunks change.
#[test]
fn chunking_content_defined_chunks_stay_in_bounds_and_resynchronise() {
    let data = noise(11, 12 * 1024 * 1024);
    let chunks = chunk_all(&data[..], ChunkMode::ContentDefined);
    assert_eq!(chunks.concat(), data);
    assert!(chunks.len() >= 3, "{} chunks", chunks.len());
    for chunk in &chunks[..chunks.len() - 1] {
        assert!(
            (CDC_MIN..=CDC_MAX).contains(&chunk.len()),
            "chunk of {} bytes",
            chunk.len()
        );
    }
    let mut edited = data[..100].to_vec();
    edited.extend_from_slice(b"0123456789");
    edited.extend_from_slice(&data[100..]);
    let edited_chunks = chunk_all(&edited[..], ChunkMode::ContentDefined);
    assert_eq!(edited_chunks.concat(), edited);
    let before: BTreeSet<String> = chunks.iter().map(|chunk| hash_hex(chunk)).collect();
    let changed = edited_chunks
        .iter()
        .filter(|chunk| !before.contains(&hash_hex(chunk)))
        .count();
    assert!(
        changed <= 2,
        "{changed} of {} chunks changed",
        edited_chunks.len()
    );
}

/// Fixed chunks split exactly at the design's 64 MiB.
#[test]
fn chunking_fixed_chunks_split_exactly_at_sixty_four_mebibytes() {
    let size = Layout::default().fixed_chunk;
    assert_eq!(size, 64 * 1024 * 1024);
    let lengths = |len: u64| -> Vec<usize> {
        let mut chunker = Chunker::new(
            std::io::repeat(7).take(len),
            ChunkMode::Fixed(size as usize),
        );
        let mut lengths = Vec::new();
        while let Some(chunk) = chunker.next_chunk().unwrap() {
            lengths.push(chunk.len());
        }
        lengths
    };
    assert_eq!(lengths(size), vec![size as usize]);
    assert_eq!(lengths(size + 1), vec![size as usize, 1]);
    assert!(lengths(0).is_empty());
}

/// Packs and chunks at their boundaries, through a real checkpoint and
/// hydrate: one byte under the pack threshold packs, at it chunks; an SST of
/// exactly one fixed chunk is one object and one byte more is two; packs fill
/// up to their target and no further; hot and cold never share a pack.
#[test]
fn chunking_packs_and_chunks_at_their_size_boundaries() {
    let _serial = serial();
    let root = Root::new("boundaries");
    let layout = Layout {
        pack_member_max: 4096,
        pack_target: 16 * 1024,
        fixed_chunk: 64 * 1024,
    };
    let profile = root.join("profile");
    write(&profile.join("small/below.bin"), &noise(1, 4095));
    write(&profile.join("small/at.bin"), &noise(2, 4096));
    write(&profile.join("sst/exact.sst"), &noise(3, 64 * 1024));
    write(&profile.join("sst/over.sst"), &noise(4, 64 * 1024 + 1));
    for index in 0..8 {
        write(
            &profile.join(&format!("fill/f{index}.bin")),
            &noise(10 + index, 4000),
        );
    }
    write(
        &profile.join("graphs/g1/documents/d/history/snapshots/s.json"),
        &noise(30, 100),
    );
    let plane = plane_with(&root, 1, layout);
    let (_, attempt) = checkpoint(&plane, &profile).expect("checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let manifest = committed_manifest(&root);
    let loc = |path: &str| manifest.entry(path).expect(path).loc.clone();
    assert!(matches!(loc("small/below.bin"), Location::Pack(_)));
    assert!(matches!(loc("small/at.bin"), Location::Chunks(ref chunks) if chunks.len() == 1));
    assert!(matches!(loc("sst/exact.sst"), Location::Chunks(ref chunks) if chunks.len() == 1));
    match loc("sst/over.sst") {
        Location::Chunks(chunks) => {
            let sizes: Vec<u64> = chunks.iter().map(|chunk| chunk.raw_size).collect();
            assert_eq!(sizes, vec![64 * 1024, 1]);
        }
        other => panic!("over.sst: {other:?}"),
    }
    // Packs: each within its target, no two neighbours mergeable, one class.
    let mut raw_by_pack: Vec<(String, u64, BTreeSet<FileClass>)> = Vec::new();
    for entry in &manifest.files {
        if let Location::Pack(slice) = &entry.loc {
            match raw_by_pack
                .iter_mut()
                .find(|(pack, _, _)| *pack == slice.pack)
            {
                Some((_, raw, classes)) => {
                    *raw += entry.size;
                    classes.insert(entry.class);
                }
                None => raw_by_pack.push((
                    slice.pack.clone(),
                    entry.size,
                    [entry.class].into_iter().collect(),
                )),
            }
        }
    }
    assert!(raw_by_pack.len() >= 3, "{raw_by_pack:?}");
    for (pack, raw, classes) in &raw_by_pack {
        assert!(*raw <= layout.pack_target, "{pack} holds {raw} raw bytes");
        assert_eq!(classes.len(), 1, "{pack} mixes classes");
    }
    let hot: Vec<u64> = raw_by_pack
        .iter()
        .filter(|(_, _, classes)| classes.contains(&FileClass::Hot))
        .map(|(_, raw, _)| *raw)
        .collect();
    for pair in hot.windows(2) {
        assert!(
            pair[0] + pair[1] > layout.pack_target,
            "neighbour packs {pair:?} could merge"
        );
    }
    let cold_pack = match loc("graphs/g1/documents/d/history/snapshots/s.json") {
        Location::Pack(slice) => slice.pack,
        other => panic!("cold file: {other:?}"),
    };
    assert_eq!(manifest.pack(&cold_pack).unwrap().class, FileClass::Cold);

    let hydrated = root.join("hydrated");
    let reader = plane_with(&root, 2, layout);
    reader.hydrate(&hydrated).expect("hydrate");
    reader.materialize(&hydrated).expect("fetch the cold files");
    assert_eq!(tree(&hydrated), tree(&profile));
}

// ------------------------------------------------------------------ capture

/// A capture of a real profile (every file class, a real RocksDB store with a
/// quad) hydrated by a fresh process into a fresh directory is the source
/// tree byte for byte, and its store opens with its quad.
#[test]
fn capture_then_hydrate_reproduces_the_profile_byte_for_byte() {
    let _serial = serial();
    let root = Root::new("roundtrip");
    let profile = root.join("profile");
    seed_profile(&profile);
    let graph_dir = profile.join("graphs/g1");
    let store = crate::rdf_store_service::open_graph_store(&graph_dir).expect("open a real store");
    crate::cell_durability::sparql_update_for_test(&store, INSERT_ONE_QUAD).expect("a real quad");

    let writer = plane(&root, 7);
    let booted = writer.hydrate(&profile).expect("first boot");
    assert_eq!(
        booted.mode,
        HydrateMode::WarmProfile,
        "no checkpoint yet: the profile is kept"
    );
    let (outcome, attempt) = checkpoint(&writer, &profile).expect("checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert!(outcome.published);
    assert_eq!(outcome.sequence, 1);
    assert!(outcome.stores_backed_up >= 1);
    crate::rdf_store_service::evict_graph_store(&graph_dir).expect("evict the store");
    drop(store);

    let record = current(&root).expect("committed");
    assert_eq!((record.seq, record.epoch), (1, 7));
    let manifest = committed_manifest(&root);
    let class = |path: &str| manifest.entry(path).map(|entry| entry.class);
    assert_eq!(
        class("graphs/g1/documents/doc-1/history/snapshots/s1.json"),
        Some(FileClass::Cold)
    );
    assert_eq!(
        class("graphs/g1/restore-points/rp1/workspace.bin"),
        Some(FileClass::Cold)
    );
    assert_eq!(
        class("graphs/g1/restore-points/rp1/manifest.json"),
        Some(FileClass::Hot)
    );
    assert_eq!(
        class("graphs/g1/restore-points/index.json"),
        Some(FileClass::Hot)
    );
    assert_eq!(
        class("graphs/g1/.migration/c1/archive.tar.gz"),
        Some(FileClass::Cold)
    );
    assert_eq!(
        class("graphs/g1/.migration/c1/claim.json"),
        Some(FileClass::Hot)
    );
    assert_eq!(
        class("graphs/g1/documents/doc-1/document.json"),
        Some(FileClass::Hot)
    );
    assert_eq!(class(".lock"), None);
    assert_eq!(class("models/semantic/model.onnx"), None);
    assert!(manifest
        .stores
        .iter()
        .any(|store| store.path == "graphs/g1/store.oxigraph"));
    assert!(matches!(
        manifest
            .entry("graphs/g1/empty.json")
            .map(|entry| &entry.loc),
        Some(Location::Empty)
    ));
    let workspace = manifest
        .entry("graphs/g1/ydocs/workspace/update-v1.bin")
        .unwrap();
    assert!(
        matches!(&workspace.loc, Location::Chunks(chunks) if chunks.iter().all(|chunk| chunk.encoding == Encoding::Zstd)),
        "compressible chunks are stored zstd: {:?}",
        workspace.loc
    );

    let hydrated = root.join("hydrated");
    let reader = plane(&root, 8);
    let outcome = reader.hydrate(&hydrated).expect("hydrate");
    assert_eq!(outcome.mode, HydrateMode::Restored);
    assert_eq!(outcome.snapshot_id, Some(checkpoint_id(&record)));
    reader.materialize(&hydrated).expect("fetch the cold files");
    assert_eq!(
        files_outside_stores(&hydrated),
        files_outside_stores(&profile)
    );
    assert_eq!(
        reader.checkpoint_file_hash("graphs/g1/documents/doc-1/document.json"),
        Some(hash_hex(b"{\"doc\":1}"))
    );
    let restored =
        oxigraph::store::Store::open_read_only(hydrated.join("graphs/g1/store.oxigraph"))
            .expect("open the hydrated store");
    assert_eq!(restored.len().expect("quad count"), 1);
}

/// A second checkpoint uploads only what changed (objects counted on disk):
/// nothing for nothing; one pack and one manifest for one small file; one
/// chunk (not the file) for an append to, or an insertion near the start of,
/// a large file.
#[test]
fn capture_a_second_checkpoint_uploads_only_what_changed() {
    let _serial = serial();
    let root = Root::new("incremental");
    let profile = root.join("profile");
    seed_profile(&profile);
    let large = profile.join("graphs/g1/indexes/semantic/blocks.json");
    let large_bytes = noise(5, 6 * 1024 * 1024);
    write(&large, &large_bytes);
    let plane = plane(&root, 3);
    checkpoint(&plane, &profile).expect("first");

    let before = object_keys(&root);
    let (_, attempt) = checkpoint(&plane, &profile).expect("unchanged");
    assert_eq!(attempt, FlushAttemptOutcome::ConfirmedClean);
    assert_eq!(
        object_keys(&root),
        before,
        "nothing changed, nothing uploaded"
    );

    write(
        &profile.join("graphs/g1/documents/doc-1/document.json"),
        b"{\"doc\":2,\"edited\":true}",
    );
    let (outcome, attempt) = checkpoint(&plane, &profile).expect("small change");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let added: Vec<String> = object_keys(&root).difference(&before).cloned().collect();
    assert_eq!(added.len(), 2, "one pack and one manifest: {added:?}");
    assert_eq!(added.iter().filter(|key| key.starts_with("p/")).count(), 1);
    assert_eq!(added.iter().filter(|key| key.starts_with("m/")).count(), 1);
    assert_eq!(outcome.files_copied, 1, "one object besides the manifest");

    let mut appended = large_bytes.clone();
    appended.extend_from_slice(&noise(6, 1000));
    write(&large, &appended);
    let before = object_keys(&root);
    let (outcome, _) = checkpoint(&plane, &profile).expect("append");
    let added: Vec<String> = object_keys(&root).difference(&before).cloned().collect();
    let blobs = added.iter().filter(|key| key.starts_with("b/")).count();
    assert!((1..=2).contains(&blobs), "{added:?}");
    assert!(
        outcome.bytes_copied <= (CDC_MAX * 2) as u64
            && outcome.bytes_copied < appended.len() as u64
    );

    let mut inserted = appended[..100].to_vec();
    inserted.extend_from_slice(b"0123456789");
    inserted.extend_from_slice(&appended[100..]);
    write(&large, &inserted);
    let before = object_keys(&root);
    let (outcome, _) = checkpoint(&plane, &profile).expect("insertion");
    let added: Vec<String> = object_keys(&root).difference(&before).cloned().collect();
    let blobs = added.iter().filter(|key| key.starts_with("b/")).count();
    assert!((1..=2).contains(&blobs), "{added:?}");
    assert!(outcome.bytes_copied < inserted.len() as u64 / 2);

    let hydrated = root.join("hydrated");
    let reader = self::plane(&root, 4);
    reader.hydrate(&hydrated).expect("hydrate");
    reader.materialize(&hydrated).expect("fetch the cold files");
    assert_eq!(tree(&hydrated), tree(&profile));
}

/// The hash cache answers only for the same path with the same device,
/// inode, size and time, and never remembers a file modified in the last
/// two seconds.
#[cfg(unix)]
#[test]
fn capture_the_hash_cache_trusts_only_an_unchanged_settled_file() {
    let root = Root::new("hash-cache");
    let path = root.join("file.bin");
    let an_hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    let settle = |path: &Path| {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(an_hour_ago))
            .unwrap();
    };
    let identity_of = |path: &Path| upload::file_identity(&fs::metadata(path).unwrap()).unwrap();
    write(&path, b"content");
    settle(&path);
    let identity = identity_of(&path);
    let mut cache = HashCache::default();
    cache.insert("file.bin".into(), identity, hash_hex(b"content"));
    assert_eq!(
        cache.lookup("file.bin", &identity),
        Some(hash_hex(b"content"))
    );
    assert_eq!(cache.lookup("other.bin", &identity), None);

    // Rewritten by rename, with the same bytes and time: a new inode, a miss.
    let replacement = root.join("file.bin.next");
    write(&replacement, b"content");
    settle(&replacement);
    fs::rename(&replacement, &path).unwrap();
    assert_eq!(cache.lookup("file.bin", &identity_of(&path)), None);

    // Modified just now: never remembered.
    write(&path, b"changed");
    let fresh = identity_of(&path);
    cache.insert("file.bin".into(), fresh, hash_hex(b"changed"));
    assert_eq!(cache.lookup("file.bin", &fresh), None);
}

/// A fresh process that hydrates and checkpoints at once uploads nothing:
/// the hash cache and the base's content index find every byte.
#[test]
fn capture_hydrate_then_immediate_checkpoint_uploads_nothing() {
    let _serial = serial();
    let root = Root::new("hydrate-then-checkpoint");
    let profile = root.join("profile");
    seed_profile(&profile);
    checkpoint(&plane(&root, 1), &profile).expect("checkpoint");
    let before = object_keys(&root);

    let reader = plane(&root, 2);
    let hydrated = root.join("hydrated");
    assert_eq!(
        reader.hydrate(&hydrated).unwrap().mode,
        HydrateMode::Restored
    );
    let (_, attempt) = checkpoint(&reader, &hydrated).expect("checkpoint after hydrate");
    assert_eq!(attempt, FlushAttemptOutcome::ConfirmedClean);
    assert_eq!(object_keys(&root), before, "nothing uploaded");
    assert_eq!(current(&root).unwrap().seq, 1, "nothing committed");
}

/// The hydrated-clean proof: a store hydrated from the committed checkpoint
/// and opened is clean on the first checkpoint (not backed up, nothing
/// uploaded). The proof is gated on the process-global write epoch not
/// moving, which other tests in the same binary can move; such an attempt is
/// witnessed and retried, as `cell_durability`'s own twin of this test does.
#[test]
fn capture_a_hydrated_store_is_clean_on_the_first_checkpoint() {
    let _serial = serial();
    let mut contaminated = Vec::new();
    for attempt in 1..=5 {
        let root = Root::new(&format!("hydrated-clean-{attempt}"));
        let profile = root.join("profile");
        write(&profile.join("profile.json"), b"{}");
        let graph_dir = profile.join("graphs/g1");
        fs::create_dir_all(&graph_dir).unwrap();
        let store = crate::rdf_store_service::open_graph_store(&graph_dir).expect("open a store");
        crate::cell_durability::sparql_update_for_test(&store, INSERT_ONE_QUAD).expect("a quad");
        checkpoint(&plane(&root, 1), &profile).expect("baseline");
        crate::rdf_store_service::evict_graph_store(&graph_dir).expect("evict");
        drop(store);

        let epoch_before = crate::cell_durability::current_write_epoch();
        let reader = plane(&root, 2);
        let hydrated = root.join("hydrated");
        reader.hydrate(&hydrated).expect("hydrate");
        let restored_dir = hydrated.join("graphs/g1");
        let restored = crate::rdf_store_service::open_graph_store(&restored_dir).expect("reopen");
        let objects_before = object_keys(&root);
        let (_, result) = checkpoint(&reader, &hydrated).expect("first checkpoint");
        let epoch_after = crate::cell_durability::current_write_epoch();
        let quads = restored.len().expect("quad count");
        crate::rdf_store_service::evict_graph_store(&restored_dir).expect("evict");
        drop(restored);
        if epoch_after != epoch_before && result != FlushAttemptOutcome::ConfirmedClean {
            contaminated.push((attempt, epoch_before, epoch_after));
            continue;
        }
        assert_eq!(result, FlushAttemptOutcome::ConfirmedClean);
        assert_eq!(
            object_keys(&root),
            objects_before,
            "the store was carried forward"
        );
        assert_eq!(quads, 1);
        return;
    }
    panic!("every attempt was contaminated by foreign write-epoch bumps: {contaminated:?}");
}

/// A non-empty profile is kept only when it descends from exactly the
/// committed checkpoint; otherwise it is moved aside (never deleted) and the
/// checkpoint hydrated.
#[test]
fn capture_a_non_empty_profile_is_kept_only_when_it_descends_from_the_checkpoint() {
    let _serial = serial();
    let root = Root::new("warm");
    let profile = root.join("profile");
    seed_profile(&profile);
    let writer = plane(&root, 1);
    assert_eq!(
        writer.hydrate(&profile).unwrap().mode,
        HydrateMode::WarmProfile
    );
    checkpoint(&writer, &profile).expect("checkpoint 1");

    // The same disk, a new process: kept, local changes and all.
    let again = plane(&root, 2);
    assert_eq!(
        again.hydrate(&profile).unwrap().mode,
        HydrateMode::WarmProfile
    );
    write(&profile.join("local-only.json"), b"{\"local\":true}");

    // Another disk commits checkpoint 2.
    let other = plane(&root, 3);
    let other_profile = root.join("other");
    assert_eq!(
        other.hydrate(&other_profile).unwrap().mode,
        HydrateMode::Restored
    );
    write(
        &other_profile.join("graphs/g1/documents/doc-9/document.json"),
        b"{}",
    );
    let (_, attempt) = checkpoint(&other, &other_profile).expect("checkpoint 2");
    assert_eq!(attempt, FlushAttemptOutcome::Published);

    // Back on the first disk: it descends from checkpoint 1, not 2.
    let third = plane(&root, 4);
    assert_eq!(third.hydrate(&profile).unwrap().mode, HydrateMode::Restored);
    assert_eq!(tree(&profile), tree(&other_profile));
    let displaced: Vec<PathBuf> = fs::read_dir(&*root)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("profile.displaced-"))
        })
        .collect();
    assert_eq!(displaced.len(), 1, "{displaced:?}");
    assert!(
        displaced[0].join("local-only.json").is_file(),
        "moved aside, not deleted"
    );
}

// ---------------------------------------------------------- kill at each step

/// A kill after the uploads, or after the manifest is stored, leaves the
/// previous checkpoint current and whole: a fresh process on a fresh disk
/// wakes into it, and checkpoints past the orphans.
#[test]
fn kill_before_the_commit_leaves_the_previous_checkpoint_whole() {
    let _serial = serial();
    for point in [KillPoint::AfterUploads, KillPoint::AfterManifestPut] {
        let root = Root::new(&format!("kill-{point:?}").to_lowercase());
        let profile = root.join("profile");
        seed_profile(&profile);
        let first = plane(&root, 1);
        checkpoint(&first, &profile).expect("checkpoint 1");
        let committed = tree(&profile);

        write(
            &profile.join("graphs/g1/documents/doc-2/document.json"),
            b"{\"doc\":2}",
        );
        write(
            &profile.join("graphs/g1/indexes/semantic/blocks.json"),
            &noise(7, 2_000_000),
        );
        let before = object_keys(&root);
        kill_at(Some(point));
        let killed = checkpoint(&first, &profile);
        kill_at(None);
        let error = killed.expect_err("the checkpoint was killed");
        assert!(error.contains("killed at"), "{error}");
        assert!(
            object_keys(&root).len() > before.len(),
            "{point:?} left orphans"
        );
        assert_eq!(
            current(&root).unwrap().seq,
            1,
            "{point:?}: nothing committed"
        );

        let woken = plane(&root, 2);
        let hydrated = root.join("woken");
        assert_eq!(
            woken.hydrate(&hydrated).unwrap().mode,
            HydrateMode::Restored
        );
        woken.materialize(&hydrated).expect("fetch the cold files");
        assert_eq!(tree(&hydrated), committed, "{point:?}: checkpoint 1, whole");
        write(
            &hydrated.join("graphs/g1/documents/doc-3/document.json"),
            b"{}",
        );
        let (outcome, attempt) = checkpoint(&woken, &hydrated).expect("after the kill");
        assert_eq!(attempt, FlushAttemptOutcome::Published);
        assert_eq!(outcome.sequence, 2);
    }
}

/// A kill after the commit (or a lost reply): a fresh process wakes into the
/// new checkpoint; the same process, had it lived, finds its own commit
/// current at its next attempt and adopts it.
#[test]
fn kill_after_the_commit_wakes_into_the_new_checkpoint() {
    let _serial = serial();
    let root = Root::new("kill-after-commit");
    let profile = root.join("profile");
    seed_profile(&profile);
    let first = plane(&root, 1);
    checkpoint(&first, &profile).expect("checkpoint 1");
    write(
        &profile.join("graphs/g1/documents/doc-2/document.json"),
        b"{\"doc\":2}",
    );
    let expected = tree(&profile);

    kill_at(Some(KillPoint::AfterCommit));
    let killed = checkpoint(&first, &profile);
    kill_at(None);
    assert!(killed.is_err());
    assert_eq!(current(&root).unwrap().seq, 2, "the commit applied");

    let woken = plane(&root, 2);
    let hydrated = root.join("woken");
    assert_eq!(
        woken.hydrate(&hydrated).unwrap().mode,
        HydrateMode::Restored
    );
    woken.materialize(&hydrated).expect("fetch the cold files");
    assert_eq!(tree(&hydrated), expected);

    let adopted = checkpoint(&first, &profile).expect_err("its own commit is found current");
    assert!(adopted.contains("already committed"), "{adopted}");
    let (_, attempt) = checkpoint(&first, &profile).expect("then nothing is left to do");
    assert_eq!(attempt, FlushAttemptOutcome::ConfirmedClean);
    assert_eq!(current(&root).unwrap().seq, 2);
}

/// A commit raced by a newer epoch is fenced: nothing moves, the old cell
/// latches and does no more work, and the newer cell wakes into the last
/// committed checkpoint and commits.
#[test]
fn kill_a_commit_raced_by_a_newer_epoch_is_fenced_and_changes_nothing() {
    let _serial = serial();
    let root = Root::new("epoch-race");
    let profile = root.join("profile");
    seed_profile(&profile);
    let old = plane(&root, 1);
    checkpoint(&old, &profile).expect("checkpoint 1");
    let committed = tree(&profile);

    // The graph's Durable Object starts a newer cell while the old one runs.
    pointer_file(&root).claim(2, "holder-2").unwrap();
    write(
        &profile.join("graphs/g1/documents/doc-2/document.json"),
        b"{\"zombie\":true}",
    );
    let (outcome, attempt) = checkpoint(&old, &profile).expect("fenced is an answer");
    assert_eq!(attempt, FlushAttemptOutcome::Fenced);
    assert!(!outcome.published);
    assert_eq!(current(&root).unwrap().seq, 1);
    let (_, again) = checkpoint(&old, &profile).expect("still fenced");
    assert_eq!(again, FlushAttemptOutcome::Fenced, "latched");

    let newer = plane(&root, 2);
    let hydrated = root.join("newer");
    assert_eq!(
        newer.hydrate(&hydrated).unwrap().mode,
        HydrateMode::Restored
    );
    newer.materialize(&hydrated).expect("fetch the cold files");
    assert_eq!(tree(&hydrated), committed);
    write(
        &hydrated.join("graphs/g1/documents/doc-3/document.json"),
        b"{}",
    );
    let (outcome, attempt) = checkpoint(&newer, &hydrated).expect("the newer cell commits");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert_eq!(outcome.sequence, 2);
}

// ----------------------------------------------------------- verification

/// A corrupt or missing object fails hydration loudly, naming it; the
/// partial profile is never trusted (the next boot moves it aside).
#[test]
fn verify_a_corrupt_or_missing_object_fails_hydration_loudly() {
    let _serial = serial();
    let root = Root::new("corrupt");
    let profile = root.join("profile");
    seed_profile(&profile);
    checkpoint(&plane(&root, 1), &profile).expect("checkpoint");
    let manifest = committed_manifest(&root);
    let store = dir_store(&root);

    let pack = pack_key(
        &manifest
            .packs
            .iter()
            .find(|pack| pack.class == FileClass::Hot)
            .expect("a hot pack")
            .b3,
    );
    let pack_path = store.path(&pack).unwrap();
    let original = fs::read(&pack_path).unwrap();
    let mut damaged = original.clone();
    damaged[0] ^= 0xff;
    fs::write(&pack_path, &damaged).unwrap();
    let first = root.join("first");
    let error = plane(&root, 2).hydrate(&first).unwrap_err();
    assert!(
        error.contains(&pack) && error.contains("corrupt"),
        "{error}"
    );
    assert!(
        read_origin(&root.join(".first.object-plane")).is_none(),
        "not trusted"
    );
    fs::write(&pack_path, &original).unwrap();

    let chunk = match &manifest
        .entry("graphs/g1/indexes/semantic/blocks.json")
        .unwrap()
        .loc
    {
        Location::Chunks(chunks) => blob_key(&chunks[0].b3),
        other => panic!("{other:?}"),
    };
    let chunk_path = store.path(&chunk).unwrap();
    let chunk_bytes = fs::read(&chunk_path).unwrap();
    fs::remove_file(&chunk_path).unwrap();
    let error = plane(&root, 3).hydrate(&root.join("second")).unwrap_err();
    assert!(
        error.contains(&chunk) && error.contains("missing"),
        "{error}"
    );
    fs::write(&chunk_path, &chunk_bytes).unwrap();

    // With the objects whole again, the half-written profile is moved aside.
    let reader = plane(&root, 4);
    let outcome = reader.hydrate(&first).expect("hydrate");
    assert_eq!(outcome.mode, HydrateMode::Restored);

    // A corrupt cold pack does not stop a lazy hydrate; its fetch fails loudly, writing nothing.
    let cold_b3 = manifest
        .packs
        .iter()
        .find(|pack| pack.class == FileClass::Cold)
        .expect("a cold pack")
        .b3
        .clone();
    let cold_pack = pack_key(&cold_b3);
    let cold_path = store.path(&cold_pack).unwrap();
    let cold_original = fs::read(&cold_path).unwrap();
    let mut cold_damaged = cold_original.clone();
    let last = cold_damaged.len() - 1;
    cold_damaged[last] ^= 0xff;
    fs::write(&cold_path, &cold_damaged).unwrap();
    let error = reader.materialize(&first).unwrap_err();
    assert!(
        error.contains(&cold_b3),
        "the error names the pack: {error}"
    );
    assert_eq!(reader.absent_cold_files(), SEEDED_COLD.len());
    fs::write(&cold_path, &cold_original).unwrap();
    reader.materialize(&first).expect("fetch the cold files");
    assert_eq!(tree(&first), tree(&profile));
    assert!(fs::read_dir(&*root).unwrap().flatten().any(|entry| entry
        .file_name()
        .to_string_lossy()
        .starts_with("first.displaced-")));
}

// ---------------------------------------------------------- gc and repack

/// Garbage collection keeps every object the last N manifests reference,
/// deletes the rest once old enough (orphans of a killed checkpoint
/// included), and leaves the newest checkpoint hydratable.
#[test]
fn gc_keeps_everything_the_last_manifests_reference() {
    let _serial = serial();
    let root = Root::new("gc");
    let profile = root.join("profile");
    seed_profile(&profile);
    let plane = plane(&root, 1);
    checkpoint(&plane, &profile).expect("checkpoint 1");
    for round in 2..=3u64 {
        write(
            &profile.join("graphs/g1/documents/doc-1/document.json"),
            format!("{{\"round\":{round}}}").as_bytes(),
        );
        write(
            &profile.join("graphs/g1/indexes/semantic/blocks.json"),
            &noise(round, 1_500_000),
        );
        checkpoint(&plane, &profile).expect("checkpoint");
    }
    let newest = tree(&profile);
    write(
        &profile.join("graphs/g1/documents/doc-1/document.json"),
        b"{\"orphan\":true}",
    );
    kill_at(Some(KillPoint::AfterManifestPut));
    let _ = checkpoint(&plane, &profile);
    kill_at(None);

    let store = dir_store(&root);
    let pointer = pointer_file(&root);
    let young = gc::collect_graph_garbage(&store, &pointer, &graph(), 1, Duration::from_secs(3600))
        .unwrap();
    assert!(young.deleted.is_empty(), "nothing is older than an hour");
    assert!(young.kept_young > 0);

    let roots = gc::retained_manifests(&store, &pointer, &graph(), 2).unwrap();
    assert_eq!(roots.len(), 2);
    let report = gc::collect_garbage(&store, &roots, Duration::ZERO, now_ms() + 1).unwrap();
    for (record, manifest) in &roots {
        assert!(store.head(&record.manifest_key).unwrap().is_some());
        for key in manifest.referenced_keys() {
            assert!(store.head(&key).unwrap().is_some(), "{key} was collected");
        }
    }
    assert!(
        report.deleted.contains(&manifest_key(1, 1)),
        "{:?}",
        report.deleted
    );
    assert!(
        report.deleted.contains(&manifest_key(4, 1)),
        "the orphan manifest"
    );
    assert!(!report.deleted.is_empty());

    let hydrated = root.join("hydrated");
    let reader = self::plane(&root, 2);
    reader
        .hydrate(&hydrated)
        .expect("the newest still hydrates");
    reader
        .materialize(&hydrated)
        .expect("its cold files are still there");
    assert_eq!(tree(&hydrated), newest);
    assert!(gc::collect_garbage(&store, &[], Duration::ZERO, now_ms()).is_err());
}

/// A pack whose live fraction dropped is rewritten (members moved as stored),
/// the repacked checkpoint commits and hydrates whole, and collection then
/// frees the old pack.
#[test]
fn gc_repack_rewrites_sparse_packs_and_collection_frees_them() {
    let _serial = serial();
    let root = Root::new("repack");
    let profile = root.join("profile");
    write(&profile.join("profile.json"), b"{}");
    for index in 0..10u64 {
        write(
            &profile.join(&format!("docs/f{index}.bin")),
            &noise(index, 4096),
        );
    }
    let plane = plane(&root, 1);
    checkpoint(&plane, &profile).expect("checkpoint 1");
    for index in 0..8u64 {
        write(
            &profile.join(&format!("docs/f{index}.bin")),
            &noise(100 + index, 4096),
        );
    }
    checkpoint(&plane, &profile).expect("checkpoint 2");

    let store = dir_store(&root);
    let pointer = pointer_file(&root);
    let record = pointer.read().unwrap().unwrap();
    let manifest = committed_manifest(&root);
    let plan = plan_repack(&manifest, &RepackPolicy::default());
    assert_eq!(
        plan.packs.len(),
        1,
        "checkpoint 1's pack is mostly dead: {plan:?}"
    );
    assert!(plan.dead_bytes > plan.live_bytes);
    let repacked = gc::repack(
        &store,
        &manifest,
        &record.manifest_b3,
        &plan,
        Layout::default().pack_target,
        record.seq + 1,
        record.epoch,
    )
    .unwrap();
    assert!(repacked
        .packs
        .iter()
        .all(|pack| !plan.packs.contains(&pack.b3)));
    assert!(same_content(&manifest.files, &repacked.files));
    let committed =
        gc::publish_manifest(&store, &pointer, &repacked, "holder-1", record.seq).unwrap();
    assert_eq!(committed.seq, 3);
    assert!(plan_repack(&repacked, &RepackPolicy::default()).is_empty());

    let hydrated = root.join("hydrated");
    let reader = self::plane(&root, 2);
    reader
        .hydrate(&hydrated)
        .expect("hydrate the repacked checkpoint");
    reader
        .materialize(&hydrated)
        .expect("fetch the repacked cold files");
    assert_eq!(tree(&hydrated), tree(&profile));
    let roots = gc::retained_manifests(&store, &pointer, &graph(), 1).unwrap();
    let report = gc::collect_garbage(&store, &roots, Duration::ZERO, now_ms() + 1).unwrap();
    assert!(
        report.deleted.contains(&pack_key(&plan.packs[0])),
        "{:?}",
        report.deleted
    );
}

// ---------------------------------------------------------------- cold seam

/// The cold seam already works against the residency map: an absent cold
/// file is carried forward by a checkpoint, fetched back verified on demand,
/// and dropped by the next checkpoint once deleted.
#[test]
fn cold_absent_files_are_carried_fetched_and_deleted() {
    let _serial = serial();
    let root = Root::new("cold");
    let profile = root.join("profile");
    seed_profile(&profile);
    let plane = plane(&root, 1);
    checkpoint(&plane, &profile).expect("checkpoint 1");
    let snapshot = "graphs/g1/documents/doc-1/history/snapshots/s1.json";
    let path = profile.join(snapshot);
    let bytes = fs::read(&path).unwrap();

    assert!(
        plane
            .evict_for_test("graphs/g1/documents/doc-1/document.json")
            .is_err(),
        "hot"
    );
    plane.evict_for_test(snapshot).unwrap();
    assert!(!path.exists());
    let (_, attempt) = checkpoint(&plane, &profile).expect("carried forward");
    assert_eq!(attempt, FlushAttemptOutcome::ConfirmedClean);
    assert!(committed_manifest(&root).entry(snapshot).is_some());

    assert_eq!(plane.fetch_cold(&path), Ok(ColdFetch::Resident));
    assert_eq!(fs::read(&path).unwrap(), bytes);

    plane.evict_for_test(snapshot).unwrap();
    plane.cold_delete(&path).unwrap();
    let (_, attempt) = checkpoint(&plane, &profile).expect("the delete lands");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert!(committed_manifest(&root).entry(snapshot).is_none());
    plane.materialize(&profile.join("graphs")).unwrap();
    assert!(!path.exists(), "a deleted file is not brought back");
}

/// The cold files of `seed_profile`.
const SEEDED_COLD: [&str; 3] = [
    "graphs/g1/documents/doc-1/history/snapshots/s1.json",
    "graphs/g1/restore-points/rp1/workspace.bin",
    "graphs/g1/.migration/c1/archive.tar.gz",
];

/// A lazy hydrate (the default) writes every hot file and no cold one, makes
/// the cold files' directories, and records them absent; the next checkpoint
/// from that disk keeps every cold entry as it was; each is fetched back,
/// verified, on demand; a whole hydrate writes them all.
#[test]
fn cold_a_lazy_hydrate_leaves_cold_files_remote_and_the_next_checkpoint_keeps_them() {
    let _serial = serial();
    let root = Root::new("cold-lazy");
    let source = root.join("source");
    seed_profile(&source);
    let writer = plane(&root, 1);
    writer.hydrate(&source).expect("first boot");
    checkpoint(&writer, &source).expect("checkpoint 1");
    let first = committed_manifest(&root);
    let first_cold: Vec<(String, String)> = first
        .files
        .iter()
        .filter(|entry| entry.class == FileClass::Cold)
        .map(|entry| (entry.path.clone(), entry.b3.clone()))
        .collect();
    assert_eq!(
        first_cold
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<BTreeSet<_>>(),
        SEEDED_COLD.into_iter().collect::<BTreeSet<_>>()
    );

    let fresh = root.join("fresh");
    let waker = plane(&root, 2);
    let outcome = waker.hydrate(&fresh).expect("a lazy hydrate");
    assert_eq!(outcome.mode, HydrateMode::Restored);
    for rel in SEEDED_COLD {
        let path = fresh.join(rel);
        assert!(!path.exists(), "{rel} was written by a lazy hydrate");
        assert!(
            path.parent().unwrap().is_dir(),
            "{rel}'s directory was made"
        );
    }
    assert_eq!(waker.absent_cold_files(), SEEDED_COLD.len());
    let hot = |tree: Vec<(String, Vec<u8>)>| -> Vec<(String, Vec<u8>)> {
        tree.into_iter()
            .filter(|(rel, _)| layout::file_class(rel) == FileClass::Hot)
            .collect()
    };
    assert_eq!(
        hot(files_outside_stores(&fresh)),
        hot(files_outside_stores(&source))
            .into_iter()
            .filter(|(rel, _)| crate::durable_plane::classes::in_object_checkpoint(rel))
            .collect::<Vec<_>>(),
        "every hot file, byte for byte"
    );
    assert!(
        outcome.hydrated_bytes.unwrap() < first.files.iter().map(|entry| entry.size).sum::<u64>(),
        "the cold bytes were not written"
    );

    // The next checkpoint, from a disk that never held the cold files.
    write(
        &fresh.join("graphs/g1/documents/doc-2/document.json"),
        b"{\"doc\":2}",
    );
    let (_, attempt) = checkpoint(&waker, &fresh).expect("checkpoint 2");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let second = committed_manifest(&root);
    for (rel, b3) in &first_cold {
        assert_eq!(
            second.entry(rel).map(|entry| entry.b3.as_str()),
            Some(b3.as_str()),
            "{rel} was dropped by the checkpoint after a lazy hydrate"
        );
    }
    assert_eq!(waker.absent_cold_files(), SEEDED_COLD.len());

    // Fetched back on demand, verified; then resident, and captured as such.
    let snapshot = fresh.join(SEEDED_COLD[0]);
    assert_eq!(waker.fetch_cold(&snapshot), Ok(ColdFetch::Resident));
    assert_eq!(
        fs::read(&snapshot).unwrap(),
        fs::read(source.join(SEEDED_COLD[0])).unwrap()
    );
    assert_eq!(waker.absent_cold_files(), SEEDED_COLD.len() - 1);
    write(
        &fresh.join("graphs/g1/documents/doc-3/document.json"),
        b"{\"doc\":3}",
    );
    let (_, attempt) = checkpoint(&waker, &fresh).expect("checkpoint 3");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let third = committed_manifest(&root);
    for (rel, b3) in &first_cold {
        assert_eq!(
            third.entry(rel).map(|entry| entry.b3.as_str()),
            Some(b3.as_str())
        );
    }
    assert_eq!(waker.absent_cold_files(), SEEDED_COLD.len() - 1);

    // The escape hatch: a whole hydrate writes the cold files too.
    let whole_root = root.join("whole");
    let mut whole_config = config(&root, 3, Layout::default());
    whole_config.cold_hydrate = ColdHydrate::Whole;
    whole_config.state_dir = Some(whole_root.join("state"));
    let whole = ObjectPlane::from_config(whole_config).unwrap();
    let whole_profile = whole_root.join("profile");
    whole.hydrate(&whole_profile).expect("a whole hydrate");
    assert_eq!(whole.absent_cold_files(), 0);
    for rel in SEEDED_COLD {
        assert_eq!(
            fs::read(whole_profile.join(rel)).unwrap(),
            fs::read(source.join(rel)).unwrap()
        );
    }
}

/// A profile kept on a same-disk restart (the checkpoint-only plane) after a
/// lazy hydrate: the cold files it never fetched are absent, not lost.
#[test]
fn cold_a_same_disk_restart_after_a_lazy_hydrate_keeps_the_remote_files() {
    let _serial = serial();
    let root = Root::new("cold-restart");
    let source = root.join("source");
    seed_profile(&source);
    let writer = plane(&root, 1);
    writer.hydrate(&source).expect("first boot");
    checkpoint(&writer, &source).expect("checkpoint 1");
    let fresh = root.join("fresh");
    let waker = plane(&root, 2);
    waker.hydrate(&fresh).expect("a lazy hydrate");
    drop(waker);
    let restarted = plane(&root, 3);
    let outcome = restarted.hydrate(&fresh).expect("a same-disk restart");
    assert_eq!(outcome.mode, HydrateMode::WarmProfile);
    assert_eq!(restarted.absent_cold_files(), SEEDED_COLD.len());
    write(
        &fresh.join("graphs/g1/documents/doc-2/document.json"),
        b"{\"doc\":2}",
    );
    let (_, attempt) = checkpoint(&restarted, &fresh).expect("checkpoint 2");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let second = committed_manifest(&root);
    for rel in SEEDED_COLD {
        assert!(
            second.entry(rel).is_some(),
            "{rel} was dropped after a restart"
        );
    }
}

/// Custody markers the engine reads on request paths are hot (the 12-01
/// incident: after a lazy hydrate, a graph with a preservation-v2 claim failed
/// every document read and SPARQL query, because `unavailable-bodies.json`
/// was left remote); the custody's bulk stays cold. A checkpoint that recorded
/// a marker cold, before the reclassification, still hydrates it.
#[test]
fn cold_custody_markers_are_hot_even_where_an_older_checkpoint_recorded_them_cold() {
    let custody = "graphs/g1/.migration/preservation-v2";
    for (name, expected) in [
        ("claim.json", FileClass::Hot),
        ("unavailable-bodies.json", FileClass::Hot),
        ("materialization-complete.json", FileClass::Hot),
        ("document-history.json", FileClass::Hot),
        ("disposition.json", FileClass::Hot),
        ("custody-complete.json", FileClass::Hot),
        ("archive.tar.gz", FileClass::Cold),
        ("source/history/documents/index.json", FileClass::Cold),
        ("source/history/documents/doc-1/s1.json", FileClass::Cold),
    ] {
        assert_eq!(
            layout::file_class(&format!("{custody}/{name}")),
            expected,
            "{name}"
        );
    }
    assert_eq!(
        layout::file_class("graphs/g1/.migration/archive-restore-v1.json"),
        FileClass::Hot
    );

    let _serial = serial();
    let root = Root::new("cold-custody");
    let profile = root.join("profile");
    seed_profile(&profile);
    let marker = format!("{custody}/unavailable-bodies.json");
    write(&profile.join(&marker), b"{\"documents\":[]}");
    write(
        &profile.join(format!("{custody}/source/history/documents/index.json")),
        &text(2000),
    );
    let writer = plane(&root, 1);
    writer.hydrate(&profile).expect("first boot");
    checkpoint(&writer, &profile).expect("checkpoint 1");
    let record = current(&root).expect("committed");

    // The checkpoint an older gardend wrote: the marker recorded cold.
    let mut older = committed_manifest(&root);
    older
        .files
        .iter_mut()
        .find(|entry| entry.path == marker)
        .expect("the marker is checkpointed")
        .class = FileClass::Cold;
    older.seq = record.seq + 1;
    older.parent = Some(ParentRef {
        seq: record.seq,
        b3: record.manifest_b3.clone(),
    });
    gc::publish_manifest(
        &dir_store(&root),
        &pointer_file(&root),
        &older,
        "holder-1",
        record.seq,
    )
    .expect("publish the older-shaped checkpoint");

    let fresh = root.join("fresh");
    let waker = plane(&root, 2);
    waker.hydrate(&fresh).expect("a lazy hydrate");
    assert_eq!(
        fs::read(fresh.join(&marker)).expect("the marker is on disk"),
        b"{\"documents\":[]}"
    );
    assert!(fresh.join("graphs/g1/.migration/c1/claim.json").is_file());
    assert!(
        !fresh
            .join(format!("{custody}/source/history/documents/index.json"))
            .exists(),
        "the custody's bulk stays remote"
    );
    assert!(!fresh
        .join("graphs/g1/.migration/c1/archive.tar.gz")
        .exists());
}

/// `GARDEN_OBJECT_COLD_HYDRATE`: lazy by default, `whole` on request,
/// anything else refused at boot.
#[test]
fn config_cold_hydrate_is_lazy_unless_whole() {
    let base = [
        (OBJECT_STORE_ENV, "/srv/objects"),
        (POINTER_ENV, "/srv/pointer.json"),
        ("GARDEN_CELL_GRAPH_ID", "g1"),
    ];
    let unset = ObjectPlaneConfig::from_lookup(lookup(&base)).unwrap();
    assert_eq!(unset.cold_hydrate, ColdHydrate::Lazy);
    for (value, expected) in [("lazy", ColdHydrate::Lazy), ("whole", ColdHydrate::Whole)] {
        let mut pairs = base.to_vec();
        pairs.push((COLD_HYDRATE_ENV, value));
        assert_eq!(
            ObjectPlaneConfig::from_lookup(lookup(&pairs))
                .unwrap()
                .cold_hydrate,
            expected
        );
    }
    let mut pairs = base.to_vec();
    pairs.push((COLD_HYDRATE_ENV, "eager"));
    let error = ObjectPlaneConfig::from_lookup(lookup(&pairs)).unwrap_err();
    assert!(error.contains(COLD_HYDRATE_ENV), "{error}");
}

/// The measurement of the cold tier (storage design section 6.3, "Large
/// fixture"): a synthetic profile with about 1.5 GB of history and a small
/// hot set, checkpointed once, then hydrated lazily and whole onto fresh
/// disks. Prints bytes written and time for each, and writes them as JSON to
/// `GARDEN_COLD_MEASURE_OUT` when set. Run with `--ignored`;
/// `GARDEN_COLD_MEASURE_DIR` chooses where (default: the temp dir) and
/// `GARDEN_COLD_MEASURE_HISTORY_MB` the history size (default 1536).
#[test]
#[ignore]
fn cold_measure_lazy_against_whole_hydrate() {
    let _serial = serial();
    let base = std::env::var("GARDEN_COLD_MEASURE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let root = Root(base.join(format!("garden-cold-measure-{}", uuid::Uuid::new_v4())));
    let history_mb: u64 = std::env::var("GARDEN_COLD_MEASURE_HISTORY_MB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1536);
    let source = root.join("source");

    // Text-like bytes (compressible, as history JSON is), cheap to make.
    let words: Vec<&[u8]> = [
        "the",
        "graph",
        "history",
        "snapshot",
        "paragraph",
        "block",
        "garden",
        "sophia",
        "cold",
        "remote",
        "fetched",
        "verified",
        "document",
        "restore",
        "point",
        "version",
        "edit",
    ]
    .iter()
    .map(|word| word.as_bytes())
    .collect();
    let prose = |seed: u64, len: usize| -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut out = Vec::with_capacity(len + 16);
        out.extend_from_slice(b"{\"blocks\":\"");
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(words[(state % words.len() as u64) as usize]);
            out.push(if state & 0x30 == 0 { b'.' } else { b' ' });
            if state & 0xff == 0 {
                out.extend_from_slice(format!("{}", state >> 40).as_bytes());
            }
        }
        out.truncate(len.saturating_sub(2));
        out.extend_from_slice(b"\"}");
        out
    };
    let documents: u64 = 2000;
    let snapshots_per_document: u64 = 12;
    let payload = (history_mb * 1024 * 1024 / (documents * snapshots_per_document)) as usize;
    let started = std::time::Instant::now();
    write(&source.join("profile.json"), b"{\"profile\":1}");
    write(&source.join("graphs/g1/graph.json"), b"{\"graph\":\"g1\"}");
    let mut hot_bytes = 0u64;
    let mut cold_bytes = 0u64;
    for document in 0..documents {
        let dir = source.join(format!("graphs/g1/documents/doc-{document:05}"));
        let record = prose(document, 2_000);
        let index = prose(document + 1_000_000, 1_500);
        let sidecar = noise(document + 2_000_000, 24_000);
        hot_bytes += (record.len() + index.len() + sidecar.len()) as u64;
        write(&dir.join("document.json"), &record);
        write(&dir.join("history/history.json"), &index);
        write(
            &source.join(format!(
                "graphs/g1/ydocs/documents/doc-{document:05}/update-v1.bin"
            )),
            &sidecar,
        );
        for snapshot in 0..snapshots_per_document {
            let bytes = prose(document * 1_000 + snapshot + 7, payload);
            cold_bytes += bytes.len() as u64;
            write(
                &dir.join(format!("history/snapshots/s{snapshot:03}.json")),
                &bytes,
            );
        }
    }
    let seed_ms = started.elapsed().as_millis();

    let writer = plane(&root, 1);
    writer.hydrate(&source).expect("first boot");
    let started = std::time::Instant::now();
    checkpoint(&writer, &source).expect("checkpoint");
    let checkpoint_ms = started.elapsed().as_millis();
    let manifest = committed_manifest(&root);
    let objects_bytes: u64 = object_keys(&root)
        .iter()
        .map(|key| {
            dir_store(&root)
                .head(key)
                .unwrap()
                .map_or(0, |info| info.size)
        })
        .sum();

    let on_disk = |profile: &Path| -> (u64, u64) {
        let tree = tree(profile);
        (
            tree.len() as u64,
            tree.iter().map(|(_, bytes)| bytes.len() as u64).sum(),
        )
    };
    let mut results = Vec::new();
    for (name, mode) in [("lazy", ColdHydrate::Lazy), ("whole", ColdHydrate::Whole)] {
        let mut config = config(&root, 2, Layout::default());
        config.cold_hydrate = mode;
        config.state_dir = Some(root.join(&format!("{name}-state")));
        let plane = ObjectPlane::from_config(config).unwrap();
        let profile = root.join(&format!("{name}-profile"));
        let started = std::time::Instant::now();
        let outcome = plane.hydrate(&profile).expect("hydrate");
        let hydrate_ms = started.elapsed().as_millis();
        let (files, bytes) = on_disk(&profile);
        // One cold read after a lazy hydrate: the latency of a first read.
        let first_read_us = if mode == ColdHydrate::Lazy {
            let path = profile.join("graphs/g1/documents/doc-01000/history/snapshots/s005.json");
            let started = std::time::Instant::now();
            plane.fetch_cold(&path).expect("fetch one payload");
            Some(started.elapsed().as_micros())
        } else {
            None
        };
        results.push(serde_json::json!({
            "mode": name,
            "hydrate_ms": hydrate_ms,
            "hydrated_bytes_reported": outcome.hydrated_bytes,
            "files_on_disk": files,
            "bytes_on_disk": bytes,
            "absent_cold_files": plane.absent_cold_files(),
            "first_cold_read_us": first_read_us,
        }));
        let _ = fs::remove_dir_all(&profile);
    }
    let report = serde_json::json!({
        "build": if cfg!(debug_assertions) { "debug" } else { "release" },
        "documents": documents,
        "snapshots_per_document": snapshots_per_document,
        "payload_bytes": payload,
        "source_hot_bytes": hot_bytes,
        "source_cold_bytes": cold_bytes,
        "seed_ms": seed_ms,
        "checkpoint_ms": checkpoint_ms,
        "manifest_files": manifest.files.len(),
        "manifest_packs": manifest.packs.len(),
        "object_store_bytes": objects_bytes,
        "hydrates": results,
    });
    let pretty = serde_json::to_string_pretty(&report).unwrap();
    println!("{pretty}");
    if let Ok(out) = std::env::var("GARDEN_COLD_MEASURE_OUT") {
        fs::write(out, &pretty).expect("write the measurement");
    }
}

// ------------------------------------------------------------- the trait

/// A full cycle through gardend's handle and the `DurablePlane` trait object:
/// boot (hydrate, replay), the no-journal answers, stop (seal, final
/// checkpoint through the funnel, the watermark), then a fresh selection
/// waking on a fresh disk.
#[test]
fn trait_a_full_cycle_through_the_durable_plane_trait_object() {
    let _serial = serial();
    let root = Root::new("trait");
    let profile = root.join("profile");
    seed_profile(&profile);
    let graph_dir = profile.join("graphs/g1");
    let store = crate::rdf_store_service::open_graph_store(&graph_dir).expect("open a store");
    crate::cell_durability::sparql_update_for_test(&store, INSERT_ONE_QUAD).expect("a quad");

    let selection = PlaneSelection::ObjectCheckpointOnly(plane(&root, 1));
    assert_eq!(selection.kind(), PlaneKind::Object);
    assert_eq!(selection, selection.clone());
    assert_eq!(
        selection.hydrate_and_replay(&profile).unwrap().mode,
        HydrateMode::WarmProfile
    );
    let handle: Box<dyn DurablePlane> = selection.plane();
    let document = profile.join("graphs/g1/documents/doc-1/document.json");
    let records = [JournalRecord::FilePut {
        path: &document,
        bytes: b"x",
    }];
    assert_eq!(handle.journal(&records), Ok(None));
    assert_eq!(
        crate::app_runtime::async_runtime::block_on(handle.durable(JournalSeq(1))),
        DurableAck::NoJournal
    );
    handle.ingest_barrier(None, None).unwrap();
    let snapshot = profile.join("graphs/g1/documents/doc-1/history/snapshots/s1.json");
    assert_eq!(handle.fetch_cold(&snapshot), Ok(ColdFetch::Resident));
    handle.materialize(&profile.join("graphs")).unwrap();

    let epoch_after_writes = crate::cell_durability::current_write_epoch();
    let (outcome, attempt) = selection
        .final_checkpoint(&profile, FlushTrigger::FinalShutdown)
        .expect("final checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert_eq!(outcome.sequence, 1);
    assert!(outcome.stores_backed_up >= 1);
    assert!(crate::cell_durability::durably_resolved_epoch() >= epoch_after_writes);
    crate::rdf_store_service::evict_graph_store(&graph_dir).expect("evict");
    drop(store);

    let woken = PlaneSelection::ObjectCheckpointOnly(plane(&root, 2));
    let hydrated = root.join("hydrated");
    let outcome = woken.hydrate_and_replay(&hydrated).expect("wake");
    assert_eq!(outcome.mode, HydrateMode::Restored);
    assert!(outcome.hydrated_bytes.unwrap_or(0) > 0);
    woken
        .plane()
        .materialize(&hydrated)
        .expect("fetch the cold files");
    assert_eq!(
        files_outside_stores(&hydrated),
        files_outside_stores(&profile)
    );
    let restored =
        oxigraph::store::Store::open_read_only(hydrated.join("graphs/g1/store.oxigraph"))
            .expect("open the hydrated store");
    assert_eq!(restored.len().expect("quad count"), 1);
}

// ------------------------------------------------------------ configuration

/// The configuration comes from the documented variables: a missing one
/// names itself, a remote pointer needs the epoch and holder its Durable
/// Object minted, plain HTTP only to loopback, no credentials in URLs, and
/// tokens never print.
#[test]
fn config_comes_from_documented_variables() {
    let error = ObjectPlaneConfig::from_lookup(|_| None).unwrap_err();
    assert!(error.contains(OBJECT_STORE_ENV), "{error}");
    let error =
        ObjectPlaneConfig::from_lookup(lookup(&[(OBJECT_STORE_ENV, "/srv/objects")])).unwrap_err();
    assert!(error.contains(POINTER_ENV), "{error}");

    let local = ObjectPlaneConfig::from_lookup(lookup(&[
        (OBJECT_STORE_ENV, "/srv/objects"),
        (POINTER_ENV, "file:///srv/pointer.json"),
        ("GARDEN_CELL_GRAPH_ID", "g1"),
    ]))
    .unwrap();
    assert_eq!(local.store, Endpoint::Local(PathBuf::from("/srv/objects")));
    assert_eq!(
        local.pointer,
        Endpoint::Local(PathBuf::from("/srv/pointer.json"))
    );
    assert!(local.epoch > 0);
    assert!(local.holder.starts_with("pid-"));
    assert_eq!(local.graph.generation, 0);

    let remote = [
        (
            OBJECT_STORE_ENV,
            "https://objects.example/o/owner/g/g1/gen-1/",
        ),
        (POINTER_ENV, "https://graphs.example/g1/pointer"),
        ("GARDEN_CELL_GRAPH_ID", "g1"),
        ("GARDEN_CELL_OWNER", "owner-1"),
        ("GARDEN_CELL_GRAPH_GENERATION", "1"),
        (OBJECT_TOKEN_ENV, "secret-capability"),
    ];
    let error = ObjectPlaneConfig::from_lookup(lookup(&remote)).unwrap_err();
    assert!(error.contains(EPOCH_ENV), "{error}");
    let mut complete = remote.to_vec();
    complete.push((EPOCH_ENV, "12"));
    complete.push((HOLDER_ENV, "container-a"));
    let config = ObjectPlaneConfig::from_lookup(lookup(&complete)).unwrap();
    assert_eq!(
        config.store,
        Endpoint::Http("https://objects.example/o/owner/g/g1/gen-1".into())
    );
    assert_eq!(config.pointer_token.as_deref(), Some("secret-capability"));
    assert_eq!((config.epoch, config.holder.as_str()), (12, "container-a"));
    assert_eq!(
        config.graph,
        GraphBinding {
            owner: "owner-1".into(),
            graph_id: "g1".into(),
            generation: 1
        }
    );
    let printed = format!("{:?}", ObjectPlane::from_config(config).unwrap());
    assert!(!printed.contains("secret-capability"), "{printed}");

    for (value, needle) in [
        ("http://objects.example/x", "loopback"),
        ("https://user:pw@objects.example/x", "credentials"),
        ("https://objects.example/x?token=1", "query"),
        ("relative/objects", "absolute"),
        ("file://relative", "absolute"),
    ] {
        let error = ObjectPlaneConfig::from_lookup(lookup(&[
            (OBJECT_STORE_ENV, value),
            (POINTER_ENV, "/srv/pointer.json"),
            ("GARDEN_CELL_GRAPH_ID", "g1"),
        ]))
        .unwrap_err();
        assert!(error.contains(needle), "{value}: {error}");
    }
    let loopback = ObjectPlaneConfig::from_lookup(lookup(&[
        (OBJECT_STORE_ENV, "http://127.0.0.1:9000/objects"),
        (POINTER_ENV, "/srv/pointer.json"),
        ("GARDEN_CELL_GRAPH_ID", "g1"),
    ]));
    assert!(loopback.is_ok());
    let error = ObjectPlaneConfig::from_lookup(lookup(&[
        (OBJECT_STORE_ENV, "/srv/objects"),
        (POINTER_ENV, "/srv/pointer.json"),
        ("GARDEN_CELL_GRAPH_ID", "g1"),
        (EPOCH_ENV, "0"),
    ]))
    .unwrap_err();
    assert!(error.contains(EPOCH_ENV), "{error}");
}

// ------------------------------------------------------ the reference route

/// The two HTTP protocols of `docs/object-plane.md`, served over a real
/// directory store and a real pointer file on a loopback port: the
/// executable form of what the Worker route and the graph's Durable Object
/// answer.
mod route {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::body::Bytes;
    use axum::extract::{Path as RoutePath, Query, State};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};

    use super::super::pointer::{
        CheckpointPointer, CheckpointsAnswer, CommitError, CommitRequest, FilePointer,
        PointerAnswer, RefusalAnswer,
    };
    use super::super::store::{ByteRange, DirObjectStore, ObjectStore, PutOutcome};

    #[derive(Clone)]
    struct RouteState {
        objects: Arc<DirObjectStore>,
        pointer: Arc<FilePointer>,
        token: Arc<String>,
    }

    pub struct ReferenceRoute {
        pub objects_url: String,
        pub pointer_url: String,
        runtime: Option<tokio::runtime::Runtime>,
    }

    impl ReferenceRoute {
        pub fn start(objects: Arc<DirObjectStore>, pointer: Arc<FilePointer>, token: &str) -> Self {
            let state = RouteState {
                objects,
                pointer,
                token: Arc::new(token.to_string()),
            };
            let app = Router::new()
                .route(
                    "/objects/{*key}",
                    get(get_object)
                        .head(head_object)
                        .put(put_object)
                        .delete(delete_object),
                )
                .route("/pointer", get(read_pointer))
                .route("/pointer/commit", post(commit))
                .route("/pointer/checkpoints", get(checkpoints))
                .layer(axum::extract::DefaultBodyLimit::disable())
                .with_state(state);
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("route runtime");
            let listener = runtime
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
                .expect("bind the route");
            let address = listener.local_addr().expect("route address");
            runtime.spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            Self {
                objects_url: format!("http://{address}/objects"),
                pointer_url: format!("http://{address}/pointer"),
                runtime: Some(runtime),
            }
        }
    }

    impl Drop for ReferenceRoute {
        fn drop(&mut self) {
            if let Some(runtime) = self.runtime.take() {
                runtime.shutdown_background();
            }
        }
    }

    fn authorized(state: &RouteState, headers: &HeaderMap) -> bool {
        let expected = format!("Bearer {}", state.token);
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            == Some(expected.as_str())
    }

    fn parse_range(value: &str) -> Option<ByteRange> {
        let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
        let start: u64 = start.parse().ok()?;
        let end: u64 = end.parse().ok()?;
        (end >= start).then(|| ByteRange {
            offset: start,
            len: end - start + 1,
        })
    }

    async fn get_object(
        State(state): State<RouteState>,
        RoutePath(key): RoutePath<String>,
        Query(query): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Response {
        if !authorized(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        if key == "_list" {
            let limit = query
                .get("limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(1000);
            let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
            let cursor = query.get("cursor").map(String::as_str);
            return match state.objects.list(prefix, cursor, limit) {
                Ok(page) => Json(page).into_response(),
                Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
            };
        }
        let range = headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_range);
        match state.objects.get(&key, range, u64::MAX) {
            Ok(Some(bytes)) if range.is_some() => {
                (StatusCode::PARTIAL_CONTENT, bytes).into_response()
            }
            Ok(Some(bytes)) => (StatusCode::OK, bytes).into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(error) if range.is_some() => {
                (StatusCode::RANGE_NOT_SATISFIABLE, error).into_response()
            }
            Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
        }
    }

    async fn head_object(
        State(state): State<RouteState>,
        RoutePath(key): RoutePath<String>,
        headers: HeaderMap,
    ) -> Response {
        if !authorized(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        match state.objects.head(&key) {
            Ok(Some(info)) => (
                StatusCode::OK,
                [
                    ("x-object-size", info.size.to_string()),
                    ("x-uploaded-ms", info.uploaded_ms.to_string()),
                ],
            )
                .into_response(),
            Ok(None) => StatusCode::NOT_FOUND.into_response(),
            Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
        }
    }

    async fn put_object(
        State(state): State<RouteState>,
        RoutePath(key): RoutePath<String>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        if !authorized(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let if_none_match = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok());
        if if_none_match != Some("*") {
            return (
                StatusCode::PRECONDITION_REQUIRED,
                "If-None-Match: * is required",
            )
                .into_response();
        }
        match state.objects.put_if_absent(&key, &body) {
            Ok(PutOutcome::Created) => StatusCode::CREATED.into_response(),
            Ok(PutOutcome::Exists) => StatusCode::PRECONDITION_FAILED.into_response(),
            Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
        }
    }

    async fn delete_object(
        State(state): State<RouteState>,
        RoutePath(key): RoutePath<String>,
        headers: HeaderMap,
    ) -> Response {
        if !authorized(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        match state.objects.delete(&key) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(error) => (StatusCode::BAD_REQUEST, error).into_response(),
        }
    }

    async fn read_pointer(State(state): State<RouteState>, headers: HeaderMap) -> Response {
        if !authorized(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        match state.pointer.read() {
            Ok(pointer) => Json(PointerAnswer { pointer }).into_response(),
            Err(error) => (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
        }
    }

    async fn commit(
        State(state): State<RouteState>,
        headers: HeaderMap,
        Json(request): Json<CommitRequest>,
    ) -> Response {
        if !authorized(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        match state.pointer.commit(&request) {
            Ok(pointer) => Json(PointerAnswer {
                pointer: Some(pointer),
            })
            .into_response(),
            Err(CommitError::Refused { reason, current }) => (
                StatusCode::CONFLICT,
                Json(RefusalAnswer {
                    refused: reason,
                    pointer: current,
                }),
            )
                .into_response(),
            Err(CommitError::Unavailable(message)) => {
                (StatusCode::SERVICE_UNAVAILABLE, message).into_response()
            }
        }
    }

    async fn checkpoints(
        State(state): State<RouteState>,
        headers: HeaderMap,
        Query(query): Query<HashMap<String, String>>,
    ) -> Response {
        if !authorized(&state, &headers) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let limit = query
            .get("limit")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(64);
        match state.pointer.recent(limit) {
            Ok(checkpoints) => Json(CheckpointsAnswer { checkpoints }).into_response(),
            Err(error) => (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
        }
    }
}

/// Process-local files (the loopback manifest with the master token minted for its process,
/// the audit log, a service's supervisor record) and local secrets never reach an object
/// checkpoint; a checkpoint written before the classification existed that holds them is
/// hydrated without them, so a fresh process writes its own.
#[test]
fn classes_process_local_files_and_secrets_stay_off_the_object_store() {
    let _serial = serial();
    let root = Root::new("classes");
    let profile = root.join("profile");
    seed_profile(&profile);
    let token = "token-minted-for-one-process-6f1e";
    write(
        &profile.join("loopback.json"),
        format!("{{\"token\":\"{token}\",\"pid\":1}}").as_bytes(),
    );
    write(&profile.join("loopback-audit.jsonl"), b"{\"event\":1}\n");
    write(
        &profile.join("services/chat.supervisor.json"),
        b"{\"pid\":7}",
    );
    write(
        &profile.join("provider-keys.json"),
        b"{\"keys\":{\"x\":\"sk-1\"}}",
    );
    write(&profile.join("services.env"), b"OPENROUTER_API_KEY=sk-2\n");

    let writer = plane(&root, 7);
    writer.hydrate(&profile).expect("first boot");
    let (_, attempt) = checkpoint(&writer, &profile).expect("checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let manifest = committed_manifest(&root);
    for rel in [
        "loopback.json",
        "loopback-audit.jsonl",
        "services/chat.supervisor.json",
        "provider-keys.json",
        "services.env",
    ] {
        assert!(
            manifest.entry(rel).is_none(),
            "{rel} reached the checkpoint"
        );
    }
    assert!(manifest
        .entry("graphs/g1/documents/doc-1/document.json")
        .is_some());

    // An older checkpoint that holds a process-local file and a secret: a manifest naming the
    // bytes of a real pack member under those names.
    let mut legacy = manifest.clone();
    let donor = legacy
        .entry("graphs/g1/documents/doc-1/document.json")
        .expect("a pack member")
        .clone();
    for rel in ["loopback.json", "provider-keys.json"] {
        let mut entry = donor.clone();
        entry.path = rel.to_string();
        legacy.files.push(entry);
    }
    legacy.files.sort_by(|a, b| a.path.cmp(&b.path));
    let hydrated = root.join("hydrated");
    super::hydrate::write_tree(&dir_store(&root), &legacy, &hydrated, |_| true)
        .expect("hydrate the older checkpoint");
    assert!(!hydrated.join("loopback.json").exists());
    assert!(!hydrated.join("provider-keys.json").exists());
    assert_eq!(
        fs::read(hydrated.join("graphs/g1/documents/doc-1/document.json")).unwrap(),
        b"{\"doc\":1}"
    );
}

/// A selected run in an old pack may begin at a nonzero offset. Multiple
/// adjacent members of either encoding can share a GET. The unrequested
/// bytes in the middle must stay absent and every decoded file is checked.
#[test]
fn transport_hydrate_shared_ranges_verify_members_and_skip_gaps() {
    let root = Root::new("shared-ranges");
    let store = dir_store(&root);
    let mut builder = pack::PackBuilder::with_capacity(32_000);
    let mut files = vec![];
    let mut expected = Vec::new();
    for i in 0..35 {
        if i == 0 || i == 18 || i == 34 {
            builder.push_stored(usize::MAX, &[0; 8192], Encoding::Raw);
            continue;
        }
        let bytes = if i % 2 == 0 {
            noise(i as u64, 61)
        } else {
            vec![i as u8; 4096]
        };
        builder.push_raw(files.len(), &bytes, true).unwrap();
        files.push(FileEntry {
            path: format!("files/member{i}"),
            size: bytes.len() as u64,
            b3: hash_hex(&bytes),
            mtime_ns: 0,
            class: FileClass::Hot,
            loc: Location::Empty,
        });
        expected.push(bytes);
    }
    let built = builder.finish();
    let key = pack_key(&built.b3);
    let packs = [PackRecord {
        b3: built.b3,
        size: built.bytes.len() as u64,
        class: FileClass::Hot,
    }];
    let mut target = None;
    for (i, slice) in built.slices {
        if i != usize::MAX {
            if i == 3 {
                assert_eq!(slice.encoding, Encoding::Raw);
                target = Some(slice.offset as usize);
            }
            files[i].loc = Location::Pack(slice);
        }
    }
    store.put_if_absent(&key, &built.bytes).unwrap();
    let selected: Vec<_> = files.iter().rev().collect();
    let dest = root.join("destination");
    let report =
        hydrate::write_entries(&store, &packs, &selected, &dest, hydrate::Fetch::Cold).unwrap();
    assert_eq!((report.objects, report.files), (2, 32));
    for (file, bytes) in files.iter().zip(&expected) {
        assert_eq!(fs::read(dest.join(&file.path)).unwrap(), *bytes);
    }
    assert!(!dest.join("files/member18").exists());

    // Corrupt a single interior member. No file at its final path.
    let mut wrong = built.bytes;
    wrong[target.unwrap()] ^= 1;
    fs::write(store.path(&key).unwrap(), wrong).unwrap();
    let second = root.join("altered");
    let error = hydrate::write_entries(&store, &packs, &selected, &second, hydrate::Fetch::Cold)
        .unwrap_err();
    assert!(error.contains(&files[3].path), "{error}");
    assert!(!second.join(&files[3].path).exists());
    // A short response or missing pack cannot serve as a partial success.
    fs::write(store.path(&key).unwrap(), [0; 32]).unwrap();
    assert!(
        hydrate::write_entries(&store, &packs, &selected, &second, hydrate::Fetch::Cold).is_err()
    );
    store.delete(&key).unwrap();
    assert!(
        hydrate::write_entries(&store, &packs, &selected, &second, hydrate::Fetch::Cold).is_err()
    );
}

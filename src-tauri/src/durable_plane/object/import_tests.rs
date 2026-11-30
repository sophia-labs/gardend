//! `import-object`'s tests. Real directories, a real Oxigraph (RocksDB) store,
//! the real directory object store and pointer file, the real hydrate; nothing
//! is mocked. The profiles are synthetic (made up here); the process-level
//! test with profiles a real gardend wrote is `tests/import_object.rs`.
//!
//! `cargo test --lib durable_plane::object::import::` runs this file alone.

use std::path::{Path, PathBuf};

use oxigraph::model::{GraphName, Literal, NamedNode, Quad};

use super::*;
use crate::durable_plane::object::manifest::Location;
use crate::durable_plane::object::pointer::{CheckpointPointer, FilePointer};
use crate::durable_plane::object::store::DirObjectStore;

// ------------------------------------------------------------------ helpers

struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "garden-import-object-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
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

const GRAPH: &str = "g1";
const STORE: &str = "graphs/g1/store.oxigraph";

fn binding() -> GraphBinding {
    GraphBinding {
        owner: "user:owner-made-up".into(),
        graph_id: GRAPH.into(),
        generation: 3,
    }
}

fn node(iri: &str) -> NamedNode {
    NamedNode::new_unchecked(iri)
}

/// A real RocksDB store: two documents in two named graphs, one title, one
/// default-graph quad.
fn rdf_store(dir: &Path) {
    let store = oxigraph::store::Store::open(dir).expect("open a store");
    let quads = [
        Quad::new(
            node("urn:made-up:doc:1"),
            node(RDF_TYPE),
            node(TIPTAP_DOCUMENT),
            node("urn:made-up:graph:1"),
        ),
        Quad::new(
            node("urn:made-up:doc:1"),
            node("urn:made-up:p:title"),
            Literal::new_simple_literal("One"),
            node("urn:made-up:graph:1"),
        ),
        Quad::new(
            node("urn:made-up:doc:2"),
            node(RDF_TYPE),
            node(TIPTAP_DOCUMENT),
            node("urn:made-up:graph:2"),
        ),
        Quad::new(
            node("urn:made-up:x"),
            node("urn:made-up:y"),
            node("urn:made-up:z"),
            GraphName::DefaultGraph,
        ),
    ];
    for quad in &quads {
        store.insert(quad).expect("insert a quad");
    }
    store.flush().expect("flush the store");
}

/// A cell's profile as Sirin's backup staged it: the profile files plus the
/// staging's own `manifest.json` and `manifest.json.sha256` at the root.
fn sirin_profile(root: &Root, label: &str) -> PathBuf {
    let profile = root.join(label);
    write(
        &profile.join("graphs/g1/graph.json"),
        br#"{"graphId":"g1","title":"made up"}"#,
    );
    write(
        &profile.join("graphs/g1/documents/d1/document.json"),
        br#"{"id":"d1","title":"One"}"#,
    );
    write(
        &profile.join("graphs/g1/documents/d2/document.json"),
        br#"{"id":"d2","title":"Two"}"#,
    );
    // Large enough to be cut into content-defined chunks.
    write(
        &profile.join("graphs/g1/ydocs/documents/d1/update-v1.bin"),
        &noise(1, 3 * 1024 * 1024 + 17),
    );
    write(
        &profile.join("graphs/g1/emporium/applied/000000000000.json"),
        b"{}",
    );
    write(&profile.join("graphs/g1/empty-made-up.txt"), b"");
    write(&profile.join("profile.json"), br#"{"made":"up"}"#);
    write(&profile.join("worklog/crdt-operations.jsonl"), b"");
    // Process-local: the dead process's port and master token.
    write(
        &profile.join("loopback.json"),
        br#"{"port":1,"token":"made-up"}"#,
    );
    write(&profile.join(".graph-staging/locks/g1.lock"), b"");
    // A local secret.
    write(&profile.join("provider-keys.json"), br#"{"made":"up"}"#);
    // The backup staging's own files.
    write(&profile.join("manifest.json"), br#"{"manifestVersion":1}"#);
    write(&profile.join("manifest.json.sha256"), b"00\n");
    rdf_store(&profile.join(STORE));
    profile
}

fn spec(root: &Root, profile: &Path) -> ImportSpec {
    ImportSpec {
        profile: profile.to_path_buf(),
        store: Endpoint::Local(root.join("cloud/objects")),
        store_token: None,
        pointer: Endpoint::Local(root.join("cloud/pointer.json")),
        pointer_token: None,
        graph: binding(),
        epoch: 1,
        holder: "move-import".into(),
        created_ms: None,
        work: root.join("work"),
        verify: true,
        keep_work: false,
        exclude_root: vec!["manifest.json".into(), "manifest.json.sha256".into()],
        allow_extra_graphs: false,
        layout: Layout::default(),
    }
}

fn object_files(dir: &Path) -> usize {
    fn walk(dir: &Path, count: &mut usize) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, count);
            } else if !entry.file_name().to_string_lossy().starts_with('.') {
                *count += 1;
            }
        }
    }
    let mut count = 0;
    walk(dir, &mut count);
    count
}

fn committed_manifest(root: &Root) -> Manifest {
    let pointer = FilePointer::new(root.join("cloud/pointer.json"));
    let record = pointer.read().unwrap().expect("a committed checkpoint");
    let store = DirObjectStore::new(root.join("cloud/objects"));
    fetch_manifest(&store, &record, &binding()).expect("the committed manifest")
}

// -------------------------------------------------------------------- tests

/// The whole promise: checkpoint 1 with watermark 0 that hydrates (as a cell's
/// boot does) to the same files, document records and quads, with the
/// process-local files, the secret and the staging's own files left out, and
/// the source never written.
#[test]
fn import_a_profile_round_trips_files_documents_and_quads() {
    let _serial = serial();
    let root = Root::new("round-trip");
    let profile = sirin_profile(&root, "restore");
    let before = tree(&profile).unwrap();

    let report = import_profile(&spec(&root, &profile)).expect("import");

    assert_eq!(report.outcome, Outcome::Imported);
    assert!(report.verified);
    assert_eq!(report.hydrated.as_ref(), Some(&report.source));
    assert_eq!(report.pointer.seq, IMPORT_SEQ);
    assert_eq!(report.pointer.epoch, 1);
    assert_eq!(report.pointer.journal_watermark, Some(IMPORT_WATERMARK));
    assert_eq!(
        report.left_out.excluded_root,
        vec![
            "manifest.json".to_string(),
            "manifest.json.sha256".to_string()
        ]
    );
    assert_eq!(report.left_out.process_local_files, 2);
    assert_eq!(report.left_out.local_secret_files, 1);
    assert_eq!(report.source.document_records, 2);
    assert_eq!(report.source.ydoc_sidecars, 1);
    assert_eq!(report.source.graphs, 1);

    let store = report
        .source
        .stores
        .iter()
        .find(|store| store.path == STORE)
        .expect("the graph's store is counted");
    assert_eq!(store.quads, 4);
    assert_eq!(store.default_graph_quads, 1);
    assert_eq!(store.named_graph_quads, 3);
    assert_eq!(store.named_graphs, 2);
    assert_eq!(store.documents, 2);
    assert_eq!(store.distinct_subjects, 2);
    assert_eq!(store.distinct_predicates, 2);

    let manifest = committed_manifest(&root);
    assert_eq!(manifest.seq, IMPORT_SEQ);
    assert!(manifest.parent.is_none());
    assert_eq!(manifest.journal_watermark, Some(IMPORT_WATERMARK));
    assert_eq!(manifest.graph, binding());
    for left_out in [
        "loopback.json",
        "provider-keys.json",
        "manifest.json",
        "manifest.json.sha256",
        ".graph-staging/locks/g1.lock",
    ] {
        assert!(
            manifest.entry(left_out).is_none(),
            "{left_out} was uploaded"
        );
    }
    assert!(manifest.stores.iter().any(|record| record.path == STORE));
    assert!(matches!(
        manifest
            .entry("graphs/g1/ydocs/documents/d1/update-v1.bin")
            .map(|entry| &entry.loc),
        Some(Location::Chunks(_))
    ));
    assert!(matches!(
        manifest
            .entry("graphs/g1/empty-made-up.txt")
            .map(|entry| &entry.loc),
        Some(Location::Empty)
    ));

    // The source was read, never written; the run's scratch is gone.
    assert_eq!(tree(&profile).unwrap(), before);
    assert_eq!(
        fs::read_dir(root.join("work")).unwrap().count(),
        0,
        "the import's scratch was left behind"
    );

    // A cell with a newer epoch hydrates the same thing on its own.
    let fresh = root.join("cell-disk/profile");
    let record = hydrate_checkpoint(
        &Endpoint::Local(root.join("cloud/objects")),
        None,
        &Endpoint::Local(root.join("cloud/pointer.json")),
        None,
        &binding(),
        &fresh,
        &root.join("cell-disk/state"),
    )
    .expect("hydrate as a cell");
    assert_eq!(record, report.pointer);
    assert_eq!(
        profile_stats(&fresh, None, &root.join("scratch")).unwrap(),
        report.source
    );
}

/// Run twice: the second run is `already-imported` and stores nothing new. A
/// different profile, or another graph, onto that pointer is refused.
#[test]
fn import_is_idempotent_and_refuses_to_replace_a_checkpoint() {
    let _serial = serial();
    let root = Root::new("idempotent");
    let profile = sirin_profile(&root, "restore");
    let first = import_profile(&spec(&root, &profile)).expect("first import");
    let objects = object_files(&root.join("cloud/objects"));

    let second = import_profile(&spec(&root, &profile)).expect("second import");
    assert_eq!(second.outcome, Outcome::AlreadyImported);
    assert_eq!(second.pointer, first.pointer);
    assert!(second.verified);
    assert_eq!(object_files(&root.join("cloud/objects")), objects);

    // The same graph with other content: refused, nothing changes.
    write(
        &profile.join("graphs/g1/documents/d1/document.json"),
        br#"{"id":"d1","title":"Changed"}"#,
    );
    let refused = import_profile(&spec(&root, &profile)).expect_err("another content");
    assert_eq!(refused.code(), exit::OCCUPIED, "{refused}");
    // Another graph binding: refused too.
    let mut other = spec(&root, &sirin_profile(&root, "restore-2"));
    other.graph.generation = 4;
    let refused = import_profile(&other).expect_err("another generation");
    assert_eq!(refused.code(), exit::OCCUPIED, "{refused}");
    let pointer = FilePointer::new(root.join("cloud/pointer.json"));
    assert_eq!(pointer.read().unwrap(), Some(first.pointer));
}

/// An authority that already admitted a newer epoch refuses the import's.
#[test]
fn import_refused_by_a_newer_epoch_exits_4() {
    let _serial = serial();
    let root = Root::new("epoch");
    let profile = sirin_profile(&root, "restore");
    FilePointer::new(root.join("cloud/pointer.json"))
        .claim(5, "a-cell")
        .unwrap();
    let refused = import_profile(&spec(&root, &profile)).expect_err("epoch 1 < 5");
    assert_eq!(refused.code(), exit::EPOCH, "{refused}");
    assert!(FilePointer::new(root.join("cloud/pointer.json"))
        .read()
        .unwrap()
        .is_none());
}

/// A profile is one graph's: no graph folder, or several, is refused before
/// anything is uploaded (unless several are asked for).
#[test]
fn import_refuses_a_profile_that_is_not_the_graphs() {
    let _serial = serial();
    let root = Root::new("not-one-graph");
    let profile = sirin_profile(&root, "restore");

    let mut wrong = spec(&root, &profile);
    wrong.graph.graph_id = "not-here".into();
    let refused = import_profile(&wrong).expect_err("no such graph");
    assert_eq!(refused.code(), exit::USAGE, "{refused}");

    write(&profile.join("graphs/other/graph.json"), b"{}");
    let refused = import_profile(&spec(&root, &profile)).expect_err("two graphs");
    assert_eq!(refused.code(), exit::USAGE, "{refused}");
    assert_eq!(object_files(&root.join("cloud/objects")), 0);

    let mut both = spec(&root, &profile);
    both.allow_extra_graphs = true;
    let report = import_profile(&both).expect("both graphs, when asked");
    assert_eq!(report.source.graphs, 2);
    assert!(report.verified);

    let mut inside = spec(&root, &profile);
    inside.work = profile.join("work");
    assert_eq!(
        import_profile(&inside).expect_err("work inside").code(),
        exit::USAGE
    );
}

/// `verify` hydrates what the pointer names and compares it with the report;
/// a damaged object fails the hydrate, and a report that does not match is
/// named mismatch by mismatch.
#[test]
fn verify_checks_the_stored_checkpoint_against_the_report() {
    let _serial = serial();
    let root = Root::new("verify");
    let profile = sirin_profile(&root, "restore");
    let mut no_verify = spec(&root, &profile);
    no_verify.verify = false;
    let report = import_profile(&no_verify).expect("import");
    assert!(!report.verified);
    assert!(report.hydrated.is_none());

    let verify = |expect: ProfileStats| VerifySpec {
        store: Endpoint::Local(root.join("cloud/objects")),
        store_token: None,
        pointer: Endpoint::Local(root.join("cloud/pointer.json")),
        pointer_token: None,
        graph: binding(),
        work: root.join("verify-work"),
        keep_work: false,
        expect: Some(expect),
        expect_manifest_b3: Some(report.pointer.manifest_b3.clone()),
    };
    let ok = verify_checkpoint(&verify(report.source.clone())).expect("verify");
    assert!(ok.ok, "{:?}", ok.mismatches);
    assert_eq!(ok.hydrated, report.source);

    let mut wrong = report.source.clone();
    wrong.document_records += 1;
    wrong.stores[0].quads += 1;
    let mismatch = verify_checkpoint(&verify(wrong)).expect("verify runs");
    assert!(!mismatch.ok);
    assert_eq!(mismatch.mismatches.len(), 2, "{:?}", mismatch.mismatches);

    // Damage the largest object, keeping its size: the hydrate refuses it.
    let mut largest: Option<(u64, PathBuf)> = None;
    let mut stack = vec![root.join("cloud/objects")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let size = entry.metadata().unwrap().len();
                if largest.as_ref().map_or(true, |(best, _)| size > *best) {
                    largest = Some((size, path));
                }
            }
        }
    }
    let (_, path) = largest.expect("an object");
    let mut bytes = fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    let damaged = verify_checkpoint(&verify(report.source.clone())).expect_err("damaged");
    assert_eq!(damaged.code(), exit::VERIFY, "{damaged}");
}

/// The command line: usage errors exit 2, `--help` 0, a full run writes the
/// report it prints.
#[test]
fn cli_runs_and_reports() {
    let _serial = serial();
    let root = Root::new("cli");
    let profile = sirin_profile(&root, "restore");
    let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();

    assert_eq!(run(&args(&[])), exit::USAGE);
    assert_eq!(run(&args(&["--bogus"])), exit::USAGE);
    assert_eq!(run(&args(&["--help"])), exit::OK);
    assert_eq!(run(&args(&["--profile", "relative/path"])), exit::USAGE);

    let report_path = root.join("out/report.json");
    let objects = root.join("cloud/objects");
    let pointer = root.join("cloud/pointer.json");
    let work = root.join("work");
    let full = args(&[
        "--profile",
        profile.to_str().unwrap(),
        "--objects",
        objects.to_str().unwrap(),
        "--pointer",
        pointer.to_str().unwrap(),
        "--graph-id",
        GRAPH,
        "--owner",
        "user:owner-made-up",
        "--generation",
        "3",
        "--epoch",
        "1",
        "--holder",
        "move-import",
        "--work",
        work.to_str().unwrap(),
        "--report",
        report_path.to_str().unwrap(),
        "--exclude-root",
        "manifest.json",
        "--exclude-root=manifest.json.sha256",
    ]);
    assert_eq!(run(&full), exit::OK);
    let report: ImportReport =
        serde_json::from_slice(&fs::read(&report_path).unwrap()).expect("a report");
    assert_eq!(report.schema, REPORT_SCHEMA);
    assert_eq!(report.outcome, Outcome::Imported);
    assert!(report.verified);
    // The pointer record travels in the pointer protocol's own spelling.
    let raw: serde_json::Value = serde_json::from_slice(&fs::read(&report_path).unwrap()).unwrap();
    assert!(raw["pointer"]["manifest_b3"].is_string());
    assert_eq!(raw["pointer"]["journal_watermark"], 0);
    assert_eq!(raw["outcome"], "imported");

    // Again: already imported, exit 0.
    assert_eq!(run(&full), exit::OK);
    let again: ImportReport = serde_json::from_slice(&fs::read(&report_path).unwrap()).unwrap();
    assert_eq!(again.outcome, Outcome::AlreadyImported);

    let verify = args(&[
        "verify",
        "--objects",
        objects.to_str().unwrap(),
        "--pointer",
        pointer.to_str().unwrap(),
        "--graph-id",
        GRAPH,
        "--owner",
        "user:owner-made-up",
        "--generation",
        "3",
        "--work",
        work.to_str().unwrap(),
        "--expect",
        report_path.to_str().unwrap(),
    ]);
    assert_eq!(run(&verify), exit::OK);
    // The wrong generation: the manifest is bound to another graph.
    let mut wrong = verify.clone();
    let at = wrong.iter().position(|arg| arg == "3").unwrap();
    wrong[at] = "9".into();
    assert_eq!(run(&wrong), exit::VERIFY);
}

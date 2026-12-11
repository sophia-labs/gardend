//! The tests of `cell_durability` that reach the engine above it (a create-once admission, the
//! graph persistence lease, a same-id graph publication, the Emporium write gate), each driving a
//! real flush and hydrate. They moved here from `cell_durability::tests` when the store became
//! its own crate (S4); their path keeps `cell_durability` for the filters that select by it.
//! Only `pub` items of `cell_durability` are named, so the module reads the same declared in the
//! store's `cell_durability.rs` (before the move) or in the engine's `cell_durability` (after).

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use oxigraph::model::{GraphNameRef, NamedNodeRef, QuadRef};

use crate::cell_durability::{
    flush, flush_forced, hydrate_detailed, install_rdf_store_enumeration_pause_for_test,
    read_current, HydrateMode,
};

// The helpers of `cell_durability::tests`, which are that module's own.

fn test_serial() -> &'static Mutex<()> {
    crate::cell_durability::durability_test_serial()
}

fn temp_dir(name: &str) -> PathBuf {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("garden-cell-durability-{name}-{suffix}"))
}

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}

/// Build a profile-ish tree (no live oxigraph stores) under `dir`.
fn seed_profile(dir: &Path) {
    write(&dir.join("metadata.turso"), b"turso-db");
    write(&dir.join("metadata.turso-wal"), b"wal");
    write(
        &dir.join("graphs/g1/documents/doc-1/document.json"),
        b"{\"doc\":1}",
    );
    write(
        &dir.join("graphs/g1/ydocs/documents/doc-1/update-v1.bin"),
        b"\x00\x01\x02",
    );
    write(
        &dir.join("graphs/g1/indexes/semantic/blocks.json"),
        b"{\"blocks\":[]}",
    );
    write(&dir.join("worklog/operation-completion.jsonl"), b"{}\n");
    write(&dir.join("jobs/jobs.turso"), b"jobs-db");
    // Things that must be skipped:
    write(&dir.join(".lock"), b"");
    write(&dir.join("models/semantic/model.onnx"), b"huge-blob");
    write(&dir.join(".document.json.tmp-123-456"), b"partial");
}

#[test]
fn create_once_admission_roundtrips_through_actual_flush_and_hydration() {
    let _serial = test_serial().lock().unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("create-once-admission-roundtrip");
    let profile = root.join("profile");
    let graph_dir = profile.join("graphs/starter");
    let durable = root.join("durable");
    let restored = root.join("restored-profile");
    fs::create_dir_all(&graph_dir).unwrap();
    crate::crdt_engine::create_once::retain_admission_for_test(&graph_dir, "page").unwrap();
    let path = crate::crdt_engine::create_once::admission_path(&graph_dir, "page").unwrap();
    let expected = fs::read(&path).unwrap();
    let outcome = flush(&profile, &durable).expect("actual file walker flush");
    assert!(outcome.published);
    let hydration = hydrate_detailed(&restored, &durable).expect("actual snapshot hydration");
    assert_eq!(hydration.mode, HydrateMode::Restored);
    let restored_graph = restored.join("graphs/starter");
    let restored_path =
        crate::crdt_engine::create_once::admission_path(&restored_graph, "page").unwrap();
    assert_eq!(fs::read(restored_path).unwrap(), expected);
    assert!(
        crate::crdt_engine::create_once::retain_admission_for_test(&restored_graph, "page")
            .is_err()
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn read_only_lease_acquire_and_drop_does_not_dirty_a_clean_store() {
    // FIX A regression (A1): a `HotWriteLease` acquire+drop with
    // no real Oxigraph mutation under it — declared read-only exactly as
    // the WS update-apply branch in crdt_engine::rooms does for a no-op
    // sync frame — must NOT dirty the store. The next flush must be a
    // genuine no-op (published: false), reviving the dirty-skip that the
    // parent fix (abf49b7) intended.
    let _serial = test_serial().lock().unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("read-only-lease-clean");
    let profile = root.join("profile");
    let durable = root.join("durable");
    let graph_id = root
        .file_name()
        .expect("temp dir name")
        .to_string_lossy()
        .into_owned();
    let graph_dir = profile.join("graphs").join(&graph_id);
    fs::create_dir_all(&graph_dir).expect("create graph dir");
    let store =
        crate::rdf_store_service::open_graph_store(&graph_dir).expect("open real graph store");

    let first = flush(&profile, &durable).expect("first real-store flush");
    assert!(first.published);
    assert_eq!(first.stores_backed_up, 1);

    let coordinator =
        crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator::default();
    let lease = coordinator
        .acquire_hot_write_blocking(&graph_id)
        .expect("acquire graph lease");
    lease.declare_rdf_read_only();
    drop(lease);

    let second = flush(&profile, &durable).expect("second real-store flush");
    assert!(
        !second.published,
        "a read-only lease drop with no real write must not dirty a clean store"
    );
    assert_eq!(second.stores_backed_up, 0);
    assert!(!durable.join("snap-000002").exists());

    crate::rdf_store_service::evict_graph_store(&graph_dir).expect("evict graph store");
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn direct_store_write_under_a_default_lease_still_dirties_the_store() {
    // FIX A regression (A2, the safety direction): a real Oxigraph
    // mutation performed directly against `&Store` — the shape of a
    // low-level materializer that "intentionally accepts only &Store"
    // (Emporium reconcile/memory_applier/etc. — out of scope to touch
    // here) and so never calls the narrow `mark_rdf_store_written` hook
    // itself — must still be caught. The enclosing lease is NOT declared
    // read-only (the default, conservative case), so its Drop must still
    // mark the graph's stores dirty via the coarse per-graph fallback,
    // and the next flush must publish.
    let _serial = test_serial().lock().unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("coarse-lease-dirty");
    let profile = root.join("profile");
    let durable = root.join("durable");
    let graph_id = root
        .file_name()
        .expect("temp dir name")
        .to_string_lossy()
        .into_owned();
    let graph_dir = profile.join("graphs").join(&graph_id);
    fs::create_dir_all(&graph_dir).expect("create graph dir");
    let store =
        crate::rdf_store_service::open_graph_store(&graph_dir).expect("open real graph store");

    let first = flush(&profile, &durable).expect("first real-store flush");
    assert!(first.published);

    let coordinator =
        crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator::default();
    let lease = coordinator
        .acquire_hot_write_blocking(&graph_id)
        .expect("acquire graph lease");
    store
        .insert(QuadRef::new(
            NamedNodeRef::new("http://example.com/s").unwrap(),
            NamedNodeRef::new("http://example.com/p").unwrap(),
            NamedNodeRef::new("http://example.com/o").unwrap(),
            GraphNameRef::DefaultGraph,
        ))
        .expect("write real quad directly against the store, bypassing the narrow hook");
    drop(lease);

    let second = flush_forced(&profile, &durable).expect("flush changed real store");
    assert!(
        second.published,
        "a real store mutation under a default (non-read-only) lease must still publish"
    );
    assert_eq!(second.stores_backed_up, 1);

    crate::rdf_store_service::evict_graph_store(&graph_dir).expect("evict graph store");
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn same_id_publication_waits_and_cannot_mix_old_store_with_new_manifest() {
    use crate::graph_duplicate_storage::{ExistingTargetPolicy, GraphPublicationReservation};

    let _serial = test_serial().lock().unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("same-id-publication-barrier");
    let profile = root.join("profile");
    let durable = root.join("durable");
    seed_profile(&profile);
    let target = profile.join("graphs/reused");
    write(
        &target.join("graph.json"),
        br#"{"graphId":"reused","status":"active"}"#,
    );
    let old_store = crate::rdf_store_service::open_graph_store(&target).expect("old store");
    old_store
        .insert(QuadRef::new(
            NamedNodeRef::new("http://example.com/old").unwrap(),
            NamedNodeRef::new("http://example.com/p").unwrap(),
            NamedNodeRef::new("http://example.com/o").unwrap(),
            GraphNameRef::DefaultGraph,
        ))
        .expect("insert old quad");
    let detached_old = profile.join("detached-old-incarnation");
    fs::rename(&target, &detached_old).expect("detach old graph incarnation");
    let old_store_weak = std::sync::Arc::downgrade(&old_store);
    drop(old_store);
    assert!(
        old_store_weak.upgrade().is_some(),
        "the final-path cache must retain the detached old incarnation before publication"
    );

    let publication = GraphPublicationReservation::acquire(
        &profile,
        target.clone(),
        "reused",
        ExistingTargetPolicy::Reject,
    )
    .expect("reserve replacement graph");
    let replacement_store = crate::rdf_store_service::open_graph_store(publication.stage_dir())
        .expect("replacement stage store");
    for suffix in ["new-one", "new-two"] {
        let subject = format!("http://example.com/{suffix}");
        replacement_store
            .insert(QuadRef::new(
                NamedNodeRef::new(&subject).unwrap(),
                NamedNodeRef::new("http://example.com/p").unwrap(),
                NamedNodeRef::new("http://example.com/o").unwrap(),
                GraphNameRef::DefaultGraph,
            ))
            .expect("insert replacement quad");
    }
    drop(replacement_store);
    crate::rdf_store_service::evict_graph_store(publication.stage_dir())
        .expect("evict replacement staging handle");
    write(
        &publication.stage_dir().join("graph.json"),
        br#"{"graphId":"reused","status":"active","incarnationId":"replacement"}"#,
    );

    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    install_rdf_store_enumeration_pause_for_test(reached_tx, release_rx);
    let flush_profile = profile.clone();
    let flush_durable = durable.clone();
    let flusher = std::thread::spawn(move || flush(&flush_profile, &flush_durable));
    reached_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("flush reached post-enumeration boundary");

    let (published_tx, published_rx) = std::sync::mpsc::channel();
    let publisher = std::thread::spawn(move || {
        let result = publication.publish();
        let _ = published_tx.send(result.clone());
        result
    });
    assert!(
        published_rx
            .recv_timeout(Duration::from_millis(75))
            .is_err(),
        "same-ID publication crossed the flusher's store lifecycle boundary"
    );
    assert!(
        !target.exists(),
        "replacement became visible while the old store epoch was enumerated"
    );

    release_tx.send(()).expect("release durability flush");
    let outcome = flusher
        .join()
        .expect("flush thread")
        .expect("durability flush");
    assert!(outcome.published);
    published_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("publication completed after flush")
        .expect("publish replacement");
    publisher
        .join()
        .expect("publisher thread")
        .expect("publisher result");

    let current = read_current(&durable)
        .expect("read CURRENT")
        .expect("published snapshot");
    let snap_target = durable.join(current).join("graphs/reused");
    assert!(
        !snap_target.join("graph.json").exists(),
        "snapshot mixed the replacement manifest into the old store epoch"
    );
    assert!(
        !snap_target.join("store.oxigraph").exists(),
        "snapshot resurrected the detached old store at its canonical path"
    );

    let reopened = crate::rdf_store_service::open_graph_store(&target)
        .expect("open published replacement store");
    assert_eq!(reopened.len().expect("replacement store len"), 2);
    assert!(
        old_store_weak.upgrade().is_none(),
        "publication left the detached final-path store incarnation alive"
    );
    crate::rdf_store_service::evict_graph_store(&target).expect("evict replacement");
    drop(reopened);
    let _ = fs::remove_dir_all(&root);
}

/// Finding #1 (the big one — acknowledged data loss): multiple
/// direct-Oxigraph writers (the Emporium memory applier, the
/// applied-plan journal, the memory event log, simple-projection,
/// chamber, the violation ledger, Geist's memory-care/archive
/// materializer, the graph seed service) bump NEITHER
/// `mark_rdf_store_written` NOR any writer lease (`HotWriteLease`/
/// `ExclusiveLease`), so a real,
/// acknowledged write through them was invisible to the durable flush.
///
/// Rather than patch each site (more places to miss on the next new
/// writer), `emporium::write_gate::acquire_write_gate` — the ONE gate
/// every real Emporium mutation already funnels through by its own
/// documented invariant ("taken by the MUTATING spine entry points
/// only") — is now itself the marking choke point
/// (`write_gate::WriteGateGuard::drop`). This test drives that exact
/// primitive with a real direct-on-store write matching the shape of
/// `emporium::memory_applier::run_memory_update` (SparqlEvaluator
/// straight against `&Store`, no narrow hook called), with ZERO other
/// lease/gate activity — the scenario the audit found silently lost data.
#[test]
fn write_gate_guard_drop_marks_graph_dirty_after_a_real_store_mutation() {
    let _serial = test_serial().lock().unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("write-gate-marks");
    let profile = root.join("profile");
    let durable = root.join("durable");
    let graph_id = root
        .file_name()
        .expect("temp dir name")
        .to_string_lossy()
        .into_owned();
    let graph_dir = profile.join("graphs").join(&graph_id);
    fs::create_dir_all(&graph_dir).expect("create graph dir");
    let store =
        crate::rdf_store_service::open_graph_store(&graph_dir).expect("open real graph store");

    let baseline = flush(&profile, &durable).expect("baseline flush");
    assert!(baseline.published);

    crate::app_runtime::async_runtime::block_on(async {
        let gate = crate::emporium::write_gate::acquire_write_gate(&graph_id).await;
        // Exactly the shape of `run_memory_update`/`append_violations`/etc:
        // raw SparqlEvaluator execution against `&Store`, no narrow
        // `mark_rdf_store_written` call anywhere near it — this is the
        // precise pattern the audit found unmarked.
        oxigraph::sparql::SparqlEvaluator::new()
            .parse_update(
                "INSERT DATA { <http://example.com/s> <http://example.com/p> <http://example.com/o> . }",
            )
            .expect("parse test update")
            .on_store(&store)
            .execute()
            .expect("execute real quad write, bypassing every narrow hook");
        drop(gate);
    });

    let second = flush_forced(&profile, &durable).expect("flush after write-gate mutation");
    assert!(
        second.published,
        "a real store mutation under the Emporium write-gate, with no other lease activity, \
         must still publish — this is exactly the data-loss scenario the audit found"
    );
    assert_eq!(second.stores_backed_up, 1);

    crate::rdf_store_service::evict_graph_store(&graph_dir).expect("evict graph store");
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

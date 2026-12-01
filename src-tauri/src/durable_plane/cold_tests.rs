//! The cold seam, end to end (cloud-4 `design/storage.md` section 6.3, "Cold seam"): a graph with
//! real history is checkpointed, a fresh disk hydrates it with **no cold file resident**, and every
//! history, time-travel and duplicate path must answer exactly as with everything resident; the
//! checkpoint after must carry every cold file it did not touch and drop the ones it deleted.
//!
//! Everything is real: the app's own services (history capture and read, restore points, restore,
//! duplicate), the joined plane over a directory object store, a pointer file and a file journal.
//! The tripwire variant arms the plane so that any direct read of an absent cold file (one that did
//! not come through `cold::ensure_resident`) panics.
//!
//! Groups (`cargo test --lib durable_plane::cold_tests::`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::cold;
use super::engine_tests::{block_on, journal_config, serial, Cell, Cloud, GRAPH};
use super::joined::JoinedPlane;
use super::object::layout::file_class;
use super::object::manifest::{FileClass, Manifest};
use super::object::pointer::{CheckpointPointer, FilePointer};
use super::object::store::{
    ByteRange, DirObjectStore, ListPage, ObjectInfo, ObjectStore, PutOutcome,
};
use super::object::ColdHydrate;
use super::PlaneSelection;
use crate::cell_durability::FlushAttemptOutcome;
use crate::journal::tests::FaultySink;
use crate::time_travel_types::RestorePointTrigger;

const DUPLICATE: &str = "hooks-cold-dup";

// ------------------------------------------------------------------ helpers

/// An object store that counts GETs and can be made to fail them (the object route unreachable).
struct CountingStore {
    inner: DirObjectStore,
    gets: AtomicUsize,
    ranged_gets: AtomicUsize,
    fail_gets: AtomicBool,
}

impl CountingStore {
    fn new(root: PathBuf) -> Arc<CountingStore> {
        Arc::new(CountingStore {
            inner: DirObjectStore::new(root),
            gets: AtomicUsize::new(0),
            ranged_gets: AtomicUsize::new(0),
            fail_gets: AtomicBool::new(false),
        })
    }
}

impl ObjectStore for CountingStore {
    fn put_if_absent(&self, key: &str, body: &[u8]) -> Result<PutOutcome, String> {
        self.inner.put_if_absent(key, body)
    }

    fn get(
        &self,
        key: &str,
        range: Option<ByteRange>,
        limit: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        if self.fail_gets.load(Ordering::SeqCst) {
            return Err(format!("GET {key}: the object route is unreachable (test)"));
        }
        self.gets.fetch_add(1, Ordering::SeqCst);
        if range.is_some() {
            self.ranged_gets.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.get(key, range, limit)
    }

    fn head(&self, key: &str) -> Result<Option<ObjectInfo>, String> {
        self.inner.head(key)
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        self.inner.delete(key)
    }

    fn list(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> Result<ListPage, String> {
        self.inner.list(prefix, cursor, limit)
    }

    fn describe(&self) -> String {
        format!("counting {}", self.inner.describe())
    }
}

/// `Cell::boot`, with the cold-hydrate mode chosen and the object store behind a counting hop.
fn boot(cloud: &Cloud, epoch: u64, disk: &str, cold: ColdHydrate) -> (Cell, Arc<CountingStore>) {
    cloud
        .sink
        .claim_epoch(epoch)
        .expect("admit the epoch in the journal");
    FilePointer::new(cloud.root.join("pointer.json"))
        .claim(epoch, &format!("holder-{epoch}"))
        .expect("admit the epoch in the pointer");
    let hop = FaultySink::new(cloud.sink.clone());
    let mut config = cloud.config(epoch);
    config.object.cold_hydrate = cold;
    let store = CountingStore::new(cloud.root.join("objects"));
    let plane = JoinedPlane::assemble_with_store(
        config,
        hop.clone(),
        journal_config(Duration::from_secs(30)),
        Box::new(store.clone()),
    )
    .expect("assemble");
    plane.set_reply_timeouts(Duration::from_secs(20), Duration::from_secs(60));
    let profile = cloud.disk(disk);
    let selection = PlaneSelection::Object(plane.clone());
    selection
        .hydrate_and_replay(&profile)
        .expect("hydrate and replay");
    std::env::set_var("GARDEN_PROFILE_DIR", &profile);
    let app = crate::tauri_runtime::build_mock_app_for_tests(true);
    crate::headless::register_rooms_with_plane(&selection, &app);
    (
        Cell {
            plane,
            hop,
            app,
            profile,
        },
        store,
    )
}

/// The committed checkpoint's manifest.
fn committed_manifest(cloud: &Cloud) -> Manifest {
    let record = FilePointer::new(cloud.root.join("pointer.json"))
        .read()
        .expect("read the pointer")
        .expect("a committed checkpoint");
    let graph = cloud.config(1).object.graph;
    super::object::gc::fetch_manifest(
        &DirObjectStore::new(cloud.root.join("objects")),
        &record,
        &graph,
    )
    .expect("fetch the manifest")
}

/// Cold paths of a manifest, with their content hash.
fn cold_entries(manifest: &Manifest) -> BTreeMap<String, String> {
    manifest
        .files
        .iter()
        .filter(|entry| entry.class == FileClass::Cold)
        .map(|entry| (entry.path.clone(), entry.b3.clone()))
        .collect()
}

/// Every regular file under `profile`, profile-relative.
fn files_on_disk(profile: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => walk(root, &path, out),
                Ok(kind) if kind.is_file() => {
                    let rel = path.strip_prefix(root).expect("under the profile");
                    out.insert(rel.to_string_lossy().replace('\\', "/"));
                }
                _ => {}
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(profile, profile, &mut out);
    out
}

fn graph_dir(cell: &Cell, graph: &str) -> PathBuf {
    cell.profile.join("graphs").join(graph)
}

fn history(
    cell: &Cell,
    graph: &str,
    document: &str,
) -> crate::document_history_store::LocalDocumentHistoryStore {
    crate::document_history_file_store::read_document_history_store(
        &graph_dir(cell, graph),
        graph,
        document,
    )
    .expect("read the history index")
}

/// A history payload as the app's own read path answers it, as JSON.
fn snapshot(cell: &Cell, graph: &str, document: &str, snapshot_id: &str) -> Result<Value, String> {
    crate::document_history_service::document_snapshot_for_read(
        &graph_dir(cell, graph),
        graph,
        document,
        snapshot_id,
    )
    .map(|payload| serde_json::to_value(payload).expect("payload json"))
}

fn manual_snapshot(cell: &Cell, document: &str, label: &str) -> String {
    crate::document_history_service::current_document_snapshot(
        &cell.app,
        GRAPH,
        document,
        true,
        Some(label.to_string()),
    )
    .expect("take a manual snapshot")
    .snapshot_id
}

fn restore_point(cell: &Cell, label: &str) -> String {
    let summary = crate::time_travel_service::capture_restore_point(
        &cell.app,
        GRAPH,
        RestorePointTrigger::Manual,
        Some(label.to_string()),
    )
    .expect("capture a restore point");
    summary["restorePointId"]
        .as_str()
        .or_else(|| summary["restore_point_id"].as_str())
        .unwrap_or_else(|| panic!("no restore point id in {summary}"))
        .to_string()
}

fn restore_point_manifest(
    cell: &Cell,
    graph: &str,
    id: &str,
) -> crate::time_travel_types::RestorePointManifest {
    crate::time_travel_store::read_manifest(&graph_dir(cell, graph), id).expect("read the point")
}

/// Run a restore to `point` through the app's job and wait for it.
fn restore(cell: &Cell, point: &str) -> Value {
    let jobs_dir = cell.profile.with_file_name("jobs");
    let jobs = Arc::new(crate::local_jobs::LocalJobRegistry::new(jobs_dir).expect("job registry"));
    let started = crate::time_travel_restore_service::start_restore(
        &cell.app,
        jobs.clone(),
        GRAPH,
        point,
        false,
    )
    .expect("start the restore");
    let operation = started["operationId"]
        .as_str()
        .expect("an operation id")
        .to_string();
    let mut last = Value::Null;
    let done = super::engine_tests::wait_until(Duration::from_secs(60), || {
        last = crate::time_travel_restore_service::get_restore_operation(&jobs, &operation)
            .expect("the restore operation");
        matches!(
            last["state"].as_str(),
            Some("succeeded" | "failed" | "rolled_back")
        )
    });
    assert!(done, "the restore did not settle: {last}");
    last
}

fn rel(cell: &Cell, path: &Path) -> String {
    path.strip_prefix(&cell.profile)
        .expect("under the profile")
        .to_string_lossy()
        .into_owned()
}

// ------------------------------------------------------------------ the scenario

/// What the first process recorded, to compare the second's answers with.
struct Recorded {
    /// (document, snapshot id) → the payload's JSON.
    payloads: BTreeMap<(String, String), Value>,
    /// The manual snapshot of d1 the second process deletes.
    deleted_snapshot: String,
    /// The manual snapshot of d1 that survives everything.
    kept_snapshot: String,
    /// The point taken at d1's second version, and d1's text then.
    point: String,
    point_text: String,
    point_workspace: Value,
    /// The newest point when the first process stopped (d2 unchanged since).
    newest_point: String,
}

fn first_process(cloud: &Cloud) -> Recorded {
    let (one, _) = boot(cloud, 1, "one", ColdHydrate::Lazy);
    one.create_graph();
    for document in ["d1", "d2"] {
        one.create_document(document);
    }
    one.write("d1", "# One\n\nThe first paragraph of the first document.")
        .expect("write d1 v1");
    let deleted_snapshot = manual_snapshot(&one, "d1", "first");
    one.write(
        "d1",
        "# One\n\nThe first paragraph of the first document.\n\nA second paragraph, longer than the first one by a little.",
    )
    .expect("write d1 v2");
    let kept_snapshot = manual_snapshot(&one, "d1", "second");
    one.write("d2", "# Two\n\nThe second document's only paragraph.")
        .expect("write d2");
    manual_snapshot(&one, "d2", "only");
    let point = restore_point(&one, "at d1 v2");
    let point_text = one.read("d1");
    let point_workspace =
        crate::time_travel_service::restore_point_workspace_payload(&one.app, GRAPH, &point)
            .expect("the point's workspace");
    one.write(
        "d1",
        "# One\n\nThe first paragraph was rewritten after the point.",
    )
    .expect("write d1 v3");
    let newest_point = restore_point(&one, "after d1 v3");

    let mut payloads = BTreeMap::new();
    for document in ["d1", "d2"] {
        for meta in history(&one, GRAPH, document).snapshots {
            let payload = snapshot(&one, GRAPH, document, &meta.snapshot_id)
                .expect("the first process reads its own history");
            payloads.insert((document.to_string(), meta.snapshot_id), payload);
        }
    }
    assert!(
        payloads.len() >= 6,
        "history was written: {}",
        payloads.len()
    );
    one.settle();
    let (_, attempt) = one.checkpoint().expect("checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    one.kill();
    Recorded {
        payloads,
        deleted_snapshot,
        kept_snapshot,
        point,
        point_text,
        point_workspace,
        newest_point,
    }
}

fn cold_seam_scenario(tripwire: bool) {
    let _serial = serial();
    let cloud = Cloud::new(if tripwire { "cold-tripwire" } else { "cold" });
    let recorded = first_process(&cloud);
    let first = committed_manifest(&cloud);
    let first_cold = cold_entries(&first);
    assert!(
        first_cold
            .keys()
            .any(|path| path.contains("/history/snapshots/"))
            && first_cold
                .keys()
                .any(|path| path.contains("/restore-points/")),
        "the checkpoint holds history payloads and restore-point bundles: {first_cold:?}"
    );

    // ---- a fresh disk, lazily hydrated: no cold file is resident
    let (two, store) = boot(&cloud, 2, "two", ColdHydrate::Lazy);
    if tripwire {
        two.plane.object().arm_cold_tripwire_for_test();
    }
    let resident_cold: Vec<String> = files_on_disk(&two.profile)
        .into_iter()
        .filter(|path| file_class(path) == FileClass::Cold)
        .collect();
    assert!(
        resident_cold.is_empty(),
        "a lazy hydrate wrote cold files: {resident_cold:?}"
    );
    assert_eq!(two.plane.object().absent_cold_files(), first_cold.len());
    assert_eq!(store.gets.load(Ordering::SeqCst) > 0, true);
    let gets_after_boot = store.gets.load(Ordering::SeqCst);

    // ---- history read: every payload answers as it did, fetched on first read
    for ((document, snapshot_id), expected) in &recorded.payloads {
        let path = crate::document_history_store::document_snapshot_payload_path(
            &graph_dir(&two, GRAPH),
            document,
            snapshot_id,
        );
        assert!(
            cold::is_absent(&path),
            "{} is absent before its read",
            rel(&two, &path)
        );
        assert_eq!(
            &snapshot(&two, GRAPH, document, snapshot_id).expect("read through the seam"),
            expected,
            "{document}/{snapshot_id}"
        );
        assert!(path.is_file() && !cold::is_absent(&path));
    }
    let fetched = store.gets.load(Ordering::SeqCst) - gets_after_boot;
    assert!(
        fetched >= 1 && fetched <= recorded.payloads.len(),
        "{fetched} GETs for {} payloads (one per payload at most)",
        recorded.payloads.len()
    );
    assert!(
        store.ranged_gets.load(Ordering::SeqCst) >= 1,
        "single files come by range"
    );
    two.kill();
    // Read everything again on a disk where nothing was fetched yet, to reach the next paths cold.
    let (two, store) = {
        let cell = boot(&cloud, 3, "two-b", ColdHydrate::Lazy);
        if tripwire {
            cell.0.plane.object().arm_cold_tripwire_for_test();
        }
        cell
    };

    // ---- diff: the next snapshot's statistics are against the newest payload, which is remote
    let before = history(&two, GRAPH, "d1").snapshots.len();
    two.write("d1", "# One\n\nShorter.").expect("write d1 v4");
    let after = history(&two, GRAPH, "d1");
    assert!(after.snapshots.len() > before, "the write took a snapshot");
    let newest = after.snapshots.last().expect("a newest snapshot");
    assert!(
        newest.chars_removed > 0,
        "the diff saw the previous version (a missing payload counts everything as added): {newest:?}"
    );
    assert!(
        after
            .snapshots
            .iter()
            .any(|meta| meta.snapshot_id == recorded.kept_snapshot),
        "no history entry was repaired away"
    );

    // ---- restore point: the capture dedupes against the remote newest point, without fetching it
    let newest_point = restore_point_manifest(&two, GRAPH, &recorded.newest_point);
    let d2_before = newest_point
        .documents
        .iter()
        .find(|doc| doc.document_id == "d2")
        .expect("d2 in the newest point")
        .clone();
    let old_bytes = crate::time_travel_paths::restore_point_document_bytes_path(
        &graph_dir(&two, GRAPH),
        &recorded.newest_point,
        "d2",
    );
    assert!(cold::is_absent(&old_bytes));
    let third = restore_point(&two, "after the wake");
    let third_manifest = restore_point_manifest(&two, GRAPH, &third);
    let d2_now = third_manifest
        .documents
        .iter()
        .find(|doc| doc.document_id == "d2")
        .expect("d2 in the new point");
    assert_eq!(
        d2_now.snapshot_id, d2_before.snapshot_id,
        "the unchanged document was reused from the remote point, not recaptured"
    );
    assert!(cold::is_absent(&old_bytes), "deduping fetched nothing");
    let new_bytes = crate::time_travel_paths::restore_point_document_bytes_path(
        &graph_dir(&two, GRAPH),
        &third,
        "d2",
    );
    assert_eq!(
        std::fs::read(&new_bytes).expect("the new point holds d2's bytes"),
        std::fs::read(crate::paths::document_ydoc_state_path(
            &graph_dir(&two, GRAPH),
            "d2"
        ))
        .expect("d2's live state")
    );

    // ---- restore point read and restore: the bundle is fetched, never read as empty
    assert_eq!(
        crate::time_travel_service::restore_point_workspace_payload(
            &two.app,
            GRAPH,
            &recorded.point
        )
        .expect("the point's workspace"),
        recorded.point_workspace
    );
    let outcome = restore(&two, &recorded.point);
    assert_eq!(
        outcome["state"], "succeeded",
        "the restore settled as {outcome}"
    );
    assert_eq!(
        two.read("d1"),
        recorded.point_text,
        "d1 is as it was at the point"
    );

    // ---- delete: a remote manual snapshot, and a whole remote restore point
    let deleted_path = crate::document_history_store::document_snapshot_payload_path(
        &graph_dir(&two, GRAPH),
        "d1",
        &recorded.deleted_snapshot,
    );
    assert!(cold::is_absent(&deleted_path));
    crate::document_history_service::delete_manual_document_snapshot(
        &two.app,
        GRAPH,
        "d1",
        &recorded.deleted_snapshot,
    )
    .expect("delete the manual snapshot");
    assert!(!cold::exists(&deleted_path), "the deleted payload is gone");
    let deleted_point_dir = crate::time_travel_paths::restore_point_dir(
        &graph_dir(&two, GRAPH),
        &recorded.newest_point,
    );
    assert!(cold::any_absent_under(&deleted_point_dir));
    crate::time_travel_service::delete_restore_point_response(
        &two.app,
        GRAPH,
        &recorded.newest_point,
    )
    .expect("delete the restore point");
    assert!(!cold::any_absent_under(&deleted_point_dir));

    // ---- the next checkpoint carries every untouched cold file and drops the deleted ones
    two.settle();
    let (_, attempt) = two.checkpoint().expect("checkpoint after the wake");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let second = committed_manifest(&cloud);
    let second_cold = cold_entries(&second);
    // The oracle is what a disk holding every file would hold now: the payloads the history
    // indexes name (the history collapse deletes evicted ones as it writes new ones) and the
    // bundles of the restore points the index lists.
    let indexed: BTreeSet<(String, String)> = ["d1", "d2"]
        .into_iter()
        .flat_map(|document| {
            history(&two, GRAPH, document)
                .snapshots
                .into_iter()
                .map(move |meta| (document.to_string(), meta.snapshot_id))
        })
        .collect();
    let points: BTreeSet<String> =
        crate::time_travel_store::read_index(&graph_dir(&two, GRAPH), GRAPH)
            .expect("the restore point index")
            .entries
            .into_iter()
            .map(|entry| entry.restore_point_id)
            .collect();
    assert!(!indexed.contains(&("d1".to_string(), recorded.deleted_snapshot.clone())));
    assert!(!points.contains(&recorded.newest_point));
    let history_prefix = format!("graphs/{GRAPH}/documents/");
    let points_prefix = format!("graphs/{GRAPH}/restore-points/");
    let expected_kept = |path: &str| -> bool {
        if let Some(rest) = path.strip_prefix(&history_prefix) {
            let parts: Vec<&str> = rest.split('/').collect();
            if let [document, "history", "snapshots", file] = parts.as_slice() {
                let snapshot_id = file.strip_suffix(".json").unwrap_or(file);
                return indexed.contains(&(document.to_string(), snapshot_id.to_string()));
            }
        }
        if let Some(rest) = path.strip_prefix(&points_prefix) {
            let point = rest.split('/').next().unwrap_or_default();
            return points.contains(point);
        }
        true
    };
    let mut carried_untouched = 0;
    for (path, b3) in &first_cold {
        if expected_kept(path) {
            assert_eq!(
                second_cold.get(path),
                Some(b3),
                "{path} was dropped or changed by the checkpoint after a lazy hydrate"
            );
            carried_untouched += 1;
        } else {
            assert!(
                !second_cold.contains_key(path),
                "{path} was deleted but carried"
            );
        }
    }
    assert!(carried_untouched > 0);
    for (document, snapshot_id) in &indexed {
        let path = format!("{history_prefix}{document}/history/snapshots/{snapshot_id}.json");
        assert!(
            second_cold.contains_key(&path),
            "the history index names {path}, which the checkpoint lost"
        );
    }
    let deleted_payload = rel(&two, &deleted_path);
    assert!(!second_cold.contains_key(&deleted_payload));
    let deleted_point = rel(&two, &deleted_point_dir);
    assert!(!second_cold
        .keys()
        .any(|path| path.starts_with(&format!("{deleted_point}/"))));
    assert!(
        two.plane.object().absent_cold_files() > 0,
        "some cold files were never read and stayed remote through the checkpoint"
    );

    // ---- duplicate: the copy holds the history the source holds remotely
    block_on(crate::graph_duplicate_service::duplicate_graph(
        two.app.clone(),
        GRAPH.to_string(),
        DUPLICATE.to_string(),
        None,
        crate::graph_duplicate_service::DuplicateOptions {
            preserve_created_at: false,
        },
    ))
    .expect("duplicate the graph");
    let kept = snapshot(&two, DUPLICATE, "d1", &recorded.kept_snapshot)
        .expect("the duplicate holds the history payload");
    let original = &recorded.payloads[&("d1".to_string(), recorded.kept_snapshot.clone())];
    assert_eq!(kept["blocks"], original["blocks"]);
    assert_eq!(kept["graphId"], Value::String(DUPLICATE.to_string()));
    assert!(
        crate::time_travel_store::read_manifest(&graph_dir(&two, DUPLICATE), &recorded.point)
            .is_ok(),
        "the duplicate carried the restore points"
    );
    assert_eq!(
        two.plane.object().absent_cold_files(),
        0,
        "the duplicate brought every remote file of the source first"
    );

    // ---- files fetched since are captured as they were: the source's cold entries do not move
    two.settle();
    let (_, attempt) = two.checkpoint().expect("checkpoint after the duplicate");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let third_cold = cold_entries(&committed_manifest(&cloud));
    let source_prefix = format!("graphs/{GRAPH}/");
    let of_source = |entries: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        entries
            .iter()
            .filter(|(path, _)| path.starts_with(&source_prefix))
            .map(|(path, b3)| (path.clone(), b3.clone()))
            .collect()
    };
    assert_eq!(of_source(&third_cold), of_source(&second_cold));
    assert!(third_cold
        .keys()
        .any(|path| path.starts_with(&format!("graphs/{DUPLICATE}/"))));
    let _ = store;
    two.kill();

    // ---- a third disk, everything brought back: what the checkpoint holds is what was meant
    let (three, _) = boot(&cloud, 4, "three", ColdHydrate::Whole);
    assert_eq!(three.plane.object().absent_cold_files(), 0);
    let on_disk: BTreeSet<String> = files_on_disk(&three.profile)
        .into_iter()
        .filter(|path| file_class(path) == FileClass::Cold && path.starts_with(&source_prefix))
        .collect();
    assert_eq!(
        on_disk,
        of_source(&third_cold)
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>()
    );
    assert!(snapshot(&three, GRAPH, "d1", &recorded.deleted_snapshot).is_err());
    assert_eq!(
        snapshot(&three, GRAPH, "d1", &recorded.kept_snapshot).expect("kept"),
        recorded.payloads[&("d1".to_string(), recorded.kept_snapshot.clone())]
    );
    three.kill();
}

#[test]
fn cold_seam_a_lazy_wake_answers_as_if_every_file_were_resident() {
    cold_seam_scenario(false);
}

#[test]
fn cold_seam_tripwire_no_path_reads_an_absent_cold_file_directly() {
    cold_seam_scenario(true);
}

/// The tripwire itself: a direct read of an absent cold file, past the seam, panics.
#[test]
#[should_panic(expected = "cold seam bypassed")]
fn cold_seam_tripwire_fires_on_a_direct_read() {
    let _serial = serial();
    let cloud = Cloud::new("cold-trip");
    let recorded = first_process(&cloud);
    let (two, _) = boot(&cloud, 2, "two", ColdHydrate::Lazy);
    two.plane.object().arm_cold_tripwire_for_test();
    let path = crate::document_history_store::document_snapshot_payload_path(
        &graph_dir(&two, GRAPH),
        "d1",
        &recorded.kept_snapshot,
    );
    let _ = crate::storage::read_json::<Value>(&path);
}

/// A cold fetch that fails is an error, never a missing payload: nothing is repaired away, and
/// once the object route answers again the history is whole.
#[test]
fn cold_seam_a_failed_fetch_never_deletes_history() {
    let _serial = serial();
    let cloud = Cloud::new("cold-unreachable");
    let recorded = first_process(&cloud);
    let (two, store) = boot(&cloud, 2, "two", ColdHydrate::Lazy);
    let index_before = history(&two, GRAPH, "d1");
    store.fail_gets.store(true, Ordering::SeqCst);
    let error = snapshot(&two, GRAPH, "d1", &recorded.kept_snapshot).expect_err("unreachable");
    assert!(cold::fetch_failed(&error), "{error}");
    let capture = crate::document_history_service::current_document_snapshot(
        &two.app,
        GRAPH,
        "d1",
        true,
        Some("during the outage".into()),
    );
    assert!(
        capture
            .as_ref()
            .is_err_and(|error| cold::fetch_failed(error)),
        "a snapshot whose diff needs a remote payload waits for it: {capture:?}"
    );
    let index_during = history(&two, GRAPH, "d1");
    assert_eq!(
        serde_json::to_value(&index_during.snapshots).unwrap(),
        serde_json::to_value(&index_before.snapshots).unwrap(),
        "the outage changed the history index"
    );
    store.fail_gets.store(false, Ordering::SeqCst);
    for meta in &index_before.snapshots {
        assert_eq!(
            snapshot(&two, GRAPH, "d1", &meta.snapshot_id).expect("whole again"),
            recorded.payloads[&("d1".to_string(), meta.snapshot_id.clone())]
        );
    }
    two.kill();
}

/// `GARDEN_OBJECT_COLD_HYDRATE=whole`: the escape hatch writes every cold file at hydrate.
#[test]
fn cold_seam_whole_hydrate_writes_every_cold_file() {
    let _serial = serial();
    let cloud = Cloud::new("cold-whole");
    first_process(&cloud);
    let first = cold_entries(&committed_manifest(&cloud));
    let (two, _) = boot(&cloud, 2, "two", ColdHydrate::Whole);
    assert_eq!(two.plane.object().absent_cold_files(), 0);
    let on_disk: BTreeSet<String> = files_on_disk(&two.profile)
        .into_iter()
        .filter(|path| file_class(path) == FileClass::Cold)
        .collect();
    assert_eq!(on_disk, first.keys().cloned().collect::<BTreeSet<_>>());
    two.kill();
}

/// Row 7: a directory whose only entries are remote is occupied (an import must not be accepted
/// over it), and a removal of it deletes them.
#[test]
fn cold_seam_presence_and_tree_removal_answer_from_the_checkpoint() {
    let _serial = serial();
    let cloud = Cloud::new("cold-presence");
    let recorded = first_process(&cloud);
    let (two, _) = boot(&cloud, 2, "two", ColdHydrate::Lazy);
    let snapshots = crate::document_history_store::document_history_snapshots_dir(
        &graph_dir(&two, GRAPH),
        "d1",
    );
    assert!(
        snapshots.is_dir(),
        "the hydrate made the directory of the remote files"
    );
    assert_eq!(
        std::fs::read_dir(&snapshots).unwrap().count(),
        0,
        "and wrote none of them"
    );
    assert!(cold::any_absent_under(&snapshots));
    assert!(cold::absent_bytes_under(&graph_dir(&two, GRAPH)) > 0);
    // Gone from this disk entirely (as after a process that removed it bypassing the helpers):
    // presence still answers from the checkpoint, and the helper's removal deletes it.
    std::fs::remove_dir(&snapshots).expect("remove the empty directory");
    assert!(cold::any_absent_under(&snapshots));
    crate::storage::remove_dir_all(&snapshots).expect("remove the remote-only directory");
    assert!(!cold::any_absent_under(&snapshots));
    assert!(!cold::exists(
        &crate::document_history_store::document_snapshot_payload_path(
            &graph_dir(&two, GRAPH),
            "d1",
            &recorded.kept_snapshot,
        )
    ));
    two.kill();
}

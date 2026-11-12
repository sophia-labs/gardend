//! The seam's own tests: selection, the no-op plane, and the order of every
//! hook against the real write around it. Real directories, rooms, ledgers
//! and RocksDB stores; nothing is mocked. `hooks::recorder` only watches: a
//! probe runs at the hook, on the hook's thread, and reads the real disk as
//! the hook's caller left it.
//!
//! The snapshot plane's on-disk equivalence (a checkpoint and a hydrate
//! through the trait reproduce the code before the seam byte for byte) and
//! the capture's `S_c` are pinned beside the capture, in `cell_durability`'s
//! own tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::hooks::recorder::Recorder;
use super::hooks::HookEvent;
use super::*;

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "garden-durable-plane-{name}-{}",
        uuid::Uuid::new_v4()
    ))
}

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

/// Every file under `root` as (relative path, bytes), sorted.
fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(&path).unwrap(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out.sort();
    out
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn seed(profile: &Path) {
    write(&profile.join("profile.json"), b"{}");
    write(
        &profile.join("graphs/g1/documents/doc-1/document.json"),
        b"{\"doc\":1}",
    );
    write(&profile.join("graphs/g1/ledger/test/cell-a.log"), b"frame;");
    write(&profile.join("worklog/operation-completion.jsonl"), b"{}\n");
}

// --------------------------------------------------------------- selection

#[test]
fn selection_keeps_todays_choice_when_storage_is_unset() {
    let durable = PathBuf::from("/srv/durable");
    let snapshot = PlaneSelection::LocalSnapshot {
        durable_dir: durable.clone(),
    };
    assert_eq!(select_plane(None, None), Ok(PlaneSelection::None));
    assert_eq!(select_plane(None, Some(&durable)), Ok(snapshot.clone()));
    assert_eq!(select_plane(Some(""), Some(&durable)), Ok(snapshot.clone()));
    assert_eq!(select_plane(Some("  "), None), Ok(PlaneSelection::None));
    assert_eq!(snapshot.kind(), PlaneKind::LocalSnapshot);
    assert_eq!(PlaneSelection::None.kind(), PlaneKind::None);
    assert_eq!(snapshot.plane().kind(), PlaneKind::LocalSnapshot);
    assert_eq!(PlaneSelection::None.plane().kind(), PlaneKind::None);
    // The environment path gardend uses, when nothing sets the variable.
    if std::env::var_os(STORAGE_ENV).is_none() {
        assert_eq!(select_plane_from_env(Some(&durable)), Ok(snapshot));
        assert_eq!(select_plane_from_env(None), Ok(PlaneSelection::None));
    }
}

#[test]
fn selecting_the_object_plane_fails_clearly_as_not_built() {
    for durable in [None, Some(Path::new("/srv/durable"))] {
        for value in ["object", " object\n"] {
            let error = select_plane(Some(value), durable).unwrap_err();
            assert_eq!(error, PlaneSelectionError::NotBuilt(PlaneKind::Object));
            let message = error.to_string();
            assert!(message.contains("GARDEN_STORAGE=object"), "{message}");
            assert!(message.contains("not built"), "{message}");
        }
    }
    // A misspelling never falls back to running without a plane.
    let typo = select_plane(Some("objcet"), Some(Path::new("/srv/durable"))).unwrap_err();
    assert_eq!(typo, PlaneSelectionError::UnknownStorage("objcet".into()));
    assert!(typo.to_string().contains("\"objcet\""), "{typo}");
}

// ------------------------------------------------------------ the no-op plane

/// Every operation of the plane gardend runs without a durable dir leaves the
/// profile byte for byte as it was, creates nothing beside it, and refuses to
/// checkpoint rather than claim one.
#[test]
fn the_no_op_plane_does_nothing_observable() {
    let _serial = crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("no-plane");
    let profile = root.join("profile");
    seed(&profile);
    let store_dir = root.join("store");
    let store = oxigraph::store::Store::open(&store_dir).expect("real store");
    let before = tree(&profile);
    let beside = names(&root);
    let recorder = Recorder::start();

    let plane = NoPlane;
    let hydrated = plane.hydrate(&profile).expect("hydrate");
    assert_eq!(hydrated.mode, HydrateMode::Fresh);
    assert_eq!(hydrated.snapshot_id, None);
    assert_eq!(hydrated.hydrated_bytes, None);
    plane.replay(&profile).expect("replay");
    let document = profile.join("graphs/g1/documents/doc-1/document.json");
    let records = [
        JournalRecord::Ydoc {
            room: &document,
            update: b"\x00",
        },
        JournalRecord::FilePut {
            path: &document,
            bytes: b"x",
        },
        JournalRecord::FileRemove { path: &document },
        JournalRecord::TreeRemove { path: &profile },
    ];
    assert_eq!(plane.journal(&records), Ok(None));
    assert_eq!(
        crate::app_runtime::async_runtime::block_on(plane.durable(JournalSeq(7))),
        DurableAck::NoJournal
    );
    plane.seal_and_ship().expect("seal");
    plane.ingest_barrier(&store).expect("ingest barrier");
    assert_eq!(plane.fetch_cold(&document), Ok(ColdFetch::Resident));
    assert_eq!(
        plane.fetch_cold(&profile.join("never/written.json")),
        Ok(ColdFetch::Resident)
    );
    plane.cold_delete(&document).expect("cold delete");
    plane
        .materialize(&profile.join("graphs"))
        .expect("materialize");
    let trace = crate::cell_durability_trace::FlushTrace::new(FlushTrigger::ManualForced, true, 0);
    let refused = plane.begin_checkpoint(&profile, &trace).unwrap_err();
    assert!(refused.contains("no durable plane"), "{refused}");

    // The same plane through the funnel and through gardend's handle.
    let funnel = crate::cell_durability::checkpoint_forced_through(
        &plane,
        &profile,
        FlushTrigger::ManualForced,
    );
    assert!(funnel.unwrap_err().contains("no durable plane"));
    let selection = PlaneSelection::None;
    assert_eq!(
        selection.hydrate_and_replay(&profile).expect("boot").mode,
        HydrateMode::Fresh
    );
    assert!(selection
        .final_checkpoint(&profile, FlushTrigger::FinalShutdown)
        .unwrap_err()
        .contains("no durable plane"));

    assert_eq!(tree(&profile), before, "the profile is untouched");
    assert_eq!(names(&root), beside, "nothing was staged beside it");
    assert_eq!(
        recorder.events(),
        vec![
            HookEvent::Checkpoint,
            HookEvent::Hydrate,
            HookEvent::Replay,
            HookEvent::SealJournal,
            HookEvent::Checkpoint,
        ],
        "only the seam points themselves; the plane journals nothing"
    );
    drop(store);
    let _ = fs::remove_dir_all(&root);
}

// ------------------------------------------------------------- boot and stop

/// Boot hydrates first and replays second, and replay sees the hydrated
/// profile (the journal lane replays onto it, then reads `boot_write_epoch`).
#[test]
fn boot_hydrates_then_replays_onto_the_hydrated_profile() {
    let _serial = crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("boot-order");
    let profile = root.join("profile");
    let durable = root.join("durable");
    let hydrated = root.join("hydrated");
    seed(&profile);
    assert!(
        crate::cell_durability::flush(&profile, &durable)
            .expect("publish a snapshot")
            .published
    );

    let seen_at_replay = Arc::new(Mutex::new(None));
    let probe_seen = Arc::clone(&seen_at_replay);
    let probe_document = hydrated.join("graphs/g1/documents/doc-1/document.json");
    let recorder = Recorder::with_probe(move |event| {
        if *event == HookEvent::Replay {
            *probe_seen.lock().unwrap() = Some(fs::read(&probe_document).ok());
        }
    });
    let selection = PlaneSelection::LocalSnapshot {
        durable_dir: durable.clone(),
    };
    let outcome = selection.hydrate_and_replay(&hydrated).expect("boot");
    assert_eq!(outcome.mode, HydrateMode::Restored);
    assert_eq!(outcome.snapshot_id.as_deref(), Some("snap-000001"));
    assert_eq!(
        recorder.events(),
        vec![HookEvent::Hydrate, HookEvent::Replay]
    );
    assert_eq!(
        *seen_at_replay.lock().unwrap(),
        Some(Some(b"{\"doc\":1}".to_vec())),
        "replay runs on the hydrated profile"
    );
    assert_eq!(tree(&hydrated), tree(&profile));
    drop(recorder);
    let _ = fs::remove_dir_all(&root);
}

/// Stop seals and ships the journal before the final checkpoint, and that
/// checkpoint publishes exactly like the forced final flush.
#[test]
fn stop_seals_the_journal_before_the_final_checkpoint() {
    let _serial = crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("stop-order");
    let profile = root.join("profile");
    let durable = root.join("durable");
    seed(&profile);
    let recorder = Recorder::start();
    let selection = PlaneSelection::LocalSnapshot {
        durable_dir: durable.clone(),
    };
    let (outcome, attempt) = selection
        .final_checkpoint(&profile, FlushTrigger::FinalShutdown)
        .expect("final checkpoint");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert!(outcome.published);
    assert_eq!(outcome.sequence, 1);
    assert_eq!(
        recorder.events(),
        vec![HookEvent::SealJournal, HookEvent::Checkpoint]
    );
    assert_eq!(
        fs::read_to_string(durable.join("CURRENT")).unwrap(),
        "snap-000001"
    );
    assert_eq!(tree(&durable.join("snap-000001")), tree(&profile));
    drop(recorder);
    let _ = fs::remove_dir_all(&root);
}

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
use super::hooks::{reply_durability, HookEvent, JournalKind};
use super::*;
use crate::document_mcp_write_payloads::WriteDurability;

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

fn journal_event(kind: JournalKind, path: Option<&Path>) -> HookEvent {
    HookEvent::Journal {
        kind,
        path: path.map(Path::to_path_buf),
    }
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
fn selecting_the_object_plane_without_its_configuration_fails_clearly() {
    for value in ["object", " object\n"] {
        // Beside GARDEN_DURABLE_DIR it is refused whatever else is set.
        let error = select_plane(Some(value), Some(Path::new("/srv/durable"))).unwrap_err();
        let message = error.to_string();
        assert!(
            matches!(error, PlaneSelectionError::ObjectConfig(_)),
            "{error:?}"
        );
        assert!(message.contains("GARDEN_STORAGE=object"), "{message}");
        assert!(message.contains("GARDEN_DURABLE_DIR"), "{message}");
        // Alone, it needs its own variables (docs/object-plane.md).
        if std::env::var_os(object::OBJECT_STORE_ENV).is_none() {
            let error = select_plane(Some(value), None).unwrap_err();
            let message = error.to_string();
            assert!(
                matches!(error, PlaneSelectionError::ObjectConfig(_)),
                "{error:?}"
            );
            assert!(message.contains(object::OBJECT_STORE_ENV), "{message}");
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
    assert_eq!(
        plane.ingest_barrier(Some(&store_dir), None),
        Ok(None),
        "ingest barrier"
    );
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

// ------------------------------------------------------------- write paths

fn sidecar_has(state_path: &Path, key: &str) -> bool {
    use yrs::updates::decoder::Decode;
    use yrs::{Map, ReadTxn, Transact};
    let Ok(bytes) = fs::read(state_path) else {
        return false;
    };
    let doc = yrs::Doc::new();
    let update = yrs::Update::decode_v1(&bytes).expect("sidecar decodes");
    doc.transact_mut().apply_update(update).expect("apply");
    let txn = doc.transact();
    txn.get_map("metadata")
        .is_some_and(|map| map.get(&txn, key).is_some())
}

/// A probe that, at each `Ydoc` journal hook, records whether the room's
/// sidecar already holds `key`.
fn sidecar_probe(state_path: &Path, key: &'static str) -> (Recorder, Arc<Mutex<Vec<bool>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let probe_seen = Arc::clone(&seen);
    let probe_path = state_path.to_path_buf();
    let recorder = Recorder::with_probe(move |event| {
        if let HookEvent::Journal {
            kind: JournalKind::Ydoc,
            ..
        } = event
        {
            probe_seen
                .lock()
                .unwrap()
                .push(sidecar_has(&probe_path, key));
        }
    });
    (recorder, seen)
}

/// A server-side room write journals its delta after the sidecar holds it
/// (effect, then log), once, and only for a change.
#[test]
fn a_room_write_journals_its_delta_after_the_sidecar_persists() {
    crate::app_runtime::async_runtime::block_on(async {
        use yrs::{Map, WriteTxn};
        let dir = temp_dir("room-write");
        let state_path = dir.join("update-v1.bin");
        let room = crate::crdt_engine::rooms::RoomRegistry::default()
            .get_or_create("doc:journal:write", state_path.clone())
            .await
            .expect("room");
        let (recorder, seen) = sidecar_probe(&state_path, "written");
        room.update_doc_classified(|_doc, txn| {
            txn.get_or_insert_map("metadata")
                .insert(txn, "written", true);
            Ok(())
        })
        .await
        .expect("write");
        // An empty transaction changes nothing and journals nothing.
        room.update_doc_classified(|_doc, _txn| Ok(()))
            .await
            .expect("empty write");
        assert_eq!(
            recorder.events(),
            vec![journal_event(JournalKind::Ydoc, Some(&state_path))]
        );
        assert_eq!(*seen.lock().unwrap(), vec![true], "effect, then log");
        drop(recorder);
        let _ = fs::remove_dir_all(&dir);
    });
}

/// A client update applied through the plain (non-deferred) path journals
/// after its sidecar write.
#[test]
fn a_client_update_journals_after_its_local_effect() {
    crate::app_runtime::async_runtime::block_on(async {
        use yrs::{Map, ReadTxn, StateVector, Transact, WriteTxn};
        let dir = temp_dir("room-client");
        let state_path = dir.join("update-v1.bin");
        let room = crate::crdt_engine::rooms::RoomRegistry::default()
            .get_or_create("doc:journal:client", state_path.clone())
            .await
            .expect("room");
        let remote = yrs::Doc::new();
        {
            let mut txn = remote.transact_mut();
            txn.get_or_insert_map("metadata")
                .insert(&mut txn, "typed", true);
        }
        let update = remote
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        let (recorder, seen) = sidecar_probe(&state_path, "typed");
        assert!(room.apply_client_update(&update).await.expect("apply"));
        // The same update again changes nothing and journals nothing.
        assert!(!room.apply_client_update(&update).await.expect("reapply"));
        assert_eq!(
            recorder.events(),
            vec![journal_event(JournalKind::Ydoc, Some(&state_path))]
        );
        assert_eq!(*seen.lock().unwrap(), vec![true], "effect, then log");
        drop(recorder);
        let _ = fs::remove_dir_all(&dir);
    });
}

/// A ledger append journals once its frame is in the stream file, and a
/// peer's frames journal once they are in this cell's copy of that stream.
#[tokio::test]
async fn ledger_frames_journal_after_they_are_in_the_stream() {
    use crate::crdt_engine::convergent::Convergent;
    use crate::crdt_engine::ledger_room::LedgerRoom;
    use garden_ledger::{Draft, Mode, OriginId, Subject};

    let (dir_a, dir_b) = (temp_dir("ledger-a"), temp_dir("ledger-b"));
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    let a = LedgerRoom::open(&dir_a, "test", OriginId("cell-a".into())).expect("open a");
    let b = LedgerRoom::open(&dir_b, "test", OriginId("cell-b".into())).expect("open b");
    let stream_len = |path: PathBuf| move || fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let len_in_a = stream_len(dir_a.join("ledger/test/cell-a.log"));
    let len_in_b = stream_len(dir_b.join("ledger/test/cell-a.log"));
    assert_eq!(len_in_a(), 0);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let probe_seen = Arc::clone(&seen);
    let (probe_a, probe_b) = (len_in_a.clone(), len_in_b.clone());
    let recorder = Recorder::with_probe(move |event| match event {
        HookEvent::Journal {
            kind: JournalKind::LedgerAppended,
            ..
        } => probe_seen.lock().unwrap().push(("appended", probe_a())),
        HookEvent::Journal {
            kind: JournalKind::LedgerApplied,
            ..
        } => probe_seen.lock().unwrap().push(("applied", probe_b())),
        _ => {}
    });
    a.append(Draft {
        witness: "https://example.org/witness".into(),
        vocab: "test".into(),
        subjects: vec![Subject {
            subject: "https://example.org/s/journal".into(),
            class: "https://example.org/C".into(),
            parents: vec![],
        }],
        mode: Mode::Assert,
        payload: b"{\"tag\":\"journal\"}".to_vec(),
        txn: None,
        extra: Default::default(),
    })
    .await
    .expect("append");
    a.persist().await.expect("persist");
    a.durable().await.expect("durable");
    let mut applied = false;
    for bundle in a.diff(&b.version().await, 1 << 20).await.expect("diff") {
        applied |= b.apply(&bundle, 1).await.expect("apply").changed;
    }
    assert!(applied);

    assert_eq!(
        recorder.events(),
        vec![
            journal_event(JournalKind::LedgerAppended, None),
            journal_event(JournalKind::LedgerApplied, None),
        ]
    );
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "appended");
    assert!(
        seen[0].1 > 0,
        "the appended frame is in the stream: {seen:?}"
    );
    assert_eq!(seen[1].0, "applied");
    assert!(
        seen[1].1 > 0,
        "the peer's frame is in this cell's stream: {seen:?}"
    );
    drop(recorder);
    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);
}

/// Every storage helper journals after its effect is on disk: a put sees the
/// new bytes, an append the new line, a copy the target, a remove the absence.
#[test]
fn storage_helpers_journal_after_their_effect() {
    let dir = temp_dir("storage-helpers");
    let put = dir.join("graphs/g1/documents/doc-1/document.json");
    let log = dir.join("worklog/crdt-operations.jsonl");
    let copy = dir.join("graphs/g1/artifacts/a/original/file.bin");
    let tree_root = dir.join("graphs/g1/pending-uploads/u1");
    write(&tree_root.join("part"), b"part");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let probe_seen = Arc::clone(&seen);
    let recorder = Recorder::with_probe(move |event| {
        if let HookEvent::Journal {
            kind,
            path: Some(path),
        } = event
        {
            let state = match kind {
                JournalKind::FileRemove | JournalKind::TreeRemove => {
                    (!path.exists()).then(|| "gone".to_string())
                }
                _ => fs::read(path)
                    .ok()
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
            };
            probe_seen.lock().unwrap().push((*kind, state));
        }
    });

    crate::storage::write_bytes(&put, b"{\"doc\":2}").expect("put");
    crate::storage::append_secret_line_unsynced(&log, "{\"op\":1}").expect("append");
    crate::storage::copy_file_atomic(&put, &copy).expect("copy");
    assert!(crate::storage::remove_file_if_exists(&put).expect("remove"));
    // Removing what is not there changes nothing and journals nothing.
    assert!(!crate::storage::remove_file_if_exists(&put).expect("remove again"));
    crate::storage::remove_dir_all(&tree_root).expect("remove tree");

    assert_eq!(
        recorder.events(),
        vec![
            journal_event(JournalKind::FilePut, Some(&put)),
            journal_event(JournalKind::FileAppend, Some(&log)),
            journal_event(JournalKind::FileCopy, Some(&copy)),
            journal_event(JournalKind::FileRemove, Some(&put)),
            journal_event(JournalKind::TreeRemove, Some(&tree_root)),
        ]
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            (JournalKind::FilePut, Some("{\"doc\":2}".to_string())),
            (JournalKind::FileAppend, Some("{\"op\":1}\n".to_string())),
            (JournalKind::FileCopy, Some("{\"doc\":2}".to_string())),
            (JournalKind::FileRemove, Some("gone".to_string())),
            (JournalKind::TreeRemove, Some("gone".to_string())),
        ],
        "effect, then log"
    );
    drop(recorder);
    let _ = fs::remove_dir_all(&dir);
}

/// A reply's durability is read after its wait: a checkpoint that lands at
/// the hook (where row 10 will await the journal) is in the verdict. The
/// verdict is otherwise the one the reply computed before the seam.
#[test]
fn a_reply_reads_its_verdict_after_the_durable_wait() {
    let _serial = crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let root = temp_dir("reply-order");
    let profile = root.join("profile");
    let durable = root.join("durable");
    seed(&profile);
    let write_epoch = crate::cell_durability::advance_write_epoch_for_tests();

    let (probe_profile, probe_durable) = (profile.clone(), durable.clone());
    let recorder = Recorder::with_probe(move |event| {
        if matches!(event, HookEvent::ReplyDurable { .. }) {
            let published = crate::cell_durability::flush(&probe_profile, &probe_durable)
                .expect("checkpoint at the wait");
            assert!(published.published);
        }
    });
    let verdict = reply_durability(true, write_epoch);
    assert_eq!(
        recorder.events(),
        vec![
            HookEvent::ReplyDurable { write_epoch },
            HookEvent::Checkpoint
        ],
        "the wait comes first; the checkpoint ran inside it"
    );
    assert_eq!(verdict, WriteDurability::Published);
    drop(recorder);

    // Without a request it reports nothing, as before.
    assert_eq!(
        reply_durability(false, write_epoch),
        WriteDurability::Unchecked
    );
    let _ = fs::remove_dir_all(&root);
}

/// The ingest barrier is raised after the bulk load commits and before the
/// next write-ahead-logged transaction on the same store (the vocabulary
/// graph), which is the window `oxigraph-wal.md` section 3.3 says the
/// journal must hold.
#[test]
fn the_ingest_barrier_follows_the_bulk_commit_and_precedes_the_next_transaction() {
    use oxigraph::model::{GraphNameRef, NamedNode};
    const BUCK: &str = include_str!("../datasheet_fixtures/buck.data.json");
    let dir = temp_dir("ingest-barrier");
    let store = oxigraph::store::Store::open(&dir).expect("real store");
    let vocabulary = NamedNode::new(crate::datasheet_import::vocabulary_graph_iri(
        "datasheet-lab",
    ))
    .expect("vocabulary graph IRI");

    let seen = Arc::new(Mutex::new(None));
    let probe_seen = Arc::clone(&seen);
    let probe_store = store.clone();
    let probe_vocabulary = vocabulary.clone();
    let recorder = Recorder::with_probe(move |event| {
        if *event == HookEvent::IngestBarrier {
            let loaded = probe_store.len().expect("quad count");
            let vocabulary_quads = probe_store
                .quads_for_pattern(
                    None,
                    None,
                    None,
                    Some(GraphNameRef::NamedNode(probe_vocabulary.as_ref())),
                )
                .count();
            *probe_seen.lock().unwrap() = Some((loaded, vocabulary_quads));
        }
    });
    let input = crate::datasheet_import::ImportInput::from_inline(
        serde_json::from_str(BUCK).expect("fixture parses"),
    );
    crate::datasheet_import::import_into_store(&store, "datasheet-lab", &input)
        .unwrap_or_else(|_| panic!("import the fixture"));

    assert_eq!(recorder.events(), vec![HookEvent::IngestBarrier]);
    let (loaded, vocabulary_at_barrier) = seen.lock().unwrap().expect("the barrier fired");
    assert!(loaded > 0, "the bulk load had committed");
    assert_eq!(
        vocabulary_at_barrier, 0,
        "the following transaction had not run yet"
    );
    let vocabulary_after = store
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(vocabulary.as_ref())),
        )
        .count();
    assert!(vocabulary_after > 0, "then it did");
    drop(recorder);
    drop(store);
    let _ = fs::remove_dir_all(&dir);
}

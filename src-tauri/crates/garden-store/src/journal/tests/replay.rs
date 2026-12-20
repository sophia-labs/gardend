//! Replay: after a kill at every batch boundary and inside every batch (the sink file cut
//! at byte offsets), replay hands on exactly the records of the whole batches, in order,
//! and the profile it rebuilds equals an independent model; an interrupted replay run
//! again gives the same profile; replay from an under-claiming watermark is harmless;
//! barriers, gaps and truncations are refused.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use garden_ledger::OriginId;
use yrs::updates::decoder::Decode;
use yrs::{
    Doc, GetString, ReadTxn, Transact, Update, XmlElementPrelim, XmlFragment, XmlTextPrelim,
};

use super::super::file_sink::{FileSink, FileSinkOptions, SINK_FILE};
use super::super::record::{encode_records, FileOp, Record};
use super::super::replay::{
    replay, Appliers, FileApplier, ProfileFiles, ReplayError, YdocApplier, YdocSidecars,
};
use super::super::sink::{Batch, Fence, JournalSink};
use super::super::JournalConfig;
use super::{all_records, fast_config, model_apply, open_sink, start, temp_dir, tree, Witness};
use crate::durable_plane::JournalSeq;

const PAGE: usize = 4096;

/// A journal of mixed file records shipped through the real shipper into a file sink, in
/// many small batches. Returns the sink's directory and every record in order.
fn recorded_journal(name: &str) -> (PathBuf, Vec<(u64, Record<'static>)>) {
    let dir = temp_dir(name);
    let sink = open_sink(&dir);
    sink.claim_epoch(1).unwrap();
    let journal = start(
        sink.clone(),
        1,
        JournalConfig {
            max_batch_bytes: 700,
            ..fast_config()
        },
    );
    let mut log_len = 0u64;
    let big: Vec<u8> = (0..100u8).collect();
    for step in 0..60usize {
        let records: Vec<Record<'static>> = match step % 6 {
            0 => Record::put(format!("f{}.txt", step % 7), format!("v{step}").as_bytes())
                .into_iter()
                .map(Record::into_owned)
                .collect(),
            1 => {
                let line = format!("line {step}\n").into_bytes();
                let record = Record::File(FileOp::WriteAt {
                    path: "worklog/log.jsonl".into(),
                    offset: log_len,
                    bytes: line.clone().into(),
                });
                log_len += line.len() as u64;
                vec![record]
            }
            2 => vec![Record::remove(format!("f{}.txt", (step + 3) % 7)).into_owned()],
            3 => Record::put(format!("dir/a{}", step % 3), b"in a tree")
                .into_iter()
                .map(Record::into_owned)
                .collect(),
            4 if step % 12 == 4 => vec![Record::remove_tree("dir").into_owned()],
            4 => Record::put_with_part_size(Cow::Borrowed("big.bin"), &big, 32)
                .into_iter()
                .map(Record::into_owned)
                .collect(),
            _ => {
                // A rename, as the write path journals one: the new name's bytes, then
                // the old name removed, in one call.
                let mut records: Vec<Record<'static>> =
                    Record::put(format!("moved{step}.txt"), b"moved")
                        .into_iter()
                        .map(Record::into_owned)
                        .collect();
                records.push(Record::remove(format!("f{}.txt", step % 7)).into_owned());
                records
            }
        };
        let seq = journal.append(&records).unwrap();
        if step % 3 == 0 {
            // Some writers wait, some do not: batches of many sizes.
            let _ = journal.wait_durable(seq, Duration::from_secs(10));
        }
    }
    journal.seal_and_ship(Duration::from_secs(20)).unwrap();
    journal.shutdown();
    let records = all_records(&*sink, 0);
    assert_eq!(records.first().map(|(seq, _)| *seq), Some(1));
    (dir, records)
}

fn model_of(records: &[(u64, Record<'static>)]) -> BTreeMap<String, Vec<u8>> {
    let mut model = BTreeMap::new();
    let mut parts = BTreeMap::new();
    for (_, record) in records {
        model_apply(&mut model, &mut parts, record);
    }
    model
}

fn appliers_into(root: &Path, witness: &Arc<Witness>) -> Appliers {
    Appliers {
        observer: Some(witness.clone()),
        ..Appliers::for_profile(root)
    }
}

fn copy_cut(source: &Path, len: usize) -> PathBuf {
    let bytes = fs::read(source.join(SINK_FILE)).unwrap();
    let copy = temp_dir("replay-cut");
    fs::create_dir_all(&copy).unwrap();
    fs::write(copy.join(SINK_FILE), &bytes[..len]).unwrap();
    copy
}

fn scratch() -> FileSinkOptions {
    FileSinkOptions {
        sync: false,
        ..FileSinkOptions::default()
    }
}

#[test]
fn replay_after_a_kill_at_every_batch_boundary_and_inside_every_batch_is_the_prefix() {
    let (dir, records) = recorded_journal("replay-kill");
    let sink = FileSink::open_with(&dir, scratch()).unwrap();
    let extents = sink.committed_extents();
    assert!(extents.len() >= 10, "only {} batches", extents.len());
    let len = fs::metadata(sink.path()).unwrap().len() as usize;
    drop(sink);
    // Every boundary, a byte either side of it, the middle of every batch, and a stride
    // across the whole file.
    let mut cuts: Vec<usize> = vec![0, len];
    let mut previous = 0usize;
    for (_, end) in &extents {
        let end = *end as usize;
        cuts.extend([
            end.saturating_sub(1),
            end,
            (end + 1).min(len),
            (previous + end) / 2,
        ]);
        previous = end;
    }
    cuts.extend((0..len).step_by(97));
    cuts.sort_unstable();
    cuts.dedup();
    for cut in cuts {
        let copy = copy_cut(&dir, cut);
        let sink = FileSink::open_with(&copy, scratch()).unwrap();
        let root = copy.join("profile");
        let witness = Arc::new(Witness::default());
        let report = replay(&sink, JournalSeq(0), &appliers_into(&root, &witness), PAGE)
            .unwrap_or_else(|error| panic!("cut at {cut}: {error}"));
        let whole = extents
            .iter()
            .filter(|(_, end)| *end as usize <= cut)
            .map(|(last, _)| last.0)
            .max()
            .unwrap_or(0);
        let expected: Vec<(u64, Record<'static>)> = records
            .iter()
            .filter(|(seq, _)| *seq <= whole)
            .cloned()
            .collect();
        assert_eq!(report.applied_through, JournalSeq(whole), "cut at {cut}");
        assert_eq!(witness.seen(), expected, "cut at {cut}");
        assert_eq!(tree(&root), model_of(&expected), "cut at {cut}");
        drop(sink);
        let _ = fs::remove_dir_all(&copy);
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A file applier that dies once at its `fail_at`-th call, before or after applying it.
struct DiesOnce {
    inner: ProfileFiles,
    fail_at: usize,
    after_effect: bool,
    calls: AtomicUsize,
    died: AtomicBool,
}

impl FileApplier for DiesOnce {
    fn apply_file(&self, op: &FileOp<'_>) -> Result<(), String> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == self.fail_at && !self.died.swap(true, Ordering::SeqCst) {
            if self.after_effect {
                self.inner.apply_file(op)?;
            }
            return Err("killed mid-replay".to_string());
        }
        self.inner.apply_file(op)
    }
}

#[test]
fn an_interrupted_replay_run_again_gives_the_same_profile() {
    let (dir, records) = recorded_journal("replay-restart");
    let sink = FileSink::open_with(&dir, scratch()).unwrap();
    let reference = temp_dir("replay-reference");
    replay(
        &sink,
        JournalSeq(0),
        &Appliers::for_profile(&reference),
        PAGE,
    )
    .unwrap();
    let expected = tree(&reference);
    assert_eq!(expected, model_of(&records));
    let file_records = records
        .iter()
        .filter(|(_, record)| matches!(record, Record::File(_)))
        .count();
    for fail_at in (0..file_records).step_by(5) {
        for after_effect in [false, true] {
            let root = temp_dir("replay-interrupted");
            let dying = Appliers {
                files: Some(Arc::new(DiesOnce {
                    inner: ProfileFiles::new(&root),
                    fail_at,
                    after_effect,
                    calls: AtomicUsize::new(0),
                    died: AtomicBool::new(false),
                })),
                ..Appliers::for_profile(&root)
            };
            assert!(matches!(
                replay(&sink, JournalSeq(0), &dying, PAGE),
                Err(ReplayError::Apply { .. })
            ));
            replay(&sink, JournalSeq(0), &Appliers::for_profile(&root), PAGE).unwrap();
            assert_eq!(
                tree(&root),
                expected,
                "died at call {fail_at}, after effect {after_effect}"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }
    let _ = fs::remove_dir_all(&reference);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn replay_from_an_under_claiming_watermark_is_harmless() {
    let (dir, records) = recorded_journal("replay-underclaim");
    let sink = FileSink::open_with(&dir, scratch()).unwrap();
    let full = model_of(&records);
    let last = records.last().unwrap().0;
    for held in [last / 4, last / 2, (3 * last) / 4, last] {
        for claimed in [0, held / 2, held] {
            // A checkpoint that holds every record through `held` but claims only
            // `claimed`: replay starts below what the profile already has.
            let root = temp_dir("replay-underclaim-root");
            let files = ProfileFiles::new(&root);
            for (_, record) in records.iter().filter(|(seq, _)| *seq <= held) {
                if let Record::File(op) = record {
                    files.apply_file(op).unwrap();
                }
            }
            replay(
                &sink,
                JournalSeq(claimed),
                &Appliers::for_profile(&root),
                PAGE,
            )
            .unwrap();
            assert_eq!(tree(&root), full, "held {held}, claimed {claimed}");
            let _ = fs::remove_dir_all(&root);
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

fn hand_batch(first: u64, records: &[Record<'_>]) -> Batch {
    Batch {
        first_seq: JournalSeq(first),
        last_seq: JournalSeq(first + records.len() as u64 - 1),
        epoch: 0,
        sealed_ms: 1,
        bytes: encode_records(&OriginId("journal".to_string()), first, 1, records).unwrap(),
    }
}

#[test]
fn replayed_markers_occupy_sequences_without_requiring_another_checkpoint() {
    let dir = temp_dir("replay-clean-marker");
    let root = temp_dir("replay-clean-marker-profile");
    let sink = open_sink(&dir);
    let fence = Fence::new(0, "test-holder");
    sink.append(&fence, &hand_batch(1, &[Record::remove("old")]))
        .unwrap();
    sink.append(
        &fence,
        &hand_batch(2, &[Record::Checkpoint { watermark: 1 }]),
    )
    .unwrap();
    let after = JournalSeq(1);
    let report = replay(&*sink, after, &Appliers::for_profile(&root), 1).unwrap();
    assert_eq!(report.effect_bytes, 0);
    assert_eq!(report.applied_through, JournalSeq(2));

    let journal = start(sink.clone(), 0, fast_config());
    journal.resume_replayed(after, &report).unwrap();
    let cut = journal.checkpoint_cut().unwrap();
    assert_eq!(cut.sealed, JournalSeq(2));
    assert_eq!(cut.effects, after);
    // An idempotent delete can leave every byte identical. It still
    // counts as an effect, both in this process and after another boot.
    assert_eq!(
        journal.append(&[Record::remove("absent")]).unwrap(),
        JournalSeq(3)
    );
    let cut = journal.checkpoint_cut().unwrap();
    assert_eq!(cut.effects, JournalSeq(3));
    journal.seal_and_ship(Duration::from_secs(10)).unwrap();
    journal.shutdown();

    let report = replay(&*sink, after, &Appliers::for_profile(&root), 1).unwrap();
    assert!(report.effect_bytes > 0);
    let next = start(sink.clone(), 0, fast_config());
    next.resume_replayed(after, &report).unwrap();
    let cut = next.checkpoint_cut().unwrap();
    assert_eq!(cut.sealed, JournalSeq(3));
    assert_eq!(cut.effects, JournalSeq(3));
    next.shutdown();
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn replay_refuses_to_cross_an_ingest_barrier() {
    let dir = temp_dir("replay-ingest");
    let sink = open_sink(&dir);
    let fence = Fence::new(0, "holder");
    sink.append(
        &fence,
        &hand_batch(
            1,
            &[
                Record::remove("a"),
                Record::IngestBarrier {
                    store: None,
                    ingest_epoch: Some(1),
                },
            ],
        ),
    )
    .unwrap();
    // A sink that took a batch after the barrier with no checkpoint between.
    sink.append(&fence, &hand_batch(3, &[Record::remove("b")]))
        .unwrap();
    let root = temp_dir("replay-ingest-root");
    assert_eq!(
        replay(&*sink, JournalSeq(0), &Appliers::for_profile(&root), PAGE),
        Err(ReplayError::CrossesIngest { barrier: 2, seq: 3 })
    );
    // Ending at the barrier is fine: the state before the bulk load, which was never
    // acknowledged.
    let dir2 = temp_dir("replay-ingest-end");
    let sink2 = open_sink(&dir2);
    sink2
        .append(
            &fence,
            &hand_batch(
                1,
                &[
                    Record::remove("a"),
                    Record::IngestBarrier {
                        store: None,
                        ingest_epoch: None,
                    },
                ],
            ),
        )
        .unwrap();
    let report = replay(&*sink2, JournalSeq(0), &Appliers::for_profile(&root), PAGE).unwrap();
    assert_eq!(report.applied_through, JournalSeq(2));
    // A covering checkpoint marker lets later records through.
    sink2
        .append(
            &fence,
            &hand_batch(
                3,
                &[Record::Checkpoint { watermark: 2 }, Record::remove("c")],
            ),
        )
        .unwrap();
    let report = replay(&*sink2, JournalSeq(0), &Appliers::for_profile(&root), PAGE).unwrap();
    assert_eq!(report.applied_through, JournalSeq(4));
    for path in [&dir, &dir2, &root] {
        let _ = fs::remove_dir_all(path);
    }
}

#[test]
fn replay_refuses_a_checkpoint_older_than_the_truncation() {
    let dir = temp_dir("replay-truncated");
    let sink = open_sink(&dir);
    let fence = Fence::new(0, "holder");
    sink.append(
        &fence,
        &hand_batch(1, &[Record::remove("a"), Record::remove("b")]),
    )
    .unwrap();
    sink.append(&fence, &hand_batch(3, &[Record::remove("c")]))
        .unwrap();
    sink.truncate(&fence, JournalSeq(2)).unwrap();
    let root = temp_dir("replay-truncated-root");
    assert_eq!(
        replay(&*sink, JournalSeq(1), &Appliers::for_profile(&root), PAGE),
        Err(ReplayError::Truncated { after: 1, floor: 2 })
    );
    let report = replay(&*sink, JournalSeq(2), &Appliers::for_profile(&root), PAGE).unwrap();
    assert_eq!(report.applied_through, JournalSeq(3));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&root);
}

/// A kind with no applier stops replay (here the store kind, with its applier taken away). The
/// profile has an applier for every kind now: the store applier (the RDF journal lane) refuses
/// an 8-byte batch, shorter than a write batch's header, and the ledger applier a ledger record
/// whose frames do not decode; either stops replay in that applier.
#[test]
fn replay_without_an_applier_for_a_kind_stops() {
    let dir = temp_dir("replay-applier");
    let sink = open_sink(&dir);
    let fence = Fence::new(0, "holder");
    let bytes = vec![1u8; 8];
    sink.append(
        &fence,
        &hand_batch(
            1,
            &[Record::store_batch("graphs/g/store.oxigraph", 1, 0, &bytes)],
        ),
    )
    .unwrap();
    let root = temp_dir("replay-applier-root");
    let mut without_stores = Appliers::for_profile(&root);
    without_stores.store = None;
    assert!(matches!(
        replay(&*sink, JournalSeq(0), &without_stores, PAGE),
        Err(ReplayError::NoApplier { seq: 1, .. })
    ));
    assert!(matches!(
        replay(&*sink, JournalSeq(0), &Appliers::for_profile(&root), PAGE),
        Err(ReplayError::Apply { seq: 1, .. })
    ));
    let ledger_dir = temp_dir("replay-applier-ledger");
    let ledger_sink = open_sink(&ledger_dir);
    ledger_sink
        .append(
            &fence,
            &hand_batch(1, &[Record::ledger("graphs/g/ledger/v", "cell-a", &bytes)]),
        )
        .unwrap();
    assert!(matches!(
        replay(
            &*ledger_sink,
            JournalSeq(0),
            &Appliers::for_profile(&root),
            PAGE
        ),
        Err(ReplayError::Apply { seq: 1, .. })
    ));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&ledger_dir);
    let _ = fs::remove_dir_all(&root);
}

fn paragraph(doc: &Doc, text: &str) -> Vec<u8> {
    let fragment = doc.get_or_insert_xml_fragment("content");
    let mut txn = doc.transact_mut();
    let element = fragment.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
    element.push_back(&mut txn, XmlTextPrelim::new(text));
    txn.encode_update_v1()
}

fn doc_text(doc: &Doc) -> String {
    let fragment = doc.get_or_insert_xml_fragment("content");
    let txn = doc.transact();
    fragment.get_string(&txn)
}

#[test]
fn ydoc_deltas_replay_into_the_rooms_sidecar() {
    let doc = Doc::new();
    let deltas: Vec<Vec<u8>> = ["one", "two", "three"]
        .iter()
        .map(|text| paragraph(&doc, text))
        .collect();
    let room = "graphs/g/ydocs/documents/d/update-v1.bin";
    let root = temp_dir("replay-ydoc");
    let sidecars = YdocSidecars::new(&root);
    for delta in &deltas {
        sidecars.apply_ydoc(room, delta).unwrap();
    }
    // Over-replay: the deltas again change nothing.
    for delta in &deltas {
        sidecars.apply_ydoc(room, delta).unwrap();
    }
    let bytes = fs::read(root.join(room)).unwrap();
    let replayed = Doc::new();
    {
        let mut txn = replayed.transact_mut();
        txn.apply_update(Update::decode_v1(&bytes).unwrap())
            .unwrap();
    }
    assert_eq!(
        replayed.transact().state_vector(),
        doc.transact().state_vector()
    );
    assert_eq!(doc_text(&replayed), doc_text(&doc));
    assert!(doc_text(&replayed).contains("three"));

    // The same through a journal and replay onto a fresh profile.
    let dir = temp_dir("replay-ydoc-sink");
    let sink = open_sink(&dir);
    let journal = start(sink.clone(), 0, fast_config());
    for delta in &deltas {
        journal.append(&[Record::ydoc(room, delta)]).unwrap();
    }
    journal.seal_and_ship(Duration::from_secs(10)).unwrap();
    journal.shutdown();
    let fresh = temp_dir("replay-ydoc-fresh");
    replay(&*sink, JournalSeq(0), &Appliers::for_profile(&fresh), PAGE).unwrap();
    let rebuilt = Doc::new();
    {
        let mut txn = rebuilt.transact_mut();
        txn.apply_update(Update::decode_v1(&fs::read(fresh.join(room)).unwrap()).unwrap())
            .unwrap();
    }
    assert_eq!(doc_text(&rebuilt), doc_text(&doc));
    for path in [&root, &dir, &fresh] {
        let _ = fs::remove_dir_all(path);
    }
}

/// A record carried by `journal.part` records is applied once its last part arrives, even
/// across batches; a run a crash cut short (the next process went on from the head) is
/// dropped, and so is a run whose first parts lie below the replay's starting watermark.
#[test]
fn parts_are_joined_across_batches_and_an_unfinished_run_is_dropped() {
    let doc = Doc::new();
    let delta = paragraph(&doc, "joined from parts");
    let room = "graphs/g/ydocs/documents/d/update-v1.bin";
    let frame = encode_records(
        &OriginId("journal".to_string()),
        1,
        1,
        &[Record::ydoc(room, &delta)],
    )
    .unwrap();
    let third = frame.len() / 3 + 1;
    let parts: Vec<Record<'_>> = frame
        .chunks(third)
        .enumerate()
        .map(|(index, slice)| Record::Part {
            offset: (index * third) as u64,
            total: frame.len() as u64,
            bytes: Cow::Borrowed(slice),
        })
        .collect();
    assert_eq!(parts.len(), 3);
    let fence = Fence::new(0, "holder");

    // Whole: two parts in one batch, the third in the next.
    let dir = temp_dir("replay-parts-whole");
    let sink = open_sink(&dir);
    sink.append(&fence, &hand_batch(1, &parts[..2])).unwrap();
    sink.append(&fence, &hand_batch(3, &parts[2..])).unwrap();
    let fresh = temp_dir("replay-parts-whole-profile");
    let report = replay(&*sink, JournalSeq(0), &Appliers::for_profile(&fresh), PAGE).unwrap();
    assert_eq!(report.dropped_parts, 0);
    let rebuilt = Doc::new();
    rebuilt
        .transact_mut()
        .apply_update(Update::decode_v1(&fs::read(fresh.join(room)).unwrap()).unwrap())
        .unwrap();
    assert_eq!(doc_text(&rebuilt), doc_text(&doc));

    // Cut short: two parts committed, then the next process's own record at the head.
    let cut = temp_dir("replay-parts-cut");
    let sink = open_sink(&cut);
    sink.append(&fence, &hand_batch(1, &parts[..2])).unwrap();
    sink.append(
        &fence,
        &hand_batch(3, &Record::put("after.txt", b"next process")),
    )
    .unwrap();
    let profile = temp_dir("replay-parts-cut-profile");
    let report = replay(
        &*sink,
        JournalSeq(0),
        &Appliers::for_profile(&profile),
        PAGE,
    )
    .unwrap();
    assert_eq!(report.dropped_parts, 1);
    assert!(
        !profile.join(room).exists(),
        "an unfinished record left an effect"
    );
    assert_eq!(
        fs::read(profile.join("after.txt")).unwrap(),
        b"next process"
    );

    // A run whose first part a checkpoint covers (replay starts above it).
    let covered = temp_dir("replay-parts-covered");
    let sink = open_sink(&covered);
    sink.append(&fence, &hand_batch(1, &parts[..1])).unwrap();
    sink.append(&fence, &hand_batch(2, &parts[1..])).unwrap();
    let profile2 = temp_dir("replay-parts-covered-profile");
    let report = replay(
        &*sink,
        JournalSeq(1),
        &Appliers::for_profile(&profile2),
        PAGE,
    )
    .unwrap();
    assert!(report.dropped_parts >= 1);
    assert!(!profile2.join(room).exists());
    for path in [&dir, &fresh, &cut, &profile, &covered, &profile2] {
        let _ = fs::remove_dir_all(path);
    }
}

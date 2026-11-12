//! The adapter behind the `DurablePlane` seam: the seam's records become journal records
//! relative to the profile, after real local effects; a fresh profile replayed from the
//! sink matches the original; the journal resumes above what it replayed.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use super::super::plane::{CheckpointLog, JournaledPlane};
use super::super::record::{FileOp, Record};
use super::{all_records, block_on, fast_config, open_sink, start, temp_dir, tree};
use crate::cell_durability::HydrateOutcome;
use crate::cell_durability_trace::FlushTrace;
use crate::durable_plane::{
    CheckpointStart, DurableAck, DurablePlane, JournalCut, JournalRecord, JournalSeq, NoPlane,
    PlaneKind,
};

/// The local profile as the ground: no checkpoints, replay from the start.
impl CheckpointLog for NoPlane {
    fn hydrated_watermark(&self) -> Option<JournalSeq> {
        Some(JournalSeq(0))
    }

    fn hydrate_onto_cache(
        &self,
        profile_dir: &Path,
        _keep_unbacked: bool,
    ) -> Result<HydrateOutcome, String> {
        self.hydrate(profile_dir)
    }

    fn begin_checkpoint_covering(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
        _cut: JournalCut,
    ) -> Result<CheckpointStart, String> {
        self.begin_checkpoint(profile_dir, trace)
    }
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn append_line(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}

#[test]
fn the_adapter_journals_seam_records_and_a_fresh_profile_replays_to_the_same_files() {
    let profile = temp_dir("plane-profile");
    let sink_dir = temp_dir("plane-sink");
    let sink = open_sink(&sink_dir);
    let journal = start(sink.clone(), 0, fast_config());
    let plane = JournaledPlane::new(NoPlane, journal.clone(), sink.clone(), profile.clone());
    assert_eq!(plane.kind(), PlaneKind::None);

    // Real effects first, then their records (effect, then log).
    let document = profile.join("graphs/g/documents/d/document.json");
    write(&document, b"{\"title\":\"one\"}");
    plane
        .journal(&[JournalRecord::FilePut {
            path: &document,
            bytes: b"{\"title\":\"one\"}",
        }])
        .unwrap();
    let log = profile.join("worklog/operation-completion.jsonl");
    for line in [&b"{\"op\":1}\n"[..], &b"{\"op\":2}\n"[..]] {
        // The seam's append record carries the offset the bytes landed at.
        let offset = fs::metadata(&log)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        append_line(&log, line);
        plane
            .journal(&[JournalRecord::FileAppend {
                path: &log,
                offset,
                bytes: line,
            }])
            .unwrap();
    }
    let copy = profile.join("graphs/g/restore-points/rp-1/documents/d.json");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::copy(&document, &copy).unwrap();
    plane
        .journal(&[JournalRecord::FileCopy {
            source: &document,
            path: &copy,
        }])
        .unwrap();
    let gone = profile.join("graphs/g/documents/old/document.json");
    write(&gone, b"old");
    plane
        .journal(&[JournalRecord::FilePut {
            path: &gone,
            bytes: b"old",
        }])
        .unwrap();
    fs::remove_file(&gone).unwrap();
    plane
        .journal(&[JournalRecord::FileRemove { path: &gone }])
        .unwrap();
    // Outside the profile: not graph state, not journaled.
    let elsewhere = temp_dir("plane-elsewhere").join("scratch.json");
    write(&elsewhere, b"scratch");
    let before = journal.last_issued();
    let seq = plane
        .journal(&[JournalRecord::FilePut {
            path: &elsewhere,
            bytes: b"scratch",
        }])
        .unwrap()
        .unwrap();
    assert_eq!(seq, before);

    assert_eq!(block_on(plane.durable(seq)), DurableAck::Committed);
    plane.seal_and_ship().unwrap();
    let records = all_records(&*sink, 0);
    assert_eq!(
        records[1].1,
        Record::File(FileOp::WriteAt {
            path: "worklog/operation-completion.jsonl".into(),
            offset: 0,
            bytes: b"{\"op\":1}\n".to_vec().into(),
        })
    );
    assert_eq!(
        records[2].1,
        Record::File(FileOp::WriteAt {
            path: "worklog/operation-completion.jsonl".into(),
            offset: 9,
            bytes: b"{\"op\":2}\n".to_vec().into(),
        })
    );
    // The copy is journaled as the bytes the target holds.
    assert_eq!(
        records[3].1,
        Record::File(FileOp::Put {
            path: "graphs/g/restore-points/rp-1/documents/d.json".into(),
            bytes: b"{\"title\":\"one\"}".to_vec().into(),
        })
    );
    journal.shutdown();

    // A fresh disk: a new process, a new plane over the same sink.
    let fresh = temp_dir("plane-fresh");
    fs::create_dir_all(&fresh).unwrap();
    let sink = open_sink(&sink_dir);
    let journal = start(sink.clone(), 0, fast_config());
    let plane = JournaledPlane::new(NoPlane, journal.clone(), sink.clone(), fresh.clone());
    plane.replay(&fresh).unwrap();
    assert_eq!(tree(&fresh), tree(&profile));
    // The journal continues above what it replayed.
    let last = records.last().unwrap().0;
    assert_eq!(journal.last_issued(), JournalSeq(last));
    let next = journal
        .append(&Record::put("graphs/g/next.json", b"n"))
        .unwrap();
    assert_eq!(next, JournalSeq(last + 1));
    assert_eq!(block_on(plane.durable(next)), DurableAck::Committed);
    journal.shutdown();
    for path in [&profile, &sink_dir, &fresh] {
        let _ = fs::remove_dir_all(path);
    }
}

#[test]
fn a_record_the_journal_cannot_hold_stands_in_as_a_barrier() {
    let profile = temp_dir("plane-barrier");
    let sink_dir = temp_dir("plane-barrier-sink");
    let sink = open_sink(&sink_dir);
    let journal = start(sink.clone(), 0, fast_config());
    let plane = JournaledPlane::new(NoPlane, journal.clone(), sink.clone(), profile.clone());
    // A copy whose target cannot be read back: the journal cannot hold its bytes. (Until the
    // write-path lane the ledger record stood here: it carried no stream directory and no frame
    // bytes. It now carries both.)
    let source = profile.join("graphs/g/a.bin");
    let seq = plane
        .journal(&[JournalRecord::FileCopy {
            source: &source,
            path: &profile.join("graphs/g/never-written.bin"),
        }])
        .unwrap()
        .unwrap();
    assert_eq!(journal.status().barrier, Some(seq.0));
    // The seam's barrier hook (a bulk load) does the same.
    plane
        .ingest_barrier(Some(&profile.join("graphs/g/store.oxigraph")), None)
        .unwrap();
    assert_eq!(journal.status().barrier, Some(seq.0));
    let after = plane
        .journal(&[JournalRecord::FilePut {
            path: &profile.join("graphs/g/graph.json"),
            bytes: b"{}",
        }])
        .unwrap()
        .unwrap();
    assert_eq!(
        journal.wait_durable(after, Duration::from_millis(300)),
        super::super::WaitOutcome::TimedOut
    );
    journal.shutdown();
    let _ = fs::remove_dir_all(&profile);
    let _ = fs::remove_dir_all(&sink_dir);
}

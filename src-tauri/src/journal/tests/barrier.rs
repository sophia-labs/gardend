//! The ingest barrier: after a bulk load nothing ships until a checkpoint taken after it
//! has committed; what a strict operation waits on; and the checkpoint pair.

use std::fs;
use std::time::Duration;

use super::super::record::Record;
use super::super::{JournalError, WaitOutcome};
use super::{
    all_records, fast_config, open_sink, resolve_within, start, temp_dir, wait_until, FaultySink,
};
use crate::durable_plane::{DurableAck, JournalSeq};

fn put(path: &str, bytes: &'static [u8]) -> Vec<Record<'static>> {
    Record::put(path.to_string(), bytes)
}

#[test]
fn a_barrier_holds_later_batches_until_a_covering_checkpoint_commits() {
    let dir = temp_dir("barrier");
    let sink = open_sink(&dir);
    let journal = start(sink.clone(), 0, fast_config());
    let before = journal.append(&put("before.json", b"1")).unwrap();
    // A checkpoint boundary before the load, for the not-covering case below.
    let early = journal.seal_for_checkpoint().unwrap();
    assert_eq!(early, before);
    let barrier = journal
        .ingest_barrier(Some("graphs/g/store.oxigraph"), Some(1))
        .unwrap();
    let held = journal.append(&put("vocabulary.json", b"2")).unwrap();
    assert_eq!(journal.status().barrier, Some(barrier.0));

    // Everything up to and including the barrier ships; what follows is held.
    assert_eq!(
        journal.wait_durable(barrier, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    assert_eq!(
        journal.wait_durable(held, Duration::from_millis(300)),
        WaitOutcome::TimedOut
    );
    assert_eq!(sink.head(), barrier);
    // The stop sequence's seal and ship waits only up to the barrier.
    journal.seal_and_ship(Duration::from_secs(5)).unwrap();
    assert_eq!(sink.head(), barrier);

    // A checkpoint taken before the load does not cover it.
    journal.checkpoint_committed(early).unwrap();
    assert_eq!(journal.status().barrier, Some(barrier.0));
    assert_eq!(
        journal.wait_durable(held, Duration::from_millis(200)),
        WaitOutcome::TimedOut
    );

    // A checkpoint taken after it does: the held record is durable through the
    // checkpoint and never ships; the sink is truncated to the watermark.
    let h0 = journal.seal_for_checkpoint().unwrap();
    assert!(h0 >= held);
    let marker = journal.checkpoint_committed(h0).unwrap();
    assert_eq!(journal.status().barrier, None);
    assert_eq!(
        journal.wait_durable(held, Duration::from_secs(1)),
        WaitOutcome::Durable
    );
    assert!(wait_until(Duration::from_secs(5), || sink.floor() == h0));
    let after = journal.append(&put("after.json", b"3")).unwrap();
    assert_eq!(
        journal.wait_durable(after, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    let records = all_records(&*sink, 0);
    assert!(records.iter().all(|(seq, _)| *seq > h0.0), "{records:?}");
    assert!(
        records
            .iter()
            .any(|(seq, record)| *seq == marker.0
                && *record == Record::Checkpoint { watermark: h0.0 })
    );
    assert!(records.iter().any(|(seq, _)| *seq == after.0));
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_strict_operation_waits_for_the_checkpoint_not_for_the_sink() {
    let dir = temp_dir("strict");
    let sink = open_sink(&dir);
    let journal = start(sink.clone(), 0, fast_config());
    let barrier = journal.ingest_barrier(None, None).unwrap();
    let mut strict = journal.covered(barrier);
    // The barrier itself ships, yet the bulk load it stands for is in no checkpoint.
    assert_eq!(
        journal.wait_durable(barrier, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    assert!(resolve_within(&mut strict, Duration::from_millis(300)).is_none());
    assert_eq!(
        journal.wait_covered(barrier, Duration::from_millis(50)),
        WaitOutcome::TimedOut
    );
    let h0 = journal.seal_for_checkpoint().unwrap();
    journal.checkpoint_committed(h0).unwrap();
    assert_eq!(
        resolve_within(&mut strict, Duration::from_secs(5)),
        Some(DurableAck::Committed)
    );
    assert_eq!(
        journal.wait_covered(barrier, Duration::from_secs(1)),
        WaitOutcome::Durable
    );
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_second_load_before_the_checkpoint_stays_held_after_it() {
    let dir = temp_dir("two-loads");
    let sink = open_sink(&dir);
    let journal = start(sink.clone(), 0, fast_config());
    let first = journal.ingest_barrier(None, None).unwrap();
    let h0 = journal.seal_for_checkpoint().unwrap();
    // A second load lands while the checkpoint for the first is being taken.
    let second = journal.ingest_barrier(None, None).unwrap();
    let between = journal.append(&put("between.json", b"b")).unwrap();
    journal.checkpoint_committed(h0).unwrap();
    assert_eq!(journal.status().barrier, Some(second.0));
    assert!(first < second && second < between);
    assert_eq!(
        journal.wait_durable(second, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    assert_eq!(
        journal.wait_durable(between, Duration::from_millis(300)),
        WaitOutcome::TimedOut
    );
    let h1 = journal.seal_for_checkpoint().unwrap();
    journal.checkpoint_committed(h1).unwrap();
    assert_eq!(journal.status().barrier, None);
    assert_eq!(
        journal.wait_durable(between, Duration::from_secs(1)),
        WaitOutcome::Durable
    );
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_checkpoint_watermark_must_be_a_sealed_boundary() {
    let dir = temp_dir("watermark");
    let file_sink = open_sink(&dir);
    // The sink hangs, so the sealed batch stays unshipped while the watermarks are tried.
    let sink = FaultySink::new(file_sink.clone());
    sink.stall(true);
    let journal = start(
        sink.clone(),
        0,
        super::super::JournalConfig {
            frame_delay: Duration::from_secs(60),
            ..fast_config()
        },
    );
    journal.append(&put("a", b"1")).unwrap();
    let second = journal.append(&put("b", b"2")).unwrap();
    // Not sealed yet.
    assert!(matches!(
        journal.checkpoint_committed(second),
        Err(JournalError::Invalid(_))
    ));
    // Inside a sealed batch that has not committed: the sink could never take its tail.
    let h0 = journal.seal_for_checkpoint().unwrap();
    assert_eq!(h0, second);
    assert!(matches!(
        journal.checkpoint_committed(JournalSeq(1)),
        Err(JournalError::Invalid(_))
    ));
    // Never issued.
    assert!(matches!(
        journal.checkpoint_committed(JournalSeq(99)),
        Err(JournalError::Invalid(_))
    ));
    // The boundary is accepted, and makes the batch durable even though it never shipped.
    journal.checkpoint_committed(h0).unwrap();
    assert_eq!(journal.durable_seq(), h0);
    sink.stall(false);
    journal.seal_and_ship(Duration::from_secs(10)).unwrap();
    assert!(wait_until(Duration::from_secs(5), || file_sink.floor() == h0));
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

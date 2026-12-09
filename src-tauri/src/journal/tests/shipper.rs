//! The sequencer and the shipper: order under concurrent writers, the three group-commit
//! cuts, `durable(seq)` only after the sink commits, the epoch fence, the lag bound, and
//! the October pilot's lost edit.

use std::collections::BTreeMap;
use std::fs;
use std::time::{Duration, Instant};

use super::super::record::Record;
use super::super::sink::{AppendOutcome, SinkError};
use super::super::{Admission, JournalConfig, JournalError, WaitOutcome};
use super::{
    all_batches, all_records, fast_config, open_sink, resolve_within, start, temp_dir, wait_until,
    FaultySink,
};
use crate::durable_plane::{DurableAck, JournalSeq};

fn put(path: &str, bytes: &[u8]) -> Vec<Record<'static>> {
    Record::put(path.to_string(), bytes)
        .into_iter()
        .map(Record::into_owned)
        .collect()
}

#[test]
fn concurrent_writers_get_one_dense_order_that_keeps_each_writers_own_order() {
    let dir = temp_dir("order");
    let sink = open_sink(&dir);
    let journal = start(sink.clone(), 0, fast_config());
    let writers = 8usize;
    let per_writer = 150usize;
    let handles: Vec<_> = (0..writers)
        .map(|writer| {
            let journal = journal.clone();
            std::thread::spawn(move || {
                (0..per_writer)
                    .map(|index| {
                        let body = format!("{writer}:{index}");
                        let seq = journal
                            .append(&put(&format!("w{writer}/f{index}"), body.as_bytes()))
                            .unwrap();
                        (seq.0, index)
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut issued: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
    for (writer, handle) in handles.into_iter().enumerate() {
        let seqs = handle.join().unwrap();
        // Each writer's own records are in its program order.
        assert!(
            seqs.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "writer {writer}"
        );
        for (seq, index) in seqs {
            assert!(
                issued.insert(seq, (writer, index)).is_none(),
                "seq {seq} issued twice"
            );
        }
    }
    let total = (writers * per_writer) as u64;
    // One dense sequence: 1..=total, no gap, no repeat.
    assert_eq!(
        issued.keys().copied().collect::<Vec<_>>(),
        (1..=total).collect::<Vec<_>>()
    );
    journal.seal_and_ship(Duration::from_secs(20)).unwrap();
    // The sink holds every record at the sequence it was issued, with its writer's bytes.
    let records = all_records(&*sink, 0);
    assert_eq!(records.len() as u64, total);
    for (seq, record) in records {
        let (writer, index) = issued[&seq];
        assert_eq!(
            record,
            put(
                &format!("w{writer}/f{index}"),
                format!("{writer}:{index}").as_bytes()
            )[0]
        );
    }
    // Batches are contiguous and each is a whole number of calls.
    let batches = all_batches(&*sink, 0);
    for pair in batches.windows(2) {
        assert_eq!(pair[0].last_seq.0 + 1, pair[1].first_seq.0);
    }
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_lone_frame_ships_after_the_frame_delay_and_not_before() {
    let dir = temp_dir("frame-delay");
    let sink = open_sink(&dir);
    let frame_delay = Duration::from_millis(300);
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            frame_delay,
            ..fast_config()
        },
    );
    let started = Instant::now();
    let update = vec![1u8; 40];
    let seq = journal
        .append(&[Record::ydoc(
            "graphs/g/ydocs/documents/d/update-v1.bin",
            &update,
        )])
        .unwrap();
    // Nobody waits (a typing frame): watch without asking, which would start the 2 ms clock.
    assert!(wait_until(Duration::from_secs(5), || journal.durable_seq() >= seq));
    let elapsed = started.elapsed();
    assert!(elapsed >= frame_delay, "shipped after {elapsed:?}");
    assert_eq!(all_batches(&*sink, 0).len(), 1);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_waiter_seals_the_open_batch_within_milliseconds() {
    let dir = temp_dir("waiter");
    let sink = open_sink(&dir);
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            waiter_delay: Duration::from_millis(2),
            frame_delay: Duration::from_secs(60),
            ..fast_config()
        },
    );
    let first = journal.append(&put("a.json", b"1")).unwrap();
    let second = journal.append(&put("b.json", b"2")).unwrap();
    let started = Instant::now();
    assert_eq!(
        journal.wait_durable(second, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    // Both records rode the one batch the waiter sealed.
    let batches = all_batches(&*sink, 0);
    assert_eq!(batches.len(), 1);
    assert_eq!((batches[0].first_seq, batches[0].last_seq), (first, second));
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_full_batch_seals_and_ships_without_any_waiter() {
    let dir = temp_dir("size-cut");
    let sink = open_sink(&dir);
    let max_batch_bytes = 4096;
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            frame_delay: Duration::from_secs(60),
            max_batch_bytes,
            ..fast_config()
        },
    );
    let body = vec![b'x'; 1000];
    let mut last = JournalSeq(0);
    // Thirteen records: whether a size cut holds three or four of them, one is left over.
    for index in 0..13 {
        last = journal.append(&put(&format!("f{index}"), &body)).unwrap();
    }
    // Without a waiter and with a 60 s frame delay, only the size cut can have shipped.
    assert!(wait_until(Duration::from_secs(5), || journal
        .durable_seq()
        .0
        >= 3));
    let batches = all_batches(&*sink, 0);
    assert!(!batches.is_empty());
    let record_len =
        batches[0].bytes.len() / (batches[0].last_seq.0 - batches[0].first_seq.0 + 1) as usize;
    for batch in &batches {
        assert!(
            batch.bytes.len() >= max_batch_bytes,
            "a size cut below the size: {}",
            batch.bytes.len()
        );
        assert!(
            batch.bytes.len() < max_batch_bytes + 2 * record_len,
            "{}",
            batch.bytes.len()
        );
    }
    // The tail below the size waits for its timer, which is a minute away.
    assert!(journal.durable_seq() < last);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

/// One call's records are split across batches at record boundaries (the rule that kept a
/// call in one batch made a 9.5 MiB document one 65-72 MiB batch, which the graph's Durable
/// Object refused): no batch passes the spill size, every record is committed, and the batches
/// are contiguous.
#[test]
fn one_call_splits_at_record_boundaries_and_no_batch_passes_the_spill_size() {
    let dir = temp_dir("one-call");
    let sink = open_sink(&dir);
    let spill = 1024;
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            max_batch_bytes: 512,
            spill_bytes: spill,
            frame_delay: Duration::from_millis(5),
            ..fast_config()
        },
    );
    journal.append(&put("before", b"small")).unwrap();
    let body = vec![b'y'; 600];
    let records: Vec<Record<'_>> = (0..5)
        .map(|index| Record::put(format!("call/{index}"), &body).remove(0))
        .collect();
    let last = journal.append(&records).unwrap();
    let first = JournalSeq(last.0 - 4);
    journal.append(&put("after", b"small")).unwrap();
    journal.seal_and_ship(Duration::from_secs(10)).unwrap();
    let batches = all_batches(&*sink, 0);
    let holding: Vec<_> = batches
        .iter()
        .filter(|batch| batch.first_seq <= last && batch.last_seq >= first)
        .collect();
    assert!(
        holding.len() > 1,
        "five 600-byte records under a 1024-byte spill size share one batch"
    );
    for batch in &batches {
        assert!(
            batch.bytes.len() <= spill,
            "a batch of {}",
            batch.bytes.len()
        );
    }
    for pair in batches.windows(2) {
        assert_eq!(pair[1].first_seq.0, pair[0].last_seq.0 + 1);
    }
    let paths: Vec<String> = all_records(&*sink, 0)
        .into_iter()
        .filter_map(|(_, record)| match record {
            Record::File(op) => Some(op.path().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        paths,
        ["before", "call/0", "call/1", "call/2", "call/3", "call/4", "after"]
    );
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

/// A record whose frame is larger than the spill size travels as `journal.part` records, each
/// in a batch no larger than the spill size, and `durable` of the call covers every part.
#[test]
fn a_record_larger_than_a_batch_travels_as_parts() {
    let dir = temp_dir("parts");
    let sink = open_sink(&dir);
    let spill = 2048;
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            max_batch_bytes: 1024,
            spill_bytes: spill,
            ..fast_config()
        },
    );
    let update: Vec<u8> = (0..9000u32).map(|n| (n % 251) as u8).collect();
    let last = journal
        .append(&[Record::ydoc(
            "graphs/g/ydocs/documents/d/update-v1.bin",
            &update,
        )])
        .unwrap();
    assert_eq!(
        journal.wait_durable(last, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    let records = all_records(&*sink, 0);
    assert!(records.len() >= 5, "{} records", records.len());
    assert!(records
        .iter()
        .all(|(_, record)| matches!(record, Record::Part { .. })));
    let mut joined = Vec::new();
    for (_, record) in &records {
        if let Record::Part { offset, bytes, .. } = record {
            assert_eq!(*offset as usize, joined.len());
            joined.extend_from_slice(bytes);
        }
    }
    let inner = super::super::record::decode_record(&joined).expect("the parts join a frame");
    assert_eq!(
        inner.record,
        Record::ydoc("graphs/g/ydocs/documents/d/update-v1.bin", &update)
    );
    for batch in all_batches(&*sink, 0) {
        assert!(
            batch.bytes.len() <= spill,
            "a batch of {}",
            batch.bytes.len()
        );
    }
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

/// A sink that refuses any batch above `limit` bytes as too large (HTTP 413), over a real file
/// sink.
struct SizeLimited {
    inner: std::sync::Arc<super::super::file_sink::FileSink>,
    limit: usize,
    refused: std::sync::atomic::AtomicUsize,
}

impl super::super::sink::JournalSink for SizeLimited {
    fn append(
        &self,
        fence: &super::super::sink::Fence,
        batch: &super::super::sink::Batch,
    ) -> Result<AppendOutcome, SinkError> {
        if batch.bytes.len() > self.limit {
            self.refused
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(SinkError::TooLarge(format!("{} bytes", batch.bytes.len())));
        }
        self.inner.append(fence, batch)
    }

    fn read_after(
        &self,
        after: JournalSeq,
        max_bytes: usize,
    ) -> Result<super::super::sink::ReadPage, SinkError> {
        self.inner.read_after(after, max_bytes)
    }

    fn truncate(
        &self,
        fence: &super::super::sink::Fence,
        through: JournalSeq,
    ) -> Result<(), SinkError> {
        self.inner.truncate(fence, through)
    }
}

/// A 413 does not stop the journal: the refused batch is split at a record boundary and the
/// halves are sent, until each fits. Only a batch of one record still refused is terminal, and
/// that failure is not a fence.
#[test]
fn a_batch_refused_as_too_large_is_split_and_resent() {
    let dir = temp_dir("too-large");
    let file_sink = open_sink(&dir);
    let sink = std::sync::Arc::new(SizeLimited {
        inner: file_sink.clone(),
        limit: 1500,
        refused: std::sync::atomic::AtomicUsize::new(0),
    });
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            max_batch_bytes: 64 * 1024,
            spill_bytes: 64 * 1024,
            frame_delay: Duration::from_secs(60),
            ..fast_config()
        },
    );
    let body = vec![b'z'; 400];
    let records: Vec<Record<'_>> = (0..8)
        .map(|index| Record::put(format!("split/{index}"), &body).remove(0))
        .collect();
    let last = journal.append(&records).unwrap();
    assert_eq!(
        journal.wait_durable(last, Duration::from_secs(10)),
        WaitOutcome::Durable,
        "{:?}",
        journal.status()
    );
    assert!(sink.refused.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    assert!(journal.status().failure.is_none());
    let paths: Vec<String> = all_records(&*file_sink, 0)
        .into_iter()
        .filter_map(|(_, record)| match record {
            Record::File(op) => Some(op.path().to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(paths.len(), 8);
    for batch in all_batches(&*file_sink, 0) {
        assert!(batch.bytes.len() <= 1500);
    }

    // One record the receiver still refuses: terminal, and not a fence.
    let big = vec![b'q'; 4000];
    let refused = journal.append(&put("too-big", &big)).unwrap();
    match journal.wait_durable(refused, Duration::from_secs(10)) {
        WaitOutcome::Failed(reason) => assert!(reason.contains("too large"), "{reason}"),
        other => panic!("expected a terminal failure, got {other:?}"),
    }
    let status = journal.status();
    assert!(status.failure.is_some());
    assert!(!status.fenced, "a refusal by size is not a fence");
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

/// The status says when the journal stopped because the sink refused this process's fence
/// (gardend exits with its fence code then).
#[test]
fn a_fence_refusal_is_reported_as_fenced() {
    let dir = temp_dir("fenced-flag");
    let file_sink = open_sink(&dir);
    file_sink.claim_epoch(1).unwrap();
    let journal = start(file_sink.clone(), 1, fast_config());
    assert!(!journal.status().fenced);
    file_sink.claim_epoch(2).unwrap();
    let seq = journal.append(&put("after.json", b"2")).unwrap();
    assert!(matches!(
        journal.wait_durable(seq, Duration::from_secs(10)),
        WaitOutcome::Failed(_)
    ));
    let status = journal.status();
    assert!(status.failure.is_some());
    assert!(status.fenced);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn one_request_in_flight_and_what_arrives_meanwhile_rides_the_next_batch() {
    let dir = temp_dir("in-flight");
    let file_sink = open_sink(&dir);
    let sink = FaultySink::new(file_sink.clone());
    let journal = start(sink.clone(), 0, fast_config());
    sink.stall(true);
    let first = journal.append(&put("first", b"1")).unwrap();
    let mut first_wait = journal.durable(first);
    // The first batch is out and hanging.
    assert!(wait_until(Duration::from_secs(5), || sink.attempts() == 1));
    let mut waits = Vec::new();
    let mut seqs = Vec::new();
    for index in 0..10 {
        let seq = journal.append(&put(&format!("next{index}"), b"n")).unwrap();
        waits.push(journal.durable(seq));
        seqs.push(seq);
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        sink.attempts(),
        1,
        "a second request went out while the first was in flight"
    );
    assert!(resolve_within(&mut first_wait, Duration::from_millis(50)).is_none());
    sink.stall(false);
    assert_eq!(
        resolve_within(&mut first_wait, Duration::from_secs(10)),
        Some(DurableAck::Committed)
    );
    for mut wait in waits {
        assert_eq!(
            resolve_within(&mut wait, Duration::from_secs(10)),
            Some(DurableAck::Committed)
        );
    }
    assert_eq!(sink.max_in_flight(), 1);
    // Group commit: the ten records that arrived during the first request are one batch.
    let batches = all_batches(&*file_sink, 0);
    assert_eq!(
        batches.len(),
        2,
        "{:?}",
        batches
            .iter()
            .map(|b| (b.first_seq, b.last_seq))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        (batches[1].first_seq, batches[1].last_seq),
        (seqs[0], seqs[9])
    );
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn durable_resolves_only_after_the_sink_has_committed() {
    let dir = temp_dir("after-commit");
    let file_sink = open_sink(&dir);
    let sink = FaultySink::new(file_sink.clone());
    let journal = start(sink.clone(), 0, fast_config());
    sink.stall(true);
    let seq = journal.append(&put("doc.json", b"{\"edit\":1}")).unwrap();
    let mut wait = journal.durable(seq);
    assert!(resolve_within(&mut wait, Duration::from_millis(300)).is_none());
    assert_eq!(file_sink.head(), JournalSeq(0));
    assert!(journal.durable_seq() < seq);
    sink.stall(false);
    assert_eq!(
        resolve_within(&mut wait, Duration::from_secs(10)),
        Some(DurableAck::Committed)
    );
    // At the moment it resolved, the sink already held the batch.
    assert!(file_sink.head() >= seq);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn durable_survives_a_sink_that_fails_and_then_recovers() {
    let dir = temp_dir("recovers");
    let file_sink = open_sink(&dir);
    let sink = FaultySink::new(file_sink.clone());
    let journal = start(sink.clone(), 0, fast_config());
    sink.fail_next(4);
    let seq = journal.append(&put("doc.json", b"{\"edit\":2}")).unwrap();
    assert_eq!(
        journal.wait_durable(seq, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    assert!(sink.attempts() >= 5, "{} attempts", sink.attempts());
    assert_eq!(all_batches(&*file_sink, 0).len(), 1);
    assert_eq!(journal.status().last_error, None);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_lost_reply_is_answered_by_the_retry_and_never_stored_twice() {
    let dir = temp_dir("lost-reply");
    let file_sink = open_sink(&dir);
    let sink = FaultySink::new(file_sink.clone());
    let journal = start(sink.clone(), 0, fast_config());
    sink.lose_next_reply(1);
    let seq = journal.append(&put("doc.json", b"{\"edit\":3}")).unwrap();
    assert_eq!(
        journal.wait_durable(seq, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    assert_eq!(
        sink.outcomes(),
        vec![Ok(AppendOutcome::Committed), Ok(AppendOutcome::Duplicate)]
    );
    assert_eq!(all_batches(&*file_sink, 0).len(), 1);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_epoch_mismatch_is_terminal() {
    let dir = temp_dir("fenced");
    let file_sink = open_sink(&dir);
    file_sink.claim_epoch(1).unwrap();
    let journal = start(file_sink.clone(), 1, fast_config());
    let before = journal.append(&put("before.json", b"1")).unwrap();
    assert_eq!(
        journal.wait_durable(before, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    // The authority starts a successor while this process still runs (the 08-21 shape).
    file_sink.claim_epoch(2).unwrap();
    let after = journal.append(&put("after.json", b"2")).unwrap();
    match journal.wait_durable(after, Duration::from_secs(10)) {
        WaitOutcome::Failed(reason) => assert!(reason.contains("fenced"), "{reason}"),
        other => panic!("expected a terminal failure, got {other:?}"),
    }
    assert!(journal.status().failure.is_some());
    assert!(matches!(
        journal.append(&put("later.json", b"3")),
        Err(JournalError::Failed(_))
    ));
    assert!(matches!(
        journal.seal_and_ship(Duration::from_secs(1)),
        Err(JournalError::Failed(_))
    ));
    assert!(matches!(journal.admission(), Admission::Failed(_)));
    assert!(matches!(
        resolve_within(journal.durable(after), Duration::from_secs(1)),
        Some(DurableAck::Failed(_))
    ));
    // Nothing of the stale process reached the sink after the takeover.
    assert_eq!(file_sink.head(), before);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

/// The lag bound fires while the one request in flight still hangs, and clears once the sink
/// answers. Lag is a function of the clock (computed when the status is read or published),
/// not a flag the shipper sets: the shipper is blocked inside `sink.append` for the whole
/// stall, and the status and its watchers must know anyway.
#[test]
fn the_lag_bound_fires_and_clears() {
    let dir = temp_dir("lag");
    let file_sink = open_sink(&dir);
    let sink = FaultySink::new(file_sink.clone());
    let lag_bound = Duration::from_millis(200);
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            lag_bound,
            ..fast_config()
        },
    );
    let mut status = journal.subscribe();
    sink.stall(true);
    let started = Instant::now();
    let seq = journal.append(&put("typing.bin", b"keystrokes")).unwrap();
    assert!(wait_until(Duration::from_secs(5), || status
        .borrow_and_update()
        .lagging));
    assert!(started.elapsed() >= lag_bound, "{:?}", started.elapsed());
    assert!(journal.status().lagging);
    assert!(matches!(journal.admission(), Admission::Lagging { .. }));
    // All of it while the first request is still out and hanging.
    assert_eq!(sink.attempts(), 1);
    assert_eq!(file_sink.head(), JournalSeq(0));
    sink.stall(false);
    assert_eq!(
        journal.wait_durable(seq, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    assert!(wait_until(Duration::from_secs(5), || !journal
        .status()
        .lagging));
    assert_eq!(journal.admission(), Admission::Open);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

/// A watcher is woken (not merely able to poll) when the lag bound passes while the sink
/// still hangs: `changed()` resolves with `lagging` set, the request is still the first one
/// out, and nothing has reached the sink. Before the clock reaches the bound, no lagging
/// status is published.
#[test]
fn a_subscriber_is_notified_of_lag_while_the_sink_still_hangs() {
    let dir = temp_dir("lag-notify");
    let file_sink = open_sink(&dir);
    let sink = FaultySink::new(file_sink.clone());
    let lag_bound = Duration::from_millis(800);
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            lag_bound,
            ..fast_config()
        },
    );
    let mut status = journal.subscribe();
    sink.stall(true);
    let started = Instant::now();
    journal.append(&put("typing.bin", b"keystrokes")).unwrap();
    assert!(wait_until(Duration::from_secs(5), || sink.attempts() == 1));
    // No status says `lagging` before the clock reaches the bound.
    let early = status.borrow_and_update().lagging;
    assert!(
        !early || started.elapsed() >= lag_bound,
        "lagging published after {:?}",
        started.elapsed()
    );
    let notified = super::block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if status.changed().await.is_err() {
                    return None;
                }
                let current = status.borrow_and_update().clone();
                if current.lagging {
                    return Some((started.elapsed(), current));
                }
            }
        })
        .await
        .ok()
        .flatten()
    });
    let (elapsed, seen) = notified.expect("a lagging status was published while the sink hung");
    assert!(elapsed >= lag_bound, "published lagging after {elapsed:?}");
    assert!(seen.durable < seen.issued, "{seen:?}");
    // The sink is still hanging on the same first request.
    assert_eq!(sink.attempts(), 1);
    assert_eq!(sink.max_in_flight(), 1);
    assert_eq!(file_sink.head(), JournalSeq(0));
    sink.stall(false);
    assert!(wait_until(Duration::from_secs(10), || !journal
        .status()
        .lagging));
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn seal_and_ship_waits_for_every_batch() {
    let dir = temp_dir("seal-ship");
    let file_sink = open_sink(&dir);
    let journal = start(
        file_sink.clone(),
        0,
        JournalConfig {
            frame_delay: Duration::from_secs(60),
            ..fast_config()
        },
    );
    let mut last = JournalSeq(0);
    for index in 0..20 {
        last = journal.append(&put(&format!("s{index}"), b"z")).unwrap();
    }
    journal.seal_and_ship(Duration::from_secs(10)).unwrap();
    assert_eq!(file_sink.head(), last);
    assert_eq!(journal.durable_seq(), last);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

/// The October pilot (`native-fencing-observation.json`, case `renew_outage`): a write
/// returned 200 while durable flushing was fenced. Here the sink is unreachable for well
/// past the lag bound: the write must never be reported durable, the journal must say it
/// lags, and the write becomes durable only once the sink is back.
#[test]
fn pilot_lost_edit_a_write_is_never_reported_durable_while_the_sink_is_unreachable() {
    let dir = temp_dir("pilot-file");
    let file_sink = open_sink(&dir);
    let sink = FaultySink::new(file_sink.clone());
    let journal = start(
        sink.clone(),
        0,
        JournalConfig {
            lag_bound: Duration::from_millis(300),
            ..fast_config()
        },
    );
    sink.set_unreachable(true);
    let seq = journal
        .append(&put(
            "graphs/g/documents/d/document.json",
            b"{\"edit\":\"lost?\"}",
        ))
        .unwrap();
    let mut wait = journal.durable(seq);
    assert!(resolve_within(&mut wait, Duration::from_millis(1500)).is_none());
    assert_eq!(
        journal.wait_durable(seq, Duration::from_millis(200)),
        WaitOutcome::TimedOut
    );
    assert!(journal.durable_seq() < seq);
    assert!(journal.status().lagging);
    assert!(journal.status().last_error.is_some());
    assert!(matches!(journal.admission(), Admission::Lagging { .. }));
    assert_eq!(file_sink.head(), JournalSeq(0));
    assert!(
        sink.attempts() > 3,
        "the shipper kept retrying: {}",
        sink.attempts()
    );
    sink.set_unreachable(false);
    assert_eq!(
        resolve_within(&mut wait, Duration::from_secs(10)),
        Some(DurableAck::Committed)
    );
    assert!(file_sink.head() >= seq);
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_record_that_cannot_be_encoded_becomes_a_barrier_not_a_hole() {
    let dir = temp_dir("unencodable");
    let file_sink = open_sink(&dir);
    let journal = start(file_sink.clone(), 0, fast_config());
    let ok = journal.append(&put("ok.json", b"1")).unwrap();
    // An offset past the frame header's integer range cannot be encoded.
    let bytes = b"x".to_vec();
    let bad = journal
        .append(&[Record::write_at("log.jsonl", u64::MAX, &bytes)])
        .unwrap();
    assert_eq!(journal.status().barrier, Some(bad.0));
    assert_eq!(
        journal.wait_durable(ok, Duration::from_secs(10)),
        WaitOutcome::Durable
    );
    let after = journal.append(&put("after.json", b"2")).unwrap();
    assert_eq!(
        journal.wait_durable(after, Duration::from_millis(300)),
        WaitOutcome::TimedOut
    );
    let records = all_records(&*file_sink, 0);
    assert!(matches!(records.last(), Some((seq, Record::IngestBarrier { .. })) if *seq == bad.0));
    journal.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn only_an_unavailable_sink_is_retried() {
    assert!(SinkError::Unavailable("x".into()).is_retryable());
    assert!(!SinkError::Conflict("x".into()).is_retryable());
    assert!(!SinkError::Corrupt("x".into()).is_retryable());
    assert!(!SinkError::Fenced {
        current: Some(2),
        detail: "x".into()
    }
    .is_retryable());
}

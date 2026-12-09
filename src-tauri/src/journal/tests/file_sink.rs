//! The file sink: contiguity, idempotent appends, the epoch fence, truncation and
//! compaction, chunked batches, and what survives a cut at every byte.

use std::fs;
use std::path::Path;

use garden_ledger::OriginId;

use super::super::file_sink::{FileSink, FileSinkOptions, SINK_FILE};
use super::super::record::{encode_records, Record};
use super::super::sink::{AppendOutcome, Batch, Fence, JournalSink, SinkError};
use super::{all_batches, temp_dir};
use crate::durable_plane::JournalSeq;

fn batch(first: u64, records: &[Record<'_>], epoch: u64) -> Batch {
    let bytes = encode_records(&OriginId("journal".to_string()), first, 1, records).unwrap();
    Batch {
        first_seq: JournalSeq(first),
        last_seq: JournalSeq(first + records.len() as u64 - 1),
        epoch,
        sealed_ms: 42,
        bytes,
    }
}

fn puts(prefix: &str, count: usize) -> Vec<Record<'static>> {
    (0..count)
        .map(|index| {
            Record::File(super::super::record::FileOp::Put {
                path: format!("{prefix}/{index}.json").into(),
                bytes: format!("{{\"n\":{index}}}").into_bytes().into(),
            })
        })
        .collect()
}

fn fence(epoch: u64) -> Fence {
    Fence::new(epoch, "holder")
}

#[test]
fn appends_are_contiguous_idempotent_and_survive_a_reopen() {
    let dir = temp_dir("sink-basic");
    let sink = FileSink::open(&dir).unwrap();
    let one = batch(1, &puts("a", 3), 0);
    let two = batch(4, &puts("b", 2), 0);
    assert_eq!(sink.append(&fence(0), &one), Ok(AppendOutcome::Committed));
    // The same batch again (a retry after a lost reply) is a duplicate, not a second copy.
    assert_eq!(sink.append(&fence(0), &one), Ok(AppendOutcome::Duplicate));
    // A gap and an overlap with different bytes are refused.
    assert!(matches!(
        sink.append(&fence(0), &batch(5, &puts("c", 1), 0)),
        Err(SinkError::Conflict(_))
    ));
    assert!(matches!(
        sink.append(&fence(0), &batch(1, &puts("other", 3), 0)),
        Err(SinkError::Conflict(_))
    ));
    assert_eq!(sink.append(&fence(0), &two), Ok(AppendOutcome::Committed));
    assert_eq!(sink.head(), JournalSeq(5));
    drop(sink);

    let reopened = FileSink::open(&dir).unwrap();
    assert_eq!(reopened.head(), JournalSeq(5));
    let read = all_batches(&reopened, 0);
    assert_eq!(read.len(), 2);
    assert_eq!(read[0].bytes, one.bytes);
    assert_eq!(read[1].bytes, two.bytes);
    assert_eq!(read[1].first_seq, JournalSeq(4));
    // Reading after a sequence returns only later batches.
    assert_eq!(all_batches(&reopened, 3).len(), 1);
    assert_eq!(all_batches(&reopened, 5).len(), 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_epoch_cannot_append_or_truncate() {
    let dir = temp_dir("sink-epoch");
    let sink = FileSink::open(&dir).unwrap();
    sink.claim_epoch(1).unwrap();
    assert_eq!(
        sink.append(&fence(1), &batch(1, &puts("a", 1), 1)),
        Ok(AppendOutcome::Committed)
    );
    // The authority starts a successor.
    sink.claim_epoch(2).unwrap();
    assert!(matches!(
        sink.append(&fence(1), &batch(2, &puts("a", 1), 1)),
        Err(SinkError::Fenced {
            current: Some(2),
            ..
        })
    ));
    assert!(matches!(
        sink.truncate(&fence(1), JournalSeq(1)),
        Err(SinkError::Fenced { .. })
    ));
    // An epoch can only move up.
    assert!(sink.claim_epoch(2).is_err());
    assert!(sink.claim_epoch(1).is_err());
    assert_eq!(
        sink.append(&fence(2), &batch(2, &puts("b", 1), 2)),
        Ok(AppendOutcome::Committed)
    );
    drop(sink);
    let reopened = FileSink::open(&dir).unwrap();
    assert_eq!(reopened.epoch(), 2);
    assert_eq!(reopened.head(), JournalSeq(2));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn truncation_drops_covered_batches_and_moves_the_floor() {
    let dir = temp_dir("sink-truncate");
    let sink = FileSink::open(&dir).unwrap();
    for first in [1u64, 3, 5, 7] {
        sink.append(&fence(0), &batch(first, &puts("t", 2), 0))
            .unwrap();
    }
    sink.truncate(&fence(0), JournalSeq(4)).unwrap();
    assert_eq!(sink.floor(), JournalSeq(4));
    assert_eq!(sink.batch_count(), 2);
    // Idempotent, and a lower watermark changes nothing.
    sink.truncate(&fence(0), JournalSeq(4)).unwrap();
    sink.truncate(&fence(0), JournalSeq(2)).unwrap();
    assert_eq!(sink.floor(), JournalSeq(4));
    // A batch at or below the floor is covered; the next one must follow the head.
    assert_eq!(
        sink.append(&fence(0), &batch(3, &puts("t", 2), 0)),
        Ok(AppendOutcome::Covered)
    );
    // A checkpoint can cover records the sink never received: the next batch then starts
    // above the floor.
    sink.truncate(&fence(0), JournalSeq(12)).unwrap();
    assert_eq!(sink.batch_count(), 0);
    assert!(matches!(
        sink.append(&fence(0), &batch(9, &puts("t", 1), 0)),
        Ok(AppendOutcome::Covered) | Err(SinkError::Conflict(_))
    ));
    assert_eq!(
        sink.append(&fence(0), &batch(13, &puts("u", 2), 0)),
        Ok(AppendOutcome::Committed)
    );
    drop(sink);
    let reopened = FileSink::open(&dir).unwrap();
    assert_eq!(reopened.floor(), JournalSeq(12));
    assert_eq!(reopened.head(), JournalSeq(14));
    let read = all_batches(&reopened, 0);
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].first_seq, JournalSeq(13));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn compaction_rewrites_the_file_and_keeps_every_live_batch() {
    let dir = temp_dir("sink-compact");
    let sink = FileSink::open_with(
        &dir,
        FileSinkOptions {
            sync: false,
            ..FileSinkOptions::default()
        },
    )
    .unwrap();
    sink.claim_epoch(3).unwrap();
    // About 5 MiB of batches, so dropping most of them passes the compaction threshold.
    let payload = vec![0xabu8; 256 * 1024];
    let mut first = 1u64;
    for _ in 0..20 {
        let record = Record::File(super::super::record::FileOp::Put {
            path: "big/blob.bin".into(),
            bytes: payload.clone().into(),
        });
        sink.append(&fence(3), &batch(first, &[record], 3)).unwrap();
        first += 1;
    }
    let before = fs::metadata(sink.path()).unwrap().len();
    sink.truncate(&fence(3), JournalSeq(18)).unwrap();
    let after = fs::metadata(sink.path()).unwrap().len();
    assert!(after < before / 4, "compacted {before} to {after}");
    let live = all_batches(&sink, 0);
    assert_eq!(
        live.iter()
            .map(|batch| batch.first_seq.0)
            .collect::<Vec<_>>(),
        vec![19, 20]
    );
    sink.append(&fence(3), &batch(21, &puts("after", 1), 3))
        .unwrap();
    drop(sink);
    let reopened = FileSink::open(&dir).unwrap();
    assert_eq!(reopened.epoch(), 3);
    assert_eq!(reopened.floor(), JournalSeq(18));
    assert_eq!(reopened.head(), JournalSeq(21));
    assert_eq!(all_batches(&reopened, 0).len(), 3);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_batch_larger_than_a_frame_is_stored_in_chunks() {
    let dir = temp_dir("sink-chunks");
    let options = FileSinkOptions {
        sync: true,
        chunk_bytes: 1024,
    };
    let sink = FileSink::open_with(&dir, options).unwrap();
    let big = batch(1, &puts("chunked", 60), 0);
    assert!(big.bytes.len() > 4 * 1024, "{} bytes", big.bytes.len());
    sink.append(&fence(0), &big).unwrap();
    let second = batch(61, &puts("after", 60), 0);
    sink.append(&fence(0), &second).unwrap();
    drop(sink);
    let reopened = FileSink::open_with(&dir, options).unwrap();
    let read = all_batches(&reopened, 0);
    assert_eq!(read.len(), 2);
    assert_eq!(read[0].bytes, big.bytes);
    assert_eq!(read[1].bytes, second.bytes);
    drop(reopened);

    // Cut inside the chunks of the second big batch: the chunks without their batch
    // frame are an append that never finished, and are dropped whole.
    let file = dir.join(SINK_FILE);
    let full = fs::read(&file).unwrap();
    let sink = FileSink::open_with(&dir, options).unwrap();
    let first_end = sink.committed_extents()[0].1;
    drop(sink);
    let copy = temp_dir("sink-chunks-cut");
    fs::create_dir_all(&copy).unwrap();
    fs::write(copy.join(SINK_FILE), &full[..first_end as usize + 1500]).unwrap();
    let cut = FileSink::open_with(&copy, options).unwrap();
    assert_eq!(cut.head(), JournalSeq(60));
    assert_eq!(all_batches(&cut, 0).len(), 1);
    assert_eq!(fs::metadata(copy.join(SINK_FILE)).unwrap().len(), first_end);
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&copy);
}

fn copy_cut(source: &Path, name: &str, len: usize) -> std::path::PathBuf {
    let bytes = fs::read(source.join(SINK_FILE)).unwrap();
    let copy = temp_dir(name);
    fs::create_dir_all(&copy).unwrap();
    fs::write(copy.join(SINK_FILE), &bytes[..len]).unwrap();
    copy
}

#[test]
fn a_cut_at_any_byte_keeps_exactly_the_batches_whose_commit_frame_is_whole() {
    let dir = temp_dir("sink-cut");
    let sink = FileSink::open(&dir).unwrap();
    sink.claim_epoch(1).unwrap();
    let mut first = 1u64;
    for count in [1usize, 3, 2, 5, 1] {
        sink.append(&fence(1), &batch(first, &puts("cut", count), 1))
            .unwrap();
        first += count as u64;
    }
    let extents = sink.committed_extents();
    let len = fs::metadata(sink.path()).unwrap().len() as usize;
    drop(sink);
    let scratch = FileSinkOptions {
        sync: false,
        ..FileSinkOptions::default()
    };
    for cut in 0..=len {
        let copy = copy_cut(&dir, "sink-cut-copy", cut);
        let reopened = FileSink::open_with(&copy, scratch).unwrap();
        let expected = extents
            .iter()
            .filter(|(_, end)| *end as usize <= cut)
            .map(|(last, _)| last.0)
            .max()
            .unwrap_or(0);
        assert_eq!(reopened.head(), JournalSeq(expected), "cut at {cut}");
        // The torn tail is gone from the file, so the next append lands after the last
        // whole batch.
        let kept = extents
            .iter()
            .filter(|(_, end)| *end as usize <= cut)
            .map(|(_, end)| *end)
            .max();
        if let Some(kept) = kept {
            assert_eq!(
                fs::metadata(reopened.path()).unwrap().len(),
                kept,
                "cut at {cut}"
            );
        }
        drop(reopened);
        let _ = fs::remove_dir_all(&copy);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn damage_before_valid_frames_is_refused_not_cut() {
    let dir = temp_dir("sink-damage");
    let sink = FileSink::open(&dir).unwrap();
    sink.append(&fence(0), &batch(1, &puts("d", 2), 0)).unwrap();
    sink.append(&fence(0), &batch(3, &puts("d", 2), 0)).unwrap();
    let path = sink.path().to_path_buf();
    drop(sink);
    let mut bytes = fs::read(&path).unwrap();
    // A flipped byte inside the first batch's frame, with the second batch whole after it.
    bytes[40] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(FileSink::open(&dir), Err(SinkError::Corrupt(_))));
    let _ = fs::remove_dir_all(&dir);
}

/// As strict as the graph's Durable Object: an epoch claimed for one holder refuses another
/// holder of the same epoch, and the claim (holder included) survives reopening the file.
#[test]
fn a_claim_for_a_holder_fences_another_holder_of_the_same_epoch() {
    let dir = temp_dir("holder");
    let sink = FileSink::open(&dir).unwrap();
    sink.claim(3, "holder-a").unwrap();
    let mine = Fence::new(3, "holder-a");
    let other = Fence::new(3, "holder-b");
    assert_eq!(
        sink.append(&mine, &batch(1, &puts("a", 1), 3)).unwrap(),
        AppendOutcome::Committed
    );
    assert!(matches!(
        sink.append(&other, &batch(2, &puts("b", 1), 3)),
        Err(SinkError::Fenced { .. })
    ));
    assert!(matches!(
        sink.truncate(&other, JournalSeq(1)),
        Err(SinkError::Fenced { .. })
    ));
    drop(sink);
    let reopened = FileSink::open(&dir).unwrap();
    assert_eq!(reopened.holder().as_deref(), Some("holder-a"));
    assert!(matches!(
        reopened.append(&other, &batch(2, &puts("b", 1), 3)),
        Err(SinkError::Fenced { .. })
    ));
    assert_eq!(
        reopened.append(&mine, &batch(2, &puts("b", 1), 3)).unwrap(),
        AppendOutcome::Committed
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A truncation never passes the committed checkpoint's journal watermark, so it can never drop
/// a batch no checkpoint holds.
#[test]
fn a_truncation_is_clamped_to_the_committed_checkpoint() {
    let dir = temp_dir("clamp");
    let covered = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let reading = covered.clone();
    let sink = FileSink::open(&dir)
        .unwrap()
        .with_checkpoint_watermark(Box::new(move || {
            let watermark = reading.load(std::sync::atomic::Ordering::SeqCst);
            Ok((watermark > 0).then_some(watermark))
        }));
    sink.claim(1, "holder").unwrap();
    let fence = Fence::new(1, "holder");
    sink.append(&fence, &batch(1, &puts("a", 2), 1)).unwrap();
    sink.append(&fence, &batch(3, &puts("b", 2), 1)).unwrap();
    sink.append(&fence, &batch(5, &puts("c", 2), 1)).unwrap();
    // No checkpoint yet: nothing goes.
    sink.truncate(&fence, JournalSeq(4)).unwrap();
    assert_eq!(sink.floor(), JournalSeq(0));
    assert_eq!(sink.batch_count(), 3);
    // A checkpoint covering 2: a truncation through 4 stops at 2.
    covered.store(2, std::sync::atomic::Ordering::SeqCst);
    sink.truncate(&fence, JournalSeq(4)).unwrap();
    assert_eq!(sink.floor(), JournalSeq(2));
    assert_eq!(sink.batch_count(), 2);
    covered.store(6, std::sync::atomic::Ordering::SeqCst);
    sink.truncate(&fence, JournalSeq(6)).unwrap();
    assert_eq!(sink.floor(), JournalSeq(6));
    assert_eq!(sink.batch_count(), 0);
    let _ = fs::remove_dir_all(&dir);
}

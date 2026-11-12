//! Records: every kind round-trips through the ledger frame codec; versions, kinds and
//! paths this build does not accept are refused; batches must be dense.

use std::borrow::Cow;
use std::collections::BTreeMap;

use garden_ledger::frame;
use garden_ledger::{Event, FrameError, Header, Hlc, Mode, OriginId};
use serde_json::json;

use super::super::record::{
    decode_batch, decode_record, encode_records, FileOp, Record, RecordError, RECORD_VERSION,
};

fn origin() -> OriginId {
    OriginId("journal".to_string())
}

fn every_kind() -> Vec<Record<'static>> {
    vec![
        Record::Ydoc {
            room: "graphs/g/ydocs/documents/d/update-v1.bin".into(),
            update: Cow::Owned(vec![1, 2, 3, 4]),
        },
        Record::Ledger {
            dir: "graphs/g/ledger/emporium".into(),
            origin: "cell-0123456789abcdef".into(),
            frames: Cow::Owned(vec![7; 40]),
        },
        Record::File(FileOp::Put {
            path: "graphs/g/graph.json".into(),
            bytes: Cow::Owned(b"{\"name\":\"g\"}".to_vec()),
        }),
        Record::File(FileOp::PutPart {
            path: "graphs/g/artifacts/a/original/file.pdf".into(),
            offset: 4,
            total: 8,
            bytes: Cow::Owned(vec![5; 4]),
        }),
        Record::File(FileOp::WriteAt {
            path: "worklog/crdt-operations.jsonl".into(),
            offset: 120,
            bytes: Cow::Owned(b"{\"op\":1}\n".to_vec()),
        }),
        Record::File(FileOp::Remove {
            path: "graphs/g/documents/d/document.json".into(),
        }),
        Record::File(FileOp::RemoveTree {
            path: "graphs/g/restore-points/rp-1".into(),
        }),
        Record::StoreBatch {
            store: "graphs/g/store.oxigraph".into(),
            counter: 7,
            ingest_epoch: 1,
            batch: Cow::Owned(vec![0; 557]),
        },
        Record::IngestBarrier {
            store: Some("graphs/g/store.oxigraph".into()),
            ingest_epoch: Some(2),
        },
        Record::IngestBarrier {
            store: None,
            ingest_epoch: None,
        },
        Record::Checkpoint { watermark: 41 },
    ]
}

#[test]
fn every_kind_round_trips_through_the_ledger_frame_codec() {
    let records = every_kind();
    let bytes = encode_records(&origin(), 10, 1_700_000_000_000, &records).unwrap();
    let last = 10 + records.len() as u64 - 1;
    let decoded = decode_batch(10, last, &bytes).unwrap();
    assert_eq!(decoded.len(), records.len());
    for (index, (decoded, record)) in decoded.iter().zip(&records).enumerate() {
        assert_eq!(decoded.seq, 10 + index as u64);
        assert_eq!(&decoded.record, record);
    }
    // Each record is an ordinary ledger frame: the codec reads it and the header says what
    // the journal wrote.
    let first = frame::decode(&bytes).unwrap();
    assert_eq!(first.header.vocab, "garden.journal");
    assert_eq!(first.header.origin, origin());
    assert_eq!(first.header.seq, 10);
    assert_eq!(first.header.mode, Mode::Other("journal.ydoc".to_string()));
    assert_eq!(first.header.extra["jv"], json!(RECORD_VERSION));
    assert_eq!(first.payload, vec![1, 2, 3, 4]);
}

#[test]
fn borrowed_and_owned_records_encode_the_same() {
    let update = vec![9u8; 33];
    let borrowed = vec![Record::ydoc("ydocs/workspace/update-v1.bin", &update)];
    let owned: Vec<Record<'static>> = borrowed.iter().cloned().map(Record::into_owned).collect();
    assert_eq!(
        encode_records(&origin(), 1, 5, &borrowed).unwrap(),
        encode_records(&origin(), 1, 5, &owned).unwrap()
    );
}

fn header(mode: &str, extra: BTreeMap<String, serde_json::Value>, payload: &[u8]) -> Header {
    Header {
        v: frame::VERSION,
        origin: origin(),
        seq: 1,
        hlc: Hlc { ms: 1, count: 0 },
        witness: "garden:journal".to_string(),
        vocab: "garden.journal".to_string(),
        subjects: Vec::new(),
        mode: Mode::Other(mode.to_string()),
        payload_hash: frame::payload_hash(payload),
        payload_len: payload.len() as u32,
        txn: None,
        sig: None,
        extra,
    }
}

fn framed(header: Header, payload: &[u8]) -> Vec<u8> {
    frame::encode(&Event {
        header,
        payload: payload.to_vec(),
    })
    .unwrap()
}

#[test]
fn a_newer_record_version_is_refused_not_guessed_at() {
    let mut extra = BTreeMap::new();
    extra.insert("jv".to_string(), json!(RECORD_VERSION + 1));
    extra.insert("path".to_string(), json!("graphs/g/graph.json"));
    let bytes = framed(header("journal.remove", extra, b""), b"");
    assert_eq!(
        decode_record(&bytes).unwrap_err(),
        RecordError::Version(RECORD_VERSION + 1)
    );
}

#[test]
fn a_newer_frame_version_is_refused_by_the_codec() {
    let bytes = encode_records(&origin(), 1, 1, &[Record::remove("a")]).unwrap();
    let decoded = frame::decode(&bytes).unwrap();
    let canonical = frame::canonical_header_bytes(&decoded.header).unwrap();
    let text = String::from_utf8(canonical).unwrap();
    assert!(text.contains("\"v\":1,"), "{text}");
    let newer = text.replace("\"v\":1,", "\"v\":2,");
    let bytes = frame::assemble(newer.as_bytes(), b"").unwrap();
    assert_eq!(
        decode_record(&bytes).unwrap_err(),
        RecordError::Frame(FrameError::Version(2))
    );
}

#[test]
fn a_frame_that_is_not_a_journal_record_is_refused() {
    let bytes = framed(header("journal.remove", BTreeMap::new(), b""), b"");
    assert_eq!(
        decode_record(&bytes).unwrap_err(),
        RecordError::MissingVersion
    );
}

#[test]
fn an_unknown_kind_is_refused() {
    let mut extra = BTreeMap::new();
    extra.insert("jv".to_string(), json!(RECORD_VERSION));
    let bytes = framed(header("journal.teleport", extra, b""), b"");
    assert_eq!(
        decode_record(&bytes).unwrap_err(),
        RecordError::UnknownKind("journal.teleport".to_string())
    );
}

#[test]
fn a_path_that_leaves_the_profile_is_refused() {
    for path in [
        "../outside",
        "/etc/passwd",
        "",
        "./graphs",
        "graphs/../../x",
    ] {
        let mut extra = BTreeMap::new();
        extra.insert("jv".to_string(), json!(RECORD_VERSION));
        extra.insert("path".to_string(), json!(path));
        let bytes = framed(header("journal.put", extra, b"x"), b"x");
        assert_eq!(
            decode_record(&bytes).unwrap_err(),
            RecordError::Path(path.to_string()),
            "{path:?}"
        );
    }
}

#[test]
fn a_torn_record_is_short() {
    let bytes = encode_records(&origin(), 1, 1, &[Record::remove("a")]).unwrap();
    for cut in 0..bytes.len() {
        assert!(
            matches!(
                decode_record(&bytes[..cut]),
                Err(RecordError::Frame(FrameError::Short { .. }))
            ),
            "cut at {cut}"
        );
    }
}

#[test]
fn a_batch_must_be_dense_from_first_to_last() {
    let records = vec![
        Record::remove("a"),
        Record::remove("b"),
        Record::remove("c"),
    ];
    let bytes = encode_records(&origin(), 5, 1, &records).unwrap();
    assert!(decode_batch(5, 7, &bytes).is_ok());
    assert_eq!(
        decode_batch(4, 6, &bytes).unwrap_err(),
        RecordError::Sequence {
            expected: 4,
            found: 5
        }
    );
    assert!(matches!(
        decode_batch(5, 8, &bytes),
        Err(RecordError::Sequence { .. })
    ));
}

#[test]
fn a_large_put_becomes_parts_that_rebuild_the_file() {
    let bytes: Vec<u8> = (0..10u8).collect();
    let records = Record::put_with_part_size("big.bin".into(), &bytes, 4);
    assert_eq!(records.len(), 3);
    let mut rebuilt = Vec::new();
    for (index, record) in records.iter().enumerate() {
        match record {
            Record::File(FileOp::PutPart {
                path,
                offset,
                total,
                bytes: part,
            }) => {
                assert_eq!(path, "big.bin");
                assert_eq!(*offset, index as u64 * 4);
                assert_eq!(*total, 10);
                assert_eq!(*offset as usize, rebuilt.len());
                rebuilt.extend_from_slice(part);
            }
            other => panic!("expected a part, got {other:?}"),
        }
    }
    assert_eq!(rebuilt, bytes);
    assert_eq!(
        Record::put_with_part_size("small".into(), &bytes, 10).len(),
        1
    );
}

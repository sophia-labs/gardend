//! Store batches (storage change 9, `docs/rdf-journal.md`): the record codec carries a batch the
//! patched store's write tap really handed on; replaying the batches of an ordered suffix onto a
//! copy of the store taken in the middle of it (a checkpoint) gives the source store, quad for
//! quad, from the copy's own position, from below it (over-replay), twice in a row, and onto an
//! empty store; skipping one batch does not (the comparison can fail); a batch larger than a
//! journal batch travels as `journal.part` records and replays whole.
//!
//! Real RocksDB stores in real temporary directories, the real tap, a real file sink, the real
//! shipper and replay. Nothing is mocked. `cargo test --lib journal::tests::store::`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use garden_ledger::OriginId;
use oxigraph::io::{RdfFormat, RdfParser};
use oxigraph::model::{GraphName, GraphNameRef, Literal, NamedNode, NamedNodeRef, Quad};
use oxigraph::store::{Store, WriteTapEvent, WriteTapSink};

use super::super::record::{decode_record, encode_records, Record};
use super::super::replay::{replay, Appliers};
use super::super::sink::{Batch, Fence, JournalSink};
use super::super::JournalConfig;
use super::{all_records, fast_config, open_sink, start, temp_dir};
use crate::durable_plane::{DurableAck, JournalSeq};

const STORE: &str = "graphs/g/store.oxigraph";
const PAGE: usize = 64 * 1024;

/// Replay marks the stores it writes in the process-wide dirty bookkeeping: hold the durability
/// tests' serial, as every test that moves that bookkeeping does.
fn serial() -> MutexGuard<'static, ()> {
    crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A batch the tap handed on: its counter, its ingest epoch and its bytes.
type Tapped = Arc<Mutex<Vec<(u64, u64, Vec<u8>)>>>;

/// A real store at `dir` with the write tap on it, recording every written batch.
fn tapped_store(dir: &Path) -> (Store, Tapped) {
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    let store = Store::open(dir).expect("open a real store");
    let log: Tapped = Arc::new(Mutex::new(Vec::new()));
    let sink_log = Arc::clone(&log);
    let sink: WriteTapSink = Arc::new(move |event: WriteTapEvent<'_>| {
        if let WriteTapEvent::Written {
            counter,
            ingest_epoch,
            batch,
        } = event
        {
            sink_log
                .lock()
                .unwrap()
                .push((counter, ingest_epoch, batch.to_vec()));
        }
        Ok(())
    });
    store.set_write_tap(sink, 0).expect("set the write tap");
    (store, log)
}

fn named(iri: &str) -> NamedNode {
    NamedNode::new_unchecked(iri)
}

fn quad(subject: usize, object: &str, graph: &str) -> Quad {
    Quad::new(
        named(&format!("urn:example:s{subject}")),
        named("urn:example:p"),
        Literal::new_simple_literal(object),
        GraphName::NamedNode(named(graph)),
    )
}

/// Every quad of `store`, by named graph (the default graph as `DEFAULT`).
fn by_graph(store: &Store) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for quad in store.iter() {
        let quad = quad.expect("read a quad");
        let graph = match &quad.graph_name {
            GraphName::DefaultGraph => "DEFAULT".to_string(),
            other => other.to_string(),
        };
        out.entry(graph).or_default().insert(format!(
            "{} {} {}",
            quad.subject, quad.predicate, quad.object
        ));
    }
    out
}

/// The store a profile's replay left at `STORE`, read and closed.
fn replayed(profile: &Path) -> BTreeMap<String, BTreeSet<String>> {
    let store = Store::open_read_only(profile.join(STORE)).expect("open the replayed store");
    let quads = by_graph(&store);
    drop(store);
    quads
}

/// A copy of the RocksDB checkpoint at `checkpoint` as the store of a fresh profile.
fn profile_from(checkpoint: &Path, name: &str) -> PathBuf {
    let profile = temp_dir(name);
    let target = profile.join(STORE);
    fs::create_dir_all(&target).unwrap();
    for entry in fs::read_dir(checkpoint).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
    }
    profile
}

/// The tapped batches as one sink batch of `journal.store` records, sequences `1..=n`.
fn sink_of(
    batches: &[(u64, u64, Vec<u8>)],
    name: &str,
) -> (PathBuf, Arc<super::super::file_sink::FileSink>) {
    let dir = temp_dir(name);
    let sink = open_sink(&dir);
    let records: Vec<Record<'_>> = batches
        .iter()
        .map(|(counter, epoch, bytes)| Record::store_batch(STORE, *counter, *epoch, bytes))
        .collect();
    let bytes = encode_records(&OriginId("journal".to_string()), 1, 1, &records).unwrap();
    sink.append(
        &Fence::new(0, "holder"),
        &Batch {
            first_seq: JournalSeq(1),
            last_seq: JournalSeq(records.len() as u64),
            epoch: 0,
            sealed_ms: 1,
            bytes,
        },
    )
    .expect("append the batch");
    (dir, sink)
}

/// Writes of every shape a cell makes: SPARQL `INSERT DATA` with blank nodes, `INSERT ... WHERE`
/// with `STRUUID()` and `RAND()`, `DELETE/INSERT ... WHERE`, `DELETE WHERE`, a Turtle load, single
/// quad inserts and removes, a graph clear, a transaction.
fn write_round(store: &Store, round: usize) {
    let graph = format!("urn:example:g{}", round % 3);
    store
        .update(&format!(
            "INSERT DATA {{ GRAPH <{graph}> {{ <urn:example:r{round}> <urn:example:p> _:b{round} . \
             _:b{round} <urn:example:q> \"round {round}\" }} }}"
        ))
        .expect("insert data");
    store
        .update(&format!(
            "INSERT {{ GRAPH <urn:example:fresh> {{ <urn:example:u{round}> <urn:example:p> ?id ; \
             <urn:example:q> ?r }} }} WHERE {{ BIND(STRUUID() AS ?id) BIND(RAND() AS ?r) }}"
        ))
        .expect("insert where");
    let turtle: String = (0..40)
        .map(|index| format!("<urn:example:t{round}-{index}> <urn:example:p> \"{index}\" .\n"))
        .collect();
    store
        .load_from_slice(
            RdfParser::from_format(RdfFormat::Turtle)
                .with_default_graph(NamedNodeRef::new_unchecked("urn:example:loaded")),
            turtle.as_bytes(),
        )
        .expect("load turtle");
    store
        .insert(&quad(round, "single", &graph))
        .expect("insert");
    if round > 0 {
        store
            .remove(&quad(
                round - 1,
                "single",
                &format!("urn:example:g{}", (round - 1) % 3),
            ))
            .expect("remove");
        store
            .update(&format!(
                "DELETE {{ GRAPH <urn:example:loaded> {{ ?s ?p ?o }} }} \
                 INSERT {{ GRAPH <urn:example:moved> {{ ?s ?p ?o }} }} \
                 WHERE {{ GRAPH <urn:example:loaded> {{ ?s ?p ?o \
                 FILTER(STRSTARTS(STR(?s), \"urn:example:t{}-1\")) }} }}",
                round - 1
            ))
            .expect("delete/insert where");
        store
            .update(&format!(
                "DELETE WHERE {{ GRAPH <urn:example:fresh> {{ <urn:example:u{}> ?p ?o }} }}",
                round - 1
            ))
            .expect("delete where");
    }
    if round % 4 == 3 {
        store
            .clear_graph(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
                "urn:example:moved",
            )))
            .expect("clear a graph");
    }
    let mut transaction = store.start_transaction().expect("a transaction");
    transaction.insert(&quad(1000 + round, "in a transaction", "urn:example:tx"));
    transaction.remove(&quad(999 + round, "in a transaction", "urn:example:tx"));
    transaction.commit().expect("commit the transaction");
}

/// A tapped batch, encoded as a `journal.store` record and read back, is the same record, and
/// applying the decoded bytes to an empty store reproduces what the batch wrote.
#[test]
fn a_tapped_batch_round_trips_through_the_record_codec() {
    let _serial = serial();
    let root = temp_dir("store-codec");
    let (source, log) = tapped_store(&root.join("source").join(STORE));
    write_round(&source, 0);
    let batches = log.lock().unwrap().clone();
    assert!(
        batches.len() >= 4,
        "every write was tapped: {}",
        batches.len()
    );
    let counters: Vec<u64> = batches.iter().map(|(counter, _, _)| *counter).collect();
    assert_eq!(counters, (1..=batches.len() as u64).collect::<Vec<_>>());

    let target = Store::open(root.join("target")).expect("an empty store");
    for (index, (counter, epoch, bytes)) in batches.iter().enumerate() {
        let record = Record::store_batch(STORE, *counter, *epoch, bytes);
        let framed = encode_records(
            &OriginId("journal".to_string()),
            index as u64 + 1,
            1,
            &[record.clone()],
        )
        .unwrap();
        let decoded = decode_record(&framed).expect("decode the record");
        assert_eq!(decoded.seq, index as u64 + 1);
        assert_eq!(decoded.record, record.into_owned());
        let Record::StoreBatch { batch, .. } = decoded.record else {
            panic!("a store record decodes as one");
        };
        target.apply_batch(&batch).expect("apply the decoded batch");
    }
    assert_eq!(by_graph(&target), by_graph(&source));
    assert!(
        target.apply_batch(&[0u8; 8]).is_err(),
        "shorter than a batch header"
    );
    drop((source, target));
    let _ = fs::remove_dir_all(&root);
}

/// The replay property (oxigraph-tap-experiment.md cases A, C, G and J, here through the
/// journal's own record codec, sink and replay): a checkpoint of the store taken in the middle of
/// the writes, with every batch above its position replayed, equals the source; so does replay
/// from below its position, replay run twice, and replay of everything onto no store at all; a
/// replay that skips a batch does not.
#[test]
fn store_batches_replay_idempotently_over_a_checkpoint_of_the_store() {
    let _serial = serial();
    let root = temp_dir("store-replay");
    let (source, log) = tapped_store(&root.join("source").join(STORE));
    for round in 0..4 {
        write_round(&source, round);
    }
    // The checkpoint's position: the tap counter read before the backup (it may under-claim).
    let position = source.write_counter();
    let checkpoint = root.join("checkpoint");
    source.backup(&checkpoint).expect("a RocksDB checkpoint");
    for round in 4..9 {
        write_round(&source, round);
    }
    let expected = by_graph(&source);
    let batches = log.lock().unwrap().clone();
    assert_eq!(batches.len() as u64, source.write_counter());
    assert!(position >= 8 && (position as usize) < batches.len());
    // One record per batch, sequence = counter (the tap started at 0).
    let (sink_dir, sink) = sink_of(&batches, "store-replay-sink");

    // From the checkpoint's own position.
    let exact = profile_from(&checkpoint, "store-replay-exact");
    let report = replay(
        &*sink,
        JournalSeq(position),
        &Appliers::for_profile(&exact),
        PAGE,
    )
    .expect("replay above the checkpoint");
    assert_eq!(report.applied_through, JournalSeq(batches.len() as u64));
    assert_eq!(replayed(&exact), expected, "replay above the checkpoint");
    // Again, onto what the first replay left: nothing changes.
    replay(
        &*sink,
        JournalSeq(position),
        &Appliers::for_profile(&exact),
        PAGE,
    )
    .expect("replay again");
    assert_eq!(replayed(&exact), expected, "replay run twice");

    // From below the checkpoint's position: batches it already holds are applied again.
    let under = profile_from(&checkpoint, "store-replay-under");
    replay(
        &*sink,
        JournalSeq(position - 5),
        &Appliers::for_profile(&under),
        PAGE,
    )
    .expect("replay from below");
    assert_eq!(replayed(&under), expected, "over-replay");

    // Everything onto a profile with no store: the store is created and filled.
    let empty = temp_dir("store-replay-empty");
    replay(&*sink, JournalSeq(0), &Appliers::for_profile(&empty), PAGE).expect("replay all");
    assert_eq!(replayed(&empty), expected, "replay onto no store");

    // The negative control: skipping one batch above the checkpoint is seen.
    let skipped = profile_from(&checkpoint, "store-replay-skipped");
    replay(
        &*sink,
        JournalSeq(position + 3),
        &Appliers::for_profile(&skipped),
        PAGE,
    )
    .expect("replay with a hole");
    assert_ne!(replayed(&skipped), expected, "the comparison can fail");

    drop(source);
    for dir in [root, sink_dir, exact, under, empty, skipped] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// A store batch larger than a journal batch (8 MiB in production; 64 KiB here) travels through
/// the real shipper as `journal.part` records, and replay joins them and applies the batch whole.
#[test]
fn a_store_batch_larger_than_a_journal_batch_travels_as_parts_and_replays_whole() {
    let _serial = serial();
    let root = temp_dir("store-parts");
    let (source, log) = tapped_store(&root.join("source").join(STORE));
    let turtle: String = (0..2_000)
        .map(|index| format!("<urn:example:big{index}> <urn:example:p> \"value {index}\" .\n"))
        .collect();
    source
        .load_from_slice(RdfParser::from_format(RdfFormat::Turtle), turtle.as_bytes())
        .expect("one large load");
    let batches = log.lock().unwrap().clone();
    assert_eq!(batches.len(), 1, "one load is one batch");
    let spill = 64 * 1024;
    assert!(
        batches[0].2.len() > 4 * spill,
        "{} bytes",
        batches[0].2.len()
    );

    let sink_dir = temp_dir("store-parts-sink");
    let sink = open_sink(&sink_dir);
    sink.claim_epoch(1).unwrap();
    let journal = start(
        sink.clone(),
        1,
        JournalConfig {
            spill_bytes: spill,
            max_batch_bytes: spill / 2,
            ..fast_config()
        },
    );
    let (counter, epoch, bytes) = &batches[0];
    let seq = journal
        .append_store_batch(STORE, *counter, *epoch, bytes)
        .expect("append the store batch");
    assert_eq!(
        super::resolve_within(journal.durable(seq), Duration::from_secs(20)),
        Some(DurableAck::Committed)
    );
    let records = all_records(&*sink, 0);
    assert!(records.len() > 4, "the record travelled in parts");
    assert!(records
        .iter()
        .all(|(_, record)| matches!(record, Record::Part { .. })));
    for batch in super::all_batches(&*sink, 0) {
        assert!(
            batch.bytes.len() <= spill + 1024,
            "no batch passes the spill size"
        );
    }
    journal.shutdown();

    let profile = temp_dir("store-parts-profile");
    let report = replay(
        &*sink,
        JournalSeq(0),
        &Appliers::for_profile(&profile),
        PAGE,
    )
    .expect("replay the parts");
    assert_eq!(report.dropped_parts, 0);
    assert_eq!(replayed(&profile), by_graph(&source));
    drop(source);
    for dir in [root, sink_dir, profile] {
        let _ = fs::remove_dir_all(dir);
    }
}

/// Which stores the journal carries follows the profile's classes: a graph's store and the
/// constitution are authority; the profile catalogue is derived; a staged graph is process-local.
#[test]
fn the_journal_carries_the_stores_the_classes_call_authority() {
    use crate::journal::plane::store_journaled;
    assert!(store_journaled("graphs/g/store.oxigraph"));
    assert!(store_journaled("omphalos"));
    assert!(!store_journaled("metadata.oxigraph"));
    assert!(!store_journaled(".graph-staging/g-0123/store.oxigraph"));
    assert!(!store_journaled(".graph-trash/g-0123/store.oxigraph"));
}

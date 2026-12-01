//! The RDF stores through the journal, end to end (storage change 9, `docs/rdf-journal.md`).
//!
//! A real joined plane (directory object store, pointer file, file journal sink) on a real
//! profile; the graph store opened where the engine opens it (`rdf_store_service::open_graph_store`,
//! which puts the write tap on it); real SPARQL updates, loads, transactions and bulk loads. The
//! kill is the joined plane's (`durable_plane::joined::tests`, "The kill"): the journal is shut down
//! at once, the hooks let go, the disk is never read again. A fresh disk is then hydrated and
//! replayed, and its store is compared with the source, quad for quad, per named graph.
//!
//! `cargo test --lib durable_plane::store_tap_tests::`

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, MutexGuard};
use std::time::Duration;

use oxigraph::io::{RdfFormat, RdfParser};
use oxigraph::model::{GraphName, GraphNameRef, Literal, NamedNode, NamedNodeRef, Quad};
use oxigraph::store::Store;

use super::joined::{JoinedConfig, JoinedPlane};
use super::object::layout::Layout;
use super::object::manifest::GraphBinding;
use super::object::pointer::{CheckpointPointer, FilePointer};
use super::object::{Endpoint, ObjectPlaneConfig};
use super::{hooks, JournalSeq, NoRooms, PlaneSelection};
use crate::cell_durability::FlushAttemptOutcome;
use crate::cell_durability_trace::FlushTrigger;
use crate::journal::file_sink::FileSink;
use crate::journal::record::Record;
use crate::journal::JournalConfig;

const STORE: &str = "graphs/g1/store.oxigraph";

fn serial() -> MutexGuard<'static, ()> {
    crate::cell_durability::durability_test_serial()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    crate::app_runtime::async_runtime::block_on(future)
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn journal_config() -> JournalConfig {
    JournalConfig {
        waiter_delay: Duration::from_millis(1),
        frame_delay: Duration::from_millis(20),
        lag_bound: Duration::from_secs(30),
        retry_initial: Duration::from_millis(5),
        retry_max: Duration::from_millis(50),
        ..JournalConfig::default()
    }
}

/// The objects, the pointer and the journal of one graph, which outlive every process. The sink
/// is opened once and shared, as the graph's Durable Object is.
struct Cloud(PathBuf, Arc<FileSink>);

impl Cloud {
    fn new(name: &str) -> Cloud {
        let root =
            std::env::temp_dir().join(format!("garden-rdfj-{name}-{}", uuid::Uuid::new_v4()));
        let sink = Arc::new(FileSink::open(&root.join("journal")).expect("open the sink"));
        Cloud(root, sink)
    }

    fn config(&self, epoch: u64) -> JoinedConfig {
        JoinedConfig {
            object: ObjectPlaneConfig {
                store: Endpoint::Local(self.0.join("objects")),
                store_token: None,
                pointer: Endpoint::Local(self.0.join("pointer.json")),
                pointer_token: None,
                graph: GraphBinding {
                    owner: "owner-test".into(),
                    graph_id: "g1".into(),
                    generation: 1,
                },
                epoch,
                holder: format!("holder-{epoch}"),
                state_dir: None,
                layout: Layout::default(),
                cold_hydrate: Default::default(),
            },
            sink: Endpoint::Local(self.0.join("journal")),
            sink_token: None,
        }
    }

    fn disk(&self, name: &str) -> PathBuf {
        self.0.join(format!("disk-{name}")).join("profile")
    }

    fn pointer_watermark(&self) -> Option<u64> {
        FilePointer::new(self.0.join("pointer.json"))
            .read()
            .expect("read the pointer")
            .and_then(|record| record.journal_watermark)
    }
}

impl Drop for Cloud {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One process on one disk: its plane (hooks activated for its profile) and its graph store,
/// opened as the engine opens it.
struct Cell {
    plane: JoinedPlane,
    profile: PathBuf,
}

impl Cell {
    /// The authority admits `epoch` in the sink and the pointer, the plane opens over the shared
    /// sink, and boots: hydrate and replay through the plane selection, as gardend boots.
    fn boot(cloud: &Cloud, epoch: u64, disk: &str) -> Cell {
        cloud
            .1
            .claim_epoch(epoch)
            .expect("admit the epoch in the journal");
        FilePointer::new(cloud.0.join("pointer.json"))
            .claim(epoch, &format!("holder-{epoch}"))
            .expect("admit the epoch in the pointer");
        let plane = JoinedPlane::assemble(cloud.config(epoch), cloud.1.clone(), journal_config())
            .expect("assemble the plane");
        plane.register_rooms(Arc::new(NoRooms));
        plane.set_reply_timeouts(Duration::from_secs(20), Duration::from_secs(60));
        let profile = cloud.disk(disk);
        PlaneSelection::Object(plane.clone())
            .hydrate_and_replay(&profile)
            .expect("hydrate and replay");
        Cell { plane, profile }
    }

    fn graph_dir(&self) -> PathBuf {
        self.profile.join("graphs").join("g1")
    }

    /// The graph store, from the engine's cache (the write tap is on it).
    fn store(&self) -> Arc<Store> {
        std::fs::create_dir_all(self.graph_dir()).unwrap();
        crate::rdf_store_service::open_graph_store(&self.graph_dir()).expect("open the store")
    }

    /// What a reply waits for: every record issued so far committed (or, behind a barrier,
    /// covered by a checkpoint).
    fn settle(&self) {
        assert_eq!(
            block_on(hooks::reply_wait(&self.profile)),
            Some(Ok(())),
            "the journal did not take everything written so far"
        );
    }

    fn checkpoint(
        &self,
    ) -> Result<(crate::cell_durability::FlushOutcome, FlushAttemptOutcome), String> {
        crate::cell_durability::checkpoint_forced_through(
            &self.plane,
            &self.profile,
            FlushTrigger::ManualForced,
        )
    }

    /// Every record the sink holds now, in order.
    fn records(&self) -> Vec<(u64, Record<'static>)> {
        let page = self
            .plane
            .sink()
            .read_after(JournalSeq(0), usize::MAX / 2)
            .expect("read the sink");
        let mut out = Vec::new();
        for batch in &page.batches {
            for decoded in batch.records().expect("decode a batch") {
                out.push((decoded.seq, decoded.record));
            }
        }
        out
    }

    /// The kill: the journal abandons what it has not shipped, the hooks let go, the store
    /// handle leaves the cache, the disk is never read again.
    fn kill(self, store: Arc<Store>) {
        self.plane.journal_handle().shutdown();
        self.plane.deactivate_hooks();
        crate::rdf_store_service::evict_graph_store(&self.graph_dir()).expect("evict");
        drop(store);
        drop(self);
    }

    /// The graph store a hydrate and replay left on this disk, read and closed.
    fn recovered(&self) -> BTreeMap<String, BTreeSet<String>> {
        let store =
            Store::open_read_only(self.profile.join(STORE)).expect("open the recovered store");
        let quads = by_graph(&store);
        drop(store);
        quads
    }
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

/// Every quad of `store`, by named graph.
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

fn turtle(prefix: &str, count: usize) -> String {
    (0..count)
        .map(|index| {
            format!("<urn:example:{prefix}{index}> <urn:example:p> \"{prefix} {index}\" .\n")
        })
        .collect()
}

/// Every kind of write the engine's RDF writers make, through the store they write.
fn every_kind(store: &Store, round: &str) {
    store
        .update(&format!(
            "INSERT DATA {{ GRAPH <urn:example:user> {{ <urn:example:{round}> <urn:example:p> _:b . \
             _:b <urn:example:q> \"{round}\" }} }}"
        ))
        .expect("sparql INSERT DATA");
    store
        .update(&format!(
            "INSERT {{ GRAPH <urn:example:user> {{ <urn:example:{round}-id> <urn:example:p> ?id }} }} \
             WHERE {{ BIND(STRUUID() AS ?id) }}"
        ))
        .expect("sparql INSERT WHERE");
    store
        .load_from_slice(
            RdfParser::from_format(RdfFormat::Turtle)
                .with_default_graph(NamedNodeRef::new_unchecked("urn:example:loaded")),
            turtle(round, 30).as_bytes(),
        )
        .expect("rdf_load (one transaction)");
    store
        .update(&format!(
            "DELETE {{ GRAPH <urn:example:loaded> {{ ?s ?p ?o }} }} \
             INSERT {{ GRAPH <urn:example:moved> {{ ?s ?p ?o }} }} \
             WHERE {{ GRAPH <urn:example:loaded> {{ ?s ?p ?o \
             FILTER(STRSTARTS(STR(?s), \"urn:example:{round}1\")) }} }}"
        ))
        .expect("sparql DELETE/INSERT WHERE");
    store
        .insert(&quad(1, round, "urn:example:single"))
        .expect("insert");
    store
        .remove(&quad(2, "gone", "urn:example:single"))
        .expect("remove");
    let mut transaction = store.start_transaction().expect("a transaction");
    transaction.insert(&quad(3, round, "urn:example:tx"));
    transaction.commit().expect("commit");
}

/// Every RDF write, journaled at its commit and replayed onto an empty disk, gives the source
/// store back, per named graph; the journal holds them as `journal.store` records of the graph's
/// store, in the store's commit order.
#[test]
fn every_rdf_write_is_journaled_and_replays_onto_an_empty_disk() {
    let _serial = serial();
    let cloud = Cloud::new("empty-disk");
    let one = Cell::boot(&cloud, 1, "one");
    let store = one.store();
    store
        .insert(&quad(2, "gone", "urn:example:single"))
        .expect("a quad the next writes remove");
    every_kind(&store, "a");
    every_kind(&store, "b");
    store
        .clear_graph(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
            "urn:example:moved",
        )))
        .expect("clear a graph");
    one.settle();

    let records = one.records();
    let counters: Vec<u64> = records
        .iter()
        .filter_map(|(_, record)| match record {
            Record::StoreBatch { store, counter, .. } if store == STORE => Some(*counter),
            _ => None,
        })
        .collect();
    assert!(
        counters.len() >= 12,
        "every write is a record: {counters:?}"
    );
    assert!(
        counters.windows(2).all(|pair| pair[0] < pair[1]),
        "the journal's order is the store's commit order: {counters:?}"
    );
    let expected = by_graph(&store);
    assert!(expected.contains_key("<urn:example:user>"));
    one.kill(store);

    let two = Cell::boot(&cloud, 2, "two");
    assert_eq!(two.recovered(), expected);
    two.plane.journal_handle().shutdown();
    two.plane.deactivate_hooks();
}

/// Replay over a checkpoint taken between the writes is exact; and a process that recovered
/// that way, then checkpoints, keeps what replay put in its store (the replayed store is marked
/// dirty: carrying the hydrated copy forward would lose the replayed batches when the journal is
/// truncated to the new checkpoint).
#[test]
fn replay_over_a_checkpoint_is_exact_and_the_next_checkpoint_keeps_it() {
    let _serial = serial();
    let cloud = Cloud::new("checkpoint");
    let one = Cell::boot(&cloud, 1, "one");
    let store = one.store();
    store
        .insert(&quad(2, "gone", "urn:example:single"))
        .expect("a quad the next writes remove");
    every_kind(&store, "a");
    one.settle();
    let (_, attempt) = one.checkpoint().expect("a checkpoint between the writes");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    let watermark = cloud.pointer_watermark().expect("a journal watermark");
    every_kind(&store, "b");
    store
        .update("DELETE WHERE { GRAPH <urn:example:user> { <urn:example:a> ?p ?o } }")
        .expect("delete what the checkpoint holds");
    store
        .clear_graph(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
            "urn:example:tx",
        )))
        .expect("clear a graph the checkpoint holds");
    one.settle();
    assert!(one
        .records()
        .iter()
        .any(|(seq, record)| *seq > watermark && matches!(record, Record::StoreBatch { .. })));
    let expected = by_graph(&store);
    one.kill(store);

    let two = Cell::boot(&cloud, 2, "two");
    assert_eq!(two.recovered(), expected, "checkpoint plus replay");
    // The recovered process opens the store as the engine does and checkpoints with no new
    // write: the replayed store must be in that checkpoint, not the hydrated copy.
    let reopened = two.store();
    let (_, attempt) = two.checkpoint().expect("the recovered process checkpoints");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert!(cloud.pointer_watermark().unwrap() > watermark);
    two.kill(reopened);

    let three = Cell::boot(&cloud, 3, "three");
    assert_eq!(
        three.recovered(),
        expected,
        "the second checkpoint holds it"
    );
    three.plane.journal_handle().shutdown();
    three.plane.deactivate_hooks();
}

/// A bulk load during a checkpoint's capture cannot be undone by replay
/// (`oxigraph-tap-experiment.md` case I). The capture is paused after the journal cut; a write
/// removes a quad (its record falls after the cut) and a bulk load puts it back (no record, a
/// barrier). The capture then holds both. Published with the cut's watermark, a crash would
/// replay the removal over the capture and lose the bulk-loaded quad, silently. The plane
/// abandons that attempt (the store change was counted before it happened) and the funnel takes
/// the checkpoint again, after the barrier; recovery then equals the source.
///
/// Remove the check in `JournaledPlane::checkpoint` and this test fails twice: the watermark
/// stays below the barrier, and the recovered store lacks `s5`.
#[test]
fn a_bulk_load_during_a_capture_is_never_undone_by_replay() {
    let _serial = serial();
    let cloud = Cloud::new("ingest-race");
    let one = Cell::boot(&cloud, 1, "one");
    // This test decides when checkpoints run: hold the plane's one checkpoint request.
    assert!(one.plane.claim_checkpoint_request());
    let store = one.store();
    for index in 0..20 {
        store
            .insert(&quad(index, "seed", "urn:example:bulk"))
            .expect("seed");
    }
    one.settle();

    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    crate::cell_durability::install_rdf_store_enumeration_pause_for_test(reached_tx, release_rx);
    let plane = one.plane.clone();
    let profile = one.profile.clone();
    let checkpoint = std::thread::spawn(move || {
        crate::cell_durability::checkpoint_forced_through(
            &plane,
            &profile,
            FlushTrigger::ManualForced,
        )
    });
    reached_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the capture reached its store enumeration");
    store
        .remove(&quad(5, "seed", "urn:example:bulk"))
        .expect("a removal after the cut");
    let mut loader = store.bulk_loader();
    loader
        .load_quads([
            quad(5, "seed", "urn:example:bulk"),
            quad(100, "bulk", "urn:example:bulk"),
        ])
        .expect("bulk load");
    loader.commit().expect("commit the bulk load");
    let barrier = one
        .plane
        .journal_handle()
        .status()
        .barrier
        .expect("the ingest stands in a barrier");
    release_tx.send(()).expect("release the capture");
    let (_, attempt) = checkpoint
        .join()
        .expect("the checkpoint thread")
        .expect("the checkpoint, taken again after the abandoned attempt");
    assert_eq!(attempt, FlushAttemptOutcome::Published);
    assert!(
        cloud.pointer_watermark().unwrap() >= barrier,
        "the published checkpoint lies after the bulk load's barrier"
    );
    store
        .insert(&quad(200, "after", "urn:example:bulk"))
        .expect("a write after the checkpoint");
    one.settle();
    let expected = by_graph(&store);
    assert!(expected["<urn:example:bulk>"].contains("<urn:example:s5> <urn:example:p> \"seed\""));
    one.kill(store);

    let two = Cell::boot(&cloud, 2, "two");
    assert_eq!(two.recovered(), expected);
    two.plane.journal_handle().shutdown();
    two.plane.deactivate_hooks();
}

/// A batch above the store batch limit is not carried as a record: a barrier stands for it,
/// raised and owed a checkpoint at the write, and its reply waits for that checkpoint; recovery
/// then holds it.
#[test]
fn an_oversized_batch_stands_in_a_barrier_and_is_durable_once_a_checkpoint_covers_it() {
    let _serial = serial();
    let cloud = Cloud::new("oversized");
    let one = Cell::boot(&cloud, 1, "one");
    one.plane.set_store_batch_limit(4 * 1024);
    assert!(one.plane.claim_checkpoint_request());
    let store = one.store();
    store
        .insert(&quad(1, "small", "urn:example:small"))
        .expect("a small write");
    one.settle();
    store
        .load_from_slice(
            RdfParser::from_format(RdfFormat::Turtle)
                .with_default_graph(NamedNodeRef::new_unchecked("urn:example:large")),
            turtle("large", 300).as_bytes(),
        )
        .expect("a load larger than the limit");
    let barrier = one
        .plane
        .journal_handle()
        .status()
        .barrier
        .expect("a barrier stands for the large batch");
    // The barrier's own batch ships at once; what follows it is held.
    assert!(wait_until(Duration::from_secs(20), || {
        one
        .records()
        .iter()
        .any(|(seq, record)| *seq == barrier
            && matches!(record, Record::IngestBarrier { store: Some(path), .. } if path == STORE))
    }));
    let records = one.records();
    assert!(records.iter().all(|(_, record)| match record {
        Record::StoreBatch { batch, .. } => batch.len() <= 4 * 1024,
        _ => true,
    }));
    one.plane.release_checkpoint_request();
    one.settle();
    assert!(cloud.pointer_watermark().unwrap() >= barrier);
    let expected = by_graph(&store);
    assert_eq!(expected["<urn:example:large>"].len(), 300);
    one.kill(store);

    let two = Cell::boot(&cloud, 2, "two");
    assert_eq!(two.recovered(), expected);
    two.plane.journal_handle().shutdown();
    two.plane.deactivate_hooks();
}

/// A store under the profile that the classes do not call authority (a staged graph) is not
/// journaled; the graph's own store is.
#[test]
fn a_staged_store_is_not_journaled() {
    let _serial = serial();
    let cloud = Cloud::new("staged");
    let one = Cell::boot(&cloud, 1, "one");
    let staged_dir = one.profile.join(".graph-staging").join("g1-0123");
    std::fs::create_dir_all(&staged_dir).unwrap();
    let staged = crate::rdf_store_service::open_graph_store(&staged_dir).expect("staged store");
    staged
        .insert(&quad(1, "staged", "urn:example:staged"))
        .expect("a staged write");
    let store = one.store();
    store
        .insert(&quad(1, "live", "urn:example:live"))
        .expect("a live write");
    one.settle();
    let stores: BTreeSet<String> = one
        .records()
        .into_iter()
        .filter_map(|(_, record)| match record {
            Record::StoreBatch { store, .. } => Some(store.into_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(stores, BTreeSet::from([STORE.to_string()]));
    crate::rdf_store_service::evict_graph_store(&staged_dir).expect("evict the staged store");
    drop(staged);
    one.kill(store);
}

//! The live count must agree with a fresh index scan, including writes
//! bypassing Garden's graph registry.
use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
use oxigraph::store::{Store, WriteTapEvent};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Barrier, Mutex};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("quad-count-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn open(&self) -> Store {
        Store::open(&self.0).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn quad(index: usize, named: bool) -> Quad {
    Quad::new(
        NamedNode::new(format!("urn:sample:{index}")).unwrap(),
        NamedNode::new("urn:sample:tag").unwrap(),
        Literal::new_simple_literal("A synthetic record"),
        if named {
            NamedNode::new("urn:sample:records").unwrap().into()
        } else {
            GraphName::DefaultGraph
        },
    )
}

fn check(store: &Store, expected: usize) {
    let scanned = store.iter().map(Result::unwrap).count();
    assert_eq!(scanned, expected);
    if let Some(value) = store.cached_len() {
        assert_eq!(value, scanned);
    }
    assert_eq!(store.len().unwrap(), scanned);
    assert_eq!(store.cached_len(), Some(scanned));
}

#[test]
fn exact_for_duplicate_absent_and_overwritten_keys_in_both_graphs() {
    let dir = Scratch::new();
    let store = dir.open();
    check(&store, 0);
    let named = quad(0, true);
    let default = quad(0, false);
    store
        .extend([named.clone(), default.clone(), named.clone()])
        .unwrap();
    assert_eq!(store.cached_len(), Some(2));
    store.remove(&quad(1, true)).unwrap();
    store.insert(&named).unwrap();
    assert_eq!(store.clone().cached_len(), Some(2));
    let mut tx = store.start_transaction().unwrap();
    tx.remove(&named);
    tx.insert(&named);
    tx.remove(&default);
    tx.remove(&default);
    assert_eq!(tx.len().unwrap(), 1);
    assert_eq!(store.len().unwrap(), 2);
    tx.commit().unwrap();
    assert_eq!(store.cached_len(), Some(1));
    check(&store, 1);
    let mut abandoned = store.start_transaction().unwrap();
    abandoned.clear().unwrap();
    assert_eq!(abandoned.len().unwrap(), 0);
    drop(abandoned);
    check(&store, 1);
    store.clear_graph(&named.graph_name).unwrap();
    check(&store, 0);
}

#[test]
fn equivalent_persistent_encodings_count_as_one_key() {
    let dir = Scratch::new();
    let store = dir.open();
    check(&store, 0);
    let mut a = quad(1, true);
    let mut b = a.clone();
    let integer = NamedNode::new("http://www.w3.org/2001/XMLSchema#integer").unwrap();
    a.object = Literal::new_typed_literal("01", integer.clone()).into();
    b.object = Literal::new_typed_literal("1", integer).into();
    store.extend([a.clone(), b.clone()]).unwrap();
    assert_eq!(store.cached_len(), Some(1));
    check(&store, 1);
    store.remove(&a).unwrap();
    store.remove(&b).unwrap();
    assert_eq!(store.cached_len(), Some(0));
    check(&store, 0);
}

#[test]
fn a_readable_transaction_can_predate_another_committed_write() {
    let dir = Scratch::new();
    let store = dir.open();
    check(&store, 0);
    let mut tx = store.start_transaction().unwrap();
    tx.insert(&quad(1, true));
    tx.remove(&quad(2, true));
    store
        .extend([quad(1, true), quad(2, true), quad(3, false)])
        .unwrap();
    assert_eq!(store.cached_len(), Some(3));
    assert_eq!(tx.len().unwrap(), 1);
    tx.commit().unwrap();
    assert_eq!(store.cached_len(), Some(2));
    check(&store, 2);
}

#[test]
fn tracking_budget_scales_with_the_scan_and_counts_distinct_keys_only() {
    let dir = Scratch::new();
    let store = dir.open();
    store.extend((0..8192).map(|i| quad(i, true))).unwrap();
    check(&store, 8192);
    let mut tx = store.start_transaction().unwrap();
    for index in 0..128 {
        for _ in 0..2 {
            tx.insert(&quad(index, false));
        }
    }
    tx.commit().unwrap();
    assert_eq!(store.cached_len(), Some(8320));
    check(&store, 8320);
    store.extend((0..160).map(|i| quad(i, false))).unwrap();
    assert_eq!(store.cached_len(), None);
    check(&store, 8352);
}

#[test]
fn range_deletes_large_batches_sst_ingest_and_reopen_recount() {
    let dir = Scratch::new();
    let store = dir.open();
    check(&store, 0);
    store.extend((0..160).map(|n| quad(n, n % 2 == 0))).unwrap();
    assert_eq!(store.cached_len(), None);
    check(&store, 160);
    store.clear_graph(&GraphName::DefaultGraph).unwrap();
    assert_eq!(store.cached_len(), None);
    check(&store, 80);
    let mut loader = store.bulk_loader().with_num_threads(2);
    loader
        .load_quads([quad(0, true), quad(1, false), quad(161, true)])
        .unwrap();
    loader.commit().unwrap();
    assert_eq!(store.cached_len(), None);
    check(&store, 82);
    drop(store);
    let store = dir.open();
    assert_eq!(store.cached_len(), None);
    check(&store, 82);
    store.clear().unwrap();
    check(&store, 0);
}

#[test]
fn mixed_bulk_indexes_validate_and_exports_match_uncached_iteration() {
    use oxigraph::io::{RdfFormat, RdfSerializer};
    use oxigraph::model::{BlankNode, Triple};

    let dir = Scratch::new();
    let store = dir.open();
    check(&store, 0);
    let mut input: Vec<_> = (0..512).map(|i| quad(i, i % 3 != 0)).collect();
    input.push(quad(1, true)); // Duplicate in one SST.
    let g = BlankNode::new("blankSource").unwrap();
    let iri = NamedNode::new("urn:sample:embedded").unwrap();
    let nested = Triple::new(iri.clone(), iri.clone(), iri.clone());
    input.push(Quad::new(
        iri.clone(),
        iri.clone(),
        Triple::new(iri.clone(), iri.clone(), nested),
        g,
    ));
    let expected: HashSet<_> = input.iter().cloned().collect();
    let mut loader = store.bulk_loader().with_num_threads(2);
    loader.load_quads(input).unwrap();
    loader.commit().unwrap();
    check(&store, expected.len());
    store.validate().unwrap();
    assert_eq!(
        store.iter().map(Result::unwrap).collect::<HashSet<_>>(),
        expected
    );

    let mut manual = RdfSerializer::from_format(RdfFormat::NQuads).for_writer(Vec::new());
    for quad in store.iter() {
        manual.serialize_quad(&quad.unwrap()).unwrap();
    }
    assert_eq!(
        store.dump_to_writer(RdfFormat::NQuads, Vec::new()).unwrap(),
        manual.finish().unwrap(),
    );
    let named = quad(1, true).graph_name;
    let mut manual = RdfSerializer::from_format(RdfFormat::NTriples).for_writer(Vec::new());
    for quad in store.quads_for_pattern(None, None, None, Some(named.as_ref())) {
        manual.serialize_triple(quad.unwrap().as_ref()).unwrap();
    }
    assert_eq!(
        store
            .dump_graph_to_writer(named.as_ref(), RdfFormat::NTriples, Vec::new())
            .unwrap(),
        manual.finish().unwrap(),
    );
}

#[test]
fn large_write_only_batches_replay_with_all_graphs_and_dictionary_values() {
    let source_dir = Scratch::new();
    let dest_dir = Scratch::new();
    let source = source_dir.open();
    let dest = dest_dir.open();
    check(&source, 0);
    check(&dest, 0);
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let output = Arc::clone(&bytes);
    source
        .set_write_tap(
            Arc::new(move |event| {
                if let WriteTapEvent::Written { batch, .. } = event {
                    *output.lock().unwrap() = batch.to_vec();
                }
                Ok(())
            }),
            0,
        )
        .unwrap();
    let expected: HashSet<_> = (0..512)
        .map(|i| {
            let mut value = quad(i, true);
            value.graph_name = NamedNode::new(format!("urn:graph:{}", i / 32))
                .unwrap()
                .into();
            value.object = Literal::new_simple_literal(format!(
                "Entry {} {}",
                i % 19,
                "x".repeat(if i % 13 == 0 { 320 } else { 48 })
            ))
            .into();
            value
        })
        .collect();
    let mut input: Vec<_> = expected.iter().cloned().collect();
    input.sort_by_key(|q| q.graph_name.to_string());
    source.extend(input).unwrap();
    dest.apply_batch(&bytes.lock().unwrap()).unwrap();
    for store in [&source, &dest] {
        store.validate().unwrap();
        check(store, expected.len());
        assert_eq!(store.named_graphs().map(Result::unwrap).count(), 16);
        assert_eq!(
            store.iter().map(Result::unwrap).collect::<HashSet<_>>(),
            expected
        );
    }
}

#[test]
fn refused_writes_post_commit_failures_and_replayed_batches() {
    let source_dir = Scratch::new();
    let dest_dir = Scratch::new();
    let source = source_dir.open();
    let dest = dest_dir.open();
    check(&source, 0);
    check(&dest, 0);
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let output = Arc::clone(&bytes);
    source
        .set_write_tap(
            Arc::new(move |event| {
                if let WriteTapEvent::Written { batch, .. } = event {
                    *output.lock().unwrap() = batch.to_vec();
                    return Err("synthetic journal failure".to_owned());
                }
                Ok(())
            }),
            0,
        )
        .unwrap();
    assert!(source.insert(&quad(0, true)).is_err());
    assert_eq!(source.cached_len(), None);
    check(&source, 1);
    for _ in 0..2 {
        dest.apply_batch(&bytes.lock().unwrap()).unwrap();
        assert_eq!(dest.cached_len(), None);
        check(&dest, 1);
    }
    dest.set_write_tap(Arc::new(|_| Err("synthetic refusal".to_owned())), 0)
        .unwrap();
    assert!(dest.insert(&quad(4, false)).is_err());
    assert_eq!(dest.cached_len(), Some(1));
    check(&dest, 1);
}

#[test]
fn a_deterministic_mixed_edit_trace_matches_a_set_after_every_commit() {
    let dir = Scratch::new();
    let store = dir.open();
    let mut model = HashSet::new();
    let mut seed = 79_u32;
    check(&store, 0);
    for _ in 0..128 {
        let mut tx = store.start_transaction().unwrap();
        for _ in 0..8 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let index = (seed >> 16) as usize % 32;
            let named = seed & 0x1000 != 0;
            if seed & 0x8000 != 0 {
                tx.insert(&quad(index, named));
                model.insert((index, named));
            } else {
                tx.remove(&quad(index, named));
                model.remove(&(index, named));
            }
        }
        tx.commit().unwrap();
        assert_eq!(store.cached_len(), Some(model.len()));
        check(&store, model.len());
    }
}

#[test]
fn competing_writers_and_readers_cannot_publish_a_stale_count() {
    let dir = Scratch::new();
    let store = dir.open();
    check(&store, 0);
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        for worker in 0..3 {
            let store = store.clone();
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for n in 0..32 {
                    store
                        .extend([quad(n, true), quad(n + 32 * worker, false)])
                        .unwrap();
                    store.len().unwrap();
                }
            });
        }
        barrier.wait();
        let mut last = 0;
        for _ in 0..64 {
            let next = store.len().unwrap();
            assert!(next >= last && next <= 128);
            last = next;
        }
    });
    check(&store, 128);
}

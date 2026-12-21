//! A signal can close journal admission in the workspace debounce window.
//! Keep the update through a restart, without exhausting the drain budget.

use super::*;
use crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator;
use crate::crdt_engine::rooms::run_projection_flush_for_test;
use std::sync::atomic::{AtomicBool, Ordering};
use yrs::{Any, Map, MapPrelim, WriteTxn};

fn workspace(cell: &Cell) -> Arc<Room> {
    let room = block_on(cell.app.state::<RoomRegistry>().get_or_create(
        &format!("workspace:{GRAPH}"),
        crate::ydoc_paths::workspace_ydoc_state_path(&cell.graph_dir()),
    ))
    .expect("open the workspace");
    room.configure_projection_flush(GRAPH.to_owned(), None)
        .expect("workspace flush target");
    room
}

fn frame() -> Vec<u8> {
    let doc = Doc::new();
    {
        let mut txn = doc.transact_mut();
        let items = txn.get_or_insert_map("documents");
        let row = items.insert(&mut txn, "order", MapPrelim::default());
        row.insert(&mut txn, "title", "The order");
        row.insert(&mut txn, "parentId", Any::Null);
        row.insert(&mut txn, "section", "documents");
        row.insert(&mut txn, "order", 1.0);
        row.insert(&mut txn, "createdAt", 1.0);
        row.insert(&mut txn, "updatedAt", 1.0);
        row.insert(&mut txn, "readOnly", false);
    }
    let txn = doc.transact();
    txn.encode_state_as_update_v1(&StateVector::default())
}

fn generation(cell: &Cell) -> u64 {
    cell.app
        .state::<GraphPersistenceCoordinator>()
        .generation(GRAPH)
        .expect("live generation")
}

fn flush(cell: &Cell, room: &Arc<Room>) {
    block_on(async {
        tokio::time::timeout(
            Duration::from_secs(10),
            run_projection_flush_for_test(
                room.clone(),
                cell.app.clone(),
                generation(cell),
                Duration::from_secs(2),
            ),
        )
        .await
        .expect("the flush left the retry loop");
    });
}

#[test]
fn stopping_releases_an_unqueued_retry_and_the_next_cell_projects_the_update() {
    let _serial = serial();
    let cloud = Cloud::new("projection-drain");
    let one = Cell::boot(&cloud, 1, "one", journal_config(Duration::from_secs(30)));
    one.create_graph();
    one.create_document("existing");
    one.settle();
    one.checkpoint().expect("checkpoint before the edit");
    let room = workspace(&one);
    let bytes = frame();
    block_on(async {
        let coordinator = one.app.state::<GraphPersistenceCoordinator>();
        let lease = coordinator
            .acquire_hot_write(GRAPH)
            .await
            .expect("admit the editor");
        lease.declare_rdf_read_only();
        assert!(room
            .apply_client_update(&bytes)
            .await
            .expect("workspace update"));
    });
    assert!(room.needs_projection_flush());
    one.settle();
    one.plane.begin_stopping();
    let queued = Arc::new(AtomicBool::new(false));
    let error = block_on(
        crate::crdt_projection_flush::flush_graph_projection_generation(
            one.app.clone(),
            GRAPH,
            generation(&one),
            queued.clone(),
        ),
    )
    .expect_err("a new flush cannot enter the queue after stop");
    assert!(
        error.contains(UNAVAILABLE) && error.contains("stopping"),
        "{error}"
    );
    assert!(!queued.load(Ordering::Acquire));
    flush(&one, &room);
    assert!(
        room.needs_projection_flush(),
        "a refusal never commits the projection"
    );
    drop(room);
    one.kill();

    // A different disk, only the previous checkpoint and the journal available.
    let two = Cell::boot(&cloud, 2, "two", journal_config(Duration::from_secs(30)));
    let state = crate::ydoc_paths::workspace_ydoc_state_path(&two.graph_dir());
    assert!(holds(
        &sidecar(&state).expect("the workspace was replayed"),
        &bytes
    ));
    let next = workspace(&two);
    assert!(next.needs_projection_flush());
    flush(&two, &next);
    assert!(!next.needs_projection_flush());
    // A workspace update changes the directory, independently of any
    // document body. Read its cold projection without reopening a room.
    let snapshot: Value = crate::storage::read_json(&crate::ydoc_paths::workspace_snapshot_path(
        &two.graph_dir(),
    ))
    .expect("projected workspace");
    let rows = crate::workspace_entity_projection::workspace_documents(Some(&snapshot));
    let title = crate::workspace_entity_projection::workspace_document_title(&rows, Some("order"));
    assert_eq!(title.as_deref(), Some("The order"), "{rows:?}");
    drop(next);
    two.kill();
}

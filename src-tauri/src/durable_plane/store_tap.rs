//! The RDF stores' write tap (cloud-4 storage design section 5 row 9; `docs/rdf-journal.md`).
//!
//! The vendored Oxigraph (`vendor/oxigraph`, patched in `Cargo.toml`) hands a registered sink
//! every batch a store commits, under one lock per store, before and after the write, and
//! announces every bulk-load ingest (which bypasses RocksDB's write-ahead log) before and after.
//! [`register`] puts that sink on a store as it is opened; the sink routes each event to the
//! journaled plane activated for the store's path (`hooks::store_tap_event`), which journals
//! the batch (`journal.store`) or stands a barrier in for a change it cannot carry.
//!
//! Every store a running cell writes is opened at one of three sites, each of which registers
//! the tap on the store it opens: the graph stores (`rdf_store_service::open_graph_store`), the
//! profile catalogue (`profile_rdf_store_service::open_profile_metadata_store`) and the
//! constitution (`omphalos::open_omphalos`). So a store write is journaled by construction,
//! whatever wrote it: `sparql_update`, `rdf_load`, the memory, salience, song and semantic
//! writers, the materializers, the seed walk, the Emporium fold.
//!
//! A process that never builds a journaled plane (the desktop app, `gardend serve`, a cell on the
//! snapshot plane) registers nothing: [`register`] is one atomic load, and the patched store
//! takes no lock on a write without a tap.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use oxigraph::store::{Store, WriteTapEvent, WriteTapSink};

static WANTED: AtomicBool = AtomicBool::new(false);

/// A journaled plane was built in this process: every store opened from now on carries a tap.
/// Called by `JoinedPlane`'s constructor, before the plane hydrates (stores opened by replay
/// itself are its own and carry none: replay's writes are already in the journal).
pub(crate) fn want_taps() {
    WANTED.store(true, Ordering::Release);
}

/// Whether stores opened now carry a tap.
pub(crate) fn wanted() -> bool {
    WANTED.load(Ordering::Acquire)
}

/// Put the write tap on `store`, just opened at `path` (its directory, exactly as the store's
/// cache keys it: the tap marks the store dirty by that path). A no-op in a process without a
/// journaled plane. An error means the store cannot carry a tap (an in-memory or read-only
/// store), which on a journaled cell would leave its writes unjournaled, so the open fails.
pub(crate) fn register(store: &Store, path: &Path) -> Result<(), String> {
    if !wanted() {
        return Ok(());
    }
    let path = path.to_path_buf();
    let sink: WriteTapSink =
        Arc::new(move |event: WriteTapEvent<'_>| super::hooks::store_tap_event(&path, event));
    store
        .set_write_tap(sink, 0)
        .map_err(|error| format!("put the journal's write tap on an RDF store: {error}"))
}

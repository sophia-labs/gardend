//! A rebuild finishes, or the graph is as it was before it.
//!
//! `rebuild_source_projections` rewinds the store and the value files to the
//! activation checkpoint and replays everything over them, through code that
//! commits as it goes and awaits between commits. So a step that fails, or a
//! caller that goes away, used to leave the store at the checkpoint.
//!
//! * **An error, a panic, a dropped call**: [`RebuildRollback`] holds a RocksDB
//!   snapshot of the store (an unread `Store::iter`, which costs nothing until
//!   it is read) and the value files, and puts both back, in one transaction,
//!   unless the rebuild finished. The ledger is put back by the caller, which
//!   replays a copy.
//! * **The process dies**: a note on disk says that a rebuild was running and
//!   keeps what only the live store held (`authored::RunningRebuild`). The next
//!   pull, push or rebuild finishes the replay with it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{authored, capture_value_store_files, replace_value_store_files};
use crate::app_error::{AppError, AppResult};
use crate::app_runtime::AppHandle;
use crate::crdt_engine::{flush_ops, rooms::Room};
use crate::rdf_service::open_graph_store;

pub(super) struct RebuildRollback {
    app: AppHandle,
    graph_id: String,
    graph_dir: PathBuf,
    before: Option<Before>,
    /// The note was already there: an earlier rebuild was interrupted, and
    /// putting back the store it left does not finish that one.
    keep_note: bool,
}

struct Before {
    quads: oxigraph::store::QuadIter<'static>,
    values: BTreeMap<String, String>,
    /// The rebuild marks the open rooms projected, and stamps the closed pages
    /// so on disk, from here on: both are untrue once its RDF is taken back, and
    /// would keep a page or a workspace that was behind from being repaired.
    since_ms: u64,
    indexed_workspace: Option<(Arc<Room>, u64)>,
}

impl RebuildRollback {
    /// Nothing may have been changed yet, and the caller holds the graph's
    /// hot-write lease until this is finished, restored or dropped.
    pub(super) fn begin(
        app: &AppHandle,
        graph_id: &str,
        graph_dir: &Path,
        store: &oxigraph::store::Store,
        note: &authored::RunningRebuild,
        keep_note: bool,
    ) -> AppResult<Self> {
        let before = Before {
            since_ms: chrono::Utc::now().timestamp_millis().max(0) as u64,
            values: capture_value_store_files(graph_dir)?,
            quads: store.iter(),
            indexed_workspace: flush_ops::indexed_workspace(app, graph_id),
        };
        note.write(graph_dir)?;
        Ok(Self {
            app: app.clone(),
            graph_id: graph_id.to_string(),
            graph_dir: graph_dir.to_path_buf(),
            before: Some(before),
            keep_note,
        })
    }

    /// The rebuild finished: what it left stands.
    pub(super) fn finish(mut self) {
        self.before = None;
        authored::RunningRebuild::forget(&self.graph_dir);
    }

    /// Put the store and the value files back as they were.
    pub(super) fn restore(mut self) -> AppResult<()> {
        self.put_back()
    }

    fn put_back(&mut self) -> AppResult<()> {
        let Some(before) = self.before.take() else {
            return Ok(());
        };
        let store = open_graph_store(&self.graph_dir).map_err(AppError::rdf)?;
        // The seed marker is a statement of the store, so it comes back too,
        // and is as true of the store as it was.
        crate::rdf_seed_service::with_invalidated_seed_cache(&self.graph_dir, || {
            let mut transaction = store
                .start_transaction()
                .map_err(|error| format!("start rebuild rollback: {error}"))?;
            transaction
                .clear()
                .map_err(|error| format!("clear for rebuild rollback: {error}"))?;
            for quad in before.quads {
                let quad = quad.map_err(|error| format!("read rebuild rollback: {error}"))?;
                transaction.insert(&quad);
            }
            transaction
                .commit()
                .map_err(|error| format!("commit rebuild rollback: {error}"))
        })
        .map_err(AppError::rdf)?;
        crate::cell_durability::mark_rdf_store_written(&store);
        crate::crdt_engine::projection_stamp::forget_stamps_since(&self.graph_dir, before.since_ms);
        flush_ops::distrust_live_projections(
            &self.app,
            &self.graph_id,
            before.indexed_workspace.as_ref(),
        );
        replace_value_store_files(&self.graph_dir, &before.values)?;
        if !self.keep_note {
            authored::RunningRebuild::forget(&self.graph_dir);
        }
        Ok(())
    }
}

/// The call was dropped (or panicked) in the middle of a rebuild.
impl Drop for RebuildRollback {
    fn drop(&mut self) {
        if let Err(error) = self.put_back() {
            log::error!(
                "{}: a rebuild was dropped and the graph could not be put back: {error}; \
                 the next pull, push or rebuild finishes it",
                self.graph_dir.display()
            );
        }
    }
}

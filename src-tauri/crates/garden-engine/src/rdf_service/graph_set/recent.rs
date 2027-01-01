//! Optional, process-local shortcut for a conditional read. Cache neither
//! statements nor store handles. A miss always means re-reading the ranges.
use super::Selection;
use oxigraph::store::Store;
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};

const LIMIT: usize = 32;
const KEY_BYTES: usize = 4096;
static KNOWN: LazyLock<Mutex<VecDeque<(Key, String)>>> = LazyLock::new(Default::default);

#[derive(PartialEq, Eq)]
pub(super) struct Key {
    version: String,
    graph_id: String,
    names: Vec<String>,
}

impl Key {
    pub(super) fn observe(store: &Store, graph_id: &str, selected: &Selection<'_>) -> Option<Self> {
        let version = crate::rdf_pages::revision(store, false)?;
        let bytes = selected
            .names
            .iter()
            .map(|n| n.as_str().len())
            .sum::<usize>();
        if graph_id.len() > KEY_BYTES || version.len() + graph_id.len() + bytes > KEY_BYTES {
            return None;
        }
        Some(Self {
            version,
            graph_id: graph_id.to_owned(),
            names: selected
                .names
                .iter()
                .map(|n| n.as_str().to_owned())
                .collect(),
        })
    }

    pub(super) fn confirms(&self, store: &Store, tag: &str) -> bool {
        let found = KNOWN
            .lock()
            .is_ok_and(|known| known.iter().any(|(k, t)| k == self && t == tag));
        // The reader can be overtaken by a write between looking up
        // the current sequence and acquiring the lock.
        found && self.current(store)
    }

    pub(super) fn publish(self, store: &Store, tag: &str) {
        // Only use the equality shortcut when the version observed
        // BEFORE taking the snapshot still holds after serialization.
        if !self.current(store) {
            return;
        }
        if let Ok(mut known) = KNOWN.lock() {
            known.retain(|(key, _)| key != &self);
            if known.len() >= LIMIT {
                known.pop_front();
            }
            known.push_back((self, tag.to_owned()));
        }
    }

    fn current(&self, store: &Store) -> bool {
        crate::rdf_pages::revision(store, false).as_deref() == Some(self.version.as_str())
    }
}

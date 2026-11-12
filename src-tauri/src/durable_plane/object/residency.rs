//! The residency map: which of the current checkpoint's cold files are not on
//! the local disk (cloud-4 `design/storage.md` section 2.2).
//!
//! The first ship hydrates whole graphs (cloud-4 `ARCHITECTURE.md` section
//! 2), so after any hydrate every file is resident and this map is empty. The
//! rest of the cold seam already works against it, so evicting a cold file
//! later needs no format change:
//!
//! * a checkpoint carries forward every absent cold entry (its bytes are in
//!   the base's objects), so a file that is not on disk is not dropped;
//! * `fetch_cold` writes an absent file from its objects, verified;
//! * `cold_delete` of an absent file records a tombstone, so the next
//!   checkpoint drops it; a resident file's delete is seen by the capture.

use std::collections::{BTreeMap, BTreeSet};

use super::layout::is_under;
use super::manifest::{FileClass, FileEntry, Manifest};

#[derive(Debug, Default)]
pub(crate) struct Residency {
    /// Cold entries of the current checkpoint that are not on local disk.
    absent: BTreeMap<String, FileEntry>,
    /// Absent entries deleted since the current checkpoint.
    deleted: BTreeSet<String>,
}

impl Residency {
    /// Every file of the checkpoint is on local disk.
    pub(crate) fn all_resident() -> Self {
        Self::default()
    }

    /// Mark a cold entry evicted from local disk. Hot entries are never
    /// absent; a checkpoint must hold them locally.
    pub(crate) fn mark_absent(&mut self, entry: &FileEntry) -> Result<(), String> {
        if entry.class != FileClass::Cold {
            return Err(format!(
                "{} is hot; only cold files may be absent",
                entry.path
            ));
        }
        self.absent.insert(entry.path.clone(), entry.clone());
        Ok(())
    }

    pub(crate) fn is_absent(&self, rel: &str) -> bool {
        self.absent.contains_key(rel) && !self.deleted.contains(rel)
    }

    /// Absent entries under `prefix` (`""` for all).
    pub(crate) fn absent_under(&self, prefix: &str) -> Vec<FileEntry> {
        self.absent
            .values()
            .filter(|entry| {
                prefix.is_empty() || is_under(&entry.path, prefix) || entry.path == prefix
            })
            .filter(|entry| !self.deleted.contains(&entry.path))
            .cloned()
            .collect()
    }

    /// What a checkpoint carries forward without reading the local disk.
    pub(crate) fn carried_forward(&self) -> Vec<FileEntry> {
        self.absent_under("")
    }

    pub(crate) fn mark_resident(&mut self, rel: &str) {
        self.absent.remove(rel);
    }

    /// A cold file was deleted. Returns whether the plane must remember it
    /// (it was absent; a resident file's delete is seen by the capture).
    pub(crate) fn record_delete(&mut self, rel: &str) -> bool {
        if self.absent.contains_key(rel) {
            self.deleted.insert(rel.to_string());
            true
        } else {
            false
        }
    }

    /// After a commit: absent entries follow the new checkpoint (dropped if it
    /// no longer holds them), and tombstones it has applied are forgotten.
    pub(crate) fn rebase(&mut self, manifest: &Manifest) {
        let absent = std::mem::take(&mut self.absent);
        for (rel, _) in absent {
            if let Some(entry) = manifest.entry(&rel) {
                self.absent.insert(rel, entry.clone());
            }
        }
        self.deleted.retain(|rel| manifest.entry(rel).is_some());
    }
}

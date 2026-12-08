//! The residency map: which of the current checkpoint's cold files are not on
//! the local disk (cloud-4 `design/storage.md` sections 2.2 and 4.4 rule 6).
//!
//! An object hydrate leaves every cold file of the checkpoint remote and
//! records it here (`ObjectPlane::hydrate`; `GARDEN_OBJECT_COLD_HYDRATE=whole`
//! hydrates them too, and the map is then empty). The cold seam
//! (`durable_plane::cold`) works against it:
//!
//! * a checkpoint carries forward every absent cold entry (its bytes are in
//!   the base's objects), so a file that is not on disk is not dropped;
//! * `fetch_cold` writes an absent file from its objects, verified;
//! * a delete of an absent file (or of a directory holding absent files)
//!   records a tombstone, so the next checkpoint drops it; a resident file's
//!   delete is seen by the capture.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use super::manifest::{FileClass, FileEntry, Manifest};

#[derive(Debug, Default)]
pub(crate) struct Residency {
    /// Cold entries of the current checkpoint that are not on local disk.
    absent: BTreeMap<String, FileEntry>,
    /// Absent entries deleted since the current checkpoint.
    deleted: BTreeSet<String>,
}

/// The keys of `map` that are `prefix` itself or lie under it (`""` for all):
/// paths are `/`-separated, so everything under `p/` sorts between `p/` and
/// `p0` (`'0'` is the byte after `'/'`).
fn under<'m, V>(
    map: &'m BTreeMap<String, V>,
    prefix: &str,
) -> Box<dyn Iterator<Item = (&'m String, &'m V)> + 'm> {
    if prefix.is_empty() {
        return Box::new(map.iter());
    }
    let exact = map.get_key_value(prefix);
    let start = format!("{prefix}/");
    let end = format!("{prefix}0");
    Box::new(exact.into_iter().chain(map.range::<str, _>((
        Bound::Included(start.as_str()),
        Bound::Excluded(end.as_str()),
    ))))
}

impl Residency {
    /// Every file of the checkpoint is on local disk.
    pub(crate) fn all_resident() -> Self {
        Self::default()
    }

    /// Mark a cold entry absent from local disk. Hot entries are never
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

    /// The file is in the checkpoint, not on local disk, and not deleted.
    pub(crate) fn is_absent(&self, rel: &str) -> bool {
        self.absent.contains_key(rel) && !self.deleted.contains(rel)
    }

    /// The checkpoint entry of an absent file.
    pub(crate) fn absent_entry(&self, rel: &str) -> Option<&FileEntry> {
        self.absent.get(rel).filter(|_| !self.deleted.contains(rel))
    }

    pub(crate) fn is_deleted(&self, rel: &str) -> bool {
        self.deleted.contains(rel)
    }

    /// Absent entries at or under `prefix` (`""` for all).
    pub(crate) fn absent_under(&self, prefix: &str) -> Vec<FileEntry> {
        under(&self.absent, prefix)
            .filter(|(rel, _)| !self.deleted.contains(*rel))
            .map(|(_, entry)| entry.clone())
            .collect()
    }

    /// Whether any absent entry lies at or under `prefix`.
    pub(crate) fn any_absent_under(&self, prefix: &str) -> bool {
        under(&self.absent, prefix).any(|(rel, _)| !self.deleted.contains(rel))
    }

    /// The bytes of the absent entries at or under `prefix`.
    pub(crate) fn absent_bytes_under(&self, prefix: &str) -> u64 {
        under(&self.absent, prefix)
            .filter(|(rel, _)| !self.deleted.contains(*rel))
            .map(|(_, entry)| entry.size)
            .sum()
    }

    /// How many entries are absent (not deleted).
    pub(crate) fn absent_count(&self) -> usize {
        self.absent
            .keys()
            .filter(|rel| !self.deleted.contains(*rel))
            .count()
    }

    /// What a checkpoint carries forward without reading the local disk.
    pub(crate) fn carried_forward(&self) -> Vec<FileEntry> {
        self.absent_under("")
    }

    /// The file is on local disk now (fetched, or written by the engine): it
    /// is neither absent nor deleted.
    pub(crate) fn mark_resident(&mut self, rel: &str) {
        self.absent.remove(rel);
        self.deleted.remove(rel);
    }

    /// A cold file, or a directory, was deleted. Every absent entry at or
    /// under `rel` is remembered as deleted (a resident file's delete is seen
    /// by the capture). Returns how many absent entries the delete covered.
    pub(crate) fn record_delete(&mut self, rel: &str) -> usize {
        let covered: Vec<String> = under(&self.absent, rel)
            .filter(|(path, _)| !self.deleted.contains(*path))
            .map(|(path, _)| path.clone())
            .collect();
        let count = covered.len();
        self.deleted.extend(covered);
        count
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

//! The cold seam (cloud-4 `design/storage.md` section 2.2 and section 4.4
//! rule 6): the one way engine code reads, lists, deletes or copies a cold
//! file, so that an object cell can hydrate without them.
//!
//! An object hydrate leaves every cold file of its checkpoint remote
//! (`documents/*/history/snapshots/*`, restore-point bundles, `.migration`
//! keepsakes; `object::layout::file_class`) and registers its profile here.
//! The functions below then answer for that profile:
//!
//! | Function | Where it is called | Row |
//! |---|---|---|
//! | [`ensure_resident`] | `read_document_snapshot_payload`, `time_travel_store::read_document_bytes` and `read_workspace_bundle`, journal replay of an in-place write | 3, 4, 6 |
//! | [`removed`] | `hooks::journal` for every `FileRemove` and `TreeRemove` (the storage helpers, a hard-deleted graph's move to the trash), journal replay of either; `storage_file_ops::remove_file_if_exists` of an absent file | 5 |
//! | [`exists`], [`absent_matches`] | `time_travel_service::reusable_entry` (restore-point dedupe) and `time_travel_store::link_document_bytes_deferred` | 6 |
//! | [`any_absent_under`] | `import_archive_ops::directory_has_visible_entries` (preservation v2's and the archive restore's "target is empty" checks) | 7 |
//! | [`materialize`] | graph duplicate before its walk; a running graph backup before its copy | 8 |
//! | [`absent_bytes_under`] | a graph's storage usage | (added) |
//! | [`ensure_resident`] | `document_legacy_history::read` (a custody folder's `source/**`), `document_body_availability::unavailable_documents` (hot since 12-01; the seam is the last guard) | (added) |
//!
//! Small markers and indexes the engine reads on request paths are kept hot
//! instead (`object::layout::file_class`): restore-point `index.json` and
//! `manifest.json`, and every JSON file at a custody folder's root.
//!
//! On every other plane, and for a path under no registered profile, every
//! function returns after one atomic load: the file is resident, nothing is
//! absent, a delete has no cold effect.
//!
//! A fetch that fails (the object route unreachable, an object that does not
//! verify) is an error naming [`FETCH_FAILED`]; callers that would otherwise
//! read a failed read as "missing or corrupt" and repair it away propagate it
//! instead ([`fetch_failed`]), so a network error never deletes history.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::RwLock;

use super::object::{ObjectPlane, WeakObjectPlane};
use super::DurablePlane;

/// How the error of a cold read whose fetch failed starts.
pub(crate) const FETCH_FAILED: &str = "cold file could not be fetched";

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static NEXT: AtomicU64 = AtomicU64::new(1);
static PLANES: RwLock<Vec<Registered>> = RwLock::new(Vec::new());

struct Registered {
    id: u64,
    root: PathBuf,
    plane: WeakObjectPlane,
}

/// An object plane's hold on the seam for one profile. Dropping it (the plane
/// drops it with its state, or replaces it at its next hydrate) ends it.
pub(crate) struct ColdActivation {
    id: u64,
}

impl Drop for ColdActivation {
    fn drop(&mut self) {
        let mut planes = PLANES
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = planes.len();
        planes.retain(|registered| registered.id != self.id);
        if planes.len() < before {
            ACTIVE.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl std::fmt::Debug for ColdActivation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "ColdActivation({})", self.id)
    }
}

/// Answer for every cold path under `root` from `plane` until the returned
/// activation is dropped.
pub(crate) fn activate(root: &Path, plane: &ObjectPlane) -> ColdActivation {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut planes = PLANES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    planes.push(Registered {
        id,
        root: root.to_path_buf(),
        plane: plane.downgrade(),
    });
    ACTIVE.fetch_add(1, Ordering::AcqRel);
    ColdActivation { id }
}

#[inline(always)]
fn active() -> bool {
    ACTIVE.load(Ordering::Acquire) != 0
}

/// The registered plane whose profile holds `path`: the innermost root, the
/// newest registration on a tie.
fn plane_for(path: &Path) -> Option<ObjectPlane> {
    if !active() {
        return None;
    }
    let weak = {
        let planes = PLANES
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        planes
            .iter()
            .filter(|registered| path.starts_with(&registered.root))
            .max_by_key(|registered| (registered.root.as_os_str().len(), registered.id))
            .map(|registered| registered.plane.clone())
    };
    // Upgraded outside the registry lock: dropping the last handle of a plane
    // takes that lock to end its activation.
    weak?.upgrade()
}

/// Make the file at `path` resident before it is read: one verified fetch
/// when it is an absent cold file, nothing otherwise.
pub(crate) fn ensure_resident(path: &Path) -> Result<(), String> {
    if !active() {
        return Ok(());
    }
    let Some(plane) = plane_for(path) else {
        return Ok(());
    };
    plane
        .fetch_cold(path)
        .map(|_| ())
        .map_err(|error| format!("{FETCH_FAILED}: {}: {error}", path.display()))
}

/// Whether `error` is a cold fetch that failed (not a missing or corrupt
/// file).
pub(crate) fn fetch_failed(error: &str) -> bool {
    error.contains(FETCH_FAILED)
}

/// The file at `path` is an absent cold file: in the checkpoint, not on this
/// disk, not deleted.
pub(crate) fn is_absent(path: &Path) -> bool {
    if !active() {
        return false;
    }
    plane_for(path).is_some_and(|plane| plane.cold_is_absent(path))
}

/// The file exists, on this disk or as an absent cold file.
pub(crate) fn exists(path: &Path) -> bool {
    path.is_file() || is_absent(path)
}

/// Whether the absent cold file at `path` holds exactly `bytes` (compared by
/// size and BLAKE3 against its checkpoint entry, without fetching it).
/// `None` when the file is not an absent cold file.
pub(crate) fn absent_matches(path: &Path, bytes: &[u8]) -> Option<bool> {
    if !active() {
        return None;
    }
    plane_for(path)?.cold_absent_matches(path, bytes)
}

/// Whether any absent cold file lies at or under `dir`.
pub(crate) fn any_absent_under(dir: &Path) -> bool {
    if !active() {
        return false;
    }
    plane_for(dir).is_some_and(|plane| plane.cold_any_absent_under(dir))
}

/// The bytes of the absent cold files at or under `dir`.
pub(crate) fn absent_bytes_under(dir: &Path) -> u64 {
    if !active() {
        return 0;
    }
    plane_for(dir).map_or(0, |plane| plane.cold_absent_bytes_under(dir))
}

/// A file or directory at `path` was deleted: every absent cold file at or
/// under it is deleted too (the next checkpoint drops it). Returns whether
/// any was.
pub(crate) fn removed(path: &Path) -> bool {
    if !active() {
        return false;
    }
    let Some(plane) = plane_for(path) else {
        return false;
    };
    match plane.cold_delete_counted(path) {
        Ok(count) => count > 0,
        Err(error) => {
            log::warn!(
                "cold seam: record the delete of {}: {error}",
                path.display()
            );
            false
        }
    }
}

/// Make every absent cold file at or under `dir` resident (before a walk that
/// copies or rewrites it).
pub(crate) fn materialize(dir: &Path) -> Result<(), String> {
    if !active() {
        return Ok(());
    }
    let Some(plane) = plane_for(dir) else {
        return Ok(());
    };
    plane
        .materialize(dir)
        .map_err(|error| format!("{FETCH_FAILED}: under {}: {error}", dir.display()))
}

/// A direct read of `path` is about to happen (`storage::read_json`,
/// `storage_file_ops::read_bytes`). In tests a plane can arm a tripwire: a
/// direct read of one of its absent cold files panics, because it bypassed
/// the seam (a read through the seam fetches first, so the file is no longer
/// absent).
#[cfg(test)]
pub(crate) fn tripwire(path: &Path) {
    if !active() {
        return;
    }
    if let Some(plane) = plane_for(path) {
        if plane.cold_tripwire_armed() && plane.cold_is_absent(path) {
            panic!(
                "cold seam bypassed: a direct read of {}, an absent cold file \
                 (read it through durable_plane::cold::ensure_resident)",
                path.display()
            );
        }
    }
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn tripwire(_path: &Path) {}

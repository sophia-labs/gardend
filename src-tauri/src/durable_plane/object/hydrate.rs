//! Hydrate: write a manifest's files into a profile from their objects
//! (cloud-4 `design/storage.md` section 4.4 step 3).
//!
//! Every object is verified before a byte of it lands: a pack or blob must
//! have its size and hash, each file its size and hash once decoded. A
//! mismatch or a missing object fails the whole hydrate, naming the object.
//! Each file is written to a temp name in its own directory, given the
//! modification time the capture saw, synced, and renamed into place, so a
//! file at its final name is always whole; the caller's marker (written after
//! the last file) is what makes the profile trusted.
//!
//! Order: work units (one pack, or one chunked file) are fetched in the order
//! of their most urgent file (`layout::hydrate_priority`): the profile root,
//! graph records and journals first, then the workspace and ledger, then
//! documents, then RocksDB stores, then indexes, then the rest, cold last
//! (when a hydrate writes cold files at all: by default it leaves them remote
//! and the cold seam fetches each on first read, [`Fetch::Cold`]). The engine
//! starts only after every hydrated byte is written and verified (readiness
//! is all or nothing, design section 4.4 "v2"), so the order is about what a
//! staged-readiness gardend could release first; it changes nothing about
//! what this one serves.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use super::chunk::decode_object;
use super::layout::{hydrate_priority, safe_relative};
use super::manifest::{blob_key, hash_hex, pack_key, FileEntry, Location, Manifest, PackRecord};
use super::pack::{read_member, read_stored_member};
use super::parallel::{run_parallel, ByteBudget};
use super::store::{ByteRange, ObjectStore};
use super::upload::{file_identity, FileIdentity, TRANSFER_MEMORY};

/// Objects fetched at once.
pub(crate) const HYDRATE_PARALLELISM: usize = 32;

/// What a hydrate wrote.
#[derive(Debug, Default)]
pub(crate) struct WriteReport {
    pub(crate) files: usize,
    pub(crate) bytes: u64,
    pub(crate) objects: usize,
    /// (path, identity of the written file, its hash): seeds the hash cache.
    pub(crate) written: Vec<(String, FileIdentity, String)>,
}

/// Why files are written: a boot hydrate, or the cold seam bringing absent
/// files back (`ObjectPlane::fetch_cold`, `materialize`). Either way a pack
/// whose wanted members are under half of it is read member by member, by
/// range GET (each verified by its own hash), and whole otherwise: a hydrate
/// wants every member of a hot pack, but only the markers of a cold pack that
/// a checkpoint recorded before they were reclassified hot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fetch {
    /// With boot progress on `/health` (`cell_boot`).
    Hydrate,
    /// Without boot progress.
    Cold,
}

enum Unit<'m> {
    Pack {
        record: &'m PackRecord,
        members: Vec<&'m FileEntry>,
        /// Fetch each member by a range GET instead of the whole pack.
        ranged: bool,
    },
    Chunked(&'m FileEntry),
    Empty(&'m FileEntry),
}

impl Unit<'_> {
    fn first(&self) -> &FileEntry {
        match self {
            Unit::Pack { members, .. } => members[0],
            Unit::Chunked(entry) | Unit::Empty(entry) => entry,
        }
    }

    fn priority(&self) -> u8 {
        match self {
            Unit::Pack { members, .. } => members
                .iter()
                .map(|entry| hydrate_priority(&entry.path, entry.class))
                .min()
                .unwrap_or(u8::MAX),
            Unit::Chunked(entry) | Unit::Empty(entry) => hydrate_priority(&entry.path, entry.class),
        }
    }
}

/// Where the manifest path `rel` lives under `profile`; refuses an unsafe
/// spelling.
pub(crate) fn entry_path(profile: &Path, rel: &str) -> Result<PathBuf, String> {
    target(profile, rel)
}

fn target(profile: &Path, rel: &str) -> Result<PathBuf, String> {
    if !safe_relative(rel) {
        return Err(format!("manifest names an unsafe path {rel:?}"));
    }
    let mut path = profile.to_path_buf();
    for part in rel.split('/') {
        path.push(part);
    }
    Ok(path)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` as `path`, whole or not at all, with the recorded time.
fn write_file(path: &Path, chunks: &[&[u8]], mtime_ns: u64) -> Result<FileIdentity, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent", path.display()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!(
        ".{name}.hydrate-{}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<FileIdentity, String> {
        let mut file = fs::File::create(&temp)
            .map_err(|error| format!("create {}: {error}", temp.display()))?;
        for chunk in chunks {
            file.write_all(chunk)
                .map_err(|error| format!("write {}: {error}", temp.display()))?;
        }
        finish_file(&file, &temp, mtime_ns)?;
        drop(file);
        fs::rename(&temp, path)
            .map_err(|error| format!("rename into {}: {error}", path.display()))?;
        identity_of(path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Set the recorded modification time and sync the file.
fn finish_file(file: &fs::File, path: &Path, mtime_ns: u64) -> Result<(), String> {
    if mtime_ns > 0 {
        let modified = UNIX_EPOCH + Duration::from_nanos(mtime_ns);
        if let Err(error) = file.set_times(fs::FileTimes::new().set_modified(modified)) {
            log::debug!(
                "object hydrate: could not set the time of {}: {error}",
                path.display()
            );
        }
    }
    file.sync_all()
        .map_err(|error| format!("sync {}: {error}", path.display()))
}

fn identity_of(path: &Path) -> Result<FileIdentity, String> {
    let meta = fs::metadata(path).map_err(|error| format!("stat {}: {error}", path.display()))?;
    // Where there is no inode, a zero identity is never equal to a staged
    // file's, so nothing is cached.
    Ok(file_identity(&meta).unwrap_or(FileIdentity::NEVER))
}

/// Fetch one object whole and verify its size and hash.
fn fetch_verified(
    store: &dyn ObjectStore,
    key: &str,
    b3: &str,
    size: u64,
) -> Result<Vec<u8>, String> {
    let bytes = store
        .get(key, None, size)?
        .ok_or_else(|| format!("object {key} named by the manifest is missing"))?;
    if bytes.len() as u64 != size || hash_hex(&bytes) != b3 {
        return Err(format!(
            "object {key} does not match the manifest ({} bytes, expected {size}): corrupt or altered",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// The files of `manifest` a hydrate writes: every one `select` accepts,
/// except what never leaves the machine that wrote it. A checkpoint taken
/// before the classification existed may hold process-local files (a dead
/// process's loopback manifest and token) or local secrets: they are never
/// written back, so a fresh process writes its own (`durable_plane::classes`).
pub(crate) fn hydrated_entries<'m>(
    manifest: &'m Manifest,
    select: impl Fn(&FileEntry) -> bool,
) -> Vec<&'m FileEntry> {
    manifest
        .files
        .iter()
        .filter(|entry| {
            select(*entry) && crate::durable_plane::classes::in_object_checkpoint(&entry.path)
        })
        .collect()
}

/// Write every file of `manifest` that `select` accepts into `profile` (a
/// boot hydrate).
pub(crate) fn write_tree(
    store: &dyn ObjectStore,
    manifest: &Manifest,
    profile: &Path,
    select: impl Fn(&FileEntry) -> bool,
) -> Result<WriteReport, String> {
    let entries = hydrated_entries(manifest, select);
    write_entries(store, &manifest.packs, &entries, profile, Fetch::Hydrate)
}

/// Create the directory each entry would be written into, without writing
/// it: an object hydrate leaves cold files remote but makes their
/// directories, so a presence check on a directory (a restore point's, a
/// document's history) answers as it would with every file resident.
pub(crate) fn create_parent_dirs<'e>(
    profile: &Path,
    entries: impl IntoIterator<Item = &'e FileEntry>,
) -> Result<usize, String> {
    let mut parents: BTreeSet<PathBuf> = BTreeSet::new();
    for entry in entries {
        if let Some(parent) = target(profile, &entry.path)?.parent() {
            parents.insert(parent.to_path_buf());
        }
    }
    for parent in &parents {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    Ok(parents.len())
}

/// Write `entries` (files of one manifest, whose pack list is `packs`) into
/// `profile` from their objects, verified.
pub(crate) fn write_entries(
    store: &dyn ObjectStore,
    packs: &[PackRecord],
    entries: &[&FileEntry],
    profile: &Path,
    fetch: Fetch,
) -> Result<WriteReport, String> {
    let packs: BTreeMap<&str, &PackRecord> =
        packs.iter().map(|pack| (pack.b3.as_str(), pack)).collect();
    let mut by_pack: BTreeMap<&str, Vec<&FileEntry>> = BTreeMap::new();
    let mut units: Vec<Unit<'_>> = Vec::new();
    for entry in entries.iter().copied() {
        match &entry.loc {
            Location::Empty => units.push(Unit::Empty(entry)),
            Location::Chunks(_) => units.push(Unit::Chunked(entry)),
            Location::Pack(slice) => by_pack.entry(slice.pack.as_str()).or_default().push(entry),
        }
    }
    for (pack, members) in by_pack {
        let record = packs
            .get(pack)
            .copied()
            .ok_or_else(|| format!("pack {pack} is not in the manifest's pack list"))?;
        let wanted: u64 = members
            .iter()
            .map(|entry| match &entry.loc {
                Location::Pack(slice) => slice.size,
                _ => 0,
            })
            .sum();
        let ranged = wanted.saturating_mul(2) < record.size;
        units.push(Unit::Pack {
            record,
            members,
            ranged,
        });
    }
    units.sort_by(|a, b| (a.priority(), &a.first().path).cmp(&(b.priority(), &b.first().path)));
    create_parent_dirs(profile, entries.iter().copied())?;

    // Progress for a supervisor while a large graph hydrates (`cell_boot`, on `/health`).
    let unit_bytes = |unit: &Unit<'_>| -> u64 {
        match unit {
            Unit::Empty(_) => 0,
            Unit::Chunked(entry) => entry.size,
            Unit::Pack { members, .. } => members.iter().map(|entry| entry.size).sum(),
        }
    };
    let progress = fetch == Fetch::Hydrate;
    if progress {
        crate::cell_boot::hydrate_total(units.len() as u64, units.iter().map(unit_bytes).sum());
    }
    let budget = ByteBudget::new(TRANSFER_MEMORY);
    let results = run_parallel(&units, HYDRATE_PARALLELISM, |unit| {
        let written = write_unit(store, profile, unit, &budget);
        if progress && written.is_ok() {
            crate::cell_boot::hydrate_unit_done(unit_bytes(unit));
        }
        written
    })?;
    let mut report = WriteReport::default();
    for (objects, written) in results {
        report.objects += objects;
        for (path, size, identity, b3) in written {
            report.files += 1;
            report.bytes += size;
            report.written.push((path, identity, b3));
        }
    }
    Ok(report)
}

type Written = (String, u64, FileIdentity, String);

fn write_unit(
    store: &dyn ObjectStore,
    profile: &Path,
    unit: &Unit<'_>,
    budget: &ByteBudget,
) -> Result<(usize, Vec<Written>), String> {
    match unit {
        Unit::Empty(entry) => {
            let path = target(profile, &entry.path)?;
            let identity = write_file(&path, &[], entry.mtime_ns)?;
            Ok((0, vec![(entry.path.clone(), 0, identity, entry.b3.clone())]))
        }
        Unit::Pack {
            members,
            ranged: true,
            ..
        } => {
            let mut written = Vec::with_capacity(members.len());
            for entry in members {
                let Location::Pack(slice) = &entry.loc else {
                    return Err(format!("{}: not a pack member", entry.path));
                };
                let _held = budget.acquire(slice.size.saturating_add(entry.size));
                let key = pack_key(&slice.pack);
                let stored = store
                    .get(
                        &key,
                        Some(ByteRange {
                            offset: slice.offset,
                            len: slice.size,
                        }),
                        slice.size,
                    )?
                    .ok_or_else(|| format!("object {key} named by the manifest is missing"))?;
                let raw = read_stored_member(&stored, slice, &entry.path, entry.size, &entry.b3)?;
                let path = target(profile, &entry.path)?;
                let identity = write_file(&path, &[&*raw], entry.mtime_ns)?;
                written.push((entry.path.clone(), entry.size, identity, entry.b3.clone()));
            }
            Ok((members.len(), written))
        }
        Unit::Pack {
            record, members, ..
        } => {
            let _held = budget.acquire(record.size.saturating_mul(2));
            let bytes = fetch_verified(store, &pack_key(&record.b3), &record.b3, record.size)?;
            let mut written = Vec::with_capacity(members.len());
            for entry in members {
                let Location::Pack(slice) = &entry.loc else {
                    return Err(format!("{}: not a pack member", entry.path));
                };
                let raw = read_member(&bytes, slice, &entry.path, entry.size, &entry.b3)?;
                let path = target(profile, &entry.path)?;
                let identity = write_file(&path, &[&*raw], entry.mtime_ns)?;
                written.push((entry.path.clone(), entry.size, identity, entry.b3.clone()));
            }
            Ok((1, written))
        }
        Unit::Chunked(entry) => {
            let Location::Chunks(chunks) = &entry.loc else {
                return Err(format!("{}: not a chunked file", entry.path));
            };
            let path = target(profile, &entry.path)?;
            let parent = path
                .parent()
                .ok_or_else(|| format!("{} has no parent", path.display()))?;
            let temp = parent.join(format!(
                ".{}.hydrate-{}-{}.tmp",
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let result = (|| -> Result<FileIdentity, String> {
                let mut file = fs::File::create(&temp)
                    .map_err(|error| format!("create {}: {error}", temp.display()))?;
                let mut hasher = blake3::Hasher::new();
                let mut total: u64 = 0;
                for chunk in chunks {
                    let _held = budget.acquire(chunk.size.saturating_add(chunk.raw_size));
                    let key = blob_key(&chunk.b3);
                    let stored = fetch_verified(store, &key, &chunk.b3, chunk.size)?;
                    let raw = decode_object(&stored, chunk.encoding, chunk.raw_size)
                        .map_err(|error| format!("{}: chunk {key}: {error}", entry.path))?;
                    if raw.len() as u64 != chunk.raw_size || hash_hex(&raw) != chunk.raw_b3 {
                        return Err(format!(
                            "{}: chunk {key} decodes to bytes the manifest does not name",
                            entry.path
                        ));
                    }
                    hasher.update(&raw);
                    total += raw.len() as u64;
                    file.write_all(&raw)
                        .map_err(|error| format!("write {}: {error}", temp.display()))?;
                }
                if total != entry.size || hasher.finalize().to_hex().as_str() != entry.b3 {
                    return Err(format!(
                        "{}: its chunks do not reassemble the file the manifest names",
                        entry.path
                    ));
                }
                finish_file(&file, &temp, entry.mtime_ns)?;
                drop(file);
                fs::rename(&temp, &path)
                    .map_err(|error| format!("rename into {}: {error}", path.display()))?;
                identity_of(&path)
            })();
            if result.is_err() {
                let _ = fs::remove_file(&temp);
            }
            let identity = result?;
            Ok((
                chunks.len(),
                vec![(entry.path.clone(), entry.size, identity, entry.b3.clone())],
            ))
        }
    }
}

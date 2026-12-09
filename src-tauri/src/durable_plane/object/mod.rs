//! The object plane (cloud-4 `design/storage.md` sections 2.3, 4 and 5 row 3;
//! `docs/object-plane.md`): a graph's checkpoints as immutable,
//! content-addressed objects with one manifest each, committed by a
//! compare-and-set on a checkpoint pointer that lives outside the object
//! store, and hydration of a fresh disk from them.
//!
//! * [`store`]: the transport (`ObjectStore`), a directory and an HTTP one.
//! * [`pointer`]: the checkpoint pointer (`CheckpointPointer`), a file and an
//!   HTTP one (the graph's Durable Object in production).
//! * [`manifest`]: manifest v1, its encoding and its rules.
//! * [`layout`], [`chunk`], [`pack`]: what each file is and how its bytes are
//!   stored.
//! * [`upload`]: capture to objects; [`hydrate`]: objects to a profile.
//! * [`residency`]: the cold seam's map: which cold files of the checkpoint a
//!   hydrate left remote (`GARDEN_OBJECT_COLD_HYDRATE`, [`ColdHydrate`]).
//! * [`gc`]: garbage collection and repack, for a scheduled job.
//! * [`import`]: an existing profile as checkpoint 1 (`gardend import-object`, the move).
//!
//! # A checkpoint
//!
//! 1. `begin_checkpoint`: refuse if this cell was fenced; take the base (the
//!    committed checkpoint, held in memory, read from the pointer once);
//!    remember the journal cut the caller took before it (`H0`; none for a
//!    plane without a journal); give the capture the base's directory form (a
//!    skeleton of its store directories, which is all the clean-store rule and
//!    the hydrated-clean proof read) and a fresh sequence, never reused.
//! 2. The capture (`cell_durability`, unchanged).
//! 3. `checkpoint`: check completeness against the live profile, then
//!    release the store lifecycle gate before reading a byte; hash, skip what
//!    the base holds, upload the rest in parallel; if the content equals the
//!    base (and the base's watermark already covers the cut's effects),
//!    `Unchanged`; else PUT the manifest with `journal_watermark = H0` and
//!    commit it through the pointer. Only after the commit: `mark_visible`,
//!    the watermark acknowledgements, the in-memory base; the commit's
//!    `Coverage::journal` is `H0`, which the caller hands to the journal. A
//!    kill anywhere before the commit leaves the previous checkpoint current
//!    and whole; what was uploaded is garbage for [`gc`].
//!
//! # The journal
//!
//! This plane never calls a journal. A journaled checkpoint
//! (`journal::plane::JournaledPlane`, which `durable_plane::joined` builds
//! over this plane) seals the journal and flushes the dirty rooms first, then
//! begins the checkpoint here with the cut
//! ([`CheckpointLog::begin_checkpoint_covering`]), and tells the journal of
//! the commit afterwards, so the order of design section 4.2 is enforced in
//! one function and truncation follows only a successful pointer commit.
//! Through the plain `DurablePlane` methods this plane is checkpoint-only,
//! with the snapshot plane's promise (a write is durable once a committed
//! checkpoint covers its epoch): `journal`, `durable`, `seal_and_ship`,
//! `ingest_barrier` and `replay` answer as a plane that keeps no journal.
//!
//! [`CheckpointLog::begin_checkpoint_covering`]: crate::journal::plane::CheckpointLog::begin_checkpoint_covering

// Garbage collection and repack (a scheduled job) and the tests are the only
// callers of much of this module in a cell build.
#![cfg_attr(not(test), allow(dead_code))]

pub(crate) mod chunk;
pub(crate) mod gc;
pub(crate) mod hydrate;
// cloud4: IMPORT (`gardend import-object`, storage design section 5 row 15)
pub(crate) mod import;
pub(crate) mod layout;
pub(crate) mod manifest;
pub(crate) mod pack;
pub(crate) mod parallel;
pub(crate) mod pointer;
pub(crate) mod residency;
pub(crate) mod store;
#[cfg(test)]
mod tests;
pub(crate) mod upload;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::{
    cold, CheckpointBase, CheckpointOutcome, CheckpointStart, ColdFetch, Commit, Coverage,
    DurableAck, DurablePlane, DurableWait, JournalCut, JournalRecord, JournalSeq, PlaneKind,
};
use crate::cell_durability::{
    begin_profile_hydration, finish_profile_hydration, Capture, CapturedStore, FlushOutcome,
    HydrateMode, HydrateOutcome,
};
use crate::cell_durability_trace::{FailedPhase, FlushTrace, TimingPhase};
use layout::{is_under, Layout};
use manifest::{
    manifest_key, same_content, EngineStamp, FileEntry, GraphBinding, Manifest, ParentRef,
    StoreRecord, MANIFEST_FORMAT,
};
use pointer::{
    now_ms, CheckpointPointer, CommitError, CommitRequest, FilePointer, HttpPointer, PointerRecord,
    Refusal,
};
use residency::Residency;
use store::{DirObjectStore, HttpObjectStore, ObjectStore};
use upload::{rel_string, BuildInput, ContentIndex, HashCache};

/// Where the checkpoint objects are: an absolute directory (or `file://`
/// URL), or the object route's `https://` base URL.
pub(crate) const OBJECT_STORE_ENV: &str = "GARDEN_OBJECT_STORE";
/// Bearer capability for the object route.
pub(crate) const OBJECT_TOKEN_ENV: &str = "GARDEN_OBJECT_TOKEN";
/// Where the checkpoint pointer is: an absolute file path (or `file://`
/// URL), or the graph's pointer `https://` URL.
pub(crate) const POINTER_ENV: &str = "GARDEN_CHECKPOINT_POINTER";
/// Bearer capability for the pointer (default: `GARDEN_OBJECT_TOKEN`).
pub(crate) const POINTER_TOKEN_ENV: &str = "GARDEN_CHECKPOINT_TOKEN";
/// The epoch this cell writes for (minted by the graph's Durable Object).
pub(crate) const EPOCH_ENV: &str = "GARDEN_PLANE_EPOCH";
/// This cell's holder name within its epoch.
pub(crate) const HOLDER_ENV: &str = "GARDEN_PLANE_HOLDER";
/// The plane's local state (hash-cache-free: the profile-origin marker and
/// the base's skeleton). Default: `.{profile name}.object-plane` beside the
/// profile.
pub(crate) const STATE_DIR_ENV: &str = "GARDEN_OBJECT_STATE_DIR";
/// Whether a hydrate writes the checkpoint's cold files too ([`ColdHydrate`]):
/// `lazy` (the default) or `whole`.
pub(crate) const COLD_HYDRATE_ENV: &str = "GARDEN_OBJECT_COLD_HYDRATE";
const GRAPH_ID_ENV: &str = "GARDEN_CELL_GRAPH_ID";
const OWNER_ENV: &str = "GARDEN_CELL_OWNER";
const GENERATION_ENV: &str = "GARDEN_CELL_GRAPH_GENERATION";

const ORIGIN_FILE: &str = "profile-origin.json";
const SKELETON_DIR: &str = "skeleton";
/// The authored files a RocksDB store directory may hold beside its own
/// (`cell_durability::copy_registered_store_sidecars`): they come from the
/// capture, never from the base.
const STORE_SIDECARS: [&str; 1] = ["constitution.ttl"];

/// What a hydrate does with the checkpoint's cold files (history payloads,
/// restore-point bundles, `.migration` keepsakes; `layout::file_class`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ColdHydrate {
    /// Leave them remote, recorded in the residency map; the cold seam
    /// (`durable_plane::cold`) fetches each on its first read (storage design
    /// section 4.4 rule 6). A graph whose history outgrows the disk can still
    /// open.
    #[default]
    Lazy,
    /// Write every file, cold ones last (the first ship's behaviour), for an
    /// operator who wants the whole graph on disk.
    Whole,
}

impl ColdHydrate {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "lazy" => Ok(Self::Lazy),
            "whole" => Ok(Self::Whole),
            other => Err(format!(
                "{COLD_HYDRATE_ENV}={other:?} is neither `lazy` (the default: cold files are \
                 fetched on first read) nor `whole` (hydrate them too)"
            )),
        }
    }
}

/// A local path or an HTTP(S) URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Endpoint {
    Local(PathBuf),
    Http(String),
}

impl Endpoint {
    pub(crate) fn parse(variable: &str, value: &str) -> Result<Self, String> {
        if let Some(rest) = value.strip_prefix("file://") {
            let path = PathBuf::from(rest);
            return if path.is_absolute() {
                Ok(Self::Local(path))
            } else {
                Err(format!(
                    "{variable}: a file:// URL must name an absolute path"
                ))
            };
        }
        if value.starts_with("https://") || value.starts_with("http://") {
            let url = url::Url::parse(value).map_err(|error| format!("{variable}: {error}"))?;
            if !url.username().is_empty() || url.password().is_some() {
                return Err(format!(
                    "{variable}: the URL may not carry credentials; put the capability in the \
                     token variable"
                ));
            }
            if url.query().is_some() || url.fragment().is_some() {
                return Err(format!(
                    "{variable}: the URL may not have a query or a fragment"
                ));
            }
            if url.scheme() == "http" {
                let loopback = match url.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(url::Host::Domain(name)) => name == "localhost",
                    None => false,
                };
                if !loopback {
                    return Err(format!(
                        "{variable}: plain http:// is allowed only to a loopback host; use https://"
                    ));
                }
            }
            return Ok(Self::Http(value.trim_end_matches('/').to_string()));
        }
        let path = PathBuf::from(value);
        if path.is_absolute() {
            Ok(Self::Local(path))
        } else {
            Err(format!(
                "{variable} must be an absolute path, a file:// URL or an https:// URL"
            ))
        }
    }
}

/// Everything the object plane is configured with (`docs/object-plane.md`,
/// "Environment").
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ObjectPlaneConfig {
    pub(crate) store: Endpoint,
    pub(crate) store_token: Option<String>,
    pub(crate) pointer: Endpoint,
    pub(crate) pointer_token: Option<String>,
    pub(crate) graph: GraphBinding,
    pub(crate) epoch: u64,
    pub(crate) holder: String,
    pub(crate) state_dir: Option<PathBuf>,
    pub(crate) layout: Layout,
    pub(crate) cold_hydrate: ColdHydrate,
}

impl std::fmt::Debug for ObjectPlaneConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = |token: &Option<String>| token.as_ref().map(|_| "<redacted>");
        formatter
            .debug_struct("ObjectPlaneConfig")
            .field("store", &self.store)
            .field("store_token", &redacted(&self.store_token))
            .field("pointer", &self.pointer)
            .field("pointer_token", &redacted(&self.pointer_token))
            .field("graph", &self.graph)
            .field("epoch", &self.epoch)
            .field("holder", &self.holder)
            .field("state_dir", &self.state_dir)
            .field("layout", &self.layout)
            .field("cold_hydrate", &self.cold_hydrate)
            .finish()
    }
}

impl ObjectPlaneConfig {
    /// The configuration `lookup` (an environment) describes.
    pub(crate) fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let get = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let store = get(OBJECT_STORE_ENV).ok_or_else(|| {
            format!("{OBJECT_STORE_ENV} is not set (a directory or an https:// URL for the checkpoint objects)")
        })?;
        let store = Endpoint::parse(OBJECT_STORE_ENV, &store)?;
        let pointer = get(POINTER_ENV).ok_or_else(|| {
            format!(
                "{POINTER_ENV} is not set (a file or an https:// URL for the checkpoint pointer)"
            )
        })?;
        let pointer = Endpoint::parse(POINTER_ENV, &pointer)?;
        let graph_id = get(GRAPH_ID_ENV).ok_or_else(|| {
            format!("{GRAPH_ID_ENV} is not set: every manifest names the graph it belongs to")
        })?;
        let generation = match get(GENERATION_ENV) {
            Some(value) => value
                .parse::<u64>()
                .map_err(|_| format!("{GENERATION_ENV}={value:?} is not a whole number"))?,
            None => 0,
        };
        let remote_pointer = matches!(pointer, Endpoint::Http(_));
        let epoch = match get(EPOCH_ENV) {
            Some(value) => value
                .parse::<u64>()
                .ok()
                .filter(|epoch| *epoch > 0)
                .ok_or_else(|| format!("{EPOCH_ENV}={value:?} is not a positive whole number"))?,
            None if remote_pointer => {
                return Err(format!(
                    "{EPOCH_ENV} is not set: the graph's Durable Object names the epoch this cell \
                     writes for"
                ))
            }
            // A file pointer admits any epoch at or above the newest it has
            // seen, so a later boot (a later time) fences an earlier one.
            None => now_ms().max(1),
        };
        let holder = match get(HOLDER_ENV) {
            Some(value) => value,
            None if remote_pointer => {
                return Err(format!(
                    "{HOLDER_ENV} is not set: the graph's Durable Object names this cell's holder"
                ))
            }
            None => format!("pid-{}", std::process::id()),
        };
        let state_dir = match get(STATE_DIR_ENV) {
            Some(value) => {
                let path = PathBuf::from(&value);
                if !path.is_absolute() {
                    return Err(format!("{STATE_DIR_ENV} must be an absolute path"));
                }
                Some(path)
            }
            None => None,
        };
        let cold_hydrate = match get(COLD_HYDRATE_ENV) {
            Some(value) => ColdHydrate::parse(&value)?,
            None => ColdHydrate::default(),
        };
        let store_token = get(OBJECT_TOKEN_ENV);
        let pointer_token = get(POINTER_TOKEN_ENV).or_else(|| store_token.clone());
        Ok(Self {
            store,
            store_token,
            pointer,
            pointer_token,
            graph: GraphBinding {
                owner: get(OWNER_ENV).unwrap_or_default(),
                graph_id,
                generation,
            },
            epoch,
            holder,
            state_dir,
            layout: Layout::default(),
            cold_hydrate,
        })
    }
}

/// The committed checkpoint this plane checkpoints against.
pub(crate) struct BaseCheckpoint {
    pub(crate) pointer: PointerRecord,
    pub(crate) manifest: Manifest,
    pub(crate) index: ContentIndex,
}

struct Attempt {
    label: String,
    seq: u64,
    /// The journal cut taken before this attempt; `None` for a plane with no
    /// journal (the checkpoint then claims no journal position).
    journal: Option<JournalCut>,
    base: Option<Arc<BaseCheckpoint>>,
    /// The absent cold entries when the attempt began, before its capture:
    /// what it carries forward. Taken here, not at publication, so a file
    /// fetched after the capture (in neither the capture nor the map by then)
    /// is still carried; a file deleted after it is carried once more and
    /// dropped by the next checkpoint (its tombstone outlives this commit).
    cold: Vec<FileEntry>,
}

/// What the last hydrate restored or kept, as a journal position
/// ([`CheckpointLog::hydrated_watermark`]).
///
/// [`CheckpointLog::hydrated_watermark`]: crate::journal::plane::CheckpointLog::hydrated_watermark
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Hydrated {
    /// No checkpoint (a fresh graph, or no hydrate yet): position 0.
    #[default]
    NoCheckpoint,
    /// A checkpoint whose manifest records `journal_watermark`.
    Covers(u64),
    /// A checkpoint taken without a journal: it makes no journal claim.
    NoClaim,
}

impl Hydrated {
    fn of(manifest: &Manifest) -> Self {
        match manifest.journal_watermark {
            Some(watermark) => Self::Covers(watermark),
            None => Self::NoClaim,
        }
    }
}

/// How hydrate treats a profile that already holds files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WarmPolicy {
    /// The checkpoint-only plane: keep it when it descends from exactly the
    /// committed checkpoint (the profile-origin marker), or when there is no
    /// checkpoint at all.
    KeepDescendant,
    /// The disk is a cache (a journaled plane): never keep a profile when a
    /// checkpoint exists, because the disk may hold effects the journal never
    /// received and replay onto it could mix them with older records. With no
    /// checkpoint, keep it only when `keep_unbacked` (the journal is empty too,
    /// so the profile is the graph's only copy: the first boot of a seeded or
    /// imported profile).
    Cache { keep_unbacked: bool },
}

#[derive(Default)]
struct PlaneState {
    base: Option<Arc<BaseCheckpoint>>,
    /// The next sequence this process may use; sequences are never reused.
    next_seq: u64,
    profile_dir: Option<PathBuf>,
    /// Set by a refused commit; every later checkpoint is refused.
    fenced: Option<String>,
    /// What the last hydrate restored or kept.
    hydrated: Hydrated,
    attempt: Option<Attempt>,
    /// Manifest keys this process stored and has not seen superseded, to
    /// recognise a commit of its own whose answer was lost.
    own_manifests: BTreeSet<String>,
    residency: Residency,
    /// This plane answers the cold seam for its profile (`durable_plane::cold`).
    cold: Option<cold::ColdActivation>,
    /// Tests: a direct read of an absent cold file panics (`cold::tripwire`).
    tripwire: bool,
}

struct Inner {
    config: ObjectPlaneConfig,
    store: Box<dyn ObjectStore>,
    pointer: Box<dyn CheckpointPointer>,
    state: Mutex<PlaneState>,
    cache: Mutex<HashCache>,
    labels: AtomicU64,
}

/// The object plane. Clones share one state (the base checkpoint in memory,
/// the hash cache, the residency map), which is what lets gardend's plane
/// selection hand out a fresh handle per call.
#[derive(Clone)]
pub struct ObjectPlane {
    inner: Arc<Inner>,
}

/// A handle that does not keep the plane alive (the cold seam's registry
/// holds these).
#[derive(Clone)]
pub(crate) struct WeakObjectPlane(std::sync::Weak<Inner>);

impl WeakObjectPlane {
    pub(crate) fn upgrade(&self) -> Option<ObjectPlane> {
        self.0.upgrade().map(|inner| ObjectPlane { inner })
    }
}

impl std::fmt::Debug for ObjectPlane {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObjectPlane")
            .field("config", &self.inner.config)
            .finish()
    }
}

impl PartialEq for ObjectPlane {
    fn eq(&self, other: &Self) -> bool {
        self.inner.config == other.inner.config
    }
}

impl Eq for ObjectPlane {}

/// The local marker that a profile descends from one committed checkpoint
/// (written after a hydrate and after each commit, outside the profile).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProfileOrigin {
    graph: GraphBinding,
    profile: String,
    seq: u64,
    manifest_b3: String,
}

impl ProfileOrigin {
    fn of(graph: &GraphBinding, record: &PointerRecord, profile: &Path) -> Self {
        Self {
            graph: graph.clone(),
            profile: profile.to_string_lossy().into_owned(),
            seq: record.seq,
            manifest_b3: record.manifest_b3.clone(),
        }
    }
}

/// The name a checkpoint goes by in hydrate testimony.
pub(crate) fn checkpoint_id(record: &PointerRecord) -> String {
    format!("ckpt-{:012}-e{:010}", record.seq, record.epoch)
}

impl ObjectPlane {
    /// The plane `config` describes. No I/O: nothing is read or written until
    /// the first hydrate or checkpoint.
    pub(crate) fn from_config(config: ObjectPlaneConfig) -> Result<Self, String> {
        let store: Box<dyn ObjectStore> = match &config.store {
            Endpoint::Local(path) => Box::new(DirObjectStore::new(path.clone())),
            Endpoint::Http(url) => Box::new(HttpObjectStore::new(url, config.store_token.clone())?),
        };
        let pointer: Box<dyn CheckpointPointer> = match &config.pointer {
            Endpoint::Local(path) => Box::new(FilePointer::new(path.clone())),
            Endpoint::Http(url) => Box::new(HttpPointer::new(url, config.pointer_token.clone())?),
        };
        Ok(Self::with_parts(config, store, pointer))
    }

    /// The plane over a given transport and pointer.
    pub(crate) fn with_parts(
        config: ObjectPlaneConfig,
        store: Box<dyn ObjectStore>,
        pointer: Box<dyn CheckpointPointer>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                store,
                pointer,
                state: Mutex::new(PlaneState::default()),
                cache: Mutex::new(HashCache::default()),
                labels: AtomicU64::new(0),
            }),
        }
    }

    pub(crate) fn store(&self) -> &dyn ObjectStore {
        &*self.inner.store
    }

    pub(crate) fn downgrade(&self) -> WeakObjectPlane {
        WeakObjectPlane(Arc::downgrade(&self.inner))
    }

    /// How many cold files of the current checkpoint are not on local disk.
    pub(crate) fn absent_cold_files(&self) -> usize {
        self.lock().residency.absent_count()
    }

    /// What this plane was configured with: among it the epoch and holder
    /// every commit carries.
    pub(crate) fn config(&self) -> &ObjectPlaneConfig {
        &self.inner.config
    }

    /// The content hash the current checkpoint records for a profile file:
    /// what a projection stamp can be rewritten from after a hydrate (storage
    /// design section 5 row 12), since a hydrated file has a new inode.
    pub(crate) fn checkpoint_file_hash(&self, rel: &str) -> Option<String> {
        self.lock()
            .base
            .as_ref()
            .and_then(|base| base.manifest.entry(rel).map(|entry| entry.b3.clone()))
    }

    /// The pointer record of the checkpoint this plane holds as its base: the one it hydrated,
    /// or the last it committed. `None` before any.
    pub(crate) fn committed_pointer(&self) -> Option<pointer::PointerRecord> {
        self.lock().base.as_ref().map(|base| base.pointer.clone())
    }

    fn lock(&self) -> MutexGuard<'_, PlaneState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn state_dir(&self, profile_dir: &Path) -> Result<PathBuf, String> {
        let dir = match &self.inner.config.state_dir {
            Some(dir) => dir.clone(),
            None => {
                let parent = profile_dir.parent().ok_or_else(|| {
                    format!("profile dir {} has no parent", profile_dir.display())
                })?;
                let name = profile_dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "profile".into());
                parent.join(format!(".{name}.object-plane"))
            }
        };
        if dir.starts_with(profile_dir) {
            return Err(format!(
                "the object plane's state dir {} lies inside the profile it describes",
                dir.display()
            ));
        }
        Ok(dir)
    }

    fn load_base(&self, record: PointerRecord) -> Result<Arc<BaseCheckpoint>, String> {
        let manifest = gc::fetch_manifest(self.store(), &record, &self.inner.config.graph)?;
        let ours = crate::storage_format::STORAGE_FORMAT;
        if manifest.engine.storage_format != ours {
            return Err(format!(
                "checkpoint {} was written by gardend {} in storage format {}; this gardend reads {ours}",
                record.seq, manifest.engine.gardend, manifest.engine.storage_format
            ));
        }
        Ok(Arc::new(BaseCheckpoint {
            index: ContentIndex::of(&manifest),
            pointer: record,
            manifest,
        }))
    }

    /// The base: in memory, or read from the pointer once.
    fn current_base(&self) -> Result<Option<Arc<BaseCheckpoint>>, String> {
        let cached = self.lock().base.clone();
        if let Some(base) = cached {
            return Ok(Some(base));
        }
        let Some(record) = self.inner.pointer.read()? else {
            return Ok(None);
        };
        let base = self.load_base(record)?;
        self.lock().base = Some(Arc::clone(&base));
        Ok(Some(base))
    }

    fn take_attempt(&self, label: &str) -> Result<Attempt, String> {
        let mut state = self.lock();
        match state.attempt.take() {
            Some(attempt) if attempt.label == label => Ok(attempt),
            Some(other) => {
                let message = format!(
                    "checkpoint {label} was not begun on this plane (it began {})",
                    other.label
                );
                state.attempt = Some(other);
                Err(message)
            }
            None => Err(format!("checkpoint {label} was not begun on this plane")),
        }
    }

    /// A refused commit: either our own earlier commit applied and its answer
    /// was lost (adopt it; this attempt's objects are garbage), or another
    /// writer holds the graph (fenced, latched).
    fn refused(
        &self,
        seq: u64,
        reason: Refusal,
        current: Option<PointerRecord>,
        mut outcome: FlushOutcome,
    ) -> Result<CheckpointOutcome, String> {
        outcome.published = false;
        if reason == Refusal::Stale {
            if let Some(record) = current.clone() {
                let ours = record.epoch == self.inner.config.epoch
                    && self.lock().own_manifests.contains(&record.manifest_key);
                if ours {
                    let adopted = record.seq;
                    let base = self.load_base(record)?;
                    self.lock().base = Some(base);
                    return Err(format!(
                        "checkpoint {seq} not committed: this cell's own checkpoint {adopted} had \
                         already committed (its answer was lost); it is now the base, retry"
                    ));
                }
            }
        }
        let message = format!(
            "checkpoint {seq} refused by {} ({reason:?}): the pointer holds checkpoint {:?} of \
             epoch {:?}; this cell (epoch {}) is fenced: lost work, never corruption",
            self.inner.pointer.describe(),
            current.as_ref().map(|record| record.seq),
            current.as_ref().map(|record| record.epoch),
            self.inner.config.epoch
        );
        log::warn!("{message}");
        self.lock().fenced = Some(message);
        Ok(CheckpointOutcome::Fenced(outcome))
    }

    /// After a commit: the new base, the hash cache and residency follow it,
    /// and the local marker names it.
    fn committed(
        &self,
        profile_dir: &Path,
        record: PointerRecord,
        manifest: Manifest,
        now_resident: &[String],
    ) {
        let base = Arc::new(BaseCheckpoint {
            index: ContentIndex::of(&manifest),
            pointer: record,
            manifest,
        });
        self.inner
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(&base.manifest);
        {
            let mut state = self.lock();
            state.residency.rebase(&base.manifest);
            for rel in now_resident {
                state.residency.mark_resident(rel);
            }
            state.base = Some(Arc::clone(&base));
            state.own_manifests.clear();
        }
        match self.state_dir(profile_dir) {
            Ok(state_dir) => {
                let origin =
                    ProfileOrigin::of(&self.inner.config.graph, &base.pointer, profile_dir);
                if let Err(error) = write_origin(&state_dir, &origin) {
                    log::warn!("object plane: could not record the profile's origin: {error}");
                }
                prune_skeletons(&state_dir, &skeleton_path(&state_dir, &base));
            }
            Err(error) => log::warn!("object plane: {error}"),
        }
    }
}

#[cfg(test)]
impl ObjectPlane {
    /// Evict a cold file of the current checkpoint from the local disk, as
    /// the cold seam will (tests only; the first ship never evicts).
    pub(crate) fn evict_for_test(&self, rel: &str) -> Result<(), String> {
        let mut state = self.lock();
        let mut path = state
            .profile_dir
            .clone()
            .ok_or("the plane knows no profile")?;
        let entry = state
            .base
            .as_ref()
            .and_then(|base| base.manifest.entry(rel).cloned())
            .ok_or_else(|| format!("{rel} is not in the current checkpoint"))?;
        state.residency.mark_absent(&entry)?;
        for part in rel.split('/') {
            path.push(part);
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // A lazy hydrate never wrote it.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("evict {}: {error}", path.display())),
        }
    }

    /// Arm the cold seam's tripwire for this plane: a direct read of one of
    /// its absent cold files panics (`cold::tripwire`).
    pub(crate) fn arm_cold_tripwire_for_test(&self) {
        self.lock().tripwire = true;
    }
}

// ------------------------------------------------------------- local state

fn has_content(profile_dir: &Path) -> bool {
    fs::read_dir(profile_dir)
        .map(|entries| entries.flatten().any(|entry| entry.file_name() != ".lock"))
        .unwrap_or(false)
}

fn write_origin(state_dir: &Path, origin: &ProfileOrigin) -> Result<(), String> {
    fs::create_dir_all(state_dir)
        .map_err(|error| format!("create {}: {error}", state_dir.display()))?;
    let path = state_dir.join(ORIGIN_FILE);
    let temp = state_dir.join(format!(".{ORIGIN_FILE}.tmp-{}", std::process::id()));
    let bytes =
        serde_json::to_vec_pretty(origin).map_err(|error| format!("encode origin: {error}"))?;
    let mut file =
        fs::File::create(&temp).map_err(|error| format!("create {}: {error}", temp.display()))?;
    file.write_all(&bytes)
        .and_then(|()| crate::storage_atomic::traced_sync(&file, "object_plane_origin"))
        .map_err(|error| format!("write {}: {error}", temp.display()))?;
    drop(file);
    fs::rename(&temp, &path).map_err(|error| format!("rename {}: {error}", path.display()))
}

fn read_origin(state_dir: &Path) -> Option<ProfileOrigin> {
    fs::read(state_dir.join(ORIGIN_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn remove_origin(state_dir: &Path) -> Result<(), String> {
    match fs::remove_file(state_dir.join(ORIGIN_FILE)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove the profile-origin marker: {error}")),
    }
}

fn skeleton_path(state_dir: &Path, base: &BaseCheckpoint) -> PathBuf {
    let b3 = &base.pointer.manifest_b3;
    state_dir.join(SKELETON_DIR).join(format!(
        "{:012}-{}",
        base.pointer.seq,
        &b3[..16.min(b3.len())]
    ))
}

static SKELETON_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The base's directory form: one directory per RocksDB store it holds,
/// nothing else. The clean-store rule asks only whether the base holds a
/// store (`previous.join(rel).is_dir()`), and the hydrated-clean proof only
/// whether that path is the one hydrate recorded; the store's files are
/// carried forward from the manifest, never read from here.
fn ensure_skeleton(state_dir: &Path, base: &BaseCheckpoint) -> Result<PathBuf, String> {
    let dir = skeleton_path(state_dir, base);
    if dir.is_dir() {
        return Ok(dir);
    }
    let parent = state_dir.join(SKELETON_DIR);
    fs::create_dir_all(&parent).map_err(|error| format!("create {}: {error}", parent.display()))?;
    let building = parent.join(format!(
        ".building-{}-{}",
        std::process::id(),
        SKELETON_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&building);
    let mut roots: BTreeSet<String> = base
        .manifest
        .stores
        .iter()
        .map(|store| store.path.clone())
        .collect();
    roots.extend(
        base.manifest
            .files
            .iter()
            .filter_map(|entry| layout::store_root(&entry.path)),
    );
    fs::create_dir_all(&building)
        .map_err(|error| format!("create {}: {error}", building.display()))?;
    for root in roots.iter().filter(|root| layout::safe_relative(root)) {
        let path = building.join(root);
        fs::create_dir_all(&path).map_err(|error| format!("create {}: {error}", path.display()))?;
    }
    match fs::rename(&building, &dir) {
        Ok(()) => Ok(dir),
        Err(_) if dir.is_dir() => {
            let _ = fs::remove_dir_all(&building);
            Ok(dir)
        }
        Err(error) => Err(format!("create {}: {error}", dir.display())),
    }
}

fn prune_skeletons(state_dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(state_dir.join(SKELETON_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.path() != keep {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Staging trees an earlier process left beside the profile (`capture_profile`
/// stages there as `.{label}.staging`, and a kill leaves one behind). Only
/// another process's: the label carries the pid that staged it.
fn remove_stale_staging(profile_dir: &Path) {
    let Some(parent) = profile_dir.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let ours = std::process::id().to_string();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(label) = name
            .strip_prefix(".object-")
            .and_then(|rest| rest.strip_suffix(".staging"))
        else {
            continue;
        };
        // `{seq}-e{epoch}-{pid}-{counter}`
        let pid = label.split('-').nth(2);
        if pid.is_some_and(|pid| pid != ours) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Move a profile that does not descend from the committed checkpoint aside
/// (never delete it: on a self-hosted disk it may hold the only copy of
/// something).
fn displace(profile_dir: &Path) -> Result<PathBuf, String> {
    let name = profile_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "profile".into());
    let target = profile_dir.with_file_name(format!("{name}.displaced-{}", now_ms()));
    fs::rename(profile_dir, &target).map_err(|error| {
        format!(
            "the profile {} does not descend from the committed checkpoint and could not be \
             moved aside to {} ({error}); empty it or point GARDEN_PROFILE_DIR at an empty \
             directory",
            profile_dir.display(),
            target.display()
        )
    })?;
    Ok(target)
}

/// The residency map of a profile kept on a same-disk restart: every cold
/// file of `manifest` that is not on disk is absent, when its directory is
/// (a lazy hydrate makes the directories of the files it leaves remote, so a
/// missing directory means the earlier process removed it, and the files
/// with it). A tombstone the earlier process held only in memory is lost: a
/// cold file it deleted after its last commit, from a directory that is
/// still there, is carried again, as an orphan payload nothing names.
fn residency_on_disk(profile_dir: &Path, manifest: &Manifest) -> Result<Residency, String> {
    let mut residency = Residency::all_resident();
    for entry in hydrate::hydrated_entries(manifest, |entry| {
        layout::left_remote(&entry.path, entry.class)
    }) {
        let path = hydrate::entry_path(profile_dir, &entry.path)?;
        let directory_kept = path.parent().is_some_and(Path::is_dir);
        if directory_kept && fs::symlink_metadata(&path).is_err() {
            residency.mark_absent(entry)?;
        }
    }
    Ok(residency)
}

// ---------------------------------------------------------- checkpoint parts

fn is_store_sidecar(path: &str, store: &str) -> bool {
    STORE_SIDECARS
        .iter()
        .any(|name| path.len() == store.len() + 1 + name.len() && path.ends_with(*name))
}

/// Entries taken from the base without reading the local disk: every file of
/// each clean store (its RocksDB files; its authored sidecars come from the
/// capture), and every cold file not resident.
fn carried_entries(
    base: Option<&BaseCheckpoint>,
    clean: &[String],
    cold: &[FileEntry],
) -> Result<Vec<FileEntry>, String> {
    let mut carried = Vec::new();
    if !clean.is_empty() {
        let base = base.ok_or_else(|| {
            "the capture left stores out as clean, but the plane has no checkpoint to carry \
             them from"
                .to_string()
        })?;
        for rel in clean {
            let before = carried.len();
            carried.extend(
                base.manifest
                    .files
                    .iter()
                    .filter(|entry| {
                        is_under(&entry.path, rel) && !is_store_sidecar(&entry.path, rel)
                    })
                    .cloned(),
            );
            if carried.len() == before {
                return Err(format!(
                    "store {rel} is clean, but checkpoint {} holds none of its files: refusing to \
                     publish a checkpoint without it",
                    base.pointer.seq
                ));
            }
        }
    }
    carried.extend(cold.iter().cloned());
    Ok(carried)
}

/// Which of `entries` the capture in `staging` holds after all (fetched, or
/// written again, between the attempt's start and its capture): they are
/// resident now. One directory listing per directory that holds any.
fn staged_among(staging: &Path, entries: &[FileEntry]) -> Vec<String> {
    let mut by_dir: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for entry in entries {
        let (dir, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
        by_dir.entry(dir).or_default().push(name);
    }
    let mut staged = Vec::new();
    for (dir, names) in by_dir {
        let mut path = staging.to_path_buf();
        for part in dir.split('/').filter(|part| !part.is_empty()) {
            path.push(part);
        }
        let Ok(listing) = fs::read_dir(&path) else {
            continue;
        };
        let present: BTreeSet<String> = listing
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        for name in names {
            if present.contains(name) {
                staged.push(if dir.is_empty() {
                    name.to_string()
                } else {
                    format!("{dir}/{name}")
                });
            }
        }
    }
    staged
}

fn store_records(
    captured: &[CapturedStore],
    base: Option<&BaseCheckpoint>,
    clean: &[String],
) -> Result<Vec<StoreRecord>, String> {
    let mut records: BTreeMap<String, StoreRecord> = BTreeMap::new();
    for store in captured {
        let path = rel_string(&store.rel)?;
        records.insert(
            path.clone(),
            StoreRecord {
                path,
                covered_write_epoch: store.covered_write_epoch,
                rocks_sequence: store.rocks_sequence,
            },
        );
    }
    if let Some(base) = base {
        for record in &base.manifest.stores {
            if clean.contains(&record.path) && !records.contains_key(&record.path) {
                records.insert(record.path.clone(), record.clone());
            }
        }
    }
    Ok(records.into_values().collect())
}

/// Every top-level profile entry the capture should hold is in the
/// checkpoint: the snapshot plane's completeness insurance, for an
/// inventory (a walk or skip regression must not silently drop a subtree).
fn verify_complete(
    profile_dir: &Path,
    staging: &Path,
    carried: &[FileEntry],
) -> Result<(), String> {
    let mut present: BTreeSet<String> = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(staging) {
        for entry in entries.flatten() {
            present.insert(entry.file_name().to_string_lossy().into_owned());
        }
    }
    for entry in carried {
        if let Some(top) = entry.path.split('/').next() {
            present.insert(top.to_string());
        }
    }
    let entries = fs::read_dir(profile_dir)
        .map_err(|error| format!("read profile dir {}: {error}", profile_dir.display()))?;
    let mut missing = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("read profile entry: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        let skipped = if is_dir {
            name == "models"
                || crate::cell_durability::dir_is_effectively_empty_where(
                    profile_dir,
                    &entry.path(),
                    &crate::durable_plane::classes::in_object_checkpoint,
                )
        } else {
            crate::cell_durability::is_ephemeral_profile_file(&name)
                || !crate::durable_plane::classes::in_object_checkpoint(&name)
        };
        if !skipped && !present.contains(&name) {
            missing.push(name);
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        missing.sort();
        Err(format!(
            "checkpoint is missing top-level profile entries {missing:?}: refusing to publish"
        ))
    }
}

/// Test-only kill points: the checkpoint returns at the named step exactly
/// as a killed process would stop there (nothing after it runs, nothing is
/// cleaned up), so a test can wake a fresh plane over what is left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KillPoint {
    /// Objects uploaded, no manifest stored.
    AfterUploads,
    /// Manifest stored, commit not sent.
    AfterManifestPut,
    /// Commit applied, nothing local recorded (a lost reply, or a kill).
    AfterCommit,
}

#[cfg(test)]
thread_local! {
    static KILL_AT: std::cell::Cell<Option<KillPoint>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn kill_at(point: Option<KillPoint>) {
    KILL_AT.with(|slot| slot.set(point));
}

fn kill_point(point: KillPoint) -> Result<(), String> {
    #[cfg(test)]
    let killed = KILL_AT.with(|slot| slot.get()) == Some(point);
    #[cfg(not(test))]
    let killed = false;
    if killed {
        return Err(format!("killed at {point:?} (test)"));
    }
    Ok(())
}

// ------------------------------------------------------- the plane's steps

impl ObjectPlane {
    /// Hydrate under `policy` (see [`WarmPolicy`]); the trait's `hydrate` is
    /// `KeepDescendant`, a journaled plane's is `Cache`.
    fn hydrate_with(
        &self,
        profile_dir: &Path,
        policy: WarmPolicy,
    ) -> Result<HydrateOutcome, String> {
        let epoch_before_copy = begin_profile_hydration(profile_dir);
        let state_dir = self.state_dir(profile_dir)?;
        remove_stale_staging(profile_dir);
        {
            let mut state = self.lock();
            state.profile_dir = Some(profile_dir.to_path_buf());
            state.residency = Residency::all_resident();
            state.base = None;
            state.hydrated = Hydrated::NoCheckpoint;
            // From here the cold seam asks this plane about the profile.
            state.cold = Some(cold::activate(profile_dir, self));
        }
        let mut non_empty = has_content(profile_dir);
        let Some(record) = self.inner.pointer.read()? else {
            if non_empty
                && policy
                    == (WarmPolicy::Cache {
                        keep_unbacked: false,
                    })
            {
                let displaced = displace(profile_dir)?;
                log::warn!(
                    "object hydrate: {} holds no checkpoint, but the journal holds batches, so \
                     the profile {} is not the graph's only copy and may hold effects the \
                     journal never received; moved it aside to {}",
                    self.inner.pointer.describe(),
                    profile_dir.display(),
                    displaced.display()
                );
                non_empty = false;
            }
            log::info!(
                "object hydrate: {} holds no checkpoint yet; {} profile {}",
                self.inner.pointer.describe(),
                if non_empty {
                    "keeping the existing"
                } else {
                    "starting a fresh"
                },
                profile_dir.display()
            );
            return Ok(HydrateOutcome {
                mode: if non_empty {
                    HydrateMode::WarmProfile
                } else {
                    HydrateMode::Fresh
                },
                snapshot_id: None,
                hydrated_bytes: None,
            });
        };
        let base = self.load_base(record)?;
        let origin = ProfileOrigin::of(&self.inner.config.graph, &base.pointer, profile_dir);
        if non_empty {
            let descends = read_origin(&state_dir).as_ref() == Some(&origin);
            if descends && policy == WarmPolicy::KeepDescendant {
                let residency = residency_on_disk(profile_dir, &base.manifest)?;
                log::info!(
                    "object hydrate skipped: {} descends from checkpoint {} (same-disk restart; \
                     {} cold files not on disk)",
                    profile_dir.display(),
                    base.pointer.seq,
                    residency.absent_count()
                );
                let mut state = self.lock();
                state.hydrated = Hydrated::of(&base.manifest);
                state.residency = residency;
                state.base = Some(base);
                return Ok(HydrateOutcome {
                    mode: HydrateMode::WarmProfile,
                    snapshot_id: None,
                    hydrated_bytes: None,
                });
            }
            let displaced = displace(profile_dir)?;
            log::warn!(
                "object hydrate: {} {} checkpoint {}; moved it aside to {}",
                profile_dir.display(),
                if descends {
                    "descends from, but a journaled plane treats its disk as a cache and never \
                     replays onto it,"
                } else {
                    "does not descend from"
                },
                base.pointer.seq,
                displaced.display()
            );
        }

        let started = Instant::now();
        // A hydrate that dies part way leaves no marker, so the next boot
        // moves the partial profile aside instead of trusting it.
        remove_origin(&state_dir)?;
        fs::create_dir_all(profile_dir)
            .map_err(|error| format!("create profile dir {}: {error}", profile_dir.display()))?;
        // Cold files stay remote unless the operator asked for the whole graph:
        // each is fetched on its first read through the cold seam. Their
        // directories are made, so a presence check answers as before.
        let lazy = self.inner.config.cold_hydrate == ColdHydrate::Lazy;
        let report = hydrate::write_tree(self.store(), &base.manifest, profile_dir, |entry| {
            !(lazy && layout::left_remote(&entry.path, entry.class))
        })?;
        let mut residency = Residency::all_resident();
        let mut cold_bytes = 0u64;
        if lazy {
            let absent = hydrate::hydrated_entries(&base.manifest, |entry| {
                layout::left_remote(&entry.path, entry.class)
            });
            hydrate::create_parent_dirs(profile_dir, absent.iter().copied())?;
            for entry in absent {
                cold_bytes += entry.size;
                residency.mark_absent(entry)?;
            }
        }
        let (files, bytes, objects) = (report.files, report.bytes, report.objects);
        {
            let mut cache = self
                .inner
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *cache = HashCache::default();
            for (rel, identity, b3) in report.written {
                cache.insert(rel, identity, b3);
            }
        }
        let skeleton = ensure_skeleton(&state_dir, &base)?;
        prune_skeletons(&state_dir, &skeleton);
        finish_profile_hydration(profile_dir, &skeleton, epoch_before_copy);
        write_origin(&state_dir, &origin)?;
        let snapshot_id = checkpoint_id(&base.pointer);
        log::info!(
            "object hydrate: restored checkpoint {} ({files} files, {bytes} bytes, {objects} \
             objects) from {} into {} in {:?}; {} cold files ({cold_bytes} bytes) left remote",
            base.pointer.seq,
            self.inner.store.describe(),
            profile_dir.display(),
            started.elapsed(),
            residency.absent_count()
        );
        {
            let mut state = self.lock();
            state.hydrated = Hydrated::of(&base.manifest);
            state.residency = residency;
            state.base = Some(base);
        }
        Ok(HydrateOutcome {
            mode: HydrateMode::Restored,
            snapshot_id: Some(snapshot_id),
            hydrated_bytes: Some(bytes),
        })
    }

    /// Admission and base for one attempt; `journal` is the cut the caller
    /// took before it (`None`: this plane keeps no journal).
    fn begin_with(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
        journal: Option<JournalCut>,
    ) -> Result<CheckpointStart, String> {
        let started = Instant::now();
        let fenced = self.lock().fenced.clone();
        if let Some(reason) = fenced {
            log::warn!("object checkpoint refused before any work: {reason}");
            return Ok(CheckpointStart::Fenced);
        }
        let base = self.current_base()?;
        trace.set_previous_sequence(base.as_ref().map(|base| base.pointer.seq));
        let state_dir = self.state_dir(profile_dir)?;
        let previous = match &base {
            Some(base) => Some(ensure_skeleton(&state_dir, base)?),
            None => None,
        };
        let base_seq = base.as_ref().map_or(0, |base| base.pointer.seq);
        let mut state = self.lock();
        let seq = state.next_seq.max(base_seq + 1);
        state.next_seq = seq + 1;
        state.profile_dir = Some(profile_dir.to_path_buf());
        let label = format!(
            "object-{seq:012}-e{:010}-{}-{}",
            self.inner.config.epoch,
            std::process::id(),
            self.inner.labels.fetch_add(1, Ordering::Relaxed)
        );
        let cold = state.residency.carried_forward();
        state.attempt = Some(Attempt {
            label: label.clone(),
            seq,
            journal,
            base,
            cold,
        });
        drop(state);
        Ok(CheckpointStart::Ready(CheckpointBase {
            sequence: seq,
            staging_label: label,
            previous,
            started,
        }))
    }

    /// Publish a capture taken against `base` (the trait's `checkpoint`).
    fn publish(
        &self,
        base: CheckpointBase,
        mut capture: Capture,
        trace: &FlushTrace,
    ) -> Result<CheckpointOutcome, String> {
        let attempt = self.take_attempt(&base.staging_label)?;
        let seq = attempt.seq;
        let config = &self.inner.config;
        let profile_dir = capture.profile_dir().to_path_buf();
        let staging = capture.staging_dir().to_path_buf();
        let clean: Vec<String> = capture
            .clean_store_rels()
            .iter()
            .map(|rel| rel_string(rel))
            .collect::<Result<_, _>>()?;
        let mut outcome = capture.outcome();
        // Absent cold files the capture holds after all are resident from the
        // commit on; the rest are carried forward from the base.
        let now_resident = staged_among(&staging, &attempt.cold);
        let carried = carried_entries(attempt.base.as_deref(), &clean, &attempt.cold)?;
        // The one read of the live profile, under the store lifecycle gate the
        // capture still holds; the gate is released here, before any byte is
        // hashed or sent (holding it across a ship walk is what stalled
        // queries for 20 minutes once).
        {
            let _lifecycle_hold = capture.take_lifecycle_hold();
            trace.set_phase(FailedPhase::Decision);
            verify_complete(&profile_dir, &staging, &carried)?;
        }

        trace.set_phase(FailedPhase::Walk);
        let walk = trace.timer(TimingPhase::Walk);
        let built = upload::build(BuildInput {
            store: self.store(),
            layout: config.layout,
            staging: &staging,
            carried,
            index: attempt.base.as_ref().map(|base| &base.index),
            cache: &self.inner.cache,
        })?;
        drop(walk);
        outcome.files_copied += built.report.objects_put;
        outcome.files_linked += built.report.files_reused;
        outcome.bytes_copied += built.report.bytes_put;
        trace.observe_io(
            outcome.files_copied,
            outcome.files_linked,
            outcome.stores_backed_up,
            outcome.bytes_copied,
        );
        kill_point(KillPoint::AfterUploads)?;

        trace.set_phase(FailedPhase::Decision);
        let decision = trace.timer(TimingPhase::Decision);
        // The watermark this checkpoint claims: `H0` of the cut, or none.
        let journal = attempt.journal.map(|cut| cut.sealed.0);
        if let Some(base) = &attempt.base {
            // Unchanged needs the base to hold every effect of the cut too: a
            // record above the base's watermark that changed the disk must be
            // claimed by a new checkpoint before the journal may drop it. The
            // checkpoint markers the journal sequences after each commit
            // change nothing and do not count.
            let journal_covered = match (attempt.journal, base.manifest.journal_watermark) {
                (None, _) => true,
                (Some(cut), Some(covered)) => cut.effects.0 <= covered,
                (Some(_), None) => false,
            };
            if journal_covered && same_content(&base.manifest.files, &built.files) {
                // The committed base holds every byte of this capture: the
                // capture's epochs are covered by a committed checkpoint, so
                // its stores are acknowledged as they would be on a commit.
                capture.acknowledge_committed(trace);
                log::debug!(
                    "object checkpoint unchanged: checkpoint {} already holds this capture \
                     ({} files read, none uploaded)",
                    base.pointer.seq,
                    built.report.files_read
                );
                return Ok(CheckpointOutcome::Unchanged);
            }
        }
        drop(decision);

        trace.set_phase(FailedPhase::Publish);
        let publish = trace.timer(TimingPhase::Publish);
        let manifest = Manifest {
            format: MANIFEST_FORMAT,
            graph: config.graph.clone(),
            seq,
            epoch: config.epoch,
            parent: attempt.base.as_ref().map(|base| ParentRef {
                seq: base.pointer.seq,
                b3: base.pointer.manifest_b3.clone(),
            }),
            created_ms: now_ms(),
            engine: EngineStamp::current(),
            journal_watermark: journal,
            stores: store_records(capture.stores(), attempt.base.as_deref(), &clean)?,
            packs: built.packs,
            files: built.files,
        };
        let encoded = manifest.encode()?;
        let key = manifest_key(seq, config.epoch);
        self.lock().own_manifests.insert(key.clone());
        gc::put_manifest(self.store(), &key, &encoded)?;
        kill_point(KillPoint::AfterManifestPut)?;
        let request = CommitRequest {
            epoch: config.epoch,
            holder: config.holder.clone(),
            parent_seq: attempt.base.as_ref().map_or(0, |base| base.pointer.seq),
            seq,
            manifest_key: key.clone(),
            manifest_b3: encoded.b3.clone(),
            manifest_size: encoded.bytes.len() as u64,
            journal_watermark: journal,
        };
        let record = match self.inner.pointer.commit(&request) {
            Ok(record) => record,
            Err(CommitError::Unavailable(message)) => {
                // Not fatal: the previous checkpoint is current and whole; the
                // next trigger retries with a fresh sequence.
                return Err(format!("checkpoint {seq} not committed: {message}"));
            }
            Err(CommitError::Refused { reason, current }) => {
                return self.refused(seq, reason, current, outcome);
            }
        };
        kill_point(KillPoint::AfterCommit)?;
        drop(publish);

        outcome.published = true;
        trace.set_snapshot_sequence(seq);
        // Readable by any successor from the commit on, whatever happens next.
        capture.mark_visible();
        // Committed and current; nothing older is retired here (that is the
        // scheduled garbage collection's).
        capture.acknowledge_committed(trace);
        // The caller tells the journal (`JournaledPlane::checkpoint`): only
        // now, after the pointer commit, may it drop what `H0` covers.
        let covers = Coverage {
            write_epoch: capture.coverage().write_epoch,
            journal: attempt.journal.map(|cut| cut.sealed),
        };
        let files = manifest.files.len();
        self.committed(&profile_dir, record, manifest, &now_resident);
        log::info!(
            "object checkpoint {seq} committed as {key}: {files} files, {} objects uploaded \
             ({} bytes), {} files reused, {} stores backed up, in {:?}",
            built.report.objects_put,
            built.report.bytes_put,
            built.report.files_reused,
            outcome.stores_backed_up,
            base.started.elapsed()
        );
        Ok(CheckpointOutcome::Published(Commit { outcome, covers }))
    }
}

// ------------------------------------------------------------- the plane

impl DurablePlane for ObjectPlane {
    fn kind(&self) -> PlaneKind {
        PlaneKind::Object
    }

    /// Make the profile hold the committed checkpoint (`docs/object-plane.md`,
    /// "Hydrate"):
    ///
    /// * no checkpoint yet: the profile is used as it is (`Fresh` when empty;
    ///   `WarmProfile` otherwise, and the first checkpoint uploads it);
    /// * an empty profile: every file of the checkpoint, verified (`Restored`);
    /// * a non-empty profile: kept (`WarmProfile`) only when the local marker
    ///   says it descends from exactly the committed checkpoint; otherwise it
    ///   is moved aside, never deleted, and the checkpoint is hydrated.
    fn hydrate(&self, profile_dir: &Path) -> Result<HydrateOutcome, String> {
        self.hydrate_with(profile_dir, WarmPolicy::KeepDescendant)
    }

    fn replay(&self, _profile_dir: &Path) -> Result<(), String> {
        Ok(())
    }

    fn begin_checkpoint(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
    ) -> Result<CheckpointStart, String> {
        self.begin_with(profile_dir, trace, None)
    }

    /// Nothing was uploaded for an attempt whose capture deferred.
    fn abandon_checkpoint(&self, base: CheckpointBase) -> Result<(), String> {
        let _ = self.take_attempt(&base.staging_label);
        Ok(())
    }

    fn checkpoint(
        &self,
        base: CheckpointBase,
        capture: Capture,
        trace: &FlushTrace,
    ) -> Result<CheckpointOutcome, String> {
        self.publish(base, capture, trace)
    }

    fn journal(&self, _records: &[JournalRecord<'_>]) -> Result<Option<JournalSeq>, String> {
        Ok(None)
    }

    fn durable(&self, _seq: JournalSeq) -> DurableWait {
        Box::pin(std::future::ready(DurableAck::NoJournal))
    }

    fn seal_and_ship(&self) -> Result<(), String> {
        Ok(())
    }

    /// Without a journal a bulk load is captured by the next checkpoint like
    /// any other write.
    fn ingest_barrier(
        &self,
        _store: Option<&Path>,
        _ingest_epoch: Option<u64>,
    ) -> Result<Option<JournalSeq>, String> {
        Ok(None)
    }

    /// Write an absent cold file from its objects (one GET, verified): see
    /// [`ObjectPlane::fetch_absent`].
    fn fetch_cold(&self, path: &Path) -> Result<ColdFetch, String> {
        self.fetch_absent(path, false).map(|_| ColdFetch::Resident)
    }

    fn cold_delete(&self, path: &Path) -> Result<(), String> {
        self.cold_delete_counted(path).map(|_| ())
    }

    fn materialize(&self, prefix: &Path) -> Result<(), String> {
        self.fetch_absent(prefix, true).map(|_| ())
    }
}

// -------------------------------------------------------------- the cold seam

impl ObjectPlane {
    /// `path` relative to this plane's profile, as the manifest spells it;
    /// `""` for the profile itself, `None` outside it.
    fn profile_rel(state: &PlaneState, path: &Path) -> Option<String> {
        let profile = state.profile_dir.as_ref()?;
        let relative = path.strip_prefix(profile).ok()?;
        if relative.as_os_str().is_empty() {
            return Some(String::new());
        }
        rel_string(relative).ok()
    }

    /// Make absent cold files resident: the file at `path`, or with `under`
    /// every absent file at or under it. A file already on disk (written by
    /// the engine since the hydrate) is kept and counted resident, never
    /// overwritten. Returns how many files were fetched.
    fn fetch_absent(&self, path: &Path, under: bool) -> Result<usize, String> {
        let (profile, entries, base) = {
            let state = self.lock();
            let Some(rel) = Self::profile_rel(&state, path) else {
                return Ok(0);
            };
            let entries: Vec<FileEntry> = if under {
                state.residency.absent_under(&rel)
            } else {
                state
                    .residency
                    .absent_entry(&rel)
                    .cloned()
                    .into_iter()
                    .collect()
            };
            if entries.is_empty() {
                return Ok(0);
            }
            let base = state.base.clone().ok_or_else(|| {
                "cold files are absent, but the plane holds no checkpoint".to_string()
            })?;
            let profile = state
                .profile_dir
                .clone()
                .ok_or("the plane knows no profile")?;
            (profile, entries, base)
        };
        let mut wanted = Vec::with_capacity(entries.len());
        let mut on_disk = Vec::new();
        for entry in &entries {
            if hydrate::entry_path(&profile, &entry.path)?.is_file() {
                on_disk.push(entry.path.clone());
            } else {
                wanted.push(entry);
            }
        }
        let started = Instant::now();
        let report = if wanted.is_empty() {
            hydrate::WriteReport::default()
        } else {
            hydrate::write_entries(
                self.store(),
                &base.manifest.packs,
                &wanted,
                &profile,
                hydrate::Fetch::Cold,
            )?
        };
        let mut state = self.lock();
        for rel in on_disk {
            state.residency.mark_resident(&rel);
        }
        let mut withdrawn = Vec::new();
        for entry in &wanted {
            // Deleted while it was fetched: what was fetched must not come back.
            if state.residency.is_deleted(&entry.path) {
                withdrawn.push(entry.path.clone());
            } else {
                state.residency.mark_resident(&entry.path);
            }
        }
        drop(state);
        for rel in &withdrawn {
            if let Ok(path) = hydrate::entry_path(&profile, rel) {
                let _ = fs::remove_file(path);
            }
        }
        if !wanted.is_empty() {
            log::debug!(
                "cold seam: fetched {} files ({} bytes, {} objects) under {} in {:?}",
                report.files,
                report.bytes,
                report.objects,
                path.display(),
                started.elapsed()
            );
        }
        Ok(wanted.len())
    }

    /// Record the delete of the file at `path`, or of every absent cold file
    /// under it: the next checkpoint drops them. Returns how many absent
    /// entries the delete covered (a resident file's delete is seen by the
    /// capture).
    pub(crate) fn cold_delete_counted(&self, path: &Path) -> Result<usize, String> {
        let mut state = self.lock();
        let Some(rel) = Self::profile_rel(&state, path) else {
            return Ok(0);
        };
        if rel.is_empty() {
            return Err("the whole profile cannot be deleted through the cold seam".to_string());
        }
        Ok(state.residency.record_delete(&rel))
    }

    pub(crate) fn cold_is_absent(&self, path: &Path) -> bool {
        let state = self.lock();
        Self::profile_rel(&state, path)
            .filter(|rel| !rel.is_empty())
            .is_some_and(|rel| state.residency.is_absent(&rel))
    }

    pub(crate) fn cold_any_absent_under(&self, path: &Path) -> bool {
        let state = self.lock();
        Self::profile_rel(&state, path).is_some_and(|rel| state.residency.any_absent_under(&rel))
    }

    pub(crate) fn cold_absent_bytes_under(&self, path: &Path) -> u64 {
        let state = self.lock();
        Self::profile_rel(&state, path).map_or(0, |rel| state.residency.absent_bytes_under(&rel))
    }

    /// Whether the absent cold file at `path` holds `bytes`, by its
    /// checkpoint entry's size and BLAKE3 (no fetch). `None`: not absent.
    pub(crate) fn cold_absent_matches(&self, path: &Path, bytes: &[u8]) -> Option<bool> {
        let entry = {
            let state = self.lock();
            let rel = Self::profile_rel(&state, path)?;
            state.residency.absent_entry(&rel)?.clone()
        };
        Some(entry.size == bytes.len() as u64 && manifest::hash_hex(bytes) == entry.b3)
    }

    pub(crate) fn cold_tripwire_armed(&self) -> bool {
        self.lock().tripwire
    }
}

/// The object plane is the checkpoint half of a journaled plane
/// (`journal::plane::JournaledPlane`, built by `durable_plane::joined`).
impl crate::journal::plane::CheckpointLog for ObjectPlane {
    fn hydrated_watermark(&self) -> Option<JournalSeq> {
        match self.lock().hydrated {
            Hydrated::NoCheckpoint => Some(JournalSeq(0)),
            Hydrated::Covers(watermark) => Some(JournalSeq(watermark)),
            Hydrated::NoClaim => None,
        }
    }

    fn hydrate_onto_cache(
        &self,
        profile_dir: &Path,
        keep_unbacked: bool,
    ) -> Result<HydrateOutcome, String> {
        self.hydrate_with(profile_dir, WarmPolicy::Cache { keep_unbacked })
    }

    fn begin_checkpoint_covering(
        &self,
        profile_dir: &Path,
        trace: &FlushTrace,
        cut: JournalCut,
    ) -> Result<CheckpointStart, String> {
        self.begin_with(profile_dir, trace, Some(cut))
    }
}

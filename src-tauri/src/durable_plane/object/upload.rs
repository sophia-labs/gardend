//! Capture to objects (cloud-4 `design/storage.md` section 4.2 steps 4 and 5):
//! the inventory of a frozen staging tree, a hash for every file (from the
//! hash cache when the file is unchanged), and the upload of exactly the
//! content the base checkpoint does not already hold.
//!
//! Every byte that is hashed is the byte that is uploaded: a file is read
//! once into chunks (or, for a small file, re-read into its pack and checked
//! against the first read), so the manifest always describes what the
//! objects hold. Nothing here touches the live profile or holds a gate.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use super::chunk::{encode_object, ChunkMode, Chunker};
use super::layout::{compressible, file_class, Layout, Method};
use super::manifest::{
    blob_key, empty_hash, hash_hex, pack_key, ChunkRef, FileClass, FileEntry, Location, Manifest,
    PackRecord, PackSlice,
};
use super::pack::{plan_packs, PackBuilder};
use super::parallel::{run_parallel, ByteBudget};
use super::store::{ObjectStore, PutOutcome};

/// Files hashed (and chunks uploaded) at once.
pub(crate) const UPLOAD_PARALLELISM: usize = 16;
/// Bytes the upload pool may hold in memory at once.
pub(crate) const TRANSFER_MEMORY: u64 = 128 * 1024 * 1024;
/// A file modified this recently is never cached: a rewrite in the same
/// filesystem tick could keep its size and time (`projection_stamp`'s rule).
const RACY_WINDOW_NS: u64 = 2_000_000_000;

/// What identifies an unchanged file without reading it: device, inode, size
/// and modification time. A staged file hard-linked from the live profile
/// keeps the live file's inode, so an unchanged file hits; any rewrite by
/// rename gets a new inode, and any write in place a new time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: u64,
}

impl FileIdentity {
    /// An identity no staged file has (and too new to cache).
    pub(crate) const NEVER: FileIdentity = FileIdentity {
        dev: 0,
        ino: 0,
        len: u64::MAX,
        mtime_ns: 0,
    };
}

pub(crate) fn mtime_ns(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0)
}

/// `None` where the platform has no inode (nothing is cached there).
pub(crate) fn file_identity(meta: &fs::Metadata) -> Option<FileIdentity> {
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime_ns: mtime_ns(meta),
        })
    };
    #[cfg(not(unix))]
    let identity = {
        let _ = meta;
        None
    };
    identity
}

fn racy(identity: &FileIdentity) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(u64::MAX);
    identity.mtime_ns == 0 || now.saturating_sub(identity.mtime_ns) < RACY_WINDOW_NS
}

/// `(relative path, identity) -> content hash`, in memory for the life of the
/// process (the disk it describes is a cache too). Seeded by hydrate, kept by
/// each checkpoint.
#[derive(Debug, Default)]
pub(crate) struct HashCache {
    entries: HashMap<String, (FileIdentity, String)>,
}

impl HashCache {
    pub(crate) fn lookup(&self, rel: &str, identity: &FileIdentity) -> Option<String> {
        self.entries
            .get(rel)
            .filter(|(cached, _)| cached == identity)
            .map(|(_, b3)| b3.clone())
    }

    /// Remember a file's hash, unless its time is too recent to trust.
    pub(crate) fn insert(&mut self, rel: String, identity: FileIdentity, b3: String) {
        if racy(&identity) {
            self.entries.remove(&rel);
        } else {
            self.entries.insert(rel, (identity, b3));
        }
    }

    /// Forget every path the newest checkpoint does not hold.
    pub(crate) fn retain(&mut self, manifest: &Manifest) {
        self.entries.retain(|rel, _| manifest.entry(rel).is_some());
    }
}

/// What the base checkpoint already stores, by content: whole files (for any
/// file whose hash, size and class match) and chunks (for content-defined
/// chunks shared with a changed file).
#[derive(Debug, Default)]
pub(crate) struct ContentIndex {
    files: HashMap<(String, u64, FileClass), Location>,
    chunks: HashMap<String, ChunkRef>,
    packs: HashMap<String, PackRecord>,
}

impl ContentIndex {
    pub(crate) fn of(manifest: &Manifest) -> Self {
        let mut index = Self::default();
        for pack in &manifest.packs {
            index.packs.insert(pack.b3.clone(), pack.clone());
        }
        for entry in &manifest.files {
            match &entry.loc {
                Location::Empty => {}
                Location::Pack(_) => {
                    index
                        .files
                        .entry((entry.b3.clone(), entry.size, entry.class))
                        .or_insert_with(|| entry.loc.clone());
                }
                Location::Chunks(chunks) => {
                    index
                        .files
                        .entry((entry.b3.clone(), entry.size, entry.class))
                        .or_insert_with(|| entry.loc.clone());
                    for chunk in chunks {
                        index
                            .chunks
                            .entry(chunk.raw_b3.clone())
                            .or_insert_with(|| chunk.clone());
                    }
                }
            }
        }
        index
    }

    fn file(&self, b3: &str, size: u64, class: FileClass) -> Option<&Location> {
        self.files.get(&(b3.to_string(), size, class))
    }
}

/// What one checkpoint's upload did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UploadReport {
    /// Files whose bytes were read and hashed.
    pub(crate) files_read: usize,
    /// Files found unchanged in the hash cache (not read).
    pub(crate) files_cached: usize,
    /// Files whose location was reused from the base checkpoint.
    pub(crate) files_reused: usize,
    /// Objects written (packs and blobs; not the manifest).
    pub(crate) objects_put: usize,
    /// Stored bytes of those objects.
    pub(crate) bytes_put: u64,
}

pub(crate) struct BuildInput<'a> {
    pub(crate) store: &'a dyn ObjectStore,
    pub(crate) layout: Layout,
    /// The frozen staging tree.
    pub(crate) staging: &'a Path,
    /// Entries taken from the base as they are (clean stores, cold files not
    /// resident); a staged file at the same path wins.
    pub(crate) carried: Vec<FileEntry>,
    pub(crate) index: Option<&'a ContentIndex>,
    pub(crate) cache: &'a Mutex<HashCache>,
}

pub(crate) struct Built {
    /// Sorted by path.
    pub(crate) files: Vec<FileEntry>,
    /// Every pack `files` references.
    pub(crate) packs: Vec<PackRecord>,
    pub(crate) report: UploadReport,
}

struct Staged {
    rel: String,
    abs: PathBuf,
}

/// A small file whose content the base does not hold: packed after the
/// parallel pass.
struct Pending {
    rel: String,
    abs: PathBuf,
    size: u64,
    b3: String,
    mtime_ns: u64,
    class: FileClass,
}

enum Processed {
    Done(FileEntry),
    Pending(Pending),
}

struct Ctx<'a> {
    store: &'a dyn ObjectStore,
    layout: Layout,
    index: Option<&'a ContentIndex>,
    cache: &'a Mutex<HashCache>,
    budget: ByteBudget,
    /// Chunks written by this checkpoint, by raw hash.
    written: Mutex<HashMap<String, ChunkRef>>,
    files_read: AtomicUsize,
    files_cached: AtomicUsize,
    files_reused: AtomicUsize,
    objects_put: AtomicUsize,
    bytes_put: AtomicU64,
}

/// A relative path as the manifest spells it (`/`-separated, UTF-8).
pub(crate) fn rel_string(rel: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => parts.push(
                part.to_str()
                    .ok_or_else(|| format!("{} is not a UTF-8 path", rel.display()))?
                    .to_string(),
            ),
            _ => return Err(format!("{} is not a plain relative path", rel.display())),
        }
    }
    if parts.is_empty() {
        return Err("an empty relative path".into());
    }
    Ok(parts.join("/"))
}

fn walk_staging(root: &Path, dir: &Path, out: &mut Vec<Staged>) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("read staging {}: {error}", dir.display())),
    };
    for entry in entries {
        let entry = entry.map_err(|error| format!("read staging {}: {error}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("file type {}: {error}", path.display()))?;
        if file_type.is_dir() {
            walk_staging(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = rel_string(
                path.strip_prefix(root)
                    .map_err(|_| format!("{} escapes staging", path.display()))?,
            )?;
            // Process-local files and local secrets never go into an object checkpoint
            // (`durable_plane::classes`); the capture already leaves process-local ones out.
            if crate::durable_plane::classes::in_object_checkpoint(&rel) {
                out.push(Staged { rel, abs: path });
            }
        }
        // Symlinks and special files are not part of the profile model.
    }
    Ok(())
}

impl Ctx<'_> {
    /// Write one object unless it is there; verify an existing one's size.
    fn put(&self, key: &str, bytes: &[u8]) -> Result<(), String> {
        match self.store.put_if_absent(key, bytes)? {
            PutOutcome::Created => {
                self.objects_put.fetch_add(1, Ordering::Relaxed);
                self.bytes_put
                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                Ok(())
            }
            PutOutcome::Exists => {
                // Content-addressed: the same key is the same bytes, unless
                // the object was damaged. Never reference a damaged one.
                match self.store.head(key)? {
                    Some(info) if info.size == bytes.len() as u64 => Ok(()),
                    Some(info) => Err(format!(
                        "object {key} exists with {} bytes, not the {} its name implies: \
                         refusing to reference a damaged object",
                        info.size,
                        bytes.len()
                    )),
                    None => Err(format!("object {key} was reported present, then absent")),
                }
            }
        }
    }

    fn remember(&self, rel: &str, identity: Option<FileIdentity>, abs: &Path, b3: &str) {
        let Some(identity) = identity else {
            return;
        };
        // Cache only a file that did not change while it was read.
        let unchanged = fs::metadata(abs)
            .ok()
            .and_then(|meta| file_identity(&meta))
            .is_some_and(|after| after == identity);
        if unchanged {
            self.cache.lock().unwrap_or_else(|p| p.into_inner()).insert(
                rel.to_string(),
                identity,
                b3.to_string(),
            );
        }
    }

    fn process(&self, staged: &Staged) -> Result<Processed, String> {
        let rel = staged.rel.as_str();
        let meta = fs::metadata(&staged.abs)
            .map_err(|error| format!("stat {}: {error}", staged.abs.display()))?;
        let size = meta.len();
        let mtime = mtime_ns(&meta);
        let identity = file_identity(&meta);
        let class = file_class(rel);
        let method = self.layout.method(rel, size);
        let entry = |b3: String, loc: Location| FileEntry {
            path: rel.to_string(),
            size,
            b3,
            mtime_ns: mtime,
            class,
            loc,
        };
        if method == Method::Empty {
            return Ok(Processed::Done(entry(empty_hash(), Location::Empty)));
        }

        // Unchanged since it was last hashed, and the base holds that content:
        // reuse its location without reading a byte.
        if let (Some(identity), Some(index)) = (identity.as_ref(), self.index) {
            let cached = self
                .cache
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .lookup(rel, identity);
            if let Some(b3) = cached {
                if let Some(loc) = index.file(&b3, size, class) {
                    self.files_cached.fetch_add(1, Ordering::Relaxed);
                    self.files_reused.fetch_add(1, Ordering::Relaxed);
                    return Ok(Processed::Done(entry(b3, loc.clone())));
                }
            }
        }

        self.files_read.fetch_add(1, Ordering::Relaxed);
        if method == Method::Pack {
            let bytes = read_whole(&staged.abs, size)?;
            let b3 = hash_hex(&bytes);
            self.remember(rel, identity, &staged.abs, &b3);
            if let Some(loc) = self.index.and_then(|index| index.file(&b3, size, class)) {
                self.files_reused.fetch_add(1, Ordering::Relaxed);
                return Ok(Processed::Done(entry(b3, loc.clone())));
            }
            return Ok(Processed::Pending(Pending {
                rel: rel.to_string(),
                abs: staged.abs.clone(),
                size,
                b3,
                mtime_ns: mtime,
                class,
            }));
        }

        // A large file: read it once as chunks, hashing the file as it goes,
        // and upload each chunk the base does not already hold.
        let mode = match method {
            Method::Fixed => {
                ChunkMode::Fixed(usize::try_from(self.layout.fixed_chunk).unwrap_or(usize::MAX))
            }
            _ => ChunkMode::ContentDefined,
        };
        let compress = compressible(rel);
        // In memory at once: a fixed chunk (and its compressed copy when it
        // compresses); for content-defined chunks, the read-ahead buffer, the
        // chunk and its compressed copy.
        let bound = self.layout.chunk_bound(method).min(size.max(1));
        let copies = match method {
            Method::ContentDefined => 3,
            _ if compress => 2,
            _ => 1,
        };
        let _budget = self.budget.acquire(bound.saturating_mul(copies));
        let file = fs::File::open(&staged.abs)
            .map_err(|error| format!("open {}: {error}", staged.abs.display()))?;
        let mut chunker = Chunker::new(file, mode);
        let mut hasher = blake3::Hasher::new();
        let mut total: u64 = 0;
        let mut chunks = Vec::new();
        while let Some(raw) = chunker
            .next_chunk()
            .map_err(|error| format!("read {}: {error}", staged.abs.display()))?
        {
            hasher.update(&raw);
            total += raw.len() as u64;
            let raw_b3 = hash_hex(&raw);
            let known = self
                .index
                .and_then(|index| index.chunks.get(&raw_b3).cloned())
                .or_else(|| {
                    self.written
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&raw_b3)
                        .cloned()
                });
            if let Some(chunk) = known {
                chunks.push(chunk);
                continue;
            }
            let (stored, encoding) = encode_object(&raw, compress)?;
            let b3 = hash_hex(&stored);
            self.put(&blob_key(&b3), &stored)?;
            let chunk = ChunkRef {
                b3,
                size: stored.len() as u64,
                raw_b3: raw_b3.clone(),
                raw_size: raw.len() as u64,
                encoding,
            };
            self.written
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(raw_b3, chunk.clone());
            chunks.push(chunk);
        }
        if total != size {
            return Err(format!(
                "{rel}: staged file changed while it was read ({size} bytes at stat, {total} read)"
            ));
        }
        let b3 = hasher.finalize().to_hex().to_string();
        self.remember(rel, identity, &staged.abs, &b3);
        if let Some(loc) = self.index.and_then(|index| index.file(&b3, size, class)) {
            // Every chunk was already stored: keep the base's location as it is.
            self.files_reused.fetch_add(1, Ordering::Relaxed);
            return Ok(Processed::Done(entry(b3, loc.clone())));
        }
        Ok(Processed::Done(entry(b3, Location::Chunks(chunks))))
    }

    /// Build and store one pack from `members`.
    fn pack(&self, members: &[&Pending]) -> Result<(PackRecord, Vec<(String, PackSlice)>), String> {
        let raw_total: u64 = members.iter().map(|member| member.size).sum();
        let _budget = self.budget.acquire(raw_total.saturating_mul(2));
        let mut builder = PackBuilder::with_capacity(raw_total);
        for (index, member) in members.iter().enumerate() {
            let bytes = read_whole(&member.abs, member.size)?;
            if hash_hex(&bytes) != member.b3 {
                return Err(format!(
                    "{}: staged file changed between its hash and its pack",
                    member.rel
                ));
            }
            builder.push_raw(index, &bytes, compressible(&member.rel))?;
        }
        let built = builder.finish();
        self.put(&pack_key(&built.b3), &built.bytes)?;
        let class = members
            .first()
            .map_or(FileClass::Hot, |member| member.class);
        let record = PackRecord {
            b3: built.b3.clone(),
            size: built.bytes.len() as u64,
            class,
        };
        let slices = built
            .slices
            .into_iter()
            .map(|(index, slice)| (members[index].rel.clone(), slice))
            .collect();
        Ok((record, slices))
    }
}

/// Read a whole small file, refusing one whose length is not `size`.
fn read_whole(path: &Path, size: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let file = fs::File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    file.take(size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    if bytes.len() as u64 != size {
        return Err(format!(
            "{}: staged file changed while it was read ({size} bytes at stat, {} read)",
            path.display(),
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Inventory `staging`, hash it, and upload what the base does not hold.
pub(crate) fn build(input: BuildInput<'_>) -> Result<Built, String> {
    let mut staged = Vec::new();
    walk_staging(input.staging, input.staging, &mut staged)?;
    staged.sort_by(|a, b| a.rel.cmp(&b.rel));

    let mut by_path: BTreeMap<String, FileEntry> = input
        .carried
        .into_iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    for file in &staged {
        by_path.remove(&file.rel);
    }

    let ctx = Ctx {
        store: input.store,
        layout: input.layout,
        index: input.index,
        cache: input.cache,
        budget: ByteBudget::new(TRANSFER_MEMORY),
        written: Mutex::new(HashMap::new()),
        files_read: AtomicUsize::new(0),
        files_cached: AtomicUsize::new(0),
        files_reused: AtomicUsize::new(0),
        objects_put: AtomicUsize::new(0),
        bytes_put: AtomicU64::new(0),
    };
    let processed = run_parallel(&staged, UPLOAD_PARALLELISM, |file| ctx.process(file))?;

    let mut pending: Vec<Pending> = Vec::new();
    for item in processed {
        match item {
            Processed::Done(entry) => {
                by_path.insert(entry.path.clone(), entry);
            }
            Processed::Pending(member) => pending.push(member),
        }
    }

    // Packs: one writer per distinct content, members grouped by class and
    // path so a pack holds neighbours, each pack at most `pack_target` raw.
    pending.sort_by(|a, b| (a.class, &a.rel).cmp(&(b.class, &b.rel)));
    let mut writers: Vec<&Pending> = Vec::new();
    let mut aliases: Vec<(&Pending, usize)> = Vec::new();
    let mut first_by_content: HashMap<(&str, u64, FileClass), usize> = HashMap::new();
    for member in &pending {
        let key = (member.b3.as_str(), member.size, member.class);
        match first_by_content.get(&key) {
            Some(writer) => aliases.push((member, *writer)),
            None => {
                first_by_content.insert(key, writers.len());
                writers.push(member);
            }
        }
    }
    let sizes: Vec<(FileClass, u64)> = writers
        .iter()
        .map(|member| (member.class, member.size))
        .collect();
    let plans: Vec<Vec<&Pending>> = plan_packs(&sizes, input.layout.pack_target)
        .into_iter()
        .map(|plan| plan.into_iter().map(|index| writers[index]).collect())
        .collect();
    let packed = run_parallel(&plans, UPLOAD_PARALLELISM, |members| ctx.pack(members))?;

    let mut new_packs: HashMap<String, PackRecord> = HashMap::new();
    let mut slice_of: HashMap<String, PackSlice> = HashMap::new();
    for (record, slices) in packed {
        for (rel, slice) in slices {
            slice_of.insert(rel, slice);
        }
        new_packs.insert(record.b3.clone(), record);
    }
    for member in &pending {
        let slice = match slice_of.get(&member.rel) {
            Some(slice) => slice.clone(),
            None => {
                let writer = aliases
                    .iter()
                    .find(|(alias, _)| std::ptr::eq(*alias, member))
                    .map(|(_, writer)| writers[*writer])
                    .ok_or_else(|| format!("{}: packed nowhere", member.rel))?;
                slice_of
                    .get(&writer.rel)
                    .cloned()
                    .ok_or_else(|| format!("{}: its writer was packed nowhere", member.rel))?
            }
        };
        by_path.insert(
            member.rel.clone(),
            FileEntry {
                path: member.rel.clone(),
                size: member.size,
                b3: member.b3.clone(),
                mtime_ns: member.mtime_ns,
                class: member.class,
                loc: Location::Pack(slice),
            },
        );
    }

    let files: Vec<FileEntry> = by_path.into_values().collect();
    let mut packs: BTreeMap<String, PackRecord> = BTreeMap::new();
    for entry in &files {
        if let Location::Pack(slice) = &entry.loc {
            if packs.contains_key(&slice.pack) {
                continue;
            }
            let record = new_packs
                .get(&slice.pack)
                .or_else(|| input.index.and_then(|index| index.packs.get(&slice.pack)))
                .cloned()
                .ok_or_else(|| format!("{}: pack {} is unknown", entry.path, slice.pack))?;
            packs.insert(slice.pack.clone(), record);
        }
    }
    let report = UploadReport {
        files_read: ctx.files_read.load(Ordering::Relaxed),
        files_cached: ctx.files_cached.load(Ordering::Relaxed),
        files_reused: ctx.files_reused.load(Ordering::Relaxed),
        objects_put: ctx.objects_put.load(Ordering::Relaxed),
        bytes_put: ctx.bytes_put.load(Ordering::Relaxed),
    };
    Ok(Built {
        files,
        packs: packs.into_values().collect(),
        report,
    })
}

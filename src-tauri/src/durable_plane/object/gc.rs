//! Garbage collection and repack: plain functions over the transport for a
//! scheduled job (cloud-4 `design/storage.md` section 2.3, "Garbage and
//! retention" and "Repacking"). Nothing in the cell calls them.
//!
//! **Run them only while the graph is asleep** (its Durable Object holds no
//! cell). A checkpoint may reuse an orphan object it finds already present
//! (`PUT` answers 412); a sweep that deletes that orphan at the same moment
//! would leave the new manifest naming a missing object. The age bound
//! (`min_age`, the design's 24 hours) narrows that race; only the sleeping
//! graph closes it.

use std::collections::BTreeSet;
use std::time::Duration;

use super::manifest::{
    pack_key, EncodedManifest, FileClass, FileEntry, GraphBinding, Location, Manifest, PackRecord,
    ParentRef,
};
use super::pack::{read_member, PackBuilder, RepackPlan};
use super::pointer::{now_ms, CheckpointPointer, CommitError, CommitRequest, PointerRecord};
use super::store::{ObjectStore, PutOutcome, LIST_PAGE_MAX};

/// The prefixes a sweep may delete from. `j/` (journal spills) belongs to
/// the journal and `s/` (cold shards) to a later format; neither is touched.
const SWEPT_PREFIXES: [&str; 3] = ["m/", "p/", "b/"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GcReport {
    /// Manifest keys kept as roots.
    pub(crate) roots: Vec<String>,
    /// Objects the roots reference (manifests included).
    pub(crate) referenced: usize,
    pub(crate) listed: usize,
    pub(crate) deleted: Vec<String>,
    pub(crate) deleted_bytes: u64,
    /// Unreferenced objects left because they are younger than `min_age`.
    pub(crate) kept_young: usize,
}

/// Fetch and verify a committed manifest.
pub(crate) fn fetch_manifest(
    store: &dyn ObjectStore,
    record: &PointerRecord,
    graph: &GraphBinding,
) -> Result<Manifest, String> {
    let bytes = store
        .get(&record.manifest_key, None, record.manifest_size)?
        .ok_or_else(|| {
            format!(
                "manifest {} named by checkpoint {} is missing",
                record.manifest_key, record.seq
            )
        })?;
    let (manifest, _) = Manifest::decode(&bytes, Some(&record.manifest_b3))
        .map_err(|error| format!("manifest {}: {error}", record.manifest_key))?;
    if &manifest.graph != graph {
        return Err(format!(
            "manifest {} belongs to graph {:?}, not {:?}",
            record.manifest_key, manifest.graph, graph
        ));
    }
    if manifest.seq != record.seq || manifest.epoch != record.epoch {
        return Err(format!(
            "manifest {} says checkpoint {} epoch {}, the pointer {} epoch {}",
            record.manifest_key, manifest.seq, manifest.epoch, record.seq, record.epoch
        ));
    }
    Ok(manifest)
}

/// The last `keep_last` committed checkpoints (and the current one, always),
/// each verified.
pub(crate) fn retained_manifests(
    store: &dyn ObjectStore,
    pointer: &dyn CheckpointPointer,
    graph: &GraphBinding,
    keep_last: usize,
) -> Result<Vec<(PointerRecord, Manifest)>, String> {
    if keep_last == 0 {
        return Err("garbage collection must keep at least the newest checkpoint".into());
    }
    let mut records = pointer.recent(keep_last)?;
    if let Some(current) = pointer.read()? {
        if !records
            .iter()
            .any(|record| record.manifest_key == current.manifest_key)
        {
            records.push(current);
        }
    }
    records
        .into_iter()
        .map(|record| -> Result<(PointerRecord, Manifest), String> {
            let manifest = fetch_manifest(store, &record, graph)?;
            Ok((record, manifest))
        })
        .collect()
}

/// Delete every object under `m/`, `p/` and `b/` that no root references and
/// that is older than `min_age`. Refuses to run with no root.
pub(crate) fn collect_garbage(
    store: &dyn ObjectStore,
    roots: &[(PointerRecord, Manifest)],
    min_age: Duration,
    now_ms: u64,
) -> Result<GcReport, String> {
    if roots.is_empty() {
        return Err("no retained checkpoint: refusing to collect a graph's objects".into());
    }
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    let mut report = GcReport::default();
    for (record, manifest) in roots {
        referenced.insert(record.manifest_key.clone());
        referenced.extend(manifest.referenced_keys());
        report.roots.push(record.manifest_key.clone());
    }
    report.referenced = referenced.len();
    let min_age_ms = u64::try_from(min_age.as_millis()).unwrap_or(u64::MAX);
    for prefix in SWEPT_PREFIXES {
        let mut cursor: Option<String> = None;
        loop {
            let page = store.list(prefix, cursor.as_deref(), LIST_PAGE_MAX)?;
            report.listed += page.objects.len();
            for object in page.objects {
                if referenced.contains(&object.key) {
                    continue;
                }
                if now_ms.saturating_sub(object.uploaded_ms) < min_age_ms {
                    report.kept_young += 1;
                    continue;
                }
                store.delete(&object.key)?;
                report.deleted_bytes += object.size;
                report.deleted.push(object.key);
            }
            match page.cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
    }
    Ok(report)
}

/// [`retained_manifests`], then [`collect_garbage`].
pub(crate) fn collect_graph_garbage(
    store: &dyn ObjectStore,
    pointer: &dyn CheckpointPointer,
    graph: &GraphBinding,
    keep_last: usize,
    min_age: Duration,
) -> Result<GcReport, String> {
    let roots = retained_manifests(store, pointer, graph, keep_last)?;
    collect_garbage(store, &roots, min_age, now_ms())
}

/// Rewrite the packs `plan` names: their live members, moved as stored (no
/// re-encoding), each verified against the manifest on the way, into fresh
/// packs of at most `pack_target` stored bytes. Returns the manifest that
/// references the new packs, as checkpoint `seq` of `epoch` with `manifest`
/// (identity `parent_b3`) as its parent; [`publish_manifest`] commits it.
pub(crate) fn repack(
    store: &dyn ObjectStore,
    manifest: &Manifest,
    parent_b3: &str,
    plan: &RepackPlan,
    pack_target: u64,
    seq: u64,
    epoch: u64,
) -> Result<Manifest, String> {
    if seq <= manifest.seq {
        return Err(format!(
            "a repack must take a sequence after {}",
            manifest.seq
        ));
    }
    let rewrite: BTreeSet<&str> = plan.packs.iter().map(String::as_str).collect();
    // Members to move: (index into files, stored bytes, encoding), in file
    // order, grouped by class below.
    let mut moved: Vec<(usize, FileClass, Vec<u8>, super::manifest::Encoding)> = Vec::new();
    for pack_b3 in &rewrite {
        let record = manifest
            .pack(pack_b3)
            .ok_or_else(|| format!("pack {pack_b3} is not in manifest {}", manifest.seq))?;
        let key = pack_key(pack_b3);
        let bytes = store
            .get(&key, None, record.size)?
            .ok_or_else(|| format!("pack {key} is missing"))?;
        if bytes.len() as u64 != record.size || super::manifest::hash_hex(&bytes) != record.b3 {
            return Err(format!("pack {key} does not match the manifest"));
        }
        for (index, entry) in manifest.files.iter().enumerate() {
            let Location::Pack(slice) = &entry.loc else {
                continue;
            };
            if slice.pack != *pack_b3 {
                continue;
            }
            read_member(&bytes, slice, &entry.path, entry.size, &entry.b3)?;
            let start = slice.offset as usize;
            let end = start + slice.size as usize;
            moved.push((
                index,
                entry.class,
                bytes[start..end].to_vec(),
                slice.encoding,
            ));
        }
    }
    moved.sort_by(|a, b| (a.1, &manifest.files[a.0].path).cmp(&(b.1, &manifest.files[b.0].path)));

    let mut files: Vec<FileEntry> = manifest.files.clone();
    let mut new_packs: Vec<PackRecord> = Vec::new();
    let mut builder = PackBuilder::with_capacity(0);
    let mut builder_class: Option<FileClass> = None;
    let mut builder_bytes: u64 = 0;
    let flush = |builder: PackBuilder,
                 class: FileClass,
                 files: &mut Vec<FileEntry>,
                 new_packs: &mut Vec<PackRecord>|
     -> Result<(), String> {
        if builder.is_empty() {
            return Ok(());
        }
        let built = builder.finish();
        let key = pack_key(&built.b3);
        if store.put_if_absent(&key, &built.bytes)? == PutOutcome::Exists {
            match store.head(&key)? {
                Some(info) if info.size == built.bytes.len() as u64 => {}
                _ => {
                    return Err(format!(
                        "pack {key} exists but is not the pack its name implies"
                    ))
                }
            }
        }
        new_packs.push(PackRecord {
            b3: built.b3.clone(),
            size: built.bytes.len() as u64,
            class,
        });
        for (index, slice) in built.slices {
            files[index].loc = Location::Pack(slice);
        }
        Ok(())
    };
    for (index, class, stored, encoding) in &moved {
        let size = stored.len() as u64;
        let full = builder_bytes.saturating_add(size) > pack_target;
        if !builder.is_empty() && (builder_class != Some(*class) || full) {
            let done = std::mem::replace(&mut builder, PackBuilder::with_capacity(0));
            flush(
                done,
                builder_class.unwrap_or(*class),
                &mut files,
                &mut new_packs,
            )?;
            builder_bytes = 0;
        }
        builder.push_stored(*index, stored, *encoding);
        builder_class = Some(*class);
        builder_bytes = builder_bytes.saturating_add(size);
    }
    if let Some(class) = builder_class {
        flush(builder, class, &mut files, &mut new_packs)?;
    }

    let mut packs: Vec<PackRecord> = manifest
        .packs
        .iter()
        .filter(|pack| !rewrite.contains(pack.b3.as_str()))
        .cloned()
        .collect();
    packs.extend(new_packs);
    let referenced: BTreeSet<&str> = files
        .iter()
        .filter_map(|entry| match &entry.loc {
            Location::Pack(slice) => Some(slice.pack.as_str()),
            _ => None,
        })
        .collect();
    packs.retain(|pack| referenced.contains(pack.b3.as_str()));
    packs.sort_by(|a, b| a.b3.cmp(&b.b3));
    packs.dedup_by(|a, b| a.b3 == b.b3);
    let repacked = Manifest {
        seq,
        epoch,
        parent: Some(ParentRef {
            seq: manifest.seq,
            b3: parent_b3.to_string(),
        }),
        created_ms: now_ms(),
        packs,
        files,
        ..manifest.clone()
    };
    repacked.validate()?;
    Ok(repacked)
}

/// Store a manifest under its key (an existing object there must be these
/// exact bytes) and check it reads back at its size.
pub(crate) fn put_manifest(
    store: &dyn ObjectStore,
    key: &str,
    encoded: &EncodedManifest,
) -> Result<(), String> {
    let size = encoded.bytes.len() as u64;
    if store.put_if_absent(key, &encoded.bytes)? == PutOutcome::Exists {
        // A retried PUT whose first try landed, or a key used twice.
        let existing = store.get(key, None, size)?;
        if existing.as_deref() != Some(&encoded.bytes[..]) {
            return Err(format!(
                "manifest key {key} already holds another manifest: a sequence was reused"
            ));
        }
    }
    match store.head(key)? {
        Some(info) if info.size == size => Ok(()),
        Some(info) => Err(format!(
            "manifest {key} reads back as {} bytes, not {size}",
            info.size
        )),
        None => Err(format!("manifest {key} does not read back after its PUT")),
    }
}

/// Store and commit a manifest built outside the cell (a repack), as
/// `holder` of the manifest's epoch, against `parent_seq`.
pub(crate) fn publish_manifest(
    store: &dyn ObjectStore,
    pointer: &dyn CheckpointPointer,
    manifest: &Manifest,
    holder: &str,
    parent_seq: u64,
) -> Result<PointerRecord, String> {
    let encoded = manifest.encode()?;
    let key = super::manifest::manifest_key(manifest.seq, manifest.epoch);
    put_manifest(store, &key, &encoded)?;
    pointer
        .commit(&CommitRequest {
            epoch: manifest.epoch,
            holder: holder.to_string(),
            parent_seq,
            seq: manifest.seq,
            manifest_key: key,
            manifest_b3: encoded.b3,
            manifest_size: encoded.bytes.len() as u64,
            journal_watermark: manifest.journal_watermark,
        })
        .map_err(|error: CommitError| error.to_string())
}

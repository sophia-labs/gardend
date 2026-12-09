//! A consistent copy of one graph's folder while the engine runs.
//!
//! The graph's lifecycle lease is taken exclusively (the same boundary
//! `duplicate_graph` snapshots under): writes to the graph wait for it, and
//! nothing else in the graph's persistence plane moves. Under it the graph's
//! rooms are flushed (`crdt.flush` with materialization), every file of the
//! folder is copied, and the RDF store is copied by its own consistent
//! checkpoint (`Store::backup`, a RocksDB checkpoint: hard links to the
//! immutable files on the same file system, so it costs little). Lock files
//! and the store's info logs are left out. The copy is a graph folder: placed
//! under its id in a home, it is that graph.

use crate::app_runtime::{AppHandle, Manager};
use crate::crdt_queue::CrdtOperation;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// What the copy leaves out, by name: lock files and folders belong to the
/// process that holds them; the store's info logs are diagnostics, full of
/// the machine's paths. The store itself is copied by its checkpoint.
fn left_out(name: &str) -> bool {
    matches!(name, ".graph-record-lock" | ".history-locks" | "LOCK")
        || name == "LOG"
        || name.starts_with("LOG.old.")
}

#[derive(Default)]
struct CopyCount {
    files: u64,
    bytes: u64,
}

fn copy_tree(from: &Path, to: &Path, count: &mut CopyCount) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|error| format!("create {}: {error}", to.display()))?;
    let entries =
        std::fs::read_dir(from).map_err(|error| format!("read {}: {error}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read {}: {error}", from.display()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if left_out(&name) {
            continue;
        }
        let kind = entry
            .file_type()
            .map_err(|error| format!("inspect {}: {error}", entry.path().display()))?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target, count)?;
        } else if kind.is_file() {
            let bytes = std::fs::copy(entry.path(), &target)
                .map_err(|error| format!("copy {}: {error}", entry.path().display()))?;
            count.files += 1;
            count.bytes += bytes;
        }
        // Symbolic links and other kinds are not part of a graph folder.
    }
    Ok(())
}

fn tree_size(dir: &Path) -> (u64, u64) {
    let mut files = 0;
    let mut bytes = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {
                    let (f, b) = tree_size(&entry.path());
                    files += f;
                    bytes += b;
                }
                Ok(kind) if kind.is_file() => {
                    files += 1;
                    bytes += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                }
                _ => {}
            }
        }
    }
    (files, bytes)
}

/// The copy's records keep their paths relative to the graph folder
/// (`storage::graph_relative_path`), whatever engine wrote the source:
/// graph.json's `localPath`, each document.json's `localPath` and
/// `ydocStatePath`, each original manifest's `localPath`. Only the copy is
/// rewritten; answers how many files changed.
fn normalise_copy_paths(copy: &Path) -> Result<u64, String> {
    let mut changed = 0u64;
    let mut rewrite = |file: &Path, fields: &[(&str, String)]| -> Result<(), String> {
        let Ok(text) = std::fs::read_to_string(file) else {
            return Ok(());
        };
        let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
            return Ok(());
        };
        let Some(object) = value.as_object_mut() else {
            return Ok(());
        };
        let mut touched = false;
        for (field, wanted) in fields {
            if let Some(current) = object.get(*field).and_then(Value::as_str) {
                if current != wanted {
                    object.insert((*field).to_string(), Value::String(wanted.clone()));
                    touched = true;
                }
            }
        }
        if touched {
            let bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
            std::fs::write(file, bytes)
                .map_err(|error| format!("rewrite {}: {error}", file.display()))?;
            changed += 1;
        }
        Ok(())
    };
    rewrite(&copy.join("graph.json"), &[("localPath", ".".to_string())])?;
    let documents = copy.join("documents");
    for entry in std::fs::read_dir(&documents)
        .into_iter()
        .flatten()
        .flatten()
    {
        let dir = entry.path();
        let Some(id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        rewrite(
            &dir.join("document.json"),
            &[
                ("localPath", crate::storage::graph_relative_path(copy, &dir)),
                (
                    "ydocStatePath",
                    crate::storage::graph_relative_path(
                        copy,
                        &crate::ydoc_paths::document_ydoc_state_path(copy, &id),
                    ),
                ),
            ],
        )?;
    }
    for kind in ["artifacts", "images", "documents"] {
        for entry in std::fs::read_dir(copy.join(kind))
            .into_iter()
            .flatten()
            .flatten()
        {
            let original = entry.path().join("original");
            let manifest = original.join("manifest.json");
            let filename = std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| {
                    value
                        .get("filename")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            if let Some(filename) = filename {
                rewrite(
                    &manifest,
                    &[(
                        "localPath",
                        crate::storage::graph_relative_path(copy, &original.join(filename)),
                    )],
                )?;
            }
        }
    }
    Ok(changed)
}

/// The copy's RDF: a `localPath` or `ydocStatePath` literal that is an
/// absolute path (an older engine's) becomes the part after
/// `graphs/<graph id>/` (`.` for the graph folder itself), as the engine now
/// writes them. Answers how many triples changed.
fn normalise_copy_store_paths(store: &oxigraph::store::Store) -> Result<u64, String> {
    use oxigraph::model::{Literal, Quad, Term};
    let mut stale = Vec::new();
    for quad in store.iter() {
        let quad = quad.map_err(|error| format!("read the copied store: {error}"))?;
        let local = quad
            .predicate
            .as_str()
            .rsplit(['#', '/'])
            .next()
            .unwrap_or_default();
        if local != "localPath" && local != "ydocStatePath" {
            continue;
        }
        if let Term::Literal(literal) = &quad.object {
            let value = literal.value();
            if std::path::Path::new(value).is_absolute() {
                stale.push((quad.clone(), relative_from_absolute(value)));
            }
        }
    }
    let changed = stale.len() as u64;
    for (quad, relative) in stale {
        store
            .remove(&quad)
            .map_err(|error| format!("rewrite the copied store: {error}"))?;
        store
            .insert(&Quad::new(
                quad.subject.clone(),
                quad.predicate.clone(),
                Literal::new_simple_literal(relative),
                quad.graph_name.clone(),
            ))
            .map_err(|error| format!("rewrite the copied store: {error}"))?;
    }
    Ok(changed)
}

/// Replace the store at `dir` with a fresh one holding the same quads.
fn rebuild_store(dir: &Path) -> Result<(), String> {
    let fresh_dir = dir.with_extension("rebuilt");
    let _ = std::fs::remove_dir_all(&fresh_dir);
    {
        let old = oxigraph::store::Store::open(dir)
            .map_err(|error| format!("open the copied store: {error}"))?;
        let fresh = oxigraph::store::Store::open(&fresh_dir)
            .map_err(|error| format!("create the rebuilt store: {error}"))?;
        let mut loader = fresh.bulk_loader();
        loader
            .load_ok_quads::<_, oxigraph::store::StorageError>(old.iter())
            .map_err(|error| format!("rebuild the copied store: {error}"))?;
        loader
            .commit()
            .map_err(|error| format!("rebuild the copied store: {error}"))?;
        fresh
            .flush()
            .map_err(|error| format!("flush the rebuilt store: {error}"))?;
    }
    std::fs::remove_dir_all(dir).map_err(|error| format!("replace the copied store: {error}"))?;
    std::fs::rename(&fresh_dir, dir).map_err(|error| format!("replace the copied store: {error}"))
}

/// `/home/x/profile/graphs/g/documents/d` → `documents/d`; the graph folder
/// itself → `.`; a path with no `graphs/<id>` in it → its file name.
fn relative_from_absolute(value: &str) -> String {
    let parts: Vec<&str> = value
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    match parts.iter().rposition(|part| *part == "graphs") {
        Some(at) if at + 1 < parts.len() => {
            let rest = &parts[at + 2..];
            if rest.is_empty() {
                ".".to_string()
            } else {
                rest.join("/")
            }
        }
        _ => parts
            .last()
            .map(|part| part.to_string())
            .unwrap_or_default(),
    }
}

/// A private, readable copy of a graph folder that is not this engine's (a
/// backup, an archive): its files without lock files or the store's info
/// logs, its records' and store's machine paths made graph-relative. The
/// source folder is only read. Answers how many files were copied.
pub(crate) fn private_copy_of_graph_folder(from: &Path, to: &Path) -> Result<u64, String> {
    let mut count = CopyCount::default();
    copy_tree(from, to, &mut count)?;
    normalise_copy_paths(to)?;
    let store_dir = to.join("store.oxigraph");
    if store_dir.is_dir() {
        let store = oxigraph::store::Store::open(&store_dir)
            .map_err(|error| format!("open the folder's store: {error}"))?;
        normalise_copy_store_paths(&store)?;
    }
    Ok(count.files)
}

/// The default place: `<profile>/backups/<graph_id>/<UTC time>/<graph_id>`.
fn default_target(app: &AppHandle, graph_id: &str) -> Result<PathBuf, String> {
    let profile = crate::paths::profile_dir(app)?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string();
    Ok(profile
        .join("backups")
        .join(graph_id)
        .join(stamp)
        .join(graph_id))
}

/// Write a consistent copy of `graph_id`'s folder to `target` (a folder that
/// must not exist yet; default under `<profile>/backups/`), while the engine
/// runs. Writes to the graph wait while the copy is made.
pub(crate) async fn backup_graph_running(
    app: &AppHandle,
    graph_id: &str,
    target: Option<PathBuf>,
) -> Result<Value, String> {
    crate::ids::validate_local_id(graph_id, "graph_id")?;
    let target = match target {
        Some(target) => target,
        None => default_target(app, graph_id)?,
    };
    if target.exists() {
        return Err(format!(
            "{} already exists: a backup goes to a new folder",
            crate::storage::display_path(&target)
        ));
    }
    let coordinator = app
        .try_state::<crate::crdt_engine::persistence_coordinator::GraphPersistenceCoordinator>()
        .ok_or_else(|| "graph persistence coordinator is unavailable".to_string())?;
    let asked = Instant::now();
    let lease = coordinator.acquire_lifecycle_exclusive(graph_id).await?;
    let held = Instant::now();
    let (graph_dir, _) =
        crate::graph_service::read_graph_record(app, graph_id).map_err(|error| error.message())?;
    // The rooms' state onto disk, as duplicate_graph does under the same
    // lease (applied directly: the executor would wait for the lease).
    let flush = CrdtOperation {
        operation_id: format!("backup-flush-{}", uuid::Uuid::new_v4().simple()),
        kind: "crdt.flush".to_string(),
        graph_id: graph_id.to_string(),
        document_id: None,
        payload: json!({ "includeMaterialization": true, "hydratePersistedSidecars": true }),
        enqueue_timestamp: crate::clock::timestamp(),
        trace_context: crate::telemetry::TraceContext::capture(),
    };
    crate::crdt_engine::flush_ops::apply(app, &flush)
        .await
        .map_err(|error| format!("flush {graph_id} before the copy: {error}"))?;
    let flushed = Instant::now();
    let store = crate::rdf_service::open_graph_store(&graph_dir)?;
    let copy_source = graph_dir.clone();
    let staging = target.with_extension("partial");
    let copy_staging = staging.clone();
    // Under the lease: the files and the store's checkpoint, nothing more.
    let copied = crate::app_runtime::async_runtime::spawn_blocking(move || {
        if copy_staging.exists() {
            std::fs::remove_dir_all(&copy_staging)
                .map_err(|error| format!("clear {}: {error}", copy_staging.display()))?;
        }
        let mut count = CopyCount::default();
        let result = (|| {
            // The copy walks every file: on an object cell, bring the cold ones the hydrate
            // left remote first (the cold seam; a copy without them would lose history).
            crate::durable_plane::cold::materialize(&copy_source)?;
            std::fs::create_dir_all(&copy_staging).map_err(|error| error.to_string())?;
            for entry in std::fs::read_dir(&copy_source)
                .map_err(|error| format!("read {}: {error}", copy_source.display()))?
            {
                let entry = entry.map_err(|error| error.to_string())?;
                let name = entry.file_name();
                let name_text = name.to_string_lossy();
                if left_out(&name_text) || name_text == "store.oxigraph" {
                    continue;
                }
                let target = copy_staging.join(&name);
                if entry
                    .file_type()
                    .map_err(|error| error.to_string())?
                    .is_dir()
                {
                    copy_tree(&entry.path(), &target, &mut count)?;
                } else {
                    count.bytes += std::fs::copy(entry.path(), &target)
                        .map_err(|error| format!("copy {}: {error}", entry.path().display()))?;
                    count.files += 1;
                }
            }
            let started = Instant::now();
            store
                .backup(copy_staging.join("store.oxigraph"))
                .map_err(|error| format!("checkpoint the RDF store: {error}"))?;
            Ok::<u128, String>(started.elapsed().as_millis())
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&copy_staging);
        }
        result.map(|store_ms| (count, store_ms))
    })
    .await
    .map_err(|error| format!("backup task failed: {error}"))??;
    let released = Instant::now();
    drop(lease);
    let (count, store_ms) = copied;
    // After the lease, on the copy only: its records' paths made relative,
    // and its store compacted so no superseded bytes (an older engine's
    // absolute paths among them) travel; then the copy is published.
    let finish_staging = staging.clone();
    let finish_target = target.clone();
    let (normalised, compact_ms) = crate::app_runtime::async_runtime::spawn_blocking(move || {
        let result = (|| {
            let mut normalised = normalise_copy_paths(&finish_staging)?;
            let started = Instant::now();
            let store_dir = finish_staging.join("store.oxigraph");
            let rewritten = {
                let copy_store = oxigraph::store::Store::open(&store_dir)
                    .map_err(|error| format!("open the copied store: {error}"))?;
                normalise_copy_store_paths(&copy_store)?
            };
            normalised += rewritten;
            if rewritten > 0 {
                // The store keeps every string it ever interned, so a removed
                // literal's text stays in its files: rebuild the copy's store
                // from its quads, which carries only what is live.
                rebuild_store(&store_dir)?;
            }
            let compact_ms = started.elapsed().as_millis();
            for entry in std::fs::read_dir(finish_staging.join("store.oxigraph"))
                .map_err(|error| error.to_string())?
                .flatten()
            {
                let name = entry.file_name();
                if left_out(&name.to_string_lossy()) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            if let Some(parent) = finish_target.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            std::fs::rename(&finish_staging, &finish_target)
                .map_err(|error| format!("publish {}: {error}", finish_target.display()))?;
            Ok::<(u64, u128), String>((normalised, compact_ms))
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&finish_staging);
        }
        result
    })
    .await
    .map_err(|error| format!("backup task failed: {error}"))??;
    // On a journaled cell a backup under the profile (the default place) is state the person
    // asked for, written by plain copies and a RocksDB checkpoint that no record describes: an
    // ingest barrier stands in for it, so the reply waits for a checkpoint that carries it
    // (cloud-4 storage design section 5 row 8). Free elsewhere, and for a target outside the
    // profile.
    crate::durable_plane::hooks::write_without_record(&target, "a backup holds a RocksDB store");
    let done = Instant::now();
    let (store_files, store_bytes) = tree_size(&target.join("store.oxigraph"));
    Ok(json!({
        "graphId": graph_id,
        "path": crate::storage::display_path(&target),
        "files": count.files + store_files,
        "bytes": count.bytes + store_bytes,
        "storeCheckpoint": { "ms": store_ms },
        "store": { "files": store_files, "bytes": store_bytes, "normaliseMs": compact_ms },
        // Records whose machine paths an older engine wrote, made relative in
        // the copy (the graph itself is not touched).
        "pathsNormalised": normalised,
        // How long writes to the graph waited: from taking the lease to
        // releasing it (the flush, the file copy and the store checkpoint).
        "writesHeldMs": released.duration_since(held).as_millis(),
        "waitedForLeaseMs": held.duration_since(asked).as_millis(),
        "flushMs": flushed.duration_since(held).as_millis(),
        "copyMs": released.duration_since(flushed).as_millis(),
        "finishMs": done.duration_since(released).as_millis(),
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_absolute_path_becomes_graph_relative() {
        assert_eq!(super::relative_from_absolute("/h/p/graphs/g"), ".");
        assert_eq!(
            super::relative_from_absolute("/h/p/graphs/g/documents/d"),
            "documents/d"
        );
        assert_eq!(
            super::relative_from_absolute("/elsewhere/file.txt"),
            "file.txt"
        );
    }

    #[test]
    fn locks_and_info_logs_stay_behind() {
        for name in [
            ".graph-record-lock",
            ".history-locks",
            "LOCK",
            "LOG",
            "LOG.old.123",
        ] {
            assert!(super::left_out(name), "{name}");
        }
        for name in [
            "graph.json",
            "documents",
            "000012.log",
            "MANIFEST-000021",
            "CURRENT",
        ] {
            assert!(!super::left_out(name), "{name}");
        }
    }
}

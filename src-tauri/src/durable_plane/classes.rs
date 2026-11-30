//! What every file in a profile is to the durable planes: the one classification the journal
//! hooks, both checkpoint inventories (the snapshot plane's capture walker and the object
//! plane's upload inventory) and both hydrates consult.
//!
//! | Class | Journaled | In a checkpoint | After a hydrate |
//! |---|---|---|---|
//! | [`PathClass::ProcessLocal`] | never | never | absent: a fresh process writes its own |
//! | [`PathClass::LocalSecret`] | never | never in an object checkpoint; the snapshot plane, whose durable directory is the operator's own volume, keeps carrying it | absent after an object hydrate |
//! | [`PathClass::Derived`] | never | yes, so a hydrate need not rebuild the graph | as checkpointed; replay rebuilds what its records touch |
//! | [`PathClass::Authority`] | yes | yes | as checkpointed |
//!
//! **Process-local** files describe one running process or one machine: lock files, temp
//! files, the loopback manifest (`loopback.json`, which holds the master token minted for this
//! process), the loopback audit log (telemetry about operations whose effects are stored
//! elsewhere), a local service's supervisor record (a pid) and its needs-owner note, staging and
//! trash directories of operations in flight (a folder duplicate's private copy among them),
//! uploads being streamed, the model cache, a desktop install's own mode, window and Cognito
//! session files, the self-host key and the 24-hour image access tokens. Every writer was read for this list (cloud-4 LEAN lane, 2026-11-12).
//!
//! **Local secrets** are plaintext credentials a person configured (`provider-keys.json`,
//! `services.env`, `services/*.env`). Nothing in gardend encrypts them at rest; the engine runs
//! without them (provider keys fall back to the environment and the Keychain; service env files
//! feed desktop chat services, which a hosted cell never starts). Until a decision is taken on
//! encrypting them with a key the graph's authority holds, they never leave the machine.
//!
//! **Derived** files are rebuilt deterministically from authority by code that already exists:
//! the per-document projection side files (`tiptap.xml`, `tiptap.json`, `tree.json`,
//! `blocks.json` under `ydocs/documents/{d}/`, written from `document.json` by
//! `write_document_projection_files`), the tail marker (`tail-commit.json`, rewritten by the
//! persistence tail repair), the projection stamp (advisory; a missing one costs a slow path),
//! the semantic and entity indexes (`indexes/`), and the profile catalogue caches
//! (`metadata.turso`, `metadata.oxigraph/`, rebuilt from each `graph.json`).
//!
//! **Authority** is everything else that is graph or profile state: the CRDT documents and
//! their deltas, document records (whose projection fields are themselves derived; the journal
//! carries a room projection's record without them, see `journal::plane`), history payloads,
//! restore points, ledgers, uploaded originals, the CRDT operation queue and the operation
//! completion ledger (a crashed operation is re-run from the queue at boot, and a retried
//! operation id is answered from the ledger), the RDF stores, configuration (a service's grant
//! among it), and the backups `backup_graph` writes under the profile.
//!
//! A path no rule names is [`None`]: callers treat it as authority (misclassifying something as
//! authority costs bytes; the other way loses data), and the census test
//! (`durable_plane::classes::tests`) fails, so a new writer is classified on purpose.

/// See the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathClass {
    ProcessLocal,
    LocalSecret,
    Derived,
    Authority,
}

/// The class of `rel` (profile-relative, `/`-separated), or `None` for a path no rule names.
pub(crate) fn classify(rel: &str) -> Option<PathClass> {
    use PathClass::*;
    let parts: Vec<&str> = rel.split('/').filter(|part| !part.is_empty()).collect();
    let Some(name) = parts.last().copied() else {
        return None;
    };
    // Anywhere in the profile.
    if is_lock_or_temp(name) {
        return Some(ProcessLocal);
    }
    match parts[0] {
        "graphs" => classify_graph(&parts),
        // `.folder-duplicates`: the private copy a duplicate from a folder reads, removed when
        // the duplicate ends (`graph_duplicate_service::duplicate_graph_from_folder`); the new
        // graph itself is published from `.graph-staging` and journaled there.
        "models" | ".graph-staging" | ".graph-trash" | ".folder-duplicates" | "pending-uploads" => {
            Some(ProcessLocal)
        }
        // `backup_graph`'s default place: a copy of one graph's folder the person asked for. It
        // holds a RocksDB store, so it is never journaled file by file: an ingest barrier stands
        // in for it (`graph_backup::backup_graph_running`) and a checkpoint carries it.
        "backups" => Some(Authority),
        "worklog" => match parts.get(1).copied() {
            Some(".jsonl-locks") => Some(ProcessLocal),
            Some("crdt-operations.jsonl") | Some("operation-completion.jsonl")
                if parts.len() == 2 =>
            {
                Some(Authority)
            }
            _ => None,
        },
        // The job registry (a Turso database, written by the database, not by the file
        // helpers) and large job results: checkpointed; job rows are not journaled.
        "jobs" => Some(Authority),
        // A RocksDB store of profile configuration (the constitution), and its source.
        "omphalos" => Some(Authority),
        // The profile catalogue's RDF: materialized from every `graph.json`.
        "metadata.oxigraph" => Some(Derived),
        "chat" | "public" => Some(Authority),
        "services" => classify_services(&parts),
        _ if parts.len() == 1 => classify_root_file(name),
        _ => None,
    }
}

/// Never journaled, never in any checkpoint, dropped by every hydrate.
pub(crate) fn is_process_local(rel: &str) -> bool {
    classify(rel) == Some(PathClass::ProcessLocal)
}

/// What the journal leaves out: process-local files, local secrets and derived files.
pub(crate) fn journaled(rel: &str) -> bool {
    matches!(classify(rel), Some(PathClass::Authority) | None)
}

/// What an object checkpoint uploads and an object hydrate writes: everything but
/// process-local files and local secrets.
pub(crate) fn in_object_checkpoint(rel: &str) -> bool {
    !matches!(
        classify(rel),
        Some(PathClass::ProcessLocal) | Some(PathClass::LocalSecret)
    )
}

/// A lock file, an atomic writer's temp file, or one of replay's own temp files.
fn is_lock_or_temp(name: &str) -> bool {
    name == ".lock"
        || name.ends_with(".tmp")
        || name.contains(".tmp-")
        || name.ends_with(".journal-tmp")
        || name.ends_with(".journal-part")
}

fn classify_root_file(name: &str) -> Option<PathClass> {
    use PathClass::*;
    Some(match name {
        // One process's manifest: its port, pid and the master token minted for it.
        "loopback.json" => ProcessLocal,
        // Telemetry about operations whose effects are stored elsewhere; never read at boot.
        "loopback-audit.jsonl" => ProcessLocal,
        // A desktop install's own state: its runtime mode and crash flag, its Cognito session,
        // its window preference.
        "hosted-mode-config.json" | "hosted-credentials.json" | "window-settings.json" => {
            ProcessLocal
        }
        // The self-host master key, minted on this machine for `gardend serve`.
        "selfhost-key.json" => ProcessLocal,
        "provider-keys.json" | "services.env" => LocalSecret,
        "profile.json"
        | "identity.json"
        | "loopback-client-tokens.json"
        | "public.json"
        | "mcp-server-card.json" => Authority,
        // The graph catalogue: rows mirroring each `graph.json` ("graph.json is canonical
        // and this row is its cache").
        _ if name == "metadata.turso" || name.starts_with("metadata.turso-") => Derived,
        _ => return None,
    })
}

fn classify_services(parts: &[&str]) -> Option<PathClass> {
    use PathClass::*;
    let name = parts.last().copied()?;
    if parts.len() == 2 {
        if name.ends_with(".supervisor.json") {
            // Names the process this gardend started (a pid), so the next one can end it.
            return Some(ProcessLocal);
        }
        if name.ends_with(".needs-owner") {
            // Why a local service this machine supervised stopped for the owner (exit 78);
            // removed by the next start or enable on this machine.
            return Some(ProcessLocal);
        }
        if name.ends_with(".grant.json") {
            // The owner's consent to give a service a graph-limited grant: configuration.
            return Some(Authority);
        }
        if name.ends_with(".env") {
            return Some(LocalSecret);
        }
        if name.ends_with(".autostart") {
            return Some(Authority);
        }
        return None;
    }
    // `services/{id}/**`: the data directory a local service owns.
    Some(Authority)
}

/// `graphs/{g}/...`.
fn classify_graph(parts: &[&str]) -> Option<PathClass> {
    use PathClass::*;
    if parts.len() < 3 {
        return None;
    }
    let rest = &parts[2..];
    let name = *rest.last()?;
    match rest[0] {
        "graph.json" if rest.len() == 1 => Some(Authority),
        // A graph's RDF store (RocksDB, written by the store, not by the file helpers).
        dir if dir.ends_with(".oxigraph") && rest.len() > 1 => Some(Authority),
        ".graph-record-lock" | ".history-locks" | "pending-uploads" => Some(ProcessLocal),
        "indexes" => Some(Derived),
        "ydocs" => match rest.get(1).copied() {
            Some("documents") if rest.len() == 4 => Some(match name {
                "update-v1.bin" => Authority,
                // Written from document.json by `write_document_projection_files`.
                "tiptap.xml" | "tiptap.json" | "tree.json" | "blocks.json" => Derived,
                _ => return None,
            }),
            Some("workspace") if rest.len() == 3 => match name {
                // The workspace Y.Doc, and its snapshot (which also holds the UI's view state).
                "update-v1.bin" | "workspace.json" => Some(Authority),
                _ => None,
            },
            Some("document-tombstones") => Some(Authority),
            _ => None,
        },
        "documents" if rest.len() >= 3 => {
            if rest.len() >= 4 && rest[2] == "history" {
                return Some(match rest[3] {
                    "history.json" if rest.len() == 4 => Authority,
                    "snapshots" if rest.len() == 5 => Authority,
                    // Written by the persistence tail after RDF, history and the graph touch;
                    // repaired by `ensure_document_persistence_tail` when it does not match.
                    "tail-commit.json" if rest.len() == 4 => Derived,
                    // Advisory (length, mtime and inode of local files); missing is "not current".
                    "projection-stamp.json" if rest.len() == 4 => Derived,
                    _ => return None,
                });
            }
            Some(Authority)
        }
        // An image original's 24-hour access token, minted by this process on demand.
        "images" if name == "access-token.json" => Some(ProcessLocal),
        "artifacts"
        | "images"
        | "ledger"
        | "restore-points"
        | ".migration"
        | "source-sync"
        | "memory"
        | "emporium"
        | "values"
        | "narrative"
        | "file-views"
        | "artifact-text-operations"
        // Swarm analysis: its saved queries are authored (`swarm_store::write_json`).
        | "swarm" => Some(Authority),
        _ => None,
    }
}

#[cfg(test)]
mod tests;

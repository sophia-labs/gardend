# Writes that bypass the file helpers (storage design row 8)

The journal records a file write only when it goes through `storage_file_ops` (row 7) or is journaled at its
own site. This is the inventory the row 8 lane starts from: every site in `src-tauri/src` that writes, renames,
removes, copies or links a file directly, outside `#[cfg(test)]` modules and outside the modules that are the
durable plane itself (`durable_plane/`, `journal/`, `cell_durability*`, `storage_file_ops.rs`,
`storage_atomic.rs`). Taken on 2026-11-11 from branch `cloud4/hooks-20261111` with this grep, by pattern:
`fs::write(`, `File::create(`, `OpenOptions::new()`, `fs::rename(`, `fs::remove_{file,dir,dir_all}(`,
`fs::copy(`, `fs::hard_link(`, `write_bytes_atomic*(` / `copy_file_atomic_inner(`, `tokio::fs::*`,
`File::options()`, `Connection::open` (none) and `NamedTempFile` (none). Directory creation is left out: the
journal has no record for an empty directory, and a put creates its parents.

**69 sites in 26 files.** Line numbers are as of that commit.

## Journaled at the site by the write-path lane

| Site | What | Now |
|---|---|---|
| `src/crdt_operation_journal.rs:298`, `:321` | the CRDT operation journal's compaction (temp file, rename) | `journal_replaced_file` after the rename (a put of the new content) |
| `src/operation_completion_ledger.rs:247`, `:260` | the completion ledger's compaction | the same |
| `src/document_incarnation_store.rs:147` | a document's incarnation id (create-new) | a put after its sync |
| `src/crdt_engine/create_once.rs:386` | the create-once admission fence (create-new) | a put after its sync |
| `src/graph_service.rs:893` | a hard-deleted graph moved to `.graph-trash` | a tree removal of the graph directory after the rename |
| `src/scan_text_service.rs:107`, `:109` | the OCR words layer (partial file, rename) | `journal_replaced_file` after the rename |
| `src/emporium/memory_events.rs:97` | the memory event log (append) | an append record at the offset it landed at |
| `storage_file_ops::write_secret_bytes` (through `storage_atomic::write_bytes_atomic`) | secrets under the profile | a put after the rename |
| `garden_ledger::read_or_mint_origin` (from `crdt_engine/rooms.rs`, the ledger room open) | a ledger's writer id (`ledger/{vocab}/origin`) | a put at every ledger room open on a journaled plane |

## Not journaled, by design

| Site | Why |
|---|---|
| `src/crdt_engine/rooms.rs:2474` | the room's whole-state sidecar rewrite: its deltas are journaled (`journal.ydoc`) |
| `src/document_history_service.rs:201`, `src/graph_record_store.rs:83`, `src/jsonl_mutation_lock.rs:45`, `src/graph_duplicate_storage.rs:262`, `src/profile_lock.rs:28`, `:62` | lock files (cache class) |
| `src/pdf_ocr_text_layer.rs:326`, `src/scan_text_service.rs:303` | scratch files of an OCR run |
| `src/telemetry.rs:327` | the telemetry exporter's own file |
| `src/crdt_engine/projection_stamp.rs:145`, `:146`, `:172` | projection stamps: one that does not survive is "not current" and costs a slow path; design row 12 re-stamps after hydrate |
| `src/self_update.rs` (21 sites), `src/selfhost/service.rs:453`, `:546`, `:551`, `src/selfhost/visitors.rs:33`, `src/local_service_host.rs:1069`, `:1538` | not graph state (the binary, the self-host shell, local services) |
| `src/meaningful_objects_fixture.rs:155`, `:897`, `:1101` | fixture tooling |

## Decided by the RDF journal lane (2026-11-30)

| Site | What it writes | Now |
|---|---|---|
| `src/graph_duplicate_storage.rs` (`cleanup_failed_stage`, an adopted layout) | the canonical `graph.json` of a create that failed, removed after its tombstone | a remove record after the removal: the tombstone went through the journal, so must the removal, or replay brings back the manifest of a failed create |
| `src/graph_duplicate_storage.rs` (`cleanup_failed_stage`, a staged graph; `remove_stale_graph_manifest_temps`) | the staged tree, temp manifests | safe: `.graph-staging` is process-local and `*.tmp-*` names are temp files (`durable_plane::classes`) |
| `src/graph_duplicate_storage.rs:145` (publication rename) | a staged graph renamed into `graphs/` | journaled since the LEAN lane (`hooks::journal_tree`); a duplicate's store stands in a barrier; a new graph's store is derived, and replay that has to create it clears its seed marker so the walk rebuilds the staged triples ([rdf-journal.md](rdf-journal.md)) |
| `src/crdt_engine/import_archive_ops.rs` (`create_or_read_restore_marker`) | the archive-restore marker, by hard link | a put of the marker's bytes after the link |
| `src/crdt_engine/preservation_v2.rs` (`write_new`) | custody files under `.migration/` (create-new) | a put after the write; a file above 32 MiB (an archive) stands in a barrier, so the import is durable once a checkpoint holds it |
| `src/pending_upload_paths.rs:62` | an upload being streamed into `pending-uploads/` | safe: process-local (`classes`); an upload in flight is never confirmed, and the completed file reaches its graph through the file helpers |
| `src/swarm_store.rs` (`write_json`) | swarm metadata: saved queries, the source pointer | a put after the rename (`graphs/{g}/swarm/` is now classified authority). The source pointer names files on this machine; it is rebuilt by the next swarm load |
| `src/entity_index.rs:504`, `:511` | `indexes/entities/` (temp file, rename) | safe: derived (`indexes/` is rebuilt, never journaled); hosted cells never enable it |

## Decided when origin/main (11-28/29) was merged into the cloud-4 engine (2026-11-30)

The same grep over the 41 commits main gained after the cloud-4 base; the new writers outside test modules:

| Site | What it writes | Now |
|---|---|---|
| `src/document_incarnation_store.rs` (`adopt_document_incarnation`) | a repaired create's identity, by temp file and rename | a put after the rename, as the create's own publish: otherwise replay restores the identity the repair replaced |
| `src/graph_backup.rs` (`backup_graph_running`) | a copy of one graph's folder, default `backups/{g}/{time}/{g}` (classified authority) | an ingest barrier after the publishing rename (`hooks::write_without_record`): the copy holds a RocksDB store no record describes, so the reply waits for a checkpoint that carries it. A target outside the profile is not the cell's state |
| `src/graph_duplicate_service.rs` (`duplicate_graph_from_folder`) | a private copy of the folder under `.folder-duplicates/` | safe: process-local, removed when the duplicate ends; the new graph is published from `.graph-staging` (`journal_tree`, its store a barrier) |
| `src/local_service_host.rs` (`write_service_grant`, withdrawal) | removal of `services/{id}.grant.json` (classified authority: the owner's consent) | through `storage_file_ops::remove_file_if_exists`, which journals the removal: replay must not bring back a withdrawn consent |
| `src/local_service_host.rs` (`clear_service_needs_owner`) | removal of `services/{id}.needs-owner` | safe: process-local (why a service this machine supervised stopped) |
| `src/loopback_server.rs` (`remove_manifest_if_pid`) | removal of `loopback.json` on a clean stop | safe: process-local |
| `src/graph_backup.rs` (`rebuild_store`, `normalise_copy_paths`), `private_copy_of_graph_folder` | the copy's own files and store, before it is published | inside the backup's staging or the folder duplicate's scratch, covered as above |

## Outside this grep

- **RocksDB stores** (`store.oxigraph/`, `metadata.oxigraph/`, `omphalos/`): written by RocksDB, not by file calls.
  Row 9 (the patched store's write tap) journals the authority stores' batches as `journal.store` records
  ([rdf-journal.md](rdf-journal.md)); the catalogue (`metadata.oxigraph`) is derived. A file helper writing inside a
  store directory still stands in an ingest barrier.
- **The ledger crate's own writes** (`garden-ledger`): stream appends and in-place redactions are covered by the
  ledger records (`journal.ledger`), which replay through `Ledger::apply`; a stream's torn-tail cut at open
  happens on the disk being booted, never on graph state the journal holds.

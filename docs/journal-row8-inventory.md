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

## For the row 8 lane to decide

| Site | What it writes | Note |
|---|---|---|
| `src/graph_duplicate_storage.rs:212`, `:228`, `:342` | manifest removals of a duplicate | still to decide |
| `src/graph_duplicate_storage.rs:145` (publication rename) | a staged graph renamed into `graphs/` | **journaled since the LEAN lane**: `hooks::journal_tree` puts every file at its final path; a new graph's store is left out (the seed walk rebuilds its record's triples), a duplicate's store stands in a barrier (strict) |
| `src/crdt_engine/import_archive_ops.rs:2511`, `:2529`, `:2537`, `:2539`, `:2545`, `:2557` | the archive-restore marker, by hard link | a put of the marker; the restore itself is strict (it rewrites stores) |
| `src/crdt_engine/preservation_v2.rs:3797` | custody files under `.migration/` (create-new) | cold class (design section 2.1): journal, or route through the cold seam |
| `src/pending_upload_paths.rs:62` | an upload being streamed into `pending-uploads/` | a streamed file: journal it when it is complete (a put), or treat uploads in flight as lost on a crash |
| `src/swarm_store.rs:201`, `:208` | swarm analysis snapshots (temp file, rename) | check whether they live under the profile |
| `src/entity_index.rs:504`, `:511` | `indexes/entities/` (temp file, rename) | a derived index: the journal leaves `graphs/*/indexes/` out; hosted cells never enable it |

## Outside this grep

- **RocksDB stores** (`store.oxigraph/`, `metadata.oxigraph/`, `omphalos/`): written by RocksDB, not by file calls.
  Row 9 (the patched store's write tap) journals the authority stores' batches as `journal.store` records
  ([rdf-journal.md](rdf-journal.md)); the catalogue (`metadata.oxigraph`) is derived. A file helper writing inside a
  store directory still stands in an ingest barrier.
- **The ledger crate's own writes** (`garden-ledger`): stream appends and in-place redactions are covered by the
  ledger records (`journal.ledger`), which replay through `Ledger::apply`; a stream's torn-tail cut at open
  happens on the disk being booted, never on graph state the journal holds.

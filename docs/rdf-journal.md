# RDF store writes in the write journal (storage change 9)

Before this change a cloud cell confirmed `sparql_update`, `rdf_load` and the memory, salience, song and semantic
writes as soon as they reached the local RocksDB store, so they were only as safe as the last checkpoint (cloud-4
README rows 1f and 1h). Now every batch an RDF store commits is a record in the same write journal as the document,
file and ledger records ([journal.md](journal.md)), appended under the store's own lock; a write's reply waits until
that record has committed off the machine; and replay applies the records, in order, onto a store restored from an
older checkpoint.

## The decision: tap the batch at commit, not journal the operation

Two ways were on the table: (a) the commit-time batch tap on Oxigraph 0.5.9, which experiment E1 ran
(`plans/2026-11-11-cloud-4/design/oxigraph-tap-experiment.md`); (b) journaling at gardend's level, the SPARQL update
text or the parsed quads with their target graph.

**Soundness decides for (a).**

- *Complete by construction.* A store writes through four points only, all in the vendored
  `vendor/oxigraph/src/storage/rocksdb_wrapper.rs`: `Transaction::commit` (`:1158`), `ReadableTransaction::commit`
  (`:1236`), `Db::insert_stt_files` (`:709`, the bulk loader's ingest and `migrate`) and `Db::insert` (`:626`, the
  `oxversion` key, written only inside `Store::open`, before any tap). The first two carry every transaction, SPARQL
  update (`sparql/update.rs:186-218`), load and single-quad write. (b) has to find every writer: about 45 non-test
  files use `Store` directly, and the per-caller dirty mark (`mark_rdf_store_written`) shows how callers forget: the
  salience, song and semantic writers (`salience_rdf_materializer.rs:60`, `geist_song_rdf.rs:212`,
  `semantic_relation.rs:751`) never call it.
- *Deterministic.* A batch carries concrete keys: blank-node ids and the values of `STRUUID()`, `RAND()`, `NOW()` and
  `BNODE()` are in the bytes. Re-running SPARQL text mints new ones, and a `DELETE/INSERT ... WHERE` re-run depends on
  the pre-state, which includes derived graphs the journal does not carry (`oxigraph-wal.md` section 5(a)).
- *Idempotent.* A batch is blind puts, deletes and range deletes on content-addressed keys, so replaying an ordered
  suffix onto any state between its start and its end gives the end state; E1 measured it byte for byte (cases A to H),
  with the one exception every journal of RocksDB has: a bulk load bypasses the write-ahead log (below).

**It is also the smaller diff.** The journal lane had already defined the `journal.store` record, `StoreApplier` and
`Journal::append_store_batch` for it. What remains is the tap (about 230 lines in four vendored files), one sink,
three registration lines and a replay applier. (b) would touch every writer.

**Its costs.** A vendored crate (below). Derived store writes (materializers, the seed walk, the Emporium fold) are
journaled too, so the journal grows by about 574 bytes per quad written (E1); a later lane may filter derived graphs.

## How it works

| Piece | Where |
|---|---|
| The tap: `WriteTapEvent::{Before, Written, IngestBefore, Ingested}`, one lock per store, empty batches skipped; `Store::apply_batch` | `vendor/oxigraph/src/storage/rocksdb_wrapper.rs:53-89` (the types), `:125` (the commits), `:709-845` (the ingest, `set_write_tap`, `apply_batch`); `store.rs` |
| Registration on every store a cell opens, once a joined plane exists in the process | `durable_plane/store_tap.rs`; `rdf_store_service.rs:232`, `profile_rdf_store_service.rs:55`, `omphalos.rs:249`; `want_taps` in `JoinedPlane::build_with` (`joined/mod.rs:359`) |
| Routing to the plane activated for the store's path | `hooks::store_tap_event` (`hooks.rs:198`), `JoinedPlane::store_tap_event` (`joined/mod.rs:495`) |
| What an event becomes | `JournaledPlane::store_tap_event` (`journal/plane.rs:251`) |
| Replay | `ProfileStores` (`journal/replay.rs`), which also clears the seed marker of a graph store it had to create |
| The checkpoint guard | `JournaledPlane::checkpoint` (`journal/plane.rs:663`), retried by `checkpoint_forced_through` (`cell_durability.rs:948`) |
| Replies | `mcp_tool_dispatch.rs:121`, `loopback_router.rs:202`, `loopback_scopes.rs:205-230` |

**One sequencer.** A `Written` event appends a `journal.store` record (`store`, the profile-relative store
directory; the tap's per-store `counter`; `ingest_epoch`; the batch) through the journal's one mutex, the same that
sequences every other record. The tap holds the store's lock from before the write until the append returns, so per
store the journal order is the commit order, and "effect, then log" holds as for files (the write is applied, then
appended, before the lock that orders the store is released). A store batch is one record; above the 8 MiB spill it
travels as `journal.part` records like any large record, and replay joins them before it applies the batch.

**Which stores.** The ones `durable_plane::classes` calls authority: `graphs/{g}/store.oxigraph` and `omphalos`.
`metadata.oxigraph` (the profile catalogue, derived from every `graph.json`) and stores under `.graph-staging` or
`.graph-trash` (process-local) are not journaled (`store_journaled`, `journal/plane.rs:109`).

**Clean stores.** A checkpoint carries a store it believes clean forward from the previous checkpoint. So the tap
marks the store dirty by path (`cell_durability::mark_rdf_store_path_written`, `cell_durability.rs:418`) *before* the
record is appended: a checkpoint whose cut lies after the record finds the store dirty and backs it up. Replay marks
every store it applies a batch to as well, which advances the write epoch and so voids the hydrated-clean proof the
boot took over the checkpoint's copy; otherwise the first checkpoint after a replay could carry the old copy forward
and the journal would then be truncated past the replayed batches.

**Admission.** A journal that has stopped for good refuses a write in `Before`, before any effect. A lagging journal
does not (the seed walk writes during reads); the reply's wait carries the bound.

### Bulk loads and oversized batches

A bulk load ingests SST files and is never handed to the tap; a batch above the store batch limit
(`GARDEN_JOURNAL_STORE_BATCH_LIMIT`, default and maximum 32 MiB, about 58,000 quads) is not carried either, to keep
large loads out of the Durable Object. Each becomes an **ingest barrier** right after it (under the store's lock), so
nothing after it ships until a checkpoint that covers it commits, and a reply after it waits for that checkpoint (the
strict path in `hooks::reply_wait`); a checkpoint is requested at once. That is `oxigraph-wal.md` section 3.3's
barrier, and it covers the background fold rebuild (`emporium/ledger_fold/tail.rs:844`), which has no reply.

The barrier alone is not enough once store batches are journaled. Case I of E1: a checkpoint cut at `H0`, then a
batch `B` of store `S` (record above `H0`), then a bulk load into `S`, then the capture. The capture holds both, the
checkpoint claims `H0`, and a crash replays `B` over the load: a `DELETE` in `B` removes what the load put back,
silently. So the tap reports such a change *before* it happens (`Before` with a length above the limit,
`IngestBefore`), and the plane counts it. A checkpoint reads the count before its cut and again after its capture, and
publishes only if (1) the count did not move and (2) no barrier above the watermark it claims is still uncovered.
Otherwise it abandons the attempt (`CHECKPOINT_RACED_STORE_REWRITE`) and the funnel takes it again at once (up to five
times; the next cut lies after the change).

Why that suffices: if the capture holds a change to `S` and the count did not move, the count moved before the cut.
Every earlier batch of `S` was appended before the count moved (the store's lock orders them), so before the cut: at
or below `H0`, never replayed over this capture. Every later batch of `S` is appended after the change's barrier,
which (2) puts at or below the watermark. So replay from this checkpoint never applies a batch of `S` from either side
of the change. If the capture does not hold the change, replaying `S`'s earlier batches over it is the ordinary case.
`durable_plane::store_tap_tests::a_bulk_load_during_a_capture_is_never_undone_by_replay` runs case I through a paused
capture and fails without the guard.

Barriers that stand in for a change after the fact (a file helper writing inside a store directory, a record the
journal cannot encode, a duplicated graph's published store) are caught by (2) when the barrier is raised before the
checkpoint's publication; a capture that holds such a change whose barrier is raised later is not caught (the window
between the change and its hook). Those changes are confirmed only through a checkpoint, so no confirmed write depends
on it.

### Replies

A write is confirmed only once journaled, on every surface:

- **MCP.** `handle_mcp_tool_call` waits after a tool that may write (one of its scopes in
  `parity/local-loopback-surface.json` is not a read scope, or it names none); past the bound the result is a tool
  error starting `not stored durably:`.
- **REST.** An innermost middleware waits after a successful `POST`, `PUT`, `PATCH` or `DELETE` whose route's scopes
  are not all read scopes (an unlisted route counts as a write; `/mcp` decides per tool); past the bound the answer is
  503 with that error.
- Reads never wait, so a lagging journal never fails a read. Without a journaled plane both are one atomic load. The
  CRDT queue, `write_document`, the datasheet import and the commit route already waited; the second wait finds
  nothing left.

Not covered: a job's completion (a semantic refresh job, a reindex) is reported by the job registry, which is not
journaled; its store writes are journaled when they happen, but a poller can read "done" before they have committed.

## Every RDF write path

**Covered** means: its batches are journaled by the tap and its reply (if any) waits. **Derived** means: not
journaled, rebuilt. Line numbers as of this lane.

| Path | Where | Status |
|---|---|---|
| `sparql_update` (MCP, `POST /api/sparql/update`, `/graphs/update`) | `sparql_admission.rs:362`, `rdf_query_service.rs:494` | covered |
| `rdf_load`, `POST /api/rdf/load`, `/graphs/{g}/imports/rdf` | `rdf_query_service.rs:526`, `:682` | covered; above the limit a barrier and a checkpoint before the reply |
| memory (`remember`, `remember_batch`, `care`, `archive_memories`, ...) | `geist_memory_rdf.rs:25` (`materialize_memory_store`) and the memory projection's writers | covered |
| salience (`value`, `revaluate`, `/salience/...`) | `salience_rdf_materializer.rs:60`, `:78`, `:419` | covered |
| song (`sing`) | `geist_song_rdf.rs:212`, `:226`, `:480`, `:1127` | covered |
| semantic (`/search/rematerialize`, relation materialization) | `graph_maintenance_service.rs:56`, `semantic_relation.rs:751` | covered |
| the seed walk, record and workspace materializers | `rdf_seed_service.rs:70`, `:683`, `:929`; `rdf_record_materializer.rs:48`, `:211`, `:451` | covered (derived content, journaled because it shares the store) |
| Emporium writes, the ledger fold's transactions, violations, observatory, source sync, whiteboard and PDF lanes | `emporium/*`, `observatory/apply.rs`, `source_sync_authored.rs:215`, `source_sync.rs`, `whiteboard/lane.rs`, `pdf_source.rs` | covered |
| datasheet import's bulk load | `datasheet_import.rs:1891` (+ `hooks::ingest_barrier`, `:1901`) | covered: barrier, strict reply |
| the ledger fold's generation rebuild (bulk) | `emporium/ledger_fold/tail.rs:844` (+ `:857`) | covered: barrier, checkpoint requested |
| the profile catalogue store | `profile_rdf_store_service.rs:47` (`metadata.oxigraph`) | derived: rebuilt from `graph.json`; marked dirty, not journaled |
| a staged graph's store, then its publication by rename | `graph_service.rs:462-468`, `graph_duplicate_storage.rs:145` | process-local while staged (the new graph's record triples); its later batches are journaled. A duplicate's store stands in a barrier. A new graph's store is derived: replay that has to create it clears its seed marker so the walk rebuilds the staged triples (`ProfileStores::finish`) |
| the constitution's `constitution.ttl` inside `omphalos/` | `omphalos.rs` | a file inside a store directory: a barrier (unchanged) |
| `selfhost load`, `selfhost index` | `selfhost/load.rs:149`, `selfhost/index.rs:90` | not covered: an offline CLI on a stopped cell's profile (RocksDB's lock refuses it while a gardend runs, and its error says so, `selfhost/load.rs:150-155`); such a profile enters the object plane as a checkpoint or an owed barrier |
| swarm analysis | `swarm_store.rs:251` | not graph state: an in-memory store (`Store::new`) |

## Tests

| Command | What |
|---|---|
| `cargo test --lib journal::tests::store::` | the record codec with real tapped batches; replay over a RocksDB checkpoint: exact, from below, twice, onto no store, and a skipped batch detected; a batch above the spill size as parts |
| `cargo test --lib durable_plane::store_tap_tests::` | a real joined plane: every kind of RDF write journaled in commit order and replayed onto an empty disk; replay over a checkpoint, and the next checkpoint keeps it; case I through a paused capture; an oversized batch; a staged store left out |
| `cargo test --lib loopback_scopes::tests::journal_reply_waits_follow_the_write_scopes` | which replies wait |
| `cargo test --lib journal::tests::replay::replay_without_an_applier_for_a_kind_stops`, `cargo test --lib durable_plane::joined::tests::e2e_f` | the two existing tests this lane changed |
| `cargo test --no-default-features --features headless --test rdf_journal_process_kill` | a real gardend: `/search/rematerialize`, `sparql_update`, a small and a bulk `rdf_load`, `remember`, `POST /api/sparql/update` over HTTP and MCP; SIGKILL; a second gardend on an empty disk; the store compared per named graph |

The library tests run with the headless features too (`cargo test --no-default-features --features headless --lib
<filter>`), as the buildbox gate runs them.

## Not verified (this lane wrote code and tests without building or running them)

- That the vendored crate and gardend compile (the four oxigraph files were written against 0.5.9's source and E1's
  compiled patch; the event enum, the `Before` call and the empty-batch check are new).
- Whether the vendored crate's own lints (`[lints.rust]` in its `Cargo.toml`) add warnings under rustc 1.95 to the
  gate's warning budget: a path dependency's warnings are shown, a registry one's are not.
- The hand-edited `Cargo.lock` entry (`source` and `checksum` dropped) against `--locked`.
- The Dockerfile's extra `COPY` for cargo-chef (0.1.77 skeletonizes `workspace()` members only, read from its source on
  docs.rs; the cook is unrun).
- Tapped versus untapped write throughput, and the journal bytes derived writes add on a real graph.
- The process test's last assertion compares every named graph, derived ones included; if a boot task of the second
  gardend rewrites a derived graph with a new value, it fails on that graph (its message names it).

## The vendored crate

`src-tauri/vendor/oxigraph` is oxigraph 0.5.9 as published, patched in through one `[patch.crates-io]` entry (every
crate that depends on oxigraph, the rudof family included, unifies on it); `vendor/` is excluded from the workspace.
The write tap touches four files. The named graph read path also changes dictionary decoding, indexed reads
and the commit stamp. [The modified-file list](../src-tauri/vendor/oxigraph/NOTICE-MODIFIED.md) identifies both
patches. No active tap is required for read-only snapshot checks. Keep the journal tests and the
[page, range and scope checks](rdf-pages.md) together when rebasing Oxigraph. A separate
[parser patch](../src-tauri/vendor/spargebra/NOTICE-MODIFIED.md) keeps grouped queries valid across result forms.

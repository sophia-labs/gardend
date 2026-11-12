# The durable plane

A gardend process keeps its graph in a profile on local disk. Whether that disk is the durable ground or only a cache
depends on where the process runs. `DurablePlane` (`src-tauri/src/durable_plane/mod.rs`) is the one seam between the
engine and that answer: everything that makes local state survive the machine goes through it.

## The seam

| Operation | When | What it does |
|---|---|---|
| `hydrate(profile)` | boot | make the profile hold the plane's newest durable state |
| `replay(profile)` | boot, after `hydrate` | apply what the plane holds above that checkpoint |
| `begin_checkpoint(profile)` | each checkpoint | admission (it may fence), and the base the capture diffs against |
| `checkpoint(base, capture)` | each checkpoint | publish a capture: `Published`, `Unchanged` or `Fenced` |
| `abandon_checkpoint(base)` | a capture that deferred | release what `begin_checkpoint` reserved |
| `journal(records)` | after each write's local effect | record writes in local order; `Ok(None)` on a plane without a journal |
| `durable(seq)` | before a reply reports durability | resolve once the batch holding `seq` is off the machine |
| `seal_and_ship()` | stop, before the final checkpoint | seal the open batch, wait until every batch is committed |
| `ingest_barrier(store)` | after a bulk load | hold that store's later journal batches until a checkpoint covers the load |
| `fetch_cold`, `cold_delete`, `materialize` | history, restore points, keepsakes | the cold seam: make files resident, record deletes |

A checkpoint is split. The **capture** stays in `cell_durability`: the store lifecycle gate, the flush gate, a RocksDB
checkpoint of every dirty open store and the hard-link freeze of the rest of the profile, all into local staging, with the
write-epoch watermarks that make a durability receipt honest. The **plane** publishes what was captured. It calls
`Capture::mark_visible` the instant the checkpoint can be read back, and `Capture::acknowledge_committed` once it is
committed and before any older checkpoint is retired. `Capture::coverage` says what the checkpoint covers (a write epoch,
and later a journal watermark), and `Capture::stores` gives each backed-up store's watermark.

The hooks the next lanes fill are listed in `src-tauri/src/durable_plane/hooks.rs`. Each is a no-op today and compiles to
nothing outside tests; the tests pin their order against the real writes around them.

## The planes

| `GARDEN_STORAGE` | `GARDEN_DURABLE_DIR` | Plane | Promise |
|---|---|---|---|
| unset | unset | none (desktop, `gardend serve`) | the local profile is the durable ground; nothing is hydrated, journaled or checkpointed |
| unset | set | snapshot | a `CURRENT` pointer names one immutable `snap-*` directory; a write is durable once a published snapshot covers its epoch; the write lease fences publication (Gates A, B, C) |
| `object` | unset | joined (object + journal) | a write is durable once the journal batch holding it has committed in the sink ([journal.md](journal.md)); checkpoints are manifests and content-addressed objects committed by a compare-and-set on a pointer ([object-plane.md](object-plane.md)) and only shorten replay. Incomplete configuration, or `GARDEN_DURABLE_DIR` set beside it, refuses to boot (exit code 2). See "The joined plane" below |
| anything else | any | refused | gardend refuses to boot (exit code 2): a misspelling never runs a cell without a plane |

The object plane alone (checkpoint-only, the snapshot plane's promise) still exists as `PlaneSelection::ObjectCheckpointOnly`;
nothing in the environment selects it.

## The joined plane

`durable_plane::joined::JoinedPlane` is what `GARDEN_STORAGE=object` runs: `journal::plane::JournaledPlane` over
`durable_plane::object::ObjectPlane`, built from one `JoinedConfig`.

**One fence.** The epoch and holder are read once, into the object plane's configuration; `JoinedConfig::fence()` gives
the journal the same pair. Every journal append and truncation and every checkpoint commit carries it. With a remote
authority the graph's Durable Object minted both and checks both against one row. With a local pointer file and a local
sink directory, opening the plane does the authority's act: it admits the epoch in the sink and in the pointer, which
fences every older process at its next append or commit, and refuses to open below an epoch already admitted. It also
locks the sink directory for the plane's life (a file sink has one writer), so a second live process on the same local
journal is refused; fencing a successor while the old cell still runs is the Durable Object's job. A local pointer with a
remote sink, or the reverse, is refused.

**How the two halves fit.** The object plane never calls the journal. `JournaledPlane` owns the checkpoint's order:

1. `Journal::checkpoint_cut()`: seals the open batch and returns `H0` (the last sequence issued) and `effects` (the last
   sequence at or below it that changed the disk, i.e. not a checkpoint marker);
2. the dirty rooms are flushed to their sidecars (`DirtyRooms`; the plane refuses to checkpoint until the process has
   registered its rooms, `NoRooms` where it hosts none);
3. `CheckpointLog::begin_checkpoint_covering(cut)` gives the capture its base; the flush funnel captures as for any plane;
4. the object plane publishes: the manifest and the pointer record carry `journal_watermark = H0`, and the commit's
   `Coverage::journal` is `H0`. A capture is `Unchanged` only if its base has the same content and a watermark at or above
   `effects`, so the marker the journal sequences after each commit never forces a new manifest;
5. only once the pointer commit has succeeded, `Journal::checkpoint_committed(H0)`: records at or below `H0` are durable,
   their unshipped batches are dropped, the sink is truncated to `H0` before its next append, barriers at or below `H0`
   are released. A failed, refused, killed or `Unchanged` attempt truncates nothing.

A journal that has stopped for good (an epoch refused) makes `begin_checkpoint` answer `Fenced`.

**No journal position.** It is spelt `Option`: `journal_watermark: null` in a manifest or a pointer record, and
`Attempt::journal = None` in the object plane, mean that the plane that took the checkpoint had no journal and the
checkpoint makes no claim about one. A journal that has issued nothing has the position `0`. On boot,
`CheckpointLog::hydrated_watermark` is `Some(0)` with no checkpoint, `Some(W)` for a journaled one, and `None` for a
checkpoint without a claim, which replay accepts only over an empty journal.

**The append rule.** A sink accepts a batch only when it starts at `max(head, floor) + 1`. The floor is the newest
committed checkpoint's watermark and may be above the head: a checkpoint can cover batches that never shipped (held
behind an ingest barrier, or still unshipped at the commit), and those are dropped, not sent.

**The disk is a cache.** The joined plane never replays onto a profile an earlier process left: that disk may hold
effects the journal never received. A non-empty profile is moved aside (never deleted) when a checkpoint exists, or when
the journal holds batches; it is kept only when neither exists (the first boot of an imported profile), and then an
ingest barrier is sequenced at resume, so nothing after it is relied on until the first checkpoint holds the profile.

## Environment

With `GARDEN_STORAGE=object` and `GARDEN_DURABLE_DIR` unset. A missing or malformed variable refuses boot with exit code 2
and names it.

| Variable | Meaning |
|---|---|
| `GARDEN_OBJECT_STORE` | required: an absolute directory (or `file://` URL) holding the checkpoint objects, or the object route's `https://` base URL (plain `http://` only to a loopback host) |
| `GARDEN_OBJECT_TOKEN` | the bearer capability for the object route |
| `GARDEN_CHECKPOINT_POINTER` | required: an absolute pointer file path (or `file://` URL), or the graph's pointer `https://` URL |
| `GARDEN_CHECKPOINT_TOKEN` | the bearer for the pointer; default `GARDEN_OBJECT_TOKEN` |
| `GARDEN_JOURNAL_SINK` | required: an absolute directory (or `file://` URL) for a file sink, or the graph's journal `https://` URL ([journal.md](journal.md), "The HTTP sink protocol"); local exactly when the pointer is |
| `GARDEN_JOURNAL_TOKEN` | the bearer for the journal route; default `GARDEN_CHECKPOINT_TOKEN`, then `GARDEN_OBJECT_TOKEN` |
| `GARDEN_PLANE_EPOCH` | the epoch this cell writes for: the journal's fence and the pointer's commits. Required with a remote authority; with local files the default is the boot time in ms |
| `GARDEN_PLANE_HOLDER` | this cell's holder within the epoch. Required with a remote authority; default `pid-{pid}` |
| `GARDEN_CELL_GRAPH_ID`, `GARDEN_CELL_OWNER`, `GARDEN_CELL_GRAPH_GENERATION` | the graph every manifest binds (owner default empty, generation default 0) |
| `GARDEN_OBJECT_STATE_DIR` | the object plane's local state (profile-origin marker, skeleton); default `.{profile name}.object-plane` beside the profile |

## What the next lanes can rely on

- **The write-path hooks.** `DurablePlane::journal(records)` on the selected plane records a write after its effect and
  returns its sequence; `DurablePlane::durable(seq)` resolves `Committed` only once the batch holding it is in the sink
  (or a checkpoint covers it), `Failed` once the journal has stopped for good; it does not resolve while the sink is
  unreachable, so wrap it in the reply's timeout. `Journal::admission()` and `Journal::status().lagging` are computed
  from the clock and published by the lag watch the moment the bound passes, even while a sink request hangs; watchers
  of `Journal::subscribe()` are woken then. A seam record the journal cannot hold yet (a ledger record) becomes an ingest
  barrier: durable only once a checkpoint covers it.
- **Object boot and stop in gardend.** `PlaneSelection::hydrate_and_replay` hydrates a fresh disk, replays the journal
  above the checkpoint and resumes the journal above everything it holds; read `boot_write_epoch` after it. Register the
  app's rooms once after setup (`headless::register_rooms_with_plane`, which gardend already calls); a checkpoint
  through `cell_durability::checkpoint_forced_through(&plane, ...)` then seals, flushes the rooms, captures, commits and
  truncates in that order. `PlaneSelection::final_checkpoint` seals and ships the journal first. After an import
  (`status().barrier` is set) a checkpoint is owed at once. A terminal journal means exit 4.
- **The Durable Object that receives the journal.** It must implement `docs/journal.md`'s HTTP protocol over the same
  `(epoch, holder)` row the pointer commit checks: refuse a stale fence with `409 epoch`, accept a batch only at
  `max(head, floor) + 1`, answer a repeat as `duplicate` (or `covered` at or below the floor), and delete journal rows at
  or below `journal_watermark` in the commit's transaction (the journal's explicit `POST /truncate` then costs nothing).
  `JoinedPlane::assemble` builds the plane over any `JournalSink`, for a host whose authority already admitted the fence.

## What a new plane must keep

1. **Under-claim, never over-claim.** Report as covered only epochs captured before the capture began
   (`Capture::coverage`); a confirmed `Unchanged` result means the base already holds everything at that epoch.
2. **Visible before revocable.** Call `mark_visible` as soon as a reader could restore the checkpoint, even if the commit
   then fails, and never for a checkpoint no reader can reach.
3. **Acknowledge after commit, before retirement.** Call `acknowledge_committed` only once the checkpoint is the plane's
   current one, and before deleting anything an older checkpoint needs.
4. **Carry clean stores forward.** Stores in `Capture::clean_store_rels` are not in staging; the plane takes them from the
   base. A plane with no directory form returns `previous = None`, which makes every store dirty (correct, costly).
5. **Keep the store set frozen while the live profile is read.** The capture holds the store lifecycle gate (store open,
   evict, replace) until the plane drops `Capture::take_lifecycle_hold`; the snapshot plane drops it after its
   completeness check, before Gate B. Drop it as soon as nothing reads the live profile.
6. **Fence before effect.** A refusal is `Fenced` (lost work, never corruption); an error leaves the previous checkpoint
   current.
7. **Effect, then log.** A journal record follows its local effect, in local order; replaying an ordered suffix onto any
   state between its start and its end must give the end state.
8. **Bulk loads are barriers.** They bypass RocksDB's write-ahead log; nothing written after one may be relied on until a
   checkpoint covers it.

The snapshot plane's behaviour is pinned byte for byte by
`cell_durability::tests::checkpoint_and_hydrate_through_the_trait_match_the_pinned_snapshot_plane`, against a description
recorded from the code before the seam existed.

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
| `journal(records)` | after each write's local effect | record writes in local order |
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
| `object` | unset | object | a checkpoint is a manifest and content-addressed objects, committed by a compare-and-set on a pointer ([object-plane.md](object-plane.md)); incomplete configuration, or `GARDEN_DURABLE_DIR` set beside it, refuses to boot (exit code 2). gardend hydrates through it; its periodic and stop checkpoints are wired by a later lane |
| anything else | any | refused | gardend refuses to boot (exit code 2): a misspelling never runs a cell without a plane |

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

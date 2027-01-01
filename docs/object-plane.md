# The object plane

The third durable plane ([durable-plane.md](durable-plane.md)): a graph's checkpoints as immutable, content-addressed
objects with one manifest each, a checkpoint pointer that names the current manifest, and hydration of a fresh disk from
them. It is built for hosts where a cell's disk disappears whenever the cell sleeps (cloud-4: R2 behind a Worker route,
the pointer in the graph's Durable Object), and it runs just as well over a local directory and a pointer file.

Source: `src-tauri/src/durable_plane/object/`. Tests: `cargo test --lib durable_plane::object::`.

## The layout

Every key is relative to one graph generation. The object route decides the prefix (cloud-4 uses
`o/{owner}/g/{graph_id}/gen-{n}/`); the cell never names it, and a deleted and recreated graph never sees old bytes.

| Key | What | Named by |
|---|---|---|
| `m/{seq:012}-e{epoch:010}.mf` | one checkpoint's manifest | its sequence and the epoch that wrote it; unique, never reused |
| `p/{b3}` | a pack: small files (under 1 MiB), each encoded on its own and concatenated; at most 64 MiB of file bytes; one class (hot or cold) per pack | BLAKE3 of the pack's bytes |
| `b/{b3[0:2]}/{b3}` | one chunk of a large file (or the whole file) | BLAKE3 of the stored bytes |
| `s/…`, `j/…` | reserved: cold shards (a later format) and journal spills (the journal lane) | |

Objects are written once and never overwritten. A file of 1 MiB or more is cut into chunks: RocksDB SSTs, blob files and
uploaded originals (`*/original/*`) at fixed 64 MiB boundaries; everything else (Y.Doc sidecars, `.log`, `.jsonl`,
indexes) at content-defined boundaries (at least 256 KiB, about 1 MiB on average, at most 4 MiB), so an append or a local
edit uploads one or two chunks. An object is stored zstd-compressed when that saves at least a sixteenth, except SSTs,
blob files and formats that are compressed already; the encoding is recorded per chunk and per pack member.

A checkpoint uploads only content its base does not hold: a file whose (path, device, inode, size, modification time)
is unchanged since it was last hashed is not read again (the hash cache; a file modified in the last two seconds is never
cached), a file whose content the base holds keeps the base's location, and a chunk the base holds is reused by its hash.
A typical small change costs two PUTs: one pack and the manifest.

## Classes

| Class | Paths (under the profile) | Hydrate |
|---|---|---|
| hot | everything not below, including `restore-points/index.json`, each restore point's `manifest.json`, and every JSON file at a custody folder's root (`claim.json`, `unavailable-bodies.json`, `materialization-complete.json`, `document-history.json`, ...) | hydrated before the cell serves |
| cold | `graphs/*/documents/*/history/snapshots/**`; `graphs/*/restore-points/*/**`; `graphs/*/.migration/*/**` except the JSON files at the custody folder's root (the archive and `source/**` stay cold) | left remote; fetched on first read through the cold seam (below). `GARDEN_OBJECT_COLD_HYDRATE=whole` hydrates them too |
| not uploaded | process-local files and local secrets ([durable-plane.md](durable-plane.md), "What every file is") | never uploaded; never written by a hydrate, even from an older manifest that names them |

An unknown path is hot. Cold files are recorded as cold in the manifest and packed apart from hot ones, so a hydrate
leaves them remote without a format change (below, "The cold seam"). A hydrate leaves an entry remote only when the
class the manifest recorded **and** today's rule both say cold: a checkpoint written before a path was reclassified hot
still hydrates it (a cold pack's member is then read by range), and the next checkpoint records it hot.

Small markers and indexes the engine reads on request paths belong in the hot class, not behind the seam. The 12-01
incident: `unavailable-bodies.json` was classified cold, `document_body_availability` reads it on every document read and
SPARQL fence, and every migrated graph with a preservation-v2 claim failed after a lazy hydrate.

## Manifest v1

The stored object is zstd over a header line and a JSON body:

```
sophia-object-manifest 1 <BLAKE3 hex of the body>\n
{"format":1,"graph":{...},"seq":7,"epoch":3,"parent":{"seq":6,"b3":"..."},"created_ms":...,
 "engine":{"gardend":"0.1.4","storage_format":1},"journal_watermark":null,
 "stores":[{"path":"graphs/g/store.oxigraph","covered_write_epoch":12,"rocks_sequence":null}],
 "packs":[{"b3":"...","size":123456,"class":"hot"}],
 "files":[{"path":"...","size":10,"b3":"...","mtime_ns":...,"class":"hot","loc":...}, ...]}
```

- The manifest's identity is the BLAKE3 of the body bytes exactly as stored. The header names it, the pointer names it
  again, and a reader checks both: verification needs nothing but the object and, optionally, the pointer's hash.
- `graph` is `{owner, graph_id, generation}`; hydration refuses a manifest bound to another graph or generation.
- `engine.storage_format` is gardend's `STORAGE_FORMAT`; hydration refuses another.
- `journal_watermark`: every journal batch at or below it is in the checkpoint. `null` means the plane that took the
  checkpoint had no journal and the checkpoint claims nothing about one (not "position 0": a journal that has issued
  nothing writes `0`).
- `stores`: each RocksDB store the checkpoint holds and the write epoch its checkpoint covers (`S_c`).
- `packs`: every pack the files reference, with its whole size (so a repack can see its live fraction).
- `files`: sorted by path, each once, `/`-separated, never absolute, never `.` or `..`, no backslash. `loc` is one of
  `"empty"` (size 0), `{"pack":{"pack":b3,"offset":n,"size":n,"encoding":"raw"|"zstd"}}`, or
  `{"chunks":[{"b3":stored,"size":stored,"raw_b3":content,"raw_size":n,"encoding":"raw"|"zstd"},...]}`. A file's `b3` is
  the BLAKE3 of its whole content; the chunks' `raw_size`s add up to its size.

A reader refuses any manifest that breaks one of these rules, so a manifest is self-sufficient: hydration reads nothing
else.

## Checkpoint

Through the `DurablePlane` seam (`begin_checkpoint`, the capture, `checkpoint`):

1. **Begin.** Refused at once if this cell was fenced. The base is the committed checkpoint, held in memory (read from
   the pointer once). On the joined plane the journal was sealed and the dirty rooms flushed just before, by
   `JournaledPlane`, and the cut (`H0`, and the last effect at or below it, lowered below any record whose effect a
   failed room flush lost: durable-plane.md, "A room whose flush failed") is passed in
   (`CheckpointLog::begin_checkpoint_covering`); through the plain `begin_checkpoint` there is no cut. The capture gets a
   fresh sequence (never reused) and the base's directory form.
2. **Capture**, unchanged (`cell_durability`): gates, RocksDB checkpoints of dirty stores, the hard-link freeze.
3. **Completeness**, the one read of the live profile, under the store lifecycle gate; the gate is released right after,
   before any byte is hashed or sent.
4. **Inventory and upload**, 16 at once, with at most 128 MiB of object bytes in memory: staged files, plus what is
   carried from the base without reading the disk (the RocksDB files of every clean store, and any cold file that is not
   resident). Every byte uploaded is a byte that was hashed.
5. **Unchanged?** If the content (paths, sizes, hashes, classes) equals the base and the base's watermark is at or above
   the cut's last effect (checkpoint markers do not count): `Unchanged`. The funnel advances the resolved watermark, as
   for the snapshot plane.
6. **Manifest**: PUT at `m/{seq}-e{epoch}.mf` with `journal_watermark = H0`, read back at its size.
7. **Commit** through the pointer (below). Only now: `mark_visible`, the store acknowledgements, the new base in memory,
   the profile-origin marker. The commit's `Coverage::journal` is `H0`; the plane never calls the journal itself, and
   `JournaledPlane` truncates it only after this returns `Published`.

A failure before the commit leaves the previous checkpoint current and whole; the next trigger retries with a new
sequence. What was uploaded is garbage. A refusal on the epoch is `Fenced` and latches. A refusal because the pointer
moved is `Fenced` too, unless the pointer names a manifest this process stored (its own commit, whose answer was lost):
then that checkpoint becomes the base and the attempt reports an error, to be retried.

**The directory form.** The capture's clean-store rule and the hydrated-clean proof both ask one thing of the base: is
there a directory at `previous/{store}`? The object plane answers with a skeleton under its state dir: one empty
directory per RocksDB store the base holds. Hydrate records the proof against that same path, so a store hydrated and
then opened can be carried forward at its first checkpoint.

### A visit that changes no data

The ordinary stop still drains leases, flushes rooms, ships the journal and
captures the profile. A read can trigger a repair. HTTP method, principal
and plan tell us nothing about whether it did.

Two details matter when the previous checkpoint already covers the data.

* A fresh process opens the job database and checks whether two operation
  logs need pruning. Opening RocksDB for a read can give its internal files
  new names. The Turso operation and the two JSONL prunes cannot affect
  those stores. These three narrow transactions retain the normal file gate
  and advance the global write epoch. Under the same bookkeeping lock,
  only a still-current hydration proof advances with that epoch. Another
  writer, an ordinary nested guard, missing store identity, a different
  base, overflow or failed bookkeeping rules out this shortcut. Plain
  files still take part in the comparison.
* A checkpoint commit puts a marker in the journal. A complete, contiguous
  replay containing **only** markers above a known watermark keeps the head
  at its actual sequence. Its last effect can remain at the watermark.
  A delete, ingest barrier or fragment counts even when the bytes on
  disk look the same. A bare resume point has no such proof.

The existing decision requires equal content and a base covering the cut.
When both hold, the pointer stays put. There is no new manifest or marker.
No floor advance, extra object namespace, format change or client hint is
involved. A missing object or a competing epoch still has to pass the same
checks as before.

[QuietRead.lean](../proofs/rdf/QuietRead.lean) models the scope of nested
transactions, the epoch argument, complete replay and the first new write.
Run `scripts/check-rdf-page-models` with Lean 4.34.1. Its assumptions
include the classification of the three file operations. Review changes
to the job callback or a pruning routine against this contract. A call
that can touch an RDF store must take the ordinary write guard.

### A stop just after an edit

A workspace update can be durable before its titles and folders have
reached the derived records. A debounce timer owns a background lease
during that interval. On a signal, the journal closes admission before
the process waits for those leases to drain. Repeatedly asking the closed
journal to enqueue a new projection can consume the entire drain budget.

Leave the existing execution path intact through the first attempt. A
durably queued flush stays with its executor, including after a timeout
observing the result. For an unqueued failure that would retry, check
the plane containing this room's file. If that very plane is stopping,
end the retry without advancing the projection watermark. Leave other
planes and temporary storage failures alone. The shutdown sequence still
flushes rooms, seals the journal and tries a final checkpoint. Opening a
hydrated room schedules projection again. No part of this rule authorizes
a client acknowledgement.

[ProjectionDrain.lean](../proofs/rdf/ProjectionDrain.lean) separates the
retry decision from recovery. Given an intact base and durable suffix,
replaying the authoritative updates and projecting again is independent
of where the checkpoint fell. The
[restart test](../src-tauri/crates/garden-app/src/durable_plane/engine_tests/projection_drain.rs)
opens the next cell on a different disk.

## Hydrate

1. The pointer is read. No checkpoint: the profile is used as it is (`Fresh` if empty, `WarmProfile` if not; the first
   checkpoint uploads it).
2. **A non-empty profile** is kept (`WarmProfile`) only if the plane's marker (`profile-origin.json` in the state dir)
   names this graph, this profile and exactly the committed checkpoint (sequence and manifest hash): it descends from it,
   with whatever local writes followed. Otherwise it is moved aside to `{profile}.displaced-{unix ms}`, never deleted,
   and the checkpoint is hydrated. On a cloud disk that is only a cache the profile is always empty.
3. The manifest is fetched and verified. The marker is removed, so a hydrate that dies part way is never trusted.
4. Up to 32 work units run concurrently. A unit reads a pack, a contiguous range or a chunked file. The most urgent file sets the order. Profile
   root files, `jobs/`, `worklog/` and each `graph.json`; `ydocs/workspace/`; `ledger/`; document records and
   `ydocs/documents/`; RocksDB stores; `indexes/`; the rest. Cold files are not fetched: each is recorded as absent in
   the residency map and its directory is made (so a presence check answers as before); with
   `GARDEN_OBJECT_COLD_HYDRATE=whole` they are written too, last. The engine starts only after the last hydrated byte is
   written and verified (readiness is all or nothing), so the order matters for a staged-readiness gardend, not this one.
5. Whole objects are checked against the manifest by stored size and hash. A range must have the exact requested byte
   count. Each file must independently match its recorded decoded size and hash. A missing object or mismatch fails
   the hydrate and names the object or file. Each file is written to a temp name,
   given the capture's modification time, synced, and renamed into place.
6. The hash cache is seeded with every written file, the skeleton is built, the hydrated-clean proof is recorded, and the
   marker is written last.

### Partial packs

When the selected slices add up to less than half the pack size, fetch ranges. Otherwise keep the single full
transfer. Group selected slices by pack, then sort by offset and end. Merge a neighbour only if it touches or
overlaps the current interval and fits within 1 MiB. A single larger member is kept whole. A repeated reference
inside an existing interval needs no more bytes. Members on opposite sides of a gap always get separate reads.
The planner never expands the selected files or joins different packs. A range request can save a round trip
without asking for a cold file or fetching a hole.

Every work unit uses the existing transfer budget. Charge the stored bytes plus at least the largest decoded
member and decode one member at a time. For a range, subtract the base offset from each member's location
before decoding. The manifest hash for that file remains authoritative. The progress counter counts work units.
No new state, checkpoint format, readiness condition or background task is needed.

The local store tests include a damaged interior member, missing data and an exhaustive selection of small pack
layouts. [The range model](../proofs/rdf/PackRanges.lean) checks byte coverage, cost and slice rebasing.
A reduction in GETs requires more than one selected neighbour in a partially used pack. Entirely hot, full packs
already cost one request each.

The state dir is `GARDEN_OBJECT_STATE_DIR` or `.{profile name}.object-plane` beside the profile; it may never lie inside
the profile. Staging trees another process left beside the profile (`.object-*.staging`) are removed at hydrate.

**On the joined plane** hydrate runs with the cache policy (`CheckpointLog::hydrate_onto_cache`): step 2's same-disk
shortcut is off, because the journal is replayed after hydrate and a disk an earlier process left may hold effects the
journal never received. A non-empty profile is moved aside whenever a checkpoint exists; with none, it is moved aside if
the journal holds batches and kept (owed a barrier) only if the journal is empty too. Hydrate records the checkpoint's
`journal_watermark` for replay (`CheckpointLog::hydrated_watermark`).

**Projection stamps (storage design section 5 row 12).** A hydrated file has a new inode, so every projection stamp
mismatches after a hydrate. The plane keeps the committed manifest in memory and answers the content hash of any profile
file (`ObjectPlane::checkpoint_file_hash`), and hydrate restores each file's recorded modification time: what restamping
from the manifest, or a stamp identity of content hash in place of inode, needs.

## The object protocol (the Worker route in front of R2)

Base URL: `GARDEN_OBJECT_STORE`, already scoped to one graph generation. Every request carries
`Authorization: Bearer <GARDEN_OBJECT_TOKEN>`; a refused capability is `401` or `403` (never `404`). Keys use lowercase
ASCII letters, digits and `/ . - _`, never start with `_`, and have no empty, `.`, `..` or dot-led component.

| Request | Answers |
|---|---|
| `PUT {base}/{key}` with `If-None-Match: *` and the bytes (`Content-Length` set) | `201` written; `412` a key that exists (left untouched). Never overwrite. |
| `GET {base}/{key}` | `200` with the bytes; `404` absent |
| `GET {base}/{key}` with `Range: bytes=a-b` | `206` with exactly those bytes; `404` absent; `416` past the end. Ignoring `Range` is an error. |
| `HEAD {base}/{key}` | `200` with `X-Object-Size` (and `Content-Length`) and `X-Uploaded-Ms` (upload time, ms since the Unix epoch); `404` absent |
| `DELETE {base}/{key}` | `204` (also when absent) |
| `GET {base}/_list?prefix=p&limit=n&cursor=c` | `200` `{"objects":[{"key","size","uploaded_ms"}...],"cursor":"..."|null}`, ascending, at most `min(n, 1000)`, after `cursor`. Garbage collection only. |

The client retries transport failures and `408`, `429`, `500`, `502`, `503`, `504` with backoff (five attempts); every
request it repeats is idempotent. Uploads are content-addressed, so they need no epoch check: a zombie's upload is an
unreferenced object, and the sweep removes it.

## The pointer protocol (the graph's Durable Object)

URL: `GARDEN_CHECKPOINT_POINTER`, with `Authorization: Bearer <GARDEN_CHECKPOINT_TOKEN>`. A pointer record is
`{"seq","epoch","manifest_key","manifest_b3","manifest_size","journal_watermark","committed_ms"}`.

| Request | Answers |
|---|---|
| `GET {url}` | `200` `{"pointer": record|null}` |
| `POST {url}/commit` with `{"epoch","holder","parent_seq","seq","manifest_key","manifest_b3","manifest_size","journal_watermark"}` | `200` `{"pointer": record}`; `409` `{"refused":"epoch"|"stale","pointer": record|null}` |
| `GET {url}/checkpoints?limit=N` | `200` `{"checkpoints":[record...]}`, newest first: the retained checkpoints, the roots of garbage collection |

The commit, in one transaction:

1. If the request equals the current pointer (same `seq`, `epoch`, `manifest_key`, `manifest_b3`), answer `200` with it:
   a retry after a lost reply.
2. `epoch` and `holder` must be the admitted ones (the Durable Object mints an epoch when it starts a cell); otherwise
   `409 epoch`. The cell latches fenced.
3. The pointer's `seq` (0 for none) must equal `parent_seq`, and `seq > parent_seq`; otherwise `409 stale`.
4. Before the transaction, `HEAD manifest_key` and check its size is `manifest_size` (the cell has also read it back).
5. Move the pointer, insert the record into the checkpoints table, delete journal rows at or below `journal_watermark`.

The file pointer (`GARDEN_CHECKPOINT_POINTER` a path) is the same compare-and-set on one JSON file under an advisory
lock, remembering the last 64 commits. A commit from a newer epoch than the file has seen admits that epoch, so a later
boot fences an earlier process at its first commit.

## Environment

`GARDEN_STORAGE=object` selects the joined plane, whose whole environment, the journal's variables included, is listed
in one place: [durable-plane.md](durable-plane.md), "Environment". The object plane reads these (and refuses
`GARDEN_DURABLE_DIR`, because gardend's periodic flush still follows that variable):

| Variable | Meaning |
|---|---|
| `GARDEN_OBJECT_STORE` | required: an absolute directory (or `file://` URL) holding the objects, or the object route's `https://` base URL. Plain `http://` only to a loopback host; no credentials, query or fragment in the URL. |
| `GARDEN_OBJECT_TOKEN` | the bearer capability for the object route |
| `GARDEN_CHECKPOINT_POINTER` | required: an absolute pointer file path (or `file://` URL), or the graph's pointer `https://` URL |
| `GARDEN_CHECKPOINT_TOKEN` | the bearer for the pointer; default `GARDEN_OBJECT_TOKEN` |
| `GARDEN_CELL_GRAPH_ID`, `GARDEN_CELL_OWNER`, `GARDEN_CELL_GRAPH_GENERATION` | the graph every manifest binds (owner default empty, generation default 0) |
| `GARDEN_PLANE_EPOCH` | the epoch this cell writes for; required with an HTTP pointer; a file pointer defaults to the boot time in ms |
| `GARDEN_PLANE_HOLDER` | this cell's holder within the epoch; required with an HTTP pointer; default `pid-{pid}` |
| `GARDEN_OBJECT_STATE_DIR` | the plane's local state (profile-origin marker, skeleton); default `.{profile}.object-plane` beside the profile |
| `GARDEN_OBJECT_COLD_HYDRATE` | `lazy` (default): a hydrate leaves cold files remote, fetched on first read; `whole`: it writes them too. Anything else refuses boot |

A missing or malformed variable refuses boot with exit code 2 and names it.

## Importing a profile (`gardend import-object`)

The move to cloud-4 (storage design section 5 row 15): an existing profile, such as one of Sirin's `snap-*` directories
restored from the restic copy, becomes a graph's first checkpoint. Source: `src-tauri/src/durable_plane/object/import.rs`.
Tests: `cargo test --lib durable_plane::object::import::` (synthetic profiles, a real RocksDB store) and
`cargo test --test import_object` (a real gardend on the snapshot plane writes the graph; the imported checkpoint boots a
real gardend on the object plane, which serves the same documents and RDF and checkpoints sequence 2 on top).

```
gardend import-object --profile DIR --objects DIR|URL --pointer FILE|URL \
    --graph-id ID --owner PRINCIPAL --generation N --epoch N --holder NAME \
    --work DIR [--report FILE] [--exclude-root NAME]... [--created-ms MS] [--allow-extra-graphs] [--no-verify] [--keep-work]
gardend import-object verify --objects DIR|URL --pointer FILE|URL --graph-id ID --owner P --generation N \
    --work DIR [--expect REPORT.json] [--report FILE]
```

Nothing is a new format. The profile's files are staged by hard link under `--work` (the profile itself is never opened
for writing), minus the `--exclude-root` names (a restic staging tree's own `manifest.json` and `manifest.json.sha256`),
process-local files and local secrets ("Classes" above). The staged tree goes through the checkpoint's own upload
(`upload::build`), every file checked against an independent walk of the same tree, into manifest v1 as **sequence 1, no
parent, `journal_watermark` 0** (the graph's journal starts empty on its new authority), stored by `put_manifest` and
committed by compare-and-set against an **empty** pointer with the given epoch and holder. Every RocksDB store found
(`*.oxigraph`, `omphalos`) is listed in `stores` with `covered_write_epoch` 0. `created_ms` is the newest modification
time in the profile unless given, so the same profile gives the same manifest.

**Idempotent.** A pointer whose current checkpoint, or whose retained history, holds sequence 1 with the same content
(paths, sizes, hashes, classes) and the same graph binding answers `already-imported` and changes nothing. A pointer that
holds anything else is refused (exit 10): an import never replaces a graph's state. An authority that has admitted a newer
epoch refuses the commit (exit 4).

**Verified.** Unless `--no-verify`, the committed checkpoint is hydrated onto an empty directory through
`ObjectPlane::hydrate`, the path every object boot takes (the pointer, the manifest's hash, the graph binding, the
storage format, every object's size and hash), and compared with the staged source: every file (path, size, BLAKE3; the
`treeB3` digest), the document records (`graphs/*/documents/*/document.json`), the Y.Doc sidecars, and each `*.oxigraph`
store opened read-only (or, when an older Oxigraph's store lacks a column family a read-only open needs, a private copy
opened read-write): all quads, default-graph quads, named-graph quads, named graphs, `doc:TipTapDocument` documents,
distinct subjects and predicates (the restore drill's five numbers, `deploy/two-box/scripts/restore-drill.sh`), and a
digest of every named graph's quad count. The report names no path or graph name, only counts and digests.

`verify` hydrates whatever checkpoint a transport and pointer name (for the move, the admin route in front of R2) and
compares it with an import report's `source` and manifest hash.

**Report** (stdout, and `--report`): `schema` `sophia.import-object.report.v1`, `outcome` (`imported`,
`already-imported`), `graph`, `pointer` (the committed record in the pointer protocol's own snake_case, ready to post to
an authority), `manifest` (key, hash, size, files, bytes, packs, objects, stores), `upload`, `leftOut`, `source`,
`hydrated`, `verified`, `engine`, `timings`. Bearer tokens come only from `GARDEN_OBJECT_TOKEN` and
`GARDEN_CHECKPOINT_TOKEN`. Exit codes: 0 imported, already imported or verified; 2 usage; 3 verification failed; 4 epoch
refused; 10 the pointer holds another checkpoint; 1 anything else.

**How the move uses it** (platform `cloudflare/move/`): the import writes to a local directory store and a pointer file
(epoch 1: a graph's Durable Object that never ran a cell holds epoch 0); the move uploads the directory's objects to R2
under the graph's prefix and asks the graph's Durable Object to adopt the pointer record, which it does only while the
graph is asleep, holds no checkpoint, has an empty journal and an epoch below the record's; then `verify` reads the
checkpoint back through R2, and a wake counts the five numbers on the running cell.

## Garbage collection and repack

Plain functions over the transport (`object::gc`), for a scheduled job; nothing in the cell calls them.

- `collect_graph_garbage(store, pointer, graph, keep_last, min_age)`: the roots are the last `keep_last` committed
  checkpoints (and the current one, always), each fetched and verified; every object under `m/`, `p/` and `b/` that no root
  references and that is older than `min_age` (the design's 24 hours) is deleted. With no root it refuses.
- `plan_repack(manifest, policy)`: the packs whose live bytes are under half their size, or every pack of a class with
  more than 64. `repack(...)` moves their live members, as stored and verified, into fresh packs and returns the manifest
  that references them, as a new sequence; `publish_manifest` stores and commits it.

**Run both only while the graph is asleep.** A checkpoint may reuse an object it finds already present (`PUT` answers
`412`); a sweep deleting that same orphan at that moment would leave the new manifest naming a missing object. The age
bound narrows the race; only the sleeping graph closes it. A repack commits under its own epoch, so a running cell would
find itself fenced.

## The journal

This plane never calls a journal. It is the checkpoint half of the joined plane (`durable_plane::joined`), which wraps it
in `journal::plane::JournaledPlane` and talks to it through `CheckpointLog`: `hydrate_onto_cache`, `hydrated_watermark`
(the hydrated manifest's `journal_watermark`), and `begin_checkpoint_covering(cut)`. The journaled plane seals the
journal and flushes the dirty rooms before the capture, and truncates the journal only after this plane's commit
returns; the order is in [durable-plane.md](durable-plane.md), "The joined plane". (An earlier draft declared a
`CheckpointJournal` trait the plane would call at begin and after the commit; nothing implemented it, and it is gone:
with the plane calling the journal, the room flush could not sit between the seal and the capture without the plane
knowing about rooms, and truncation had two owners.) Through the plain `DurablePlane` methods the plane is
checkpoint-only, with the snapshot plane's promise: `journal`, `durable`, `seal_and_ship`, `ingest_barrier` and `replay`
answer as a plane that keeps no journal, and a write is durable once a committed checkpoint covers its epoch.

## Invariants

1. A checkpoint exists only once its commit applies; nothing is visible before, and `mark_visible` and the
   acknowledgements run only after.
2. Objects are never overwritten; a manifest key is never reused with other bytes.
3. Every object a committed manifest references was read back (the manifest) or written and checked (`201`, or `412` and
   a size match) before the commit.
4. A kill at any step before the commit leaves the previous checkpoint current and whole.
5. Hydration verifies every byte and never trusts a profile it did not finish.
6. A checkpoint never drops a file it cannot see: clean stores and absent cold files are carried from the base; a cold
   file leaves the manifest only through `cold_delete` or by being deleted while resident.
7. The store lifecycle gate is never held across hashing, uploads or the commit.

## The cold seam

A hydrate leaves the checkpoint's cold files remote (storage design section 4.4 rule 6) and registers its profile with
`durable_plane::cold`, the one way engine code reaches a cold file. On every other plane each of its functions returns
after one atomic load.

| What the engine does | How it goes through the seam | Storage design section 2.2 |
|---|---|---|
| reads a history payload (history read, diff statistics, tail validation, restore metadata, source sync, forward restore) | `read_document_snapshot_payload` calls `cold::ensure_resident` first: one GET, verified | rows 3, 4 |
| deletes a payload, a restore point, a graph | `hooks::journal` of every `FileRemove`/`TreeRemove` records the delete of the absent files at or under the path (the storage helpers, the hard delete's move to the trash, journal replay); removing an absent file or a remote-only directory succeeds and is journaled | row 5 |
| reads a restore point's document bytes or workspace bundle | `time_travel_store::read_document_bytes`, `read_workspace_bundle` fetch first (absent, they used to read as empty) | row 6 |
| dedupes a restore point against the newest one | `reusable_entry` answers presence and byte equality from the checkpoint (size and BLAKE3), with no fetch; the "link" writes the same bytes, which the next checkpoint finds by hash | row 6 |
| checks that an import target holds no history | `directory_has_visible_entries` is true when absent files lie under the directory | row 7 |
| duplicates a graph, backs one up while it runs | `cold::materialize(graph_dir)` before the walk | row 8 (and the backup, added) |
| reports a graph's storage use | adds the absent bytes | (added) |
| reads legacy history evidence from a custody folder | `document_legacy_history::read` fetches a `source/**` member first; the custody's root JSON files are hot | (added) |
| checks a document's body availability | `unavailable-bodies.json` is hot; the read also asks the seam | (added, 12-01) |
| replays a journaled write in place | fetches the file first, never writes a fragment | (added) |

A fetch of one file is a range GET of its pack member, verified by the file's own hash (a whole pack when the wanted
members are half of it or more). A file the engine wrote locally since the hydrate is never overwritten by a fetch. A
fetch that fails returns an error naming `cold file could not be fetched`; the history paths that repair a missing or
corrupt payload away propagate it instead, so a network error never deletes history.

A checkpoint carries forward the absent entries as they were when it began (`Attempt::cold`), minus those deleted
before; one the capture holds after all (fetched, or written again) is resident from the commit on. On a same-disk
restart (the checkpoint-only plane's `KeepDescendant`), every cold file of the checkpoint that is not on disk is absent
if its directory is; a tombstone the earlier process held only in memory is lost, so a cold file it deleted after its
last commit is carried once more as an orphan nothing names.

Tests can arm a tripwire on a plane (`arm_cold_tripwire_for_test`): `storage::read_json` and
`storage_file_ops::read_bytes` then panic on a direct read of an absent cold file (`durable_plane::cold_tests`). A direct
`std::fs::symlink_metadata`, `metadata` or `Path::exists` cannot be intercepted at run time without wrapping every call
site, so the static half is a census (`cold_seam_census_every_source_naming_a_cold_location_was_reviewed`): a source
file that starts naming a cold location fails it until its reads are checked and it is listed with the reason.

Still to do: eviction of resident cold files (which leave the disk, and when; nothing is evicted now, so the disk holds
what was read since boot); and, if manifests of the largest graphs grow too big, moving cold entries into per-prefix
shards under `s/` (a format 2).

## In gardend

gardend hydrates and replays through the joined plane at boot, which activates the write hooks for its profile, and
registers its rooms with it after setup: from then on its writes are journaled and its replies wait for the journal
(journal.md, "What the write path does"). Its checkpoints: periodic ones (16 MiB of journal above the newest
checkpoint, or its oldest record 10 minutes old), the ones an ingest barrier owes (a bulk load, an imported profile's
first write), and the final one of the stop sequence. The boot phases, readiness, the idle rule, the stop and the exit
codes are in [durable-plane.md](durable-plane.md), "The cell's life on the object plane". `ObjectPlane::committed_pointer`
gives `/health` the newest checkpoint the cell knows (the hydrated one, or its own last commit).

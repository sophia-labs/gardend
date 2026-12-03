# The write journal

On a cloud cell the local disk disappears whenever the cell sleeps. The promise is: *when Sophia confirms a change, it is
already stored away from the computer running your graph; text you are typing is stored within about a second.* The
journal (`src-tauri/src/journal/`) is what makes it true. It records every durable write in the order the local disk saw
it, ships sealed batches to a durable sink, tells callers when a given write is durable, and replays on boot. Checkpoints
(the object plane) only shorten the replay.

This page is the specification of the record format, of the HTTP protocol the graph's Durable Object serves, and of what
the write path must do at each hook. `docs/durable-plane.md` describes the seam the journal sits behind.

## Records

Every record is one garden-ledger frame (`garden_ledger::frame`, format v1): `[u32 LE body_len][u16 LE hdr_len][header
JSON][u32 LE crc32c(hdr_len, header)][payload][u32 LE crc32c(payload)]`, the header in RFC 8785 canonical JSON with the
blake3 of the payload in `payload_hash`. The journal fills the header with `v: 1`, `origin` (`journal` unless configured),
`seq` (the record's journal sequence), `hlc`, `witness: "garden:journal"`, `vocab: "garden.journal"`, `subjects: []`,
`mode` (the kind), `jv` (the record layout version, now 1) and the kind's fields:

| `mode` | Fields | Payload | Replay |
|---|---|---|---|
| `journal.ydoc` | `room` | yrs v1 update | merge into the room's sidecar |
| `journal.ledger` | `dir`, `stream` | frames, garden-ledger encoding: a peer's chunk as applied, or, for an append, the stream's previous tip frame followed by the new frame | `Ledger::apply` on `dir/{stream}.log` (checks the one-frame overlap, dedupes by position) |
| `journal.put` | `path` | the file's whole content | temp file and rename |
| `journal.put-part` | `path`, `offset`, `total` | one part of a put above 32 MiB | write into `path.journal-part`; the last part renames |
| `journal.write-at` | `path`, `offset` | appended bytes | write at `offset`, no truncation |
| `journal.remove` | `path` | empty | remove, missing is fine |
| `journal.remove-tree` | `path` | empty | remove the tree, missing is fine |
| `journal.store` | `store`, `counter`, `ingest_epoch` | one tapped RocksDB write batch | `rocksdb_writebatch_create_from` + `rocksdb_write` |
| `journal.ingest` | `store`, `ingest_epoch` when known | empty | nothing; nothing after it may be replayed without a covering checkpoint marker |
| `journal.checkpoint` | `watermark` | empty | nothing |
| `journal.part` | `offset`, `total` | one slice of another record's whole frame | joined with the parts that follow; the record they carry is applied once the last part arrives; a run that never completes is dropped |

Paths are relative to the profile, `/`-separated, every component a plain name. A reader refuses an unknown `jv`, an
unknown kind, a path that is not plain, and a payload that fails its hash. A copy or a new hard link is journaled as a put
of the target's bytes; a directory published by a rename (a new graph) as a put of every file in it at its new path.

A document record (`graphs/{g}/documents/{d}/document.json`) written by a room projection (a text kind) travels as a put
of the record without `body`, `tiptapXml`, `tiptapJson`, `tree` and `blocks`, with a `journalDerive` field naming the
BLAKE3 of what was left out; replay makes those fields again from the record's own `ydocUpdateBase64` with the code that
made them (`journal/derive.rs`). Any other record travels whole.

Every kind is an overwrite (last writer wins per path), a range write at a fixed offset, or a monotone merge (a Y.Doc
update, ledger frames, a RocksDB batch). So an ordered suffix of the journal replayed onto any state between the suffix's
start and its end gives the end state: a checkpoint's watermark may under-claim. The exception is a bulk load, which
bypasses RocksDB's write-ahead log and is not in the journal (see "The ingest barrier").

## Order, batches and the prefix argument

Sequence numbers are one process-wide counter, from 1, issued under one mutex, in the order write sites append their
records. Write sites append after their local effect and before the write is observable, under the lock that orders the
path (effect, then log). So the sequence is a linearization consistent with happens-before, and per path it is the disk's
order. A **batch** is a contiguous range of sequence numbers, the concatenated record frames, sealed at a cut and
committed whole. A sink accepts a batch only when it starts at `max(head, floor) + 1`: the floor is the newest committed
checkpoint's watermark, and it can be above the head, because a checkpoint can cover batches that never shipped (held
behind an ingest barrier, or unshipped when it committed), which are then dropped rather than sent. So what a sink holds,
over the checkpoint at its floor, is always a prefix of the sequence at a batch boundary, which is a state a local disk
could have been left in by a power cut at that boundary. The module documentation of `journal/mod.rs` gives the argument
in full.

No batch is larger than 8 MiB (the spill size): records, including the records of one call, are split across
batches at record boundaries, and a record whose frame alone is larger travels as `journal.part` records (a file put above
32 MiB is first cut into `journal.put-part` records). Batches are sealed:

- 2 ms after the first `durable()` waiter for a record in the open batch arrives (group commit);
- 250 ms after the open batch's first record when nobody waits (typing frames);
- as soon as it holds 1 MiB;
- before a record that would carry it past 8 MiB;
- at an ingest barrier, at `seal_for_checkpoint`, and at `seal_and_ship`.

**Why a call may span batches.** After a crash between two batches of one call, the replayed prefix ends inside the call,
and that is still a state the local disk could have been left in: the caller was never told the write succeeded (a reply
waits for `durable` of the last record it issued); every record is an overwrite or a monotone merge of its own path; and
the only calls that produce several records write one path each: the parts of one file put (assembled in
`{path}.journal-part`, renamed by the last part) and the parts of one large record (applied once the last part arrives). A
prefix holding some of the parts leaves the target as a crash in the middle of an atomic write leaves it: the old file and
a temp file that replay removes when it reaches the end of the journal. Operations that touch several files (a document
save: the record, its history, the graph touch, the tail marker) were always several calls, and the recovery passes a
power cut needs repair them (`ensure_document_persistence_tail`, the read fence, the RDF seed walk, the CRDT operation
queue's recovery at boot). No operation's records need to be kept together.

Time cuts happen only when no sealed batch waits to ship: while a request is in flight, what arrives joins the open batch
and rides the next request. One request is in flight at a time. A retryable error is retried with the same batch (same
range, same digest) after 20 ms, doubling to 1 s. The **lag bound**: when the oldest unshipped record is 1 s old,
`status().lagging` is true and `admission()` answers `Lagging`; the write path stops admitting writes and closes
sockets. Lag is a function of the clock, computed whenever the status is read or published, never a flag the shipper
sets: the shipper may be blocked inside a request to a sink that hangs. A small per-journal thread, the lag watch,
publishes the status the moment the bound passes, so `subscribe()` watchers are woken then too. An epoch refusal, or an answer only a bug explains, is **terminal**: every waiter gets `Failed`, every later call
errors, and the process must stop (exit 4); nothing it does can become durable.

## The HTTP sink protocol

The receiving end is the graph's Durable Object (SQLite). Base URL `B`, for example `http://authority.internal/journal`.
Every request carries:

| Header | Value |
|---|---|
| `x-garden-journal` | `1`, the protocol version |
| `authorization` | `Bearer <capability>`, when the container was given one |

Fenced requests also carry `x-garden-epoch` (decimal) and `x-garden-holder` (the holder token minted with the epoch). The
Durable Object compares both with its `cell` row in the same transaction as the write. A mismatch answers
`409 {"error": "epoch", "epoch": <current>}`, and the client treats it as terminal.

Bodies of answers are JSON (`content-type: application/json`) except the read page.

### Append a batch: `POST B/batches`

| Request header | Value |
|---|---|
| `x-garden-epoch`, `x-garden-holder` | the fence |
| `x-garden-first-seq`, `x-garden-last-seq` | the batch's range, decimal |
| `x-garden-sha256` | lowercase hex SHA-256 of the batch bytes (checkable with WebCrypto) |
| `x-garden-sealed-ms` | wall-clock milliseconds at the seal |
| `x-garden-parts` | present only when the batch was staged in parts (below) |
| `content-type` | `application/vnd.garden.journal-batch` |

The body is the batch bytes (empty when `x-garden-parts` is present). The receiver does not need to parse them.

In one transaction the Durable Object:

1. checks the fence (`409 epoch` otherwise);
2. assembles the bytes (the body, or the staged parts `0..n-1` in order; a missing part is `400 {"error": "parts"}`)
   and checks their SHA-256 against `x-garden-sha256` (`400 {"error": "digest"}` otherwise);
3. lets `expected = max(head, floor) + 1`, then:
   - `last_seq <= floor`: answers `200 {"status": "covered"}` and stores nothing (a checkpoint already covers it);
   - `first_seq < expected`: a stored batch with the same `first_seq`, `last_seq` and SHA-256 answers
     `200 {"status": "duplicate"}` (a retry after a lost reply); anything else is
     `409 {"error": "conflict", "detail": ...}`;
   - `first_seq > expected`: `409 {"error": "conflict", "detail": "gap ..."}`;
   - otherwise stores the batch, sets `head = last_seq`, answers `200 {"status": "committed", "head": <head>}`.

It replies only once the transaction is durable (storage design R1: confirm SQL writes are covered by the output gate,
or use the storage API that is). A Durable Object row holds at most 2 MB, so a batch is stored as rows of at most 1 MiB:
for example `journal(first_seq, last_seq, epoch, sha256, sealed_ms, chunks)` plus
`journal_chunk(first_seq, idx, bytes)`.

| Answer | Client |
|---|---|
| `200` committed, duplicate, covered | durable |
| `409` epoch | terminal (fenced) |
| `409` conflict | terminal |
| `413` (a request or an assembled batch too large) | split the batch in two at the record boundary nearest its middle and send the halves; a batch of one record still refused is terminal |
| `400` digest or parts | retry the whole append, parts included |
| `408`, `425`, `429`, `5xx`, a timeout, no connection | retry the same batch |
| anything else (`401`, `403`, `404`, a `200` without a known status) | terminal |

A terminal answer stops the journal for good. gardend refuses every write from then on, keeps answering for a short
grace (`GARDEN_JOURNAL_STOP_GRACE_MS`, default 5 s) so clients get an explicit error rather than a reset connection, then
stops admitting work, lets what is in flight receive its error (at most 5 s more), and exits: code **4** when the answer
was a fence (`409 epoch`: a successor holds the graph), code **5** otherwise. It runs no final checkpoint. Its supervisor (the graph's Durable Object) starts a successor, which replays the
committed prefix; nothing that was refused was ever confirmed.

**Idempotency.** The client retries only with the identical batch. The receiver answers a repeat as `duplicate` (or
`covered` once a checkpoint truncated it), so a reply lost after the commit costs one more round trip and never a second
copy.

### Parts, for a batch above the request size: `PUT B/batches/{first_seq}/parts/{index}`

A request body is at most 100 MB and a Durable Object has 128 MB of memory, so the client sends any batch above
`max_request_bytes` (8 MiB) as parts first: `index` from 0, each part at most 8 MiB, with the fence, `x-garden-sha256`
(the whole batch's) and `x-garden-part-sha256` (this part's). The receiver checks the fence (`409 epoch`) and the part's
digest (`400 digest`), stages the part under `(epoch, first_seq, index)`, overwriting a previous upload of the same index,
and answers `200 {"status": "staged"}`. Then the client sends the `POST` with `x-garden-parts: n` and an empty body. Parts
are idempotent; staged parts that no commit claims (a process that died between parts) are garbage-collected by the
Durable Object after a while.

### Read: `GET B/batches?after=<seq>&max_bytes=<n>`

Not fenced. Answers `200`, `content-type: application/vnd.garden.journal-page`, with headers `x-garden-head` (the last
committed sequence), `x-garden-floor`, and `x-garden-more` (`1` when batches remain after this page). The body is the
committed batches with `last_seq > after`, in order, whole, about `max_bytes` of them (always at least one when any
exists), each framed as:

```
[u32 LE meta_len][meta JSON][batch bytes]
meta = {"first_seq": u64, "last_seq": u64, "epoch": u64, "sha256": "<hex>", "sealed_ms": u64, "len": u64}
```

The client checks every batch against its SHA-256. A `floor` above the `after` the client asked from means the client
hydrated a checkpoint older than the journal's truncation: replay refuses.

### Truncate: `POST B/truncate`

Fenced; body `{"through": <W>}`. Deletes every batch with `last_seq <= W` (and its chunks), sets
`floor = max(floor, W)`, and answers `200 {"floor": f, "head": h}`. Idempotent. The checkpoint commit (storage design
section 4.2 step 7) does the same deletion in its own transaction; this route is how the journal asks for it explicitly
after `checkpoint_committed`, and it costs nothing when the commit already did it. After a truncation the next append
starts at `max(head, floor) + 1`, which may be above `head + 1`: a checkpoint can cover batches the sink never received.

## The file sink

`journal.sink` in a directory: the same ledger frames, with modes `sink.epoch` (`epoch`), `sink.floor` (`floor`),
`sink.chunk` (`first_seq`, `index`; a part of a batch above 32 MiB) and `sink.batch` (`first_seq`, `last_seq`, `epoch`,
`sealed_ms`, `sha256`, `chunks`; the batch bytes inline when `chunks` is 0). A batch is committed when its `sink.batch`
frame is written and fsynced. On open, a torn tail (a short frame, zeros, a damaged last frame, chunks with no batch frame
after them) is cut back to the last whole unit; damage that valid frames follow is refused. Truncation appends a floor
frame, its commit point, and rewrites the file without the dropped batches once they are most of it.
`FileSink::claim_epoch` is the authority's act of starting a new process: the sink then refuses the old epoch. The local
joined plane uses `FileSink::claim(epoch, holder)` and opens the sink beside its pointer file, and is then as strict as the
Durable Object in the three places a plain log would not be: it fences on the holder as well as the epoch; a truncation is
clamped to the journal watermark of the committed checkpoint (it can never drop a batch no checkpoint holds); and the
reference receiver in the tests keys staged parts by epoch and first sequence.

## The ingest barrier

A bulk load ingests SST files and bypasses RocksDB's write-ahead log, so it is not in the journal, and replaying across
it silently loses the load (`plans/2026-11-11-cloud-4/design/oxigraph-tap-experiment.md`, cases D and E). After a bulk
load the write path calls `Journal::ingest_barrier`: the barrier record ends its batch, which ships, and every later batch
is held until `checkpoint_committed(W)` with `W >= barrier` (a checkpoint taken after the load). Then held batches at or
below `W` are dropped (the checkpoint holds them), the sink is truncated to `W`, and what follows ships. A strict operation
(bulk load, import, restore) replies after `Journal::covered(barrier)` resolves. Held batches count toward the lag
bound: the checkpoint after a load must run at once (`status().barrier` says one is owed). A record that cannot be
encoded, and a seam record the journal cannot hold, are treated the same way, so the journal never has a hole.

## Checkpoints

`JournaledPlane` (`journal/plane.rs`) enforces the order for every checkpoint through it; no caller arranges it:

1. `journal.checkpoint_cut()`: seal the open batch; `H0` is the last sequence issued (every record at or below it had its
   effect applied before it was appended), and `effects` the last one at or below `H0` that changed the disk (anything
   but a checkpoint marker).
2. Flush the dirty rooms (`DirtyRooms`, registered by the process; for gardend the app's `RoomRegistry`): a deferred
   websocket frame is journaled when it is applied in memory, and only a flush puts it in the sidecar. A room that cannot
   be written fails the checkpoint. A plane with no rooms registered refuses to checkpoint.
3. Capture, inventory, upload, commit with `journal_watermark = H0` (the object plane, through
   `CheckpointLog::begin_checkpoint_covering`; the commit's `Coverage::journal` is `H0`).
4. Once the pointer commit has succeeded: `journal.checkpoint_committed(H0)`.

An `Unchanged` checkpoint (same content as the base, and the base's watermark at or above `effects`) does not truncate the
journal or release a barrier: its base holds an older watermark. The marker `checkpoint_committed` sequences is not an
effect, so a checkpoint with nothing new after a commit stays `Unchanged`. A refused, failed or killed commit truncates
nothing; a commit whose answer was lost leaves the sink untruncated until the next commit or the next boot (replay
starts above the newest checkpoint, and `resume` truncates the sink to it).

## What replay rebuilds

The journal holds authority only (see the classification in [durable-plane.md](durable-plane.md)). After applying a
record, replay makes true again exactly what hangs off it:

| Replayed | Rebuilt by replay | Rebuilt later by the engine |
|---|---|---|
| a document record | its projected fields, if it travelled stripped; the projection side files under `ydocs/documents/{d}/` (`write_document_projection_files`) | the tail marker and projection stamp, which replay removes: the next projection of the document (the read fence takes the slow path without a stamp) repairs its RDF faces and writes both |
| `graph.json` (every document save touches its content revision) | nothing | the RDF seed walk: the store's in-store seed marker no longer matches, so the next query re-materializes the graph record, the workspace and every document record replayed (newer than the marker) |
| a ledger frame | nothing | the Emporium ledger fold: its watermark lives in the store beside its sink, so after a replay it is the checkpoint's, and the fold folds the replayed frames above it |

**RDF after a replay.** Every batch an authority store committed is a `journal.store` record (row 9,
[rdf-journal.md](rdf-journal.md)), so replay puts each store back exactly as it was at the crash's batch boundary:
`sparql_update`, `rdf_load`, the memory, salience, song and semantic writes, and the derived triples too (the seed walk's,
the materializers', the fold's). A bulk load, and a batch above the store batch limit, stand in an ingest barrier, and
their replies wait for a checkpoint. What the engine re-derives after a replay (the seed walk when a replayed `graph.json`
moved the seed key, the tail repair of replayed documents) is its ordinary recovery from a power cut at that boundary.

## Replay on boot

`JournaledPlane::hydrate` treats the disk as a cache: it never keeps a profile an earlier process left when a checkpoint
exists or the journal holds batches (the profile is moved aside, never deleted), because replaying older records onto a
disk that holds effects the journal never received would mix the two. A non-empty profile with neither behind it (the
first boot of an imported profile) is kept, and is owed an ingest barrier at resume.

After `hydrate`, `JournaledPlane::replay` reads the batches above the hydrated checkpoint's `W` and hands each record, in
order, to the applier for its kind (`journal::replay::Appliers`): files (`ProfileFiles`) and Y.Doc sidecars
(`YdocSidecars`) are built in; ledger (`LedgerApplier`) and store (`StoreApplier`) plug in. `W` is `0` with no checkpoint;
a checkpoint whose manifest has `journal_watermark: null` (taken without a journal) is accepted only over an empty
journal. It refuses a gap, a floor above `W`, a head beyond the batches returned, and a record after a barrier with no
covering checkpoint marker. It is idempotent: run it again after it dies. Then `Journal::resume` continues the sequence
above `max(head, floor, W)`, and truncates the sink to `W` first if the floor is below it. Read `boot_write_epoch` after
this.

## What the write path does

The hooks (`durable_plane::hooks`) reach the journaled plane activated for the profile a write lands under
([durable-plane.md](durable-plane.md), "The seam"). Without one each returns after an atomic load.

| Hook | Design row | What it does |
|---|---|---|
| `journal(Ydoc)` in `Room::update_doc_classified` | 5 | After the sidecar write, under the room's authority lock: the delta. The lock is released, and the broadcast to the room's sockets waits for the record's commit (a spawned task; an API write's reply waits for the same commit). The whole-state sidecar rewrite is not journaled. |
| `journal(Ydoc)` in `Room::apply_client_update_inner` | 5 | Admission first (`hooks::admit_write`: a frame is refused before any effect while the journal lags, is full or has stopped). After the effect (the sidecar, or, for a deferred websocket frame, the in-memory doc), under the lock: the client's update. A deferred frame is remembered as journaled-in-memory until a sidecar write covers its state epoch; an eviction before that reports it lost (`Journal::effect_lost`). The lock is released, then the broadcast waits for the commit. |
| `journal(Ledger)` in `LedgerRoom::append` | 6 | Admission first. Under the ledger lock, after the append: `dir`, the origin and the stream's bytes from the previous tip frame to the end (read back only on a journaled plane). A read that fails stands in a barrier. The ledger's `origin` file is journaled as a put when the registry opens the ledger room. |
| `journal(Ledger)` in `LedgerRoom::apply` | 6 | Admission first. Under the ledger lock, for each chunk that added a frame: the chunk as applied (it carries its own overlap). |
| `journal(File*)` in `storage_file_ops` | 7 | After the effect: a put (write, deferred-dir write, secret), a put of the target's bytes (copy, link), an append at the offset its descriptor landed at, a remove, a tree removal. Left out: whatever `durable_plane::classes` does not journal (process-local files, local secrets, derived files; [durable-plane.md](durable-plane.md), "What every file is"). A room projection's document record travels stripped of its projected fields (`hooks::derived_record_scope`). A write inside a RocksDB store directory stands in a barrier. Writes outside the helpers: [journal-row8-inventory.md](journal-row8-inventory.md). |
| `journal_tree` after a graph's publication rename | 8 | A put of every file of the published directory at its final path; a new graph's store (its record's triples, rebuilt by the RDF seed walk) is left out, a duplicated graph's store stands in a barrier. |
| `ingest_barrier` after a bulk load | 4, 9 | The store's path from the graph store cache, then `DurablePlane::ingest_barrier(path, None)`, then a checkpoint is requested at once (`hooks::request_checkpoint`). |
| `store_tap_event` from every RDF store's write tap | 9 | Under the store's lock: before a write (or an ingest) that the journal will not carry, the change is counted; after a write, the store is marked dirty and the batch appended as `journal.store` (above the store batch limit: a barrier); after an ingest, a barrier. A barrier requests a checkpoint. See [rdf-journal.md](rdf-journal.md). |

### Reply rules (row 10)

- **Every surface.** An MCP tool that may write and a loopback write route wait the same way after they succeed
  (`mcp_tool_dispatch`, the router's journal middleware; [rdf-journal.md](rdf-journal.md), "Replies"). Reads never wait.
- **Admission.** The CRDT operation queue asks before it queues anything: a write is refused (`storage unavailable:
  ...`) while `admission()` is `Lagging`, `Full` or `Failed`. Websocket frames and ledger appends ask the same.
- **The wait.** After the operation has run and released the graph's queue, the reply awaits
  `durable(last_issued())` (every record issued so far, the operation's among them): in the CRDT queue (every API and
  MCP write that goes through it), in `write_document` and `create_document_once` again after their projection flush,
  in the datasheet import, and in the Emporium commit route after its barrier.
- **The verdict.** `write_document` and `create_document_once` report `durability: "journaled"`,
  `durabilityChecked: true` (the new `WriteDurability::Journaled`); the commit route adds `"durability": "journaled"`.
  `awaitDurable: false` still waits and reports `unchecked`. `create_document_once`'s strict mode is paid by the
  journal, not by a snapshot publication.
- **Strict.** When an ingest barrier at or below the awaited sequence is pending (a bulk load, an imported profile, a
  write the journal could not hold), the reply requests a checkpoint and waits under the strict bound until one covers
  the barrier (`covered(barrier)`, each pending barrier in turn), then for its own records: it answers after a
  checkpoint commit, as the design says for bulk loads and imports. (Waiting for `durable` alone is not enough: the
  barrier's own batch ships at once, but the write it stands for is in no record.) Whoever raises a barrier through a
  hook also requests that checkpoint at once, so held batches do not wait for a reply.
- **The bound.** `GARDEN_JOURNAL_ACK_TIMEOUT_MS` (default 10 s; the strict bound is the larger of it and 120 s).
  Past it, or once the journal has stopped, the reply is an error starting `not stored durably:` (the operation may
  have run here and may still be stored; read before retrying), never a success.
- **Live typing.** Frames ship within the group-commit window (250 ms, 2 ms once a broadcast waits on them). When the
  journal lags past its bound (1 s) or stops, every websocket loop on that profile closes its socket with **4503**
  ("storage is catching up; reconnect to resend"), new frames are refused before any effect, and the y-sync client
  re-sends its state on reconnect. The y-sync protocol has no "saved" signal; what a client observes of another's
  frame is its broadcast, which comes after the commit, or a sync reply. **A sync reply too waits** for the journal
  (`state_stored_before_sync` in the room loop): before a room's state is sent to a socket (its SyncStep2, a ledger's
  diff), the loop takes the room's authority lock once (a write applies its change under the doc mutex and journals it
  under that lock, so this waits out a write in between), then waits until every record issued so far has committed
  (at most 4 s, inside the delivery's 5 s bound); otherwise the socket is closed with 4503 and its client reconnects.
  A socket that connects in the middle of a commit is therefore never sent a frame a crash could still lose.
- **Socket close codes.** 4408 `idle`: the socket carried no document edit for the idle period, closed on its own or
  when the cell's idle rule fires (do not reconnect until the person is active again). 4503: this cell cannot store changes now, reconnect and re-send: the journal lags or
  has stopped (the reason says which), the room's state could not be stored in time for a sync reply, or the cell is
  stopping (`the cell is stopping; reconnect to resend`; the next connection reaches the graph's next cell). 4403,
  4409, 4410, 4400 are the visitor and ledger codes, unchanged.

### Changes made to the seam

- `JournalRecord::Ledger` carries the stream's directory (`dir`), and `LedgerChange::Appended` the frame bytes
  (`frames`: the previous tip and the new frame).
- `JournalRecord::FileAppend` carries the `offset` the bytes landed at.
- `DurablePlane::ingest_barrier(store: Option<&Path>, ingest_epoch: Option<u64>) -> Result<Option<JournalSeq>, _>`
  replaces `ingest_barrier(&Store)`; `NoPlane`, `LocalSnapshotPlane` and `ObjectPlane` answer `Ok(None)`.
- The journal gained `effect_lost(seq)` and `bounded_cut(cut)` (the flush-failure rule in durable-plane.md); replay
  gained `ProfileLedgers`, the ledger applier, which `Appliers::or_profile` fills.

## Tests

`cargo test --lib journal::tests::` (groups: `records`, `file_sink`, `shipper`, `barrier`, `replay`, `http`, `plane`;
`pilot_lost_edit` for the October pilot's regression). Real files, a real receiver on a real socket, real yrs documents;
failures come from a fault-injecting hop in front of a real file sink. The journal joined with the object plane, end to
end (kill, fresh disk, hydrate, replay, compare with what was confirmed), is `cargo test --lib durable_plane::joined::`.

The write paths through the journal on the real engine (an MCP write, typing over a real socket, ledger appends across
a checkpoint, the file helpers, a failed room flush, and the hooks with no plane) are
`cargo test --lib durable_plane::engine_tests::`; a real gardend killed with SIGKILL and a second one on an empty disk
is `cargo test --test journal_process_kill`. The cell's life (periodic checkpoints, the stop sequence, idle exit,
readiness through a slow replay, a sync reply in the middle of a commit, reads during a checkpoint's upload) is
`cargo test --lib durable_plane::engine_tests::boot_` and `cargo test --test cell_life`.

The RDF stores' batches (`journal.store`, row 9): `cargo test --lib journal::tests::store::`,
`cargo test --lib durable_plane::store_tap_tests::` and `cargo test --test rdf_journal_process_kill`
([rdf-journal.md](rdf-journal.md)).

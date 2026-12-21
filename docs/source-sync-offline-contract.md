# Source synchronization and offline authority

**Status:** implemented and verified for the replicated graph data plane
(2026-07-30).

This document is the Garden-side contract behind Shrubbery's complete offline,
sync-later graph mode. It describes the authoritative cell behavior. The
client architecture and full distributed-truth audit live in Shrubbery:

- `docs/design/offline-sync-later.md`
- `docs/design/offline-distributed-truth-audit.md`

## Purpose

HTTP caches and opportunistically persisted Y.Docs are not a complete offline
protocol. A client needs to know:

- which graph and document lifetimes its bytes belong to;
- whether it has a complete source snapshot rather than a partial collection
  of cache hits;
- how every locally accepted mutation merges or conflicts;
- whether a retry is a duplicate of an accepted operation;
- which data is source authority and which data is a rebuildable face.

Garden therefore exposes an identity-fenced source synchronization layer above
storage and below Shrubbery Surfaces.

```text
Shrubbery source mirror
  source_pull  <---- complete, content-addressed source epoch
  source_push  ----> stable typed operations, delivered at least once
  source_rebuild ---> destructive replay of disposable projections
                         |
                         v
Garden source ledger + graph/document authorities
  CRDT | event log | current state | derived/baseline
```

The implementation is centered in `src-tauri/crates/garden-app/src/source_sync.rs`. The REST and
MCP surfaces call the same service, and both desktop Garden and headless
`gardend` use the same engine.

## Authoritative identity

Every source request is bound to:

- `graphId`;
- the durable graph incarnation;
- stable operation IDs for authored intents;
- a document incarnation for document-body and lifecycle operations.

Graph and document creation may carry client-minted UUID incarnations. An
exact replay resumes the original lifetime. A different incarnation at the
same human-readable ID conflicts. Deletion requires the expected incarnation,
so a delayed client cannot delete a same-ID replacement.

Document incarnations live in `.incarnation-id` inside the authoritative
document directory. The sidecar is created with `create_new`, synced before it
is published, and disappears with the old document directory. Reading or
opening a room never recreates a missing directory.

An empty document is represented by a canonical decodable Y.Doc update. Zero
bytes or a missing body are never promoted to authoritative emptiness.

## Source ledger

Each graph lifetime owns an atomic `source-sync/ledger.json`. The ledger records
the canonical operation, its content digest, accepted revision, durable status,
outcome, and any repairable projection-effect error.

Accepted operations have one of these results:

1. apply exactly once;
2. remain accepted while a failed effect is retried;
3. expose an explicit semantic conflict;
4. reject before acceptance because the graph or object lifetime is stale.

Duplicate delivery returns the same content-bound receipt. Reusing an
operation ID for different content is rejected.

The current operation vocabulary is:

- versioned current-state candidate;
- current-state conflict resolution;
- event-log append;
- memory append;
- valuation event;
- retraction event;
- document create/delete/recreate;
- workspace Y.Doc update;
- document Y.Doc update;
- mediated CRDT command;
- graph metadata update.

Untyped SPARQL UPDATE remains an online administrative escape hatch. It does
not have a general offline merge law and is not accepted as a substitute for a
typed source operation.

## Merge and conflict laws

### Workspace and document CRDT

Y.Doc updates merge through `yrs`. A document update must name the current
document incarnation. The source ledger serializes acceptance with destructive
graph/document lifecycle operations and room writes.

### Event sources

Event-log, memory, valuation, and retraction operations use stable event
identity. Replicas merge by set union and fold deterministically. At-least-once
delivery is idempotent.

### Current-state sources

A current-state candidate includes the version it observed. Concurrent
candidates sharing an observed base become one explicit conflict object unless
the Meaningful Object vocabulary supplies an executable reconciliation rule.
Arrival order does not silently select truth.

### Derived sources and projections

RDF, semantic materializations, workspace/document projections, and other
faces are disposable. They rebuild from source operations and explicitly
captured legacy baselines. A rebuild must preserve source-set equality while
replacing the derived projection.

## Complete source pull

`source_pull` returns an explicit complete bundle, not a best-effort list. Its
manifest is closed over every included payload member:

- graph metadata;
- workspace Y.Doc;
- every document Y.Doc and incarnation;
- current-state objects and conflicts;
- event, memory, valuation, and retraction sources;
- operation receipts and source registry;
- content-addressed original resources;
- document history;
- semantic corpus and capability metadata;
- legacy RDF/value-store baselines;
- the current RDF projection as an epoch-bound acceleration artifact.

Each member has a digest. The manifest has a digest. The epoch is:

```text
graph-incarnation : source-ledger-revision : complete-manifest-hash
```

The manifest hash is required because authoritative state can change through
an existing Garden path that does not append a source-ledger operation. Such a
change must still invalidate every epoch-derived client face.

### One representation per browser read

For `source_pull`, `rdf_dump` and `sparql_query` a JSON text reader may add
`"_meta":{"sophia-labs.com/result":"json-text"}` to `params` alongside
`name` and `arguments`. This is a per-request
[metadata preference](https://modelcontextprotocol.io/specification/2025-06-18/basic#_meta)
for the existing [text content](https://modelcontextprotocol.io/specification/2025-06-18/server/tools#tool-result).
A successful reply still contains the same JSON in `content[0].text`.
The server may omit its second copy in `structuredContent`. Callers must
accept both responses. An unrecognized preference, an ordinary call or
any other tool gets the normal envelope. Error handling, graph selection,
roles, activity and durability remain identical. These three tools have
no required output schema. Revisit the preference before adding one.

### Reusing verified bodies

A caller can ask for a smaller representation of that same complete pull.
Check `sourceCapabilities.knownSourceParts === 1` in a previously validated
bundle. Keep that bundle pinned by account, directory owner and generation,
graph id, and graph incarnation. A provisional graph or a fenced copy is
ineligible. Check the same scope again after any asynchronous preparation.
Check once more before the commit, since validation may yield control.
An ordinary pull still works with either release.

The optional `knownSourceParts` array contains 1 to 256 distinct lowercase
hex SHA-256 keys. Supply `graphIncarnation` on the request. To form a key,
serialize the following array, in order, as compact UTF-8 JSON. Every value
is a string except an absent object incarnation, which is JSON null.

```text
["sophia.source-parts/1",graphId,graphIncarnation,sourceKind,objectId,objectIncarnation,localDigest]
```

Use the fields of that member in the validated manifest. Preserve Unicode
and quote the strings as in JavaScript's JSON.stringify. The graph, source
kind and identifiers must be nonempty with at most 1024 UTF-8 bytes each.
Only durable members qualify. Indexes are local to one request. Keys describe
content. They cannot authenticate, identify a recipient or assert freshness.

Gardend checks permission and lifetime, applies the full-pull budget,
flushes live rooms, carries out repair, and constructs the ordinary bundle
and fresh digests. There is no new database or server cache. The reply can
be a normal complete bundle, including on an older server. With a match,
the alternative wire reply has exactly these fields.

| Field | Meaning |
|---|---|
| `transfer` | `sophia.source-parts/1` |
| `reused` | Unique zero-based indexes into this request's array |
| `partial` | The fresh bundle with `complete: false` and nulls in the payload positions below |

The manifest in `partial` remains complete. For each index, find the matching
source member in both manifests by object id, kind, object incarnation and
local digest. Match rows by identity even if their order changed.

| Object id | The only field the receiver can supply |
|---|---|
| `workspace` | `workspace.updateBase64` |
| `document:<documentId>` | The matching document's `updateBase64` |
| `resource:<resourceId>` | The matching resource's `dataBase64` |
| `document-history:<historyId>` | The matching history entry's `payload` |
| `semantic-corpus` | `semanticCorpus` |
| `rdf-projection-snapshot` | `projectionSnapshot.data` |
| `legacy-rdf-baseline` | `legacyBaseline.rdfSnapshot.data` |

Every reference must resolve to exactly one null in a permitted position.
Reject a duplicate reference, missing member, dangling null, wrong identity,
changed lifetime or mixed reply. Preserve the fresh order and all remaining
fields including revisions, metadata, receipts, conflicts and repair reports.
Never interpret a supplied property path. Set `complete` on the assembled
candidate and run the entire ordinary validation, progression, receipt and
atomic commit procedure. A failure must leave the last verified copy intact.
A client with no prior copy can request the ordinary full transfer. A
refused request must not trigger a second attempt with fewer checks.

The [Lean model](../proofs/rdf/MirrorParts.lean) checks reconstruction for
an arbitrary list, matching across reordered members, rejection of mismatched
lifetimes and keys, and preservation of the previous commit on failure.
It assumes stable lookup, correct binding between a validated member key
and its bytes, trustworthy fresh headers and atomic storage. Test server
serialization, authentication and browser storage separately.

## Source push atomicity

`source_push` accepts at most 1,000 operations in one batch. Validation occurs
before acceptance, so an invalid operation cannot leave an accepted prefix.
The response contains exactly one receipt per input operation and binds:

- graph ID and graph incarnation;
- operation ID;
- canonical operation digest;
- accepted revision;
- status and outcome.

Individual effects that fail after source acceptance remain durable and
repairable. They are not relabeled as semantic conflicts. The next replay,
rebuild, or explicit repair can finish the effect and clear the stale error.

A receipt whose effect failed carries, beside `effectError` (the message):

- `effectErrorCode`: the error's code (`app_error_codes`), when it has one,
  for example `stale_document_incarnation`;
- `effectRetryable`: `true` while a later repair may still finish the effect;
  `false` when it can never succeed as it stands. The engine does not run a
  non-retryable effect again, and a client should stop re-sending the
  operation and surface it (the outbox's terminal states), not retry it.

The status stays `accepted` in both cases; a successful effect clears all
three fields. Today the one non-retryable effect is a document create or
recreate whose requested identity lost to another one that a source
operation names (`effectErrorCode: "stale_document_incarnation"`). When no
source operation names the other identity, a repair adopts the requested
one instead (it was minted by a reader inside the create, a defect fixed in
566da0e): the receipt becomes `applied` and its outcome records
`adoptedIdentity.replaced` with the identity it replaced.

## Integration surfaces

Garden publishes the protocol through:

- MCP tools `source_pull`, `source_push`, and `source_rebuild`;
- the local authenticated REST contract used by Shrubbery;
- graph create/delete and document read/room paths carrying lifetime fences;
- the parity manifest and MCP tool catalogue.

The hosted gateway may proxy cell source routes generically, but graph lifetime
creation/deletion has an additional gateway contract because the tenancy claim
exists outside the cell. See platform-next's
`docs/offline-graph-lifecycle.md`.

## Failure semantics

| Failure | Required behavior |
|---|---|
| request lost before acceptance | client retries the same operation |
| acknowledgement lost after acceptance | duplicate receipt, no duplicate effect |
| projection effect fails | operation remains accepted and pending repair |
| effect can never succeed | accepted, `effectRetryable: false`, not run again |
| invalid member in batch | reject the whole batch before acceptance |
| stale graph/document lifetime | reject without touching the replacement |
| direct source change at same ledger revision | manifest and epoch change |
| process death after durable acceptance | cold disk hydration preserves source and receipt |
| destructive rebuild | source set is unchanged; projections are reproduced |

## Verification

The release Gardend binary used by the complete 2026-07-30 proof was:

```text
/Users/vera/dev/sophia/garden/src-tauri/target/release/examples/gardend
sha256 da328259bbd4495e84ad5e978f740ce2b1981c6130fa457074db008b9d75a3b3
```

The cross-repository Shrubbery gate exercises:

- Chromium and WebKit persistent clients;
- Node Yjs and MCP writers;
- both reconnect orders and duplicate delivery;
- process death, cold disk hydration, and lost acknowledgements;
- graph/document delete and same-ID recreation;
- three deterministic five-client chaos seeds;
- destructive source replay and projection equality.

Garden-local checks for this slice include:

```sh
cargo fmt --manifest-path src-tauri/Cargo.toml -- --check
cargo test --manifest-path src-tauri/Cargo.toml \
  --no-default-features --features headless --lib source_sync
cargo test --manifest-path src-tauri/Cargo.toml \
  --no-default-features --features headless --lib document_incarnation_store
./src-tauri/build-gardend-headless.sh
```

The complete functional gate is run from Shrubbery:

```sh
pnpm --dir apps/organism verify:offline-distributed-truth
```

## Scope boundary

This protocol establishes fully offline behavior for replicated graph sources
and their locally available faces. It cannot reveal a concurrent gateway ACL
change through a partition, and it cannot execute an external provider whose
implementation or inputs are absent locally. Those are explicit non-local
boundaries, not source-mirror incompleteness.

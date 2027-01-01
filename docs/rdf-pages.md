# Reading named graphs and reported statements

A letter says an editor attributed a line to the poet. Did that edition actually
print the attribution? The answer needs a join on **the same named graph**.
Collapsing identically spelled triples from different sources would change the answer.
RDF permits both a description and a statement about an unasserted triple.
See [RDF 1.2 Concepts](https://www.w3.org/TR/rdf12-concepts/#section-triple-terms)
and the [W3C dataset note](https://www.w3.org/TR/rdf11-datasets/).

For data entry, see [Importing sources without merging them](rdf-datasets.md).

## Queries you can try

Run this update in a disposable Garden. The prefixes name two independent graphs.
This example intentionally includes both common representations.

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX ex: <urn:example:>
PREFIX prov: <http://www.w3.org/ns/prov#>
INSERT DATA {
  GRAPH ex:letter {
    ex:account a rdf:Statement ;
      rdf:subject ex:editor ; rdf:predicate ex:credits ; rdf:object ex:poet .
    ex:margin rdf:reifies <<( ex:editor ex:credits ex:poet )>> ;
      prov:wasDerivedFrom ex:proof, ex:typescript .
  }
  GRAPH ex:print { ex:editor ex:credits ex:poet }
}
```

Each query returns **one** description. Add the triple on the commented line
to require an assertion in that very graph. Both queries then return **zero** rows.

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
SELECT ?g ?r ?s ?p ?o WHERE {
  GRAPH ?g {
    ?r a rdf:Statement ; rdf:subject ?s ; rdf:predicate ?p ; rdf:object ?o .
    # ?s ?p ?o .
  }
}
```

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
SELECT ?g ?r ?s ?p ?o WHERE {
  GRAPH ?g {
    ?r rdf:reifies <<( ?s ?p ?o )>> .
    # ?s ?p ?o .
  }
}
```

To find the other witnesses, ask which graphs carry the asserted triple.

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
SELECT ?r ?reportedIn ?assertedIn WHERE {
  GRAPH ?reportedIn { ?r rdf:reifies <<( ?s ?p ?o )>> }
  GRAPH ?assertedIn { ?s ?p ?o }
}
```

The row is `ex:margin`, `ex:letter`, `ex:print`. Graph membership tells us
where to look. It supplies no guarantee of authorship or truth.

Which sources does the marginal note cite for that attribution?

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX prov: <http://www.w3.org/ns/prov#>
SELECT ?r ?source ?reportedIn ?assertedIn WHERE {
  GRAPH ?reportedIn {
    ?r rdf:reifies <<( ?s ?p ?o )>> ; prov:wasDerivedFrom ?source .
  }
  GRAPH ?assertedIn { ?s ?p ?o }
}
```

Both sources refer to the same assertion in print. Removing `?source`
from SELECT gives two identical rows. Removing the citation pattern
instead gives a single row. A citation made in a different graph about
`ex:margin` contributes to neither answer.

To compare editions in a notebook, see [Reading a Garden from an RDF client](sparql-read-protocol.md).
Use the [dataset merge](sparql-read-protocol.md#merging-sources) when both
sources should instead contribute to one graph.

## A page request

1. The existing [admission path](sparql-admission-and-cancellation.md) checks the
   caller, selects the graph, enforces limits and holds the lifecycle lease. A
   visitor with any hidden graphs goes through the masked evaluator. With
   identical visibility, the visitor can continue an owner's cursor and vice
   versa. The visitor replays the same ordered scan from the start, under
   the visitor's own limits. Neither files nor bookmarks have a public lookup
   or insertion path.
2. Read the store's incarnation and generation, RocksDB sequence number and
   visible external-file ingest counter. A disjoint SST ingest can change the
   database without moving the ordinary sequence number. Include the caller's
   visibility class in the revision. Check a continuation before and after the
   read. A write can force a restart. The server releases the database
   snapshot and its iterator after each request.
3. For admitted full-view reads the [planner](../src-tauri/crates/garden-engine/src/rdf_pages/plan.rs)
   parses the SPARQL algebra. The 16 KiB query and 4 KiB graph-ID bounds limit
   eligibility. Other requests keep the evaluator, its row ceiling and warnings.
   The cache key includes the exact query, graph ID, revision, logical offset
   and requested row ceiling. Lookup can miss at any time.
4. A range read chooses the cyclic permutation with every bound term first.
   For a fixed named graph these are GSPO, GPOS and GOSP. With a free graph
   variable they are SPOG, POSG and OSPG, or GSPO for a completely free scan.
   All six are existing named-graph indexes. The default graph lives separately.
   No index build, migration, materialized assertion or write record is needed.
5. A bookmark remembers the graph ordinal, the last completely consumed index
   key and how many answers of the next group have been consumed. Seek to
   `last_key ++ [0]`. Preserve the original prefix upper bound, carrying past
   trailing FF bytes. For a join, replay only the partial group. Repeated
   entries in `VALUES` repeat the range. Neither a page split nor a missing graph
   eliminates duplicates.
6. Return the usual result, warnings and signed logical cursor. A miss on a
   bookmark, an oversized key or a different row ceiling can cost a replay to
   the logical offset. An incompatible cursor must be rejected. A restart loses
   the process key. Begin again at the first page after a restart or stale cursor.

The range path accepts a nonempty selection of the independent variables of
one named triple pattern. Two matches can project to identical rows. Both survive. Constants can be IRIs. Up to 1,024 graph IRI bindings
are eligible. It also recognizes these joins, fully within one snapshot.

- A classical star on the three RDF reification properties, optionally typed
  `rdf:Statement`, optionally requiring the assertion. The object of
  `rdf:predicate` may be a variable or an IRI. Probe the subject and object
  ranges for that record and graph. Preserve the SPARQL product even for
  multiple values. The reader can flag an ambiguous record separately.
  In local mode a wide first page may switch from point probes to a
  temporary table of the two properties after 64 candidate anchors.
  This requires a single scan range, a variable object and at least
  1,024 requested rows. Read the predicate ranges in storage order.
  Keep lists keyed by graph and record, including multiple values. Stop
  at four times the requested page width, at most 16,384 field values,
  8,192 records, 1,024 graphs and 2 MiB of term text. If any bound would
  be exceeded, discard the table and keep probing. A partial table cannot
  answer a negative lookup. Resumption can use point probes at the same
  bookmark even when the earlier page switched strategies.
- A triple term in object position with a variable subject and object and a
  variable or fixed predicate. An additional identical triple pattern requests
  the assertion. The engine also accepts this pattern ahead of the description.
- One additional fixed property of the same report in the same graph.
  The object's variable must be fresh. This works for both forms above.
  For example, a [PROV derivation](https://www.w3.org/TR/prov-o/#wasDerivedFrom)
  can have several values, including values absent in a different edition.
  Probe the exact graph, subject and predicate in GSPO and stream one product
  per object. A bookmark may fall between or inside those products.
- The described triple in a second GRAPH with a fresh name variable, as in
  the example above. For each report, scan the subject, predicate and object
  prefix in SPOG to bind the final graph component. The result includes
  the reporting graph itself if it asserts the triple. It excludes the unnamed
  default graph. A join can start with either clause. A page can end partway
  through one report's witnesses. [The join model](../proofs/rdf/Witness.lean)
  preserves the result sequence and multiplicity. [The page model](../proofs/rdf/GraphPage.lean)
  handles interruptions within groups.

An assertion can also have a *fixed* graph or use the very variable
bound by a report's citation. In the latter case the report's own row
selects the witness graph. A fact asserted in an unrelated source cannot
satisfy the join. Try the query below with two reports of one statement.
Make both cite a third source, then remove the assertion there. A search
for the statement anywhere can still succeed while this one returns zero.

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX prov: <http://www.w3.org/ns/prov#>
SELECT ?report ?source ?object WHERE {
  GRAPH ?edition {
    ?report rdf:subject ?subject ; rdf:predicate ?property ;
            rdf:object ?object ; prov:wasDerivedFrom ?source .
  }
  GRAPH ?source { ?subject ?property ?object }
}
```

A `FROM NAMED` list without any default sources can further restrict the
scan. Intersect the requested names with the list once. Retain every VALUES
occurrence in its original order. Restrict the graph of a matching assertion
independently. A blank graph name can appear on an unrestricted scan but
cannot equal one of the IRIs in a `FROM NAMED` clause.

For an unordered outer OFFSET and LIMIT, apply both after the joins.
`OFFSET 20 LIMIT 6` with four-row pages returns positions 21–24 and
25–26 of that run. The saved position has already consumed the first 20.
A cold replay skips them exactly once. The second response ends at the
query limit even if the same report has more witnesses. For a particular
ordering choose ORDER BY and the standard evaluator.

Repeated variables, extra joins, unbound projections and expressions keep the evaluator.
Only a complete answer at offset zero may be reused from that path, for the
selected named basic patterns and [count inventories](../src-tauri/crates/garden-engine/src/rdf_pages/counts.rs).
These include Explorer's capped homepage facets. A bounded sample is
still a sample. Volatile functions, `SERVICE`, protocol overrides, arbitrary
expressions and partial general answers never enter the local page files.

## Counting reports and witnesses

The letter describes one credit that appears in print. Add a second printing
of that credit and the result acquires a second row. Add a second description
to the letter and the count in *each* row doubles.

```sparql
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
SELECT ?report ?source (COUNT(*) AS ?matches) WHERE {
  GRAPH ?report { ?r rdf:reifies <<( ?s ?p ?o )>> }
  GRAPH ?source { ?s ?p ?o }
}
GROUP BY ?report ?source
ORDER BY ?report ?source
```

[Counting](../src-tauri/crates/garden-engine/src/rdf_pages/tally.rs)
accepts a single COUNT(*) or COUNT of a proven bound variable. It can
group by the reporting graph, the asserting graph, both or neither.
On a simple scan the reader counts index hits by encoded graph name.
A duplicate name in VALUES multiplies the contribution of its range.
Only the distinct output names need decoding. For reification, the same
join as for a page visits every solution, including all objects of a
multi-valued record. Replacing the inner group with its complete table
leaves aliasing, ordering and slicing to the evaluator. The implicit
group includes zero even on empty input. An explicit grouping produces
no row for a name that did not occur.

One snapshot supplies every row. A graph-dependent outer expression,
a masked view, a dataset clause, a DISTINCT count or an unsupported
pattern keeps the ordinary evaluator. A blank group key or more than
8,192 groups or 4 MiB of distinct key text discards the attempt and
restarts with the evaluator. Cancellation or a storage error aborts
the read. The [sparopt change](../src-tauri/vendor/sparopt/NOTICE-MODIFIED.md)
preserves implicit aggregates even when the optimizer knows that their
input is empty.

## Memory, files and sleep

| Resource | Bound and lifetime |
|---|---|
| Dictionary | One read. After twelve lookups, up to 256 slots for strings up to 256 bytes. Compare the whole identifier on a hit. Never cache absence or an error. |
| Positions | 128 in process memory. Retain at most four nested triple terms in an encoded location. |
| Page files | At most 16 anonymous temporary files of 1 MiB each per process. A writer and a reader still holding a retired file both count against the descriptor bound. |
| Frames | Up to eight independently compressed and checked frames per file. One graph, query, revision and row ceiling per file. Logical offsets select frames, independently of insertion order. |
| Serialization | At most 8 MiB of raw JSON per frame before zstd. Skip answers below 128 rows except for eligible counts. Scratch buffers are per active reader or writer. |
| Eviction | Reuse a matching file with space. Prefer a stale file on the same graph when full. Protect at most eight recent join and count files from a scan. Choose the least recently used eligible file. |

The file index lends a writer exclusive append rights by removing its entry.
An older reader can finish from a verified prefix. No I/O holds the index lock.
There is no disk lookup by caller-supplied path. A bad length, failed integrity
check, I/O failure or lack of file permits leaves the authoritative engine
available. Files live outside the graph. They never enter the journal, backup
or [checkpoint](object-plane.md). The first read pays for compression and can
cost more than a direct seek. Cache reuse only helps while the process lives.
[Cloudflare discards the container disk at sleep](https://developers.cloudflare.com/containers/faq/#is-disk-persistent-what-happens-to-my-disk-when-my-container-sleeps).
For cold reads see [partial packs](object-plane.md#partial-packs).

For an A/B test set `GARDEN_RDF_PAGES` before starting the process. The
default uses positions and temporary files. `seek` skips the files. `off`
bypasses both. All modes retain the dictionary, parser, dataset scope and
revision checks. Compare a separate release binary to isolate those changes.
Changing modes within a cursor chain is intentionally unsupported.

## Read a set of named graphs together

A room can change between two requests. If a message and its index live
in different named graphs, four independent dumps can describe a state
that never existed. The MCP `rdf_dump` extension reads related IRI graphs
from one RocksDB snapshot. Ordinary single dumps keep their existing wire
format. A client can send the following arguments.

```json
{
  "graphId": "study",
  "format": "application/n-triples",
  "sourceGraphIri": "urn:early",
  "alsoGraphIris": ["urn:late", "urn:annotations"]
}
```

* The grouped reply has `mediaType`, `graphSetTag` and an ordered `graphs`
  array. Each member has `sourceGraphIri`, `tripleCount` and `data`. The
  count covers only that member. Two sources that agree on one triple
  each get a row. A missing name and a declared empty graph both yield
  an empty string. Query graph membership separately if it matters.
* Select one to sixteen distinct absolute IRIs, up to 4,096 bytes each.
  Use an empty additional list to opt in for one name. The first IRI is
  mandatory so an older engine sees a bounded selection. Its `data`
  reply only answers the first question. In particular it proves nothing
  about any of the other names.
* The eight MiB budget counts N-Triples over the whole request. A
  `splitRequired` response carries no rows. It also covers a backend
  without ordered snapshot ranges. Individual retries preserve the
  old interface and lose the common-snapshot guarantee. Consumers that
  require atomicity should narrow the selection or keep their old view.
  A permission or decoding error cannot trigger an implicit split.
* A caller holding the complete answer can send the same selection and
  `ifGraphSetTag`. Only reuse those bytes when the response says
  `unchanged` and echoes the same tag. An update to any member invalidates
  that answer. An edit outside the selection can leave the tag intact.
  Do not compare blank node names from unrelated requests or datasets.

The tag covers the workspace id and each ordered IRI and exact payload,
all length framed. A process holds up to 32 validators with at most
4,096 bytes of key material each. No statements or store handles stay in
this table. An entry requires equal revisions on both sides of the read.
Reuse checks the store incarnation, write generations, storage sequence,
ingest count and exact selection again. An eviction costs another scan.
After a restart only fresh authorized content can establish equality.
The validator confers no permission and cannot open a workspace.

[GraphSet.lean](../proofs/rdf/GraphSet.lean) models ordered selection,
aggregate bounds, revalidation and separation across writes, ingests and
reopens. It assumes an exact content identifier, stable read snapshots
and faithful revisions. It does not verify a digest algorithm, parser,
serializer, browser, or the storage engine.

## Query and update scope

[Graph normalization](../src-tauri/crates/garden-engine/src/named_graph_algebra.rs)
applies the [SPARQL graph evaluation rule](https://www.w3.org/TR/sparql11-query/#defn_evalGraph)
before the evaluator distributes a graph name over its patterns.

- Each graph IRI occurs once in each role in a query dataset. The VALUES
  table, including a list of graph IRIs with repetitions, retains every row.
- For an inner group independent of the active graph, join its answers with
  the visible names. A missing or masked fixed graph contributes no solution.
- A pair of basic patterns needs care when only the optional side binds
  the outer graph variable. Test compatibility after the optional match.
  A conflicting value discards the solution. The match cannot become a miss.
  Conversely, a MINUS with disjoint variable domains removes nothing.
- A SELECT over a local basic pattern with simple filters, variable ordering,
  counts, projection, DISTINCT, OFFSET and LIMIT can require a separate
  evaluation for each graph. A fresh variable carries the name through
  the projection. An internal [lateral join](https://jena.apache.org/documentation/query/lateral-join.html)
  keeps the slice or count local to one name. A visible graph without a
  matching triple still yields a COUNT of zero. Try the example below.
- A zero-step path with a fixed IRI can reach that IRI in an empty graph.
  For a default-graph path or a single such path inside GRAPH, include the
  identity answer once. Even a cycle or a self-loop cannot add another.
  Two variable endpoints still range over actual graph nodes.

```sparql
PREFIX ex: <urn:example:>
SELECT ?g ?n WHERE {
  VALUES ?g { ex:letter ex:print }
  GRAPH ?g {
    SELECT (COUNT(*) AS ?n) WHERE { ?who ex:credits ?whom }
  }
}
ORDER BY ?g
```

On the two-source example at the top, the letter graph returns zero and
the print graph returns one. Move the count outside GRAPH and the letter
can disappear before grouping. This distinction matters for a catalogue
of sources that have been checked and yielded no evidence.

Other shapes continue through the evaluator. In particular the per-graph
subquery rule doesn't cover arbitrary paths, nested service calls or every
aggregate. The parser changes and their scope are recorded
[beside spargebra](../src-tauri/vendor/spargebra/NOTICE-MODIFIED.md).

[User updates](../src-tauri/crates/garden-engine/src/rdf_update_targets.rs)
check the existing authority rules and resolve prefixes and base IRIs before
checking actual target graphs. The very same parsed update is executed. A
single graphless INSERT DATA or DELETE DATA goes to the user's RDF layer.
An explicit name on a quad, a mixed operation or a multi-operation request
keeps its destinations. Internal projection materializers retain their
separate authority.

## Reproduction

Run from the repository root. Buildbox serializes the builds. For a
release run `scripts/buildbox gate` after the focused tests. The benchmark
starts only loopback children with random credentials and private, temporary
profiles. Supply the executable paths printed by the corresponding buildbox
runs. Preserve the older executable outside the shared build directory.

```sh
scripts/buildbox test -p garden-engine rdf_pages:: -- --test-threads=1
scripts/buildbox test -p garden-store durable_plane::object:: -- --test-threads=2
scripts/check-sparql-admission.sh
scripts/buildbox build --release
python3 scripts/bench-rdf-pages.py "$NEW" --reference "$OLD" \
  --preload --records 4096 --graphs 32 --page 2500 --check-lifecycle
python3 scripts/bench-rdf-pages.py "$NEW" --reference "$OLD" \
  --preload --records 4096 --graphs 32 --page 2500 --check-lifecycle --embedded
python3 scripts/bench-rdf-pages.py "$NEW" --records 4096 --graphs 32 \
  --preload --modes seek,local --queries catalog,layers,facets,star,typedVerified,verified,page
```

Each report points to a source. Three out of four have a matching assertion in
the same graph. The benchmark follows actual HTTP cursors, hashes sorted rows
with multiplicity, checks variable order and row counts, and records latency
per page and process CPU time. The first catalogue read can include store open
and seed verification. Treat it separately from repeated requests. Set
`--restart` to repeat the run in another process. The app's own catalogue can
gain system graphs on a reopen, so it is measured separately from result
equality on the generated graphs.

### Independent results

Use [the W3C test repository](https://github.com/w3c/rdf-tests/tree/dfc065739624865bf58f1aa608bfdbc8b0850345/sparql)
at the pinned revision. This is a selected set of GRAPH, VALUES and triple
term result tests plus a separate grammar check. The checkout must be clean
in those directories. Use a new path for the results file.

```sh
git clone https://github.com/w3c/rdf-tests.git "$SUITE"
git -C "$SUITE" checkout --detach dfc065739624865bf58f1aa608bfdbc8b0850345
uv run scripts/w3c-rdf-pages.py "$SUITE" --syntax --results "$RESULTS"
```

The [driver](../scripts/w3c-rdf-pages.py) compares published results to
unmodified PyOxigraph and the adapted Rust engine with the page path enabled
and disabled. It checks variables, unbound entries, multiplicity, ordered
sequences where applicable and blank-node identity across the result, including
inside triple terms. The grammar fixtures in this script only exercise
parsing. A divergence from a published answer or syntax expectation
makes the strict run fail. Add `--extended` for 340 result cases or
`--expressions` for 601, including filters and expressions. The driver
honors the manifest's lax cardinality on REDUCED results and explicit
ordering indices on result-set graphs. Inspect the per-case report. An implementation
can agree with its own fallback and still have the wrong answer.

### Testing changes to a dataset

```sh
uv run scripts/check-sparql-updates.py "$SUITE" --results /tmp/garden-updates.json
```

The separate [update checker](../scripts/check-sparql-updates.py) reads
the add, basic-update, clear, copy, delete, delete-data, delete-insert,
delete-where, drop, move and update-silent directories from the pinned
SPARQL 1.1 suite. It excludes the two remote LOAD requests. In each
case it compares every quad up to dataset-wide blank-node renaming and
the graph names, including empty graphs. CLEAR preserves a graph name.
DROP removes it. A fresh on-disk store must give the same answer when
closed and reopened.

Read the five columns separately. **upstream** and **upstream_disk**
are unmodified PyOxigraph in memory and on disk. **engine** executes the parsed update in an isolated
fixture. **strict** compares Garden's actual destination and authority
decisions with the W3C answer. **contract** additionally requires the
specified refusals and user-layer routing, checks the state after a
refusal and checks unchanged behavior everywhere else. A refused write
cannot earn a strict pass. A routed write can coincide with the W3C
answer by leaving an absent triple absent. None of these exercises a
network update endpoint.

### What passed on 20 December 2026

The focused run matched all 21 GRAPH and 30 VALUES answers and 37 of 38
triple-term answers. All 535 parser expectations matched. In `op-2` both
numeric literals came back as `123`, with the expected decimal and double
types, instead of the lexical forms `123.0` and `123e0`. This matters to
`STR` and term identity. [Oxigraph documents value normalization](https://github.com/oxigraph/oxigraph/wiki/SPARQL).
Do not infer the original spelling of a number from a stored value.
`--check-regressions --syntax` accepts only this specific existing difference
from the focused suite. It leaves the strict counts unchanged.

With `--extended --syntax`, 324 of 340 published answers matched in each
engine mode. Unmodified PyOxigraph 0.5.9 matched 303. Both modes retained
every control match. The 16 differences comprise the numeric case above,
four DISTINCT suite cases, one OPTIONAL filter, nine aggregate cases and
one grouping case. The extended run matched all 547 grammar expectations.
It exits unsuccessfully until every published answer matches. These are
selected manifests, not a SPARQL conformance certificate.

Adding `--expressions --syntax` gives 561 of 601 strict result matches
and 547 of 547 grammar checks. On the same cases the PyOxigraph control
matched 539 results. With and without the local accelerator, all 601
pass/fail decisions agreed. A failed strict result remains a failure even
when a typed value is numerically equal. Distinguish spelling loss on
insertion, evaluation, and serialization. Equality of pass counts alone
would not test containment of the control matches.

The independent update comparison opened, changed and reopened 92 disk
datasets. The engine matched 92. With Garden's routing and permissions
applied, 84 matched strictly and 92 followed the product contract.

### Measurements during development

These wall times in milliseconds come from one Intel Mac running concurrent
builds. Each cell shows the first run and one repeat on the same dataset.
The earlier binary predates these changes. The comparison build had the
new dictionary, index scans and files, before later query algebra fixes.
Use the commands above to measure the current tree on the intended host.

| 4,096 reports in 32 graphs, pages of 2,500 | Earlier binary | Files and seeks off | Seek | Local files and seek |
|---|---:|---:|---:|---:|
| All 27,648 quads, classic | 12,320 / 14,888 | 5,119 / 5,118 | 944 / 804 | 1,134 / 306 |
| Classic typed records with a local assertion, 3,072 rows | 2,866 / 3,416 | 2,966 / 2,048 | 1,111 / 1,038 | 1,222 / 54 |
| All 15,360 quads, triple terms | 4,219 / 4,532 | 3,129 / 3,196 | 674 / 530 | 1,042 / 165 |
| Single record, classic | 4 / 5 | 4 / 4 | 7 / 3 | 4 / 4 |

All four paths agreed on column order, row counts and sorted row digests.
Making files costs time on first use. A separate restart run took 1,219 ms
for all twelve classic pages on the new build and 14,367 ms on the earlier
one. The second pass with a new cache took 353 ms. No cursor or temporary
file from the previous process was needed. These figures exclude network
latency and a hosted cell's wake and replay.

### Proof boundary

Use Lean 4.34.1 with its standard library, or set `LEAN` to that executable.
Run `scripts/check-rdf-page-models`. The checker treats warnings and incomplete
proofs as failures and prints axiom dependencies.

| Model in [proofs/rdf](../proofs/rdf) | What is proved |
|---|---|
| Pattern | Each choice of bound positions yields exactly the required prefix predicate. Projection preserves the number and positions of rows. |
| GraphPage | Strict seek, upper bound with carry, full suffix, graph multiplicity, contiguous page splits and partial-group resume. |
| Statement | Product cardinality, typed and untyped descriptions, embedded terms, assertion checks and independence from other graphs. |
| GraphScope | Late name binding for independent groups, OPTIONAL, scalar filters, sorted slices, source membership, marker counts and empty DISTINCT counts. Disjoint MINUS and identity paths with visible graphs. |
| OptionalScope | Preserving the immediate conditions of an OPTIONAL group is equivalent to simplifying after translation. Printing braces around local filters preserves the resulting bag. |
| GraphRouting | Routing is idempotent, preserves triples and mixed destinations, and checks the resulting names. |
| PageCache | Under arbitrary retirement, replay and replacement a hit gives the answer for that key. Public requests miss. |
| AnswerBlocks | With a streaming serializer, cutting each completed block out of one local result preserves the header and rows. Counting after overflow preserves late errors. |
| PageFile | A successful append yields the new frame and preserves every earlier valid slice. Permit bounds imply a byte bound. The replacement policy always has an eligible victim and chooses the oldest one. |
| Witness | An exact SPOG range preserves which named graphs assert each reported triple, including multiplicity under projection. |
| Attribution | One fresh variable joined on the same graph, report and property preserves the projected bag when the inner loops swap. Multiplicity is a product. |
| DatasetLoad | Per-term round trips distribute across the preflight batches. One forbidden destination or changed parsed literal rejects the entire input. |
| NamedClear | Draining positive-width batches terminates and removes every selected quad while preserving empty graph names. The size of the catalogue cannot measure progress. |
| NamedSlice | Both sides of the join respect the graph set. The user slice and page offsets compose on a cold scan and after resume. A next page exists exactly when both the source and the slice have another row. |
| Tally | Group counts agree with selecting matching solutions. Repeated input ranges retain multiplicity and an empty implicit group has count zero. |
| Merge | Contributing sources cover every earlier ground match. Bounded witnesses preserve duplicate checks across scans. Source-qualified blank names preserve identity locally and separate distinct sources. |
| Parts | Switching from probes to complete per-graph field lists preserves ordering and pages, including orphaned records. |
| Citation | The witness probe uses the citation from the same row. An assertion in an uncited graph cannot affect the answer. |
| CellIdle | In-flight reads block sleep. Verified foreground work advances the clock. Refusals and quiet polls leave it alone. |
| ProjectionDrain | A stopped plane can defer an unqueued projection without acknowledging it. Replaying the durable suffix and projecting the recovered room preserves the derived result. |
| StringFilter | The string representation selected by byte length preserves the effective boolean value of empty and nonempty strings. |
| Protocol | Selection of a representation and an all-or-nothing response under size bounds. |
| HostedRead | The two admission decisions compose under the model's credential, lease and routing assumptions. |
| PackRanges | Joining touching intervals preserves the union of bytes, covers each member, never increases requested length and yields correct relative offsets. |

The models assume an injective, prefix-free encoding of index terms, RocksDB's
snapshot and byte-order contracts, a fresh revision when the view changes,
a faithful reference evaluator, and successful verification of stored bytes.
They do not certify the Rust compiler, the FFI, filesystem, term encoders,
general SPARQL evaluation, access policy or transport. Differential tests cover
all 16 combinations of fixed index positions, continuation after eviction,
split joins and duplicate graph bindings. Other tests compare the replacement
rule on all 65,536 priority masks, damage a selected frame, check SST ingestion,
and exercise partial checkpoint reads with short, corrupt and missing data.

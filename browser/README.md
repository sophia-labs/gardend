# Gardend in a browser worker

A read-only RDF component for a static site or offline reader. It links
the local Oxigraph, Spargebra and Sparopt sources, the engine's
[active graph algebra](../src-tauri/crates/garden-engine/src/named_graph_algebra.rs)
and its default dataset merge. It has an independent Cargo workspace and
lockfile. Server features such as RocksDB, HTTP, embeddings, document
sessions and the hosted graph journal have no part in this module.

From the root of this repository, with the wasm32-unknown-unknown target,
Python 3.11+ and wasm-bindgen-cli 0.2.118 installed, run

```sh
scripts/buildbox browser test
output=$(scripts/buildbox browser)
python3 -B browser/check.py "$output"
```

The build prints a local directory containing the JS module, WASM,
TypeScript declarations and a notice file. The browser build remaps Rust
source paths, then checks the output for the build home and cache root. The check loads the generated
module with Node 22.18+ and imports generated TriG datasets. It checks the
actual read path, including independent named-graph and citation oracles
shared with the native comparison. It makes no requests. Keep the
notices with the files. The browser code follows the repository license.

## Boundary

1. Use a dedicated, terminable Web Worker per index. Call the generated
   default initializer. Pass file text and a media type to `parse`. Decode
   the returned JSON once. The dictionary stores RDF terms as compact
   tagged arrays. Graphs hold the original name and an exact statement
   count. An empty name denotes the default graph. A row holds subject,
   predicate, object and graph indices. Duplicate statements in one graph
   collapse. Copies in different graphs remain separate.
2. Keep that parsed dictionary as evidence. A numeric index can change
   typed literal spellings. Send short N-Triples batches with synthetic
   subjects such as `<urn:t:7>` to `forms` to recover the corresponding
   indexed object. Compare source and index, including nested terms.
   When combining files, give their blank labels disjoint scopes first.
3. Create `new Index(nquads)` once for queries. Check its `size` against
   the original statement count. If two spellings collapsed, keep the
   original file available and refuse to treat this index as the file.
   `index.query(text)` returns SPARQL Results JSON for SELECT or ASK.
   There is no HTTP transport. No local result is a receipt of publication
   to a shared graph. Release with `index.free()` or end the worker.
4. In an interactive view use `const pages = index.pages(text)` once.
   `pages.total` is the SELECT row count or undefined for ASK. `pages.page(i)`
   returns an independent SPARQL Results JSON document, numbered from zero
   in blocks of 100 rows. `pages.length` is the number available. The same
   generated identifiers and order survive a jump back. Free the handle
   before evaluating the next query or terminate the worker. Only one page
   needs to cross into JavaScript at a time.
5. The reader accepts N-Triples, N-Quads, Turtle and TriG up to 16,000,000
   bytes and 120,000 unique statements. The expanded index input limit is
   128 MiB, form probes accept at most 512 rows and queries 1 MiB. `query`
   returns the whole answer up to 16 MiB of serialized JSON or fails.
6. `pages` allows up to 16 MiB of retained payload, 64 MiB expanded and
   16,384 blocks. Each block must fit in the 16 MiB scratch buffer. The
   first page stays plain. After 4 MiB of cumulative output, keep the
   shorter of each plain block and its independent DEFLATE encoding.
   Decoding one block is bounded by its original length. No file, second
   evaluation or externally supplied compressed material is involved.
   On overflow finish the evaluation and offer page one with the exact
   count. Expose that limit to the reader. If page one itself does not fit
   or any later row fails, fail the operation. These limits exclude type
   metadata, temporary allocations and query intermediates. The host
   supplies timeout, cancellation and replacement on worker failure.

The native read service, its limits, W3C checks and remaining semantic
differences are described in [RDF pages](../docs/rdf-pages.md) and
[SPARQL reads](../docs/sparql-read-protocol.md).

## Measuring a page turn

Run `node --expose-gc browser/bench-pages.mjs "$output"`. It uses the
same WASM index to compare a single large result sent to JS with a paged
result kept in WASM, in both orders. Times exclude initial indexing and
DOM work. Heap deltas sampled before and after first-page delivery include
garbage awaiting collection. They do not measure peak memory. The ordinary
JS path keeps results up to 4,194,304 UTF-16 units. The larger example
exercises turns only on the paged path. [The model](../proofs/rdf/AnswerBlocks.lean)
states the assumptions on serializer output and the byte cuts.

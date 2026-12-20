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
4. The reader accepts N-Triples, N-Quads, Turtle and TriG up to 16,000,000
   bytes and 120,000 unique statements. The expanded index input limit is
   128 MiB, form probes accept at most 512 rows, queries 1 MiB and answers
   16 MiB. The result is returned whole or the operation fails. Limits on
   bytes do not bound every possible intermediate. The host supplies
   timeout, cancellation and replacement on worker failure.

The native read service, its limits, W3C checks and remaining semantic
differences are described in [RDF pages](../docs/rdf-pages.md) and
[SPARQL reads](../docs/sparql-read-protocol.md).

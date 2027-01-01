# Modified copy of Oxigraph 0.5.9

This directory is Oxigraph 0.5.9 as published on crates.io (commit b46f93e in this repository), licensed MIT OR
Apache-2.0 by the Oxigraph developers (`LICENSE-MIT`, `LICENSE-APACHE`, fetched from the upstream `v0.5.9` tag).

The gardend project modified these files (commit e57a6d9 and later), to let gardend journal every batch the store commits
before a write is confirmed ("the write tap", `docs/rdf-journal.md`):

- `src/storage/mod.rs`
- `src/storage/rocksdb.rs`
- `src/storage/rocksdb_wrapper.rs`
- `src/store.rs`

The changes add `store::{WriteTapEvent, WriteTapSink}` and `Store::{set_write_tap, apply_batch, write_counter, ingest_epoch}`.

Gardend subsequently extended these four files for named-graph snapshot reads, strict keyset
continuations, prefix upper bounds and a revision that covers physical commits and external file
ingests. It changed two further files to reuse short dictionary strings within a single read.

- `src/storage/numeric_encoder.rs`
- `src/sparql/dataset.rs`

`Store::graph_quads` in `src/store.rs` checks graph existence and opens its iterator on a single
snapshot for read-only Graph Store HTTP requests.

See `docs/rdf-pages.md` for the supported shapes, checks and limits. These changes introduce
no new column families, file formats or write records. The package is resolved through
`[patch.crates-io]` in `src-tauri/Cargo.toml`.

Garden also modifies `src/sparql/mod.rs`, `src/sparql/dataset.rs` and adds
`src/sparql/default_merge.rs` to implement a query-local RDF merge for a read
with multiple default sources. It uses the existing indexes in one snapshot
and separate, transient blank-node scopes. It changes no stored byte.

The named-graph snapshot in src/store.rs can yield just the graph
identifier for each match in an existing range. A count can resolve the
name once per group without decoding every other term in the dictionary.

In `src/storage/rocksdb.rs` the write-only CLEAR ALL now preserves the
graph-name column family. A readable CLEAR NAMED drains GSPO batches,
because the list of graphs includes empty graphs and does not shrink
when they are cleared. DROP operations retain their existing behavior.
Storage format and the user update restrictions are unchanged.

In `src/sparql/dataset.rs` a dictionary-backed string now has effective
boolean value true. An empty string always fits inline. This matches the
[upstream evaluator](https://docs.rs/oxigraph/latest/src/oxigraph/sparql/dataset.rs.html)
and [SPARQL 1.1 §17.2.2](https://www.w3.org/TR/sparql11-query/#ebv).
No stored terms, keys or file formats change.

In `src/sparql/default_merge.rs`, remember up to two contributing
sources per pattern and up to 4,096 fixed-size IRI keys per query
to avoid unnecessary index probes. The same store snapshot backs
the scans and the fallback probes. No index or dictionary changes.

With lexical-memory enabled and RocksDB disabled, the reader uses
inline values only when decoding reproduces the RDF term. Other
spellings and subtypes use typed dictionary keys. The fast effective
boolean value test still interprets the value of a stored typed term.
See src/storage/numeric_encoder.rs and src/sparql/dataset.rs. Existing
persistent databases keep their encoding.

In `src/store.rs`, `src/storage/mod.rs`, `src/storage/rocksdb.rs` and
`src/storage/rocksdb_wrapper.rs`, live RocksDB stores reuse exact counts
by sequence and external ingest epoch. Small transactions can carry a
known count forward by checking canonical keys and the exact physical
batch size. Snapshot reads, index encodings and disk formats are unchanged.

In `src/storage/rocksdb.rs`, SST construction reuses the ordinary quad
encoders, collects the keys for one index in a byte buffer and sorts
their ranges. The loader reserves space according to the actual split
of default and named graphs. In `src/store.rs`, exports use the same
bounded snapshot-local read dictionary as named graph scans.

In `src/store.rs`, named graph scans can separate range positions from
dictionary decoding for plain offsets. In `src/storage/numeric_encoder.rs`,
`src/sparql/mod.rs` and `src/sparql/dataset.rs`, large ordered SELECT
queries use a larger snapshot-local read dictionary for repeated sort keys.
No SPARQL comparison or ordering rule changes.

In `src/storage/rocksdb.rs`, write-only transactions avoid repeating
identical dictionary and graph-name puts within one large batch. The
bounded table is local to the transaction and compares full keys and
values. The existing tap receives the actual resulting batch.

In `src/store.rs`, `resource_counts` counts distinct resources and visible
quads from one snapshot. Only graph names need dictionary decoding. The
caller supplies the named graph selection and cancellation token.

In `src/sparql/dataset.rs`, `src/sparql/mod.rs` and
`src/sparql/default_merge.rs`, large explicit named datasets defer the
opening of each index range until iteration reaches that graph.

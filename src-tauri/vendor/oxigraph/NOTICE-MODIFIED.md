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

See `docs/rdf-pages.md` for the supported shapes, checks and limits. These changes introduce
no new column families, file formats or write records. The package is resolved through
`[patch.crates-io]` in `src-tauri/Cargo.toml`.

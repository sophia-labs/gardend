# Contributing to Garden

Garden is a local-first knowledge-graph engine from Sophia Labs, licensed
**source-available** under the [PolyForm Noncommercial License 1.0.0](LICENSE)
— not open source / OSS. The repo was extracted from the `mnemosyne-platform`
prototype on 2026-05-08.

**One repository.** This is the canonical repository for Garden: there is no
private mirror and no export step. The headless engine, the Tauri desktop shell and the
release pipeline live here, and the UI is the public
[Shrubbery](https://github.com/sophia-labs/shrubbery) pinned in
`shrubbery-ui.lock.json`. Nothing here needs an organization credential
(`docs/desktop-from-source.md`, `docs/release-process.md`).

Contributions most often target the **headless engine**: the
`gardend` engine (same Rust core, built with `--no-default-features
--features headless --example gardend`, no Tauri/webview dependency) and
`sophia-mcp`. See [`docs/headless-engine.md`](docs/headless-engine.md) for
the build/test contract — it needs zero organization credentials. See
[`docs/oss-readiness.md`](docs/oss-readiness.md) for the remaining gates
between today's state and a first public release of that boundary.

If your change only touches the desktop shell or its Shrubbery integration,
say so in the pull request.

## Scope

- Keep CRDT state authoritative. Do not add write paths that mutate manifests,
  RDF, search indexes, or workspace projections as independent sources of truth.
- Put behavior in service modules first, then expose it through Tauri, loopback
  REST, or MCP adapters.
- Prefer typed request/response structs and `AppResult<T>` service errors over
  loose `serde_json::Value` and `Result<T, String>` surfaces.
- Keep local execution local-native. Do not add hosted infrastructure shims just
  to mimic Redis, S3, workers, or cloud auth.
- Update docs and parity fixtures when public contracts, storage layout, scopes,
  or security behavior change.

## Run these locally before opening a PR

CI runs the same commands, so a green local run is a green PR. From the repository root:

```bash
cargo fmt --all --check --manifest-path src-tauri/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --lib
pnpm parity:openapi:check && pnpm parity:cell-boundary && pnpm parity:security   # if you touched routes, MCP tools, scopes, storage or security
```

The first Rust build is a cold compile of a large dependency tree (tens of minutes). Do not pay it twice: **`scripts/buildbox`**
turns your machine into a little build box. It keeps one warm cargo target for the Garden line you are working on (keyed by
the merge-base's `Cargo.lock` and your rustc), copies your working tree into a stable source directory without touching
unchanged files, and builds only what changed. Local only: your own cargo, nothing listens, nothing goes to a cloud.

```bash
scripts/buildbox gate                                  # fmt + check + the lib tests (CI's shape) + build: run this before a PR
GARDEND_BIN=$(scripts/buildbox build)                  # builds this worktree's gardend, prints the binary's path
scripts/buildbox test block_ops                        # a filter, or no argument for the whole battery
scripts/buildbox status                                # key, warm directory and size, lock
scripts/buildbox unit launchd                          # or systemd: keeps `buildbox serve` prebuilding origin/main in the background
```

[`docs/buildbox.md`](docs/buildbox.md) has the details.

Need a real gardend without building one? `scripts/fetch-gardend` downloads the prebuilt for your machine (linux x86_64,
macOS arm64 or x86_64), checks its sha256, and prints the path. Every commit on `main` has one on the
[`main-latest`](https://github.com/sophia-labs/gardend/releases/tag/main-latest) prerelease, named
`gardend-<sha>-<target>`. Shrubbery's `pnpm test:real` fetches it for you.

Tests that load an embedding model use fastembed, which keeps model files in `HF_HOME` when it is set, else in
`FASTEMBED_CACHE_DIR`, else in `.fastembed_cache` under the working directory. Point one of them at a directory you keep
between runs, so the model is fetched once. A few suites are order-dependent and
run isolated (on a Mac, 14 process-spawning tests do too); the exact commands are in [`docs/headless-engine.md`](docs/headless-engine.md) and in CI. The suites that
need operator data (`GARDEN_PRESERVATION_*`) are `#[ignore]`d; `-- --include-ignored` runs them if you have the data.

## Validation

### Public headless gate (no org credentials needed)

For changes scoped to the `src-tauri` engine, run the headless build/test
contract in [`docs/headless-engine.md`](docs/headless-engine.md):

```bash
cargo fmt --all --check --manifest-path src-tauri/Cargo.toml
cargo check --manifest-path src-tauri/Cargo.toml --no-default-features --features headless
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --lib
./src-tauri/build-gardend-headless.sh
```

This is the gate external contributors can run end to end.

### Desktop gate

The full native/desktop validation gate additionally builds and tests the
Shrubbery frontend, from the public checkout named in the lock:

```bash
pnpm frontend:build   # fetches the locked public Shrubbery and builds its bundle
cargo fmt --all --check --manifest-path src-tauri/Cargo.toml
RUSTFLAGS="-D warnings" cargo check --manifest-path src-tauri/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml --lib
pnpm parity:inventory
```

Live loopback parity checks require the native app to be running and are useful
for route, MCP, ingestion, and persistence behavior changes:

```bash
pnpm parity:loopback
pnpm parity:compare --include-mutations --include-mcp-fidelity --markdown
```

Do not broaden the native gate to repo-wide frontend `tsc --noEmit` until the
known generated-client and unrelated component debt is cleared.

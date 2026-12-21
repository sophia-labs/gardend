# Headless Engine — Public Build/Test Contract

This is the **public, credential-free** build/test contract for Garden's
headless engine, `gardend`. It is the supported public artifact (together
with [`sophia-mcp`](https://github.com/sophia-labs/sophia-mcp)) under
Garden's source-available boundary — see the note at the top of the repo
[`README.md`](../README.md).

Everything on this page needs **only** a Rust toolchain and this
repository's `src-tauri/` tree. It does **not** need:

- a Shrubbery frontend checkout,
- any organization credential,
- `pnpm` / Node, or
- the Tauri CLI.

Those are only needed for the internal desktop app (see
[`docs/release-process.md`](release-process.md) and the "internal desktop
gate" in [`CONTRIBUTING.md`](../CONTRIBUTING.md)) and are out of scope here.
The Shrubbery/frontend contract suite is not part of this contract; it lives in
the Shrubbery repository.

## What `gardend` is

`gardend` is the same Rust engine that powers the Garden desktop app —
loopback REST/MCP server, storage, CRDT queue, scheduler, Oxigraph RDF
store, semantic index — built with **no Tauri, no webview, no windowing, no
desktop plugins**. See [`headless-gardend.md`](headless-gardend.md) for the
full architecture (why it's a Cargo `[[example]]`, the `--no-default-features`
feature-flag mechanics, and how `sophia-mcp` spawns it). This page is the
narrower "how do I build, test, and run it" contract.

## Prerequisites

- **Rust 1.88+** (matching `src-tauri`'s declared MSRV; `Dockerfile.gardend`
  builds with `rust:1.95-bookworm`).
- A C toolchain (`clang`/`cmake` + `pkg-config`) for Oxigraph's RocksDB
  backend (`oxrocksdb-sys`). On Debian/Ubuntu:
  ```bash
  sudo apt-get install -y clang libclang-dev cmake pkg-config libssl-dev
  ```
  On macOS, Xcode Command Line Tools (`xcode-select --install`) provide
  `clang`; install `cmake` via Homebrew if you don't already have it.
- No Node/pnpm, no Tauri CLI, no GitHub token of any kind.

## Build

From the repo root:

```bash
cd src-tauri
cargo build --release --no-default-features --features headless --example gardend
```

Output: `src-tauri/target/release/examples/gardend`.

Convenience wrapper (same command):

```bash
./src-tauri/build-gardend-headless.sh          # release build
./src-tauri/build-gardend-headless.sh --check  # cargo check only, fast, no codegen
```

A fast compile-only check without the release build:

```bash
cargo check --manifest-path src-tauri/Cargo.toml --no-default-features --features headless
```

## Test

The headless feature set gates test suites the default desktop build never
compiles (Emporium reconcile, memory, SHACL evidence, etc.). This is the
public test contract in `.github/workflows/ci.yml`.

Main run:

```bash
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --workspace --exclude garden-ledger --lib -- \
  --skip crdt_engine::rooms::tests::real_state_bearing_delivery_does_not_dirty_the_graphs_oxigraph_store \
  --skip semantic_model_state \
  --skip cell_self_heal_tests \
  --skip host_dry_run_apply_and_replay_preserve_the_exact_site_route
```

The following cases depend on process-wide state. Run them in separate processes.

```bash
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --workspace --exclude garden-ledger --lib semantic_model_state -- --test-threads=1
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --workspace --exclude garden-ledger --lib crdt_engine::rooms::tests::real_state_bearing_delivery_does_not_dirty_the_graphs_oxigraph_store -- --exact --test-threads=1
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --workspace --exclude garden-ledger --lib graph_paths::cell_self_heal_tests::cell_self_heal_materializes_a_never_created_graph_on_first_query -- --exact --test-threads=1
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --workspace --exclude garden-ledger --lib emporium::site_projection_tests::headless::host_dry_run_apply_and_replay_preserve_the_exact_site_route -- --exact --test-threads=1
```

Then confirm the exact integration binary CI ships also builds:

```bash
cargo build --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --example gardend
```

**Known exclusions:**

- The `preservation_v2` and `owned_restore` suites that read `GARDEN_PRESERVATION_*`
  operator archives are `#[ignore]`d (44 tests); with the operator data,
  `cargo test … --lib -- --include-ignored preservation_v2 owned_restore` runs them.
- `crdt_engine::rooms::tests::real_state_bearing_delivery_does_not_dirty_the_graphs_oxigraph_store`
  compares two real snapshots. Other tests can write a completion or operation journal through
  the process-wide profile between the two flushes. Both CI and buildbox check that this test
  runs exactly once on its own.
- `semantic_model_state::tests::*` (9 tests) — order-dependent: a shared
  profile-env mutex gets poisoned by an unrelated panicking test when run
  in-process with the rest of the suite. Passes in isolation (above); run
  separately with `--test-threads=1`.
- `graph_paths::cell_self_heal_tests::cell_self_heal_materializes_a_never_created_graph_on_first_query`
  — order-dependent: a `OnceLock` gets latched by a co-scheduled test.
  Passes in isolation (above); run separately with `--exact`.
- `emporium::site_projection_tests::headless::host_dry_run_apply_and_replay_preserve_the_exact_site_route`
  — order-dependent: its temporary store can be reopened by a co-scheduled
  test ("lock hold by current process"). Run separately with `--exact`.
- macOS only: 14 tests that spawn child processes (`process_utils::tests::command_output_with_timeout_captures_stdout`,
  `self_update::tests::*` (7), `runtime_config::self_heal_order_tests::*` (2), and four in `local_service_host` /
  `loopback_service_routes`) fail with `Bad file descriptor (os error 9)` when they run inside the full parallel
  library run on a Mac, and pass when run on their own (they also pass in CI on Linux). Run them on their own:

  ```bash
  cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features headless --lib -- \
    process_utils::tests self_update::tests runtime_config::self_heal_order_tests local_service_host loopback_service_routes::proxy_tests
  ```

- `time_travel_restore_service::tests::restored_documents_rematerialize_even_when_marker_floor_ran_ahead_of_wall_clock`
  and `document_meaningful_object::harness_tests::harness_fresh_parity_old_vs_new_net_state_identical`
  — known failures, `#[ignore]`d with the defect named in the reason; `--include-ignored` runs them.

### Integration tests in the gate

`src-tauri/tests/` (the root package's integration binaries) and the workspace crate `crates/garden-ledger` run in
`scripts/buildbox test` (and therefore `gate`) as two steps: `test-tests` (`cargo test --locked ... -p garden --test <each>`,
which does not rerun the lib battery that `--tests` would) and `test-ledger` (`-p garden-ledger`, all of its unit,
property and fixture tests). CI mirrors it (`-p garden --test '*'`, then `-p garden-ledger`).
The gate also runs `cargo check --locked --keep-going --features desktop --lib --examples`; set `BUILDBOX_SKIP_DESKTOP_CHECK=1` on a
machine without the desktop toolchain. The `test-tests` run uses the same `--skip` filters as the library run, and the
order-dependent tests above still get their isolated runs.

A red integration test is not deleted and not left red: skip it with `BUILDBOX_TEST_SKIP="<name> ..."` and list it
here with its reason, under **Known exclusions**, so the skip list and this page never disagree.

**Known exclusions (integration tests).** On a Mac the four binaries that spawn a real `gardend` (`cell_lease_durability`,
`flow_board_process`, `manifest_secret_redaction`, `observatory_gardend_process`) fail with SIGTERM or EBADF when run
beside the rest in parallel (a different test of `cell_lease_durability` went red on each run), like the lib tests in
the macOS spawn group. `buildbox test` on Darwin therefore runs the other binaries in `test-tests` and these, with the
other binaries that spawn a real `gardend` (`cell_life`, `journal_process_kill`, and cloud-4's `rdf_journal_process_kill`
and `import_object`), as `test-spawn-bins` with `--test-threads=1`; Linux and CI run them all together. One test in that group is timing-bound
and stays out: `scripts/buildbox` skips `enforce_integrates_terminal_check_into_loopback_exposure_gate`
(`tests/cell_lease_durability.rs`) by default on Darwin.
In a debug build the spawned `gardend` reaches its "after core setup, before API readiness" lease guard only after
the test has already retired the lease, so the refusal is logged by that earlier guard and the test's expected "while
waiting for API readiness" text is absent. It wants a test fix (accept either guard) before it returns to the gate.

`capture_event::tests::stalled_sink_is_bounded_and_sequence_gaps_report_cumulative_loss` asserts 10,000 emits finish in
under one second; it passes alone (0.3 s) and missed that bound once in the 817 s parallel lib run on a Mac, so
`scripts/buildbox` skips it by default on Darwin as well. Both defaults sit beside the Keychain skip in `cmd_test`;
`BUILDBOX_TEST_SKIP` adds to them and is no longer needed for the gate.

Formatting is a gate: `cargo fmt --all --check --manifest-path src-tauri/Cargo.toml` must be clean, and CI runs it. The one
repository-wide reformat is listed in `.git-blame-ignore-revs`.

Optional additional static cross-check (needs `node`, `jq`, and `rg` —
verifies the SPARQL admission/cancellation invariants documented in
[`sparql-admission-and-cancellation.md`](sparql-admission-and-cancellation.md)
haven't silently regressed):

```bash
./scripts/check-sparql-admission.sh
```

## Run

`gardend` needs almost nothing to boot. The one setting you should always
set explicitly outside a throwaway smoke test is the profile directory:

```bash
GARDEN_PROFILE_DIR=/tmp/gardend-profile \
  ./src-tauri/target/release/examples/gardend
```

`GARDEN_PROFILE_DIR` is **required in containers** (there is no OS app-data
directory to fall back to) and is good practice everywhere else — it pins
where the cell's local state (graph catalog, CRDT journals, Oxigraph store,
job registry, the loopback manifest) lives, and lets you throw away a
scratch profile between runs.

Other loopback bind knobs, all optional (defaults shown):

| Var | Default | Meaning |
|-----|---------|---------|
| `GARDEN_LOOPBACK_HOST` | `127.0.0.1` | Bind host. Use `0.0.0.0` in a container/pod. |
| `GARDEN_LOOPBACK_PORT` | `0` (OS-assigned) | Bind port. |
| `GARDEN_LOOPBACK_TOKEN` | random UUID per run | Fixed bearer token, useful for scripting against a known token instead of reading it back out. |
| `RUST_LOG` | `info` | Log filter (`env_logger`; all diagnostic output goes to stderr — stdout is reserved for CaptureEvent NDJSON). |

See [`headless-gardend.md`](headless-gardend.md#cell-runtime-knobs-env) for
the fuller knob list (durable-plane flush tuning, cell-lease/owner-scoping
vars used only by platform-next, observatory testimony). None of those are
needed for a local build/test/smoke loop.

### What `loopback.json` gives you

On boot, `gardend` writes a manifest to `$GARDEN_PROFILE_DIR/loopback.json`
(unlike the desktop app, which nests it under
`<app-data>/profiles/default/loopback.json` — headless mode uses
`GARDEN_PROFILE_DIR` directly as the profile root). It contains, among other
fields:

- `port` — the actual bound port (useful when `GARDEN_LOOPBACK_PORT=0`).
- `apiUrl`, `mcpUrl`, `openapiUrl` — the loopback REST base, the `/mcp`
  endpoint, and the generated OpenAPI document.
- `token` — the bearer token to send as `Authorization: Bearer <token>`.
- `pid`, `startedAt` — process identity for liveness checks.

A minimal smoke loop:

```bash
GARDEN_PROFILE_DIR=$(mktemp -d) \
  ./src-tauri/target/release/examples/gardend &
GARDEN_PID=$!

# wait for the manifest, then read it
until [ -f "$GARDEN_PROFILE_DIR/loopback.json" ]; do sleep 0.2; done
PORT=$(python3 -c "import json; print(json.load(open('$GARDEN_PROFILE_DIR/loopback.json'))['port'])")
TOKEN=$(python3 -c "import json; print(json.load(open('$GARDEN_PROFILE_DIR/loopback.json'))['token'])")

curl -s "http://127.0.0.1:$PORT/health"
curl -s -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:$PORT/openapi.json" | head -c 200

kill "$GARDEN_PID"
```

`/health` and signed inline-image URLs are the only routes that don't
require the bearer token. See
[`loopback-security.md`](loopback-security.md) for the full route/scope
contract and threat model.

## What this contract deliberately excludes

- The Shrubbery frontend contract suite
  (`pnpm --dir "$SHRUBBERY_DIR" test:run` and friends) — that suite lives in
  the Shrubbery repository and is not part of the engine boundary.
- Desktop packaging, signing, notarization — see
  [`release-process.md`](release-process.md).
- `parity:*` npm scripts that shell out to the frontend toolchain — those
  need `pnpm`/Node and, for some, a running desktop app; they are part of
  the internal validation gate in `CONTRIBUTING.md`, not this contract.

If you hit a build or test failure that traces back to a file outside
`src-tauri/` (or the `parity/*.json` contract files it `include_str!`s),
that's a genuine gap in this boundary; please
file it rather than reaching for the Shrubbery checkout.

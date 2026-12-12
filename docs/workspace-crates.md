# Workspace crates: the rules every member follows

`src-tauri/` is a cargo workspace. The root package `garden` (library `garden_lib`, the desktop binary, the `gardend`
example, `tests/`) is the only crate that faces the outside; other crates are **members** under `src-tauri/crates/`
(today `garden-ledger`). The engine is being split into members step by step; this page is what each step relies on, so it
is written before the first module moves. Nothing here changes behaviour for a contributor who works in one crate.

Members are internal: `publish = false`, `license.workspace = true`, and the first line of a member's `lib.rs` is

```rust
//! Internal to the garden workspace: no API or stability promise; items are pub so sibling crates can reach them.
```

## Version, edition and dependencies are declared once

- `[workspace.package]` in `src-tauri/Cargo.toml` holds `version`, `edition`, `rust-version`, `license` and `repository`.
  A crate says `version.workspace = true` and so on. **The version of the app lives there**, not in the root `[package]`
  (see [release-process.md](release-process.md); `release.yml` reads it with `cargo metadata`, never with `grep`).
  `CARGO_PKG_VERSION` is read in a dozen places (`self_update.rs` compares it; `durable_plane/object/manifest.rs` persists
  it), so a member that carries its own number would silently change what the engine reports.
- `[workspace.dependencies]` holds every dependency **with the features the root builds it with**. A member writes
  `name.workspace = true`, and adds `optional = true` or extra `features = [...]` beside `workspace = true` only where it
  needs them. Without this, `cargo test -p <member>` resolves a smaller feature set than the workspace (`serde_json` without
  `preserve_order`, say), so a crate's tests would run on different map ordering than production, and the target directory
  would hold two builds of each such dependency.
- A dependency that a member pins more tightly than the workspace keeps its own line, with a comment saying why
  (`garden-ledger` pins `serde_json_canonicalizer = "=0.3.2"`).

## The two features

- Every member declares `desktop` and `headless`, even when both are empty. Then `scripts/buildbox test -p <crate>` works
  unchanged, because buildbox builds with `--no-default-features --features headless`.
- Members have **no** `default` features. Only the root has `default = ["desktop"]`.
- Members **forward** features downward and never hard-code them on a member dependency:
  `headless = ["garden-store/headless", ...]`, `desktop = ["dep:tauri", "garden-store/desktop", ...]`. A hard-coded
  `features = ["headless"]` on a member dependency would compile `cfg(not(feature = "desktop"))` code in one crate and
  `cfg(feature = "desktop")` code in another inside the same desktop binary.
- The root keeps its feature list and forwards it to the member that faces the callers.
- `app_runtime.rs` keeps its `compile_error!` when neither feature is on; a member built without a feature refuses to compile.
- `garden-ledger` has no features and is excluded from the workspace-wide lib run (`--exclude garden-ledger`); it has its own
  step in the gate.

## `gardend` is an example, so the root is a shell

`gardend` is `[[example]] required-features = ["headless"]` of the root package. Under resolver 2, building an example
activates **dev-dependency** features. So the root must have no dev-dependency that turns on a member's `test-support`
feature, or the test helpers would ship inside `gardend`. Code that needs `test-support` lives in a member whose own
dev-dependencies turn it on; the root keeps `run()`, the `headless` facade, the curated `garden_lib` re-exports, `main.rs`,
`examples/`, `tests/` and `build.rs`. (The shipped `gardend` already builds with `tokio/test-util` for this reason; that is a
known, separate item.)

## Tests

- **In-module tests** (`#[cfg(test)] mod tests`, and `#[cfg(test)] #[path = "x_tests.rs"] mod x_tests;`) move with their
  module. Module paths are kept (below), so test names and the gate's `--skip` and `--exact` filters keep their meaning.
- **Shared test helpers** live in the lowest crate that can host them, in a module gated `cfg(any(test, feature =
  "test-support"))`. The mock-app harness of `tauri_runtime.rs` (`build_mock_app_for_tests`,
  `build_mock_cell_app_for_tests`, `profile_env_serial`) goes to an engine module `test_support.rs`; production
  `register_managed_state` stays production. `profile_env_serial` is a process-wide mutex; each crate's test binary is its own
  process and cargo runs test binaries one after another, so a per-process mutex stays correct.
- **Tests that reach upward** move up to the crate that owns what they reach. For a standalone `*_tests.rs`, move its `mod`
  declaration (and `#[path]`); for an inline module that uses private items through `super::*`, split out the reaching tests.
- **`startup_order_tests`** in `tauri_runtime.rs` reads its own source and searches for the text `pub(crate) fn setup_core`;
  when visibility is widened, update that string.
- **`cfg(test)` does not cross crates.** When a higher crate's tests call a lower crate's code, the lower crate is compiled
  *without* `cfg(test)`, and about thirty switches flip silently. The one that matters most: under test,
  `storage_atomic.rs` `force()` uses a plain `fsync` instead of `F_FULLFSYNC` (the battery once took an hour without it).
  The rule, applied by script before code moves down:
  - `#[cfg(test)]` on a `mod` declaration stays as it is.
  - On any other item the `test` atom becomes `any(test, feature = "test-support")`, also inside `all(test, feature =
    "headless")`; `cfg(not(test))`, `cfg!(test)` and `cfg_attr(not(test), ...)` likewise.
  - Each member declares `test-support = [<lower crates>/test-support]`; the top crate's dev-dependencies turn it on, and
    feature unification turns it on for every crate below.

### Tripwires

1. The lowest crate that declares `test-support` (`garden-base`) carries `#[cfg(all(feature = "test-support", not(debug_assertions)))]`
   over a `const _: () = assert!(option_env!("GARDEN_RELEASE_TESTS").is_some(), ...)`: a release build with `test-support` does not
   compile, unless the build variable `GARDEN_RELEASE_TESTS` is set. Only the two `cargo test --release` steps of `Dockerfile.gardend` set it.
2. The root's resolved feature graph, dev edges included, never contains `test-support`:
   `cargo tree -p garden --no-default-features --features headless -e features,normal,dev | grep -F '"test-support"'` prints
   nothing (and the same for `--features desktop`).
3. A test in the top crate asserts the fast-fsync constant is on, so it fails loudly if the switch did not reach its test binary.

`scripts/check-test-support.sh` runs 2, and checks for 1 as soon as any member declares a `test-support` feature (it fails if
that crate lacks the line). `buildbox gate` and CI run it. Tripwire 3 is `fast_fsync_reached_this_test_binary` in `garden-app` (`src/test_support_reach_tests.rs`).

## Modules move without rewriting paths

1. **Keep the module layout.** `src-tauri/src/<rel>` moves to `src-tauri/crates/<crate>/src/<rel>`, and the new crate's
   `lib.rs` declares the same top-level module names. Every `crate::x::y` inside moved code stays valid, and `#[path]`
   attributes (relative to their declaring file) keep working.
2. **Shims.** A member's `lib.rs` re-exports, with `#[doc(hidden)] pub use lower::x;`, every top-level module of the crates
   below it under the same name, copying any `#[cfg]` of the original declaration. So `crate::x::...` resolves in every crate
   above and nothing above needs editing when `x` moves further down. The root is the exception: it re-exports only its
   public list (below).
3. **A module whose children are split across crates.**
   - A *lower* child: the higher crate keeps its `mod.rs` and replaces the child's `mod` declaration with
     `pub(crate) use lower::module::child;`, with the original visibility (`pub use` for a `pub mod`).
   - A *higher* child: the higher crate declares `pub mod parent { pub use lower::parent::*; pub mod child; }`. In a moved
     child, `super::foo` then resolves through the glob as long as `foo` is `pub`; widen any `pub(super)` it uses.
4. Every member's `lib.rs` carries `#![recursion_limit = "512"]`, as the root does. Non-test top-level `mod` declarations
   become `pub mod`; test modules stay private.

## Visibility and the public API

- In every file that moves into a member, `pub(crate)` becomes `pub` **wholesale** (one sed, one compile cycle), because the
  compiler is the only thing that can find the items reached through values (methods and fields). `pub(super)` stays unless a
  parent and child end up in different crates. A narrowing pass can come later: set items with no cross-crate user back to
  `pub(crate)`, compile once, re-widen what errors.
- The cost to know about: a `pub` item in a library is never dead, so **dead-code warnings disappear** for widened items and
  `scripts/check-rust-warning-budget.sh` passes more easily than the code deserves.
- `garden_lib`, the root, stays the only face. It re-exports exactly the public modules it has today (`app_runtime`,
  `conversation_archive`, `crdt_engine`, `self_update`, `selfhost` (headless), `storage_format`, `observatory`, `headless`)
  and `run`. Items inside those modules that were `pub(crate)` become reachable through them; nothing outside this repository
  is known to link `garden_lib`.

## Commands

```bash
scripts/buildbox check -p <crate>        # compile one crate, with --keep-going
scripts/buildbox check --desktop         # once, after moving a Tauri command (only the desktop build compiles the handler list)
scripts/buildbox test -p <crate>         # that crate's lib tests alone (--workspace would silently override -p)
scripts/buildbox gate                    # fmt --all, check, tripwires, every crate's lib tests, the build
```

## garden-app: the layer that faces a caller (S3)

`garden-app` holds every module that answers a caller: the loopback routes and server, the MCP services, the Tauri runtime,
the observatory, `crdt_engine`'s executor side. It depends on `garden-engine` and re-exports every engine module
(`#[doc(hidden)] pub use garden_engine::x;` in its `lib.rs`), so `crate::x` keeps working for the app's own code. The root
`garden` package depends on both: the app for the facade, the engine for the 32 `#[tauri::command]`s that still live there
(`tauri::generate_handler!` needs the command's own path, which a `pub use` does not carry).

- **Dependency direction.** The engine never names an app module, not even through a re-export facade. `modgraph.py` resolves a
  path through a `pub use` to where the item lives, so it cannot see such an edge; `check -p garden-engine` can.
- **Tests that reach the app.** `cfg(test)` does not cross a crate, so an engine test that calls an app function lives in the
  app, under the module path it had. The app has a file of the same layout as the engine module (`custom_css.rs`:
  `pub use garden_engine::custom_css::*;` plus the original `#[cfg(test)] #[path = "custom_css_tests.rs"] mod tests;`), and
  the engine items the test uses through `use super::*` are `pub` for that reason.
- **A test that re-runs its own binary** (`local_service_host`, `loopback_service_routes::proxy_tests`) needs its child entry in
  that binary: `local_service_host::child::child_main` exists in the engine's test binary and again in the app's, both calling
  `run_child_role`.
- **`loopback_self_host::test_support`** (a real RSA key pair) is in the engine behind `test-support`, which turns on the optional
  dependency `rsa`; the engine's and the app's tests both use it. No release build enables it (tripwire 1).

## garden-base and garden-store: the layers under the engine (S4)

The dependency order is `garden-base` <- `garden-store` <- `garden-engine` <- `garden-app` <- root. `garden-base` (20 modules:
ids, clock, errors, paths, runtime config, telemetry, storage format and atomic writes, `rdf`) depends on no other member.
`garden-store` (the durable plane, the journal, `cell_durability`, `cell_lease`, the RDF store services, `capture_event`,
`storage`) depends on base and the ledger. Neither names an engine or app module. The engine re-exports every moved module
(`#[doc(hidden)] pub use garden_store::x;`), so `crate::x` still works above; three modules are inline in the engine
(`cell_durability`, `durable_plane`, `journal`): they glob the store's module and declare the children that stay in the engine.

- **What stays up, and how the store reaches it.** Anything that names an engine module is passed in, not imported.
  - Replay is given the document finisher (`DocumentFinisher`, `PlaneSelection::with_document_finisher`). The engine attaches
    `journal::derive::finish_document_record` in `headless::durability::select_plane*`, and the app's `Cell::boot` does the same
    for the plane it builds. A store test that builds its own plane has no finisher, and replay then refuses a record the
    journal carried stripped.
  - `ToolName::new` takes the tool catalog's membership test as a `fn(&str) -> bool`.
  - Store and base modules keep the same module paths, so test names and the gate's `--skip` and `--exact` filters are unchanged.
- **Widened visibility.** 116 `pub(super)` items in the moved files are `pub`, because a parent that moved up can no longer
  see them.
- **Features.** Base and store declare `desktop`, `headless` and `test-support`, each forwarding to the crate below. The engine's
  `test-support` is the union (`garden-base/test-support`, `garden-store/test-support`, `rsa`), and the engine's and app's
  dev-dependencies turn it on.
- **Tripwire 1 lives in `garden-base`.** The engine no longer carries it. Two `cargo test --release` steps of
  `Dockerfile.gardend` compile base with `test-support`, so they set `GARDEN_RELEASE_TESTS=1`; nothing else does.
- **Source scans** that read the crates' text (`storage_format`'s version pin, the cold-seam census in the app) list base, store,
  engine and app.
- **The back-edge proof** (`plans/2026-12-09-crate-split/analysis/cut.py`) cannot see a path through a re-export facade. A store
  file that names `crate::paths::x`, where `paths` is an engine module, compiles only if the engine facade exists; the compiler
  is the check: `scripts/buildbox check -p garden-store`.
- **An `#[ignore]`d test** of the store (the cold tier's size measurement) is counted by neither the gate nor the library total:
  the store reports 252 passed and 1 ignored, of 253 `#[test]`s.

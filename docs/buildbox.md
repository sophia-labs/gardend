# buildbox: a little build box on your own machine

Cold-compiling gardend takes tens of minutes. Changing one file should take seconds. `scripts/buildbox` keeps one
warm Rust build for the version of Garden you are working on and does the rest of the work around it.

```text
scripts/buildbox build [--release]   build the headless gardend; stdout is the binary's path, nothing else
scripts/buildbox check [-p crate] [--desktop] [cargo args...]
                                     cargo check --keep-going (all errors in one run); --desktop checks the desktop build
scripts/buildbox test [filter...]    headless lib tests of every workspace crate; with no filter, the whole battery shaped
                                     like CI. `-p crate` / `--package crate` in the arguments runs that crate alone
scripts/buildbox gate                cargo fmt --all --check, cargo check, the tripwires, the battery, the build
scripts/buildbox status              key, warm directory and size, lock, last log, other keys
scripts/buildbox serve [seconds]     prebuild origin/main every N seconds (default 1800)
scripts/buildbox unit launchd|systemd   print a unit file that keeps `serve` running at login
```

## How it works

- **The key** names the Garden line: a hash of the registry packages in `src-tauri/Cargo.lock` at `git merge-base HEAD
  origin/main` (the workspace's own path packages are left out, so a new crate or a version bump keeps the warm directory),
  plus a hash of `rustc -vV`. Same dependencies and the same compiler give the same warm directory, whatever branch or worktree you build
  from. A dependency bump or a new toolchain starts a fresh one; `status` lists the others, and deleting them is safe.
  `BUILDBOX_KEY=name` overrides it.
- **One warm `CARGO_TARGET_DIR`** at `~/.cache/gardend-buildbox/<key>/target` (override the root with `BUILDBOX_HOME`).
  If `sccache` is installed it is used too, in `<key>/sccache`.
- **Twelve jobs.** buildbox sets `CARGO_BUILD_JOBS` to 12 for its own cargo runs (Vera's decision, 2026-12-12);
  `BUILDBOX_JOBS=n` changes it. This overrides the `jobs` cap in `~/.cargo/config.toml` for buildbox only: every other
  cargo run on the machine keeps that cap.
- **A stable source directory** `<key>/src`. Your working tree (tracked files and untracked files that are not ignored) is
  copied there with `rsync -lp --checksum`. Changed bytes get the time of the copy. Identical bytes keep the time
  already in the box. An archive or older worktree can otherwise backdate a changed dependency past the last
  build. The manifest is replaced at every sync and linked to a marker. Once after a legacy sync, refresh the
  private copy's timestamps to invalidate possible stale artifacts. The gate tests both time directions, a switch
  back from a legacy sync, deletion and execute permission. The checkout's own timestamps stay untouched.
- **A lock** serializes runs (a second request waits for the first). A lock left by a dead process is cleared.
- **Logs** of every run are in `<key>/logs/`; a failure prints the last forty lines and the log's path.

## The gate

`buildbox gate` runs what CI runs: `cargo fmt --all --check` (every workspace crate); `cargo check --keep-going` of the library
and examples; `scripts/check-test-support.sh` (the tripwires of [workspace-crates.md](workspace-crates.md)); the library tests
of every workspace crate with the order-dependent suites skipped and then run isolated; each isolated `--exact` run must
have run exactly one test, so a test that moved crate cannot leave a run passing on nothing (see [headless-engine.md](headless-engine.md)); the
`gardend` build. On a Mac, 14 process-spawning tests fail with `Bad file descriptor` inside the full parallel run and
pass alone, so `buildbox` skips that group in the main run and runs it on its own afterwards (Linux runs it in the main run,
as CI does). A test that opens a macOS Keychain prompt (the provider-key tests) can wait on a dialog nobody sees: name it in
`BUILDBOX_TEST_SKIP` to leave it out of the main run.

`buildbox test -p <crate>` (or `--package`) runs that crate's lib tests alone. It does not add `--workspace`, because cargo
lets `--workspace` silently override `-p`: the whole tree would compile and run while you believed one crate did.
`buildbox check -p <crate>` is the quick compile loop for one crate; run `buildbox check --desktop` once at the end of a
change that moves a Tauri command, because only the desktop build compiles the handler list.

## Keeping it warm

`buildbox serve` fetches `origin/main` and builds it into the same warm directory every half hour, so your next build
starts from a tree that is at most a few commits behind. `buildbox unit launchd` (macOS) and `buildbox unit systemd`
(`systemd --user`) print a unit file and say where to save it and how to load it. The warmer runs at low priority.

## What it does not do

It does not publish anything, listen on a port, or talk to any service except `git fetch origin` in `serve`. It needs
`bash`, `rsync`, `git`, `shasum` and your Rust toolchain. For a ready-made gardend with no Rust at all, use
`scripts/fetch-gardend`.

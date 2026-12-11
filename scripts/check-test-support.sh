#!/usr/bin/env bash
# The two tripwires that keep test-only code out of the shipped gardend (docs/workspace-crates.md, "Tripwires").
#
# gardend is an [[example]] of the root package, and under resolver 2 an example is built with the dev-dependency
# features switched on. So if any dev edge of the root turns on a member's `test-support` feature, that feature (test
# helpers, plain fsync instead of F_FULLFSYNC, ...) ships inside gardend. Nothing fails loudly when that happens.
#
#   1. the root's resolved feature graph, dev edges included, must never contain `test-support`
#      (checked for the headless and the desktop build; cargo tree only resolves, it compiles nothing);
#   2. the lowest crate that declares `test-support` must refuse to compile it in a release build: `garden-base` once it
#      exists (S4), until then `garden-engine`. The guard line below must be in that crate's lib.rs.
#
# Active now: (1) passes vacuously until a member declares the feature, and (2) fails the day a member does so without
# the guard. Run by `scripts/buildbox gate` and by CI. Needs only cargo.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
MANIFEST=src-tauri/Cargo.toml
CARGO_BIN=${CARGO:-cargo}
GUARD='#[cfg(all(feature = "test-support", not(debug_assertions)))]'
fail=0

check_graph() { # check_graph <label> <cargo args...>
  local label=$1; shift
  local out
  out=$("$CARGO_BIN" tree --locked --manifest-path "$MANIFEST" -p garden "$@" -e features,normal,dev --prefix none)
  # Fail closed: if cargo tree stopped printing features, the grep below would pass on anything.
  grep -qF 'feature "' <<<"$out" || { echo "tripwire 2 ($label): cargo tree printed no features; the check proves nothing" >&2; fail=1; return; }
  if grep -F '"test-support"' <<<"$out"; then
    echo "tripwire 2 ($label): the root's feature graph (dev edges included) enables test-support; it would ship in gardend" >&2
    fail=1
  fi
}
check_graph headless --no-default-features --features headless
check_graph desktop --features desktop

# Tripwire 1: any member that declares a test-support feature obliges the lowest crate that has it to carry the guard.
declares=$(grep -lE '^test-support[[:space:]]*=' src-tauri/crates/*/Cargo.toml 2>/dev/null || true)
if [[ -n $declares ]]; then
  base=src-tauri/crates/garden-base/src/lib.rs
  [[ -d src-tauri/crates/garden-base ]] || base=src-tauri/crates/garden-engine/src/lib.rs
  if [[ ! -f $base ]] || ! grep -qF "$GUARD" "$base"; then
    echo "tripwire 1: ${declares//$'\n'/ } declare test-support, but $base lacks: $GUARD compile_error!(\"test-support in a release build\")" >&2
    fail=1
  fi
fi
exit $fail

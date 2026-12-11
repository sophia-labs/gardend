#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST_PATH="${GARDEN_RUST_MANIFEST_PATH:-$ROOT_DIR/src-tauri/Cargo.toml}"
CARGO_BIN="${CARGO:-cargo}"

# The headless lib and examples, as `scripts/buildbox warnings` (and so the gate) checks them. 2026-12-10: 223 after S1 (228 on
# 2026-12-09: dead_code 189, unused_imports 33, noop_method_call 2, and one each of dropping_copy_types, private_interfaces, unused_must_use,
# unused_mut; dead_code is now 184). Reductions pass and should ratchet this number down in the same commit; increases fail.
# Note: moving modules into workspace crates widens pub(crate) to pub, which hides dead code (docs/workspace-crates.md).
# 2026-12-10, crate split S2 (garden-engine): 45 (dead_code 184 -> 21, unused_imports 33 -> 13, private_interfaces 1 -> 6;
# the rest unchanged). The drop is that widening, not cleanup: a pub item in a library is never dead. The dead code is
# still there; narrowing the engine's pub back to what other crates use brings those warnings back (crate-split plan 3.7).
# 2026-12-11, S3 (garden-app): 41 (dead_code 21 -> 15, unused_imports 13 -> 21, private_interfaces 6 -> 0); the same widening,
# now across the engine-app boundary.
DEFAULT_WARNING_BUDGET=41
WARNING_BUDGET="${GARDEN_RUST_WARNING_BUDGET:-$DEFAULT_WARNING_BUDGET}"

if ! [[ "$WARNING_BUDGET" =~ ^[0-9]+$ ]]; then
  echo "rust warning budget must be a non-negative integer, got: $WARNING_BUDGET" >&2
  exit 2
fi

if ! command -v jq >/dev/null 2>&1; then
  echo "jq is required to evaluate Cargo's JSON diagnostics" >&2
  exit 2
fi

REPORT="$(mktemp "${TMPDIR:-/tmp}/garden-rust-check.XXXXXX")"
trap 'rm -f "$REPORT"' EXIT

set +e
"$CARGO_BIN" check \
  --manifest-path "$MANIFEST_PATH" \
  --message-format=json \
  "$@" >"$REPORT"
CARGO_STATUS=$?
set -e

WARNING_COUNT="$(
  jq -s '[.[] | select(.reason == "compiler-message" and .message.level == "warning")] | length' \
    "$REPORT"
)"
WARNING_SUMMARY="$(
  jq -r -s '
    [.[]
      | select(.reason == "compiler-message" and .message.level == "warning")
      | (.message.code.code // "uncoded")]
    | group_by(.)
    | map("\(.[0])=\(length)")
    | join(", ")
  ' "$REPORT"
)"

printf 'Rust warning budget: %s/%s' "$WARNING_COUNT" "$WARNING_BUDGET"
if [[ -n "$WARNING_SUMMARY" ]]; then
  printf ' (%s)' "$WARNING_SUMMARY"
fi
printf '\n'

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  {
    printf '### Rust warning budget\n\n'
    printf '| Current | Budget | Breakdown |\n'
    printf '| ---: | ---: | --- |\n'
    printf '| %s | %s | %s |\n' "$WARNING_COUNT" "$WARNING_BUDGET" "${WARNING_SUMMARY:-none}"
  } >>"$GITHUB_STEP_SUMMARY"
fi

if (( CARGO_STATUS != 0 )); then
  jq -r '
    select(.reason == "compiler-message" and .message.level == "error")
    | .message.rendered // empty
  ' "$REPORT" >&2
  echo "cargo check failed with exit code $CARGO_STATUS" >&2
  exit "$CARGO_STATUS"
fi

if (( WARNING_COUNT > WARNING_BUDGET )); then
  jq -r '
    select(.reason == "compiler-message" and .message.level == "warning")
    | .message.rendered // empty
  ' "$REPORT" >&2
  echo "::error title=Rust warning budget exceeded::$WARNING_COUNT warnings exceed the budget of $WARNING_BUDGET" >&2
  exit 1
fi

if (( WARNING_COUNT < WARNING_BUDGET )); then
  echo "::notice title=Rust warning budget reduced::Lower DEFAULT_WARNING_BUDGET from $WARNING_BUDGET to $WARNING_COUNT" >&2
fi

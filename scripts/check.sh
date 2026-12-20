#!/usr/bin/env bash
# Run the checks for one component, or the complete suite.
#
# CI runs each component on its own, so what is checked here matches what CI holds a change to.
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$ROOT"
component="${1:-all}"
case "$component" in all|scripts|rust|rust-tests) ;; *) echo "Usage: $0 [all|scripts|rust|rust-tests]" >&2; exit 2 ;; esac

if [[ "$component" == all || "$component" == scripts ]]; then
  # Parse every JavaScript file in the checkout.
  node scripts/check-syntax.mjs
  # Refuse invisible, zero-width, bidirectional, or stray byte order mark characters.
  node scripts/check-invisible.mjs
  # Keep every media-type mirror synchronized with crates/legion-core/src/media.rs.
  node scripts/sync-media-table.mjs --check
  node --test tests/*.test.mjs
  node --test apps/ui/lib/test/*.test.mjs
  # Last, so a private value found never hides what the tests above would have said. CI runs it
  # once more on its own, with the private terms from the repository's secret.
  node scripts/check-private-data.mjs
fi
if [[ "$component" == all || "$component" == rust || "$component" == rust-tests ]]; then
  # The Windows real-disk suites compete with short CLI sync deadlines.
  # Use --workspace for every group so Cargo resolves the same features.
  group="${LEGION_TEST_GROUP:-all}"
  resilience=(review4_resilience review_probes)
  disk=(review3_resilience review5_resilience review6_resilience real_disk simulator placement_races deletion_brake)
  case "$group" in
    native) set -- "${resilience[@]}" "${disk[@]}" ;;
    disk) set -- "${disk[@]}" ;;
    resilience) set -- "${resilience[@]}" ;;
    all) set -- ;;
    *) echo "Invalid LEGION_TEST_GROUP" >&2; exit 2 ;;
  esac
  if [[ "$group" != all ]]; then
    [[ "$component" != all && -n "${LEGION_TEST_JOBS:-}" ]] || exit 2
    if [[ "$group" != native ]]; then
      selection=()
      for name in "$@"; do selection+=(--test "$name"); done
      cargo test --workspace --locked --no-run --message-format=json-render-diagnostics "${selection[@]}" |
        node scripts/check-rust-tests.mjs "$@"
      exit 0
    fi
  fi
  # --locked holds the build to the committed Cargo.lock, so a check never resolves a dependency anew.
  # In rust-tests jobs, CI runs formatting and Clippy on a separate runner.
  if [[ "$component" != rust-tests ]]; then
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
  fi
  # --no-fail-fast: one failing crate must not hide what every later crate would have said on this system.
  if [[ -n "${LEGION_TEST_JOBS:-}" ]]; then
    cargo test --workspace --locked --no-run --message-format=json-render-diagnostics |
      node scripts/check-rust-tests.mjs "$@"
  else
    cargo test --workspace --locked --no-fail-fast
  fi
  node scripts/legion-tools-doc.mjs --bin target/debug/legion --check
fi

#!/usr/bin/env bash
# Run the checks for one component, or the complete suite.
#
# CI runs each component on its own, so what is checked here matches what CI holds a change to.
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$ROOT"
component="${1:-all}"
case "$component" in all|scripts|rust|rust-tests|clippy) ;; *) echo "Usage: $0 [all|scripts|rust|rust-tests|clippy]" >&2; exit 2 ;; esac

if [[ "$component" == scripts ]]; then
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
if [[ "$component" == clippy ]]; then
  # The code of every system, wherever this runs. CI does this once and the tests on each system.
  cargo fmt --all --check
  bash scripts/check-clippy.sh
fi
if [[ "$component" == rust-tests ]]; then
  node scripts/check-rust-tests.mjs ${2:+"$2"} --workspace
  node scripts/legion-tools-doc.mjs --bin target/debug/legion --check
fi
if [[ "$component" == all || "$component" == rust ]]; then
  cargo fmt --all --check
  # Builds and runs every test, with the scripts and Clippy beside them. A failure hides nothing that
  # comes after it. The build is held to the committed Cargo.lock, so no dependency is resolved anew.
  beside=(--clippy)
  if [[ "$component" == all ]]; then beside+=(--scripts); fi
  node scripts/check-rust-tests.mjs "${beside[@]}" --workspace
  node scripts/legion-tools-doc.mjs --bin target/debug/legion --check
fi

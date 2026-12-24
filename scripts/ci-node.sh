#!/usr/bin/env bash
# Build target/debug/legion for a job that needs the program: from what main left for
# .github/actions/rust, there is nothing left to compile unless its code changed.
#
# This is the program as it ships. The one beside the tests is not: Cargo gives it the `testing`
# feature the tests ask for, with which it only pretends to restart the machine or to look for
# what keeps it busy.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
# The revision never changes here, or every commit would relink the program. Nobody installs this.
LEGION_BUILD_REV=c1c1c1c1c1c1 cargo ${LEGION_CARGO_CONFIG:+--config "$LEGION_CARGO_CONFIG"} build --locked --bin legion

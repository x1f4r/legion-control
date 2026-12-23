#!/usr/bin/env bash
# Build target/debug/legion the way the Rust checks do, so that a job which only needs the program
# finds it compiled already in what .github/actions/rust restores. A plain `cargo build` resolves
# other features than `cargo test --workspace` and would compile most of the workspace again.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
# The revision never changes here, or every commit would relink the program. Nobody ships this one.
LEGION_BUILD_REV=c1c1c1c1c1c1 cargo test --workspace --locked --no-run --test setup
test -x target/debug/legion || test -x target/debug/legion.exe

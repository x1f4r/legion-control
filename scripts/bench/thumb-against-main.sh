#!/usr/bin/env bash
# Compare fs.thumb of this checkout with that of main: 300 pictures it has not seen, five times each.
# Needs ffmpeg and builds two release programs.
#
#   scripts/bench/thumb-against-main.sh
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/../.."
bench="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/thumb-bench"
target="$PWD/target"
exe=''
if command -v cygpath >/dev/null 2>&1; then
  bench="$(cygpath -m "$bench")"
  target="$(cygpath -m "$target")"
  exe=.exe
fi
mkdir -p "$bench"
export CARGO_TARGET_DIR="$target"
cargo build --release --locked --bin legion
cp "target/release/legion$exe" "$bench/legion-after$exe"
git fetch --no-tags --depth=1 origin main
git worktree add --detach "$bench/main-wt" FETCH_HEAD
trap 'git worktree remove --force "$bench/main-wt" >/dev/null 2>&1 || true' EXIT
cargo build --manifest-path "$bench/main-wt/Cargo.toml" --release --locked --bin legion
cp "target/release/legion$exe" "$bench/legion-before$exe"
"$bench/legion-before$exe" --version
"$bench/legion-after$exe" --version
export LEGION_HOME="$bench/doctor-home"
"$bench/legion-after$exe" init --name bench --json >/dev/null
"$bench/legion-after$exe" meta.doctor quick=true --json | grep -E 'decode worker sandbox|sandbox active'
unset LEGION_HOME
node scripts/bench/run.mjs \
  --suite fs-tools \
  --case fs-thumb-300-cold \
  --runs 5 \
  --bin "$bench/legion-after$exe" \
  --label sandbox \
  --compare "$bench/legion-before$exe" \
  --compare-label main \
  --scratch "$bench/work" \
  --out "$bench/out"
node -e '
  const fs = require("node:fs");
  const { machine, suites } = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
  const row = suites[0].rows.find(each => each.id === "fs-thumb-300-cold");
  const [before, after] = [row.baseline.wall_ms, row.candidate.wall_ms];
  console.log(JSON.stringify({
    machine,
    before_total_ms: before,
    after_total_ms: after,
    before_ms_per_decode: before.median / 300,
    after_ms_per_decode: after.median / 300,
    delta_pct: ((after.median - before.median) / before.median) * 100,
  }, null, 2));
' "$bench/out/results.json"

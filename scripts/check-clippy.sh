#!/usr/bin/env bash
# Lint the Rust code for every system we ship for, from any one of them.
#
#   scripts/check-clippy.sh [target ...]
#
# Clippy reads the code of the target it is given and links nothing, so Windows and macOS code
# needs neither their machines nor their SDKs: scripts/no-cc.sh answers for their C compilers.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
[[ $# -gt 0 ]] || set -- x86_64-unknown-linux-gnu aarch64-apple-darwin x86_64-pc-windows-msvc
host="$(rustc -vV | sed -n 's/^host: //p')"
status=0
for target in "$@"; do
  echo "== $target"
  settings=()
  if [[ $target != "$host" ]]; then
    name=${target//-/_}
    settings=("CC_$name=$PWD/scripts/no-cc.sh" "CXX_$name=$PWD/scripts/no-cc.sh" "AR_$name=$PWD/scripts/no-cc.sh" SDKROOT=/)
  fi
  # A finding for one system does not hide those for the next.
  env "${settings[@]}" cargo clippy --workspace --all-targets --locked --target "$target" -- -D warnings || status=$?
done
exit "$status"

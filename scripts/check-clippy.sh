#!/usr/bin/env bash
# Lint the Rust code for every system we ship for, from any one of them.
#
#   scripts/check-clippy.sh [target ...]
#
# Without arguments, the workspace and its tests are linted for the systems the tests run on, and
# then the program alone as a release builds it: without debug assertions, and that also for the
# processors no test runs on. Last what the phone apps take from here, for phones.
#
# Clippy reads the code of the target it is given and links nothing, so Windows and macOS code
# needs neither their machines nor their SDKs: scripts/no-cc.sh answers for their C compilers.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
host="$(rustc -vV | sed -n 's/^host: //p')"
status=0

# lint "<cargo arguments>" <target ...>: all of them at once, and a finding for one hides no other.
lint() {
  local target name
  # cc-rs asks xcrun where the SDK is, unless a directory other than / is named. Only a Mac has one.
  local settings=("SDKROOT=$PWD")
  [[ $host != *-apple-* ]] || settings=(SDKROOT=/)
  local targets=()
  local -r what=$1
  shift
  for target in "$@"; do
    targets+=(--target "$target")
    [[ $target != "$host" ]] || continue
    name=${target//-/_}
    settings+=("CC_$name=$PWD/scripts/no-cc.sh" "CXX_$name=$PWD/scripts/no-cc.sh" "AR_$name=$PWD/scripts/no-cc.sh")
  done
  echo "== ${what%% --config*}: $*"
  # shellcheck disable=SC2086 # Several arguments in one.
  env "${settings[@]}" cargo clippy $what --keep-going --locked "${targets[@]}" -- -D warnings || status=$?
}

if [[ $# -gt 0 ]]; then
  lint '--workspace --all-targets' "$@"
else
  # With the relay server, which the program has only when it is asked for.
  lint '--workspace --all-targets --features legion-cli/relay' x86_64-unknown-linux-gnu aarch64-apple-darwin x86_64-pc-windows-msvc
  # By this and not by --release, for which every third-party crate would be checked once more.
  release='--package legion-cli'
  for crate in crates/*/; do
    release+=" --config profile.dev.package.$(basename "$crate").debug-assertions=false"
  done
  lint "$release" aarch64-unknown-linux-musl x86_64-apple-darwin x86_64-pc-windows-msvc
  lint '--package legion-link --package legion-content --package legion-update --package legion-wire --package legion-mesh --package legion-os --lib --features legion-link/ssh,legion-link/mesh' aarch64-apple-ios aarch64-linux-android
fi
exit "$status"

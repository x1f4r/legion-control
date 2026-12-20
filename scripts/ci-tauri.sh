#!/usr/bin/env bash
# Install the upstream CLI on ephemeral CI runners. Verify the pinned archive
# before extracting just the executable, including for the Ubuntu 22.04 builder.
set -euo pipefail

version=2.12.6
exe=cargo-tauri
case "$RUNNER_OS/$RUNNER_ARCH" in
  Linux/X64)
    archive=cargo-tauri-x86_64-unknown-linux-gnu.tgz
    digest=057983293b14d88b29331f96b2e57ce9780f887e7a0b76e255844924f83118dc ;;
  macOS/ARM64)
    archive=cargo-tauri-aarch64-apple-darwin.zip
    digest=1c71c48a9aea9616a857c92bab63bc9bce113e348929493ba0bbaa4d3f4ce4c3 ;;
  macOS/X64)
    archive=cargo-tauri-x86_64-apple-darwin.zip
    digest=dd318ab5235a910629fe1e18560b67bd4949618deb2a4b39458a887c593524d1 ;;
  Windows/X64)
    exe=cargo-tauri.exe
    archive=cargo-tauri-x86_64-pc-windows-msvc.zip
    digest=39636fa68bc00f13dd610fb57688f292e93742978cc35395f2f1be7c540b88a1 ;;
  *) echo "Unsupported Tauri CLI runner: $RUNNER_OS/$RUNNER_ARCH" >&2; exit 1 ;;
esac

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cd "$dir"
curl --fail --silent --show-error --location --retry 4 --proto '=https' \
  "https://github.com/tauri-apps/tauri/releases/download/tauri-cli-v$version/$archive" -o "$archive"
if [[ $RUNNER_OS == macOS ]]; then
  echo "$digest  $archive" | shasum -a 256 -c -
else
  echo "$digest  $archive" | sha256sum -c -
fi
bin="${CARGO_HOME:-$HOME/.cargo}/bin"
mkdir -p "$bin"
if [[ $RUNNER_OS == Windows ]]; then
  # Git Bash lacks unzip and its GNU tar cannot read ZIP. Use Windows' bsdtar.
  "${SYSTEMROOT:-${SystemRoot:?}}/System32/tar.exe" -xf "$archive" -C "$bin" "$exe"
else
  tar -xf "$archive" "$exe"
  install -m 755 "$exe" "$bin/$exe"
fi
if [[ $RUNNER_OS == Linux ]]; then
  # The upstream binary requires glibc 2.34. The container provides 2.35.
  install -Dm755 "$exe" "$HOME/.cache/legion-app-u22/tauri-cli/bin/$exe"
fi
[[ "$("$bin/$exe" --version | tr -d '\r')" == "tauri-cli $version" ]]

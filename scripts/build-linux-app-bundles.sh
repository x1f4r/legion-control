#!/usr/bin/env bash
# Build portable Linux desktop .deb and .AppImage bundles inside an ubuntu:22.04 container
# (glibc 2.35 baseline) so the shipped artifacts run on Debian 12+, Ubuntu 22.04+, and Arch
# without requiring newer glibc symbols from the host or CI runner.
#
# Usage:
#   scripts/build-linux-app-bundles.sh [--sequence <YYYYMMDDHHMM>] [--build-log <path>] [--preview-key <pubkey.pem>]
#                                      [--version <x.y.z>] [--bundles <deb,appimage>]
#   scripts/build-linux-app-bundles.sh --prepare
#
# --prepare only starts the container named by LEGION_APP_U22_CONTAINER and installs the build
# packages in it. It needs no Rust toolchain yet, so it can run beside other preparations: a build
# that comes before it is done waits for it.
#
# Optional environment variables:
#   LEGION_BUILD_SEQUENCE   Positive update sequence (overridden by --sequence).
#   LEGION_BUILD_REV        Git revision embedded in the app (defaults to git HEAD).
#   LEGION_APP_U22_CACHE    Host cache directory for the container's tauri-cli binary
#                           (default: ${XDG_CACHE_HOME:-$HOME/.cache}/legion-app-u22).
#   LEGION_APP_U22_CONTAINER  Name of a container to build in, started when it is missing and left
#                           running. Several builds can share one, which installs the build packages
#                           once. They take turns. Remove it with docker rm --force.
#
# Preview update keys are only forwarded when explicitly passed via --preview-key so
# ordinary release-keyed builds can never inherit LEGION_PREVIEW_UPDATE_KEY from the shell.
set -euo pipefail

die() {
  printf 'build-linux-app-bundles.sh: %s\n' "$1" >&2
  exit 1
}

SEQUENCE="${LEGION_BUILD_SEQUENCE:-}"
BUILD_LOG=""
PREVIEW_KEY=""
VERSION=""
BUNDLES="deb,appimage"
PREPARE=""

while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --sequence)
      [[ "$#" -ge 2 ]] || die "--sequence requires a value."
      SEQUENCE="$2"
      shift 2
      ;;
    --sequence=*)
      SEQUENCE="${1#--sequence=}"
      shift
      ;;
    --build-log)
      [[ "$#" -ge 2 ]] || die "--build-log requires a path."
      BUILD_LOG="$2"
      shift 2
      ;;
    --build-log=*)
      BUILD_LOG="${1#--build-log=}"
      shift
      ;;
    --preview-key)
      [[ "$#" -ge 2 ]] || die "--preview-key requires a path."
      PREVIEW_KEY="$2"
      shift 2
      ;;
    --preview-key=*)
      PREVIEW_KEY="${1#--preview-key=}"
      shift
      ;;
    --version)
      [[ "$#" -ge 2 ]] || die "--version requires a value."
      VERSION="$2"
      shift 2
      ;;
    --bundles)
      [[ "$#" -ge 2 ]] || die "--bundles requires a value."
      BUNDLES="$2"
      shift 2
      ;;
    --prepare)
      PREPARE=1
      shift
      ;;
    -h|--help)
      cat <<'EOF'
Usage: scripts/build-linux-app-bundles.sh [--sequence <YYYYMMDDHHMM>] [--build-log <path>] [--preview-key <pubkey.pem>] [--version <x.y.z>] [--bundles <deb,appimage>]
       scripts/build-linux-app-bundles.sh --prepare
EOF
      exit 0
      ;;
    *)
      die "Unknown argument: $1"
      ;;
  esac
done

CONTAINER="${LEGION_APP_U22_CONTAINER:-}"
[[ -z "$PREPARE" || -n "$CONTAINER" ]] || die "--prepare needs the container's name in LEGION_APP_U22_CONTAINER."

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd -P)"

DOCKER_CMD=(docker)
if ! docker info >/dev/null 2>&1; then
  if sudo -n docker info >/dev/null 2>&1; then
    DOCKER_CMD=(sudo docker)
  else
    die "Cannot reach the Docker daemon (neither 'docker' nor 'sudo -n docker' succeeded)."
  fi
fi

RUST_CHANNEL="$(awk -F'"' '/^channel[[:space:]]*=/ { print $2; exit }' "${REPO_ROOT}/rust-toolchain.toml")"
[[ -n "$RUST_CHANNEL" ]] || die "Could not read toolchain channel from rust-toolchain.toml."

RUSTUP_HOME_HOST="${RUSTUP_HOME:-$HOME/.rustup}"
TOOLCHAINS_DIR="${RUSTUP_HOME_HOST}/toolchains"
TOOLCHAIN="${RUST_CHANNEL}-x86_64-unknown-linux-gnu"
[[ -n "$PREPARE" || -x "${TOOLCHAINS_DIR}/${TOOLCHAIN}/bin/rustc" ]] || die "Expected Rust toolchain at ${TOOLCHAINS_DIR}/${TOOLCHAIN}; run 'rustup toolchain install' first."

CARGO_HOME_HOST="${CARGO_HOME:-$HOME/.cargo}"
# Docker would create what is missing as root.
mkdir -p "${TOOLCHAINS_DIR}" "${CARGO_HOME_HOST}/registry" "${CARGO_HOME_HOST}/git"

U22_CACHE="${LEGION_APP_U22_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/legion-app-u22}"
mkdir -p "${U22_CACHE}/tauri-cli" "${U22_CACHE}/cargo-home"
if [[ -n "$CONTAINER" ]]; then
  exec {LOCK}> "${U22_CACHE}/${CONTAINER}.lock"
  flock "$LOCK"
fi

BUILD_REV="${LEGION_BUILD_REV:-}"
if [[ -z "$BUILD_REV" ]] && command -v git >/dev/null 2>&1 \
  && git -C "$REPO_ROOT" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  BUILD_REV="$(git -C "$REPO_ROOT" rev-parse --short=12 HEAD 2>/dev/null || true)"
fi

BASE_VER="${VERSION:-$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' "${REPO_ROOT}/apps/legion-app/src-tauri/Cargo.toml")}"
[[ -n "$BASE_VER" ]] || die "Could not read version from apps/legion-app/src-tauri/Cargo.toml."

TAURI_CFG=""
if [[ -n "$SEQUENCE" ]]; then
  TAURI_CFG="$(node "${REPO_ROOT}/scripts/make-update-set.mjs" tauri-config --os linux --version "$BASE_VER" --sequence "$SEQUENCE")"
fi

HOST_UID="$(id -u)"
HOST_GID="$(id -g)"

[[ -n "$PREPARE" ]] || rm -rf "${REPO_ROOT}/apps/legion-app/src-tauri/target/release/bundle"

DOCKER_MOUNTS=(
  -v "${REPO_ROOT}:/workspace/legion-control"
  -v "${TOOLCHAINS_DIR}:/opt/toolchains:ro"
  -v "${CARGO_HOME_HOST}/registry:/opt/host-registry"
  -v "${CARGO_HOME_HOST}/git:/opt/host-git"
  -v "${U22_CACHE}:/u22-cache"
)

DOCKER_ENVS=(
  -e "HOST_UID=${HOST_UID}"
  -e "HOST_GID=${HOST_GID}"
  -e "TOOLCHAIN=${TOOLCHAIN}"
  -e "LEGION_BUILD_REV=${BUILD_REV}"
  -e "LEGION_BUILD_SEQUENCE=${SEQUENCE}"
  -e "TAURI_CFG=${TAURI_CFG}"
  -e "BUNDLES=${BUNDLES}"
)
# Only scripts/ci-throwaway.sh sets these overrides, for builds that nobody installs.
if [[ -n ${LEGION_DISPOSABLE_BUILD:-} ]]; then
  DOCKER_ENVS+=(-e LEGION_DISPOSABLE_BUILD -e CARGO_INCREMENTAL -e CARGO_PROFILE_RELEASE_LTO -e CARGO_PROFILE_RELEASE_CODEGEN_UNITS -e CARGO_PROFILE_RELEASE_OPT_LEVEL)
fi
if [[ -n "$PREVIEW_KEY" ]]; then
  [[ -f "$PREVIEW_KEY" ]] || die "Preview public key file does not exist: ${PREVIEW_KEY}"
  # A container that already runs takes no more mounts, but it has the cache.
  PREVIEW_KEY_FILE="preview-keys/$(sha256sum "$PREVIEW_KEY" | awk '{ print $1 }').pub.pem"
  install -Dm644 "$PREVIEW_KEY" "${U22_CACHE}/${PREVIEW_KEY_FILE}"
  DOCKER_ENVS+=(-e "LEGION_PREVIEW_UPDATE_KEY=/u22-cache/${PREVIEW_KEY_FILE}")
fi

CONTAINER_SETUP="$(cat <<'CONTAINER_EOF'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
export HOME=/home/me
mkdir -p "$HOME"
if [[ ! -e /opt/ready ]]; then
  sh /workspace/legion-control/scripts/retry-fetch.sh -- apt-get update -qq
  sh /workspace/legion-control/scripts/retry-fetch.sh --quiet -- apt-get install -y -qq --no-install-recommends ca-certificates curl
  # Over 400 packages, which one connection at times takes minutes for.
  LEGION_APT_CACHE=/opt/packages bash /workspace/legion-control/scripts/ci-apt.sh \
    build-essential \
    dpkg-dev \
    file \
    gstreamer1.0-alsa \
    gstreamer1.0-gl \
    gstreamer1.0-libav \
    gstreamer1.0-plugins-bad \
    gstreamer1.0-plugins-base \
    gstreamer1.0-plugins-good \
    gstreamer1.0-pulseaudio \
    libayatana-appindicator3-dev \
    libgtk-3-dev \
    librsvg2-dev \
    libssl-dev \
    libwebkit2gtk-4.1-dev \
    libxdo-dev \
    patchelf \
    pkg-config \
    squashfs-tools \
    xdg-utils
  ln -s "/opt/toolchains/${TOOLCHAIN}" /opt/rust
  touch /opt/ready
fi

# The AppImage tool compresses so hard that packing takes longer than compiling the app. That makes
# a download smaller, which does not matter for an image nobody downloads. Tauri uses the tool it
# finds in its cache, and this puts the one it would fetch there, told to be quick. The tool in turn
# would fetch the start of every image by itself, without trying twice.
quick_appimage_tool() {
  local tools="$HOME/.cache/tauri" tool=/opt/appimage-tool
  local plugin="$tools/linuxdeploy-plugin-appimage.AppImage"
  [[ ! -e "$plugin" ]] || return 0
  rm -rf "$tool"
  mkdir -p "$tools" "$tool"
  cd "$tool"
  curl --fail --silent --show-error --location --retry 4 --proto '=https' \
    --output tool.AppImage https://github.com/linuxdeploy/linuxdeploy-plugin-appimage/releases/download/continuous/linuxdeploy-plugin-appimage-x86_64.AppImage \
    --output runtime https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64
  chmod +x tool.AppImage
  ./tool.AppImage --appimage-extract >/dev/null
  local pack=squashfs-root/appimagetool-prefix/usr/bin/mksquashfs
  mv "$pack" "$pack-real"
  printf '#!/bin/sh\nexec "$0-real" "$@" -Xcompression-level 1\n' > "$pack"
  printf '#!/bin/sh\nLDAI_RUNTIME_FILE=%s/runtime exec %s/squashfs-root/AppRun "$@"\n' "$tool" "$tool" > "$plugin"
  chmod +x "$pack" "$plugin"
}
if [[ -n "${LEGION_DISPOSABLE_BUILD:-}" ]]; then
  (set -e; quick_appimage_tool)
  # For each of the 200 libraries in the image, dpkg is asked for its package, whose licence is then
  # added, and strip is run on what Debian has stripped. That took longer than compiling, too.
  export DISABLE_COPYRIGHT_FILES_DEPLOYMENT=1 NO_STRIP=1
fi
CONTAINER_EOF
)"
CONTAINER_SCRIPT="${CONTAINER_SETUP}
$(cat <<'CONTAINER_EOF'
cleanup_ownership() {
  chown -R "${HOST_UID}:${HOST_GID}" \
    /workspace/legion-control/apps/legion-app/src-tauri/target \
    /workspace/legion-control/apps/legion-app/dist \
    /opt/host-registry \
    /opt/host-git \
    /u22-cache 2>/dev/null || true
}
trap cleanup_ownership EXIT

export CARGO_HOME=/u22-cache/cargo-home
mkdir -p "${CARGO_HOME}"
# Reuse the host's registry cache without exposing host ~/.cargo/bin binaries
# (which may link against a newer host glibc than Ubuntu 22.04).
if [[ ! -L "${CARGO_HOME}/registry" ]]; then
  rm -rf "${CARGO_HOME}/registry"
  ln -s /opt/host-registry "${CARGO_HOME}/registry"
fi
if [[ ! -L "${CARGO_HOME}/git" ]]; then
  rm -rf "${CARGO_HOME}/git"
  ln -s /opt/host-git "${CARGO_HOME}/git"
fi
export PATH="/u22-cache/tauri-cli/bin:/opt/rust/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

if [[ "$(/u22-cache/tauri-cli/bin/cargo-tauri --version 2>/dev/null || true)" != "tauri-cli 2.12.6" ]]; then
  CARGO_HOME=/u22-cache/tauri-install-cargo sh /workspace/legion-control/scripts/retry-fetch.sh -- \
    cargo install tauri-cli --version =2.12.6 --locked --force --root /u22-cache/tauri-cli
fi

# The AppImage brings its own GStreamer, which cannot load the plugins of a newer system. Without an
# audio sink WebKit dies on the first song or video, so the image also carries what Legion plays.
export GSTREAMER_PLUGINS_DIR=/opt/media-plugins
rm -rf "$GSTREAMER_PLUGINS_DIR"
mkdir "$GSTREAMER_PLUGINS_DIR"
MEDIA_PLUGINS=(
  # Sound, picture and camera of this computer.
  alsa app audioconvert audiofx audioparsers audiorate audioresample autodetect coreelements
  debugutilsbad gio opengl playback pulseaudio typefindfunctions video4linux2 videoconvert
  videofilter videorate videoscale volume
  # Files and the formats in them.
  aom apetag avi flac flv icydemux id3demux isomp4 jpeg matroska mpegtsdemux mpg123 ogg opus
  opusparse subenc subparse theora videoparsersbad vorbis vpx wavparse
  # H.264, HEVC, AAC and AC-3: what phones, cameras and most films use.
  libav
)
for plugin in "${MEDIA_PLUGINS[@]}"; do
  cp "/usr/lib/x86_64-linux-gnu/gstreamer-1.0/libgst${plugin}.so" "$GSTREAMER_PLUGINS_DIR/"
done
# This libpulse starts a song that waited for 5 seconds 5 seconds late when PipeWire plays it. The
# system's own goes with its sound server.
export LINUXDEPLOY_EXCLUDED_LIBRARIES='libpulse*'

cd /workspace/legion-control/apps/legion-app
rm -rf src-tauri/target/release/bundle

export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=${HOME}=/build/home --remap-path-prefix=${CARGO_HOME}=/cargo --remap-path-prefix=/workspace/legion-control=/build"
export APPIMAGE_EXTRACT_AND_RUN=1

BUILD_ARGS=(build --bundles "$BUNDLES")
if [[ -n "${TAURI_CFG:-}" ]]; then
  BUILD_ARGS+=(--config "$TAURI_CFG")
fi

/u22-cache/tauri-cli/bin/cargo-tauri "${BUILD_ARGS[@]}"

# Refuse any glibc symbol newer than Ubuntu 22.04's glibc 2.35 so older Debian/Ubuntu systems stay supported.
BAD_GLIBC="$(readelf -V src-tauri/target/release/legion-app | grep -oE 'GLIBC_[0-9]+\.[0-9]+' | awk -F'[._]' '$2 > 2 || ($2 == 2 && $3 > 35)' | sort -u || true)"
if [[ -n "$BAD_GLIBC" ]]; then
  printf 'ERROR: legion-app binary requires glibc newer than 2.35:\n%s\n' "$BAD_GLIBC" >&2
  exit 1
fi
CONTAINER_EOF
)"

if [[ -n "$CONTAINER" ]]; then
  "${DOCKER_CMD[@]}" container inspect "$CONTAINER" >/dev/null 2>&1 ||
    "${DOCKER_CMD[@]}" run --detach --rm --init --name "$CONTAINER" \
      "${DOCKER_MOUNTS[@]}" ubuntu:22.04 sleep infinity >/dev/null
  RUN=(exec "${DOCKER_ENVS[@]}" "$CONTAINER")
else
  RUN=(run --rm "${DOCKER_MOUNTS[@]}" "${DOCKER_ENVS[@]}" ubuntu:22.04)
fi

if [[ -n "$PREPARE" ]]; then
  "${DOCKER_CMD[@]}" "${RUN[@]}" bash -c "$CONTAINER_SETUP"
elif [[ -n "$BUILD_LOG" ]]; then
  mkdir -p "$(dirname -- "$BUILD_LOG")"
  "${DOCKER_CMD[@]}" "${RUN[@]}" bash -c "$CONTAINER_SCRIPT" 2>&1 | tee "$BUILD_LOG"
else
  "${DOCKER_CMD[@]}" "${RUN[@]}" bash -c "$CONTAINER_SCRIPT"
fi

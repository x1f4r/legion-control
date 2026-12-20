#!/usr/bin/env bash
# Speed up disposable PR binaries. Keep --release, stripping, panic behavior and
# debug assertions as defined in the manifests. Never change published builds.
set -euo pipefail
[[ "$GITHUB_EVENT_NAME" == pull_request ]]
cat >> "$GITHUB_ENV" <<'ENV'
CARGO_PROFILE_RELEASE_LTO=off
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
CARGO_PROFILE_RELEASE_OPT_LEVEL=1
ENV

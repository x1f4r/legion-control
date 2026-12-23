#!/usr/bin/env bash
# Speed up release builds that nobody installs: those of a pull request, and those that only prove
# that one version replaces another. Keep --release, stripping, panic behavior and debug assertions
# as defined in the manifests. Never use this in a job that publishes what it builds.
set -euo pipefail
cat >> "$GITHUB_ENV" <<'ENV'
LEGION_DISPOSABLE_BUILD=1
CARGO_PROFILE_RELEASE_LTO=off
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
CARGO_PROFILE_RELEASE_OPT_LEVEL=1
ENV

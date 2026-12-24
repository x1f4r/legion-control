#!/usr/bin/env bash
# Speed up release builds that nobody installs: those of a pull request, and those that only prove
# that one version replaces another. Keep --release, stripping, panic behavior and debug assertions
# as defined in the manifests. What main packs may be handed out, so outside a pull request only a
# job that proves an update may use this, and says so with --update-test.
set -euo pipefail
if [[ "${GITHUB_EVENT_NAME:-}" != pull_request && "${1:-}" != --update-test ]]; then
  echo "ci-pr-profile.sh: this build may be handed out, so it keeps the release profile" >&2
  exit 1
fi
cat >> "$GITHUB_ENV" <<'ENV'
LEGION_DISPOSABLE_BUILD=1
CARGO_PROFILE_RELEASE_LTO=off
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
CARGO_PROFILE_RELEASE_OPT_LEVEL=1
ENV

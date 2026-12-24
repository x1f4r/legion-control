#!/usr/bin/env bash
# Speed up the release builds that nobody installs: those of a pull request or a push to main, and
# those that only prove that one version replaces another. Keep --release, stripping, panic behavior
# and debug assertions as defined in the manifests. What a run started by hand, the weekly run or a
# tag packs may be handed out, so there only a job that proves an update may use this, and says so
# with --update-test.
set -euo pipefail
case "${GITHUB_EVENT_NAME:-} ${GITHUB_REF_TYPE:-branch}" in
  'pull_request '* | 'push branch') ;;
  *)
    if [[ "${1:-}" != --update-test ]]; then
      echo "ci-throwaway.sh: this build may be handed out, so it keeps the release profile" >&2
      exit 1
    fi
    ;;
esac
cat >> "$GITHUB_ENV" <<'ENV'
LEGION_DISPOSABLE_BUILD=1
CARGO_PROFILE_RELEASE_LTO=off
CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
CARGO_PROFILE_RELEASE_OPT_LEVEL=0
ENV

#!/usr/bin/env bash
# Run something of a CI job beside the steps that follow:
#
#   scripts/ci-beside.sh start <name> <command> [arguments]
#   scripts/ci-beside.sh wait <name>
#
# `wait` prints what it said, in one piece, and ends as it did. For what mostly waits, since the
# steps that follow want the processor.
set -euo pipefail
[[ $# -ge 2 ]] || { echo "Usage: $0 start <name> <command> [arguments] | wait <name>" >&2; exit 2; }
action=$1
at="${RUNNER_TEMP:?}/beside-$2"
shift 2
case "$action" in
  start)
    rm -f "$at.status"
    # The status appears in one step, or `wait` could read it half written.
    # shellcheck disable=SC2016 # The shell it starts expands them.
    nohup bash -c 'at=$1; shift; status=0; "$@" || status=$?; echo "$status" > "$at.new"; mv "$at.new" "$at.status"' \
      beside "$at" "$@" > "$at.log" 2>&1 < /dev/null &
    echo $! > "$at.pid"
    ;;
  wait)
    pid=$(cat "$at.pid")
    until [[ -e "$at.status" ]]; do
      # Looked at again after the process is gone, since its last act is to leave the status.
      if ! kill -0 "$pid" 2>/dev/null && [[ ! -e "$at.status" ]]; then
        cat "$at.log"
        echo 'It was ended before it could say how it went.' >&2
        exit 1
      fi
      sleep 1
    done
    cat "$at.log"
    exit "$(cat "$at.status")"
    ;;
  *) echo "Unknown action: $action" >&2; exit 2 ;;
esac

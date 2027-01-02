#!/usr/bin/env bash
# net.sh and run.sh enter a network with this.
#
#   inside.sh on|root_on <machine> <command...>
#   inside.sh move|sleep|wake <machine>
#   inside.sh links
#   inside.sh case <name> [NAME=value...]
set -euo pipefail
# shellcheck source=bench.sh
source /run/bench/lib/bench.sh

command="$1"
shift
case "$command" in
  # To change the user makes the kernel forget that this is to end with the one who asked. Who has lost
  # its parent outside by then has the keeper as its parent, and not none at all.
  on) has_machine "$1"; become "$1" setpriv --pdeathsig TERM sh -c '[ "$PPID" = 0 ] || exit 143; exec env "$@"' - "${@:2}" ;;
  root_on) has_machine "$1"; become_root "$@" ;;
  move) net_move "$1" ;;
  sleep) net_sleep "$1" ;;
  wake) net_wake "$1" ;;
  links) wait_for_links ;;
  case) ;;
  *) die "unknown command '$command'" ;;
esac
[[ "$command" == case ]] || exit 0

CASE="$1"
shift
for setting in "$@"; do export "${setting?}"; done
export CASE

mkdir "$B/log"
# The measurements alone go to the output, and only those of a case that succeeds: a part of the runs
# would look like all of them. Whatever else a case prints is for the person watching.
exec 4>&1 1>&2 3>"$B/results"

# Whether the case ends well, fails or is told to stop by run.sh, which also ends the program this waits for.
# What it leaves in here goes with the network.
finished="" told=""
end() {
  trap '' TERM INT HUP PIPE
  trap - EXIT
  local log machine
  (set +e; case_teardown) || say "the teardown of '$CASE' failed"
  if [[ -n "$told" ]]; then exit 143; fi
  if [[ -z "$finished" ]]; then
    # A program that went on could write its log faster than this reads it.
    for machine in "${MACHINES[@]}" relay; do stop "$machine"; done
    for log in "$B/log"/*; do
      [[ -s "$log" ]] || continue
      echo "--- $(basename "$log")"
      tail -n 40 "$log"
    done
    echo "mesh-bench: the case '$CASE' failed in the profile '$PROFILE'"
    exit 1
  fi
  cat "$B/results" >&4
}

case_profiles() { return 0; }
case_setup() { :; }
case_run() { die "the case '$CASE' has no case_run"; }
case_teardown() { :; }
# shellcheck source=/dev/null
source "$B/cases/$CASE.sh"
case_profiles || { say "the case '$CASE' cannot run in the profile '$PROFILE'"; exit 3; }
trap end EXIT
# Ignored at once, as in run.sh. A case that gets PIPE has failed: what it writes to has ended, or its messages
# reach nobody.
trap 'trap "" TERM INT HUP PIPE; told=yes; exit 143' TERM INT HUP
trap 'trap "" TERM INT HUP PIPE; exit 1' PIPE
case_setup
case_run
finished=yes

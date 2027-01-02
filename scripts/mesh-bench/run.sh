#!/usr/bin/env bash
# Measure cases in a network of net.sh: run.sh <profile> <case>... [NAME=value...]
#
#   sudo scripts/mesh-bench/run.sh wan ssh-cold ssh-shared RUNS=30 >>results.jsonl
#
# Each measurement is one line of JSON on the output:
#
#   {"case": ..., "profile": ..., "metric": ..., "unit": ..., "n": ..., "p50": ..., "p95": ..., "max": ...}
#
# and everything else goes to the error output. A NAME=value is a setting of the case, such as RUNS;
# MACHINES=3 or 4 makes a larger network. Each case gets a new network, which goes when the case ends
# or the run is killed. It is 0 when every case was measured, 1 when one failed, and 3 when a case
# cannot run in this profile.
set -euo pipefail
HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
# shellcheck source=net.sh
source "$HERE/net.sh"

profile="" cases=() settings=() count=2
for argument in "$@"; do
  case "$argument" in
    MACHINES=*) count="${argument#*=}" ;;
    [A-Za-z_]*=*) settings+=("$argument") ;;
    -*) profile=""; break ;;
    *) if [[ -z "$profile" ]]; then profile="$argument"; else cases+=("$argument"); fi ;;
  esac
done
if [[ -z "$profile" || ${#cases[@]} -eq 0 ]]; then
  echo "Usage: run.sh <profile> <case>... [NAME=value...]" >&2
  echo "Cases: $(cd "$HERE/cases" && printf '%s ' *.sh | sed 's/\.sh / /g')" >&2
  exit 2
fi
needs
known "$profile"
[[ "$count" =~ ^[2-4]$ ]] || die "a network has 2 to 4 machines, not '$count'"
for name in "${cases[@]}"; do
  [[ -f "$HERE/cases/$name.sh" ]] || die "there is no case '$name'"
done
sweep

# The supervisor ends with this process, so the network goes even when nobody here is left to take it
# away.
name="$profile.$$" under_way=""
# If a case is under way, tell it to stop first, and wait for its teardown.
end() {
  trap '' TERM INT HUP PIPE
  exec 8<&-
  local group told="" _
  for _ in {1..250}; do
    if [[ -z "$under_way" ]] || ! kill -0 "$under_way" 2>/dev/null; then under_way=""; break; fi
    # Its whole group, as bash hears of a signal only when the program that it waits for has ended. The group
    # is there from the moment the case begins, and that may be still to come.
    if [[ -z "$told" ]] && group="$(pgrep -P "$under_way")" && kill -TERM -- "-$group" 2>/dev/null; then told=yes; fi
    sleep 0.02
  done
  if [[ -n "$under_way" ]]; then echo "run.sh: the case does not end, and its teardown may not have run to its end" >&2; fi
  down "$name"
}
trap end EXIT
# Ignored from here on and not only in `end`: a second one in between, as when a terminal is closed that `sudo`
# watches as well, would make bash leave `end` out. PIPE is among them because Ctrl-C also ends a `tee` that
# takes the messages.
trap 'trap "" TERM INT HUP PIPE; exit 143' TERM INT HUP PIPE

status=0
for name_of_case in "${cases[@]}"; do
  # A new one, as the routers of the last one remember who has sent something to whom, and let in what
  # comes back. Nobody else has this name, but somebody may be looking for what others have left.
  until take "$STATE/$name"; do sleep 0.02; done
  begin "$name" "$profile" "$count" "$$"
  await "$name"
  result=0
  # Not in the foreground, where a signal would wait for the end of the case.
  (enter "$name" case "$name_of_case" ${settings[@]+"${settings[@]}"}) &
  under_way="$!"
  wait "$under_way" || result=$?
  under_way=""
  down "$name"
  if ((result == 3 && status == 0)); then status=3; elif ((result != 0 && result != 3)); then status=1; fi
done
exit "$status"

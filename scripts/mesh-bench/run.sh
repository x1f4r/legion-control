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
name="$profile.$$"
trap 'exec 8<&-; down "$name"' EXIT
trap 'exit 143' TERM INT HUP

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
  wait "$!" || result=$?
  down "$name"
  if ((result == 3 && status == 0)); then status=3; elif ((result != 0 && result != 3)); then status=1; fi
done
exit "$status"

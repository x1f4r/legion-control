# shellcheck shell=bash
# How often programs of this system wake up, and how much of a CPU they take, while nobody uses them.
# WATCH_<name>=<programs> for each group of programs, TIME=600 (seconds) RUNS=1. All groups are
# watched at the same time, on the host or in any network of the bench (see lib/wakeups.py):
#
#   run.sh wan wakeups WATCH_mesh="legion guard,legion node run" WATCH_tailscaled=tailscaled

case_run() {
  local name programs=() metrics=()
  for name in "${!WATCH_@}"; do
    programs+=("${!name}")
    name="${name#WATCH_}"
    metrics+=("$name-voluntary" 1/min "$name-involuntary" 1/min "$name-cpu" %)
  done
  ((${#programs[@]})) || die "say what to watch: WATCH_mesh='legion guard,legion node run' WATCH_tailscaled=tailscaled"
  python3 -I "$B/lib/wakeups.py" --proc "$B/host/proc" --seconds "${TIME:-600}" --runs "${RUNS:-1}" -- "${programs[@]}" |
    report "${metrics[@]}"
}

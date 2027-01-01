# shellcheck shell=bash
# `ssh tower true` on a new connection each time. RUNS=20
source "$B/lib/ssh.sh"

case_profiles() { ssh_profiles; }
case_setup() { ssh_setup; }
case_run() {
  on laptop python3 -I "$B/lib/measure.py" command --runs "${RUNS:-20}" -- "${SSH[@]}" tower true |
    report time ms sent B received B
}

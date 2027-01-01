# shellcheck shell=bash
# `ssh tower true` over a connection that is open (ControlMaster). RUNS=50
source "$B/lib/ssh.sh"

case_profiles() { ssh_profiles; }
case_setup() { ssh_setup; ssh_share; }
case_run() {
  on laptop python3 -I "$B/lib/measure.py" command --runs "${RUNS:-50}" -- "${SSH[@]}" "${SHARED[@]}" tower true |
    report time ms sent B received B
}

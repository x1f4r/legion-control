# shellcheck shell=bash
# Ctrl-C while `yes` floods a terminal over ssh: from the key to the prompt. A new connection for each
# run, and as long a flood as it takes to fill the queues. RUNS=10 FLOOD=6 (seconds, at least 2)
source "$B/lib/ssh.sh"

case_profiles() { ssh_profiles; }
case_setup() {
  ssh_setup
  echo "PS1='PROMPT> '" >"$B/home/tower/prompt"
}
case_run() {
  on laptop python3 -I "$B/lib/measure.py" interrupt --runs "${RUNS:-10}" --flood "${FLOOD:-6}" -- \
    "${SSH[@]}" -tt tower "bash --noprofile --rcfile /run/me/prompt -i" | report prompt ms
}

# shellcheck shell=bash
# rsync -az over a new ssh connection into an empty folder. RUNS=3 SETS="tiny tree big" (see lib/data.py)
source "$B/lib/ssh.sh"
source "$B/lib/copy.sh"

case_profiles() { ssh_profiles; }
case_setup() { copy_setup; }
case_run() { copy_run rsync -az -e "${SSH[*]}" data/{}/ tower:copy/{}/; }

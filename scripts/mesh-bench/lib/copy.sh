# shellcheck shell=bash
# What the copy cases have in common: the files, and a check that they arrived.

# The sets of data.py to copy.
read -ra SETS <<<"${SETS:-tiny tree big}"

copy_setup() {
  ssh_setup
  say "making the files: ${SETS[*]}"
  on laptop python3 -I "$B/lib/data.py" data "${SETS[@]}"
}

# copy_run <command...>: copy each set from data/<set> on laptop to copy/<set> on tower, RUNS times,
# each time into an empty folder. {} in the command stands for the name of the set.
copy_run() {
  local set run rows part
  for set in "${SETS[@]}"; do
    rows=""
    for ((run = 0; run < ${RUNS:-3}; run++)); do
      rm -rf "$B/home/tower/copy"
      on tower mkdir -p "copy/$set"
      rows+="$(on laptop python3 -I "$B/lib/measure.py" command --runs 1 --warm 0 -- "${@//\{\}/$set}")"$'\n'
      part="$(diff -rq "$B/home/laptop/data/$set" "$B/home/tower/copy/$set" 2>&1 | head -5)" || true
      [[ -z "$part" ]] || die "the copy of '$set' is not the same: $part"
    done
    report "$set" ms "$set-sent" B "$set-received" B <<<"$rows"
  done
}

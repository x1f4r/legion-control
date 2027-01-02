# shellcheck shell=bash
# What cases that send a steady stream of UDP have in common: a server on tower at UDP_PORT, and the
# measurement on laptop against that or against a forwarded port that leads there.
#
# MBITS=20 and SIZE=1200 (bytes) are the content of the stream and of a packet, TIME=300 is seconds,
# DIRECTIONS="down up" says from tower to laptop first and then back, and RUNS=1.

UDP_PORT=5000
read -ra DIRECTIONS <<<"${DIRECTIONS:-down up}"

# Whether the lines are fast enough, with the headers and a tenth to spare.
udp_fits() { awk -v rate="$RATE" -v mbits="${MBITS:-20}" -v size="${SIZE:-1200}" 'BEGIN { exit !(mbits * (size + 42) / size <= rate * 0.9) }'; }

udp_serve() {
  # As root, so that the system does not limit the memory for packets that wait for the program.
  start_root tower udp python3 -I "$B/lib/udp.py" serve "$UDP_PORT"
}

# udp_run <host> <port>
udp_run() {
  local direction
  for direction in "${DIRECTIONS[@]}"; do
    say "$direction: ${MBITS:-20} Mbit/s for ${TIME:-300} s"
    root_on laptop python3 -I "$B/lib/udp.py" measure "$direction" "$1" "$2" --mbits "${MBITS:-20}" \
      --seconds "${TIME:-300}" --size "${SIZE:-1200}" --runs "${RUNS:-1}" |
      report "$direction-lost" % "$direction-disordered" packets "$direction-delay" ms "$direction-delay-p99" ms
  done
}

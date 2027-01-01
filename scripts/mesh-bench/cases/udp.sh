# shellcheck shell=bash
# A steady stream of UDP between tower and laptop, as a game or a call sends it: what is lost, what comes
# out of order, and the delay. MBITS=20 TIME=300 (seconds) SIZE=1200 DIRECTIONS="down up" RUNS=1
source "$B/lib/udp.sh"

# Where tower can be reached without a hole in a router, and the stream fits.
case_profiles() { [[ "$WAY" == switch || "$WAY" == public || "$WAY" == move ]] && udp_fits; }
case_setup() {
  udp_serve
  wait_udp laptop tower "$UDP_PORT"
}
case_run() { udp_run tower "$UDP_PORT"; }

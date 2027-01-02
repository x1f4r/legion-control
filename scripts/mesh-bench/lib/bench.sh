# shellcheck shell=bash
# What a case can use. This runs inside the network, as root and beside the machines; net.sh has
# built it. README.md describes the functions for somebody who writes a case.

B=/run/bench
# PROFILE, WAY, RATE (Mbit/s), RTT (ms), LOSS (%), MACHINES and the account of the machines.
# shellcheck source=/dev/null
source "$B/settings"
export PROFILE

die() { echo "mesh-bench: $*" >&2; exit 1; }
say() { echo "mesh-bench: $*" >&2; }
has_machine() { [[ " ${MACHINES[*]} relay " == *" $1 "* ]] || die "there is no machine '$1' in this network; there are: ${MACHINES[*]} relay"; }

# Become a program of a machine: in its network, with its host name and home, and among the
# processes that sleep and end together. A case runs in the background, where bash ignores Ctrl-C for
# all that it starts.
become_root() {
  local machine="$1"
  shift
  has_machine "$machine"
  echo 0 >"$CGROUP/$machine/cgroup.procs"
  exec nsenter --net="/run/netns/$machine" --mount="$B/ns/$machine.mnt" --uts="$B/ns/$machine.uts" -- \
    env -i --default-signal=INT,QUIT -C /run/me HOME=/run/me USER=root LOGNAME=root SHELL=/bin/bash TMPDIR=/run/me/tmp TERM="${TERM:-xterm-256color}" \
    LANG=C.UTF-8 PATH="$B/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" PROFILE="$PROFILE" "$@"
}
become() {
  local machine="$1"
  shift
  become_root "$machine" USER=me LOGNAME=me setpriv --reuid="$BENCH_UID" --regid="$BENCH_GID" --clear-groups "$@"
}

# on <machine> [NAME=value...] <command...>: run it as `me` in its home and wait for it.
on() { (become "$1" env "${@:2}"); }
root_on() { (become_root "$@"); }

# start <machine> <label> [NAME=value...] <command...>: leave it running until the case is over.
# What it prints is shown if the case fails.
start() { (become "$1" env "${@:3}") </dev/null >"$B/log/$1-$2" 2>&1 & disown; }
start_root() { (become_root "$1" "${@:3}") </dev/null >"$B/log/$1-$2" 2>&1 & disown; }

# stop <machine>: end every program of a machine. Its system lives on and says goodbye for them.
stop() {
  has_machine "$1"
  echo 1 >"$CGROUP/$1/cgroup.kill"
  local _
  for _ in {1..250}; do grep -q '^populated 0' "$CGROUP/$1/cgroup.events" && return 0; sleep 0.02; done
  die "programs of '$1' do not end"
}

# The address a machine has itself, and the one the others reach it at, or its router.
address_of() { cut -d' ' -f1 "$B/ns/$1.address"; }
reach_of() { cut -d' ' -f2 "$B/ns/$1.address"; }

# Put a program where every machine finds it by name.
bring() {
  [[ -f "$1" && -x "$1" ]] || die "'$1' is not a program"
  install -m 755 "$1" "$B/bin/${2:-$(basename "$1")}"
}

# wait_tcp <from> <host> <port>: until somebody answers there, 10 seconds at most.
wait_tcp() { on "$1" python3 -I "$B/lib/probe.py" wait "$2" "$3" >/dev/null || die "nobody answers at $2 port $3, asked from $1"; }

# wait_udp <from> <host> <port>: the same for UDP. Every QUIC server answers, and no connection begins.
wait_udp() { on "$1" python3 -I "$B/lib/probe.py" wait-udp "$2" "$3" >/dev/null || die "nobody answers at $2 UDP port $3, asked from $1"; }

# wait_for_links [space...]: until every device there, or anywhere, that is plugged in passes packets.
# The kernel notices a cable a moment after it was plugged in, and drops what gets there before.
wait_for_links() {
  local space waiting="" _
  if (($# == 0)); then
    # shellcheck disable=SC2046
    set -- $(ip netns list | cut -d' ' -f1)
  fi
  for _ in {1..250}; do
    waiting="$(for space in "$@"; do
      ip -n "$space" -d -o link show up | awk -v space="$space" '/LOWER_UP/ && !/LOOPBACK/ &&
        (!/ state UP / || (/ bridge_slave / && !/ bridge_slave state forwarding /)) { sub(/@.*|:$/, "", $2); print space ":" $2 }'
    done)"
    [[ -n "$waiting" ]] || return 0
    sleep 0.02
  done
  die "no packets pass these devices: ${waiting//$'\n'/ }"
}

# forget_questions: whoever has asked for the hardware address of a neighbour that was not there asks anew
# with its next packet, and not a second after the last time. A real machine makes itself known when it
# comes into a network.
forget_questions() {
  local space
  # It fails if one of them has just been answered or given up, and then there is nothing to forget.
  for space in $(ip netns list | cut -d' ' -f1); do ip -n "$space" neigh flush nud incomplete 2>/dev/null || true; done
}

# <rows> | report <metric> <unit> [<metric> <unit>...]: one line of JSON for each column. They are
# printed once the whole case has succeeded.
report() { python3 -I "$B/lib/report.py" "$CASE" "$PROFILE" "$@" >&3; }

# The laptop leaves its network and is in the other one at once, with a new address and behind another
# router. Again: back.
net_move() {
  [[ "$WAY" == move ]] || die "only the profile move has a second network for the laptop"
  has_machine "$1"
  [[ "$1" == laptop ]] || die "only the laptop can move"
  local from=eth0 to=wlan0 address=192.168.50.12 gateway=192.168.50.1 reach=198.51.100.20
  if [[ -n "$(ip -n laptop -4 -o addr show dev wlan0)" ]]; then
    from=wlan0 to=eth0 address=192.168.10.12 gateway=192.168.10.1 reach=198.51.100.12
  fi
  ip -n laptop -batch - <<COMMANDS
addr flush dev $from
link set $from down
link set $to up
addr add $address/24 dev $to
route replace default via $gateway dev $to
COMMANDS
  echo "$address $reach" >"$B/ns/laptop.address"
  wait_for_links laptop laptop-router cafe-router
  forget_questions
}

# A machine falls asleep: none of its programs runs on, and nothing gets in or out, as on a laptop
# with its lid closed. Its clocks go on, which they would not on a laptop that is suspended.
net_sleep() {
  has_machine "$1"
  local device rules="" _
  for device in $(ip -n "$1" -o link show type veth | awk -F': ' '{ sub(/@.*/, "", $2); print $2 }'); do
    rules+="chain in-$device { type filter hook ingress device \"$device\" priority 0; policy drop; }"$'\n'
    rules+="chain out-$device { type filter hook egress device \"$device\" priority 0; policy drop; }"$'\n'
  done
  ip netns exec "$1" nft -f - <<<"table netdev asleep {"$'\n'"$rules}"
  echo 1 >"$CGROUP/$1/cgroup.freeze"
  for _ in {1..250}; do grep -q '^frozen 1' "$CGROUP/$1/cgroup.events" && return 0; sleep 0.02; done
  die "programs of '$1' do not fall asleep"
}
net_wake() {
  has_machine "$1"
  if ip netns exec "$1" nft list table netdev asleep >/dev/null 2>&1; then
    ip netns exec "$1" nft delete table netdev asleep
    forget_questions
  fi
  echo 0 >"$CGROUP/$1/cgroup.freeze"
}

# Every machine as it was when the network came up.
start_over() {
  local machine
  for machine in "${MACHINES[@]}" relay; do
    stop "$machine"
    net_wake "$machine"
    find "$B/home/$machine" -mindepth 1 -delete
    install -d -m 755 -o "$BENCH_UID" -g "$BENCH_GID" "$B/home/$machine/tmp"
  done
  rm -rf "${B:?}/bin" && mkdir "$B/bin"
  if [[ "$WAY" == move && "$(address_of laptop)" != 192.168.10.* ]]; then net_move laptop; fi
}

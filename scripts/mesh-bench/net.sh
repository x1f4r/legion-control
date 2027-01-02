#!/usr/bin/env bash
# A network of two to four machines inside this one, for the mesh bench. Linux only, needs root.
#
#   net.sh up <profile> [machines]           build it (2 machines unless told otherwise, 4 at most)
#   net.sh down [profile]                    take it away; without a name, every one that `up` built
#   net.sh list                              the ones that are up
#   net.sh exec <profile> [--root] <machine> <command...>   run a program on a machine
#   net.sh move <profile>                    take the laptop to its other network (profile move)
#   net.sh sleep|wake <profile> <machine>    freeze all programs of a machine and cut it off; undo it
#
# The machines are tower, laptop, pi and nas, and there is the place for a relay, `relay`. The
# profiles are in profiles.conf, and README.md says what each part is.
#
# Nothing here touches the network of the host. One process, the keeper, is the first of its own
# network, mount and process namespaces, and everything is built inside them: when the keeper ends,
# for whatever reason, the kernel ends every program in there and takes the network with them. What
# is left on the host are an empty directory in /run and empty control groups. A supervisor beside
# the keeper removes those, and should that be killed too, the next `up` or `down` does.
set -euo pipefail

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
STATE=/run/legion-probe-bench
CGROUPS=/sys/fs/cgroup/legion-probe-bench
ALL_MACHINES=(tower laptop pi nas)

die() { echo "net.sh: $*" >&2; exit 1; }
usage() { sed -n '4,9p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,3\}//' >&2; exit 2; }

# --- On the host: finding, starting and ending a bench ---------------------------------------------

needs() {
  [[ "$(uname -s)" == Linux ]] || die "this needs Linux network namespaces"
  [[ "$(id -u)" == 0 ]] || die "this needs root: sudo $0 ..."
  local tool missing=()
  for tool in ip tc nft unshare nsenter setpriv setsid flock pgrep ping python3; do
    command -v "$tool" >/dev/null || missing+=("$tool")
  done
  ((${#missing[@]} == 0)) || die "not installed: ${missing[*]}"
  [[ -f /sys/fs/cgroup/cgroup.controllers ]] || die "this needs the unified control groups (cgroup v2)"
  local place
  for place in /run /sys/fs/cgroup; do
    [[ -w "$place" ]] || die "$place cannot be written here; a network needs a place in it for as long as it is up"
  done
  # The kernel loads its modules by itself, but the kernels of some clouds come without this one.
  if [[ ! -d /sys/module/sch_netem ]] && command -v modprobe >/dev/null && ! modprobe -qn sch_netem; then
    die "this kernel has no module sch_netem; on Ubuntu it is in the package linux-modules-extra-$(uname -r)"
  fi
}

# The line of a profile in profiles.conf: rate, rtt, loss, queue, way.
profile_line() { awk -v name="$1" '$1 == name { print $2, $3, $4, $5, $6; found = 1 } END { exit !found }' "$HERE/profiles.conf"; }
known() {
  profile_line "$1" >/dev/null || die "there is no profile '$1'; there are: $(awk '!/^#/ && NF { printf "%s%s", sep, $1; sep = ", " }' "$HERE/profiles.conf")"
}

# Take the directory of a bench, made if need be. Who holds it on descriptor 8 is the only one to
# build that bench or to clear up after it. If somebody else does, this fails at once.
take() {
  local _ problem=""
  for _ in {1..50}; do
    # Somebody may be removing the directory above it.
    if ! problem="$(mkdir -p "$1" 2>&1)"; then sleep 0.02; continue; fi
    { exec 8<"$1"; } 2>/dev/null || continue
    flock -n 8 || { exec 8<&-; return 1; }
    # The one before may just have removed the directory under this name.
    [[ "$(stat -Lc %i /proc/self/fd/8)" == "$(stat -c %i "$1" 2>/dev/null)" ]] && return 0
  done
  die "$1 cannot be made${problem:+: $problem}"
}
# Whether somebody has taken it. To ask takes the lock for a moment as well, but only with others who
# ask. Opened here, because flock would make a file under a name that has just gone.
held() { (exec 2>/dev/null; [[ -d "$1" ]] && exec 9<"$1" && ! flock -n -s 9); }

# The control groups of a bench, with every program that may still be in them. Each bench has a name of
# its own for them, as another container on this system may have one of the same profile.
remove_groups() {
  local group groups
  groups="$(cat "$STATE/$1/groups" 2>/dev/null)" || return 0
  [[ "$groups" == "$CGROUPS".* && -d "$groups" ]] || return 0
  echo 1 >"$groups/cgroup.kill" || true
  for group in "$groups"/*/ "$groups/"; do
    [[ -d "$group" ]] || continue
    for _ in {1..100}; do rmdir "$group" 2>/dev/null && break; sleep 0.02; done
  done
}

# What a supervisor that was killed has left of a bench.
sweep() {
  local directory name
  for directory in "$STATE"/*/; do
    [[ -d "$directory" ]] || continue
    name="$(basename "$directory")"
    (take "$STATE/$name" || exit 0; remove_groups "$name"; rm -rf "${STATE:?}/$name")
  done
  rmdir "$STATE" 2>/dev/null || true
}

# The supervisor or the keeper of a bench. A file alone is not enough: whoever wrote it may have been
# killed, and its number given to a program that has nothing to do with this.
process_of() {
  local number
  number="$(cat "$STATE/$1/$2" 2>/dev/null)" && grep -qsxz -- "$3" "/proc/$number/cmdline" && echo "$number"
}
# The process to enter a bench by, once it is built.
keeper() { [[ -s "$STATE/$1/ready" ]] && held "$STATE/$1" && process_of "$1" keeper __keep; }

# Build a bench in the directory this process has just taken. A supervisor does it, and has the
# directory from here on: with that it is decided who builds before anybody can wait for it or take it
# down. What the supervisor has to complain about goes into the log.
begin() {
  local name="$1" start=(setsid)
  # One that has an owner hears of its end from the kernel.
  if (($# == 4)); then start=(setpriv --pdeathsig TERM setsid); fi
  remove_groups "$name"
  rm -rf "${STATE:?}/$name"/*
  # Its own session, so that closing the terminal or Ctrl-C in it leaves the network alone.
  "${start[@]}" bash "$HERE/net.sh" __supervise "$@" </dev/null >"$STATE/$name/log" 2>&1 &
  exec 8<&-
}

# Wait for a bench while somebody builds it, and say why if it does not come up.
await() {
  local directory="$STATE/$1" _
  for _ in {1..1200}; do
    if keeper "$1" >/dev/null; then return 0; fi
    if [[ -s "$directory/failed" ]] || ! held "$directory"; then break; fi
    sleep 0.025
  done
  echo "net.sh: the network '$1' did not come up:" >&2
  if [[ -s "$directory/log" ]]; then cat "$directory/log" >&2; else echo "it was taken down or killed meanwhile" >&2; fi
  down "$1"
  return 1
}

up() {
  local profile="$1" machines="${2:-2}" _
  known "$profile"
  [[ "$machines" =~ ^[2-4]$ ]] || die "a network has 2 to 4 machines, not '$machines'"
  sweep
  # Whoever takes the directory builds, and everybody else waits for that.
  for _ in {1..1200}; do
    if keeper "$profile" >/dev/null; then break; fi
    if take "$STATE/$profile"; then
      begin "$profile" "$profile" "$machines"
      await "$profile" || exit 1
      break
    fi
    if [[ -s "$STATE/$profile/failed" ]]; then await "$profile" || exit 1; fi
    sleep 0.025
  done
  keeper "$profile" >/dev/null || die "the network '$profile' is not up"
  [[ "$(cat "$STATE/$profile/machines")" == "$machines" ]] || die "'$profile' is up with another number of machines; take it down first"
}

down() {
  local number
  for _ in {1..500}; do
    # Who has it after that builds another one.
    if ! held "$STATE/$1"; then sweep; return 0; fi
    # It may have taken the directory just now, and not have written its number yet.
    if number="$(process_of "$1" supervisor __supervise)"; then kill -USR1 "$number" 2>/dev/null || true; fi
    sleep 0.02
  done
  die "the supervisor of '$1' does not end"
}

# Enter a bench and run one of the commands of lib/inside.sh there. Should this side be killed, the
# one inside is told, too. A case is not on the terminal: Ctrl-C there is for run.sh, which tells the case. And
# what is sent to all that belong to run.sh leaves this side alone, so that it lasts as long as the case. Ctrl-C
# is named with the others, as only some versions of bash keep it from a program in the background.
enter() {
  local target session=()
  target="$(keeper "$1")" || die "'$1' is not up; net.sh up $1"
  shift
  if [[ "$1" == case ]]; then
    trap '' TERM HUP INT
    session=(env "--default-signal=TERM,HUP,INT" setsid)
  fi
  exec setpriv --pdeathsig TERM nsenter --target "$target" --net --mount --uts --pid -- \
    setpriv --pdeathsig TERM "${session[@]}" bash /run/bench/lib/inside.sh "$@"
}

# The supervisor: starts the keeper, and clears up after it. It has got the directory from `begin`.
# With an owner it ends with that process, which may be gone before this line. `down` tells it by a signal of
# its own: what others send may be for the whole run, as from `systemctl stop`, and then the owner needs the
# network until its case has been torn down.
supervise() {
  # Not local: when a command fails, the trap runs after this function has ended.
  name="$1" profile="$2" machines="$3" owner="${4:-}" directory="$STATE/$1" told=""
  clear_up() {
    trap '' USR1 TERM INT HUP
    if [[ -z "$told" && ! -s "$directory/ready" ]]; then echo failed >"$directory/failed" || true; fi
    # The keeper first. It may have begun a moment ago and not be in its group yet, and would be missed
    # there. By its number as a job, as its process number may already be that of another program.
    if kill -KILL %1 2>/dev/null; then wait %1 2>/dev/null || true; fi
    remove_groups "$name"
    # A network that failed to build stays readable until somebody has asked why.
    if [[ -s "$directory/failed" ]]; then sleep 2; fi
    rm -rf "${directory:?}"
    rmdir "$STATE" 2>/dev/null || true
  }
  # Whether there is a network, and the owner is still there. The second field after the name is the parent.
  needed() {
    local parent
    [[ -s "$directory/ready" ]] && read -r _ _ _ parent _ <"/proc/$$/stat" && [[ "$parent" == "$owner" ]]
  }
  # Ignored before `exit`, or a second one in between would make bash leave `clear_up` out.
  leave() { trap '' USR1 TERM INT HUP; told=yes; exit 143; }
  trap clear_up EXIT
  trap leave USR1
  trap 'needed || leave' TERM INT HUP
  [[ -z "$owner" || "$PPID" == "$owner" ]] || { told=yes; exit 1; }
  echo "$$" >"$directory/supervisor"
  echo "$machines" >"$directory/machines"
  local machine outside groups="$CGROUPS.${name}_$$_$RANDOM"
  echo "$groups" >"$directory/groups"
  outside="$(readlink /proc/self/ns/net)"
  for machine in "${ALL_MACHINES[@]:0:machines}" relay keeper; do mkdir -p "$groups/$machine"; done
  : >"$directory/ready"
  # shellcheck disable=SC2016
  setpriv --pdeathsig KILL bash -c '[[ "$PPID" == "$1" ]] && echo 0 >"$2/cgroup.procs" && shift 2 && exec "$@"' - \
    "$$" "$groups/keeper" \
    unshare --net --mount --uts --pid --fork --kill-child=KILL --propagation private \
    bash "$HERE/net.sh" __keep "$groups" "$profile" "$machines" "$outside" 8<&- 7>"$directory/ready" &
  local parent=$!
  until pgrep -P "$parent" -f -- __keep >"$directory/keeper.new"; do
    kill -0 "$parent" 2>/dev/null || break
    sleep 0.01
  done
  mv "$directory/keeper.new" "$directory/keeper"
  # A signal ends `wait`, also one that changes nothing.
  while kill -0 "$parent" 2>/dev/null; do wait "$parent" || true; done
}

# --- Inside the namespaces: the keeper builds the network ------------------------------------------

B=/run/bench

# What leaves this device waits its turn and takes the time its size needs. More than QUEUE packets do
# not fit.
narrow() { tc -n "$1" qdisc replace dev "$2" root netem rate "${RATE}mbit" limit "$QUEUE"; }
# What leaves this device travels, and may get lost. Any number of packets can be on the way.
far_away() { tc -n "$1" qdisc replace dev "$2" root netem delay "${DELAY}us" loss "${LOST}%" limit 1000000; }

space() {
  ip netns add "$1"
  # Before the first link: no IPv6 on any of them, so that no packet takes a way the profile does
  # not know. The loopback device keeps it.
  ip netns exec "$1" sysctl -qw net.ipv6.conf.default.disable_ipv6=1 2>/dev/null || true
  # A new namespace takes these from the host, where somebody may have tuned them.
  ip netns exec "$1" sysctl -qw net.ipv4.ip_forward=0 net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.default.rp_filter=0 \
    net.ipv4.tcp_congestion_control=cubic net.ipv4.tcp_no_metrics_save=1 net.ipv4.tcp_keepalive_time=7200
  ip -n "$1" link set lo up
}

# cable <space> <device> <space> <device>. Packets cross it as they would a wire: none is larger
# than 1500 bytes, as it would be counted, delayed and lost in one piece. Every end has a number of its
# own in the whole network: if both had the same, the kernel would take one for a device without another
# end, and would let up to a second pass before it notices that the cable has been plugged in.
CABLE_ENDS=100
cable() {
  CABLE_ENDS=$((CABLE_ENDS + 2))
  ip link add "$2" netns "$1" index "$CABLE_ENDS" mtu 1500 type veth peer name "$4" netns "$3" index "$((CABLE_ENDS + 1))" mtu 1500
  ip -n "$1" link set "$2" gso_max_segs 1
  ip -n "$3" link set "$4" gso_max_segs 1
}

switch() {
  space "$1"
  ip -n "$1" link add bridge type bridge stp_state 0 forward_delay 0 mcast_snooping 0
  ip -n "$1" link set bridge up
}
plug() { ip -n "$1" link set "$2" master bridge up; }

# The numbers in a list such as 0-3,8,10-11, one on each line.
numbers() { local part; for part in ${1//,/ }; do seq "${part%-*}" "${part#*-}"; done; }

# One processor takes in all that arrives here, at the other end of a queue that several feed. A queue
# lets a packet go on the processor that has put it in. While that has other work, the next packet, from
# another one, overtakes. Behind this place all stay on one processor, in order, also in later queues.
# Only where it takes that: each time costs a packet the moment in which another processor wakes up. And
# what a program sends would pile up there, and be more at once than the first queue holds.
in_order() {
  local index processor mask
  index="$(ip netns exec "$1" cat "/sys/class/net/$2/ifindex")"
  # The ends of the cables take turns.
  processor="${PROCESSORS[index % ${#PROCESSORS[@]}]}"
  # A mask in groups of 32 bits, as the kernel wants it.
  printf -v mask '%x' $((1 << processor % 32))
  for ((index = processor / 32; index > 0; index--)); do mask+=,00000000; done
  # It also takes the mask of a processor that it cannot use, and does nothing then.
  # shellcheck disable=SC2016
  ip netns exec "$1" bash -euc 'echo "$1" >"$2"; grep -q "[1-9a-f]" "$2"' - "$mask" "/sys/class/net/$2/queues/rx-0/rps_cpus" ||
    die "processor $processor does not take in the packets that arrive at $2 of $1"
}

# The line from a router to the internet. Each direction first has to get through at its rate and then
# travels, in two places, so that a queue fills with what waits alone.
line() {
  switch "$1-line"
  cable "$1" wan0 "$1-line" home
  cable "$1-line" net internet "$1"
  plug "$1-line" home
  plug "$1-line" net
  plug internet "$1"
  narrow "$1" wan0
  in_order "$1-line" home
  far_away "$1-line" net
  narrow internet "$1"
  in_order "$1-line" net
  far_away "$1-line" home
}

# A port of the switch of a local network does both in one place. The way is so short that what is on it
# takes next to nothing from the queue.
port() {
  tc -n internet qdisc replace dev "$1" root netem delay "${DELAY}us" loss "${LOST}%" rate "${RATE}mbit" limit "$QUEUE"
  in_order "$1" eth0
}

# A router with the address $2 on the internet, for the network of the gateway $4 with the machine
# $5 at its device $6.
router() {
  local name="$1" outside="$2" kind="$3" gateway="$4" machine="$5" device="$6" random=""
  space "$name"
  ip netns exec "$name" sysctl -qw net.ipv4.ip_forward=1
  line "$name"
  ip -n "$name" addr add "$outside/24" dev wan0
  ip -n "$name" link set wan0 up
  cable "$name" lan0 "$machine" "$device"
  ip -n "$name" addr add "$gateway" dev lan0
  ip -n "$name" link set lan0 up
  [[ "$kind" != public ]] || return 0
  if [[ "$kind" == strict ]]; then random=fully-random; fi
  local out='iifname "lan0" oifname "wan0" accept'
  if [[ "$kind" == web ]]; then out='iifname "lan0" oifname "wan0" tcp dport 443 accept'; fi
  ip netns exec "$name" nft -f - <<RULES
table ip router {
  chain out { type nat hook postrouting priority srcnat; oifname "wan0" masquerade $random; }
  chain forward {
    type filter hook forward priority filter; policy drop;
    ct state established,related accept
    ct status dnat accept
    $out
  }
  # A stranger hears nothing, not even that the port is closed.
  chain self { type filter hook input priority filter; policy drop; iifname { "lo", "lan0" } accept; }
}
RULES
  # Programs of today, such as ssh, get through by a port somebody has opened for them.
  if [[ "$kind" != web ]]; then
    ip netns exec "$name" nft -f - <<RULES
table ip ports {
  chain in { type nat hook prerouting priority dstnat; iifname "wan0" tcp dport 22 dnat to ${7}; }
}
RULES
  fi
}

# The device of a router, or of the relay, on the internet.
outer() { if [[ "$1" == relay ]]; then echo eth0; else echo wan0; fi; }

# The machine itself: its own home, host name and view of the system beside its network.
machine() {
  local name="$1"
  mkdir -p "$B/home/$name/tmp"
  chown -R "$BENCH_UID:$BENCH_GID" "$B/home/$name"
  chmod 700 "$B/home/$name"
  touch "$B/ns/$name.mnt" "$B/ns/$name.uts"
  # shellcheck disable=SC2016
  nsenter --net="/run/netns/$name" -- unshare --mount="$B/ns/$name.mnt" --uts="$B/ns/$name.uts" --propagation private \
    bash -euc 'echo "$1" >/proc/sys/kernel/hostname
      mount --bind "$2" /run/me
      # /sys shows the devices of the network it was mounted in.
      umount -l /sys
      mount -t sysfs sysfs /sys
      mount -t cgroup2 cgroup2 /sys/fs/cgroup' - "$name" "$B/home/$name"
}

keep() {
  local group="$1" profile="$2" count="$3" outside="$4"
  # Everything below changes "the" network, so first make sure which one that is.
  [[ "$$" == 1 && "$(readlink /proc/self/ns/net)" != "$outside" ]] || die "not in a namespace of its own"
  umask 022
  set -E
  trap 'echo "net.sh: failed at line $LINENO: $BASH_COMMAND" >&2' ERR
  local rate rtt loss queue way
  read -r rate rtt loss queue way < <(profile_line "$profile")

  # An empty /run: no program in here finds the sockets of the host's services. It is memory, and
  # gone with the last process.
  mount -t tmpfs -o mode=755 legion-bench /run
  mkdir -p "$B"/{ns,etc,home,bin,ssh} /run/{me,sshd,netns,lock}
  cp -r "$HERE/lib" "$HERE/cases" "$B/"
  chmod -R a+rX "$B/lib" "$B/cases"
  # /proc is still that of the host. The case `wakeups` looks at programs there, and nobody else does.
  mkdir -m 700 "$B/host"
  mkdir "$B/host/proc"
  mount --bind -o ro /proc "$B/host/proc"
  mount -t proc proc /proc

  BENCH_UID="${SUDO_UID:-1000}" BENCH_GID="${SUDO_GID:-1000}"
  if [[ "$BENCH_UID" == 0 ]]; then BENCH_UID=1000 BENCH_GID=1000; fi
  # The account `me`, with the number of whoever asked, so that it can read what they have built.
  # Its home is in here as well, so no program finds the keys and settings of the real one.
  awk -F: -v id="$BENCH_UID" '$3 != id && $1 != "me"' /etc/passwd >"$B/etc/passwd"
  echo "me:x:$BENCH_UID:$BENCH_GID::/run/me:/bin/bash" >>"$B/etc/passwd"
  awk -F: -v id="$BENCH_GID" '$3 != id && $1 != "me"' /etc/group >"$B/etc/group"
  echo "me:x:$BENCH_GID:" >>"$B/etc/group"
  (umask 077; echo 'me:*:19000::::::' >"$B/etc/shadow")
  # Names come from this file alone.
  sed 's/^hosts:.*/hosts: files/' /etc/nsswitch.conf >"$B/etc/nsswitch.conf" 2>/dev/null || echo 'hosts: files' >"$B/etc/nsswitch.conf"

  # Two lines lie between two machines on the internet, and one port of the switch in a local network.
  local lines=2 machines=("${ALL_MACHINES[@]:0:count}")
  if [[ "$way" == switch ]]; then lines=1; fi
  RATE="$rate"
  # A packet takes 0.1 ms longer than that at each of them: the processor wakes up and passes it on.
  DELAY="$(awk -v rtt="$rtt" -v lines="$lines" 'BEGIN { delay = rtt * 1000 / 2 / lines - 100; printf "%d", (delay > 0 ? delay : 0) }')"
  LOST="$(awk -v loss="$loss" -v lines="$lines" 'BEGIN { printf "%.4f", 100 * (1 - (1 - loss / 100) ^ (1 / lines)) }')"
  QUEUE="$(awk -v rate="$rate" -v queue="$queue" 'BEGIN { printf "%d", 1 + rate * queue * 1000 / 8 / 1514 }')"

  # Those that are there. A virtual machine may have room for many more.
  mapfile -t PROCESSORS < <(numbers "$(</sys/devices/system/cpu/online)")

  local homes=(192.168.1 192.168.10 192.168.50 10.0.0) index name kind address reach
  # The relay is on the internet itself, or on the switch like the machines.
  address=198.51.100.7
  if [[ "$way" == switch ]]; then address=192.168.1.7; fi
  local hosts=("127.0.0.1 localhost" "$address relay relay.example.net")
  switch internet
  space relay
  cable relay eth0 internet relay
  plug internet relay
  if [[ "$way" == switch ]]; then port relay; fi
  ip -n relay addr add "$address/24" dev eth0
  ip -n relay link set eth0 up
  echo "$address $address" >"$B/ns/relay.address"
  for index in "${!machines[@]}"; do
    name="${machines[index]}"
    space "$name"
    if [[ "$way" == switch ]]; then
      address="192.168.1.1$((index + 1))"
      cable "$name" eth0 internet "$name"
      plug internet "$name"
      port "$name"
      ip -n "$name" addr add "$address/24" dev eth0
      ip -n "$name" link set eth0 up
      echo "$address $address" >"$B/ns/$name.address"
      hosts+=("$address $name $name.example.net")
      continue
    fi
    kind="$way" reach="198.51.100.1$((index + 1))"
    if [[ "$way" == move ]]; then
      kind=public
      if [[ "$name" == laptop ]]; then kind=nat; fi
    fi
    if [[ "$kind" == public ]]; then
      address="192.0.2.$((16 * (index + 1) + 2))"
      router "$name-router" "$reach" public "192.0.2.$((16 * (index + 1) + 1))/28" "$name" eth0
      ip -n "$name" addr add "$address/28" dev eth0
      ip -n "$name" link set eth0 up
      ip -n "$name" route add default via "192.0.2.$((16 * (index + 1) + 1))"
      reach="$address"
    else
      address="${homes[index]}.1$((index + 1))"
      router "$name-router" "$reach" "$kind" "${homes[index]}.1/24" "$name" eth0 "$address"
      ip -n "$name" addr add "$address/24" dev eth0
      ip -n "$name" link set eth0 up
      ip -n "$name" route add default via "${homes[index]}.1"
    fi
    echo "$address $reach" >"$B/ns/$name.address"
    hosts+=("$reach $name $name.example.net")
  done
  if [[ "$way" == move ]]; then
    # The other network of the laptop, out of reach until it moves.
    router cafe-router 198.51.100.20 nat 192.168.50.1/24 laptop wlan0 192.168.50.12
  fi
  local from to routers
  routers="$(ip netns list | awk '$1 ~ /-router$/ { print $1 }')"
  # Everyone on the internet knows the way to the public addresses.
  if [[ "$way" == public || "$way" == move ]]; then
    for to in "${!machines[@]}"; do
      if [[ "$way" == move && "${machines[to]}" == laptop ]]; then continue; fi
      for from in relay $routers; do
        [[ "$from" != "${machines[to]}-router" ]] || continue
        ip -n "$from" route add "192.0.2.$((16 * (to + 1)))/28" via "198.51.100.1$((to + 1))"
      done
    done
  fi
  # And its neighbours. To ask for them would cost a first packet another round trip, and a second
  # whenever the question is lost.
  if [[ "$way" != switch ]]; then
    for to in relay $routers; do
      read -r address reach < <(ip -n "$to" -o addr show dev "$(outer "$to")" | awk '{ split($4, a, "/"); print a[1]; exit }' \
        | paste -d' ' - <(ip netns exec "$to" cat "/sys/class/net/$(outer "$to")/address"))
      for from in relay $routers; do
        [[ "$from" != "$to" ]] || continue
        ip -n "$from" neigh replace "$address" lladdr "$reach" dev "$(outer "$from")" nud permanent
      done
    done
  fi

  printf '%s\n' "${hosts[@]}" >"$B/etc/hosts"
  : >"$B/etc/resolv.conf"
  local file place
  for file in passwd group shadow nsswitch.conf hosts resolv.conf; do
    # Some are links into /run, such as resolv.conf on Ubuntu, and lead nowhere since that is empty.
    place="$(readlink -m "/etc/$file")"
    if [[ "$place" == /run/* && ! -e "$place" ]]; then mkdir -p "$(dirname "$place")"; : >"$place"; fi
    [[ -e "$place" ]] || continue
    mount --bind "$B/etc/$file" "$place"
  done
  for name in "${machines[@]}" relay; do machine "$name"; done
  {
    declare -p BENCH_UID BENCH_GID
    printf 'PROFILE=%q WAY=%q RATE=%q RTT=%q LOSS=%q CGROUP=%q\n' "$profile" "$way" "$rate" "$rtt" "$loss" "$group"
    printf 'MACHINES=(%s)\n' "${machines[*]}"
  } >"$B/settings"
  # Programs find the lines open from their first packet on.
  bash "$B/lib/inside.sh" links
  echo ready >&7
  exec 7>&-
  # As the first process here it also takes in every program whose parent has ended.
  while :; do sleep infinity & wait "$!" || true; done
}

main() {
  local command="${1:-}"
  shift || true
  case "$command" in
    __keep) keep "$@"; return ;;
    __supervise) supervise "$@"; return ;;
    up | down | list | exec | move | sleep | wake) needs ;;
    *) usage ;;
  esac
  case "$command" in
    up) (($# == 1 || $# == 2)) || usage; up "$@" ;;
    down)
      (($# <= 1)) || usage
      if (($# == 1)); then known "$1"; down "$1"; return; fi
      # A run of run.sh is named after its process and takes its own network away.
      local directory
      for directory in "$STATE"/*/; do
        [[ -d "$directory" && "$(basename "$directory")" != *.* ]] || continue
        down "$(basename "$directory")"
      done
      sweep
      ;;
    list)
      local directory
      for directory in "$STATE"/*/; do
        if held "$directory"; then basename "$directory"; fi
      done
      ;;
    exec)
      (($# >= 3)) || usage
      local name="$1" how=on
      shift
      if [[ "$1" == --root ]]; then how=root_on; shift; fi
      enter "$name" "$how" "$@"
      ;;
    move) (($# == 1)) || usage; enter "$1" move laptop ;;
    sleep | wake) (($# == 2)) || usage; enter "$1" "$command" "$2" ;;
  esac
}

# run.sh takes the functions from here.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then main "$@"; fi

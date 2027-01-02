#!/usr/bin/env python3
"""Check that the networks of the bench are what profiles.conf says, and that they go away again.

    sudo scripts/mesh-bench/selftest.py [profile...]      these profiles, or all of them
    sudo scripts/mesh-bench/selftest.py sizes cases       four machines; what a case can rely on
    sudo scripts/mesh-bench/selftest.py first             the first packets through a new network
    sudo scripts/mesh-bench/selftest.py udp wakeups       the cases that measure without ssh
    sudo scripts/mesh-bench/selftest.py kill              ends of runs and networks by force
    sudo scripts/mesh-bench/selftest.py together refused  several at the same time; a host that says no
    sudo scripts/mesh-bench/selftest.py baseline          ssh, for comparison with the mesh

Without an argument it does all of this, in about 15 minutes. Rate, delay and loss have to be within
10 % of the wanted value. It compares the network settings of the host before and after as well.
Not for a machine that is busy: what it finds then is the other work.
"""

import contextlib
import json
import os
import pty
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
NET, RUN = str(HERE / "net.sh"), str(HERE / "run.sh")
PROBE = ["python3", "-I", "/run/bench/lib/probe.py"]
STATE, GROUPS = Path("/run/legion-probe-bench"), Path("/sys/fs/cgroup")
TOLERANCE = 0.10
MESH_PORT, WEB = "41414", "443"

failures = []


def check(right, text):
    print(f"{'ok  ' if right else 'FAIL'}  {text}", flush=True)
    if not right:
        failures.append(text)


def near(found, wanted, text, unit):
    if not isinstance(found, int | float):
        check(False, f"{text}: nothing measured, wanted {wanted:g} {unit}")
        return
    check(abs(found - wanted) <= wanted * TOLERANCE, f"{text}: {found:.2f} {unit}, wanted {wanted:g}")


def run(*command, timeout=180):
    return subprocess.run(command, capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL, check=False)


def need(*command):
    result = run(*command)
    if result.returncode != 0:
        sys.exit(f"{' '.join(command)} failed:\n{result.stdout}{result.stderr}")
    return result.stdout


def profiles():
    found = {}
    for line in (HERE / "profiles.conf").read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            name, rate, rtt, loss, _queue, way = line.split()
            found[name] = {"rate": float(rate), "rtt": float(rtt), "loss": float(loss), "way": way}
    return found


# --- What must not change, and what must not stay ---------------------------------------------------


def host_settings():
    """The network settings of the host, without the counters and clocks in them."""
    commands = {
        "addresses": ["ip", "-o", "addr"],
        "links": ["ip", "-o", "link"],
        "routes": ["ip", "route", "show", "table", "all"],
        "rules": ["ip", "rule"],
        "firewall": ["nft", "-s", "list", "ruleset"],
        "queues": ["tc", "qdisc", "show"],
    }
    found = {name: re.sub(r"(valid_lft|preferred_lft|expires) \S+", "", run(*command).stdout) for name, command in commands.items()}
    for name in ("net/ipv4/ip_forward", "net/ipv4/tcp_congestion_control", "net/ipv6/conf/default/disable_ipv6", "kernel/hostname"):
        with contextlib.suppress(OSError):
            found[name] = Path("/proc/sys", name).read_text()
    for name in ("hosts", "passwd", "shadow", "resolv.conf"):
        with contextlib.suppress(FileNotFoundError):
            found[name] = Path("/etc", name).read_bytes()
    return found


def namespaces(processes=None):
    """Every namespace that one of these processes, or any of this system, is in."""
    found = set()
    for process in Path("/proc").glob("[0-9]*") if processes is None else processes:
        for kind in ("net", "mnt", "pid", "uts"):
            with contextlib.suppress(OSError):
                found.add(os.readlink(process / "ns" / kind))
    return found


def groups(name):
    return list(GROUPS.glob(f"legion-probe-bench.{name}_*"))


def members(name, machine="*"):
    """The places in /proc of all that runs in a network, or on one machine of it."""
    return [Path("/proc", number) for group in groups(name) for file in group.glob(f"{machine}/cgroup.procs") for number in read(file).split()]


def namespaces_of(name):
    """Those a network has made. A service of the system that begins at the same time may make some, too."""
    return namespaces(members(name)) - namespaces([Path("/proc/self")])


def of_laptop(name, file):
    """This file of /proc for each program that runs on the laptop of a network."""
    return [text for text in (read(process / file) for process in members(name, "laptop")) if text]


def in_laptop(name):
    """The names of the programs that run on the laptop of a network."""
    return of_laptop(name, "comm")


def leftovers(name):
    mounts = [line for line in Path("/proc/self/mountinfo").read_text().splitlines() if "legion-bench" in line or "/run/bench" in line]
    empty = []
    with contextlib.suppress(FileNotFoundError):
        # Somebody else may be at work with a run of their own.
        empty = [] if any(STATE.iterdir()) else [STATE]
    return [str(path) for path in [STATE / name, *groups(name)] if path.exists()] + empty + mounts


def wait_until(true, seconds=5.0):
    end = time.monotonic() + seconds
    while not (found := true()) and time.monotonic() < end:
        time.sleep(0.05)
    return found


class Network:
    """A network that is up for as long as a `with` lasts."""

    def __init__(self, profile, machines=2):
        self.profile, self.machines = profile, machines

    def __enter__(self):
        need(NET, "up", self.profile, str(self.machines))
        self.namespaces = namespaces_of(self.profile)
        self.keeper = (STATE / self.profile / "keeper").read_text().strip()
        for name in need(NET, "exec", self.profile, "--root", "relay", "ls", "/run/netns").split():
            self.namespaces.add(f"net:[{need(NET, 'exec', self.profile, '--root', 'relay', 'stat', '-Lc', '%i', f'/run/netns/{name}').strip()}]")
        self.background = []
        return self

    def on(self, machine, *command, root=True):
        result = run(NET, "exec", self.profile, *(["--root"] if root else []), machine, *command)
        try:
            return json.loads(result.stdout)
        except ValueError:
            return {"failed": (result.stdout + result.stderr).strip()[-300:]}

    def probe(self, machine, *arguments):
        return self.on(machine, *PROBE, *arguments)

    def start(self, machine, *command):
        process = subprocess.Popen([NET, "exec", self.profile, "--root", machine, *command], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
        self.background.append(process)
        return process

    def serve(self, machine, *ports):
        self.start(machine, *PROBE, "serve", *ports)
        self.probe(machine, "wait", "127.0.0.1", ports[-1])

    def __exit__(self, *_):
        need(NET, "down", self.profile)
        for process in self.background:
            process.wait(10)


def gone(network, text):
    """Nothing of a network is left: no process, no namespace, no mount and no directory."""
    still = lambda: (network.namespaces & namespaces()) or leftovers(network.profile)  # noqa: E731
    check(not still() or wait_until(lambda: not still()), f"{text} leaves nothing behind{f': {still()}' if still() else ''}")


# --- The profiles -----------------------------------------------------------------------------------


def line_checks(network, name, wanted, client, server, part, port=WEB):
    """Round trip, rate and loss between two places. `part` is their share of the way between two machines."""
    way = f"{name}: {client} to {server}"
    rtt, loss = wanted["rtt"] * part, 100 * (1 - (1 - wanted["loss"] / 100) ** part)
    only_web = wanted["way"] == "web"
    if only_web:
        near(network.probe(client, "connect", server, port).get("rtt"), rtt, f"{way}, round trip by TCP", "ms")
    else:
        answer = run(NET, "exec", name, "--root", client, "ping", "-n", "-c", "60", "-i", "0.05", server).stdout
        times = sorted(float(value) for value in re.findall(r"time=([\d.]+)", answer))
        near(times[len(times) // 2] if times else None, rtt, f"{way}, round trip by ping", "ms")
    for direction in ("up", "down"):
        # Time to fill the line first: many round trips where they are long. One connection alone may
        # take it for full too early, and then needs longer than this.
        skip = 1 + rtt / 30
        found = network.probe(client, "tcp", direction, server, port, str(skip + 4), str(skip), "4")
        if wanted["loss"]:
            # TCP takes loss for a full line and slows down, so here it only has to get through.
            check(found.get("mbits", 0) > 1, f"{way}, TCP {direction}: {found.get('mbits', found)} Mbit/s in spite of the loss")
        else:
            near(found.get("mbits"), wanted["rate"], f"{way}, TCP {direction}", "Mbit/s")
        if only_web:
            continue
        packets = int(wanted["rate"] * 1.5e6 * 3 / 8 / 1242)
        found = network.probe(client, "udp", direction, server, port, str(wanted["rate"] * 1.5), str(packets), "1200")
        near(found.get("mbits"), wanted["rate"] * (1 - loss / 100), f"{way}, UDP {direction} with more than fits", "Mbit/s")
        # Where some are lost, enough small ones that chance alone stays well inside the 10 %. Where none is, full
        # ones: of those the queues hold as many milliseconds as profiles.conf says, should a processor stand still.
        packets, payload = (100_000, 60) if loss else (3_000, 1200)
        found = network.probe(client, "udp", direction, server, port, str(wanted["rate"] / 2), str(packets), str(payload))
        lost = 100 * (1 - found["received"] / packets) if "received" in found else None
        if loss:
            near(lost, loss, f"{way}, UDP {direction} lost", "%")
        else:
            check(lost == 0, f"{way}, UDP {direction} lost: {lost if lost is not None else found} %, wanted none")


def packet_sizes(network, name, server):
    """Larger ones than a wire takes would be counted, delayed and lost in one piece."""

    def sent():
        device = network.on("laptop", "ip", "-j", "-s", "link", "show", "eth0")[0]
        return [device["stats64"]["tx"][what] for what in ("bytes", "packets")]

    # In the middle of it, as the packets that open and end a connection are small ones.
    stream = network.start("laptop", *PROBE, "tcp", "up", server, WEB, "3", "1")
    time.sleep(1.5)
    before = sent()
    time.sleep(1)
    after = sent()
    stream.wait(20)
    size = (after[0] - before[0]) / max(1, after[1] - before[1])
    check(1400 < size <= 1514, f"{name}: a full stream is sent in packets of {size:.0f} bytes")


def queue_checks(network, name, way):
    """Behind a queue that several feed one processor takes in the packets, or they would overtake each other."""

    def inside(*command):
        return need(NET, "exec", name, "--root", "relay", *command).split()

    if way == "switch":
        places = [(space, "eth0") for space in inside("ls", "/run/netns") if space != "internet"]
    else:
        places = [(space, device) for space in inside("ls", "/run/netns") if space.endswith("-line") for device in ("home", "net")]
    wrong = {}
    for space, device in places:
        mask = inside("ip", "netns", "exec", space, "cat", f"/sys/class/net/{device}/queues/rx-0/rps_cpus")[0]
        if int(mask.replace(",", ""), 16).bit_count() != 1:
            wrong[f"{space} {device}"] = mask
    check(places and not wrong, f"{name}: one processor takes in the packets behind each of {len(places)} queues{f', but not so: {wrong}' if wrong else ''}")


def routers_checks(network, name, way):
    """Two machines behind a router each try to reach each other directly."""
    sides = [("tower", "laptop"), ("laptop", "tower")]
    asking = [
        subprocess.Popen([NET, "exec", name, "--root", me, *PROBE, "punch", "relay", WEB, "3478", me, other], stdout=subprocess.PIPE, text=True)
        for me, other in sides
    ]
    for (me, other), process in zip(sides, asking, strict=True):
        found = json.loads(process.communicate(timeout=60)[0])
        ports = {seen.split(":")[1] if seen else None for seen in found["seen"]}
        check(found["relay"] is not None, f"{name}: {me} reaches the relay by UDP")
        if way == "strict":
            check(len(ports) == 2, f"{name}: the router of {me} takes another port for each destination: {found['seen']}")
            check(found["heard"] is None, f"{name}: no UDP from {other} gets to {me} directly{', but it does: ' + found['heard'] if found['heard'] else ''}")
        else:
            check(ports == {MESH_PORT}, f"{name}: the router of {me} keeps the port: {found['seen']}")
            check(found["heard"] is not None, f"{name}: UDP from {other} gets to {me} directly once both have tried")
    network.serve("tower", "22")
    check(network.probe("laptop", "connect", "tower", "22").get("open"), f"{name}: TCP port 22 of tower is open to others, for the ssh cases")


def web_checks(network, name):
    network.serve("relay", "53", "80", "8443")
    for port in (WEB, "53", "3478"):
        check(network.probe("relay", "ask", "relay", port).get("seen"), f"{name}: the relay itself gets answers on UDP port {port}")
        check(network.probe("laptop", "ask", "relay", port) == {"seen": None}, f"{name}: laptop gets no answer on UDP port {port}")
    for port in ("80", "8443"):
        check(network.probe("relay", "connect", "relay", port).get("open"), f"{name}: the relay itself gets to TCP port {port}")
        check(network.probe("laptop", "connect", "relay", port).get("open") is False, f"{name}: laptop does not get to TCP port {port}")
    for machine in ("tower", "laptop"):
        check(network.probe(machine, "connect", "relay", WEB).get("open"), f"{name}: {machine} gets to TCP port 443")
    network.serve("tower", "22")
    for port in ("22", WEB):
        check(network.probe("laptop", "connect", "tower", port).get("open") is False, f"{name}: laptop does not get to TCP port {port} of tower")
    answer = run(NET, "exec", name, "--root", "laptop", "ping", "-n", "-c", "3", "-i", "0.2", "-W", "1", "relay").stdout
    check(" 0 received" in answer, f"{name}: ping gets no answer")


def ticks(network, label):
    return network.probe("tower", "ticks", "127.0.0.1", WEB, label)


def move_checks(network, name):
    network.start("laptop", *PROBE, "tick", "tower", WEB, "moving")
    time.sleep(1)
    addresses = [ticks(network, "moving")[-1][1]]
    for there in ("there", "back"):
        inside = need(NET, "exec", name, "laptop", "hostname", "-I").split()
        start = time.monotonic()
        need(NET, "move", name)
        took = time.monotonic() - start
        time.sleep(1.5)
        arrived = [(at - start, address) for at, address in ticks(network, "moving") if at > start and address != addresses[-1]]
        now = need(NET, "exec", name, "laptop", "hostname", "-I").split()
        check(len(now) == 1 and now != inside, f"{name}: laptop moved {there}, from {inside} to {now} in {took * 1000:.0f} ms")
        check(
            arrived and arrived[0][0] < 1,
            f"{name}: its packets come from another address, {arrived[0][1]}, {arrived[0][0] * 1000:.0f} ms after the start"
            if arrived
            else f"{name}: no packet came from another address",
        )
        if arrived:
            addresses.append(arrived[0][1])
    check(len(addresses) == 3 and addresses[0] == addresses[2] != addresses[1], f"{name}: the addresses others see are {addresses}")


def sleep_checks(network, name):
    network.start("laptop", *PROBE, "tick", "tower", WEB, "sleeping")
    network.start("laptop", *PROBE, "beat", "/run/me/beats")
    network.serve("laptop", WEB)
    network.start("tower", *PROBE, "tick", "laptop", WEB, "calling")
    time.sleep(0.5)
    before = network.probe("tower", "connect", "laptop", WEB)
    processes = need(NET, "exec", name, "laptop", "pgrep", "-f", "probe.py")
    need(NET, "sleep", name, "laptop")
    asleep = time.monotonic()
    time.sleep(0.5)
    during = network.probe("tower", "connect", "laptop", WEB)
    answer = run(NET, "exec", name, "--root", "tower", "ping", "-n", "-c", "5", "-i", "0.2", "-W", "1", "laptop").stdout
    # After a while the router has forgotten the laptop, and asks for it once a second while tower calls.
    need(NET, "exec", name, "--root", "relay", "ip", "-n", "laptop-router", "neigh", "flush", "dev", "lan0")
    time.sleep(2.2)
    need(NET, "wake", name, "laptop")
    awake = time.monotonic()
    time.sleep(1)
    check(before.get("open") and during.get("open") is False and " 0 received" in answer, f"{name}: a machine that sleeps does not answer")
    beats = [float(line) for line in need(NET, "exec", name, "laptop", "cat", "beats").split()]
    for what, times in (("packets", [at for at, _ in ticks(network, "sleeping")]), ("programs", beats)):
        # Packets that were on their way still arrive, and to wake it takes some of the time up to `awake`.
        still = [at for at in times if asleep + 0.2 < at < awake - 0.2]
        again = [at - awake for at in times if at >= awake - 0.2]
        check(not still, f"{name}: its {what} stand still for {awake - asleep:.1f} s{f', but there were {len(still)}' if still else ''}")
        check(again and again[0] < 1, f"{name}: its {what} go on within {max(0, again[0]) * 1000:.0f} ms of waking" if again else f"{name}: its {what} do not go on")
    calls = [at - awake for at, _ in network.probe("laptop", "ticks", "127.0.0.1", WEB, "calling") if at > awake - 0.2]
    check(calls and calls[0] < 0.3, f"{name}: others get through to it again {f'{max(0, calls[0]) * 1000:.0f} ms after that' if calls else 'never'}")
    after = need(NET, "exec", name, "laptop", "pgrep", "-f", "probe.py")
    check(processes == after, f"{name}: they are the same processes as before")
    check(network.probe("tower", "connect", "laptop", WEB).get("open"), f"{name}: and it answers again")


def check_profile(name, wanted):
    way = wanted["way"]
    network = Network(name)
    with network:
        need(NET, "up", name)
        check((STATE / name / "keeper").read_text().strip() == network.keeper, f"{name}: a second `up` keeps the network that is there")
        network.serve("relay", WEB, "3478")
        if way in ("nat", "strict", "web"):
            server, part = "relay", 1 / 2
        else:
            server, part = "tower", 1
            network.serve("tower", WEB)
        queue_checks(network, name, way)
        packet_sizes(network, name, server)
        line_checks(network, name, wanted, "laptop", server, part)
        if way in ("nat", "strict"):
            routers_checks(network, name, way)
        if way == "web":
            web_checks(network, name)
        if way == "move":
            move_checks(network, name)
        if name == "sleep":
            sleep_checks(network, name)
    gone(network, f"{name}: `down`")
    need(NET, "down", name)
    gone(network, f"{name}: a second `down`")


def check_first():
    """Whoever gets a network can send at once. Often enough, as what is late is not late every time."""
    for name, server in (("wan", "tower"), ("lan", "tower"), ("nat", "relay"), ("move", "tower")):
        lost = []
        for _ in range(4):
            need(NET, "up", name)
            lost.append(lost_pings(name, "laptop", server))
            if name == "move":
                need(NET, "move", name)
                lost.append(lost_pings(name, "laptop", server))
            need(NET, "down", name)
        check(not any(lost), f"first: {name}: of the first 20 packets from laptop to {server} none is lost: {lost}")


def lost_pings(name, machine, server):
    answer = run(NET, "exec", name, "--root", machine, "ping", "-n", "-c", "20", "-i", "0.05", "-W", "1", server)
    found = re.search(r"(\d+) received", answer.stdout)
    return 20 - int(found[1]) if found else f"ping failed: {answer.stderr.strip()}"


def check_sizes():
    """Four machines all reach each other, on a local network and through their routers."""
    for name in ("lan", "wan"):
        network = Network(name, 4)
        with network:
            machines = ["tower", "laptop", "pi", "nas", "relay"]
            silent = [
                f"{one} to {other}"
                for one in machines
                for other in machines
                if run(NET, "exec", name, "--root", one, "ping", "-n", "-c", "2", "-i", "0.2", "-W", "1", other).returncode
            ]
            check(not silent, f"{name}: four machines and the relay reach each other{f', but not {silent}' if silent else ''}")
            check(need(NET, "exec", name, "pi", "hostname").strip() == "pi", f"{name}: a machine has its own host name")
            account = need(NET, "exec", name, "pi", "sh", "-c", "id -un; echo ~; ls -A ~").split()
            check(account == ["me", "/run/me", "tmp"], f"{name}: the account is `me` with an empty home: {account}")
            names = run(NET, "exec", name, "pi", "cat", "/etc/resolv.conf")
            check(names.returncode == 0 and not names.stdout, f"{name}: /etc/resolv.conf is there and names no server{': ' + names.stderr.strip() if names.returncode else ''}")
        gone(network, f"{name} with four machines: `down`")


# Ten packets from tower to laptop, from port 41414 to port 41414, and how many arrive.
UNASKED = """
# The router of laptop lets them in only if laptop has sent one there before, as in the case `opens`.
case_run() {
  start laptop listener python3 -c '
import socket, sys
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.bind(("", 41414))
if sys.argv[1] == "opens":
    sock.sendto(b"", (sys.argv[2], 41414))
print("listens", flush=True)
sock.settimeout(2)
count = 0
try:
    while sock.recv(100):
        count += 1
except TimeoutError:
    print(count, "came")' "$CASE" "$(reach_of tower)"
  until grep -q listens "$B/log/laptop-listener"; do sleep 0.02; done
  on tower python3 -c '
import socket, sys, time
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.bind(("", 41414))
for _ in range(10):
    time.sleep(0.02)
    sock.sendto(b"unasked", (sys.argv[1], 41414))' "$(reach_of laptop)"
  until grep -q came "$B/log/laptop-listener"; do sleep 0.1; done
  sed -n "s/ came//p" "$B/log/laptop-listener" | report arrived packets
}
"""

CASES = {
    "opens": UNASKED,
    "unasked": UNASKED,
    "untidy": """
case_setup() {
  echo "this is not a result"
  on laptop touch left-behind
  on laptop sh -c 'echo "$0"' "a home"
  start laptop sleeper sleep 1000
  bring /bin/true left-behind-too
  start_root tower server python3 -I "$B/lib/probe.py" serve 443
  wait_tcp laptop tower 443
  wait_udp laptop tower 443
}
case_run() {
  # 2000 packets with 1200 bytes of content, 28 of UDP and IP, and a little talk around them.
  on laptop python3 -I "$B/lib/measure.py" command --runs 2 -- python3 -I "$B/lib/probe.py" udp up tower 443 20 2000 1200 |
    report time ms sent B received B
  net_move laptop
  net_sleep tower
}
""",
    "tidy": """
case_run() {
  local left=0
  if [[ "$(ls -A "$B/home/laptop") $(ls "$B/bin")" != "tmp " ]]; then left=1; fi
  if on laptop pgrep -u me sleep; then left=2; fi
  if [[ "$(on laptop hostname -I) $(address_of laptop) $(reach_of laptop)" != "192.168.10.12  192.168.10.12 198.51.100.12" ]]; then left=3; fi
  on laptop ping -n -c 3 -i 0.2 tower >&2 || left=4
  if [[ "$SETTING" != "a value" ]]; then left=5; fi
  echo "$left" | report left times
}
""",
    "moves": """
case_setup() { start_root laptop server python3 -I "$B/lib/probe.py" serve 22; }
at() { [[ "$(address_of laptop) $(reach_of laptop)" == "$*" ]] || die "laptop is not at $*, but at $(address_of laptop) $(reach_of laptop)"; }
case_run() {
  at 192.168.10.12 198.51.100.12
  wait_tcp tower "$(reach_of laptop)" 22
  net_move laptop
  at 192.168.50.12 198.51.100.20
  wait_tcp tower "$(reach_of laptop)" 22
  net_move laptop
  at 192.168.10.12 198.51.100.12
  wait_tcp tower "$(reach_of laptop)" 22
  echo 1 | report found times
}
""",
    "ends": """
# What laptop hears of it when the programs of tower end, and when tower loses power.
held() {
  start tower server python3 -I "$B/lib/probe.py" serve 5000
  wait_tcp laptop tower 5000
  start laptop "$1" python3 -I "$B/lib/probe.py" hold tower 5000 2
  until grep -q connected "$B/log/laptop-$1"; do sleep 0.02; done
}
ended() {
  until grep -q ended "$B/log/laptop-$1"; do sleep 0.1; done
  grep -q "true" "$B/log/laptop-$1" && echo 1 || echo 0
}
case_run() {
  local stopped dark again
  held stopped
  stop tower
  stopped="$(ended stopped)"
  held dark
  net_sleep tower
  stop tower
  dark="$(ended dark)"
  net_wake tower
  held again
  again="$(on laptop python3 -I "$B/lib/probe.py" connect tower 5000 | grep -c "true")"
  echo "$stopped $dark $again" | report stopped times dark times again times
}
""",
    "signals": """
# Which of SIGINT and SIGQUIT the programs of a case ignore, as bits. Bash makes what it starts in the
# background ignore both, and then nobody could interrupt anything on a terminal there.
ignored() { echo $((16#$(awk '$1 == "SigIgn:" { print $2 }') & 6)); }
case_run() {
  start tower started cat /proc/self/status
  until grep -q SigIgn "$B/log/tower-started"; do sleep 0.02; done
  echo "$(on laptop cat /proc/self/status | ignored) $(ignored <"$B/log/tower-started")" | report on signals start signals
}
""",
    "nobody": """
case_run() { wait_udp laptop tower 5000; echo 1 | report never ms; }
""",
    "fails": """
case_run() {
  echo 1 | report early ms
  start laptop talker sh -c 'echo the last words; sleep 1000'
  sleep 0.2
  false
  echo 2 | report late ms
}
""",
    "outside": """
# Something outside the network, for as long as the case. What there is to remove only case_setup knows.
case_setup() { place="$(mktemp -d "$PLACES/place-XXXXXX")"; }
case_run() { eval "$MEANWHILE"; }
case_teardown() { say "a word before"; sleep 1; rmdir "$place"; }
""",
    "elsewhere": """
case_profiles() { [[ "$PROFILE" == lan ]]; }
case_run() { echo 1 | report never ms; }
""",
}


def check_cases():
    """What README.md promises to somebody who writes a case, with cases beside the real ones."""
    with tempfile.TemporaryDirectory(dir="/var/tmp", prefix="legion-probe-bench-") as directory:
        bench = Path(directory, "bench")
        shutil.copytree(HERE, bench)
        for name, text in CASES.items():
            Path(bench, "cases", f"{name}.sh").write_text(text)
        command = str(bench / "run.sh")

        result = run(command, "move", "untidy", "tidy", "SETTING=a value")
        rows = {}
        with contextlib.suppress(ValueError):
            rows = {(row["case"], row["metric"]): row for row in map(json.loads, result.stdout.splitlines())}
        check(result.returncode == 0 and len(rows) == 4, f"cases: two in a row print 4 results and nothing else{'' if len(rows) == 4 else ': ' + result.stdout + result.stderr}")
        sent = rows.get(("untidy", "sent"), {}).get("max", 0)
        check(2_456_000 < sent < 2_462_000, f"cases: 2,456,000 bytes of UDP are counted as {sent:,} with what goes around them")
        left = rows.get(("tidy", "left"), {}).get("max")
        check(left == 0, f"cases: the second finds homes, programs and the network as new, and its setting{f' (check {left} in it failed)' if left else ''}")

        for name in ("home", "move"):
            result = run(command, name, "opens", "unasked")
            found = {row["case"]: row["max"] for row in map(json.loads, result.stdout.splitlines())}
            check(found == {"opens": 10, "unasked": 0}, f"cases: {name}: a hole that one case opens in a router is closed in the next: {found or result.stderr}")

        result = run(command, "move", "fails")
        check(result.returncode == 1 and not result.stdout, f"cases: one that fails ends with {result.returncode} and without a result")
        check("the last words" in result.stderr, "cases: and shows what its programs have said")
        result = run(command, "move", "moves", "moves")
        check(result.returncode == 0, f"cases: others find laptop where `reach_of` says, after one move, after two and in the next case{result.stderr if result.returncode else ''}")
        result = run(command, "wan", "ends")
        found = {row["metric"]: row["max"] for row in map(json.loads, result.stdout.splitlines())}
        check(found == {"stopped": 1, "dark": 0, "again": 1}, f"cases: others hear of a machine that is stopped, and not of one that sleeps before: {found or result.stderr}")
        result = run(command, "lan", "signals")
        found = {row["metric"]: row["max"] for row in map(json.loads, result.stdout.splitlines())}
        check(found == {"on": 0, "start": 0}, f"cases: programs can be interrupted: {found or result.stderr}")
        result = run(command, "lan", "nobody")
        check(result.returncode == 1 and "nobody answers at tower UDP port 5000" in result.stderr, "cases: to wait for a UDP server that is not there ends")
        check_teardown(command, Path(directory, "places"))
        result = run(command, "move", "elsewhere")
        check(result.returncode == 3 and not result.stdout, f"cases: one that cannot run in the profile ends with {result.returncode}")
        with (bench / "profiles.conf").open("a") as file:
            file.write("broken  fast  21  0  100  public\nshort  1000  0.1  0  20  switch\nshorter  1000  0  0  20  public\n")
        result = run(str(bench / "net.sh"), "up", "broken")
        check(result.returncode == 1 and "failed at line" in result.stderr, "cases: a network that cannot be built says where it failed")
        check(not leftovers("broken"), "cases: and leaves nothing behind")
        for name in ("short", "shorter"):
            result = run(str(bench / "net.sh"), "up", name)
            check(result.returncode == 0, f"cases: a network with next to no round trip can be built: {name}{': ' + result.stderr if result.returncode else ''}")
            need(str(bench / "net.sh"), "down", name)
        for wrong in (["nowhere", "tidy"], ["move", "nothing"], ["move", "tidy", "MACHINES=5"], ["move"]):
            result = run(command, *wrong)
            check(result.returncode in (1, 2) and not result.stdout and result.stderr, f"cases: run.sh {' '.join(wrong)} is refused")


def check_teardown(command, places):
    """A case can clear up outside the network, however it ends, unless the run is killed."""
    places.mkdir()
    busy = "on laptop sleep 1000 | report never ms"
    # As in `run.sh ... 2>&1 | tee log`, but this way the run is still the process that is started here. Without the
    # `env`, bash would keep Ctrl-C from `tee`.
    tee = ["/bin/bash", "-c", 'exec "$@" > >(exec env --default-signal=INT tee /dev/null) 2>&1', "-"]
    for what, meanwhile, end, wanted, *before in (
        ("a case that ends well", ":", lambda number, terminal: None, 0),
        ("one that fails", "false", lambda number, terminal: None, 1),
        ("Ctrl-C", "sleep 1000", lambda number, terminal: os.write(terminal, b"\x03"), 143),
        ("Ctrl-C while a program runs on a machine", busy, lambda number, terminal: os.write(terminal, b"\x03"), 143),
        ("Ctrl-C that also ends the `tee` its messages go to", busy, lambda number, terminal: os.write(terminal, b"\x03"), 143, *tee),
        ("SIGTERM", busy, lambda number, terminal: os.kill(number, signal.SIGTERM), 143),
        # As `timeout` does it.
        ("SIGTERM for all in the foreground", busy, lambda number, terminal: os.killpg(number, signal.SIGTERM), 143),
        ("SIGTERM for all that belong to the run", busy, lambda number, terminal: end_all(number), 143),
        # Several times, as not every one of them meets the wrong moment.
        *[("SIGTERM and SIGHUP again and again", busy, lambda number, terminal: insist(os.kill, number), 143)] * 5,
        *[("SIGTERM and SIGHUP again and again for the case alone", busy, lambda number, terminal: insist(os.killpg, case_of(number)), 1)] * 5,
        ("a terminal that is closed", busy, lambda number, terminal: os.close(terminal), 143),
    ):
        number, terminal = on_terminal(*before, command, "lan", "outside", f"PLACES={places}", f"MEANWHILE={meanwhile}")
        begins = wait_until(lambda: list(places.iterdir()), 20)
        time.sleep(0.3)
        end(number, terminal)
        status = status_of(number, terminal)
        left = list(places.iterdir())
        check(begins and not left and status == wanted, f"cases: the teardown runs after {what}, and the run ends with {status}{f', but there is {left}' if left else ''}")
        check(wait_until(lambda number=number: not leftovers(f"lan.{number}")), f"cases: {what} leaves no network behind")
        for place in left:
            place.rmdir()
    result = run(command, "lan", "outside", f"PLACES={places}", "MEANWHILE=exec 5> >(:); sleep 0.5; echo >&5")
    left = list(places.iterdir())
    well = result.returncode == 1 and not left and "'outside' failed" in result.stderr
    check(well, f"cases: the teardown runs after a case has written to a program that has ended, and the run says that it failed{'' if well else f': {result.returncode} {left} {result.stderr}'}")


def end_all(number):
    """SIGTERM at the same moment for a run and all below it in its control group, as `systemctl stop` does it."""
    parents, group = {}, read(Path("/proc", str(number), "cgroup"))
    for process in Path("/proc").glob("[0-9]*"):
        # The second field after the name of a program, which can hold anything.
        if stat := read(process / "stat"):
            parents[int(process.name)] = int(stat.rpartition(")")[2].split()[1])
    for process in parents:
        above = process
        while above != number and above in parents:
            above = parents[above]
        if above == number and read(Path("/proc", str(process), "cgroup")) == group:
            with contextlib.suppress(ProcessLookupError):
                os.kill(process, signal.SIGTERM)


def case_of(number):
    """The shell that runs the case of a run, below the program that has entered the network."""
    return int(need("pgrep", "-P", need("pgrep", "-P", str(number), "nsenter").strip()))


def insist(kill, number):
    """SIGTERM and SIGHUP in turns for 3 ms, so that the next one comes at any moment after the first."""
    start = time.monotonic()
    for turn in range(150):
        while time.monotonic() < start + turn * 20e-6:
            pass
        with contextlib.suppress(ProcessLookupError):
            kill(number, signal.SIGHUP if turn % 2 else signal.SIGTERM)


def on_terminal(*command):
    """Start a command on a terminal of its own; its number, and this end of the terminal."""
    number, terminal = pty.fork()
    if number == 0:
        # Python ignores it, and the command would, too. A shell does not.
        signal.signal(signal.SIGPIPE, signal.SIG_DFL)
        os.execv(command[0], command)
    return number, terminal


def status_of(number, terminal):
    """Wait for such a command; its status."""
    with contextlib.suppress(OSError):
        while os.read(terminal, 65536):
            pass
    status = os.waitstatus_to_exitcode(os.waitpid(number, 0)[1])
    with contextlib.suppress(OSError):
        os.close(terminal)
    return status


def check_udp():
    """The stream of the case `udp` finds the loss and the delay of a line, and none where there is none."""
    for name, wanted in profiles().items():
        if name not in ("wan", "loss"):
            continue
        # Small packets, so that there are enough of them for the 10 %.
        result = run(RUN, name, "udp", "TIME=12", "SIZE=200")
        rows = {row["metric"]: row["max"] for row in map(json.loads, result.stdout.splitlines())}
        check(result.returncode == 0 and len(rows) == 8, f"udp: it ran in the profile {name}{'' if len(rows) == 8 else ': ' + result.stderr}")
        for way in ("down", "up"):
            lost, disordered = rows.get(f"{way}-lost"), rows.get(f"{way}-disordered")
            if wanted["loss"]:
                near(lost, wanted["loss"], f"udp: {name}, {way}, lost", "%")
            else:
                check(lost == 0, f"udp: {name}, {way}, lost: {lost} %, wanted none")
            check(disordered == 0, f"udp: {name}, {way}: {disordered} of 150,000 packets came out of order, wanted none")
            middle, most = rows.get(f"{way}-delay"), rows.get(f"{way}-delay-p99")
            near(middle, wanted["rtt"] / 2, f"udp: {name}, {way}, delay", "ms")
            check(middle and middle <= most < middle + 10, f"udp: {name}, {way}, 99 % of the packets take at most {most} ms")
    result = run(RUN, "dsl", "udp")
    check(result.returncode == 3, "udp: it does not run where 20 Mbit/s do not fit")
    # As every program on a busy machine does now and then. Small packets and this line, as they fill its queue first.
    with Network("lan") as network:
        network.serve("tower", WEB)
        for way in ("down", "up"):
            lost = [3000 - network.probe("laptop", "udp", way, "tower", WEB, "20", "3000", "60", pause).get("received", 0) for pause in ("10", "20")]
            check(lost == [0, 0], f"udp: lan, {way}: of 3,000 packets are lost if the sender stands still for 10 and for 20 ms: {lost}, wanted none")


def check_wakeups():
    """Three times the same, for a program of the host that wakes up 50 times a second for 2 ms."""
    with subprocess.Popen([sys.executable, "-I", str(HERE / "lib/probe.py"), "wake", "50", "2"]) as known:
        try:
            programs = f"{Path(sys.executable).name} -I {HERE}/lib/probe.py wake"
            result = run(RUN, "wan", "wakeups", "wakeups", "wakeups", "TIME=15", f"WATCH_known={programs}")
            half = run(RUN, "wan", "wakeups", "TIME=1", f"WATCH_known={programs},no-such-program")
        finally:
            known.kill()
    rows = [(row["metric"], row["max"]) for row in map(json.loads, result.stdout.splitlines())]
    for metric, wanted, unit in (("known-voluntary", 3000, "times a minute"), ("known-cpu", 10, "%")):
        found = [value for name, value in rows if name == metric]
        check(len(found) == 3, f"wakeups: three runs{'' if len(found) == 3 else ': ' + result.stderr}")
        for value in found:
            near(value, wanted, f"wakeups: {metric}", unit)
    check(half.returncode == 1 and not half.stdout and "no process runs 'no-such-program'" in half.stderr, "wakeups: if one of two programs is missing there is no result")
    for wrong, text in (([], "say what to watch"), (["WATCH_x=no-such-program"], "no process runs 'no-such-program'")):
        result = run(RUN, "wan", "wakeups", "TIME=1", *wrong)
        check(result.returncode == 1 and not result.stdout and text in result.stderr, f"wakeups: without a program there is no result, but: {text}")


# --- Several at the same time, and a host that says no -----------------------------------------------


def all_at_once(*commands):
    processes = [subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True) for command in commands]
    return [(process.communicate(timeout=60)[1], process.returncode) for process in processes]


def read(path):
    with contextlib.suppress(OSError):
        return path.read_text().strip()
    return ""


def supervisors():
    found = []
    for process in Path("/proc").glob("[0-9]*"):
        with contextlib.suppress(OSError):
            if b"__supervise" in (process / "cmdline").read_bytes():
                found.append(process.name)
    return found


def check_together():
    for profile in ("wan", "lan", "wan", "lan"):
        ended = all_at_once(*[[NET, "up", profile]] * 3)
        check([code for _, code in ended] == [0, 0, 0], f"together: {profile}: `up` three times at once is well each time{'' if not any(code for _, code in ended) else f': {ended}'}")
        check(len(supervisors()) == 1, f"together: {profile}: and builds one network")
        need(NET, "down", profile)
        time.sleep(1.5)
        up = need(NET, "list").split()
        check(not up and not supervisors(), f"together: {profile}: after `down` it stays away{f', but there is {up}' if up else ''}")
    for _ in range(3):
        ended = all_at_once([NET, "up", "wan", "2"], [NET, "up", "wan", "3"])
        third = run(NET, "exec", "wan", "pi", "true").returncode == 0
        refused = [text for text, code in ended if code]
        check(
            len(refused) == 1 and "another number of machines" in refused[0] and (ended[1][1] == 0) == third,
            f"together: of two sizes at once one is refused: {[code for _, code in ended]}",
        )
        need(NET, "down", "wan")
        time.sleep(0.5)
    up = subprocess.Popen([NET, "up", "wan"], stdin=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    wait_until(lambda: (STATE / "wan" / "supervisor").exists())
    need(NET, "down", "wan")
    told = up.communicate(timeout=60)[1]
    check(up.returncode == 1 and "taken down" in told, f"together: who waits for a network that is taken down meanwhile is told: {told.strip()!r}")
    # At any moment of its beginning, also while its first process is not yet where the rest can be found.
    # `down` itself takes too long to begin for the first moments, so they get its signal from here.
    with tempfile.TemporaryDirectory(dir="/var/tmp", prefix="legion-probe-bench-") as directory:
        # What takes it a millisecond otherwise: the keeper enters its group after that has been cleared.
        slowly = replaced(directory, "setpriv", "sleep 0.05") and replaced(directory, "rmdir", "sleep 0.2")
        ended = []
        for moment in range(0, 60, 10):
            up = subprocess.Popen([*slowly, NET, "up", "lan"], stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            while not (number := read(STATE / "lan" / "supervisor")) and up.poll() is None:
                time.sleep(0.001)
            time.sleep(moment / 1000)
            with contextlib.suppress(ProcessLookupError):
                os.kill(int(number), signal.SIGUSR1)
            ended.append(run(NET, "down", "lan").returncode)
            up.wait(60)
            if ended[-1]:
                # It may have ended by now.
                with contextlib.suppress(ValueError, ProcessLookupError):
                    os.kill(int(read(STATE / "lan" / "supervisor")), signal.SIGKILL)
                run(NET, "down", "lan")
        check(not any(ended), f"together: a network is taken down at any moment of its beginning: {ended}")
    # Nobody gets a network that is on its way out.
    for _ in range(5):
        all_at_once([NET, "up", "lan"], [NET, "down", "lan"], [NET, "up", "lan"], [NET, "list"])
        need(NET, "up", "lan")
        need(NET, "exec", "lan", "laptop", "true")
        need(NET, "down", "lan")
    check(not need(NET, "list").split() and wait_until(lambda: not supervisors()) and not leftovers("lan"), "together: up and down at once leave nothing behind in the end")


def replaced(directory, name, before):
    """Words to put before a command, for which this runs first whenever it uses a certain tool."""
    tool = Path(directory, name)
    tool.write_text(f'#!/bin/sh\n{before}\nexec {shutil.which(name)} "$@"\n')
    tool.chmod(0o755)
    return ["env", f"PATH={directory}:{os.environ['PATH']}"]


def check_refused():
    """A network that cannot be built ends soon, says why, and leaves nothing that goes on trying."""
    with tempfile.TemporaryDirectory(dir="/var/tmp", prefix="legion-probe-bench-") as directory:
        full = replaced(directory, "mkdir", f'case "$*" in *{GROUPS}/*) echo "mkdir: there are too many groups" >&2; exit 1 ;; esac')
        # In a view of the system of their own, where a part cannot be written.
        run_only = ["unshare", "--mount", "sh", "-c", 'mount -t tmpfs -o ro legion-probe /run && exec "$@"', "-"]
        groups_only = ["unshare", "--mount", "sh", "-c", f'mount --bind -o ro {GROUPS} {GROUPS} && exec "$@"', "-"]
        for what, before, text in (
            ("/run cannot be written", run_only, "/run cannot be written"),
            ("the control groups cannot be written", groups_only, f"{GROUPS} cannot be written"),
            ("there can be no more control groups", full, "there are too many groups"),
        ):
            for command in ([NET, "up", "wan"], [RUN, "wan", "ssh-shared", "RUNS=1"]):
                start = time.monotonic()
                result = run(*before, *command)
                took = time.monotonic() - start
                last = result.stderr.strip().rpartition("\n")[2]
                check(result.returncode == 1 and text in last and took < 10, f"refused: {what}: {Path(command[0]).name} says so after {took:.1f} s: {result.stderr.strip()!r}")
                check(wait_until(lambda: not supervisors()), f"refused: {what}: and nothing goes on trying")
    check(not leftovers("wan"), "refused: and nothing is left")


# --- Ends by force ----------------------------------------------------------------------------------


def check_kills():
    before = namespaces()
    bench = subprocess.Popen([RUN, "wan", "ssh-shared", "RUNS=100000"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True)
    name = f"wan.{bench.pid}"
    running = wait_until(lambda: members(name, "laptop"), 20)
    time.sleep(1)
    network = Network(name)
    network.namespaces = namespaces_of(name)
    check(running and len(network.namespaces) > 3, f"kill: a run is under way in {len(network.namespaces)} namespaces")
    bench.send_signal(signal.SIGKILL)
    bench.wait()
    start = time.monotonic()
    gone(network, "kill: a run that is killed")
    check(time.monotonic() - start < 3, f"kill: within {time.monotonic() - start:.1f} s")

    bench = subprocess.Popen([RUN, "wan", "ssh-shared", "RUNS=100000"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    network = Network(f"wan.{bench.pid}")
    wait_until(lambda: members(network.profile, "laptop"), 20)
    network.namespaces = namespaces_of(network.profile)
    bench.send_signal(signal.SIGTERM)
    status = bench.wait(10)
    gone(network, "kill: a run that is told to stop")
    check(status == 143, f"kill: and it ends with {status}")

    # On a terminal. Ctrl-C is for the run alone, as the programs of a case do not belong to that terminal.
    number, terminal = on_terminal(RUN, "wan", "ssh-shared", "RUNS=100000")
    network = Network(f"wan.{number}")
    # Of the fields after the name of a program, which can hold anything, the fifth is its terminal.
    terminals = set()
    wait_until(lambda: terminals.update(stat.rpartition(")")[2].split()[4] for stat in of_laptop(network.profile, "stat")) or terminals, 20)
    network.namespaces = namespaces_of(network.profile)
    check(terminals == {"0"}, f"kill: the programs of a run on a terminal have none themselves: {terminals}")
    os.write(terminal, b"\x03")
    status = status_of(number, terminal)
    gone(network, "kill: a run that Ctrl-C ends")
    check(status == 143, f"kill: and it ends with {status}")

    # Without --root a program changes its user on the way, and has to end all the same.
    need(NET, "up", "wan")
    for user in ([], ["--root"]):
        for sent in (signal.SIGKILL, signal.SIGTERM, signal.SIGHUP):
            program = subprocess.Popen([NET, "exec", "wan", *user, "laptop", "sleep", "1000"], stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            began = wait_until(lambda: in_laptop("wan") == ["sleep"])
            program.send_signal(sent)
            program.wait(10)
            wait_until(lambda: not in_laptop("wan"), 2)
            left = in_laptop("wan")
            check(began and not left, f"kill: a program that `exec{' --root' if user else ''}` runs ends with it after {sent.name}{f', but there is {left}' if left else ''}")
            if left:
                need(NET, "down", "wan")
                need(NET, "up", "wan")
    need(NET, "down", "wan")

    for victim in ("keeper", "supervisor"):
        network = Network("wan")
        with network:
            os.kill(int((STATE / "wan" / victim).read_text()), signal.SIGKILL)
            ended = wait_until(lambda: not network.namespaces & namespaces())
            check(ended, f"kill: without its {victim} a network is gone")
        gone(network, f"kill: `down` after the {victim} was killed")

    # Often enough to meet what goes wrong only now and then.
    for _ in range(20):
        need(NET, "up", "move", "4")
        need(NET, "exec", "move", "laptop", "true")
        need(NET, "down", "move")
    network = Network("move")
    network.namespaces = {name for name in namespaces() - before if name.startswith(("net:", "pid:"))} & bench_namespaces()
    gone(network, "kill: up and down 20 times")

    # While it is being built, at several moments.
    for moment in (0.0, 0.05, 0.1, 0.2, 0.3):
        up = subprocess.Popen([NET, "up", "wan"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        supervisor = STATE / "wan" / "supervisor"
        wait_until(lambda file=supervisor: file.exists() and file.read_text().strip(), 5)
        time.sleep(moment)
        os.kill(int(supervisor.read_text()), signal.SIGKILL)
        up.wait(60)
        need(NET, "down", "wan")
        network = Network("wan")
        network.namespaces = {name for name in namespaces() - before if name.startswith(("net:", "pid:"))} & bench_namespaces()
        gone(network, f"kill: a network whose supervisor is killed {moment * 1000:.0f} ms after it began")


def bench_namespaces():
    """The namespaces of processes that are the bench's own, by their command line."""
    found = set()
    for process in Path("/proc").glob("[0-9]*"):
        with contextlib.suppress(OSError):
            if b"__keep" in (process / "cmdline").read_bytes():
                found |= {os.readlink(process / "ns" / kind) for kind in ("net", "pid")}
    return found


def baseline():
    print("The base line: ssh as it is, for comparison with the mesh.")
    expected = {
        "ssh-cold": "near 330 ms at 21 ms round trip",
        "ssh-shared": "near 49 ms at 21 ms round trip",
        "ssh-ctrl-c": "619 to 836 ms at 10 Mbit/s and 100 ms round trip",
    }
    for profile, cases in (("wan", ["ssh-cold", "ssh-shared"]), ("dsl", ["ssh-ctrl-c"])):
        result = run(RUN, profile, *cases, timeout=400)
        check(result.returncode == 0, f"baseline: {' and '.join(cases)} ran in the profile {profile}")
        if result.returncode:
            print(result.stderr)
        for line in result.stdout.splitlines():
            row = json.loads(line)
            print(line)
            if row["unit"] == "ms":
                print(f"      {row['case']}: {row['p50']:.0f} ms; measured before the mesh was designed: {expected[row['case']]}")


def main(names):
    sys.stdout.reconfigure(line_buffering=True)
    if os.geteuid() != 0:
        sys.exit("selftest.py: this needs root: sudo scripts/mesh-bench/selftest.py")
    wanted = profiles()
    extra = {
        "sizes": check_sizes,
        "first": check_first,
        "cases": check_cases,
        "udp": check_udp,
        "wakeups": check_wakeups,
        "together": check_together,
        "refused": check_refused,
        "kill": check_kills,
        "baseline": baseline,
    }
    names = names or [*wanted, *extra]
    if unknown := [name for name in names if name not in wanted and name not in extra]:
        sys.exit(f"selftest.py: unknown: {', '.join(unknown)}; there are: {', '.join([*wanted, *extra])}")
    if up := need(NET, "list").split():
        sys.exit(f"selftest.py: somebody uses the network {', '.join(up)}; take it down first: net.sh down")
    before = host_settings()
    try:
        for name in names:
            if name in extra:
                extra[name]()
            else:
                check_profile(name, wanted[name])
    finally:
        run(NET, "down")
    after = host_settings()
    changed = [name for name in {**before, **after} if before.get(name) != after.get(name)]
    check(not changed, f"the network settings of the host are as before{f', but not {changed}' if changed else ''}")
    print(f"{len(failures)} failed" if failures else "all passed")
    sys.exit(bool(failures))


if __name__ == "__main__":
    main(sys.argv[1:])

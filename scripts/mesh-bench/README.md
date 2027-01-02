# The mesh bench

A network of two to four machines inside one Linux machine, made slow, lossy or closed on purpose, to
measure Legion's mesh and to compare it with ssh. It needs root, and is meant for a virtual machine, a
CI runner or a test machine that is otherwise idle.

    sudo scripts/mesh-bench/run.sh wan ssh-cold ssh-shared >>results.jsonl   # measure two cases
    scripts/mesh-bench/compare.py results.jsonl                              # hold them against budgets.json
    sudo scripts/mesh-bench/selftest.py                                      # is the network what it says?
    python3 -B -m unittest discover -s scripts/mesh-bench                    # tests without a network or root

To look around in a network by hand:

    sudo scripts/mesh-bench/net.sh up nat
    sudo scripts/mesh-bench/net.sh exec nat laptop bash
    sudo scripts/mesh-bench/net.sh down nat

It takes Linux 5.16 or later with cgroup v2, `iproute2`, `nftables`, `util-linux`, `procps`, `ping` and
Python 3.10; the cases for ssh also take the OpenSSH client and server, `rsync` and `tar`. The kernel
needs the module `sch_netem`. Some of Ubuntu's kernels for clouds have it only in the package
`linux-modules-extra-$(uname -r)`; those for Azure 6.17 and 7.0, as on the runners of GitHub, bring it along.

## What is in a network

Up to four machines, `tower`, `laptop`, `pi` and `nas`, and `relay`, a place on the internet half way
between all of them. All but `lan` put each machine behind a router of its own.

| Profile | Mbit/s | Round trip | The way between the machines |
|---|---|---|---|
| `lan` | 100 | 2 ms | one switch, without routers |
| `wan` | 50 | 21 ms | public addresses. The line the first figures for ssh were measured on |
| `dsl` | 10 | 100 ms | public addresses |
| `far` | 50 | 300 ms | public addresses |
| `loss` | 50 | 21 ms | public addresses; 2 % of the packets are lost in each direction |
| `home` | 50 | 21 ms | routers that keep the source port, so that two machines can find a direct way by UDP |
| `nat` | 50 | 21 ms | routers that take another port for each destination, so that they cannot |
| `noudp` | 50 | 21 ms | routers that let out nothing but TCP to port 443 |
| `move` | 50 | 21 ms | `tower` is public, `laptop` has two networks to change between |
| `sleep` | 50 | 21 ms | public addresses; for cases that freeze a machine |

`profiles.conf` has the numbers. A new line in it is a new profile. A line holds back 100 ms of full packets
before it drops some, 200 ms in `dsl` and 20 ms in `lan`. Like the queue of many routers, it counts packets
and not their bytes: it holds 413 of them, and 166 in `dsl` and `lan`. Small ones fill it much sooner: in
`lan`, 166 with 60 bytes of content are 1.4 ms of traffic. In `home`, `nat` and `move`, TCP port 22 of a
router leads to the machine behind it, as people set it up for ssh. Names such as `tower` and
`relay.example.net` are in `/etc/hosts`, and lead to where the machine was when the network came up, also
after a move. There is no name server.

What a network is not: there is no IPv6 in it, so nothing can take a way the profile does not know. And
a machine that sleeps is silent and its programs stand still, but its clocks go on. On a real laptop
the monotonic clock stops, so a test of waking up by the clock needs a real one.

## Writing a case

A case is a file in `cases/`, named after the case, with up to four functions. It runs as root inside the
network and beside the machines, and `on` starts programs on them.

```bash
# What is measured, and its settings. RUNS=50
case_profiles() { [[ "$WAY" != web ]]; }   # optional: can it run in this profile?
case_setup() {                             # optional: what it takes, not measured
  bring "$LEGION" legion
  start tower node LEGION_HOME=/run/me/legion legion node run
  wait_udp laptop tower 41414
}
case_run() {                               # the measurement
  on laptop python3 -I "$B/lib/measure.py" command --runs "${RUNS:-50}" -- legion meta.version on=tower |
    report open ms open-sent B open-received B
}
case_teardown() { :; }                     # optional: for anything outside the network, however it ends
```

`sudo run.sh wan mesh-call LEGION=/path/to/legion RUNS=100` runs it. Names after the case are its
settings; `MACHINES=4` makes a network of four.

- `on <machine> [NAME=value...] <command...>` runs a program as the user `me`, in an empty home of
  that machine, `/run/me`. `root_on` does it as root.
- `start <machine> <label> ...` and `start_root` leave it running. Its output is shown if the case fails.
- `stop <machine>` ends all programs of a machine at once, as `kill -9` does. Its system lives on: it closes
  their connections and refuses new ones. When a machine loses power nobody hears of it. For that, call
  `net_sleep` and then `stop`, and `net_wake` before its programs start again.
- `bring <file> [name]` puts a program into the `PATH` of every machine.
- `wait_tcp <from> <host> <port>` waits until somebody answers, for 10 seconds at most. `wait_udp` does it
  for UDP: it asks with a QUIC packet of a version that does not exist. Every QUIC server has to answer
  that, and no connection begins, so the next one is still the first.
- `net_move laptop` changes to the other network, and back the next time. `net_sleep <machine>` and
  `net_wake <machine>` freeze one and let it go on. They return once it is done and packets pass.
- `address_of <machine>` is its own address, `reach_of` the one others find it at: that of its router, if
  that hides the machine. Both follow a move.
- `report <metric> <unit>...` reads rows of numbers, one column for each metric, and prints the results.
- `lib/measure.py` times a command and counts its bytes, or times Ctrl-C on a terminal that `yes` floods. If
  nothing came in the last half second before Ctrl-C, it ends with an error: a terminal that hangs is fast.
- `udp_serve` and `udp_run <host> <port>` from `lib/udp.sh` are the stream of the case `udp`: a server on
  tower, and the measurement on laptop. A case that forwards `$UDP_PORT` measures the same through the mesh.
- `$PROFILE`, `$RTT` (ms), `$RATE` (Mbit/s), `$LOSS` (%), `$WAY` and `${MACHINES[@]}` describe the network.

Only what goes through `report` reaches the output, and only when the whole case has succeeded. A command
that fails ends the case. Each case gets a new network, so nothing that one leaves behind, such as a program
or a hole in a router, helps or harms the next case of the same run.

`case_teardown` also runs when the case fails, and when Ctrl-C, SIGTERM or a closed terminal ends `run.sh`, be it
alone or with all that belongs to it, as `systemctl stop` does. If the messages go to `tee`, Ctrl-C ends that, too:
the teardown runs all the same, and what it prints is lost. `run.sh` sends SIGTERM to the case and to what it has
started, and gives the teardown 5 seconds. What the case has left outside the network stays there if something in
the foreground ignores SIGTERM for so long, and after `kill -9`.

## Results and budgets

    {"case": "ssh-cold", "profile": "wan", "metric": "time", "unit": "ms", "n": 20, "p50": 306.6, "p95": 308.5, "max": 308.6}

`p95` is the smallest measured value that 95 % of the runs do not exceed. Bytes named `-sent` and
`-received` are those of the network device of the machine that measures, with IP headers,
acknowledgements and repeats, without Ethernet. Bytes named `-out` and `-in` are those of the streams
alone, as Legion counts them.

`budgets.json` holds the budgets of the mesh. An entry names a case, its profiles and a metric, which
value of the result counts (`stat`), and the limit: `max`; or `round_trips` of the profile `plus` some
milliseconds; or `times` the value `of` another metric in the same profile, `plus` some more. `runs` is
the least number of runs that says anything. `elsewhere` lists the budgets that take something else than
this bench.
`compare.py` fails on a miss, and on a case that ran without a metric that a budget names, be it the one that
has the budget or the one it is compared with. With `--all` it also fails on a budget that was not measured.

The cases the budgets name, for the programs that come with the mesh:

| Case | Metrics |
|---|---|
| `mesh-call` | `open`, the call `legion meta.version on=tower` from a new process on an open connection; `first`, the first one. `sys.info` is no measure of the way, as it needs 250 ms itself |
| `mesh-terminal` | `echo` of a key; `attach`, the time and `attach-in`, the bytes until the screen is there |
| `mesh-ctrl-c` | `prompt`, and `prompt-beside-copy` while a file is sent |
| `beside` | `call-exec`, `call-hold` and `call-copy`, the call of `mesh-call` beside the endless output of a program, a folder copied through a program and a file copied by Legion; `transfer` of a file beside such a stream and `transfer-alone`. Each run counts the slower of the two directions |
| `mesh-exec` | `output`, 100 MB from a program, and `copy-down`, a file with the same 100 MB the same way; `input`, 100 MB into a program, and `copy-up` |
| `mesh-udp` | `down-lost`, `up-lost`, `down-delay-p99` and `up-delay-p99`, as in `udp` |
| `mesh-back` | `terminal` and `pipe`: from the network being up again to the first new byte |
| `mesh-idle` | `closed`, from the end of the last stream to the end of the connection |
| `mesh-bytes` | `sys-info-in` and `listing-in` |
| `mesh-copy` | `tiny-out`, `tiny-in`, `tree`, `big` and `video-growth`, with the files of `lib/data.py` |

The base line is what there is without the mesh, each described at the top of its file: `ssh-cold`,
`ssh-shared`, `ssh-ctrl-c`, `rsync`, `tar`, and `udp`, a plain stream of 20 Mbit/s for 5 minutes in each
direction. Of that, `down-delay` and `down-delay-p99` are the median and the 99th percentile of the delay
of all packets of a run, one way, and `down-disordered` counts those that a later one overtook. The case fails
if the sender was too slow for the stream, as a slower one says nothing about 20 Mbit/s.

`wakeups` compares programs that run anyway. It looks at the processes of the host, so the node can be the
one that is installed there, next to Tailscale, or one that somebody runs in a network of the bench:

    sudo scripts/mesh-bench/run.sh wan wakeups WATCH_mesh="legion guard,legion node run" WATCH_tailscaled=tailscaled

It watches for ten minutes, and prints for both how often a minute they went to sleep and so had to be
woken (`mesh-voluntary`), how often they were interrupted at work (`-involuntary`), and the percent of one
CPU they took (`-cpu`). Watch both in one run, so that they have the same ten minutes, and use neither.
Every program named has to run all the time, or there is no result: without the node, the guard alone would
look better than Tailscale.

## What it does to the host

Nothing stays and nothing of the host's network changes. The first process of a network, its keeper,
has network, mount and process namespaces of its own, and everything is built in there: addresses,
routes, firewalls, homes, even `/etc/passwd`. Should the keeper end, the kernel ends every program in
there, and the network is gone with them. A run is tied to its keeper, so killing the run does the same.

Outside there are only an empty directory in `/run/legion-probe-bench` and empty control groups of that
name. They go with the network; if everything was killed at once, the next `net.sh` or `run.sh` removes
them. The kernel keeps the modules it loaded for this. Programs see the files of the host, apart from
`/run`, but not its processes; those are in `$B/host/proc`, for root alone. They run with the number of the
user who called `sudo`, so that they can read what that user has built.

Runs beside each other do not see each other, but they share the processor: for figures, run one at a
time on a machine that has nothing else to do.

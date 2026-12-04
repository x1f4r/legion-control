# Machines: what a machine is doing, and waking it on the way

A machine's screen answers four questions without a terminal: is it on, is it busy, with what,
and is anything wrong. And when something a person starts needs a machine that is off, Legion
offers to wake it and carries on by itself.

Everything here is tools first: the screen shows what `sys.info` and `sys.procs` return and stops
programs with `sys.kill`, so an agent sees and can do the same.

## What the node reports

### `sys.info` gains

Every field below is optional. Absent means "this machine does not report it". A value is never
guessed and never zero as a stand-in.

- `parts` (argument): optional array of any of `os`, `cpu`, `memory`, `disks`, `gpus`, `sensors`,
  `battery`. Absent returns every section; unknown names fail with `invalid_args` listing the valid
  ones. `node`, `uptime_s`, and `boot_id` are always returned. Any section not asked for costs
  nothing: no CPU sampling sleep without `cpu`, no GPU probes without `gpus`, no disk listing
  without `disks`.
- `cpu.temperature_c`: the processor's package temperature.
- `gpus[]` carries `id` (`nvidia:0`, `drm:card1`, `apple:0`), `vendor`, `temperature_c`, `power_w`,
  `memory_shared` (`true` when the card shares system memory, with `memory_total` absent and
  `memory_used` holding current in-use bytes), `fan_pct`, and `fan_rpm`. Graphics cards that are
  not NVIDIA are listed where the system exposes them (Linux `/sys/class/drm`, macOS `ioreg`), with
  whichever metrics the driver gives.
- `sensors`: `{temperatures, fans}`, omitted when both lists are empty. `temperatures` holds up to
  16 non-CPU, non-GPU readings (`{chip, label?, kind, temperature_c}` with `kind` one of `disk`,
  `board`, `other`); NVMe drives are named by controller (`nvme0`, `nvme1`, …) with their drive
  model when available and report only the `Composite` sensor so multiple drives stay distinct.
  `fans` holds up to 8 non-GPU fan readings (`{chip, label?, rpm}`, where `0` is a real reading).
- `battery`: `{percent, state, on_ac, time_left_s}` with `state` one of `charging`,
  `discharging`, `full`, `unknown`. Absent on a machine without a battery.
- `unreported`: array of `{part, reason}` naming requested metrics that could not be reported
  (`cpu.temperature`, `gpu.load`, `gpu.memory`, `gpu.temperature`, `fans`, `disks`) and why
  (`not_exposed`, `no_sensor`, `needs_vendor_tool`, `asleep`, `not_permitted`, `busy`,
  `timed_out`). Never emitted for sections that were not asked for or for hardware that is simply
  absent (such as no battery).

Where they come from: Linux reads `/sys/class/hwmon` (CPU temperature, non-CPU/non-GPU
temperatures, and chassis fans), `/sys/class/power_supply`, and `/sys/class/drm` (including AMD
hwmon fans via `fan1_input` or `pwm1`/`pwm1_max`, shared-memory detection for integrated AMD/Intel
GPUs, and runtime power state so both `nvidia-smi` and `nvidia-smi pmon` run only when DRM finishes
and shows at least one active, non-suspended NVIDIA card), and asks `nvidia-smi` (including card
`index` and `fan.speed`) when active NVIDIA hardware is present. macOS reads graphics accelerators
through `/usr/sbin/ioreg -r -d 1 -w 0 -c IOAccelerator` (512 KiB capture limit; `memory_shared` is
set only for Apple silicon and Intel integrated GPUs) and the battery through `pmset -g batt`;
temperatures and fans there stay absent and are reported under `unreported` (`not_exposed`) rather
than read through private interfaces. Windows reads the battery through `GetSystemPowerStatus` and
NVIDIA cards through `nvidia-smi`; CPU temperature and chassis fans are reported under `unreported`
(`not_exposed`).

Each source is a separate probe with its own one-second limit and single-flight guard (`ProbeSlot`),
including disk listing (which falls back to local-only mounts on Linux if a FUSE or network mount
does not answer in time). If a command child survives termination after a timeout (for example in
kernel `D` state), its slot stays marked `timed_out` until the child exits so later polls do not
pile up stuck processes. A probe that fails or is slow leaves its fields out (reporting `busy`
when another call is already in flight or `timed_out` when it exceeds its limit); it never fails
the call and never delays it past that limit. Probes run side by side, so `sys.info` stays as fast
as its slowest single probe.

### `sys.procs` gains

- `gpu_memory` on a process, when the graphics driver reports memory per process.
- `sort: "gpu_memory"`.
- `self: true` on the node's own process and its ancestors, which no screen offers to stop.
- `protected`: `"self"`, `"system"`, or `"other_user"` (absent when Legion could stop it). On a
  grouped row it is present only when every member is protected, with the first reason in that
  order. This is display advice; `sys.kill` decides again per target at the moment it acts.
- `group: true`: one row per program instead of one per process. Processes belong together when
  they have the same name and the same user. A row is `{name, user, count, cpu_pct, memory,
  gpu_memory, members, more}`: the figures are sums, `members` is up to 64 `{pid, start_time}`
  pairs, busiest first, and `more` counts the members left out. `limit` and `sort` apply to rows.

`cpu_pct` keeps its meaning (100 is one whole core). The share of the whole machine is
`cpu_pct / cpu.cores`, and that is what a person is shown.

### `sys.kill` gains

- `targets`: 1 to 64 `{pid, start_time}` pairs as an alternative to `pid`. `start_time` is
  required here, so a process id that was reused in the meantime is never stopped by mistake.
- The result lists each target as `stopped`, `gone` (already ended), `reused` (another process
  has that id now; nothing done), `still_running`, or `refused` with a `code` and a sentence.
- Without `force` the tool asks the processes to exit and waits up to five seconds. What is left
  is `still_running`, and the caller decides whether to call again with `force`.
  - On Linux and macOS, asking sends `SIGTERM` and `force` sends `SIGKILL`.
  - On Windows, asking posts `WM_CLOSE` to the process's top-level windows, nothing else; a
    process with no windows reports `still_running` right away with a sentence saying it must be
    forced. `TerminateProcess` is used only with `force`.
- Refused always: process id 0 and 1, the node's own process and its ancestors, and non-leader
  thread ids on Linux. A process of another user is whatever the operating system answers,
  reported per target.

The effect stays `destroy`, so who may stop programs is what the role already says.

## The screen

Overview, top to bottom. Nothing is shown for a value the machine does not report: no empty
meters, no dashes.

1. **State.** One line: "On for 3 days" with "Busy" when the processor or a graphics card is
   above 60 percent, otherwise "Idle". The existing lines for off, asleep and waking stay.
2. **Meters.** Processor, Memory, Graphics (use and memory; one row per card when there are
   several), Storage (the fullest real disk, as free space), Temperature (the hottest reported
   part), Battery. A meter turns amber when it needs attention: storage under 5 percent free,
   85 °C or more, battery at 15 percent or less while not charging.
3. **Using it now.** Up to five programs from `sys.procs {group: true}`, those using at least
   5 percent of the whole processor, 5 percent of memory, or 256 MB of graphics memory. Each row
   is the name, "× 12" when it is several processes, and its largest figure in words: "62% of the
   processor", "9.1 GB of graphics memory". When nothing qualifies: "Nothing much is running."
   Tapping a row opens a sheet with all its figures, since when it runs and as whom; with
   Technical details also the command line and process ids.
   - **Stop** asks first: "Stop rustc on tower? Anything unsaved in it is lost." It sends the
     row's members as `targets`. If some are `still_running`, the sheet says so and offers
     **Force stop**. Refusals are shown as the sentence the node gave.
   - A device that may not stop programs sees the sentence that says so instead of the button,
     as everywhere else.
4. **Running** (jobs started through Legion) and the details list stay as they are.

Refreshing: while Overview is visible and the app is in front, `sys.info` and
`sys.procs {group: true, limit: 12}` every five seconds. A tick is skipped while the previous
answer is outstanding, so calls never pile up on a slow connection. Values older than fifteen
seconds are dimmed. Hidden screens ask nothing.

On the Machines list a machine gets one amber word when a meter above is amber ("Storage almost
full", "Running hot", "Battery low"), from the `sys.info` the list already has. No extra calls.

## Wake it and continue

When a person starts something that needs a machine that does not answer, and that machine can
be woken, and this device may use `power.wake`, they get one sheet instead of an error:

> **tower is off.**
> Wake it and continue · Not now

On yes, Legion sends the wake through a machine that is on, then asks `fleet.ping` every three
seconds for up to three minutes, showing "Waking tower… 0:24". When the machine answers, the
thing the person started happens, exactly once.

- What counts as started: opening the machine's screen or its files, sending or moving a file to
  or from it, running an action or a command on it.
- If the person leaves the screen while waiting, opening a screen is forgotten. A transfer, an
  action or a command they started still runs when the machine answers, and reports in Activity.
- If it does not answer in time: "tower did not answer after 3 minutes. It may need longer to
  start, or waking it may not be working." with Try again.
- Two things waiting for the same machine share one wake and one sheet.
- Nothing wakes a machine without a person pressing the button for that occasion. A device that
  may not wake machines, or a machine without wake set up, keeps today's plain sentence.

In the interface this is one helper, `ensureAwake(machine)`, that every such starting point
goes through, and one shared sheet.

Agents need nothing new: `power.wake` with `wait_s` already sends and waits. The handbook's
agent page gets the three-line recipe.

## Check-up (`meta.doctor`)

`meta.doctor` produces both a human-readable summary and a stable machine-readable result so agents
and the Check-up screen inspect the same facts.

### Arguments

- `only`: optional `"health"` or `"setup"`.
  - `"health"` runs only local health checks (never setup notes and never remote fleet pings, even
    when `quick` is `false`).
  - `"setup"` runs only local setup and environment checks.
  - Omitted runs health, setup, and (unless `quick: true`) fleet reachability checks.
- `quick`: optional boolean (`false` by default). When `true` and `only` is omitted, skips remote
  fleet pings and `devices.toml` drift checks.

### Result format

Top-level fields:

- `ok`: `true` when every returned check has `ok: true`.
- `node`: this node's name.
- `now`: current UTC time in RFC 3339 format with milliseconds (`2026-12-04T12:00:00.123Z`), read
  as the reply is built so callers can compare clocks across machines.
- `legion`: `{version, build?, sequence, install}` where `sequence` is the compiled monotonic build
  sequence (`0` for development builds) and `install` is `"direct"`, `"deb"`, `"pacman"`, or
  `"homebrew"`.
- `acknowledged`: optional list of accepted notices (omitted when empty).
- `checks`: array of check objects, each with:
  - `id`: stable dot-separated identifier to branch on.
  - `group`: `"health"`, `"setup"`, or `"fleet"`.
  - `name`: short display title.
  - `ok`: `false` on failure, `true` on pass or warning.
  - `warning`: `true` when `ok` is `true` and attention is needed.
  - `detail`: one plain-language sentence.
  - `hint`: optional next step when `ok` is `false` or `warning` is `true`.
  - `data`: optional structured JSON payload for checks that carry typed facts.
  - `fix`: optional `{kind, allowed}` when a built-in fix exists; `allowed` is evaluated against
    the caller's policy on this node.

### Check ids and `data` shapes

**`health` group** (returned by `only: "health"` and full runs):

| `id` | When present | `data` shape |
| --- | --- | --- |
| `config.dir`, `state.dir` | always | absent |
| `config.<stem>`, `config.tools`, `config.tools.<stem>` | always (per registered config doc and `tools.d` source) | absent |
| `disk` | always | `{disks: [{mount, total, available, level, holds_state}], timed_out?: true, busy?: true}` (`level` is `"ok"`, `"low"`, or `"full"`; read-only media and boot mounts are skipped unless holding the state directory; full state disk sets `ok: false`, other low/full disks, empty mount reads, or busy/timed-out mount enumeration set `warning: true`) |
| `update` | always | `{development?: true, command?: string, newest?: {version, build, sequence, channel, published_at}}` (local-only check against verified signed sets in `<state_dir>/updates`; never touches the network) |
| `clock` | always | `{synced: bool}` on Linux (via `adjtimex(2)` `maxerror < 16 s`, matching `timedatectl`); `{}` on macOS and Windows |
| `serve` | Linux when `legion-serve.service` is installed | `{unit, enabled, active, state}` (`activating`/`reloading` is a warning without a fix; enabled and stopped/failed sets `ok: false` with fix `start_serve`; running with lingering disabled sets `warning: true`) |
| `seal` | always | `{supported: bool}` (matches compiled stream tunnel capabilities) |
| `power.pending` | when a sleep, restart, or shutdown is pending | `{action, since}` |
| `devices.principal_conflicts`, `devices.orphaned`, `devices.duplicate_keys`, `devices.foreign_keys`, `devices.quarantined`, `devices.conflicts`, `devices.role_conflicts`, `devices.rollback` | only when the corresponding paired-device issue exists | absent |

**`setup` group** (returned by `only: "setup"` and full runs):

- `install`, `path`, `linger` (Linux), `ssh`, `sandbox` (when decode worker is enabled),
  `previews`, `policy.exec`, `policy.unmarked` (when unmarked device principals exist),
  `fleet.self` (when node name is missing from `fleet.toml`). None carry `data` or `fix`.

**`fleet` group** (returned only on full runs with `quick: false`):

- `fleet.ping.<machine>` (one per peer in `fleet.toml`), `fleet.devices` (when `devices.toml`
  drifts across peers). None carry `data` or `fix`.

### Fix kinds

| `fix.kind` | Check `id` | Action / tool required | When offered |
| --- | --- | --- | --- |
| `update` | `update` | `meta.update` | Direct install (`install: "direct"`) when a newer verified signed build for this OS/arch is held locally (`fix.allowed` reflects whether the caller may run `meta.update`). Package-managed installs omit `fix` and populate `data.command`. |
| `start_serve` | `serve` | `svc.start` | Linux when `legion-serve.service` is enabled and neither active nor starting/reloading (`fix.allowed` reflects whether the caller may run `svc.start`). |

## Later: a day of history

A small line per meter showing the last day needs samples taken while nobody is looking, and a
node is not always running. That will be a `sys.history` tool fed by a once-a-minute sampler
(inside `legion serve` where that runs, otherwise a timer the installer sets up), kept in a
fixed-size file. It is its own piece of work because it changes what the installer puts on a
machine; this document does not include it.

## Tests

- Each probe against fixtures: a `hwmon` tree, a `power_supply` tree, a `drm` tree, recorded
  `nvidia-smi` output, including missing, malformed and slow sources.
- Grouping: sums, ordering, the 64-member cap and `more`.
- `sys.kill` with `targets`: stopped, already gone, a reused id, one that ignores the request
  until forced, and each refusal.
- Interface: meters absent when values are absent; amber thresholds; the stop and force-stop
  flow; refresh never overlapping; wake and continue with a clock under test control, including
  timeout, leaving the screen, and two waiters sharing one wake.

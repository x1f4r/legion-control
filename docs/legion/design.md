# Legion: the everything API

One small Rust binary, `legion`, on every machine you own. It gives people and AI agents one
uniform, self-describing set of tools for the machine it runs on and for every other machine it
can reach: system state, commands and long-running jobs, files and file transfer, projects,
services, power, and the fleet itself.

This page is the design the Rust workspace is built to.

## The idea in five sentences

1. **Everything is a tool.** A tool has a name (`fs.read`), a description, a JSON Schema for its
   arguments, and an *effect* (`read`, `write`, `exec`, `destroy`, `power`, `admin`). Nothing is
   reachable that is not a tool, and every tool is listed by the binary itself.
2. **Every tool runs anywhere.** A call carries an optional `on` — a machine, a list of machines
   or `all`. The node you talk to runs it locally or forwards it; the answer has the same shape
   either way.
3. **A machine is anything that gives you a pipe to a `legion` process.** By default the pipe is
   `ssh <host> legion rpc`. It can be any command (`docker exec`, `wsl`, a test harness). There is
   no daemon to keep alive and no port to open: if ssh works, Legion works.
4. **Three doors, one registry.** The command line, MCP (for AI agents) and an optional HTTP
   endpoint are thin adapters over the same tool registry. A tool added once appears in all three.
5. **Permissions are checked where the work happens.** Each node decides what a caller may do from
   its own policy file, writes every call to an audit log, and never trusts a caller to have
   checked first.

## Vocabulary

| Word | Meaning |
| --- | --- |
| node | a running `legion` process that owns a tool registry on one machine |
| machine | a named entry in the fleet file; one or more *systems* (a dual boot machine has several) |
| system | one operating system of a machine, with its own way of being reached |
| tool | a named operation with a schema and an effect |
| principal | who is calling: `owner`, `agent:claude`, `agent:gemini`, `phone`, … |
| role | a named set of allow and deny rules a principal is given |
| door | how a call arrives: `cli`, `mcp`, `http`, `rpc`, `stream`, `ssh`, `mesh` |
| job | a command that outlives the call that started it |

## Workspace

    Cargo.toml                 workspace, shared dependency versions and lints
    crates/
      legion-proto/            wire types only: requests, replies, errors, tool specs (serde)
      legion-wire/             what machines say to each other over the mesh: frames, opening messages,
                               resumable streams, and the seam to dial through; opens no socket
      legion-link/             client side of the wire: sessions over any pipe, shared ssh commands,
                               invites, device keys, and optional in-process ssh / local pipes
      legion-content/          ticket-authenticated, single-range HTTP file streaming with safe
                               headers, shared by the HTTP door and the app
      legion-os/               the one place platforms differ: shells, process trees, detaching,
                               process identity, atomic files, locks
      legion-xfer/             the transfer engine: hashes, tree listings, plans, tar streams,
                               resumable single files; knows nothing about machines
      legion-update/           signed update sets: manifest, SHA256SUMS + Ed25519 verification,
                               trusted release and optional build-time preview keys, sequence floor
      legion-core/             node: registry, context, policy, audit, config, paths
      legion-mesh/             encrypted connections between machines that know each other's keys
      legion-term/             terminals and programs that outlive the connection they came from
      legion-tools/            the built-in tool families, one module per family
      legion-net/              reaching other nodes: connectors, sessions, router, transfer, updates
      legion-doors/            MCP (stdio and HTTP) and the JSON HTTP API
      legion-ssh/              an ssh server at the caller, which turns channels into our streams
      legion-relay/            the relay server, for machines that cannot reach each other directly
      legion-node/             the process that answers other machines, and its guard
      legion-cli/              the `legion` binary: argument parsing and wiring

Dependencies point one way: `proto ← wire`, `proto ← link` (and `os, wire, mesh ← link` only for its
features), `proto ← content`, `proto ← update`, `wire ← mesh`, `os, wire ← term ← ssh`,
`os, wire ← core`, `core, term, xfer ← tools`,
`link, tools, update ← net`, `content, core ← doors`, `core, mesh ← relay`, and
`doors, mesh, net ← node`, with `legion-cli` wiring them together. Only `legion-mesh` and
`legion-relay` use iroh, and none of its types shows outside them. `legion-os`, `legion-xfer`,
`legion-content` and `legion-update` know nothing about tools or policy, and `legion-tools` never
knows a call came from another machine; `legion-net` wraps a local registry and adds the tools that
only make sense across machines.

Never name a source directory `bin`: the repository ignores `**/bin/`.

## Wire protocol

Newline-delimited JSON-RPC 2.0 over any byte stream. `legion rpc` speaks it on stdin and stdout;
stderr is for human-readable diagnostics only and is never parsed.

| Method | Params | Result |
| --- | --- | --- |
| `hello` | `{client, version, protocol}` | `{node, version, protocol, os, arch, systems, system?, boot_id?}` |
| `tools` | `{if_hash?}` | `{tools: [ToolSpec], hash?, same?}` |
| `call` | `{tool, args, as?, on?, hops?, behalf?}` | the tool's result object |
| `cancel` | `{id}` | `{}` |

While a call runs the node may send notifications, `{"method":"event","params":{"id":<call id>,
"kind":"stdout"|"stderr"|"progress"|"log","data":…,"machine"?:…}}`. A client that does not care
ignores them.

A client that keeps lists of tools sends the hash of the one it has in `if_hash`, or an empty one to
learn the hash. The node adds `hash` to its answer then, and when the two are equal it leaves the
list out and says `same`. The hash is the first 32 hex digits of BLAKE3 over the canonical JSON (keys
sorted by bytes, no whitespace) of the result without `hash` and `same`. A client works it out from
what it received and never keeps a list under a hash that the list does not give. Without `if_hash`
the answer is only the list.

`behalf` names, by the keys they have on the mesh, the machines and devices a forwarded call is made
for, so that the next machine can record them with what the call starts. At most 8 are read, and
what is no key is left out. It gives no rights.

`protocol` is an integer, starting at 1. A node refuses a `hello` whose protocol it does not
speak with the `unsupported` error and says which it does. Additive changes (new tools, new
optional fields) do not bump it.

### Results and errors

A successful call returns the tool's own JSON object, never a bare scalar. A failure is a JSON-RPC
error whose `data` is:

    {"code": "denied", "message": "…", "hint": "…", "machine": "tower", "details": {…}}

`code` is one of a closed set, the same in every door, so an agent can branch on it:

`invalid_args`, `unknown_tool`, `not_found`, `exists`, `conflict`, `denied`, `unreachable`,
`timeout`, `cancelled`, `busy`, `unsupported`, `failed`, `internal`.

`message` says what happened in one sentence. `hint`, when present, says what to do about it.
Messages and hints are written for someone who has never seen the source.

### Fan-out

`on` naming more than one machine returns `{"results": {"<machine>": {"ok": …} | {"error": …}}}`.
Machines are called concurrently and one failing never fails the others.

### Bulk data

JSON carries control, never bulk bytes. File content beyond what `fs.read` allows in one reply
(1 MiB) moves over a second pipe, `legion stream`. Its first line on stdin is one JSON object
carrying `protocol` (starting at 1), `op`, optional `as`, and the operation's fields; raw bytes
follow in the direction the operation needs. The node's first line on stdout, before any reply or
refusal, is `{"protocol": 1, "capabilities": ["blocks", "if_exists", "rename", "stream.relay", "stream.tunnel", "stream.relay.tunnel"]}` (older nodes
emit `{"protocol": 1}` without `capabilities`) so both ends agree on the protocol version and
optional stream capabilities before bulk bytes move (waiting up to 60 seconds for the handshake and
first reply, and 120 seconds without a byte after that, except active `tunnel` pipes which have no
idle timeout). A long line, such as a list of blocks or a header with many ranges, may take longer
than that as long as some of it keeps moving, up to 30 minutes; a relay, which passes on whole
lines, meanwhile writes the `busy` lines itself. For a header that is what the program that carries
it takes, and `ssh` takes even the longest (about 600 kB) at once. Over `ssh` it so has to arrive
within those 120 seconds, which takes 5 kB/s; if it does not, the file is sent whole. While an
operation works on something long it writes `{"busy": true}` every 10 seconds (every second during a
`patch`, and every 11 during a `put`, which asks with one more) where a reply line is awaited. A
transfer and a relay give up on a node that said nothing but that for 6 hours, a relay counting from
the last byte that node took:

| `op` | Header | Then |
| --- | --- | --- |
| `manifest` | `{protocol, op, root, checksum?, exclude?}` | one JSON line per entry on stdout, then `{done, entries, skipped}` |
| `stat` | `{protocol, op, path, name?, checksum?, if_size?, if_hash?, blocks?}` | one JSON line `{kind, size, mode?, hash?, mtime?, partial?, case_insensitive?}` on stdout. With `blocks: true` it also has `{block, blocks}` for a file of more than one block that was hashed and does not have the hash `if_hash`: the `hashes` that `blocks` would give of the whole file, from the same reading. `block` is the smallest length `blocks` allows for a file of that size. They can be missing: from a node without the capability `blocks`, and when the file could not be read in blocks or kept changing. `mtime` is left out when the file changed while it was hashed, too |
| `blocks` | `{protocol, op, path, name?, block, length?}` | one JSON line `{size, mtime, block, hashes}` on stdout: for every `block` bytes of a regular file, or of its first `length` bytes, the BLAKE3 chaining value of that subtree of the file (not the hash of the bytes alone), 64 hex digits each with nothing between them. `block` is a power of two, at least 64 KiB, and large enough that there are at most 65536 blocks, so the line stays under about 4 MiB (capability `blocks`) |
| `get` | `{protocol, op, path, name?, offset?, length?, keep_open?}` | one JSON line `{size, offset, length, mtime, keep_open?}` on stdout, then `length` bytes from `offset` (to the end when `length` is absent; followed by `{"done": true}` when `keep_open` is true) |
| `get_ranges` | `{protocol, op, path, name?, ranges: [[offset, length], …]}` | the same line, then just the bytes of those ranges, one after the other. They are in order and apart from each other, at most 65536 of them (capability `blocks`) |
| `put` | `{protocol, op, path, name?, size, hash, mode?, mtime?, if_exists?}` | `{offset}` on stdout (what is on disk decides where it starts; `if_exists` accepts `"replace"`, `"fail"`, `"skip"` or `"rename"`, refusing existing files atomically with `exists` under `"fail"`); bytes on stdin; `{ok, size, hash}` when verified and renamed |
| `patch` | `{protocol, op, path, name?, size, hash, ranges, mode?, mtime?}` | like `put`, except that stdin carries only what `ranges` hold from `offset` on, and the rest is read from the file being replaced (capability `blocks`; only when that is a regular file, and only to replace it) |
| `pack` | `{protocol, op, root, names: […]}` | `{ready, skipped}` on stdout, then a tar stream of those names |
| `unpack` | `{protocol, op, root, entries: [{path, kind, size?, hash?, target?}]}` | `{ready}` on stdout; a tar stream on stdin (only the planned `entries` are accepted, verified before replacing the destination); `{ok, files, …}` when done |
| `delete` | `{protocol, op, root, names: […]}` | `{removed, skipped}` on stdout |
| `relay` | `{protocol, op, on, request, as?, hops?}` | forwards the inner direct stream `request` to fleet machine `on` (serving locally when `on` names this node); the relay checks the caller's principal against its own policy without checking paths, then passes that principal on so the target enforces its own policy and path confinement; bounded buffers, hop cap, heartbeat pass-through, and audit logs on both nodes |
| `tunnel` | `{protocol, op, as}` | accepts no destination fields; connects only to this node's own `sshd` (see below), replies `{"tunnel": true}` on stdout, then copies raw bytes bidirectionally with bounded buffers, live revocation checks, and no idle timeout |

With `name` an operation is about that file of the tree `path`. Names are written as in a listing, with
`/`, and only the node joins the two, as a `\` is a separator on one system and a character on another.
On top of the right to the path, the node holds the file to what an archive of the tree is held to, as
it may be looked at long after the tree was listed: reading follows no link, neither on the way from the
tree to the file, as in a `pack`, nor one that the file itself has become, and writing follows none that
leads out of the tree, as in an `unpack`. It does the work with the path it checked, and for a `put` or
`patch` looks again right before the file is put in place. A node that does not know `name` finds a
directory at `path` and refuses. A `get` with `keep_open` takes no `name`.

A header is at most 64 MiB long and holds at most 262144 values, the names of its fields counted
too, because a short value takes some hundred times the memory of its text. A node and a relay stop
reading at the first value too many and answer `invalid_args`. A transfer stays below both: it sends
at most 20000 names or entries at once, of about 4 MiB of names, and refuses more `exclude` patterns
than that itself before it opens anything. Of a header longer than 16 KiB, which is more than the
audit log keeps of any call, the log is given the length of each list and not the list.

A `put` or `patch` replaces nothing once its sender has gone away, which can be long after the last
byte arrived: what is left is to copy the rest of an old file, to sync and to hash. The node stops
when it sees its output closed or cannot write a `busy` line, and asks once more right before it
places the file, by writing one. Then it makes sure that the partial file is still the one it
hashed, gives it its mode and renames it. If anything about the file changed meanwhile, its mode or
a link to it as well as its content, it is hashed once more, and only refused (`conflict`) when it
holds something else or has another file's place. What had arrived stays as the partial file, which
only its owner can read and write, so the next one of the same file continues from it, and only
places it when it was complete.

The question is only as good as the connection: a line that something on the way still takes counts
as an answer. So the file can still be replaced when it comes to be placed

- after a cancel, within the time the other node takes to hear of it. A transfer kills the `ssh` that
  sends the file at once, which leaves the way to the other node, about 0.1 seconds on a local
  network; the SSH connection it shares goes on. A file for the node that runs the transfer has no
  such gap. Another connector program than `ssh` is given 2 seconds to end, and one that passes
  lines on may take the question for that long.
- through a relay, up to a second later than that: it looks every 0.1 seconds whether its caller is
  there, and then gives the connection to the next node up to 0.6 seconds to end. One on Windows
  cannot look and learns it when it passes on a line: after up to a second of a `patch` or 11 of a
  `put`, or not before the file is placed.
- when whoever runs the transfer is killed itself, so that it cannot stop its `ssh`: until the next
  line is due, which is a second for a `patch` and 11 for a `put`.
- when the connection is lost without the other node being told, until its system gives up on it.
- when somebody touches the partial file while the question is open: for as long as it then takes to
  hash it once more, after which nobody is asked again.

What was hashed is what is placed, except when somebody who can write to the partial file does so in
the moment between that check and the rename, or within the same tick of the file system's clock as
the last write before it was hashed (a few milliseconds on Linux). Nor does it show when somebody
writes through a shared memory mapping that they had already written through, since the file's times
need not change again then. Only processes that may write to the partial file, which is private to
the node's user, can do any of this. On Windows nobody can write to it from before it is hashed
until it is placed, unless they had it open for writing already; then a write that puts the time of
the last one back is not noticed.

The file operations are the same permission-checked operations as the `fs.*` tools (`fs.read` for
`manifest`, `stat`, `blocks`, `get`, `get_ranges` and `pack`; `fs.write` for `put`,
`patch` and `unpack`; `fs.remove` for `delete`), audited with door `stream`. A `patch` needs
`fs.read` on its path as well, because its sender learns whether the old content has the hash they named: here, at every relay it
passes, and until the end. It is looked at again once the result is hashed, before the file is
placed or anything is said of the hash, and when it is gone the partial file goes too. The audit log
keeps the number of ranges, not the list. Every check that is repeated while bytes
move, at a relay too, starts over from whom the caller acts as: when the caller may no longer act as
the principal the operation was started for, it ends, whatever that principal or the caller itself
may do. A `tunnel` grants no access on its own, as everything
inside the pipe is authenticated by the target's `sshd` against the caller's own key and forced
command; the rules below decide only who may open one and where it may lead:

- **Who may open one.** A tunnel is always wrapped in `relay`, and which rule applies follows from
  how the session reached the machine, never from the request's own fields such as `hops`. A
  session through `legion gate` is always a first hop at a relay: it needs a live, unrevoked
  device pairing (`--pairing`) whose principal is not `nobody`, so a hand-written restricted key
  without one cannot relay a tunnel at any hop count. Any other SSH session is taken as a relay
  forwarding a device: it must delegate and carry the device's principal in `as`
  (`tunnel_requires_delegate`, `tunnel_requires_relay`). The target applies that rule to every
  login but a paired device's own, so a fleet machine that logs in through a restricted key pinned
  to `owner` can still end a chain. HTTP tokens, a relayed
  tunnel request carrying no `as` from a session that is not a paired device, and a `relay` that
  names the relay itself are refused with `denied` (`details.reason` `tunnel_requires_pairing` or
  `tunnel_self`); a bare `tunnel` from a paired device is refused with `tunnel_requires_relay`.
  The owner's own OpenSSH login looks the same as a fleet relay here (see `security.md`, TM-5.1).
- **How many.** Each pairing holds at most 4 open tunnels on its first relay, counted in that
  relay's device-session registry; a fifth is refused with `busy` (`details.reason =
  "tunnel_limit"`) until one closes.
- **Where it leads.** The target dials its own `sshd` on its advertised port at `127.0.0.1`, then
  `::1`, then at the addresses its advertised hosts resolve to, but only those this machine's
  network interfaces hold while they are up, read from the operating system's interface table
  (`getifaddrs`, `GetAdaptersAddresses`). An IPv4-mapped IPv6 address is read as the IPv4 address it carries;
  loopback addresses count across a listed loopback network (`127.0.0.1/8`), so `ListenAddress
  127.0.0.2` works; unspecified, multicast, broadcast and IPv4-compatible IPv6 addresses never
  count. Neither a caller nor a name that resolves elsewhere can point it at another machine. When
  nothing answers it refuses with `unreachable` and `details.reason = "own_sshd_unreachable"`.

What only newer nodes can do has operations of its own, not fields in an old one. A node takes no
notice of a field it does not know: it would answer a few ranges with the whole file, take them for
the whole file, or, as a relay, pass them on for a caller that may only write. An operation it does
not know it refuses with `unsupported`, as a relay or as a target, and a transfer then does without.
For the same reason `ranges` in any other operation is refused with `invalid_args`.
Only `blocks` of `stat` is a field: an answer without it is as good, and an older node is asked once.

Using distinct `relay` and `tunnel` operations and greeting capabilities (`stream.relay`,
`stream.tunnel`, `stream.relay.tunnel`) ensures older nodes fail cleanly with `unsupported` rather
than misreading a header. When a controller app (`legion-link`) cannot reach a known node directly,
it opens a relayed `tunnel` and runs its in-process SSH session end-to-end inside it against the
target's pinned host keys. Until that node's first sealed session completes, it falls back to the
legacy `relay` path on the same relay when the relay or target answers `unsupported` or
`own_sshd_unreachable`. Once one completes, the app persists that per-node ratchet in its own state
and never reaches the node through unsealed `relay` again: it tries other relays, then fails. A
content stream opened through `relay` before the ratchet reopens through the sealed session on its
next window, and from then on stays with that machine: if the machine is forgotten, its next window
fails with `not_found` rather than going back to the relay. A reopen weighs its failures the way a
call does: it reads the ratchet afresh after each attempt, a target that cannot reach its own `sshd`
outranks a later relay's failure once the machine is ratcheted, and only a failure of the direct
route is reported as one. A call to one machine always goes through that machine's own route. A call
to several machines (`on: "all"` or a list) is split once any machine is ratcheted: each ratcheted
machine is called over its own sealed session, concurrently, and only the rest goes to the answering
node as one fan-out (for `all`, the machines that node's `fleet.list` names, plus itself, and every
ratcheted machine whether that list names it or not). The answering node's reply is cut down to
exactly the machines sent to it: an answer for any other machine is dropped, and a machine it leaves
out gets an error entry. The answers merge into the usual `{"results": {machine: {"ok"|"error":
…}}}`, and a ratcheted machine that cannot be sealed gets its own error entry, which names that
machine and puts the relay in `details.relay`. The ratchet governs what the app sends next, not what
is already on the wire. Every unsealed relay frame (a call or tools request, a content stream's
header and each window it asks for, a reopen, an upload's header and every byte of its body) is
written through one gate, `RelayGate`, built only by `Link::relay_gate(via, reach)`. The gate takes
the lock that sets the ratchet and, while holding it, either refuses or hands the frame's first
bytes to the transport; once the first byte is accepted the frame is finished. It refuses when any
machine the frame reaches other than the relay itself is ratcheted (for `on: "all"`, any ratcheted
machine but the relay). The relay envelope builders return a frame whose only write path is the
gate, so a new call site cannot write one ungated. A refusal (`unsupported`, `details.reason =
"seal_required"`, `details.cause = "ratcheted"`, `details.sent = false`) means nothing was sent:
single-machine routing restarts once from a fresh view of the ratchet, a fan-out re-plans its split
and resends at most once per machine, and the caller never sees the refusal unless the machine's own
route fails too. A refusal, and the `seal_required` a router returns, is known by a tag this process
sets and that never crosses the wire, so no peer's error passes for one whatever its details say.
Errors read from peers also lose `details.sent` and any `seal_required` reason with its `cause` on
arrival (so do the per-machine entries of a fan-out answer, for a list and for `on: "all"`), and a
peer's hello refusal keeps only its list of protocol versions. The HTTP door strips the same claims
from every error it serves, and its client strips them again. The interface shows a seal refusal
only when the app marks the error as this device's own: the app sets that mark from the tag when it
hands an error over, and JSON cannot carry it, so no tool result, fan-out entry or HTTP reply wears
it. A route claim in an error (`details.relay`, `details.sent`, `relay_too_old`, `target_too_old`)
only stops the interface from concluding that a machine lacks an app or cannot serve content; it
never makes the interface name a machine to blame, and such an error is shown in its own words. A
ratchet that engages while a route is being planned ends that plan the same way: the router plans
once more from the ratcheted view, and when no sealed route is left the call fails with
`seal_required` (`details.cause = "relay_too_old"` when the only relay left cannot tunnel). Engaging
the ratchet clears the machine's unsynced backoff and any relayed route recorded for it, and a call
through an unsealed relay that finishes later records neither. A request written before the ratchet
engaged finishes on its relay and is reported as that relay's answer. A content stream moves to the
machine's own route at its next window; a relayed window is capped at 4 MiB when the opener sets no
size, so that move comes soon. An upload's next write is refused, and the transfer layer reopens
once to resume over the machine's own route from the offset the machine confirms.

Until a request is written to a relay, any failure there ends only that attempt, and so does every
reply the relay gives to a tunnel request. Whatever the relay says (`denied`, `unsupported`,
`unknown_machine`, `own_sshd_unreachable`, `unreachable`, `timeout` or anything else), the app
writes its own error from a fixed set: it names the target (or the relay, for this device's own
standing there, such as a removed key), puts the relay in `details.relay`, is marked unsent, and
routing tries the next route. None of the relay's message, hint or details is kept, and only a
cancel made on this device stops routing. The one exception is the target answering through the
tunnel but failing its identity check (a host key that does not match, a refusal of this device's
key, or another machine's name): routing stops with that error, which names the relay in
`details.relay`. The tunnel may lead to an impostor, so the app fails closed rather than offer it
another route, at the cost of reaching that machine while the relay stays in its path. A call that
any node may answer moves past a node that failed before the request was written in the same way.
Once a request has been written, whatever comes back ends the call where it went, so a tool never
runs twice: an `unknown_machine` moves routing on only when it is unsent and names the relay it came
from. A final `seal_required` names the target and maps its `details.cause` to `relay_too_old`,
`target_too_old` or `unsupported`, never a string the relay sent.

Forgetting an introducer drops the machines learned from it, but the device remembers which of them
were ratcheted, by name and pinned host keys (`LinkConfig::ratchet_memory`, at most 64 records, kept
in the app's own state and never in a synced file). Keys are kept and compared as key type and key,
without the comment, so a record saved with whole key lines still matches. A machine learned again
under either comes back ratcheted; an entry with no SSH target, such as this device's own, leaves
the memory alone. Forgetting the machine itself forgets its ratchet. The app holds a new ratchet in
memory before saving it, so a failed save never leaves an unsealed copy that a later save would
write back; the next save carries it to disk.

Hashes are BLAKE3, written `blake3:<hex>`.

The remote command line is therefore always one of two fixed strings, `legion rpc` or
`legion stream`, with every path and value inside JSON. Nothing a caller supplies is ever quoted
for a remote shell, which is the only way to be right about `sh`, `fish`, `cmd` and PowerShell at
once. A reader of either pipe skips lines that are not JSON before the first reply, so a login
banner or a shell's own noise cannot break a session.

## Tools

Every tool takes one JSON object and returns one JSON object. Arguments are validated against the
schema before the tool runs. Paths accept `~`; relative paths are refused. Sizes are bytes, times
are RFC 3339 UTC, durations are seconds.

| Family | Tools | Notes |
| --- | --- | --- |
| `meta` | `meta.version`, `meta.whoami`, `meta.doctor`, `meta.init`, `meta.update` | who am I, what may I do, node health, first-run setup, self-update |
| `sys` | `sys.info`, `sys.procs`, `sys.kill` | OS, CPU, memory, disks, GPU, uptime, process control |
| `exec` | `exec.run` | bounded command: timeout, captured output, kills the whole tree |
| `job` | `job.start`, `job.list`, `job.status`, `job.logs`, `job.cancel`, `job.wait` | outlives the session |
| `fs` | `fs.list`, `fs.stat`, `fs.read`, `fs.write`, `fs.edit`, `fs.mkdir`, `fs.move`, `fs.copy`, `fs.remove`, `fs.find`, `fs.grep`, `fs.hash`, `fs.manifest`, `fs.tags`, `fs.thumb` | one machine |
| `fs` (fleet) | `fs.transfer` | between any two machines, or to and from this one |
| `fav` | `fav.list`, `fav.add`, `fav.remove`, `fav.set` | starred and pinned files and folders stored on the node |
| `proj` | `proj.list`, `proj.add`, `proj.remove`, `proj.status`, `proj.clone`, `proj.pull`, `proj.run`, `proj.discover` | named projects and where they live |
| `svc` | `svc.list`, `svc.status`, `svc.start`, `svc.stop`, `svc.restart`, `svc.logs` | systemd, launchd, Windows services |
| `power` | `power.status`, `power.sleep`, `power.restart`, `power.shutdown`, `power.cancel` | busy-gated; `restart` can name the system to land in; `cancel` calls a pending one off |
| `power` (fleet) | `power.wol`, `power.wake`, `power.switch` | wake a machine through a helper; restart one and confirm which system came back |
| `fleet` | `fleet.list`, `fleet.ping`, `fleet.add`, `fleet.remove`, `fleet.discover`, `fleet.install`, `fleet.sync` | the machines, reachability, remote install, config sync |
| `update` (fleet) | `update.list`, `update.read`, `update.publish` | signed update sets stored in `state/updates/` and propagated across the fleet |
| `config` (fleet) | `config.list`, `config.read`, `config.write`, `config.set_name` | shared configuration documents (`fleet.toml`, `policy.toml`, `projects.toml`, `tools.d/*.toml`) and machine name |
| `device` | `device.list`, `device.invite`, `device.set`, `device.remove`, `device.roles`, `device.endpoint` | paired controller devices, invite links, roles, and ssh endpoint |
| `token` | `token.add`, `token.list`, `token.remove` | bearer tokens for `legion serve` (hashes in `tokens.toml`) |
| `agent` | `agent.list`, `agent.add`, `agent.remove` | register Legion with AI coding agents through their own CLIs |
| `ext` | `ext.list`, `ext.show`, `ext.define`, `ext.remove` | tools you add yourself |
| `audit` | `audit.tail` | what was called, by whom |

Rules that hold for every tool:

- **Read tools never change anything**, including access times they can avoid touching.
- **Writes are atomic**: written beside the target, flushed, renamed over it. `fs.write` and
  `fs.edit` accept `expect_hash`; a file that changed since it was read fails with `conflict`
  instead of being overwritten.
- **Output is bounded.** Anything that can be large is paged or truncated, and the reply says so
  (`truncated: true`, `next`), so a reply never floods an agent's context.
- **Nothing is interpolated into a shell.** `exec.run` takes either `argv` (run exactly) or `cmd`
  (handed whole to the platform shell). Values a tool builds a command from are passed as
  arguments or environment, never spliced into a string.
- **A started thing is written down before it starts.** A job has a record with an id before its
  process exists, so a dropped link, a crash or a power cut leaves something to report on.
- **A destructive tool says what it will destroy.** `fs.remove` and friends accept `dry_run`.

### Jobs

`job.start` writes the job's record, then re-executes the binary as a detached supervisor. The
supervisor runs the command, appends its output to a log file and writes the exit record. State
lives under `state/jobs/<id>/`.

- Detaching is per platform and has to survive the session that asked: a transient
  `systemd-run --user --scope` where a user manager is running (logind kills what is left in an
  ssh session's scope), `setsid` otherwise; on Windows a process created outside the caller's job
  object, because sshd's job takes its children with it.
- A process is identified by its id *and* its start time, and a record also carries the boot id.
  A recycled process id never makes a dead job look alive.
- A job whose supervisor is gone without an exit record is reported as `interrupted`, naming how
  far it got. Reading a job's state never writes.
- `job.cancel` stops the whole process tree, and reports `cancelled` only once it is gone.
- `job.start` accepts a caller-chosen `key`. Starting again with the same key and the same
  command returns the existing job instead of a second one, so a retry after a dropped link is
  safe.
- An error of the launcher does not say whether the job runs: the supervisor may exist all the same,
  or come late. The job's folder does. The supervisor holds the lock for its whole life, writes the
  file `started` before it runs anything, and runs nothing once `exit.json` or `started` is there.
  `started` appears only once the file itself is safe on the disk, and is never taken back. If its
  folder cannot be synced, which some file systems never can, the job runs all the same, and a power
  cut at that moment could lose the mark. A supervisor that has not written it within 20 seconds of
  its launch is stopped, so on a disk that takes longer no job runs. So after an error `job.start`
  and a background `fs.transfer` take the lock and look: with `started`, or an exit record of a run,
  the job was started, and the error becomes a warning. Without, they write an exit record that says
  it never ran, still under the lock, and only then report that it did not start. If the lock is in
  use or cannot be taken, or the record cannot be written, the answer is an error with the job's id
  and `started: null`, which means unknown. Such a job is `starting` and not `interrupted`, however
  long ago that was, and `job.wait` goes on waiting, because its supervisor can still come.
  `job.cancel` settles it, and a reboot ends it. Once the launch is overdue, so does any `job.start`
  and, if the job is `exclusive`, a power action: it takes the lock and writes that record before it
  asks whether the machine is busy. Until then, and if that fails, the job keeps the machine busy.
  The lock alone proves nothing, except for jobs of versions that did not write `started`. They keep
  the rule they were made with: once its launch is overdue without a lock file, such a job is
  `interrupted` and frees its key and the machine, although its supervisor could still come and run
  it. A supervisor of such a version refuses the flag `--marks-start`, which every launch carries,
  so it never runs a job whose start nobody could see.

### Busy

A node is *busy* when a configured probe says so or a job marked `exclusive` is running. `power.*`
refuses with `busy` unless called with `force`, and says what is keeping the machine busy. A node
whose `node.toml` configures no probes reports `unmonitored`, which blocks unattended power
changes until the file says `busy = "none"` in so many words: not knowing is not the same as idle.

### Transfer

`fs.transfer {from, to}` where each side is `machine:/path` or a local path.

- One file: resumable. The destination keeps a partial file, the transfer continues from its
  length, and the result is renamed into place only after the whole-file hash matches.
- One file whose destination already holds another version of it: only the blocks that changed are
  sent. Both ends hash their file in blocks of one size, which follows from the size of the new one.
  The source does so in the same reading that gives the hash of the whole file (`stat` with `blocks`), so
  it reads its file once, and after that only what it sends. The destination does the same when the
  old file has the size of the new one; otherwise it reads its old file for the comparison alone
  (`blocks`), and of a longer one only the part the new one can share. Either way it reads the old
  file once more to copy what stays. Blocks at the same place are compared, and the destination puts
  the new file together in its partial file from the ranges that arrive and its own old file, which
  it opens once. So an edit in place or an append costs what it touched, while content that moved
  within the file is sent again. Everything after that is the same: the whole-file hash, the rename,
  and what an interrupted transfer leaves to continue from, which the next one again does with the
  changed blocks only. This is an attempt to send less and never decides whether the transfer works.
  It is made when one end is another machine, both advertise `blocks`, `if_exists` is `replace`, the
  destination is a regular file (not a link), and at least 8 MiB and a quarter of the file are left
  to send; when less than a quarter of that is shared, or an end refuses or does not get its list
  across, the file is sent whole. So it is, too, when the ranges to send do not get across, or the
  old file changed meanwhile and the result has the wrong hash. `bytes_sent` counts the bytes of the
  file that were sent. Once the changed blocks alone were tried, those of every attempt count;
  without that, when what an earlier copy had left turns out not to be the file's start, only those
  of the last attempt do, as before. Progress counts what the destination had already as done. Not in
  it are the lists the ends exchange: 1 MiB of hashes for each GiB from each end that is another
  machine, at most 4 MiB, and less than 1 MiB of `ranges` to each when changes are scattered all
  over the file. A source on another machine sends its list with the hash, before it is known
  whether there is anything to compare it with.
  The comparison is not free. An old file of the same size was read for its hash before, too, but
  one of another size is now read where it was not, and where little is shared that gains nothing.
  With 1 GiB, a link of 50 MB/s and a fast disk that is lost in the rest (22.2 and 22.3 s with
  nothing shared); 8 MiB in place of an unrelated 4 GiB took 0.29 s instead of 0.25 s. It shows when
  the destination has the old file on a slow disk and not in memory: an append of 4 MiB to 1 GiB on
  a disk of 150 MB/s took 15.6 s instead of 13.6 s over 110 MB/s, and 29.2 s instead of 27.7 s where
  memory holds less than the file. Over a link faster than that disk (280 MB/s) it took 15.3 s
  instead of 12.2 s, for far fewer bytes sent: the old bytes come from the slower of the two. With a
  source that is larger than memory too, on a disk as slow, the append took 35.0 s instead of 34.2 s
  over 110 MB/s. An edit in place was faster in each of these cases.
- A directory: both sides list their tree (size and modification time, or hash with
  `checksum: true`), only what differs is sent, and a second run sends nothing. When
  `checksum: true`, each unpacked file is verified against its planned hash before replacing the
  destination. `delete: true` removes what the source no longer has only after the new content has
  arrived (entries removed to make room for a kind change go first).
- In a directory, a changed file whose destination already holds another version of it is sent like a
  single file, with the changed blocks only, under the same conditions as one and when that saves at
  least 32 MiB of it: a file sent by itself takes connections of its own. These files go first, the
  biggest before the others and up to eight at the same time, unless they are big (512 MiB in all), and
  everything else follows in archives. Whatever does not work this way (an end refuses or does not say
  that the file arrived whole, a file has another size than was listed, it or a directory on the way to
  it is a link now, too little is shared) goes into an archive like any other file, and what becomes of
  it is decided there. Only a connection that is lost while the blocks are sent, or a destination that
  fails then, as with a full disk, ends the transfer, as either does during an archive.
  The partial file then stays beside the old one, and the next run continues it; one that the next
  run has no use for goes when the file is replaced, or with `delete: true` when the file goes. Nodes
  without `blocks` are asked nothing more than before. Progress counts what the destination had
  already as done, and starts such a file over, with another `attempt`, when it is sent whole after
  all.
  Without `checksum` listing reads no file, so here the comparison reads what was not read before:
  the source its file once more than for an archive, and the destination its old one, both at the same
  time. Each comparison is a connection to both ends, too, and sending the file another one. Files that
  cannot save 32 MiB are therefore not compared at all, and after eight files that were compared for
  nothing the rest is packed without comparing. As eight are compared at once, it can be up to seven
  more. None of the rest is bigger than the files compared before, so what is lost then is what smaller
  files would have saved.
  Seconds with a fast disk, each time with everything packed first and then as it is:

  | Files in the directory | no limit | 200 MB/s, 0.4 s to connect | 50 MB/s, 0.4 s to connect |
  | --- | --- | --- | --- |
  | 60 of 10 MiB, nothing in common | 0.7, 0.7 | 4.5, 4.5 | 13.9, 13.9 |
  | 30 of 10 MiB, 8 bytes changed in each | 0.4, 0.4 | 2.9, 2.9 | 7.6, 7.6 |
  | 30 of 40 MiB, 8 bytes changed in each | 1.1, 0.8 | 7.6, 4.8 | 26.5, 4.8 |
  | 30 of 40 MiB, nothing in common | 1.1, 1.2 | 7.7, 8.1 | 26.5, 26.9 |
  | 60 of 5 to 64 MiB, 1 MiB changed in every fifth and nothing in common in the others | 1.8, 2.0 | 12.3, 13.2 | 44.8, 43.2 |
  | 1 GiB with 4 MiB changed, and 70 small files | 1.0, 1.3 | 6.9, 3.2 | 23.0, 3.3 |

  A disk slower than the link costs more: each of the two reads takes as long as that disk needs for the
  file.
  A dry run only lists, so its `bytes_sent` counts these files whole.
- The bytes are relayed through the calling node, which can reach both ends directly. A machine
  reached `via` a relay cannot be an end of a transfer started elsewhere; run the transfer on the
  relay instead (`legion fs.transfer --on <relay> ...`). A direct path between two ends is an
  optimisation for later, not a different result.
- Where one folder lies in the other, a copy may hit its own source. Anything it would delete
  or overwrite there refuses the whole transfer (`invalid_args`) before the first change, and in a
  `dry_run` too; what only adds to the source goes on. What `exclude` leaves out of the copy is a
  part of the source all the same, unless a pattern leaves out the whole of a destination inside it.
  A listing does not name all there is: a folder that cannot be read, a name that is not UTF-8, a
  temporary file of Legion's own, and what is excluded in other letters where case is ignored. A file
  sent to a place in the source that such a gap may cover counts as overwriting something.
  Whether one folder lies in the other is told by the resolved paths and by the identity (device and
  inode) of the folders above them. Two names of one machine are found out by those identities and
  confirmed by the boot both sessions report; where one reports none, the transfer is refused.
  Not found out: a folder that two machines share over the network, and a source that is mounted a
  second time below the destination.

### Extension tools

A file in `tools.d/` defines a tool: name, description, effect, parameter schema and a command
(`run` as exact argv or `cmd` for the platform shell). Arguments reach the command as
`LEGION_ARG_<NAME>` environment variables and as one JSON object on stdin, alongside `LEGION_TOOL`,
`LEGION_PRINCIPAL` and `LEGION_NODE`. Oversized string arguments (over 32 KiB per variable or
96 KiB total) are refused by default (`large = "refuse"`); `large = "stdin"` omits the variable,
sets `LEGION_ARG_<NAME>_OMITTED=1` and leaves the full value in stdin JSON. Its standard output is
returned directly when it parses as a JSON object, as `{"value": …}` for other JSON, and as
`{"output": …, "truncated": …}` otherwise. An extension cannot take the name of a built-in tool or
any family registered in the built-in registry (plus reserved families), and defining one needs the
`admin` effect.

## Reaching other machines

`fleet.toml` names the machines:

    [machines.tower]
    mac = "02:00:00:00:00:01"
    wake_via = ["pi"]

    [[machines.tower.systems]]
    name = "linux"
    ssh = "tower"

    [[machines.tower.systems]]
    name = "windows"
    ssh = "tower-win"

    [machines.pi]
    ssh = "pi"                      # one system, the short way

    [machines.box]
    command = ["docker", "exec", "-i", "box", "legion", "rpc"]

`ssh` is anything the system ssh client accepts, so aliases, jump hosts, agents and Tailscale all
keep working and Legion stores no key. A command run over ssh gets a bare `PATH` that rarely
holds a user's own programs, so the node asks for `legion` and, failing that, the place the
installer puts it; a system's `program` setting names it outright when it lives elsewhere. For a machine with several systems the one that answered
last is tried first; only the running system answers, and its `hello` says which it is.

The node keeps one session per machine open while it lives and multiplexes calls over it by id,
so only the first call to a machine pays for the handshake. A session that dies is reopened once
before the call fails with `unreachable`, and a call is retried only if it was never sent.

On Linux and macOS, `legion` processes that follow each other share the SSH connection too, so a
second command line, hook or script pays only for starting `legion` at the other end. The first
`ssh` leaves its connection behind (`ControlMaster`, in `state/ssh/`). It ends two minutes after its
last use and takes no new sessions after ten.

- Its name is a hash of the target, everything `ssh -G` resolves for the call, the authentication
  agent and, on Linux, the cgroup and namespaces of the process. So another alias, another agent, a
  changed configuration, another network namespace or another service never ends up on it. The last
  matters because the `ssh` that holds a connection ends with the service, container or login session
  it was started in, and every session over it with it. Until then, or for two minutes, it counts as
  one of the processes there and keeps the directory it was started in busy.
- Calls share one connection. A transfer has one to itself that later transfers use again; transfers
  at the same time each make their own, since two over one connection take longer. More calls at
  once than the other end takes over one connection (`MaxSessions`, 10 by default) connect on their
  own, as without this.
- One that was already there is waited for alone for a quarter of the connect timeout, at most 2.5
  s. Then a new connection is tried beside it, and the first that answers is used. So a dead one
  costs that moment once, or twice that if the machine is gone. A caller that waits for more than
  half a second says so on the socket (its mode becomes `0o700`) until it has an answer. If it is
  killed before that, as by the time limit of a hook, the next caller tries a new connection at
  once. A machine that takes longer than 2.5 s to start `legion` keeps its connection and loses no
  time, but gains little, and starts a second one for most calls. Nothing is asked before one has
  answered, so no call runs twice, and all of it has to fit the connect timeout, which starts after
  the question to `ssh -G` (2 s at most); a transfer waits up to 60 seconds for the first to answer,
  as it did for the only one. If the machine answers but `legion` does not start there, the
  connection is kept, except when a signal ended it, which `ssh` reports like a lost connection. One
  over which `legion` started and then said nothing until the timeout is given up too, since that
  looks the same as a dead one.
- A transfer only joins a connection over which `legion stream` greeted before, which is noted on
  the socket (`0o010`). A version from before the greeting waits for a header first, so waiting for
  it to greet would take a minute instead of the refusal it gives at once. Another `program` gets
  another connection. Only if the program itself is replaced by such a version within the ten
  minutes does the next transfer take that minute, once.
- The one that lost is given up by putting an empty directory in the place of its socket: sessions
  over it go on, and it ends two minutes after them. `ssh` removes its socket by name when it ends and could
  remove that of its successor, so the directory keeps the name taken for a day.
- Nothing is added where the SSH configuration for the target sets `ControlMaster` or `ControlPath`,
  goes through a `ProxyJump` or `ProxyCommand`, or asks for something that belongs to one login:
  forwarding of ports, the agent, X11 or credentials, or a `LocalCommand`. The same goes for a key,
  certificate, agent, ticket cache or known hosts file named by a variable or a relative path, which
  can be another one for the next caller, for several known hosts files other than the usual two,
  which `ssh -G` prints like one with a space in its name, for a `KnownHostsCommand` or
  `PKCS11Provider`, and for a state directory that takes no sockets. Nor is anything shared where
  the answer can be another one by the time `ssh` connects: with a `Match exec` (which runs once
  more per call, for the question) or `Match localnetwork` that was looked at, or
  `CanonicalizeHostname`.
- What a node relays for paired devices over `legion stream`, and the HTTP door's reads from other
  machines, keep connections of their own.

`[ssh] reuse = false` in `node.toml` turns it off; an explicit `ControlMaster no`, or `ControlPath
none` alone, does not, since `ssh -G` reports them like the default. Windows' `ssh` cannot do it.

A call sent to a machine carries no target of its own: the machine that receives it runs it,
whatever it calls itself, so two fleet files that disagree about names can never send a call to
the wrong place. Reaching a machine through another is said out loud, never guessed, and `via` replaces `ssh`,
`command` or `systems` for that machine (a relayed entry has no direct transport of its own):

    [machines.shed]
    via = "pi"                      # ask pi to forward; pi must know shed too

A node that is asked to forward to a name it does not know answers `not_found`. It never runs the
call itself.

A node that forwards a call lends its own ssh identity to the caller, so it treats the call as
its own business: it authorises it against its own policy first, and writes it to its own audit
log with the machine it went to. The target then decides again by its own policy. A call has to
be allowed by every node it passes through.

`all` means this node and every machine in the fleet file. `fleet.discover` only offers machines
on the tailnet that belong to the same user as this node; a device someone shared in is not yours
to send commands to.

Waking is honest. `power.wake` asks a helper on the target's network to send the packet; the
helper takes the hardware address from its own fleet file, never from the request. The reply says
who sent the packet, and says `awake` only once the target itself answered. A sleeping helper is
never woken in order to wake something else.

Rebooting into another system is verified. The node arms the firmware for one boot with the
commands `node.toml` gives for that target, reads the setting back, and only then schedules the
restart a few seconds out so the reply still arrives. A machine counts as rebooted when it answers
with a different boot id and names the expected system, not when the link drops.

## Permissions

`policy.toml` on each node:

    default = "owner"               # the principal of a caller who names none

    [principals."agent:claude"]
    role = "operator"

    [roles.observer]
    allow = ["effect:read"]

    [roles.operator]
    allow = ["effect:read", "effect:write", "effect:exec"]
    deny  = ["fs.remove", "power.*"]
    paths = ["~/projects/**"]       # fs tools are confined to these roots

A rule is a tool name, a glob over tool names, or `effect:<effect>`. Deny wins over allow, and a
principal the node has never heard of gets the built-in role `nobody`, which allows nothing. With
no policy file at all, the only principal is `owner`, allowed everything: the default install
behaves like the shell it was started from.
Whatever its `paths`, a role's file tools stay out of the node's own configuration and state
directories unless the role allows `effect:admin`, so a role that may write files cannot rewrite
its own policy or the audit log of what it did.

How far a principal can be trusted depends on the door, and the design says so plainly:

- **A local shell is the owner.** `--as agent:claude` narrows what a cooperating agent can do and
  what the audit log records. It is a guard rail, not a wall: a process that can run the binary
  can run anything else the account can.
- **An ssh key can be a wall.** A key whose `authorized_keys` line forces
  `legion gate --as <principal>` can do exactly what that principal's role allows on that node.
  `gate` reads the command the client asked for without a shell and accepts exactly `legion rpc`
  and `legion stream`; anything else is refused.
- **An HTTP token is a wall.** Each token maps to one principal.

What the effects do and do not promise:

- **`exec` is as strong as the account.** A command can read, write and start anything the
  operating system lets the user do, so `paths` does not contain it: it only chooses where a
  command starts. A role that needs a real boundary does not get `exec`.
- **`write` can replace content; `destroy` removes things.** Denying `fs.remove` keeps files from
  being deleted, not from being overwritten with something else. Replacing a whole directory
  counts as destroying it.
- **Legion's own configuration and state belong to `admin`.** No file tool reads or writes the
  configuration or state directory for a role without the `admin` effect, whatever its `paths`
  say, so a role cannot edit the policy that confines it or the log that records it.
- **Secret locations are refused without `admin`.** File tools refuse well-known credential
  directories and files under the home directory (such as `~/.ssh`, `~/.aws`, agent credentials,
  and browser profiles), and recursive walks skip them, unless the role allows `effect:admin` or
  names the location explicitly in its `paths` (a broad root like `~/**` does not opt in). `.npmrc`
  and shell history files are deliberately excluded to avoid false positives; an owner can add
  extra locations at the top level of `policy.toml` with `secrets = ["~/extra/path"]`, which are
  enforced identically to the built-in list. This safety net constrains file tools only and does
  not bind a role with `exec`. A hard link to a secret file made outside Legion cannot be detected
  by any path check.

A door that pinned a principal ignores a different `as` in the request. Only the built-in owner
role may act as someone else: a role that could act as anyone would be the owner under another
name, so a policy file that sets `delegate = true` on any other role is refused when it is
loaded. A forwarded call names its principal to the target, and the target applies its own policy
to it.

Every call is appended to `state/audit.jsonl`: time, principal, door, tool, target, outcome and
duration. Arguments are recorded with file contents and anything that looks like a secret
replaced by their size.

## Doors

- **CLI.** `legion <tool> [key=value …] [--args JSON|-] [--on M] [--as P] [--json]`, plus sugar
  commands `legion cp`, `legion init`, `legion agents`, `legion token` and `legion gate`. A value
  that parses as JSON is JSON, anything else is a string. `legion tools` lists them;
  `legion help <tool>` prints the schema. Output is a readable rendering on a terminal and the raw
  JSON object otherwise.
- **MCP.** `legion mcp` serves the registry over stdio. Tool names swap the dot for an underscore
  (`fs_read`), every tool gains the optional `on` argument, and effects become the standard
  annotations (`readOnlyHint` for `read`, `destructiveHint` for every other effect). A failed
  call is a result with `isError` and the same error object as text, so the agent can read the
  code and the hint. Long lists leave this door as tables that say how to read them
  ([AI agents](agents.md#long-lists-come-as-tables)), so the tools and the other doors keep one
  form. `--compact` serves four tools instead (`legion_tools`, `legion_describe`,
  `legion_read` and `legion_call`) for agents that should not carry dozens of schemas in their
  context; `legion_read` runs only tools whose effect is `read` and is annotated read-only, so a
  client that approves read-only tools by itself can use it, while `legion_call` runs any. Two
  revisions of the protocol are in use, one with an `initialize` handshake and one without; the
  official SDK (`rmcp`) speaks both, so the door is built on it rather than written by hand.
- **HTTP.** `legion serve` listens on a loopback address only (`127.0.0.1:7117` by default) and
  refuses any other: `GET /v1/health` (without a token), `GET /v1/tools`, `POST /v1/call` (with
  optional `Accept: text/event-stream` for live events), `POST /v1/content` (which mints a
  short-lived ticketed address `/v1/content/<ticket>/<name>` for range-capable `GET`/`HEAD` file
  reads), and streamable-HTTP MCP at `/mcp`
  (`?compact=1` or `Legion-Compact: 1`). Every request besides `/v1/health` and ticketed content
  reads needs a bearer token
  from `tokens.toml`, where only the token's BLAKE3 hash is stored. Before a token is checked,
  `Host` must match this loopback address and port or `[serve] hosts` in `node.toml`, and any
  `Origin` header must be listed in `[serve] origins`. Publishing it beyond the machine is
  Tailscale Serve's job, never a wider bind address.
- **Agents.** `legion agents add <claude|codex|antigravity|opencode> --as <principal>` registers
  the stdio door (compact by default, `--full` for all tools) through the tool's own `mcp add`
  command, pinned to the principal you name; `list` and `remove` inspect and remove it.
- **RPC.** `legion rpc`, the pipe other nodes use.

## Files on disk

| What | Unix | Windows |
| --- | --- | --- |
| configuration | `$XDG_CONFIG_HOME/legion` or `~/.config/legion` | `%APPDATA%\legion` |
| state | `$XDG_STATE_HOME/legion` or `~/.local/state/legion` | `%LOCALAPPDATA%\legion` |

`LEGION_HOME`, when set, replaces both with `$LEGION_HOME/config` and `$LEGION_HOME/state`. Every
test runs under its own.

Configuration is TOML: `node.toml` (this node's name, boot targets, busy probes), `fleet.toml`,
`projects.toml`, `policy.toml`, `tokens.toml`, `tools.d/*.toml`. A missing file means its empty
default; a file that does not parse fails the one call that needed it with the line it failed on,
and never falls back silently to a default that would widen access. A file that is there but says
nothing is refused the same way, unless its default grants nothing (`node.toml`): a file caught
half way through a rewrite reads as empty. Legion itself writes them atomically, beside the
target and renamed over it.

## Platforms

Linux and macOS on x86-64 and arm64, and Windows on x86-64 (Windows arm64 runs the x86-64 build
under emulation), are first class: every tool either works or fails with `unsupported` and a hint,
and CI runs the test suite on Linux, macOS, and Windows. Platform differences live behind one
module per concern (`shell`, `proctree`, `detach`, `services`, `power`), never as `cfg` scattered
through tool code.

Traps the Node agent already paid for, which the Rust code handles from the start:

- Replacing a file on Windows fails while an indexer or scanner holds it; a rename is retried
  with a short backoff for a few seconds, never replaced by delete-then-write.
- Locks are the kernel's (`flock`, `LockFileEx`), are never broken by age, and are released by
  the process dying. One node-wide lock orders everything that changes the machine.
- Text parsed from system tools is asked for in the `C` locale.
- Windows PowerShell is started with `-NoProfile -NonInteractive` and without an inherited
  `PSModulePath`.
- User services on macOS live in the `gui/<uid>` domain.

## Testing

- Each crate tests its own rules.
- Routing, sessions, fan-out and transfer are tested against a second node started through the
  `command` connector with its own `LEGION_HOME`: the same code path as ssh without needing an
  ssh server.
- What only ssh brings (the client, sshd, the far side's shell, the fixed remote commands, scp,
  `legion gate`) is tested end to end by `.github/workflows/legion-e2e.yml` on Linux, macOS and
  Windows, the last with cmd and with PowerShell as sshd's shell, against a second node on the
  same runner reached through a loopback sshd.
- Nothing in a test reads or writes outside its temporary directory, the network, or the real
  configuration of the machine it runs on.

## Milestones

1. **Foundation** *(done)*: proto, core, CLI, `meta` tools, CI on three platforms.
2. **One machine** *(done)*: `sys`, `exec`, `fs`, MCP over stdio.
3. **The fleet** *(done)*: sessions, routing, fan-out, `fleet`, `job`, transfer.
4. **The rest** *(done)*: `proj`, `svc`, `power`, `ext`, HTTP, tokens.
5. **Shipping** *(done)*: offline-signed releases, downgrade protection, install and update with rollback, first-run setup, agent registration, config sync, the handbook.

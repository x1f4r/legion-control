# Legion on every platform

This page is the design for reaching Legion from phones, tablets, desktops and browsers, and for
installing it properly on each operating system. It builds on [design.md](design.md) and changes
nothing in it: a tool is still a tool, a machine is still anything that gives you a pipe to
`legion`, and permissions are still checked where the work happens.

## The idea

There are two kinds of participant.

- A **node** runs the `legion` binary and owns tools, policy and an audit log. Nodes are
  computers: Linux, macOS, Windows.
- A **controller** runs no tools. It shows what nodes offer and asks them to do things. Phones and
  tablets are always controllers; the desktop app and the browser are controllers too.

Every controller shows the same interface and speaks the same wire protocol. Only the pipe
differs:

| Controller | Pipe to a node | Who it acts as |
| --- | --- | --- |
| Android, iOS, iPadOS app | ssh from inside the app to `legion rpc` on a paired node | the principal its key is pinned to by `legion gate` |
| Desktop app (macOS, Windows, Linux) | local `legion rpc` when installed, or ssh to a paired node | the local owner or the paired principal |
| Browser, or the interface added to a home screen | HTTPS to `legion serve` | the principal of its bearer token |

So there is one interface, one protocol, three pipes, and nothing new to keep running: the phone
needs sshd and `legion` on one machine, which every node already has. Through that one machine it
reaches the rest with `on`, and both the machine it talks to and the machine that does the work
authorise and record the call, as with any forwarded call.

```text
            apps/ui  (one interface, static files, no build step)
                              |
                       Link interface
        hello . tools . call . cancel . events
         /               |                \
   ssh (in-app)     child process       HTTPS
  legion gate        legion rpc       legion serve
         \               |                /
                 a node's tool registry
                         |  on = ...
                  the rest of the fleet
```

## Parts

```text
crates/legion-link     the client side of the wire: sessions over any pipe, the in-app ssh pipe,
                       device keys, invites. No tools, no policy, nothing from legion-os.
apps/ui                the interface: plain ES modules and CSS, served as they are
apps/legion-app        the Tauri 2 shell for Android, iOS, iPadOS, macOS, Windows and Linux
packaging              Debian/Ubuntu and Arch packages of the node, and the systemd user unit
```

`legion-link` takes the session code out of `legion-net` (which then uses it), so the node and the
apps cannot drift apart. It must build for `aarch64-linux-android`, `x86_64-linux-android`,
`aarch64-apple-ios` and `aarch64-apple-ios-sim` as well as every desktop target. Its ssh pipe is a
feature (`ssh`, the `russh` crate) that the `legion` binary does not turn on: nodes keep using the
system `ssh` and the user's own ssh configuration.

`apps/ui` has no build step and no package manager. It is embedded in `legion serve` and bundled
into the app exactly as it sits in the repository. It may vendor small, pinned, checksummed
modules with their licences; it fetches nothing at run time and sets a strict content security
policy. Everything a node returns is shown as text, never as markup.

It starts with the modules the Machines screen needs, which `index.html` lists so that a browser
asks for them together (`node scripts/ui-preloads.mjs --write` after an import changed). `lazy.js`
loads the large views afterwards. `legion serve` sends text compressed and points the page at
`/ui-<build>/`, whose files a browser keeps until the next build. `node scripts/bench/run.mjs --suite
ui-start --compare <older legion>` measures the start.

`apps/legion-app` is its own Cargo workspace, so the node's workspace never builds a web view. Its
Rust side is thin: commands that open links and pass calls through `legion-link`.

## The interface is generic first

Every tool describes itself with a JSON Schema and an effect, so the interface can run any tool
without knowing it: it lists tools, builds a form from the schema, and shows the result. A tool
added tomorrow, or a local extension in `tools.d/`, appears in every app without a new release.

On top of that sit a few made-to-measure views for what people do daily, each only a nicer face
on the same calls: machines at a glance, one machine (state, run a command, jobs, files,
services, projects, power), and this device (who it acts as, what it may do, its links).

Calls whose effect is `destroy` or `power` always ask first and say exactly what will happen;
power calls offer the dry run before the real thing. What the role does not allow is shown as
unavailable rather than hidden, with the reason.

## Feature matrix

Every client offers the same tools subject to the node's capabilities and the caller's role.
When a platform blocks a feature, show it as unavailable and explain why. Record the reason
and any alternative here. An implementation gap stays open until it has an equivalent.

| Feature | Android | iOS and iPadOS | macOS | Windows | Linux | Browser and home screen |
| --- | --- | --- | --- | --- | --- | --- |
| Run tools on this device | Controller only | Controller only | Local node | Local node | Local node | Served node only |
| Pair with an invite | Camera or text | Camera or text | Camera, image or text | Camera, image or text | Camera, image or text | Token instead |
| Take files from the system | Share sheet | Share sheet | Dock, Open With, drop | Send to, drop | Open With, drop | Drop, paste |
| Notice when a transfer ends | Yes | Yes | When in another window | When in another window | When in another window | Page must be open |
| Notice when a job ends | Not yet | Not yet | When in another window | When in another window | When in another window | Not yet |
| Keys for places, full screen and zoom | No | No | Menu bar | Ctrl and F11 | Ctrl and F11 | The browser's own |
| Background music and system controls | Native session | Native Now Playing | Media Session | Media Session | Media Session | Media Session |
| Keep screen awake during video | Window flag | Idle timer | caffeinate | Display request | Portal or ScreenSaver | Screen Wake Lock |
| Picture in picture | Native | WebKit | Web view | Web view | No | Browser API |
| Send files to a machine | Picker, share sheet | Picker, share sheet | Picker, drop | Picker, drop | Picker, drop | Picker, drop, paste |
| Send a folder | Not yet | Not yet | Not yet | Not yet | Not yet | Drop |
| Sending goes on with the app closed | Yes | About half a minute, then on return | While it runs hidden | While it runs hidden | While it runs hidden | No, the page must stay open |
| Opens while the machine is away | Yes | Yes | Yes | Yes | Yes | Yes, once connected |
| Open a file in another app | App chooser | Share sheet | Default app | Default app | Default app | Download it |
| Text size from the system | Yes | Yes | App setting | App setting | App setting | Browser zoom |
| Launch and system bars in the chosen theme | All | Bars, keyboard and sheets | Window | Window | Window | Installed page |
| Touch feedback | Vibration | Taptic Engine | None | None | None | None |
| Automatic app updates | APK when permitted | Apple distribution | App bundle | Per-user installer | AppImage only | Reload from node |

- **Local control and pairing.** Mobile apps run in a sandbox without the node's system access.
  A browser connects over HTTPS with a token and has no local process or SSH pipe. Desktop apps
  read the code through a camera too, or from an image where there is none. Phones
  read an invite only through the camera.
- **Window and system.** The desktop window takes the theme chosen in Appearance, frame included, and
  opens where it was closed. Wayland keeps a window's place to itself, so there only the size comes
  back. Files from the system go to the same screen as Android's share sheet; folders are left out,
  since a share carries files. An app that is not open gets no notice, and on
  Windows and Linux a click on one shows Legion only while it still runs. macOS shows notices under
  the name of Script Editor, which a click opens instead, because its own need a signed app.
- **[Playback](player.md).** Desktop and browser music continues across views. Hiding or closing
  the desktop window pauses it. Browsers can suspend a tab. System controls and floating video
  depend on the actions and APIs exposed by the browser or embedded web view. Android also
  supports automatic picture in picture when leaving during playback.
- **Sending from a browser.** A page has no file pipe, so files go up in pieces through `fs.write`
  (see [files](files.md)). Nothing outlives the page: the browser asks before it closes one that is
  still sending. Notifications that files arrived come only once the person allowed them, which an
  installed app asks for with the first upload.
- **iPhone and iPad.** Apple allows less than Android in four places. iOS suspends an app soon after
  it leaves the screen, so [transfers](files.md) pause and resume on return, and what ended is said
  in a notification. Floating video starts with its button, because WebKit gives an app no automatic
  start. Other apps offer files as "Open in Legion", while text and links would need a share
  extension signed by an Apple developer account. Real devices are untested for the same reason.
  Still open: iOS 26 can finish a long transfer in the background with progress on the lock screen.
- **Screen wake.** A browser needs a visible, secure page and may deny the request to save power.
  Linux needs a session service that supports idle inhibition. Playback still works without it.
- **Theme outside the page.** Android draws its splash screen, its bars and the text in them from
  the theme chosen in Appearance, or from the picture that lies under the bars. iOS and iPadOS do
  the same once the app runs, but their launch screen is a fixed file that knows only the system's
  theme.
- **Touch feedback** needs a device that is held. Desktops have none, and a browser offers no short
  tick on every system.
- **[Updates](updates.md).** Supported desktop installs can apply verified updates at startup or
  when the last window closes. Linux packages stay under package manager control. Android may
  require installer confirmation. Apple controls iOS and iPadOS installation, and the browser
  receives its interface from the node.

- **Windows.** An ordinary program cannot read the temperature of the processor or the fans of the
  case, and there is no load average, so [machine figures](machines.md) leave them out. Sleep needs
  PsShutdown from Sysinternals or a command of your own in `[power] sleep`, since a request through
  the Windows API can be refused without an error. In the app, the keys with which the browser
  inside WebView2 reloads, prints or saves a page do nothing, scroll bars lie over the page
  (WebView2 125 and later), and contrast themes are followed.

### Looking after the fleet

These work the same in every client, because each one is a screen over tools that run on a node.
They open from **Jump to** and from where they belong in Settings or on a machine, at
`#/actions/<id>`. Each asks every machine that is on and names the ones it could not ask: off, too
old, or closed to this device's role.

| Ability | Screen | Tools |
| --- | --- | --- |
| Find and repair what is wrong | Check-up (`checkup`) | `meta.doctor`, `svc.start`, `meta.update` |
| Bring every machine to the newest Legion | Update your machines (`update`) | `meta.update` |
| Add, edit and remove machines, and install Legion on them | Add a machine (`add-machine`) | `fleet.discover`, `fleet.add`, `fleet.install`, `fleet.ping`, `fleet.remove` |
| Make shared settings the same | Shared settings (`sync`) | `fleet.sync` |
| Let coding agents use Legion, each with a role | AI agents (`agents`) | `agent.*`, `config.read`, `config.write` |
| Make and remove browser tokens | Access tokens (`tokens`) | `token.*`, `config.read`, `config.write` |
| See who did what | History (`history`) | `audit.tail` |
| Save, change and run a command under a name | Your tools (`custom-tools`) | `ext.*` |
| Add projects from folders or an address | Add a project (`add-project`) | `proj.discover`, `proj.add`, `proj.clone`, `proj.remove` |
| Find words inside files | Search in files (`text-search`) | `fs.grep` |

- **An update here is for nodes.** The app updates itself as the matrix above says. A machine whose
  Legion came from a package is shown with the package manager that updates it.
- **A link that signs in**, with its QR code, is offered only when the browser is open on the
  machine that made the token. Elsewhere the token is copied, because a client does not know at
  which address that machine serves the browser.
- **Adding a machine** still needs SSH to work from the machine that adds it. `legion` there uses
  that machine's own keys and known hosts.
- **Folders kept in sync** appear in Files only where a node offers `sync.*` tools, and no released
  node does.
- **Left to the command line:** `meta.init`, `config.set_name`, `update.publish` and the doors
  themselves (`rpc`, `mcp`, `stream`, `gate`, `serve`). They set up a machine before a client can
  reach it, or are spoken by programs.

### Linux desktops

The app is tried on GNOME with Wayland and X11, from the `.deb` and the AppImage. What differs from
the other desktops comes from WebKitGTK, the web view that Linux has:

- **Formats.** WebKitGTK plays what the GStreamer plugins on the computer can. The `.deb` recommends
  `gstreamer1.0-libav` (H.264, HEVC, AAC, AC-3) and `gstreamer1.0-plugins-bad` (AV1), the Arch
  package offers `gst-libav` and `gst-plugins-bad`, and the AppImage brings its own. Without them
  VP8, VP9, MP3, FLAC, Ogg and WAV still play. AVIF pictures need a WebKitGTK that was built with
  libavif, which the one in Ubuntu is not. Download those, or open them in another app.
- **Picture in picture.** WebKitGTK has no interface for it, so the button is absent.
- **Media controls.** Title, artist, album, play, pause, previous and next work through MPRIS.
  WebKitGTK passes the cover on only as an address that desktops do not load, names no desktop
  entry, so that a general icon is shown, and cannot jump to a position from there.
- **After a crash** of the web view the page comes back by itself, as it was. When it crashes again
  within a minute, the start page opens, and a fourth crash in that minute leaves the window alone.
- **Choosing files.** The desktop's own window opens through the portal, and GTK's where a desktop
  has none.
- **Title bar of the AppImage.** GTK draws it in its own style, with the buttons that the desktop
  portal reports.

## Pairing a phone or tablet

A device pairs with a node once. The device makes its own ed25519 key and the private half never
leaves it.

1. On the node: `legion pair` (the tool `device.invite`). It makes a single-use
   temporary key, adds it to `authorized_keys` with a forced command that can only enrol a device
   and with a portable 12-digit `expiry-time` bound (compatible with OpenSSH 8.9+), and prints an
   invite as a QR code and as text. The invite carries where to connect (the Tailscale name when
   there is one), the account, the node's ssh host keys (when `[devices] host_keys` is unset,
   intersecting `ssh-keyscan` with readable host `.pub` files and refusing disjoint results), and
   the temporary key. The invite text is a secret until used: run `legion pair` in your own terminal
   rather than letting an AI agent call `device.invite`, which would place the invite in the agent's
   transcript.
2. In the app: scan or paste the invite. The app connects, checks the host key against the
   invite (there is no trust on first use), and hands over its public key and a name.
3. The node enforces exact UTC expiry against `state/devices.json` (and refuses the temporary key
   or any key already present in `authorized_keys` or `devices.toml`), records the device in
   `devices.toml` beside `policy.toml`, reconciles `authorized_keys` so the temporary line is
   replaced with a permanent one that forces
   `legion gate --as <principal> --device <name> --pairing <id>` (always pinning a random
   per-pairing id and `--home` or `--config-dir`/`--state-dir`, plus `--account` on Windows's
   shared `administrators_authorized_keys`), pushes `devices.toml` to reachable peers in
   `fleet.toml`, and audits it with `door: "ssh"`. From then on the device can only speak the
   Legion protocol as that principal, with that principal's role, and every call it makes is
   reported and audited with `door: "ssh"` and its device name.

`device.list` shows paired devices (reconciling `authorized_keys` from `devices.toml`, adopting
pre-existing `--pairing` lines on first run, sweeping expired invites recorded by this home, and
reporting foreign or orphaned Legion lines for owner callers), `device.set` changes a paired
device's role or name and pushes the update to the fleet, `device.endpoint` (`effect: read`)
advertises a node's direct SSH connection details and pinned host keys, and `device.remove`
tombstones the device in `devices.toml`, removes its key and unused `device:*` principal,
immediately terminates any live sessions and verified same-account parent `sshd` connections for
that device, reports any background jobs the device left running in `jobs_left_running` without
killing them, and pushes the revocation to reachable peers (naming unreachable peers in
`still_trusted_by`). Making an invite or changing a role needs the `admin` effect and follows the
token rule: only for a principal the caller could act as (and `owner` role for creating
`device:<name>` principals or changing roles), and never via a forwarded or local expiring
credential.

The key is kept in the app's private storage, like the earlier Android app did. Wrapping it with
the platform's hardware keystore is a later step.

## A device belongs to the fleet, not to one machine

Nothing is central. Any node can pair a device, any node can serve one, and a device keeps working
when the node that paired it is switched off. Three rules make that true.

**The role is chosen when pairing.** `legion pair` asks what the device may do, or takes
`--role <role>`: any role the node's policy defines, from looking only to the owner role. It makes
a principal of its own for the device (`device:<name>`), so two devices never share an identity,
and `device.set` changes the role later. A device paired as owner can do everything any computer
can, including pairing further devices. `--as <principal>` still pairs under an existing principal.
No role and no device name is built in; what a person prefers lives in their own policy.

**Paired devices are fleet configuration.** They are kept in `devices.toml` beside `policy.toml`:
the device's name, public key, principal, recorded role (for registry-owned `device:*` principals,
marked `device = "<pairing id>"` in `policy.toml`), creator (`paired_by`, including the creating
device's pairing id whenever created by a paired device of any role), node-stamped timestamps with
independent per-field update stamps for `name` and `role`, and, once removed, a permanent tombstone
carrying the removed device's provenance. In steady state, only two things ever write
`devices.toml`: the node's own device tools (enrolment, `device.set`, `device.remove`) or an
owner-authorised write (`config.write devices.toml` and `fleet.sync` `push`/`pull` require the
`owner` role locally and on the receiving peer; non-owner `fleet.sync` skips `devices.toml` with
the reason). Adoption of older single-machine pairings is a third, bootstrap-only writer: it runs
only when `devices.toml` does not exist yet and builds entries strictly from this node's own
records (`state/devices.json` matching `authorized_keys`, leaving unmatched Legion-shaped lines
local-only and never synced). After a local device tool succeeds, the node pushes `devices.toml` to
reachable peers with its own `owner` authority and records `device_registry_push` audit metadata on
both nodes naming who triggered it (leaving device and pairing id empty for CLI-created invites).
Syncing `devices.toml` also obeys a one-way trust rule: pushing (`fleet.sync direction=push`, and
the automatic pushes after pairing, `device.set`, and `device.remove`) sends local entries to peers
and imports **only tombstones** back — never a peer's live device entries — so syncing out to a
less-trusted or compromised peer cannot inject keys onto the pushing node. Importing live devices
paired on another machine requires an explicit `fleet.sync direction=pull from=<peer>
documents='["devices.toml"]'` as owner (while `fleet.sync direction=status`, `device.list`, and
`meta.doctor` show which peers are out of date). At every merge, `name` and `role` merge
independently by their own stamps so a stale rename never raises a lowered role (incoming pushes
refuse older single-stamp entries and non-canonical timestamps; an equal-stamp, equal-origin role
tie marks `role_conflict = true` and stays inactive until an owner resolves it with `device.set
role=<role>`), while disagreement
on immutable identity or provenance fields is flagged as a conflict (no `authorized_keys` line,
warning, never newest-wins), incoming tombstones matching a local entry take their identity fields
from that local entry, and local confirmations are preserved when a newer edit keeps the same
identity and pairing provenance (or cleared with a warning otherwise). Whenever live entries in a
merge or push are refused for any reason (size reserve, principal or key collision, expiring
credential, or old single-stamp format), the receiver still applies and reconciles any tombstones
in that push (never refused for size) and reports the peer as `partial` (removals delivered, live
changes refused, and why). Pure tombstone saves and
merges are never refused for size; any change adding or altering a live entry must fit under 1 MiB
with every live entry counted at its worst-case tombstone size (1,049 bytes, guaranteeing at least
999 lifetime fleet devices even at maximum field lengths so removing every device always fits),
non-owner callers are capped at 32 pending invites per principal and at 512 KiB (with the same
reserve), and owner `device.remove` is never blocked by size. Every node keeps its own
`authorized_keys` and registry-owned `device:*` principals in step with `devices.toml` whenever it
pairs, syncs, lists, updates, or removes (failing closed to `nobody` if a synced role is undefined
locally), and quarantines any unconfirmed descendant paired at or after its creator device was
tombstoned (assuming clocks agree within ten minutes) until an owner explicitly runs `device.set
id=<id> confirm=true`. The gate verifies the
on-disk key and registry state before serving and refuses removed, stale, colliding, conflicted, or
quarantined devices (ending its parent `sshd` on `Denied`). Pairing, updating, and removing push in
parallel to every reachable node and report every peer that was not reached; those catch up at
their next sync (immediately tearing down active sessions for newly tombstoned, conflicted, or
quarantined devices). **Honest limit without a central hub:** a removed device that held an `owner`
or `exec` role can still act with that machine's own authority on any node that has not yet heard
about the removal; removal is complete only once every machine has received the tombstone, and
`device.remove` names every machine still waiting in `still_trusted_by`.

**The device learns every way in.** Each node can describe how a device reaches it (`device.endpoint`:
names, port, account, ssh host keys). After pairing, and from then on in the background, the app
asks for that from every machine through whichever node answers, and keeps it. Both RPC calls and
bulk file streams (previews, media playback, downloads, uploads, and opening files in other apps)
use the same link routing: directly to the machine when the device has a direct route, and relayed
through a paired node (using `legion stream` `op: "relay"`, advertised via `stream.relay`) when it
does not, never silently retrying through another route once bytes have been sent. Settings shows
whether each machine is reached directly or through another machine, and a machine added to the
fleet later appears in the app by itself once the fleet has synced.

Only directly paired machines may act as introducers; learned machines never introduce other
machines. If two or more paired nodes report differing endpoints or host keys for a new machine, it
is shown as a disagreement and not pinned; when another paired node cannot reach a new machine, that
counts as an abstention rather than a disagreement, so a single reporting paired node pins a new
machine on its own when no other paired node can see it, though it can never alter a paired
machine's pins or silently replace an existing machine's keys or route. If a reported endpoint is
rejected during learning (name mismatch, malformed endpoint, shared host keys, or node cap), the
machine remains usable through its paired relay and Settings → Connections shows the rejection
reason under Technical details.

## The browser door

`legion serve` serves the interface at `/` beside `/v1/*`. It is still loopback only and still
published only by something like Tailscale Serve. The page asks for a bearer token once and keeps
it for that origin. With a web manifest and icons it can be added to a home screen on iOS, iPadOS
and Android, which is the way onto an iPhone or iPad without an Apple developer account.

After the first connection a service worker (`apps/ui/sw.js`) keeps the interface's public files, so
that it also opens while the machine is away and shows what was last known. An interface added to an
iPhone's home screen would otherwise open to an error page without a button to try again. The page
itself comes from the machine whenever that answers within three seconds, so an updated interface
shows at once, or the next time the page is opened where the connection is slower than that. It names
its files under a folder of its own build. Setting `[serve] ui = false`, or removing the token
in Settings, removes the worker and what it kept. What it may not touch is in
[security](security.md) (`TM-3.4`).

There is deliberately no `share_target` and no `file_handlers` in the manifest. A share target has to
be a page that accepts a `POST` from anywhere, so any web site could hand files to Legion, and the
worker cannot tell such a request from the system's. The Android app has a real share target.

## Installing

| System | Node | App |
| --- | --- | --- |
| Debian 12 and 13, Ubuntu 22.04, 24.04 and 26.04 | `.deb` for amd64 and arm64 around the static binary, with a systemd user unit for `legion serve` | `.deb` and AppImage |
| Arch | `PKGBUILD` (from source, and a `-bin` variant from a release) with the same unit | `PKGBUILD` and AppImage |
| macOS | `install/legion.sh` | `.dmg` |
| Windows | `install/legion.ps1` | installer `.exe` |
| Android | none: a controller | `.apk`, arm64 |
| iOS, iPadOS | none: a controller | the app (needs Apple signing to reach a real device), the browser door meanwhile |

Packages are named `legion` (and `legion-bin` for the prebuilt Arch binary); the Linux desktop app
`.deb` package is named `legion-app` so it installs alongside the `legion` node package. They never
start anything or change configuration on install: `legion init` stays the first step, and the user
unit is enabled by the user. When installed from a package, `meta.update` and `fleet.install` refuse
in-place replacement and point at `apt` or `pacman` instead.

## How it is verified

- Each Linux distribution above installs its package in a clean container, and then runs the
  real-ssh end-to-end script against it, on every change.
- The Android app is built as a universal debug APK, installed and launched in a KVM emulator in CI
  until the interface reports ready (capturing dark and light screenshots); the full end-to-end
  pairing and SSH test (`apps/legion-app/e2e-android.sh`) runs against a real node and loopback
  `sshd` locally.
- The iOS app is built for the simulator, installed and launched on a current iPhone or iPad
  simulator in CI until the interface reports ready, verifying iCloud backup exclusion on the app
  data directory and capturing screenshots. Pull requests that change the app take the iPhone and
  `main` then the iPad. Both devices and an unsigned device `.ipa` run once a week, and for every
  change to the Apple project.
- The desktop app is bundled on Linux (`.deb` and AppImage), macOS (ad-hoc signed Apple Silicon
  `.app` and `.dmg`) and Windows (NSIS installer `.exe`), started once on each runner (silently
  installed first on Windows, under Xvfb on Linux), and verified to render until the interface
  reports ready.
- `legion-link` is cross-checked for the Android and iOS targets in the Rust job.

## Trade-offs taken

- **A web view, not three native interfaces.** One interface for six platforms and the browser,
  kept by one person and their agents, beats native polish here. The interface is written to feel
  at home on a phone first.
- **ssh from the phone, not a server for the phone.** It keeps the promise that nothing has to
  stay running, and a paired phone is confined by the same gate as any restricted key. The
  browser door exists for devices that cannot run the app.
- **Phones do not run tools.** A phone is not a machine to manage here. Android could host a node
  later; iOS cannot.

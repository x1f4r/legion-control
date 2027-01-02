# Files: browsing, moving, finding and keeping folders in sync

This is the design for Legion's file experience: what a person sees, what an agent can call, and
how bytes move. It builds on [design.md](design.md) (tools, the bulk-data pipe, permissions) and
[platforms.md](platforms.md) (nodes, controllers, the three pipes). Where this document and the
code disagree, the code is wrong or this document is out of date; fix one of them.

## What it has to do

1. Browse any machine's files from any device, with a back gesture that steps back one folder.
2. Open a file in place: pictures as pictures, video and audio played straight from the machine
   with seeking, text as text, everything else handed to the device ("download", "open in another
   app").
3. Copy or move files between two machines when neither is the device in hand, and keep going
   when the device goes away.
4. Find files by name and kind on one machine or all of them. Star files and folders, pin the
   ones used most.
5. Keep a folder in sync between chosen machines without any machine being a hub.
6. Everything a person can do here, an agent can do with a tool.

## Principles

- **No new trust.** Every byte travels over a connection Legion already has (the in-app ssh
  session, the local child, the HTTP door, node-to-node sessions) and is checked against the same
  `policy.toml` rule as the `fs.*` tool it amounts to. Nothing listens on a network port that did
  not listen before.
- **JSON carries control, never bulk.** Thumbnails fit in a reply. File content moves on the bulk
  pipe (`legion stream`) and reaches a viewer through a content address (below).
- **A node only writes to its own disk.** Transfers a person starts are pushed by the node that
  holds the file, as today. Sync is pull-only: a node fetches what it lacks from a peer that
  agrees the folder is shared with it.
- **Nothing is lost quietly.** Moving removes the source only after the destination's hash
  matches. Sync never deletes bytes it did not write itself: anything moved out of a person's tree
  is identified by hash and either moved to the folder's bin (when it matches the indexed version)
  or kept as a conflict copy beside its path (when it is an unseen local save). Only staged
  downloads proven by a write-ahead record are unlinked from `.legion-sync/tmp`. Two versions of
  one file are both kept.
- **Plain words.** Folder, picture, video, music, document, bin, "kept in sync". Paths, hashes
  and tool names appear only with Technical details on.

## Kinds of file

One table in `legion-core` (`media`) maps a file extension to a **category** and a media type:

| category | examples |
| --- | --- |
| `image` | jpg, jpeg, png, gif, webp, avif, heic, bmp, svg, tif |
| `video` | mp4, m4v, mov, webm, mkv, avi |
| `audio` | mp3, m4a, m4b, aac, flac, ogg, opus, wav, aif, aiff |
| `document` | pdf, epub, doc(x), xls(x), ppt(x), odt, ods, odp |
| `text` | txt, md, log, csv, json, toml, yaml, xml, html, css, source code |
| `archive` | zip, tar, gz, xz, zst, 7z, rar |
| `other` | everything else |

The table is by extension only, case-insensitive; `fs.list` and `fs.stat` never open files to guess.
As a targeted exception for `.ts`, `fs.find` and `fs.thumb` sniff the leading bytes of regular `.ts`
files for MPEG-TS sync packets (`0x47` at 188/192-byte intervals, rejecting plain UTF-8 text) so
video recordings named `.ts` match `categories: ["video"]` (`video/mp2t`) and thumbnail with
`ffmpeg`, while TypeScript `.ts` files remain `text` (`text/typescript`). `fs.list`, `fs.find` and
`fs.stat` report `category` and `mime` for regular files. The existing `kind` (`file`, `dir`,
`symlink`, `other`) keeps its meaning.

## Tools

Additions are optional fields and new tools, so an older client keeps working against a newer
node.

### Looking

- `fs.list` gains `sort` (`name`, `modified`, `size`), `order` (`asc`, `desc`), `categories`
  (list, keeps directories), `offset`, and reports `total`, `total_exact` and `truncated`.
  Directories still come first; `name` uses natural case-insensitive order (`file2` before
  `file10`). `depth: 1` always counts every direct child (`total_exact: true`); recursive
  listings (`depth > 1`) stay on one filesystem and bound counting once the requested page is
  full, reporting a lower-bound `total` with `total_exact: false` when cut short.
- `fs.find` gains `name` (whitespace-separated words that must all appear in the file name,
  case-insensitive, Unicode-aware), `categories`, `min_size`, `max_size`, `modified_after`,
  `modified_before` (RFC 3339 timestamps in the same format `fs.stat` and `fs.list` return),
  `sort`, `order`, `hidden` (separate from `ignore`, defaulting to `false` when `ignore` is
  `true` and `true` when `ignore` is `false`, so a search can skip hidden entries without obeying
  `.gitignore`) and `budget_ms` (default 10 000, at most 60 000). Without `sort`, results stream
  in directory-entry order for speed; pass `sort` when deterministic ordering is needed. Each
  reply carries `machine` (the node that produced it); a search that runs out of time or reaches
  `limit` returns what it has with `truncated: true` and `reason` (`time` or `limit`). With
  `on: "all"` it fans out concurrently across the fleet, returning `{"results": {"<machine>":
  {"ok": {machine, matches, truncated, reason?}} | {"error": {code, message, hint?, machine}}}}`
  so unreachable machines are reported per key rather than failing the search.
- `fs.tags` (read): `{paths: [1..32]}` returns one entry per input path in input order:
  `{"results": [{path, ok: {title?, artist?, album?, album_artist?, track?, disc?, year?,
  duration_s?, cover}} | {path, error}]}`. Reads ID3v2 (2.2/2.3/2.4 including unsynchronisation
  and text encodings) and ID3v1 in MP3, ID3 chunks in WAV and AIFF, FLAC metadata blocks, Vorbis
  comments in Ogg Vorbis and Opus (including `METADATA_BLOCK_PICTURE`), and MP4 items in M4A, M4B
  and MP4, with container `duration_s` without decoding audio. Text fields are trimmed, stripped of
  control/bidirectional/invisible/tag/noncharacter code points, capped at 512 characters on a
  complete cluster boundary and omitted when empty; `cover` reports cheaply whether an embedded or
  folder picture was found (not that it decodes; callers show their placeholder if `fs.thumb` later
  fails); non-audio regular files report
  per-path `unsupported`. Parsing runs inside the same out-of-process worker from the already-opened
  file handle under the same memory cap, pool budget and time limit, reading at most 16 MiB of tag
  data per file. Allowed exactly when `fs.read` of the file is (and folder cover detection checks
  `fs.read` of the folder picture per caller); file-intrinsic tags share `thumb-cache/` and its
  invalidation key.
- `fs.thumb` (read): `{paths: [1..32], size: 96..1024 = 256, fit: "contain" | "cover"}` returns
  exactly one entry per input path in input order: `{"results": [{path, ok: {mime, content
  (base64), width, height}} | {path, error}]}`. Total base64 `content` across a single reply is
  capped at **12 MiB** (so the full JSON-RPC reply line always stays comfortably below the 16 MiB
  link line limit while a single worst-case 1024×1024 thumbnail always fits). Results are committed
  in input order; once adding the next thumbnail would exceed 12 MiB, that path and every later path
  in the batch receive a retryable per-path `busy` error with `details.reason = "reply_budget"`
  telling the caller to ask for those remaining paths in a follow-up `fs.thumb` call. Regular files
  are opened non-blockingly once
  (`O_NONBLOCK | O_NOCTTY` plus `fstat` regular-file verification on Unix; disk file check on
  Windows) across `fs.*` and `legion-xfer` so swapping a regular file for a FIFO or special file
  cannot block a node thread. Pictures are header-peeked (`<= 128 KiB`, cross-checking inner frame
  dimensions in JPEG/GIF/WebP against outer container headers and walking GIF extension blocks up
  to the peek bound without a fixed block cutoff), reserved against the shared in-flight byte
  budget before reading the full file, and decoded out-of-process in a memory-bounded worker that
  receives the already-opened file handle on `stdin`, starts with a cleared minimal environment,
  validates its CLI arguments strictly before allocating, and opens nothing by path (JPEG, PNG, GIF
  first frame, WebP, BMP; EXIF orientation applied; target sizes above 512 add 8 MiB of output
  buffer headroom to admission sizing). TIFF, HEIC/HEIF and camera raw files are recognised by
  their first bytes, not their name, and the same sandboxed worker walks their container: TIFF
  decodes its first image (orientation tag applied); HEIC/HEIF decodes with the pure-Rust
  `heic-rs` (grids, 8–16-bit, alpha; `irot`/`imir` applied and the EXIF orientation inside ignored),
  using the file's thumbnail item when that already covers the requested size; camera raw files
  (DNG, CR2, CR3, NEF, ARW, RAF, ORF, RW2, PEF, SRW and other TIFF-based raws) show the smallest
  embedded JPEG preview that covers the size, with the container's orientation, and never touch
  sensor data. Raw files are read by position and may be up to 1 GiB; HEIC/HEIF and TIFF read
  whole keep the 64 MiB limit. Before any decoder runs, the worker refuses layouts no real picture
  needs: TIFF with a compression other than none, LZW, Deflate or PackBits, more than five samples
  per pixel, tiles far larger than the picture or more strips or tiles than its size implies;
  HEIC/HEIF whose item catalogue is over 256 KiB, lists more than 4096 items, locations, property
  associations or references (or 16384 extents), or codes frames larger than the size it declares. The worker starts
  with a 112 MiB heap cap and, when what it chose needs more, asks once for exactly that; the
  relaunch runs on what is left of the same 10-second limit. `meta.doctor` lists what this machine
  previews in `picture previews`, and says that video posters run `ffmpeg` outside the worker. Audio files (including audio-only MP4) extract their
  embedded cover (front cover preferred, else first valid picture; at most 16 MiB of tag data)
  inside the same worker and decode it through the exact same picture probe, tightened allocator
  cap and limits; when no embedded cover exists or the embedded cover fails to decode (recorded as
  an expiring 1-day bad-file entry keyed by file identity, `size` and `fit` so listings do not
  re-spawn the worker), `fs.thumb` falls back through regular picture files in the same folder named
  `cover`, `folder`, `front` or `album` (`jpg`, `jpeg`, `png` or `webp`, any case, allowed when
  `fs.read` of that file is), advancing to the next candidate when a candidate fails to decode, and
  returns per-path `not_found` only when none decodes.
  Admission caps source image files read whole at 64 MiB and
  estimated peak decode memory at 256 MiB per image (admitting 48–61 MP baseline JPEGs while
  capping heavier progressive/16-bit/interlaced encodings). Over-cap JPEGs fall back to a validated
  embedded MPF preview (preferred) or EXIF IFD1 thumbnail through the same limits with the main
  image's EXIF orientation, returning a per-path `too_large` error only when none is usable. Every
  worker irreversibly enters (Linux `PR_SET_NO_NEW_PRIVS` + strict seccomp-BPF allowlist blocking
  file opens, sockets, child spawns, and executable mappings, plus an empty Landlock ruleset where
  the kernel supports it; macOS deny-default Seatbelt profile via `sandbox_init`) or runs inside
  (Windows zero-capability AppContainer + single-process UI-restricted Job Object, with
  Low-Integrity Restricted Token fallback only if AppContainer cannot launch) an OS sandbox before
  reading byte 0 of untrusted input; if the sandbox cannot be enforced, the worker refuses to
  decode and returns per-path `unsupported` (`details.reason = "sandbox_unavailable"`) without
  poisoning the bad-file cache or masking audio errors as `not_found`, `meta.doctor` reports
  sandbox health in `decode worker sandbox`, and debug builds only may bypass it with
  `LEGION_ALLOW_UNSANDBOXED_DECODE=1` (ignored in release builds, reported in top-level reply
  `details`). Every
  worker enforces an exact cross-OS live-heap cap via a capped global allocator (sized at
  `1.35x estimated_peak + 8 MiB`, floored at `16 MiB`, exiting immediately on overshoot; unlimited
  in the normal node at the cost of one relaxed atomic load) backed by a 10 ms RSS watchdog on
  every platform (including macOS) set above the measured per-platform worker startup baseline plus
  `heap_cap` plus `max(6 MiB, 10% of heap_cap)` headroom, an OS backstop limit above that watchdog
  limit (`RLIMIT_AS` with virtual-address headroom on Linux, `RLIMIT_DATA` on other non-macOS Unix,
  suspended-create Job Object memory limit on Windows), and a 10 s wall-clock kill timeout. Each
  worker's in-flight reservation equals its watchdog resident limit (`baseline + heap_cap + max(6
  MiB, 10%)`), so the sum of live image and `<= 1080p` video worker limits never exceeds the shared
  budget of `min(512 MiB, effective RAM / 8)` (floored at 256 MiB, honoring Linux cgroup v2/v1 and
  Windows Job Object memory limits), scheduled round-robin by principal with anti-starvation aging
  across up to 16 concurrent decodes (scaled to CPU cores, bounded by the shared byte budget) and a
  10 s bounded wait (returning retryable `busy`). Only allocator-cap memory kills (when the capped
  allocator itself stops an image exceeding its heap cap) are recorded as negative bad-file entries
  in `thumb-cache/` keyed to file identity plus `size` and `fit`, and those entries expire after
  1 day so the file is retried after expiry; backstop kills (`rss_watchdog` / OS limit while the
  allocator stayed under cap), external signals (`SIGKILL`, `SIGTERM`), and crashes return a
  transient per-path error without poisoning the cache (logging baseline/cap/limit/peak
  diagnostics). Timeouts are never remembered permanently as bad; repeated CPU-busy timeouts of the
  same file/size/fit trigger a short 5-minute in-memory back-off. Output is JPEG, or PNG when the
  source has transparency. Video posters (including sniffed MPEG-TS `.ts` recordings) run `ffmpeg`
  by resolved absolute path inside an OS sandbox (Linux Landlock granting read-only access solely
  to the one input video file plus dynamic libraries and read-write access solely to the throwaway
  temp directory, paired with a seccomp-BPF network-deny filter; macOS `/usr/bin/sandbox-exec`
  deny-default profile blocking network and process forks; Windows zero-capability AppContainer +
  single-process Job Object over inherited `stdin` `-fd 0 -i fd:` and stdout `pipe:1`, or
  Low-Integrity Restricted Token + Job Object over `file,pipe` when `ffmpeg` predates `fd:`) with
  a cleared minimal environment and `MALLOC_ARENA_MAX=2` (capping
  glibc arena reservations; `-threads 1` limits decoder, encoder, and filter threads rather than
  making `ffmpeg` strictly single-threaded), under the RSS watchdog as the deciding resident limit
  plus a +1 GiB virtual-address backstop (256 MiB resident cap for `<= 1080p` videos sharing the
  512 MiB pool; `> 1080p` 4K/8K videos drain the entire shared pool and all video slots so they run
  strictly one at a time with zero concurrent images or videos under an exclusive `min(768 MiB,
  max(256 MiB, effective RAM / 4))` resident budget, preserving rotation metadata; no shell,
  `-max_pixels 67108864`, `-max_alloc 134217728`, `-protocol_whitelist file`, MOV/MP4 demuxer
  pinned with `-enable_drefs 0 -use_absolute_path 0`, non-MOV `-format_whitelist` excluding MOV and
  playlists/manifests, video-only mapping, 15 s time limit) when `ffmpeg` is on `PATH` and report
  `unsupported`
  otherwise. Positive thumbnails and expiring bad-file entries share a process-wide lock-free cache
  handle in the state directory (`thumb-cache/`) keyed by path, OS file identity, metadata change
  time, source size, modification time and parameters, reconciled directly on disk against the
  256 MiB LRU cap. A thumbnail of a file is allowed exactly when `fs.read` of it is.

### Moving

On the same machine, `fs.move` defaults to `overwrite: false`. If the filesystem supports neither
exclusive rename nor hard links, a file move may return `unsupported` and leave the source intact.
Copy elsewhere and verify the copy before deleting the source.

Moving between places is not available yet because the source-removal locking model is being
reworked around OS file-handle locks instead of path locks; calling `fs.transfer` with `move: true`
is refused before copying anything, and the Files "Send to" sheet offers only Copy across machines.
The existing move implementation and its tests remain behind the off-by-default Cargo feature
`move-between-places` until the replacement lands.

`fs.transfer` gains:

- `if_exists`: `fail`, `skip`, `replace` or `rename` (default `replace`, as today; `rename`
  writes `name (2).ext`).
- Case-only or Unicode-normalization-only renames within one directory on one machine (`stream`
  `rename`) try a direct rename first and fall back to a recoverable two-step rename through a
  visible intermediate name (`legion-renaming-*`) recorded under the node's state directory only
  when direct rename is a no-op (using atomic no-replace primitives for every step and rollback,
  never a plain replacing rename onto an unclaimed name). Recovery of interrupted two-step renames
  and stale-claim reclamation run only on write operations touching that directory (`put`,
  `unpack`, `rename`); read operations (`manifest`, `stat`, `fs.list`, and the source side of a
  copy) never modify disk. During a transfer, resumable copies keep `<name>.legion-part` beside
  the destination, and brief `.legion-put-*` and `.legion-unpack-*.tmp` temporaries (as well as
  visible `legion-renaming-*` entries during two-step renames) may appear beside the destination.
  Only temporaries and empty claims backed by an explicit ownership record under the node's state
  directory whose recorded `(dev, ino, ctime, btime)` identity matches (together with single link
  and 0-byte size for claims) are ever cleaned up automatically; files without a matching ownership
  record (including leftovers from older versions) are never deleted by name. When a copy or a move of
  a folder removes a file at either end, its `<name>.legion-part` goes too if it is the very file the
  node has a record of and the node is not writing it. Two nodes that share a network folder do not
  see each other's records: what the other one left stays, and a partial file that both have a record
  of can go while the other one writes it, whose transfer then fails and can be started again. When an
  archive replaces a file, its `<name>.legion-part` goes as well. Partial metadata, claim,
  temp-ownership, and rename recovery sidecars live under the node's state directory.
- `background`: start the transfer as a job on the node that runs it and return
  `{job: {id, machine}, warnings}` at once. The job belongs to the caller's principal (and pairing id when
  started by a paired device), is listed by `job.list` with `kind: "transfer"` and a `title` a
  person can read ("Copy Holiday.mp4 to pi"), reports `progress` (`bytes_done`, `bytes_total`,
  `files_done`, `files_total`, `current`, `rate`, and `attempt` when a file is sent again from
  an earlier place, so `bytes_done` stays honest per attempt) in `job.status`, and survives the caller
  disconnecting. Its owner may cancel it with `job.cancel` without holding `effect:exec`;
  cancelling keeps the partial file, so starting the same transfer again resumes. Removing the
  paired device, revoking its transfer permissions, or leaving `policy.toml` or `devices.toml`
  unparsable cancels active background transfers and stops in-flight streams within a few MiB or
  about two seconds on a receiving or local stream (and up to about five seconds on the controller
  side of a push while remote streams settle). Before treating a policy or devices file as broken
  or as having removed a right, the node re-reads it twice after brief (~200 ms) pauses so a
  transient in-place save of unchanged rules does not interrupt an active transfer.

A controller starts a machine-to-machine transfer on the source machine
(`on: A`, `from: /path`, `to: "B:/path"`), and on the destination when the source cannot reach
it.

### Favourites and pins

A favourite is a file or folder on a machine that someone starred. A pinned favourite is also
shown at the top of Files. They belong to the fleet, not to a device, so the phone and an agent
see the same list.

- `fav.list` (read): `{machine?, pinned?}` returns entries
  `{id, machine, path, kind, category?, label?, pinned, added_at, added_by}` and, cheaply,
  whether each still exists where its machine is this node.
- `fav.add` (write): `{machine?, path, label?, pinned?}`. `fav.set`: `{id, label?, pinned?}`.
  `fav.remove`: `{id}`.

They live in `favorites.toml` beside `policy.toml`, a shared document like `devices.toml` but
with no bearing on access. Each favourite's `id` is derived deterministically from `(machine,
normalized path)` (a shortened BLAKE3 hash), so two offline machines starring the same target
converge to one entry and adding an already-starred target returns it. Entries merge by
incarnation-ordered last-writer-wins (breaking equal timestamps in favour of removal before
comparing actors): a strictly newer removal or re-add replaces an older incarnation completely,
while two live copies of the same incarnation merge their base, label, and pinned fields
independently by per-field timestamps so concurrent offline edits to different fields are both
kept. Removal tombstones carry only `id`, `removed_at`, and `removed_on` (never paths or labels),
keeping merging commutative, associative, and idempotent. The local creation limit (1,000 live
entries) is enforced only in `fav.add`; merging never fails on entry count and may exceed 1,000 live
entries up to the 4 MiB serialized byte limit. Incoming documents over 4 MiB are refused whole,
local reads are lenient (loading and compacting any over-limit document without wedging), and every
write compacts deterministically: tombstones older than 90 days relative to the document's own
newest stamp are dropped, any tombstones beyond 4,000 are pruned oldest-first, and if a merged
document would exceed 4 MiB, the oldest-added live entries beyond the byte limit are dropped
deterministically as a pure function of the merged set and `fav.list` reports that this happened.
Because tombstones expire after 90 days, a favourite removed while another machine was offline for
more than 90 days can reappear when that machine reconnects and syncs. Entries stamped more than 24
hours in the future are skipped individually with a warning, and machines booting with an unset
clock stamp at least at the binary's build time. A node that changes it pushes it to the peers it
can reach (coalescing rapid bursts), and `fleet.sync` and the sync runner carry it to the rest.
`fav.list` leaves out entries outside the caller's `paths`; existing entries whose path is not
valid on the reading node's operating system are still listed with a note and remain removable by
id. One list per fleet is deliberate for now; a list per person waits for people to exist in the
model.

### Sync folders

See [Keeping folders in sync](#keeping-folders-in-sync): `sync.list`, `sync.create`, `sync.add`,
`sync.remove`, `sync.delete`, `sync.status`, `sync.now`, `sync.pause`, `sync.resume`,
`sync.conflicts`, `sync.resolve`, `sync.bin`, `sync.restore`.

## Reaching the bytes

A viewer needs a file's bytes with random access: a `<video>` element asks for ranges, a download
resumes from an offset.

### The pipe

`legion stream`'s `get` gains `length` and optional `keep_open: true`. Its reply line becomes
`{size, offset, length, mtime, file_id?, keep_open?}` followed by exactly `length` bytes (to the
end when absent), and a `{"done": true}` line when `keep_open` is active so one remote `legion
stream` pipe can serve many consecutive range requests without re-handshaking. An idle remote
`legion stream` process exits after 120 seconds of inactivity.

`legion-link` gains `Link::open_content(machine, path, offset, length)`, which opens that operation
on the session the link already has for that machine (a new exec channel on the ssh connection, or
a child for a local node) and returns the size, modification time, file identity, and an async
reader. On SSH connections:

- **Slots, fair waiting, and bounded SSH reconnect**: at most 8 active content channels run on one
  SSH connection (strictly below OpenSSH's default `MaxSessions` of 10, leaving room for RPC). When
  all 8 slots are actively reading, further opens wait fairly in FIFO order up to the SSH connect
  timeout before returning a retryable `busy` error; on teardown or parking, `legion-link` sends
  stdin EOF and holds the permit until `sshd` confirms channel close (`SSH_MSG_CHANNEL_CLOSE`),
  falling back to a local channel close after 2 seconds if a remote ignores stdin EOF. If `sshd`
  keeps refusing new channels even while `legion-link`'s own permits are free, the link retires the
  poisoned SSH session, reconnects once, and retries, bounded to at most one such reconnect per
  minute per machine.
- **Parking, bounded buffers, per-link cap, and transparent reopening**: a stream holds an SSH
  channel and slot only while actively read. After ~2 seconds of reader inactivity (including when a
  pending `read()` future is dropped or timed out before bytes arrive), `ContentStream` parks its
  channel — closing the SSH channel, releasing its slot, and dropping its read/write buffers and
  channel queue down to at most 64 KiB of already-promised payload read-ahead. Parked streams are
  capped per `Link` (256 by default); opening or parking past the cap closes the least recently used
  parked stream cleanly so its next read fails like an expired stream. Native transfer-queue
  downloads still park and trim buffers when idle, but are exempt from the parked eviction cap so
  paused viewers cannot evict an in-progress download. On the next read after
  parking, or after any idle close (remote 120-second idle timeout or SSH session reconnect), a
  surviving stream transparently reopens at the exact next byte offset, verifying
  `(size, mtime, file_id)` (failing cleanly if the file changed on disk) with bounded consecutive
  retries.
- **Misbehaving-remote bounds**: active remote reads enforce a 30-second per-window progress
  timeout (armed only while waiting on a live channel, never while parked) and a cap of 32
  consecutive `{"busy": true}` lines.
- **Suspend and resume**: a phone app is frozen in the background while the clock runs on, so a
  `get` waiting for its reply at that moment finds its deadline long past when the app comes back,
  possibly with the reply already in the socket. A deadline that fires 2 seconds or more after it
  was due therefore grants the `get` another 2 seconds; if it still has no answer, the link sets
  its sessions aside and asks once more, once, on a fresh connection, which is safe because a
  `get` changes nothing. Only the device's own clock can start that retry, never anything in an
  error a peer sent, and calls and uploads are never sent again. A deadline reached while the app
  ran fails as before, without a retry; so does one that fires less than 2 seconds late, as after a
  10 to 12 second freeze. A busy machine that stalls for 2 seconds or more can cost one grace and
  one extra `get`. `Link::note_resumed`, which the app calls as it returns from the background,
  sets pooled sessions aside without any I/O, including one still being opened at that moment, so
  later requests open fresh connections; the old ones close once their running reads finish.
  Nothing runs while the app is suspended.

It follows the routing rules calls follow: it names its machine and never goes somewhere else.

### Content addresses

An `<img>` or `<video>` cannot send an `Authorization` header and must not run inside the
interface's origin. So content is served from a **content address**: a URL holding a ticket.

- A ticket is 256 random bits, made for one principal, one machine, and one bounded path (at most
  4 KiB; `POST /v1/content` bodies are capped at 16 KiB). It is checked as `fs.read` when made, on
  every request, and while a response streams: an independent 1-second liveness watcher per active
  stream (not tied to client read speed or body polling) re-checks the door's own bearer token,
  local `policy.toml` (principals and paths), and the 6-hour hard cap, and whenever a write resumes
  after socket backpressure the body re-checks liveness before yielding another 64 KiB frame.
  Revoking a token or removing a principal revokes every ticket of that holder; a per-ticket failure
  (a narrowed path, expiry, or crossing the 6-hour cap) ends only that ticket and leaves the
  holder's other still-allowed tickets serving. Each active content socket requests `SO_SNDBUF =
  128 KiB` before sending the response (the effective kernel buffer varies by OS: Linux doubles it
  to 256 KiB for bookkeeping; macOS sets ~128–147 KiB; Windows sets 128 KiB), and as soon as
  revocation is detected the server cancels the connection first (before flushing audit records to
  disk), hands no further bytes to the socket, discards its own buffered bytes, releases its remote
  pipe, and closes the TCP connection (sending TCP RST via `SO_LINGER(0)` on Linux and Windows to
  drop the server's unsent kernel send queue, or closing cleanly with TCP `FIN` on macOS/BSD to
  avoid Darwin's RFC 5961 congested-RST hang). What this guarantees for what the door itself decides (its bearer tokens, local principals
  and paths, and ticket lifetime):
  1. **Time**: server-side cutoff within 2 seconds of revocation even for slow (e.g. 20 KB/s) or
     completely stalled readers.
  2. **Zero bytes after cutoff**: once cutoff is reached, zero further bytes are handed to the
     socket and the connection closes (EOF or reset).
  3. **Physical byte ceiling between revocation and cutoff**: at most the socket's effective
     `SO_SNDBUF` plus the client's effective `SO_RCVBUF` plus whatever bytes the client actually
     reads during that window plus one 64 KiB write chunk (collapsing to `SO_SNDBUF + SO_RCVBUF +
     64 KiB` for a stalled reader).
  What lies outside those bounds:
  - **Remote machine policy changes**: the door does not watch another machine's `policy.toml`. For
    a file served from a remote machine, tightening policy on that machine takes effect at that
    machine's next check of the stream (the next window open/reopen), which a slow reader delays,
    with the slow-reader timeout as the backstop.
  - **Proxies and client receive buffers**: the `SO_SNDBUF` bound (256 KiB effective on Linux)
    applies to the loopback hop only; behind Tailscale Serve (or another reverse proxy), its own
    buffers sit beyond it. Bytes already transmitted and accepted into the peer's own TCP receive
    buffer (or in flight on the network) before revocation cannot be recalled, so a reader may still
    drain whatever its OS had already buffered (which varies by OS and receive-buffer autotuning,
    e.g. ~128–256 KiB on Linux loopback and ~384–650 KiB on macOS loopback).
  Expiry uses a suspend-safe clock (the maximum of wall-clock and monotonic elapsed time): 15
  minutes after its last use and 6 hours at most, capped per holder (128, LRU eviction) and
  globally.
- The address answers `GET` and `HEAD` with single-range support (`Range`, `If-Range`, a strong
  `ETag` from size, modification time, and Unix file identity, `206` and `416` done properly),
  streaming with backpressure and never reading a file into memory.
- Every reply carries `X-Content-Type-Options: nosniff`, `Cross-Origin-Resource-Policy`
  (`same-origin` on the HTTP door; `cross-origin` on a native loopback mount), `Referrer-Policy:
  no-referrer`, `Cache-Control: private, no-store`, and unconditionally
  `Content-Security-Policy: sandbox; default-src 'none'; frame-ancestors 'none'`. `Content-Type`
  comes from a short allow-list of types safe to show in place (raster images, SVG, video, audio,
  `text/vtt; charset=utf-8` for `.vtt` subtitles, and `text/plain; charset=utf-8` for every other
  text file, including HTML). Everything not on the list — including PDF — is served as
  `application/octet-stream` with `Content-Disposition: attachment`. The test that matters: an
  HTML, SVG, or PDF file opened through a content address never runs script or embeds with access
  to the interface.
- `?download=1` forces `Content-Disposition: attachment` with the file's name.
- **Concurrent reads and slow readers**: active content streams are capped per ticket (8), per
  holder (16), and globally (64), refusing excess streams with `429 Too Many Requests`,
  `Retry-After`, and `Connection: close`, and stalled or overly slow readers are closed after an
  idle write timeout (15 s) or minimum progress window (40 KiB / 10 s) so one holder cannot starve
  the API or UI.
- **Audit durability and coalescing**: minting a ticket writes one durable `content.ticket` entry
  (never logging the ticket id); the first `GET` or `HEAD` on a ticket immediately writes one
  durable `content.open` entry (`who`, `machine`, `path`) before streaming bytes so every access
  survives a hard process kill (`SIGKILL`) or power loss; ongoing reads coalesce to at most one
  `content.read` summary per ticket per minute (and one `stream.get` entry per principal/path per
  minute on a remote node) with request count and bytes served, flushed on expiry, revocation, or
  clean shutdown.
- **Lifetime and browser history**: a content address stays usable for up to 6 hours while in active
  use and will appear in browser history if opened directly in a tab. Damage is bounded because the
  ticket is read-only to one file, expires after 15 minutes of idleness (and 6 hours unconditionally),
  cuts off active readers within 2 seconds when the door revokes the bearer token, removes the
  principal, or tightens local `fs.read` policy (changes to a remote machine's `policy.toml` take
  effect at that machine's next check of the stream, backed by the slow-reader timeout), carries
  `Cache-Control: private, no-store` and `Referrer-Policy: no-referrer`, and renders only in a
  sandboxed opaque origin with `frame-ancestors 'none'`. If a third-party page somehow obtains a
  ticket, `Origin` checks block cross-origin `fetch()` unless explicitly listed,
  `Cross-Origin-Resource-Policy: same-origin` blocks no-cors subresource embedding,
  `frame-ancestors 'none'` blocks framing, and `sandbox; default-src 'none'` isolates any top-level
  navigation.

One module (crate `legion-content`) holds the ticket table, the range handling, concurrency limits,
the `Host`/`Origin` guard, and the headers, over a small trait that opens a byte range. Two things
mount it:

- **The HTTP door**: `GET /v1/health` advertises `"content": true` so the web UI enables content
  addresses once on connect and remembers per-machine `unsupported` replies only until the next
  successful contact with that machine reports its capabilities again (reconnect, `/v1/health`,
  `meta.version`, `meta.whoami`, `meta.tools`, tool list refresh, or a successful content address).
  `POST /v1/content` (bearer token) with `{on, path}` returns
  `{url, expires_in}`; the URL is `/v1/content/<ticket>/<file name>` on the same origin, with
  `Cross-Origin-Resource-Policy: same-origin` always set (origins listed in `[serve] origins` read
  content via CORS `fetch()` or `crossorigin`, not no-cors embedding). The door reads remote files
  in bounded windows over a dedicated pool of warm `keep_open` `legion stream` pipes per target
  machine, separate from transfer and RPC pipes (which never share permits with content), with
  per-holder fair sharing and a short acquire timeout (`503 Service Unavailable` with `Retry-After`).
- **The app**: the native side mounts `legion-content` behind `content_url({machine, path,
  download})`, `content_status({url})`, and `content_revoke({url})`, reading through
  `Link::open_content`. Both `Link::open_content` and `Link::open_put` follow the same direct-first
  routing with relay fallback as RPC calls: they stream directly when the device has a direct route
  to `machine`, and relay through a paired node advertising `stream.relay` (`op: "relay"`)
  otherwise — never silently failing over after bytes were sent — so viewing pictures, playing
  media, downloading, uploading, and opening externally all work on any machine in the fleet. Every
  platform (Linux, macOS, Windows, iOS/iPadOS, and Android) mounts `legion-content` lazily on a
  streaming HTTP/1.1 listener bound strictly to `127.0.0.1:0` on a system-chosen port (deciding
  liveness from both Legion's own accept-task state and a short loopback proof-of-ownership probe
  using a per-listener random 256-bit secret that is never logged or placed in any URL — run on
  mobile resume and before minting once the last verified proof is older than 2 seconds, answering
  only keyed challenge/response probes with `Connection: close` under unauthenticated connection
  limits and returning the same generic `404` to callers without the secret — and always tearing
  down and binding a fresh OS-chosen port on failure; capped at 32 simultaneous connections with a
  5-second header-read timeout, a 2-second header timeout for connections that have not yet
  presented a valid ticket, `Connection: close` on `404` and guard rejections, eviction of the
  oldest unauthenticated connection before refusing a new one at the cap, status tracking strictly
  after ticket lookup succeeds, exponential backoff on accept errors, mobile resume recovery, and
  stopping 60 seconds after no live tickets or active streams remain), protected by
  `HostOriginGuard` (loopback host+port and only that platform's bundled page origins, never `null`)
  and `Cross-Origin-Resource-Policy: cross-origin`. On Android, `res/xml/network_security_config.xml`
  denies cleartext traffic globally while exempting only the loopback literal `127.0.0.1`, allowing
  WebView to stream and seek arbitrarily large media with flat memory without permitting cleartext
  to any other host. On Android, any app on the phone can connect to `127.0.0.1` and send any
  `Host` and `Origin`, so the host and origin guard protects against browsers only; against other
  apps the ticket is the only barrier, which is why it is 256 bits, hashed at rest, scoped to one
  holder, machine and path, and revoked when the viewer closes, moves to another file, or tears
  down a media element (as well as immediately when its pairing is removed or replaced or when the
  app quits).

The interface's content security policy grows by exactly what this needs: `img-src` and
`media-src` for `http://127.0.0.1:*`.

### To and from the device

- **Download to this device** (app): a native command streams the file into a private `.part` file
  with bounded 64 KiB memory, resumes from the partial file's byte offset across network drops,
  pauses, or restarts, verifies the completed file against `fs.hash` (BLAKE3; the
  size alone where the role does not include it), sanitizes the file
  name against the union of Windows, POSIX and Unicode control/format rules (stripping separators,
  drive prefixes, NTFS streams, BiDi overrides and reserved Windows device names), and places it
  without overwriting existing files (atomic `hard_link` / exclusive create with `name (2).ext`
  numbering) into the device's Downloads destination (Android: shared `Downloads/Legion` through
  `MediaStore.Downloads` with no broad storage permission; desktop: the user's Downloads folder,
  marked with `:Zone.Identifier` on Windows and `com.apple.quarantine` on macOS; iOS and iPadOS:
  `Documents/Downloads` exposed to Apple Files). In a browser it is a link to the content address
  with `?download=1`.
- **Open in another app** (app): downloads to the app's cache (`open-externally/`, pruned by count,
  age and total size), verifies the hash, derives MIME on the device strictly from the saved
  file's real extension (never trusting remote MIME claims), and hands safe types to the system
  viewer or chooser (always `Intent.createChooser` on Android via a non-exported `FileProvider`
  scoped solely to `cache/open-externally/`). Executables, installers, scripts, shortcuts, disk
  images and macro documents are never opened directly by Legion; finished rows offer "Show in
  folder" instead, and tapping their completion notification on Android opens Downloads.
  A file on this computer (the desktop app's own machine) opens where it is instead: nothing is
  copied, queued or added to Activity, so edits made in the other app land in the real file. The
  file's own node checks the path first, links are followed, and the same type list applies to
  the file the path really names, judged on its name exactly as it is on disk (a name with a `:`,
  a control or direction character, or a trailing dot or space is not opened). When no app handles the type the viewer says so and offers
  "Show in folder" (Finder, Explorer, or the file manager on Linux, with the file selected), and
  such a file is never offered for download. Files on other machines open from a copy as above.
- **Add from this device** (app): picks files exclusively via the native system file picker
  (`ACTION_OPEN_DOCUMENT` with persistable read URI grants released on completion/failure/cancel on
  Android; native file dialog on desktop) and issues session-only opaque upload handles so the web
  view can never name an arbitrary device file. Pre-selected local upload paths exist only behind
  the debug compile-time flag `test-upload-paths`. Files are hashed in 64 KiB chunks and uploaded
  over the bulk pipe's `put` through `Link::open_put` with `"if_exists": "fail"` (stepping to a
  numbered `name (2).ext` sibling on `exists` when the node advertises `if_exists`, and keeping an
  `fs.stat` pre-check for older nodes that do not), remote `.legion-part` resume and BLAKE3
  verification. When the last answer is lost, `fs.hash` says whether the file is there, for as long
  as the machine reads it. If nobody can tell, the upload ends as one that may have arrived and is
  not sent again under another name.
- **Add from this device** (browser, `apps/ui/link/uploads.js`): the browser's picker, or files and
  folders dropped on the page or pasted into it, which go through the share screen with the open
  folder as its first choice. A page has no bulk pipe, so files go through ordinary calls, each
  authorised and recorded, and work with every node that has the `fs` tools. Up to 1 MiB is one
  `fs.write` with `mode: "create"`. A larger file grows in pieces of up to 2.75 MiB, sized to take
  about 1.5 seconds each, in a hidden `.legion-put-<random>.legion-part` beside its destination, and
  `fs.move` gives it its name when every byte is there. A taken name becomes `name (2).ext`, and
  a backslash in a name becomes `_` unless the machine says it does not run Windows, with a number
  where that name is taken beside it. Names in a folder that differ only in case, or in how they spell
  a letter, get a number too where the disk would take them for one, or where the role may not
  look. When an answer is lost,
  `fs.stat` says how much arrived before anything is sent again. The size is checked after every piece and at the end; unlike the app there
  is no BLAKE3 comparison. A folder is one row in Activity, and never merges into one of the same
  name. Going on after a pause or a failure, `fs.stat` checks each file already sent, and what is
  gone is sent again. What the browser cannot read of a drop is named on the share screen, and the
  rest is sent. Closing the page ends its uploads, so the browser asks first.
- **Share to Legion** (Android app; desktops hand files over through
  `transfers/desktop_share.rs`, see [platforms](platforms.md)): Legion appears in Android's share sheet (an `activity-alias`
  for `SEND` and `SEND_MULTIPLE`, no new activity). Everything an intent carries is untrusted: only
  `content:` addresses from another app are taken (never `file:`, never Legion's own provider), at
  most 500 items. Each item is opened at once and its descriptor held, so the send survives the
  other app closing; a source that is only a stream (cloud-only photos) is copied once into a
  private staging folder, checked against the free space first and removed when the share ends.
  The share screen opens over the app: pick a machine and the items land in `~/Downloads` (inside
  the allowed roots for a confined role, then the last folder used on that machine), queued as
  one batch through the same upload queue as "Add from this device", with a "Preparing" phase
  while each file is checked before sending. Back cancels before sending and hides while sending;
  the send carries on in the background. Text and links show "Nothing to send" for now, with the reason.
- **Share to Legion** (iPhone and iPad app): the share sheet offers "Open in Legion" for files, and
  for nothing else. iOS lends a file for a moment, so Legion copies it at once below `transfers/` in
  its own data, where it stays until it has been sent or the share is dropped, also across a
  restart. Folders are left out. The share screen and the limit of 500 items are the same.
- **One notification per batch** (Android, iPhone and iPad): uploads started together (a share, or several picked
  files) post no per-file completion. While they run the ongoing notification reads "Sending 3
  items to tower"; when the last one ends, one notification says "Sent to tower" (tapping it opens
  the folder in Legion), "Not sent to tower" with "Try again" when the machine could not be reached, or
  "2 of 3 sent to tower". "Try again" resends only what did not arrive, to the same folder, while
  Legion's process holds the share. On Android, a button pressed after that process ended changes
  its notification to "Open Legion to go on.", also for Pause, Resume and Cancel, and what was
  pressed is done when Legion opens (a pause is over by then). A transfer that belongs to no batch posts such a notification when
  it fails, on desktops too: "a.bin not sent to tower" or "Couldn't download a.bin".

Nothing here makes a person wait. Starting a download, an upload or a transfer returns at once;
the interface stays free to browse, play something else or leave Files, and the work shows in
Activity. A viewer can be closed while it is still loading, which stops the loading.

Transfers to and from the device run in a queue on the app's native side, not in the web view,
so they do not depend on a screen being open:

- **Android**: a `dataSync` foreground service (`TransferForegroundService`) with one ongoing
  notification (what is moving, progress, Pause/Resume and Cancel; `POST_NOTIFICATIONS` is asked for
  by the first transfer a person starts). It keeps going when the person
  switches apps, locks the screen or swipes Legion away from Recents. While all transfers are
  paused, the service detaches from foreground state so paused jobs do not consume Android 15+'s
  6-hour rolling `dataSync` quota while keeping Resume and Cancel buttons live. If Android's
  `dataSync` time limit fires (`onTimeout`), active transfers pause cleanly with a notification and
  the service stops within Android's grace window. They go on when Legion is open
  again. The queue is persisted to disk;
  after process death (`force-stop`, OOM) or reboot (Android 15+ forbids `BOOT_COMPLETED` receivers
  from starting `dataSync` foreground services), unfinished transfers resume from their partial
  files the next time Legion opens, and finished downloads post a notification that opens the file.
- **Desktop (Linux, macOS, Windows)**: the same queue. Closing the window while it is working
  hides the window, sends a system notification, and exits automatically once the queue drains, or once
  nothing but a silent machine is waited for, which a last notification says;
  quitting outright asks for confirmation first. Unfinished transfers resume on the next start.
- **iPhone and iPad**: the same queue. When the person leaves Legion, transfers go on for as long as
  iOS lets an app run (about half a minute), then pause, and resume when Legion returns. What ended
  meanwhile, and that the rest is paused, is said in a notification. iOS asks about those
  with the first transfer a person starts, and the transfer does not wait for the answer. `state()` reports `transfer_capabilities:
  { background: false, pauses_in_background: true, can_upload: true, can_open_externally: true,
  can_open_downloads: true }`. "Add from this device" offers the photo library and Files. "Open in
  another app" shows iOS's share sheet. Downloads land in `Documents/Downloads`, and "Show in
  folder" opens them in Apple Files (`UIFileSharingEnabled` and `LSSupportsOpeningDocumentsInPlace`).

Two transfers run at once by default while the rest wait in order. A persisted Wi-Fi-only setting
(default off; threshold 50 MB in SI decimal units matching the interface) pauses large transfers on
metered networks and resumes them automatically on unmetered Wi-Fi.

A machine that falls silent during a transfer loses its place after 10 seconds when a file for
another machine waits, and the open call ends after 45 seconds. The transfer then retries for 90
seconds. If the machine still gives no answer, the transfer goes back to the queue with its part and
says "Waiting for tower". Legion asks the machine again after a few seconds, then less often, down
to about every 30 seconds, and goes on once it answers, also after a restart. A new or resumed
transfer, another network on a phone or tablet, and the return to Legion make it ask at once, though
never twice within a second. A transfer fails after the 90 seconds if nothing for that machine had
begun, neither a queued file nor its own batch, or if the machine answers but moves nothing in one
more try.

Such waiting keeps neither a closed app nor Android's foreground service running, and on an iPhone
or iPad Legion gives back the time iOS lends it off the screen. Android's notification about
transfers says "Open Legion to go on." then. An iPhone or iPad posts one with these words when Legion
leaves the screen or is off it already, and takes it away when Legion returns.

## The interface

The reference screens are `apps/ui/design/files.html`. The rules of the second pass still hold:
nothing without a word, daily actions in reach of the thumb, plain words first, off is just off.

- **A fourth tab.** Machines · Files · Activity · Actions. A machine's own Files part opens the
  same browser at that machine.
- **Files** (the tab's first screen): Pinned (tiles), Kept in sync, Machines (each machine's home
  folder, with the off ones quiet), Favourites, Recent (kept on this device only). The search box
  is docked at the bottom.
- **A folder**: a row per entry with a thumbnail or kind icon, name, and one line (kind, size,
  when). List or grid; the grid is for pictures and video. Sort, view and "more" sit in the dock,
  not at the top. Swiping a row shows Star and Send to; a long press opens the item's sheet (full
  name, Copy name, Select, and item actions), and choosing Select turns the dock into the action
  bar (Send to, Download, Star, Delete).
- **Every step is history.** The address holds the machine and the path
  (`#/files/<machine>/<path>`), and going into a folder, opening a viewer and opening a sheet
  each push one entry. So the system's back gesture, the browser's back button and the header's
  back arrow all do the same thing: close the sheet, then the viewer, then go to the folder this
  one was opened from, and leave Files only from its first screen. Sideways swiping between tabs
  is off inside a folder so it cannot fight the back gesture.
- **The viewer** covers the screen, keying its active address and error state to the current file so
  switching files while mounted never carries an old address or error onto the next file. Pictures
  zoom with a pinch or double tap, and swiping sideways goes to the next picture in the folder as it
  is currently sorted and filtered. Video and audio use the platform's own player with the content
  address. Other formats offer Open in another app and Download. The viewer's actions (Download,
  Send to, Star, More) are at the bottom.
- **Reading text.** Use A− and A+ to resize the text, or turn off Wrap lines to scroll wide tables
  sideways. Drag the position slider to jump through the file. Page Up and Page Down move by a
  screen, and Home and End take you to the start and end. The reader remembers size, wrapping and
  an approximate position for up to 40 files on this device. It displays at most two 128 KiB pages.
  Paging reads both pages together (up to 256 KiB) and checks the retained text for changes
  before joining them. Scrolling near the end loads more. Use Load more to retry or
  Load previous to go back beyond the displayed text. Folder refreshes keep the current page
  in place. Press End again to read newly appended lines. Prose and logs remember
  their wrapping preferences separately. A change to file size or modification time starts a new reading
  position on reopen. Reopen a truncated file to read it afresh.
- **When media is interrupted or will not play**: on a media error (for example a ticket expiring
  during a pause or a door restart), the viewer silently requests one fresh content address for the
  same file, swaps the source, seeks back to where playback stopped, and resumes if it was playing,
  without showing an error. It tries at most one fresh address per failure (never looping on a
  second failure within 10 seconds): if the file cannot be reached (machine off, moved, or changed),
  it says "Couldn't reach this file" with a **Try again** button; only when a fresh address actually
  answers HTTP 200 and the player still cannot decode it does the viewer say this device cannot play
  that kind of video or audio (or show that picture) and offer Download and Open in another app. A
  phone plays what its own decoders play; Legion does not convert video.
- **Send to** is one sheet: Copy or Move, which machine (off machines are listed and say so, with
  Wake where it exists), which folder there (starting from pinned folders and the last places
  used), then one button that says what will happen ("Copy to pi"). The transfer runs in the
  background on the machines and appears in Activity with progress.
- **Search**: the docked box searches the current folder downwards, or every machine from the
  first screen. Kind chips (Pictures, Videos, Music, Documents, Folders) and "More filters"
  (size, changed) sit above the box. Results arrive machine by machine; a machine that is off is
  named as not searched.
- **Thumbnails** are asked for in batches as rows come into view and kept in the device's cache.

### Folder navigation and selection

In the Files tab, tap a folder name in the path to jump to it, or use the up arrow to open
the parent. **More → Go to folder** opens a path field for the current machine. You can paste
a path such as `/home/me/Documents` or `C:\Users\me\Documents`.

Tap **Select** beside the path, tap the first item, then hold the last to add a range.
Tap individual items to toggle them. A mouse can start a selection with Ctrl-click or
Command-click. Shift-click selects a range and Ctrl-Shift-click or Command-Shift-click adds one.

| Action | Keyboard |
| --- | --- |
| Focus an item | Arrow keys, Home, End, or type the start of its name |
| Open the focused item | Enter or Command-Down |
| Open the parent folder | Alt-Up or Command-Up |
| Go to a folder by path | Ctrl-Shift-G or Command-Shift-G |
| Create a folder | Ctrl-Shift-N or Command-Shift-N |
| Rename the focused item | F2 selects the name, leaving the last file extension intact |
| Toggle an item | Space |
| Extend or shrink a range | Shift with arrows, Home or End |
| Select all loaded items | Ctrl-A or Command-A |
| Review a deletion | Delete or Command-Backspace opens a confirmation |
| Close a dialog or leave selection | Escape |

Shortcuts apply in the folder listing. Text fields keep their editing shortcuts. Some browsers
reserve shortcuts such as Ctrl-Shift-N. Use **More → New folder** in that case. In a paged
folder, name matching, End and Select all use the items loaded so far, including offscreen ones.
Scroll or use **Show more** to load another page. Actions depend on the machine's permissions.

### Names

Two different names in a listing never look the same.

- **Wrapping and breaks.** List rows wrap up to two lines, grid cells up to three, and pinned tiles
  up to two. Rows are only as tall as their name needs, so a one-line name keeps its usual height. A
  run of digits joined by `.`, `:`, `-`, or `,` (such as a time `14.03.19`, a date `2026-11-25`, a
  version `1.4.2`, or a number `1,024`) counts as one atomic word: it is never broken across lines
  unless that single run alone is wider than a line. When a name needs another line, breaks prefer
  better places before worse ones: the last space in the last 40% of the line; if there is none
  there, the last `_` or `-` outside a digit run; then `.` outside a digit run (but not where only
  the extension would be left over, unless nothing else fits); then a letter-digit or lower-to-upper
  case change; and inside a word only when a single word or digit run is wider than a line. Within
  the winning break tier in the last 40% of the line, the shared-lead boundary is preferred when the
  rest fits on the remaining line so the second line begins with a whole word, ideally the part that
  differs (for example, line 1 `Screen Recording 2026-11-25 at ` and line 2 `14.03.19.mov`).
  Grapheme clusters are never torn apart, so emoji, combining marks, and right-to-left names stay
  intact.
- **Ellipsis placement.** When a name still does not fit, it is shortened with an ellipsis and
  never cut at the end. The ending always stays: the extension and the eight characters before it
  (with names without an extension, dotfiles, and very long extensions handled cleanly). When a
  name shares at least eight leading characters with a neighbour before or after it, the first six
  characters of the longer shared stretch stay and the cut goes into that shared part; otherwise
  the ellipsis goes in the middle of the stem. The ellipsis never lands inside a digit run unless
  nothing outside that run can be cut. What is cut is what is redundant; what differs stays, so no
  two different names collapse to the same visible text.
- **Shared beginning steps back.** When a name shares at least ten leading characters with a
  neighbour in the current sort and filter, that shared lead is drawn in the secondary text colour
  and the rest in the primary colour, whether or not anything was cut. The colour boundary snaps
  back to the last space, `_`, `-`, or `.` before the first difference that is not inside a digit
  run; letter-digit and case changes remain line-break candidates, never emphasis boundaries, and
  emphasis never changes inside a digit run. So `Screen Recording 2026-11-25 at ` steps back before
  `14.03.19.mov`, `Quarterly_Architecture_Review_` steps back before `Q1_2026_Final_Approved.pdf`,
  and `IMG_20261125_` steps back before `140311.jpg`. In search results, the match highlight is used
  instead and nothing steps back.
- **Full name one step away.** Hovering on desktop shows the full name. On a phone, the item's
  sheet (opened with a long press or More) carries the full name at the top, wrapping as far as it
  needs, with a **Copy name** button. The viewer's title follows the ellipsis rule on one line,
  preserving the ending. Screen readers always receive the full name, never the shortened one.
- **One place decides it.** Folder lists and grids, pinned tiles, favourites, recent, search hits,
  both panes of split view, and the transfer list all share one pure layout function measured
  against the row's real font. Widths are watched per list rather than per row, and only rows on
  screen are measured so large folders scroll without a hitch.

## Keeping folders in sync

A **sync folder** is a name, an id and a list of members; each member is a machine and a path on
it. Every member holds a full copy. There is no primary copy and no hub: any two members that are
on at the same time bring each other up to date, and an always-on member simply carries changes
across sooner when others are off.

### What it promises

- Two members that can reach each other and are left alone end up with the same files (on mixed
  operating systems, every representable file converges identically while unrepresentable names are
  held back and reported as problems).
- A change travels through any chain of members: A to an always-on machine while B is off, and
  on to B when B comes on while A is off.
- A file deleted on one member is moved to the bin (`.legion-sync/bin` inside the folder, random
  unique ids, 30-day default expiry paused when the local clock is implausible) on the others, not
  erased. If a program with an open handle writes to a displaced file after it enters the bin
  (detected by size/time on scan and always verified by hash before restore or expiry), it is
  promoted to a conflict copy beside its original path — never refused on restore and never deleted
  by expiry.
- If two members made different real changes to the same file while apart, both versions are kept:
  the newer keeps the name, the other becomes `name (changed on <machine> <date>, <hash6>).ext` as
  an independent file, and status notes the two versions until someone picks. Sync never replaces a
  live conflict copy with different content without a person acting. If two members resolve the same
  conflict to opposite sides while apart, one keeps the filename and the other moves to the bin on
  both machines.
- A real change beats a deletion; a deletion is remembered permanently in every member's folder
  store so an offline or joining member with an old copy never resurrects deleted files.
- Scanning never invents deletions for unreadable directories, an unmounted or replaced folder
  (`.legion-sync/marker.json`), a missing or damaged store (which stops cleanly with `"This
  folder's sync record is damaged. Nothing was changed."` until explicitly rebuilt from disk), or a
  mass disappearance (moves are recognized, unmatched deletions settle over 30 seconds and count
  across a 10-minute rolling window, and both outbound and inbound mass deletions pause under a
  deletion brake to ask once for the whole batch).

### How: four design rules

1. **One store inside the folder (`.legion-sync/index.redb`).** All sync history — live and
   deleted records, permanent deletion tombstones (never garbage-collected), pending deletions in
   the settle window, peer cursors and acknowledgements, bin entries, held-back items, and this
   member's incarnation id — lives in `.legion-sync/index.redb` inside the folder. There is no
   separate `deletions.log`. Schema upgrades migrate the database in place and keep all history;
   rebuilding from disk happens only when `.legion-sync/index.redb` is missing or unreadable. A
   folder on a filesystem that cannot perform durable commits inside `.legion-sync/` is refused
   cleanly on open rather than running with an unreliable store. Opening checks schema bounds,
   verifies integrity, and catches storage panics at the engine boundary.
2. **History is facts and always kept; identity belongs to one install.** A machine's state
   directory holds only a random per-folder instance token, also recorded in
   `.legion-sync/index.redb`. On open: if the machine's token matches, carry on; if the token is
   missing or does not match (a reinstall, a folder copied or moved from another machine, or a
   folder restored onto a new machine), rotate to a fresh incarnation id and new token while keeping
   every record, deletion, version vector, and bin entry intact (never entering join mode). Each
   pull starts with a bidirectional handshake carrying `(incarnation, seq, chained_fingerprint)`
   backed by a dense per-sequence chained digest table pruned only below the minimum direct
   acknowledgement across other members. A member detects a same-install backup rollback from one
   fact in the handshake: if a peer reports it has already seen a higher sequence of our current
   incarnation than we have produced (or a contradicting chained fingerprint at a sequence we have),
   also when it skipped a file or stopped before the end, we rotate to a fresh incarnation and token
   while keeping all history, re-keying any unacknowledged forked records onto the new incarnation so
   post-restore edits made before first exchange cannot collide with pre-restore counters held by
   peers. A record with a later change of our own than we ever made shows the same, also at a member
   that has it from someone else. Nothing else forces a rotation from outside; peer-triggered
   rotations are capped per peer at one per day and stop after three until a person confirms in
   status whether to keep honouring or ignore that peer. Until then such a record is refused, and
   everything else from that peer still arrives. Rotations by such records are counted apart from
   those by what a peer says that it received, as it may only pass on what someone else made up. Two
   live machines alternating incarnations under one member id are detected and refused rather than
   synced.
3. **A file without history has no version, and wins nothing.** A file found on disk with no record
   — on first join of a folder that already holds files, or after `.legion-sync/index.redb` is
   missing or unreadable — carries an explicit unversioned provenance (`Unversioned`), not an empty
   vector and not a fresh key. Unversioned meeting a versioned live record adopts that exact version
   on equal content (adding zero keys) and keeps both on differing content; unversioned meeting a
   deletion moves to the bin if its content matches a deleted hash and otherwise stays as an
   authored file; two unversioned records with equal content do nothing and add no keys; unversioned
   records are offered to peers like any other so files only the joiner holds still spread (received
   unversioned by a peer with no record for the path). The first real edit or deletion authors a
   `(member, incarnation)` version key and records the hash it replaced or deleted.
4. **Nothing replaces what its maker had not seen.** The counters do not show what that was: a member
   restored from a backup counts from there again, so its new edit can look older or newer than one
   it made before. So every change has a name of its own: a random number that is new whenever the
   index is opened, rotated or forgets missing files (a session), and the author's counter. A
   version carries the names of the changes it was made on top of, the last one of each session and
   up to 16 sessions. It replaces a file only if the change that made that file is among them; if it
   is not, both are kept. When the counters do not say that it is newer, as after a restore, all the
   changes that the other version names must be among them. Going back to an earlier content is a new
   change, too. If all 16 are in use and do not reach back far enough, the counters decide, except
   that a member never lets a later count of its own that it does not know replace a file, under
   whichever incarnation it counted, and that a member that learns that it was restored no longer
   trusts them for what it already has.
   Every edit also records the content hash it replaced and every deletion the hash it deleted
   (`base_hash`). They decide when one of the two records has no version, or both have one but not
   one change in common: a deletion whose deleted hash equals the other side's live content wins,
   takes over both sides' version keys, and moves the other copy to the bin; an edit whose
   `base_hash` equals the other side's live content (non-symmetrically) wins without a conflict copy
   and takes over both sides' version keys. The reasoning is one sentence: **if my change was made
   on top of content H, a copy that is still H holds nothing I have not seen.** Otherwise a real
   change beats a deletion, and two real concurrent changes produce a conflict copy.

### Scanning, pulling, serving, and the runner

- **Scanning and deletion brakes.** Before every scan and apply, the engine checks
  `.legion-sync/marker.json` (folder id, member id, incarnation); a missing or mismatched marker
  stops without deleting or writing anything, whatever else is in the folder, and a missing one is
  never made again by itself: only rebuilding from disk does that, when a person asks for it. The
  marker is looked at once more right before a new one is written over it, in case the folder was
  swapped in the meantime. The index is written before the first marker and says so until the marker
  is there, so a first start that was interrupted goes on. Changes are found by watching the folder
  (inotify, FSEvents, `ReadDirectoryChangesW`, incremental subtree scans) plus periodic full scans
  (with optional checksum verification) and bin late-write checks. Still-changing files wait;
  unreadable paths are skipped and never deleted. The outbound brake ignores hash-matched moves,
  holds unmatched deletions for 30 seconds inside `.legion-sync/index.redb`, and pauses if distinct
  deletions over 10 minutes exceed 50 files and 25% of live files; a matching inbound brake looks
  ahead across pending peer pages so the person confirms once for the whole batch. Both count
  everything that went in those 10 minutes together, whether it was deleted here or by any other
  member, also after one of the two rotated, after a rebuild, or when that member left, and what was
  confirmed counts no more. Both also pause when a folder that had five or more files would lose
  every one of them. A folder of up to 50 files passes other deletions on at once, so if it is
  emptied in several scans, only what is still held when the last files go waits for the answer.
- **Three answers to the outbound brake.** The files were really deleted: the deletions go to the
  others. They were not: scan again. Or bring them back: this member forgets the missing files and
  reads the lists of the other members once more from the start. Versions decide like in any pull,
  so what comes back is the newest that the members it reaches have. What is written at the place of
  a missing file before it is back does not replace it: both stay. Nobody else sees a deletion. A
  file that no other member has does not come back, and neither do deletions that were passed on
  before the brake; those files are in the bins of the others.
- **Direct acknowledgements, pulling, and safe replacement.** Each member tracks per peer both its
  pull cursor (`seq`) and its applied acknowledgement (`applied_ack_seq`), which never advances past
  any unapplied record (held back, deferred, invalid, locally unplaceable, or waiting on an
  as-yet-unknown valid member name). Pages are bounded by both record count (4,096) and wire size
  (4 MiB, always admitting at least one record); forged own counters and counters above `2^62` are
  refused unacknowledged; conflict status is derived locally. Free space is pre-checked before
  download; single-record local failures (space, permissions, cross-device, invalid local name) are
  held back (capped at 4,096 per peer) without stalling unrelated files and reported back in the
  handshake. Files stream with a 60-second idle timeout, cancellation, ranged resume, and a
  declared-size+1 read cap into write-ahead staged temps (`.legion-sync/tmp` or beside the target
  `.legion-*.tmp` on separate mounts). What has arrived of a file of 1 MiB or more stays when the
  link, the member or Legion itself stops, and the next pull asks only for the rest; the whole file
  is checked against its hash before it is placed, and if that fails it is fetched once from the
  start. Different contents of one file each keep their part, at most one for every other member,
  until one of them is whole. A part also goes when nobody continues it for 7 days or the file would
  not fit otherwise. A long pull makes way when a scan waits: it stops after the next piece and the
  next pull goes on there. Hash-matched delete+create applies as a local rename; new files
  group-commit per page. Replacements and deletions use non-replacing renames or atomic swaps
  (`renameat2`, `renamex_np`, `ReplaceFileW`/`MoveFileExW`, or claim-then-rename), verifying
  displaced bytes in at most two reads and rescuing unseen saves as conflict copies. Deleted
  directories holding only fixed OS litter bin the litter and remove the directory; directories with
  ignored or held-back files stay and are reported once. Only pulling means no node writes to
  another node's disk.
- **Serving, policy, ignores, and runner.** A node serves only listed members, inside the folder,
  while its marker is valid, never `.legion-sync/`, verifying disk stat before streaming and
  queuing stale paths for re-hashing. Serving and status go on while the folder is scanned or
  pulled. `sync.toml` merges entry by entry; nested sync folders are
  refused; `legion sync run` watches, scans, pulls with backoff, and reconciles on boot/wake. Fixed
  ignores are strictly `.legion-sync` (case-folded and NFKC-normalized), OS litter (`.DS_Store`,
  `Thumbs.db`, `desktop.ini`), and in-flight temps (`*.legion-part`, `.legion-*.tmp`); `.git` is
  optional via folder `ignore` globs. Only contained relative symlinks sync between Unix members;
  escaping/absolute symlinks, all symlinks on Windows, and platform-invalid or clashing names are
  held back as problems on scan, apply, restore, and conflict resolution.

### Limits and caveats said plainly

- Whole files are sent, not changed blocks; phones browse and download rather than syncing full
  copies in this version.
- **Known and accepted limit on destroyed stores:** if every member that knew a file was saved again
  after a deletion loses its whole `.legion-sync`, a member that only knows the deletion will send
  the re-saved file to the bin. It is in the bin, not gone. Because all history lives in
  `.legion-sync/index.redb` and upgrades migrate in place, reaching this requires destroying the
  folder's own `.legion-sync` on every such member; an upgrade or reinstall no longer does it.
- **Checking a continued file takes time:** a large file that arrived in several pulls is read once
  more as a whole before it is placed, about 0.4 seconds for each GiB on a fast disk. Scans and
  other pulls of this folder wait for that, and it cannot be interrupted; status and serving go on.
- **Version vectors are never pruned:** dropping a retired `(member, incarnation)` key is unsafe
  without global agreement across offline, restored, or joining members (it lets deleted copies
  resurrect or turns concurrent edits into silent overwrites). Untouched files and deletions add
  zero keys across migrations, reinstalls, and rebuilds; a 64-incarnation-per-member cap per record
  bounds growth if one file is edited across 64 distinct rotations (if ever hit, affected records
  are refused on both sides without losing data or blocking other files, and the folder is set up
  afresh from one healthy member). Per-path ancestry keeps 16 recent hashes, so a file without a
  version that is more than 16 edits behind stays as a conflict copy.
- **After a restore, an old edit can end up in the bin only:** a member is restored from a backup,
  and one file is then saved in 16 or more sessions, which takes as many restarts of Legion, or in
  15 if that many came before the lost edit as well. Another member has an edit of this file from
  between the backup and the restore. If it got that edit from a third member, or gets the new
  version from a third one before it meets the restored one, neither notices the restore, and
  nothing in the two versions shows that they parted. Once the new version counts more, it stays,
  and the edit from before the restore goes to the bin without a conflict copy. If a member that has
  the edit from the restored one itself meets it first, both are kept, and until the new version
  counts more they always are. How often the file is saved in one session does not matter. A virtual
  machine that is set back to a snapshot of its memory goes on in the same session, so there a
  single save is enough.
- **After a restore there can be copies of old versions:** if a file was saved in 16 or more
  sessions between the backup and the restore, and the restored member was among those who saved it,
  its newest version does not show any more that it was made on top of the one in the backup. What
  looks the same could be an edit from after the restore, so the version of the backup, or one soon
  after it, stays as a conflict copy.
- **Lists from before changes had names:** a list of files that an earlier version of Legion wrote
  has no names of changes. Until a file is saved again, the counters alone decide about it, so a
  restore just after the update can lose one of two edits of it to the bin.
- **A conflict copy is on one machine first:** the member that meets two versions of a file makes
  the copy, and the others get it from there. If that folder loses its files before anyone fetched
  the copy, and no one else met both versions, that version is only in the bin of the member that
  made it. The same happens to a file that was moved, if the folder of the member that moved it
  loses its files before anyone fetched the new name: the others have put the old one into their
  bins by then.
- **Going back to an old content can lose to what came after it:** two members can have a file
  without one change in common: after a rebuild, while missing files are brought back, or when a
  member was restored to a time before it knew the file. If one of them then writes the very content
  that the other one replaced or deleted, the newer version or the deletion wins. What goes to the
  bin is nothing that the other one had not seen.
- **A restored member can stay refused:** when another member hears from it first, and all it lost
  were confirmations, neither can tell that it has to join again. Nothing is lost, and status says
  which machine it waits for. It rarely happens when the restored member asks the others first, as a
  starting node does.
- **Power-loss durability by OS:** on Linux and macOS, every staged write, metadata update, marker
  write, bin write, directory creation (including nested ancestors), rename, atomic exchange, and
  unlink flushes file data and every touched parent directory with `fsync` (propagating errors)
  before committing `.legion-sync/index.redb`; on Windows, ordinary processes cannot flush directory
  handles without `SeBackupPrivilege`, so files use `FlushFileBuffers` and renames use
  `MoveFileExW` with `MOVEFILE_WRITE_THROUGH` (while `ReplaceFileW` and `redb` rely on NTFS
  journaling and file flushes). On filesystems without atomic file exchange, claim-then-rename
  briefly leaves the replaced path absent while non-replacing rename catches concurrent creates.
- **Copying or backing up a running sync folder:** On Linux and macOS, copying a folder while
  Legion is running can capture an in-flight `.legion-sync/index.redb` that either opens cleanly
  after rotating its identity or stops as damaged without changing live files until explicitly
  rebuilt as a join. On Windows, the open index holds byte-range locks so a plain file copy fails
  or skips `.legion-sync/index.redb` unless Legion is stopped or a volume snapshot is used, leaving
  live files intact and causing the copy to stop as damaged until rebuilt as a join.

The engine lives in its own crate, `legion-sync`, behind filesystem, store, token-store, and peer
traits, driven by a deterministic simulator across mixed OS rules, partitions, crashes, power-loss
unsynced writes/renames, mid-apply human edits, late bin writes, hostile peers, backup restores,
reinstalls (token loss), folder copies, in-place migrations, destroyed-index true joins (including
edits and deletions before first exchange), and asymmetric membership views.

### Status in words

`sync.status` reports per member one of: up to date, syncing (files and bytes left), waiting for a
member (unreachable or with unacknowledged outbound changes), never reached, paused, or a problem
with its plain-language sentence. Per-member counts track unacknowledged outbound changes (including
held deletions) and since when, unapplied inbound changes, last successful exchange time, and last
persisted exchange error. The summary says "up to date" only when every other member has been
reached, has acknowledged all of ours, and we hold all it offered with no open problems; stale
problems clear automatically once resolved.

## Order of work

1. Looking and the content pipe: categories, `fs.list` and `fs.find` additions, `fs.thumb`,
   `get` with `length`, `legion-content`, the door's endpoint, `Link::open_content`.
2. The Files tab against those, in the browser door and the app; history-based back.
3. Moving: `fs.transfer` additions, downloads and uploads on the device, Send to, Activity rows.
4. Finding and favourites: search across machines, `fav.*`, pins.
5. Sync: the engine and its simulator, then the runner, the tools and the screens.

## Not in this round

Converting video for devices that cannot decode it; sending only the changed parts of a large
file; the phone as a sync member ("keep on this phone"); sharing a file with someone outside the
fleet; per-person favourites; full-text search of file contents beyond `fs.grep`.

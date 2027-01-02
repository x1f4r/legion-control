//! `legion stream`: the pipe bulk file data moves over.
//!
//! JSON carries control and never bulk bytes, so a transfer opens a second pipe per operation. Its
//! first line on stdin is one JSON object, the header, saying what to do; raw bytes then move in the
//! direction the operation needs. The remote command line is always the fixed `legion stream`, and
//! every path and value rides inside the header, so nothing a caller supplies is ever quoted for a
//! remote shell.
//!
//! Every header carries `protocol`, the version of this exchange it speaks, and a node's first
//! line, before any reply or refusal, is `{"protocol": N}`, the version it speaks. A node that
//! does not speak a header's version, or does not know the operation, answers `unsupported` and
//! names what it speaks; a reader refuses a node whose first line does not say, before it sends
//! anything that relies on the node holding to this version. Two nodes of different ages fail
//! plainly rather than misread each other.
//!
//! After that line every reply starts with one JSON line, so a client can skip a login banner
//! before it and tell a refusal (`{"error": …}`) from data. While an operation works on something
//! long (hashing a large file, listing a large tree, verifying what it received), it writes
//! `{"busy": true}` every [`HEARTBEAT`] where a line is awaited, so a reader can give up on
//! silence without giving up on work. A line that cannot be written also tells a `put` that whoever
//! sent the file is gone, and then it leaves the old file where it is:
//!
//! | `op` | Header | Reply |
//! | --- | --- | --- |
//! | `manifest` | `{root, checksum?, exclude?}` | one line per entry, then `{done, entries, skipped}` |
//! | `stat` | `{path, name?, checksum?, if_size?, if_hash?, blocks?}` | `{kind, size, mode?, hash?, mtime?, partial?, …}`; with `blocks`, `{block, blocks}` from the reading that gives the hash |
//! | `blocks` | `{path, name?, block, length?}` | `{size, mtime, block, hashes}`: the hash of every `block` bytes of a file, or of its start |
//! | `get` | `{path, name?, offset?, length?}` | `{size, offset, length, mtime}`, then `length` bytes starting at `offset` |
//! | `get_ranges` | `{path, name?, ranges}` | as `get`, then just what the `ranges` hold |
//! | `put` | `{path, name?, size, hash, offset?, mode?, mtime?}` | `{offset}`; reads the rest; `{ok, size, hash}` |
//! | `patch` | `{path, name?, size, hash, ranges, mode?, mtime?}` | as `put`, reading just what the `ranges` hold; the rest is taken from the file being replaced |
//! | `pack` | `{root, names}` | `{ready, skipped}`, then a tar stream of those names |
//! | `unpack` | `{root, entries}` | `{ready}`; reads a tar stream to its end; `{ok, files, …}` |
//! | `delete` | `{root, names}` | `{removed, skipped}` |
//!
//! What a node may not know has an operation of its own rather than a field of an old one. A field it
//! does not know is ignored, which would take a few ranges for the whole file, or let a relay pass
//! on what it would have to refuse; an operation it does not know is refused. `blocks` is a field of
//! `stat` because an answer without them is as good: it saves asking an older node twice. With
//! `name` an operation is about that file of the tree `path`, and one that does not know it finds a
//! directory there, which it refuses.
//!
//! Each operation is authorised as the file tool it amounts to would be (`fs.read` for what only
//! reads, `fs.write` for `put`, `patch` and `unpack`, `fs.remove` for `delete`; a `patch`, which
//! keeps part of the file it replaces, needs `fs.read` too), every path goes through
//! [`Grant::check_path`], and each is written to the audit log with the door `stream`. The same
//! code serves the ends of a transfer that are on the node running it, so a local end is held to
//! exactly what a remote one is.
//!
//! A failure before any raw bytes were written is one `{"error": …}` line; after that the pipe just
//! ends and the reason goes to stderr. A receiver that refuses replies and returns at once, which
//! closes its input, so a sender writing to it is never left blocked.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, FileTimes};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::guard::{Expected, Guarded, Watch};
use legion_core::audit::{self, AuditLog, Entry as AuditEntry, Outcome};
use legion_core::config::ConfigStore;
use legion_core::policy::Policy;
use legion_core::{Access, CallPeer, CancellationToken, CreateKind, Door, Grant, Paths};
use legion_os::atomic::{
    FileIdentity, WriteOptions, file_identity, symlink_file_identity, write_atomic,
};
use legion_proto::{Effect, ErrorBody, ErrorCode, ToolSpec};
use legion_tools::device::registry::{DevicesFile, held_back_device};
use legion_tools::xfer::{error as xfer_error, manifest, resolve_root};
use legion_xfer::blocks::{
    ByteRange, FileBlocks, MAX_BLOCKS, MIN_BLOCK_LEN, OldFile, PatchedReader, block_len,
    check_ranges, ranges_from, ranges_len,
};
pub use legion_xfer::recover_pending_renames;
use legion_xfer::{
    CaseCollision, Entry, EntryKind, Hash, IfExists, ManifestOptions, PlacedFileMeta, PutQuestions,
    PutSession, RenameRecoveryScope, RenamedEntry, SkippedEntry, StreamCheckedError, Timestamp,
    case_insensitive, case_insensitive_in_dir, directory_contains_exact_name, move_no_replace_safe,
    pending_renames_dir, probe_dir_name_behavior, recover_pending_renames_checked,
    rename_intent_key, resolve_relative_path, unicode_normalizing, unicode_normalizing_in_dir,
    visible_rename_temp_name,
};
pub(crate) use legion_xfer::{
    FsNameBehavior, PendingRenameIntent, SameEntryDecision, classify_same_entry,
    names_fold_equivalent,
};
#[cfg(test)]
use legion_xfer::{PendingRenameRecovery, decide_pending_rename_recovery};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The version of this exchange: a header names it, and a node refuses one it does not speak.
pub const STREAM_PROTOCOL: u32 = 1;

/// Stream capability: node knows `blocks`, `get_ranges` and `patch`, with which a
/// file is sent as the blocks that differ from the version the destination holds.
pub const CAP_BLOCKS: &str = "blocks";
/// Stream capability: destination honours `if_exists` (`fail`, `skip`, `replace`, `rename`).
pub const CAP_IF_EXISTS: &str = "if_exists";
/// Stream capability: node supports `lock` (ordered exclusive move locks in the node's state dir).
pub const CAP_LOCK: &str = "lock";
/// Stream capability: node supports safe `move` (`delete` with `dry_run`, `remove_root`,
/// `expect_hashes`, `expect_root_hash`, `forbid_file_id`, stored-file hash verification in
/// `unpack`, and `file_id` reporting).
pub const CAP_MOVE: &str = "move";
/// Stream capability: node supports `probe_write` / `probe_read` directory distinctness probes.
pub const CAP_PROBE: &str = "probe";
/// Stream capability: node supports recoverable same-entry case/normalization `rename`.
pub const CAP_RENAME: &str = "rename";
/// Stream capability advertised in the opening greeting when this node supports `op: "relay"`.
pub const CAP_STREAM_RELAY: &str = "stream.relay";
/// Stream capability advertised in the opening greeting when this node supports `op: "tunnel"`.
pub const CAP_STREAM_TUNNEL: &str = "stream.tunnel";
/// Stream capability advertised in the opening greeting when this node supports relaying
/// `op: "tunnel"` for end-to-end encrypted sessions.
pub const CAP_STREAM_RELAY_TUNNEL: &str = "stream.relay.tunnel";

/// Capabilities advertised in this node's stream greeting line.
#[cfg(feature = "move-between-places")]
pub const STREAM_CAPABILITIES: [&str; 9] = [
    CAP_BLOCKS,
    CAP_IF_EXISTS,
    CAP_LOCK,
    CAP_MOVE,
    CAP_PROBE,
    CAP_RENAME,
    CAP_STREAM_RELAY,
    CAP_STREAM_TUNNEL,
    CAP_STREAM_RELAY_TUNNEL,
];
/// Capabilities advertised in this node's stream greeting line.
#[cfg(not(feature = "move-between-places"))]
pub const STREAM_CAPABILITIES: [&str; 6] = [
    CAP_BLOCKS,
    CAP_IF_EXISTS,
    CAP_RENAME,
    CAP_STREAM_RELAY,
    CAP_STREAM_TUNNEL,
    CAP_STREAM_RELAY_TUNNEL,
];

/// How often an operation at work on something long says so, where a reply line is awaited.
pub const HEARTBEAT: Duration = Duration::from_secs(10);

/// [`HEARTBEAT`] of a `patch`. It works on long after the last byte has arrived, and a
/// line that cannot be written is how it learns that nobody waits for it any more.
const PATCH_HEARTBEAT: Duration = Duration::from_secs(1);

/// [`HEARTBEAT`] of a `put` of a whole file. Released apps give up at the 61st of these lines, and
/// until now there was one every 10 seconds. There is one more now, with which a `put` asks whether
/// the file is still wanted. At 11 seconds that is no more in all than it was from the 100th second
/// on: 55 instead of 60 after the 10 minutes that those apps wait at most.
const PUT_HEARTBEAT: Duration = Duration::from_secs(11);

/// Maximum time a relayed stream waits between messages or data chunks from its downstream target.
pub const DEFAULT_RELAY_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// How many streamed bytes pass between live permission and device-revocation re-checks.
pub(crate) const RECHECK_INTERVAL_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum wall-clock time between live permission and device-revocation re-checks, so slow or
/// stalled streams also stop promptly after revocation.
pub(crate) const RECHECK_INTERVAL_TIME: Duration = Duration::from_secs(2);

/// Watchdog polling cadence while waiting on stalled stream I/O.
pub(crate) const RECHECK_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How long a stream that lost its grant may take to say so before its process ends anyway. One
/// whose reader has stopped reading never gets there.
pub const REVOCATION_REPLY_TIME: Duration = Duration::from_millis(750);

// So nothing outlives its grant by more than this, however stalled it is, besides the moment in
// which a refusal is confirmed.
const _: () = assert!(
    RECHECK_INTERVAL_TIME.as_millis()
        + RECHECK_POLL_INTERVAL.as_millis()
        + REVOCATION_REPLY_TIME.as_millis()
        <= 3_000
);

/// Monotonic sequence number for unique sibling probe/rename temp names.
static STREAM_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// The operations this node knows, as `unsupported` names them.
#[cfg(feature = "move-between-places")]
pub(crate) const OPS: [&str; 16] = [
    "manifest",
    "stat",
    "blocks",
    "get",
    "get_ranges",
    "put",
    "patch",
    "pack",
    "unpack",
    "delete",
    "probe_write",
    "probe_read",
    "rename",
    "lock",
    "relay",
    "tunnel",
];
/// The operations this node knows, as `unsupported` names them.
#[cfg(not(feature = "move-between-places"))]
pub(crate) const OPS: [&str; 13] = [
    "manifest",
    "stat",
    "blocks",
    "get",
    "get_ranges",
    "put",
    "patch",
    "pack",
    "unpack",
    "delete",
    "rename",
    "relay",
    "tunnel",
];

/// The longest header read. A header carries the names a `pack` or `delete` acts on, which a
/// transfer sends in batches well below this; anything longer is a client gone wrong.
pub const LONGEST_HEADER: usize = 64 * 1024 * 1024;

/// The most values a header holds, the names of fields among them. Each takes far more memory than
/// its text, up to some hundred bytes for two characters. A header with [`MAX_BLOCKS`] ranges has
/// three for each, and an `unpack` of the 20,000 entries that a transfer sends at once eleven.
const MOST_VALUES: usize = 4 * MAX_BLOCKS as usize;

/// How much output is gathered before it is written: a file's bytes go out in large writes, and
/// a listing's lines are not written one by one.
pub(crate) const OUTPUT_BUFFER: usize = 64 * 1024;

/// How much of the input an operation reads past what it took before it stops: the padding a tar
/// writer adds after an archive is a few blocks, and a sender that goes on past this has its pipe
/// closed on it rather than being read forever.
const MOST_TRAILING: u64 = 1024 * 1024;

/// How many chunks of input wait for an operation that reads it on its own thread.
pub(crate) const QUEUED_CHUNKS: usize = 4;

fn greeting() -> Value {
    json!({
        "protocol": STREAM_PROTOCOL,
        "capabilities": STREAM_CAPABILITIES,
    })
}

/// The node a stream is served for: where its files are, and the name its errors and audit lines
/// carry.
#[derive(Clone, Debug)]
pub struct Host {
    paths: Paths,
    name: String,
    node: Option<legion_core::Node>,
    #[cfg(debug_assertions)]
    pub(crate) relay_startup_timeout: Option<Duration>,
}

impl Host {
    /// A host over these directories, called `name`.
    pub fn new(paths: Paths, name: impl Into<String>) -> Host {
        Host {
            paths,
            name: name.into(),
            node: None,
            #[cfg(debug_assertions)]
            relay_startup_timeout: None,
        }
    }

    /// Keep process startup independent of the short inactivity timer in relay tests.
    #[cfg(debug_assertions)]
    pub fn with_relay_startup_timeout(mut self, timeout: Duration) -> Self {
        self.relay_startup_timeout = Some(timeout);
        self
    }

    /// Attaches the running [`legion_core::Node`] so stream operations that rewrite favourites
    /// (such as case-only `rename`) can push the updated `favorites.toml` to the fleet.
    pub fn with_node(mut self, node: legion_core::Node) -> Host {
        self.node = Some(node);
        self
    }

    /// The node's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The node's directory layout.
    pub(crate) fn paths(&self) -> &Paths {
        &self.paths
    }

    pub(crate) fn node(&self) -> Option<&legion_core::Node> {
        self.node.as_ref()
    }
}

/// The header: what to do, and optionally whom to do it as.
#[derive(Debug, Deserialize)]
pub(crate) struct Header {
    #[serde(rename = "as", default)]
    pub(crate) as_principal: Option<String>,
    #[serde(flatten)]
    pub(crate) op: Op,
}

/// One operation, as its header names it.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub(crate) enum Op {
    Manifest {
        root: String,
        #[serde(default)]
        checksum: bool,
        #[serde(default)]
        exclude: Vec<String>,
    },
    /// Here, and wherever else it is beside a `path`, `name` is a file of the tree `path`, see [`At`].
    Stat {
        path: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        checksum: bool,
        #[serde(default)]
        if_size: Option<u64>,
        #[serde(default)]
        if_hash: Option<String>,
        /// Also say what `blocks` would of a file that is hashed, which saves reading the file once
        /// more for it. The block length is the one for the file's own size, and a file whose hash
        /// is `if_hash` has nothing to compare.
        #[serde(default)]
        blocks: bool,
    },
    /// The hash of every `block` bytes of a regular file, or of its first `length` bytes.
    Blocks {
        path: String,
        #[serde(default)]
        name: Option<String>,
        block: u64,
        #[serde(default)]
        length: Option<u64>,
    },
    Get {
        path: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        offset: u64,
        #[serde(default)]
        length: Option<u64>,
        #[serde(default)]
        keep_open: bool,
    },
    /// Sends each `[offset, length]` of `ranges`, one after the other.
    #[serde(rename = "get_ranges")]
    GetRanges {
        path: String,
        #[serde(default)]
        name: Option<String>,
        ranges: Vec<ByteRange>,
    },
    /// A sender's `offset` is not read: what is on disk decides where it starts. `mtime`, the
    /// source's modification time, is given to the file once it is in place, so a tree that holds
    /// it later finds it unchanged.
    Put {
        path: String,
        #[serde(default)]
        name: Option<String>,
        size: u64,
        hash: String,
        #[serde(default)]
        mode: Option<u32>,
        #[serde(default)]
        mtime: Option<Timestamp>,
        #[serde(default)]
        if_exists: IfExists,
    },
    /// A `put` to which only what each `[offset, length]` of `ranges` holds from the starting
    /// offset on is sent, while the rest is taken from the file being replaced. The result is
    /// verified and put in place like any other.
    Patch {
        path: String,
        #[serde(default)]
        name: Option<String>,
        size: u64,
        hash: String,
        ranges: Vec<ByteRange>,
        #[serde(default)]
        mode: Option<u32>,
        #[serde(default)]
        mtime: Option<Timestamp>,
        #[serde(default)]
        if_exists: IfExists,
    },
    Pack {
        root: String,
        names: Vec<String>,
    },
    /// `names` are the entries planned for this archive; anything else in it is refused, so a
    /// source can only deliver what the destination agreed to take.
    /// `entries` are what the destination agreed to take, as the source listed them; the
    /// archive must carry each of them once, as listed, and nothing else.
    Unpack {
        root: String,
        entries: Vec<Planned>,
        #[serde(default)]
        if_exists: IfExists,
    },
    Delete {
        root: String,
        #[serde(default)]
        names: Vec<String>,
        /// Check permissions and protected-tree rules without removing anything.
        #[serde(default)]
        dry_run: bool,
        /// Also remove `root` itself (a file, symlink, or now-empty directory) after `names`.
        #[serde(default)]
        remove_root: bool,
        /// When present, unlink a named regular file only if its current BLAKE3 hash still matches.
        #[serde(default)]
        expect_hashes: HashMap<String, Hash>,
        /// When present with `remove_root`, unlink `root` only if its current BLAKE3 hash matches.
        #[serde(default)]
        expect_root_hash: Option<Hash>,
        /// When present with `remove_root`, refuse to unlink `root` if its current `(dev, ino)`
        /// matches this destination file identity.
        #[serde(default)]
        forbid_file_id: Option<(u64, u64)>,
        /// Move-lock token acquired via `op: "lock"` on this node. When present, `delete` pins
        /// this lock for the duration of the request and verifies immediately before unlinking
        /// each file (after hashing) that this lock is still live and covers the path.
        #[serde(default)]
        lock_id: Option<String>,
    },
    /// Relays an inner stream operation header (`request`) to another fleet machine (`on`),
    /// authorising the caller on this node and forwarding the resolved principal to the target.
    Relay {
        on: String,
        request: Value,
        #[serde(default)]
        hops: u32,
    },
    /// Connects strictly to this node's own SSH server (`127.0.0.1` first, then this node's own
    /// advertised addresses), writes `{"tunnel":true}\n`, and copies raw bytes bidirectionally so
    /// a remote controller can run an end-to-end encrypted SSH session through a relay.
    Tunnel,
    /// Create or remove a uniquely named empty marker file in a directory to prove whether two
    /// move endpoints refer to distinct directories (even across fleet aliases or network shares).
    #[serde(rename = "probe_write")]
    ProbeWrite {
        action: ProbeWriteAction,
        dir: String,
        #[serde(default)]
        marker: Option<String>,
        /// When `true` with `action = "create"`, walk up to the nearest existing ancestor
        /// directory of `dir` when `dir` itself does not exist yet.
        #[serde(default)]
        nearest_ancestor: bool,
        /// When `true` with `action = "create"`, keep the stream open after replying, hold an
        /// ownership flock under `<state_dir>/xfer/temps/`, and delete the marker automatically
        /// when the caller closes stdin, sends `"remove"`, or times out.
        #[serde(default)]
        hold: bool,
    },
    /// Check whether a probe marker file appears in `dir` or any of its named subdirectories.
    #[serde(rename = "probe_read")]
    ProbeRead {
        dir: String,
        marker: String,
        #[serde(default)]
        subdirs: Vec<String>,
    },
    /// Rename an entry on this node ONLY when `from` and `to` already refer to the exact same file
    /// or directory in the same parent directory (case-only or Unicode-normalization rename).
    Rename {
        from: String,
        to: String,
    },
    /// Acquire exclusive per-path move locks in the node's state directory in sorted path order,
    /// inspect every locked path the caller may read, reply with [`LockReady`], and hold the locks
    /// for a short renewable lease until released or expired.
    Lock {
        paths: Vec<String>,
        /// Optional lease duration in milliseconds (clamped to `[50, MOVE_LOCK_DEFAULT_LEASE]`).
        #[serde(default)]
        lease_ms: Option<u64>,
        /// Optional transfer job id owning this lock, disclosed on busy errors only to callers
        /// allowed to see that job.
        #[serde(default)]
        job_id: Option<String>,
    },
}

/// Action for [`Op::ProbeWrite`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProbeWriteAction {
    Create,
    Remove,
    /// Probe the directory's exact case-sensitivity and Unicode-normalization behavior (falling
    /// back to an ephemeral unique probe file when read-only inspection is inconclusive).
    Behavior,
}

impl Op {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Op::Manifest { .. } => "manifest",
            Op::Stat { .. } => "stat",
            Op::Blocks { .. } => "blocks",
            Op::Get { .. } => "get",
            Op::GetRanges { .. } => "get_ranges",
            Op::Put { .. } => "put",
            Op::Patch { .. } => "patch",
            Op::Pack { .. } => "pack",
            Op::Unpack { .. } => "unpack",
            Op::Delete { .. } => "delete",
            Op::Relay { .. } => "relay",
            Op::Tunnel => "tunnel",
            Op::ProbeWrite { .. } => "probe_write",
            Op::ProbeRead { .. } => "probe_read",
            Op::Rename { .. } => "rename",
            Op::Lock { .. } => "lock",
        }
    }

    /// The file tool whose permission the operation needs: what it amounts to on this node.
    pub(crate) fn authorised_as(&self) -> (&'static str, Effect) {
        op_tool(self.name()).unwrap_or(("fs.write", Effect::Write))
    }

    /// What else the operation needs besides [`Self::authorised_as`].
    pub(crate) fn also_needs(&self) -> Option<(&'static str, Effect)> {
        op_also_needs(self.name())
    }
}

/// What else an operation needs besides what [`op_tool`] says. A `patch` tells its sender whether
/// the file it replaces holds what they claim, so the right to write is not enough for it.
pub(crate) fn op_also_needs(op: &str) -> Option<(&'static str, Effect)> {
    (op == "patch").then_some(("fs.read", Effect::Read))
}

/// Maps a stream header's `op` name to the file tool and effect it corresponds to.
pub(crate) fn op_tool(op: &str) -> Option<(&'static str, Effect)> {
    match op {
        "manifest" | "stat" | "blocks" | "get" | "get_ranges" | "pack" | "probe_read" => {
            Some(("fs.read", Effect::Read))
        }
        "put" | "patch" | "unpack" | "probe_write" | "lock" => Some(("fs.write", Effect::Write)),
        "rename" => Some(("fs.move", Effect::Write)),
        "delete" => Some(("fs.remove", Effect::Destroy)),
        _ => None,
    }
}

/// One entry an `unpack` agrees to take: its name and kind, a file's size and, with `checksum`,
/// its hash, a link's target.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Planned {
    pub path: String,
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<Hash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// What `stat` says about a path.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct StatReply {
    /// `file`, `dir`, `symlink` (one that leads nowhere), `other` or `missing`, after following a
    /// last part that is a symbolic link.
    pub kind: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<Hash>,
    /// A file's modification time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<Timestamp>,
    /// The length of a partial file a `put` left beside it, which the next one continues from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<u64>,
    /// For a directory, or a path that does not exist yet, whether the file system it is or
    /// would be on ignores letter case, so two names that differ only in case are one there.
    /// Absent when that cannot be told without writing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_insensitive: Option<bool>,
    /// Whether the file system folds canonically equivalent Unicode forms (NFC vs NFD) into one
    /// entry. Absent when that cannot be told without writing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unicode_normalizing: Option<bool>,
    /// Case-folding behavior of `path`'s parent directory (where `path`'s own entry name lives),
    /// never inspecting inside `path` itself. Absent when inconclusive without writing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_case_insensitive: Option<bool>,
    /// Unicode-normalization behavior of `path`'s parent directory (where `path`'s own entry name
    /// lives), never inspecting inside `path` itself. Absent when inconclusive without writing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_unicode_normalizing: Option<bool>,
    /// The resolved filesystem path on this node (with `~` and symlinks resolved on existing
    /// ancestors), used to detect moving a file onto itself or a tree into its own subtree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    /// Filesystem identity `(dev, ino, nlink)` of `path` when it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<FileIdentity>,
    /// Filesystem identity of `path`'s parent directory when it exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<FileIdentity>,
    /// Filesystem identities of existing ancestor directories of `path` (for subtree detection).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestor_ids: Vec<FileIdentity>,
    /// Whether the path as given (before following the final link) is a symbolic link.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_symlink: bool,
    /// With `blocks`, the file's blocks as [`BlocksReply::hashes`] has them, when it was hashed
    /// and has another hash than the request named, and how long each of them is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<u64>,
}

/// The line that ends a `manifest`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ManifestDone {
    pub done: bool,
    pub entries: u64,
    #[serde(default)]
    pub skipped: Vec<SkippedEntry>,
    /// How many entries could not be read, when `skipped` names only the first of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_total: Option<u64>,
}

/// The line that answers `blocks`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BlocksReply {
    /// The whole file's, however much of it was hashed.
    pub size: u64,
    pub mtime: Timestamp,
    /// The block length asked for.
    pub block: u64,
    /// What BLAKE3 makes of each block in order ([`FileBlocks::hashes`]).
    pub hashes: String,
}

/// The line that answers a `get` before its bytes.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct GetReady {
    pub size: u64,
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub length: u64,
    #[serde(default)]
    pub mtime: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_open: Option<bool>,
}

/// The line that answers a `put` before its bytes: where the sender is to start.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PutReady {
    pub offset: u64,
}

/// The line that ends a `put` that verified and renamed the file.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PutDone {
    pub ok: bool,
    pub size: u64,
    pub hash: Hash,
    /// Actual path written on this node (populated when `if_exists = "rename"` chooses a numbered
    /// name, or in general when a file is placed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `true` when `if_exists = "skip"` left an existing file untouched.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
    /// Filesystem identity `(dev, ino, nlink)` of the placed file after commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<FileIdentity>,
    /// Modification time of the placed file after commit (after `set_times`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<Timestamp>,
}

/// The line that answers a `pack` before its archive: the names it left out, and why.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct PackReady {
    pub ready: bool,
    #[serde(default)]
    pub skipped: Vec<SkippedEntry>,
}

/// The line that answers an `unpack` before it reads.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct UnpackReady {
    pub ready: bool,
}

/// The line that ends an `unpack`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct UnpackDone {
    pub ok: bool,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub bytes: u64,
    #[serde(default)]
    pub files_skipped: u64,
    #[serde(default)]
    pub skipped: Vec<SkippedEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub renamed: Vec<RenamedEntry>,
    /// Regular files unpacked and verified in this round (by their planned relative path).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_files: Vec<String>,
    /// Symlinks unpacked in this round (by their planned relative path).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_symlinks: Vec<String>,
    /// Post-commit metadata of each verified regular file placed in this round, keyed by its
    /// planned relative path.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub placed_meta: BTreeMap<String, PlacedFileMeta>,
    /// Entries of the archive whose names differ only in letter case.
    #[serde(default)]
    pub case_collisions: Vec<CaseCollision>,
}

/// The line that ends a `delete`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct DeleteDone {
    pub removed: u64,
    #[serde(default)]
    pub skipped: Vec<SkippedEntry>,
}

/// Serialized three-valued filesystem locality reported by `probe_write` and `probe_read`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub(crate) enum ProbeFsLocality {
    Local,
    Network(String),
    Unknown(String),
}

impl From<legion_os::fs_kind::FsLocality> for ProbeFsLocality {
    fn from(value: legion_os::fs_kind::FsLocality) -> Self {
        match value {
            legion_os::fs_kind::FsLocality::Local => Self::Local,
            legion_os::fs_kind::FsLocality::Network(name) => Self::Network(name),
            legion_os::fs_kind::FsLocality::Unknown(reason) => Self::Unknown(reason),
        }
    }
}

/// The line that answers a `probe_write` or `probe_read`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ProbeReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    #[serde(default)]
    pub exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_insensitive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unicode_normalizing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_fs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_locality: Option<ProbeFsLocality>,
}

impl ProbeReply {
    /// Returns the effective three-valued filesystem locality reported by this probe reply.
    ///
    /// Errs toward [`ProbeFsLocality::Unknown`] when neither `fs_locality` nor `network_fs` was
    /// supplied so an unverified or older peer can never be mistaken for provably local.
    pub(crate) fn effective_locality(&self) -> ProbeFsLocality {
        if let Some(ref net) = self.network_fs {
            return ProbeFsLocality::Network(net.clone());
        }
        match self.fs_locality {
            Some(ref loc) => loc.clone(),
            None => ProbeFsLocality::Unknown("peer did not report filesystem locality".to_owned()),
        }
    }
}

/// Confirmation reply sent by a held `probe_write` (`hold: true`) when the caller sends
/// `"confirm\n"` after completing its `probe_read`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ProbeConfirm {
    pub held: bool,
}

/// The line that answers a same-node `rename`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct RenameDone {
    pub ok: bool,
}

/// Live metadata observed for one path while holding its exclusive move lock.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct LockEntry {
    pub path: String,
    pub exists: bool,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<FileIdentity>,
    #[serde(default)]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
}

/// The line that answers a `lock` once all requested paths are locked exclusively.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct LockReady {
    pub locked: bool,
    #[serde(default)]
    pub lock_id: String,
    #[serde(default)]
    pub lease_ms: u64,
    #[serde(default)]
    pub entries: Vec<LockEntry>,
}

/// Reply line written on a `lock` stream for each `"renew\n"` (or when a lease expires unpinned).
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct LockRenewReply {
    /// `"held"` while the lock remains live; `"lost"` once expired or dropped.
    pub status: String,
}

/// How an operation failed: in time to say so on stdout, or after its raw bytes had started.
#[derive(Debug)]
enum Failure {
    Reply(ErrorBody),
    Raw(ErrorBody),
}

impl From<ErrorBody> for Failure {
    fn from(error: ErrorBody) -> Self {
        Failure::Reply(error)
    }
}

/// Tuning options for [`serve_with_options`].
#[derive(Clone, Debug)]
pub struct StreamServeOptions {
    /// Coalescing window for successful `keep_open` `get` audit records.
    pub audit_coalesce_window: Duration,
    /// Server-side idle timeout for a `keep_open` stream waiting between requests.
    pub keep_open_idle_timeout: Duration,
    /// Byte interval between live policy/path re-checks during a streaming `get`.
    pub recheck_bytes: u64,
    /// Time interval between live policy/path re-checks during a streaming `get`.
    pub recheck_interval: Duration,
    /// Optional paired device id checked live during streaming so revoking the device stops an
    /// in-flight transfer promptly.
    pub pairing_id: Option<String>,
    /// Optional cancellation token triggered by the mid-stream auth watchdog when policy or device
    /// access is revoked while output is stalled.
    pub abort_on_revoke: Option<CancellationToken>,
    /// How often that watchdog looks whether a re-check is due.
    pub watchdog_poll: Duration,
    /// Optional shutdown signal (such as SIGTERM/SIGINT) that flushes pending audit records and
    /// ends a `keep_open` session cleanly.
    pub shutdown: Option<CancellationToken>,
    /// Optional signal cancelled when the upstream client closes its read side before the stream
    /// ends, allowing relayed streams blocked on a stuck target to tear down promptly, and a `put`
    /// that has all it needs to leave the old file alone.
    pub client_gone: Option<CancellationToken>,
    /// Maximum time a relayed stream waits between messages or data chunks from its downstream
    /// target before failing both sides with `timeout`.
    pub downstream_read_timeout: Duration,
    /// How long that target may say that it is busy, and do nothing else, before it is given up on.
    pub most_busy: Duration,
    /// Optional fleet session pool reused when serving `op: "relay"` requests. When absent,
    /// relayed requests construct a short-lived fleet handle over `host.paths()`.
    pub fleet: Option<crate::Fleet>,
    /// Optional Tokio runtime handle used when relaying streams from a blocking thread.
    pub runtime: Option<tokio::runtime::Handle>,
    /// Who the stream comes from, when it comes over the mesh. Nothing looks at it yet.
    pub peer: Option<CallPeer>,
}

impl Default for StreamServeOptions {
    fn default() -> Self {
        Self {
            audit_coalesce_window: GET_AUDIT_COALESCE_WINDOW,
            keep_open_idle_timeout: KEEP_OPEN_IDLE_TIMEOUT,
            recheck_bytes: GET_RECHECK_BYTES,
            recheck_interval: GET_RECHECK_INTERVAL,
            pairing_id: None,
            abort_on_revoke: None,
            watchdog_poll: RECHECK_POLL_INTERVAL,
            shutdown: None,
            client_gone: None,
            downstream_read_timeout: DEFAULT_RELAY_READ_TIMEOUT,
            most_busy: crate::transfer::MOST_BUSY,
            fleet: None,
            runtime: None,
            peer: None,
        }
    }
}

/// Serves one operation: reads its header from `input`, checks it, runs it, writes its replies to
/// `output` and its line to the audit log.
///
/// `pinned` is the principal a door fixed (`legion stream --as`, a forced ssh key, or the caller
/// of a transfer this node runs); a header's `as` is then honoured only when that principal's role
/// delegates. The error says why the operation failed, for stderr and the exit code; when it could
/// still be said on `output`, it already has been.
pub fn serve<R: Read + Send + 'static, W: Write>(
    host: &Host,
    pinned: Option<&str>,
    input: R,
    output: W,
) -> Result<(), ErrorBody> {
    serve_with_cancel(host, pinned, Door::Stream, None, None, None, input, output)
}

/// Like [`serve`], allowing the caller to specify the audit [`Door`] (for example [`Door::Ssh`]
/// when served behind `legion gate`), optional paired `device` name, and optional `pairing_id`
/// (checked live during streaming so revoking a device stops an in-flight transfer promptly).
pub fn serve_with_door<R: Read + Send + 'static, W: Write>(
    host: &Host,
    pinned: Option<&str>,
    door: Door,
    device: Option<&str>,
    pairing_id: Option<&str>,
    input: R,
    output: W,
) -> Result<(), ErrorBody> {
    serve_with_cancel(host, pinned, door, device, pairing_id, None, input, output)
}

/// Like [`serve_with_door`], accepting an optional [`CancellationToken`] that is cancelled by the
/// mid-stream auth watchdog if policy or device access is revoked while output is stalled.
#[allow(clippy::too_many_arguments)]
pub fn serve_with_cancel<R: Read + Send + 'static, W: Write>(
    host: &Host,
    pinned: Option<&str>,
    door: Door,
    device: Option<&str>,
    pairing_id: Option<&str>,
    abort_on_revoke: Option<CancellationToken>,
    input: R,
    output: W,
) -> Result<(), ErrorBody> {
    let options = StreamServeOptions {
        pairing_id: pairing_id.map(str::to_owned),
        abort_on_revoke,
        ..StreamServeOptions::default()
    };
    serve_with_options(host, pinned, door, device, options, input, output)
}

/// Like [`serve_with_door`], with injectable timers and shutdown signaling for `keep_open`
/// streams (periodic idle audit flush, server-side idle session close, and mid-stream policy
/// re-checks).
pub fn serve_with_options<R: Read + Send + 'static, W: Write>(
    host: &Host,
    pinned: Option<&str>,
    door: Door,
    device: Option<&str>,
    options: StreamServeOptions,
    input: R,
    output: W,
) -> Result<(), ErrorBody> {
    let started = Instant::now();
    let mut reader = BufReader::with_capacity(OUTPUT_BUFFER, input);
    let mut output = BufWriter::with_capacity(OUTPUT_BUFFER, output);
    // Said before anything else, refusals included, so a reader can tell this node's replies
    // and advertised capabilities from those of an older node.
    let _ = line(&mut output, &greeting()).and_then(|()| flush_retry(&mut output));
    let (header, recorded) = match read_header(&mut reader) {
        Ok(read) => read,
        Err(error) => {
            let error = error.with_machine(host.name.clone());
            let _ = reply_error(&mut output, &error);
            return Err(error);
        }
    };
    if let Op::Relay { on, request, hops } = header.op {
        if on == host.name {
            let (inner_op, _) = match crate::stream_relay::validate_relay_header(host, &on, request)
            {
                Ok(parsed) => parsed,
                Err(error) => {
                    let _ = reply_error(&mut output, &error);
                    record(
                        host,
                        pinned.map(str::to_owned),
                        door,
                        device,
                        "stream.relay",
                        recorded,
                        started,
                        &Err(error.clone()),
                    );
                    return Err(error);
                }
            };
            let local_header = Header {
                as_principal: header.as_principal,
                op: inner_op,
            };
            if matches!(local_header.op, Op::Tunnel) {
                let error = ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "Cannot relay a stream tunnel to {} itself; connect to {} directly over SSH instead.",
                        host.name(),
                        host.name()
                    ),
                )
                .with_hint("Use a relayed stream tunnel only when reaching another fleet machine.")
                .with_details(json!({ "reason": "tunnel_self" }))
                .with_machine(host.name());
                let _ = reply_error(&mut output, &error);
                record(
                    host,
                    pinned.map(str::to_owned),
                    door,
                    device,
                    "stream.tunnel",
                    recorded,
                    started,
                    &Err(error.clone()),
                );
                return Err(error);
            }
            if matches!(
                local_header.op,
                Op::Get {
                    keep_open: true,
                    ..
                }
            ) {
                let (tx, rx) = mpsc::sync_channel::<Result<Option<(Header, Value)>, ErrorBody>>(1);
                std::thread::spawn(move || {
                    loop {
                        let next = read_next_header(&mut reader);
                        let stop = matches!(next, Ok(None) | Err(_));
                        if tx.send(next).is_err() || stop {
                            break;
                        }
                    }
                });
                return serve_keep_open_gets_with_source(
                    host,
                    pinned,
                    door,
                    device,
                    &options,
                    local_header,
                    recorded,
                    output,
                    |bucket| {
                        let raw =
                            poll_next_header_channel(host, door, device, &options, bucket, &rx);
                        crate::stream_relay::unwrap_local_relay_next(host, raw)
                    },
                );
            }
            let mut input = Some(reader);
            return serve_single_op(
                host,
                pinned,
                door,
                device,
                &options,
                local_header,
                recorded,
                started,
                &mut input,
                &mut output,
            );
        }
        return crate::stream_relay::serve_relay_remote_spawned(
            host,
            pinned,
            door,
            device,
            &options,
            header.as_principal,
            on,
            request,
            hops,
            recorded,
            started,
            reader,
            output,
        );
    }
    if matches!(header.op, Op::Tunnel) {
        return crate::stream_tunnel::serve_tunnel(
            host,
            pinned,
            door,
            device,
            &options,
            header.as_principal,
            recorded,
            started,
            reader,
            output,
        );
    }
    if matches!(
        header.op,
        Op::Get {
            keep_open: true,
            ..
        }
    ) {
        // Read subsequent headers on a dedicated thread so the main loop can wake up to flush
        // coalesced audit buckets, enforce the idle timeout, or respond to shutdown while stdin
        // stays open.
        let (tx, rx) = mpsc::sync_channel::<Result<Option<(Header, Value)>, ErrorBody>>(1);
        std::thread::spawn(move || {
            loop {
                let next = read_next_header(&mut reader);
                let stop = matches!(next, Ok(None) | Err(_));
                if tx.send(next).is_err() || stop {
                    break;
                }
            }
        });
        return serve_keep_open_gets_with_source(
            host,
            pinned,
            door,
            device,
            &options,
            header,
            recorded,
            output,
            |bucket| poll_next_header_channel(host, door, device, &options, bucket, &rx),
        );
    }
    let mut input = Some(reader);
    serve_single_op(
        host,
        pinned,
        door,
        device,
        &options,
        header,
        recorded,
        started,
        &mut input,
        &mut output,
    )
}

fn poll_next_header_channel(
    host: &Host,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    bucket: &mut Option<GetAuditBucket>,
    rx: &Receiver<Result<Option<(Header, Value)>, ErrorBody>>,
) -> NextHeader {
    let idle_since = Instant::now();
    loop {
        if options
            .shutdown
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
            || options
                .abort_on_revoke
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            || options
                .client_gone
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            return NextHeader::IdleExit;
        }
        if let Some(pending) = bucket.as_ref()
            && pending.started.elapsed() >= options.audit_coalesce_window
            && let Some(finished) = bucket.take()
        {
            finished.flush(host, door, device);
        }
        let elapsed_idle = idle_since.elapsed();
        if elapsed_idle >= options.keep_open_idle_timeout {
            return NextHeader::IdleExit;
        }
        let until_idle = options.keep_open_idle_timeout.saturating_sub(elapsed_idle);
        let until_flush = bucket
            .as_ref()
            .map(|b| {
                options
                    .audit_coalesce_window
                    .saturating_sub(b.started.elapsed())
            })
            .unwrap_or(until_idle);
        let mut wait = until_idle.min(until_flush);
        if options.shutdown.is_some()
            || options.abort_on_revoke.is_some()
            || options.client_gone.is_some()
        {
            wait = wait.min(Duration::from_millis(50));
        }
        match rx.recv_timeout(wait) {
            Ok(Ok(Some(pair))) => return NextHeader::Header(pair),
            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
                return NextHeader::Eof;
            }
            Ok(Err(err)) => return NextHeader::Error(err),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_single_op<R: Read + Send + 'static, W: Write>(
    host: &Host,
    pinned: Option<&str>,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    header: Header,
    recorded: Value,
    started: Instant,
    input: &mut Option<BufReader<R>>,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let tool = format!("stream.{}", header.op.name());
    let config = Arc::new(ConfigStore::new(host.paths.config_dir()));
    let (principal, result) = match authorise(
        host,
        &config,
        pinned,
        options.pairing_id.as_deref(),
        &header,
    ) {
        Ok(grant) => {
            let principal = grant.principal().to_owned();
            (
                Some(principal),
                run(
                    host,
                    &config,
                    pinned,
                    header.as_principal.as_deref(),
                    &grant,
                    options,
                    header.op,
                    input,
                    output,
                ),
            )
        }
        Err((principal, error)) => (principal, Err(Failure::Reply(error))),
    };
    let result = match result {
        Ok(()) => flush_retry(output).map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("The reader of the stream went away: {error}."),
            )
        }),
        Err(Failure::Reply(error)) => {
            let error = machine(error, host);
            let _ = reply_error(output, &error);
            Err(error)
        }
        Err(Failure::Raw(error)) => Err(machine(error, host)),
    };
    record(
        host, principal, door, device, &tool, recorded, started, &result,
    );
    result
}

/// Coalescing window for persistent `keep_open` `get` audit records on one stream pipe: at most
/// one audit line per `(principal, path)` per minute, summarizing request count and total bytes.
const GET_AUDIT_COALESCE_WINDOW: Duration = Duration::from_secs(60);

/// Maximum time a persistent `keep_open` `legion stream` process waits idle between requests
/// before flushing any pending audit bucket and exiting cleanly.
const KEEP_OPEN_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Byte interval between mid-stream policy/path re-checks during a `get`.
const GET_RECHECK_BYTES: u64 = 2 * 1024 * 1024;

/// Time interval between mid-stream policy/path re-checks during a `get`.
const GET_RECHECK_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) enum NextHeader {
    Header((Header, Value)),
    Eof,
    IdleExit,
    Error(ErrorBody),
}

pub(crate) struct GetAuditBucket {
    pub(crate) target: String,
    pub(crate) principal: String,
    pub(crate) path: String,
    pub(crate) requests: u64,
    pub(crate) bytes: u64,
    pub(crate) started: Instant,
}

impl GetAuditBucket {
    pub(crate) fn flush(self, host: &Host, door: Door, device: Option<&str>) {
        let args = json!({
            "op": "get",
            "path": self.path,
            "requests": self.requests,
            "bytes_served": self.bytes,
        });
        record_for_target(
            host,
            &self.target,
            Some(self.principal),
            door,
            device,
            "stream.get",
            args,
            self.started,
            &Ok(()),
        );
    }
}

/// Serves a persistent sequence of `get` operations over one `legion stream` pipe (`keep_open:
/// true`). Each request re-authorises live `policy.toml` and `Grant::check_path`, re-checks
/// permission periodically during long reads, emits `GetReady` with `keep_open: true`, streams
/// exact `length` bytes, and terminates each frame with `{"done": true}\n`. Successful range reads
/// for the same `(principal, path)` coalesce into at most one `stream.get` audit record per
/// coalescing window, flushing on timer expiry, revocation, bucket switch, idle close, EOF, or
/// shutdown.
#[allow(clippy::too_many_arguments)]
fn serve_keep_open_gets_with_source<W: Write>(
    host: &Host,
    pinned: Option<&str>,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    first_header: Header,
    first_recorded: Value,
    mut output: BufWriter<W>,
    mut next_header: impl FnMut(&mut Option<GetAuditBucket>) -> NextHeader,
) -> Result<(), ErrorBody> {
    let config = Arc::new(ConfigStore::new(host.paths.config_dir()));
    let watchdog =
        RevokeWatchdog::start_reusable(options.abort_on_revoke.clone(), options.watchdog_poll);
    let mut bucket: Option<GetAuditBucket> = None;
    let mut current = Some((first_header, first_recorded));

    loop {
        let (header, recorded) = match current.take() {
            Some(pair) => pair,
            None => match next_header(&mut bucket) {
                NextHeader::Header(pair) => pair,
                NextHeader::Eof | NextHeader::IdleExit => break,
                NextHeader::Error(error) => {
                    if let Some(pending) = bucket.take() {
                        pending.flush(host, door, device);
                    }
                    let error = error.with_machine(host.name.clone());
                    let _ = reply_error(&mut output, &error);
                    return Err(error);
                }
            },
        };

        let started = Instant::now();
        let Op::Get {
            path,
            offset,
            length,
            ..
        } = &header.op
        else {
            let err = ErrorBody::new(
                ErrorCode::InvalidArgs,
                "A persistent keep_open stream accepts only get operations.",
            )
            .with_machine(host.name.clone());
            let _ = reply_error(&mut output, &err);
            record(
                host,
                pinned.map(str::to_owned),
                door,
                device,
                &format!("stream.{}", header.op.name()),
                recorded,
                started,
                &Err(err.clone()),
            );
            continue;
        };

        let path = path.clone();
        let offset = *offset;
        let length = *length;

        let grant = match authorise(
            host,
            &config,
            pinned,
            options.pairing_id.as_deref(),
            &header,
        ) {
            Ok(grant) => grant,
            Err((principal, error)) => {
                if let Some(pending) = bucket.take() {
                    pending.flush(host, door, device);
                }
                let error = machine(error, host);
                let _ = reply_error(&mut output, &error);
                record(
                    host,
                    principal,
                    door,
                    device,
                    "stream.get",
                    recorded,
                    started,
                    &Err(error),
                );
                continue;
            }
        };
        let principal = grant.principal().to_owned();

        match get_range_framed(
            host,
            &config,
            &ActsAs::new(pinned, header.as_principal.as_deref(), &principal),
            &grant,
            options,
            At {
                path: &path,
                name: None,
            },
            Part::From(offset, length),
            true,
            Some(&watchdog),
            &mut output,
        ) {
            Ok(served_bytes) => {
                if let Err(err) = line(&mut output, &json!({ "done": true }))
                    .and_then(|()| flush_retry(&mut output))
                {
                    if let Some(pending) = bucket.take() {
                        pending.flush(host, door, device);
                    }
                    let err = machine(gone(&err), host);
                    record(
                        host,
                        Some(principal),
                        door,
                        device,
                        "stream.get",
                        recorded,
                        started,
                        &Err(err.clone()),
                    );
                    return Err(err);
                }
                let matches_existing = bucket
                    .as_ref()
                    .is_some_and(|b| b.principal == principal && b.path == path);
                if matches_existing {
                    if let Some(b) = bucket.as_mut() {
                        b.requests = b.requests.saturating_add(1);
                        b.bytes = b.bytes.saturating_add(served_bytes);
                        if b.started.elapsed() >= options.audit_coalesce_window
                            && let Some(finished) = bucket.take()
                        {
                            finished.flush(host, door, device);
                        }
                    }
                } else {
                    if let Some(prev) = bucket.take() {
                        prev.flush(host, door, device);
                    }
                    bucket = Some(GetAuditBucket {
                        target: host.name.clone(),
                        principal,
                        path,
                        requests: 1,
                        bytes: served_bytes,
                        started,
                    });
                }
            }
            Err(Failure::Reply(error)) => {
                if error.code == ErrorCode::Denied
                    && let Some(pending) = bucket.take()
                {
                    pending.flush(host, door, device);
                }
                let error = machine(error, host);
                if reply_error(&mut output, &error).is_err() {
                    if let Some(pending) = bucket.take() {
                        pending.flush(host, door, device);
                    }
                    return Err(error);
                }
                record(
                    host,
                    Some(principal),
                    door,
                    device,
                    "stream.get",
                    recorded,
                    started,
                    &Err(error),
                );
            }
            Err(Failure::Raw(error)) => {
                if let Some(pending) = bucket.take() {
                    pending.flush(host, door, device);
                }
                let error = machine(error, host);
                record(
                    host,
                    Some(principal),
                    door,
                    device,
                    "stream.get",
                    recorded,
                    started,
                    &Err(error.clone()),
                );
                return Err(error);
            }
        }
    }

    if let Some(pending) = bucket.take() {
        pending.flush(host, door, device);
    }
    let _ = output.flush();
    Ok(())
}

fn machine(error: ErrorBody, host: &Host) -> ErrorBody {
    machine_or(error, &host.name)
}

pub(crate) fn machine_or(error: ErrorBody, fallback: &str) -> ErrorBody {
    if error.machine.is_some() {
        error
    } else {
        error.with_machine(fallback.to_owned())
    }
}

/// Reads and parses a subsequent header line on a persistent stream, returning `Ok(None)` on clean
/// EOF.
pub(crate) fn read_next_header<R: BufRead>(
    input: &mut R,
) -> Result<Option<(Header, Value)>, ErrorBody> {
    let mut line = Vec::new();
    let read = input
        .by_ref()
        .take(LONGEST_HEADER as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("The stream's header could not be read: {error}."),
            )
        })?;
    if read == 0 {
        return Ok(None);
    }
    parse_header_bytes(line).map(Some)
}

/// Reads and parses the header line, returning it and the arguments the audit log records.
fn read_header<R: BufRead>(input: &mut R) -> Result<(Header, Value), ErrorBody> {
    let mut line = Vec::new();
    let read = input
        .by_ref()
        .take(LONGEST_HEADER as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("The stream's header could not be read: {error}."),
            )
        })?;
    if read == 0 {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "The stream ended before its header.",
        )
        .with_hint("Send one JSON object on the first line, such as {\"op\":\"stat\",\"path\":\"~/notes.txt\"}."));
    }
    parse_header_bytes(line)
}

/// Reads any JSON value as [`Value`] does, and stops at the first one past as many as are left.
struct Counted<'a> {
    left: &'a Cell<usize>,
}

impl Counted<'_> {
    fn count<E: serde::de::Error>(&self) -> Result<(), E> {
        let left = self.left.get().checked_sub(1);
        self.left
            .set(left.ok_or_else(|| E::custom("too many values"))?);
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for Counted<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        self.count()?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Counted<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(Counted { left: self.left })? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = serde_json::Map::new();
        while let Some(name) = map.next_key::<String>()? {
            self.count()?;
            fields.insert(name, map.next_value_seed(Counted { left: self.left })?);
        }
        Ok(Value::Object(fields))
    }
}

/// Reads the JSON of a header, refusing one of too many values where the first of them is.
fn header_value(line: &[u8]) -> Result<Value, ErrorBody> {
    let left = Cell::new(MOST_VALUES);
    let mut json = serde_json::Deserializer::from_slice(line);
    Counted { left: &left }
        .deserialize(&mut json)
        .and_then(|value| json.end().map(|()| value))
        .map_err(|error| {
            if error.is_data() {
                return ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("The stream's header has more than {MOST_VALUES} values."),
                )
                .with_hint("Send the names of a big tree in several operations.");
            }
            ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("The stream's header is not JSON: {error}."),
            )
        })
}

/// A header of `len` bytes as the audit log is given it: without whom it acts as, and with the
/// length of its `ranges` instead of them, which would push out the path and everything else the
/// line is there to say. The same goes for every list of a header that is too long for the log.
pub(crate) fn for_audit(header: &Value, len: usize) -> Value {
    let Value::Object(fields) = header else {
        return header.clone();
    };
    let kept = fields.iter().filter(|(name, _)| *name != "as");
    let kept = kept.map(|(name, value)| {
        let value = match value {
            Value::Object(_) if name == "request" => for_audit(value, len),
            Value::Array(items) if len > audit::LARGEST_ARGS || name == "ranges" => {
                json!(items.len())
            }
            _ => value.clone(),
        };
        (name.clone(), value)
    });
    Value::Object(kept.collect())
}

fn parse_header_bytes(line: Vec<u8>) -> Result<(Header, Value), ErrorBody> {
    if line.len() > LONGEST_HEADER {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("The stream's header is longer than {LONGEST_HEADER} bytes."),
        )
        .with_hint("Send the names of a big tree in several operations."));
    }
    let value = header_value(&line)?;
    let len = line.len();
    drop(line);
    let Value::Object(fields) = &value else {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "The stream's header is not a JSON object.",
        ));
    };
    match fields.get("protocol") {
        Some(Value::Number(number)) if number.as_u64() == Some(u64::from(STREAM_PROTOCOL)) => {}
        Some(Value::Number(number)) => {
            return Err(unsupported(format!(
                "The stream asks for stream protocol {number}, and this node speaks stream protocol {STREAM_PROTOCOL}."
            )));
        }
        _ => {
            return Err(unsupported(format!(
                "The stream's header names no protocol, and this node speaks stream protocol {STREAM_PROTOCOL}."
            )));
        }
    }
    match fields.get("op").and_then(Value::as_str) {
        Some("tunnel") => {
            crate::stream_tunnel::validate_tunnel_fields(fields)?;
        }
        Some(op) if OPS.contains(&op) => {}
        Some(op) => {
            return Err(unsupported(format!(
                "This node does not know the stream operation {op}; it knows {}.",
                OPS.join(", ")
            )));
        }
        None => {
            return Err(unsupported(format!(
                "The stream's header names no operation; this node knows {}.",
                OPS.join(", ")
            )));
        }
    }
    refuse_stray_ranges(fields)?;
    // Before the list is copied; what it says is checked against the file by whoever uses it.
    for place in RANGES_AT {
        if value
            .pointer(place)
            .and_then(Value::as_array)
            .is_some_and(|ranges| ranges.len() as u64 > MAX_BLOCKS)
        {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("The stream's header has more than {MAX_BLOCKS} ranges."),
            ));
        }
    }
    let recorded = for_audit(&value, len);
    let header: Header = serde_json::from_value(value).map_err(|error| {
        ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("The stream's header does not name an operation it can do: {error}."),
        )
        .with_hint("op is one of manifest, stat, blocks, get, get_ranges, put, patch, pack, unpack, delete, relay and tunnel.")
    })?;
    validate_op_enabled(&header.op)?;
    Ok((header, recorded))
}

/// Refuses `ranges` in an operation that has none. Ignoring them would send the whole file for a
/// few ranges of it, or take those for the whole file.
pub(crate) fn refuse_stray_ranges(
    fields: &serde_json::Map<String, Value>,
) -> Result<(), ErrorBody> {
    let op = fields.get("op").and_then(Value::as_str).unwrap_or_default();
    if matches!(op, "get_ranges" | "patch") || !fields.contains_key("ranges") {
        return Ok(());
    }
    Err(ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!("The stream operation {op} takes no ranges."),
    )
    .with_hint("Use get_ranges to read ranges of a file, and patch to send them."))
}

/// Where a header can have `ranges`.
const RANGES_AT: [&str; 2] = ["/ranges", "/request/ranges"];

/// Refuses stream operations or move-only `delete` options disabled in this build (when the
/// `move-between-places` feature is off), matching direct and relayed requests identically.
pub(crate) fn validate_op_enabled(op: &Op) -> Result<(), ErrorBody> {
    // The log of a pipe that stays open is kept by path.
    if let Op::Get {
        name: Some(_),
        keep_open: true,
        ..
    } = op
    {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "A persistent keep_open get takes no name.",
        ));
    }
    #[cfg(not(feature = "move-between-places"))]
    if let Op::Delete {
        dry_run,
        remove_root,
        expect_hashes,
        expect_root_hash,
        forbid_file_id,
        lock_id,
        ..
    } = op
        && (*dry_run
            || *remove_root
            || !expect_hashes.is_empty()
            || expect_root_hash.is_some()
            || forbid_file_id.is_some()
            || lock_id.is_some())
    {
        return Err(unsupported(
            "Moving between places is not enabled on this node; move-only delete options are unsupported."
                .to_owned(),
        ));
    }
    Ok(())
}

/// What a node answers a header it cannot serve: what it speaks instead.
pub(crate) fn unsupported(message: String) -> ErrorBody {
    ErrorBody::new(ErrorCode::Unsupported, message)
        .with_hint(
            "Update legion on whichever machine is older, so both speak the same stream protocol.",
        )
        .with_details(json!({"protocol": [STREAM_PROTOCOL], "ops": OPS}))
}

/// Decides whom the operation acts as and whether that principal may do it, as a tool call would
/// be decided. On failure, says whom it was recorded as.
fn authorise(
    host: &Host,
    config: &ConfigStore,
    pinned: Option<&str>,
    pairing_id: Option<&str>,
    header: &Header,
) -> Result<Grant, (Option<String>, ErrorBody)> {
    if let Some(pid) = pairing_id
        && let Err(error) = check_pairing_not_revoked(config, pid)
    {
        return Err((pinned.map(str::to_owned), error));
    }
    let policy = config
        .get::<Policy>()
        .map_err(|error| (pinned.map(str::to_owned), error))?;
    let principal = policy
        .resolve(header.as_principal.as_deref(), pinned)
        .map_err(|error| {
            let caller =
                pinned.map_or_else(|| policy.default_principal().to_owned(), str::to_owned);
            (Some(caller), error)
        })?;
    let (tool, effect) = header.op.authorised_as();
    let spec = ToolSpec {
        name: tool.to_owned(),
        description: String::new(),
        effect,
        input_schema: json!({"type": "object"}),
    };
    policy
        .authorize(&principal, &spec, &host.paths)
        .map_err(|error| (Some(principal), error))
}

/// Checks whether a paired device (`pairing_id`) has been removed in `devices.toml` or is held back
/// there, as a call of its session is checked.
pub(crate) fn check_pairing_not_revoked(
    config: &ConfigStore,
    pairing_id: &str,
) -> Result<(), ErrorBody> {
    if !config.path_of::<DevicesFile>().exists() {
        return Ok(());
    }
    let devices = config.get::<DevicesFile>()?;
    if devices.removed.contains_key(pairing_id) || !devices.devices.contains_key(pairing_id) {
        return Err(ErrorBody::new(
            ErrorCode::Denied,
            "This paired device has been removed, so the transfer was stopped.",
        )
        .with_hint("Pair the device again if it should still have access."));
    }
    held_back_device(&devices, pairing_id).map_or(Ok(()), Err)
}

/// Whom a stream acts as, and how that came about, so that it can be asked again. The role that
/// lets a caller act `as` another can be taken away while the stream runs, and the other's own
/// rights say nothing of that.
#[derive(Clone, Debug)]
pub(crate) struct ActsAs {
    pinned: Option<String>,
    requested: Option<String>,
    principal: String,
}

impl ActsAs {
    pub(crate) fn new(pinned: Option<&str>, requested: Option<&str>, principal: &str) -> Self {
        Self {
            pinned: pinned.map(str::to_owned),
            requested: requested.map(str::to_owned),
            principal: principal.to_owned(),
        }
    }

    pub(crate) fn pinned(&self) -> Option<&str> {
        self.pinned.as_deref()
    }

    /// The principal the stream was started for, if `policy` still gives its caller that one. A
    /// pinned caller that may no longer act as another resolves to itself, which is not whom the
    /// stream was allowed for.
    pub(crate) fn still(&self, policy: &Policy) -> Result<&str, ErrorBody> {
        let now = policy.resolve(self.requested.as_deref(), self.pinned.as_deref())?;
        if now == self.principal {
            return Ok(&self.principal);
        }
        Err(ErrorBody::new(
            ErrorCode::Denied,
            format!(
                "{now} may no longer act as {}, so the stream was stopped.",
                self.principal
            ),
        ))
    }
}

/// Live permission and device-revocation re-checker run periodically while streaming large files
/// (every [`RECHECK_INTERVAL_BYTES`] or [`RECHECK_INTERVAL_TIME`], whichever comes first, and even
/// while a stream is stalled).
#[derive(Clone)]
struct StreamAuthCheck {
    paths: Paths,
    config: Arc<ConfigStore>,
    acts_as: ActsAs,
    pairing_id: Option<String>,
    tool: &'static str,
    effect: Effect,
    path: PathBuf,
    access: Access,
    create_kind: Option<CreateKind>,
    /// Whether `path` must stay readable too, whatever else is done to it.
    also_read: bool,
    last_check: Arc<Mutex<Instant>>,
    denied: Arc<Mutex<Option<ErrorBody>>>,
}

impl StreamAuthCheck {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn new(
        host: &Host,
        grant: &Grant,
        pairing_id: Option<&str>,
        tool: &'static str,
        effect: Effect,
        path: PathBuf,
        access: Access,
        create_kind: Option<CreateKind>,
    ) -> Self {
        Self::with_config(
            host,
            Arc::new(ConfigStore::new(host.paths.config_dir())),
            &ActsAs::new(Some(grant.principal()), None, grant.principal()),
            pairing_id,
            tool,
            effect,
            path,
            access,
            create_kind,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_config(
        host: &Host,
        config: Arc<ConfigStore>,
        acts_as: &ActsAs,
        pairing_id: Option<&str>,
        tool: &'static str,
        effect: Effect,
        path: PathBuf,
        access: Access,
        create_kind: Option<CreateKind>,
    ) -> Self {
        Self {
            paths: host.paths.clone(),
            config,
            acts_as: acts_as.clone(),
            pairing_id: pairing_id.map(str::to_owned),
            tool,
            effect,
            path,
            access,
            create_kind,
            also_read: false,
            last_check: Arc::new(Mutex::new(Instant::now())),
            denied: Arc::new(Mutex::new(None)),
        }
    }

    /// Holds the caller to `fs.read` on the path as well, in every check from here on.
    fn and_read(mut self) -> Self {
        self.also_read = true;
        self
    }

    fn verify_once(&self) -> Result<(), ErrorBody> {
        if let Some(ref pid) = self.pairing_id {
            check_pairing_not_revoked(&self.config, pid)?;
        }
        let policy = self.config.get::<Policy>()?;
        let spec = ToolSpec {
            name: self.tool.to_owned(),
            description: String::new(),
            effect: self.effect,
            input_schema: json!({"type": "object"}),
        };
        let principal = self.acts_as.still(&policy)?;
        let live_grant = policy.authorize(principal, &spec, &self.paths)?;
        let checked = live_grant.check_path(&self.path, self.access)?;
        if let Some(kind) = self.create_kind {
            live_grant.check_create(&checked, kind, true)?;
        }
        if self.also_read {
            let spec = ToolSpec {
                name: "fs.read".to_owned(),
                effect: Effect::Read,
                ..spec
            };
            policy
                .authorize(principal, &spec, &self.paths)?
                .check_path(&self.path, Access::Read)?;
        }
        Ok(())
    }

    fn verify(&self) -> io::Result<()> {
        self.verify_with_pause(std::thread::sleep)
    }

    fn verify_with_pause(&self, mut pause: impl FnMut(Duration)) -> io::Result<()> {
        const RETRY_DELAY: Duration = Duration::from_millis(200);
        const RETRIES: usize = 2;

        let mut res = self.verify_once();
        if res.is_err() {
            // Confirm a negative read twice after a short pause so an in-place editor save or
            // momentary unreadable file never cancels an active stream spuriously.
            for _ in 0..RETRIES {
                pause(RETRY_DELAY);
                res = self.verify_once();
                if res.is_ok() {
                    break;
                }
            }
        }
        if let Ok(mut last) = self.last_check.lock() {
            *last = Instant::now();
        }
        match res {
            Ok(()) => Ok(()),
            Err(error) => {
                let message = error.message.clone();
                if let Ok(mut slot) = self.denied.lock() {
                    *slot = Some(error);
                }
                Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
            }
        }
    }

    /// Re-verifies authorization whenever either [`RECHECK_INTERVAL_BYTES`] have flowed or
    /// [`RECHECK_INTERVAL_TIME`] has elapsed since the previous check.
    fn maybe_recheck(&self, bytes_since: &mut u64) -> io::Result<()> {
        if self.is_denied() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "permissions or device access were revoked mid-stream",
            ));
        }
        let due_by_time = self
            .last_check
            .lock()
            .map(|last| last.elapsed() >= RECHECK_INTERVAL_TIME)
            .unwrap_or(true);
        if *bytes_since >= RECHECK_INTERVAL_BYTES || due_by_time {
            *bytes_since = 0;
            self.verify()?;
        }
        Ok(())
    }

    fn is_denied(&self) -> bool {
        self.denied
            .lock()
            .map(|slot| slot.is_some())
            .unwrap_or(true)
    }

    fn take_denied(&self) -> Option<ErrorBody> {
        self.denied.lock().ok().and_then(|mut slot| slot.take())
    }
}

struct WatchdogState {
    stopped: bool,
    parked: bool,
    active: Option<StreamAuthCheck>,
}

/// Background watchdog for outbound (`get`/`pack`) streams so a completely stalled pipe (0 B/s)
/// still stops within [`RECHECK_INTERVAL_TIME`] when permissions or device access are revoked.
///
/// Uses a [`Condvar`] so tearing down a completed stream wakes the watchdog immediately instead of
/// blocking on a fixed sleep interval, and supports reusing one watchdog thread across every frame
/// of a `keep_open` `get` session.
struct RevokeWatchdog {
    state: Arc<(Mutex<WatchdogState>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

struct WatchdogArmGuard<'a> {
    watchdog: &'a RevokeWatchdog,
}

impl Drop for WatchdogArmGuard<'_> {
    fn drop(&mut self) {
        self.watchdog.disarm();
    }
}

impl RevokeWatchdog {
    fn start(check: StreamAuthCheck, abort: Option<CancellationToken>, poll: Duration) -> Self {
        Self::spawn(Some(check), abort, poll)
    }

    fn start_reusable(abort: Option<CancellationToken>, poll: Duration) -> Self {
        Self::spawn(None, abort, poll)
    }

    fn spawn(
        initial: Option<StreamAuthCheck>,
        abort: Option<CancellationToken>,
        poll: Duration,
    ) -> Self {
        let state = Arc::new((
            Mutex::new(WatchdogState {
                stopped: false,
                parked: false,
                active: initial,
            }),
            Condvar::new(),
        ));
        let Some(token) = abort else {
            return Self {
                state,
                handle: None,
            };
        };
        let state_bg = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            let (lock, cvar) = &*state_bg;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !guard.stopped {
                if guard.active.is_none() {
                    guard.parked = true;
                    guard = cvar.wait(guard).unwrap_or_else(|p| p.into_inner());
                    guard.parked = false;
                    continue;
                }
                let (next, _) = cvar
                    .wait_timeout(guard, poll)
                    .unwrap_or_else(|p| p.into_inner());
                guard = next;
                if guard.stopped {
                    break;
                }
                let Some(check) = guard.active.clone() else {
                    continue;
                };
                drop(guard);
                let mut zero = 0u64;
                if check.maybe_recheck(&mut zero).is_err() {
                    token.cancel();
                    break;
                }
                guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            }
        });
        Self {
            state,
            handle: Some(handle),
        }
    }

    fn arm(&self, check: StreamAuthCheck) -> WatchdogArmGuard<'_> {
        if self.handle.is_some() {
            let (lock, cvar) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            guard.active = Some(check);
            if guard.parked {
                guard.parked = false;
                cvar.notify_one();
            }
        }
        WatchdogArmGuard { watchdog: self }
    }

    fn disarm(&self) {
        if self.handle.is_some() {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            guard.active = None;
        }
    }
}

impl Drop for RevokeWatchdog {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            guard.stopped = true;
            guard.active = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Maximum slice written per underlying call when a slow link is detected, so slow transfers
/// (a few KB/s) never block inside a single 64 KiB write for more than a couple of seconds.
const SLOW_WRITE_CHUNK: usize = 4 * 1024;
const SLOW_WRITE_THRESHOLD: Duration = Duration::from_millis(100);

/// Wraps a writer so live policy and pairing status are re-checked every [`RECHECK_INTERVAL_BYTES`]
/// or [`RECHECK_INTERVAL_TIME`], whichever comes first.
struct RecheckingWriter<W> {
    inner: W,
    check: StreamAuthCheck,
    since_check: u64,
    slow_mode: bool,
}

impl<W: Write> RecheckingWriter<W> {
    fn new(inner: W, check: StreamAuthCheck) -> Self {
        Self {
            inner,
            check,
            since_check: 0,
            slow_mode: false,
        }
    }
}

impl<W: Write> Write for RecheckingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check.maybe_recheck(&mut self.since_check)?;
        if buf.is_empty() {
            return Ok(0);
        }
        let cap = if self.slow_mode {
            SLOW_WRITE_CHUNK
        } else {
            buf.len()
        };
        let slice = &buf[..buf.len().min(cap)];
        let started = Instant::now();
        let n = self.inner.write(slice)?;
        self.slow_mode = started.elapsed() >= SLOW_WRITE_THRESHOLD;
        self.since_check = self.since_check.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        loop {
            self.check.maybe_recheck(&mut self.since_check)?;
            match self.inner.flush() {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

/// Wraps a reader so live policy and pairing status are re-checked every [`RECHECK_INTERVAL_BYTES`]
/// or [`RECHECK_INTERVAL_TIME`], whichever comes first.
struct RecheckingReader<R> {
    inner: R,
    check: StreamAuthCheck,
    since_check: u64,
}

impl<R: Read> RecheckingReader<R> {
    fn new(inner: R, check: StreamAuthCheck) -> Self {
        Self {
            inner,
            check,
            since_check: 0,
        }
    }
}

impl<R: Read> Read for RecheckingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check.maybe_recheck(&mut self.since_check)?;
        let n = self.inner.read(buf)?;
        self.since_check = self.since_check.saturating_add(n as u64);
        Ok(n)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record(
    host: &Host,
    principal: Option<String>,
    door: Door,
    device: Option<&str>,
    tool: &str,
    args: Value,
    started: Instant,
    result: &Result<(), ErrorBody>,
) {
    record_for_target(
        host, &host.name, principal, door, device, tool, args, started, result,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_for_target(
    host: &Host,
    target: &str,
    principal: Option<String>,
    door: Door,
    device: Option<&str>,
    tool: &str,
    args: Value,
    started: Instant,
    result: &Result<(), ErrorBody>,
) {
    let entry = AuditEntry {
        time: audit::now(),
        principal,
        door,
        device: device.map(str::to_owned),
        peer: None,
        tool: tool.to_owned(),
        target: target.to_owned(),
        outcome: match result {
            Ok(()) => Outcome::Ok,
            Err(error) => Outcome::Error(error.code),
        },
        duration: (started.elapsed().as_secs_f64() * 1e6).round() / 1e6,
        args: audit::redact(&args),
        message: result
            .as_ref()
            .err()
            .map(|error| audit::redact_message(&error.message)),
    };
    // stderr is for people; an operation whose audit line is lost still happened.
    if let Err(error) = AuditLog::new(&host.paths).append(&entry) {
        let _ = writeln!(
            io::stderr(),
            "legion stream: the operation ran, but it could not be written to the audit log: {error}"
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run<R: Read + Send + 'static, W: Write>(
    host: &Host,
    config: &Arc<ConfigStore>,
    pinned: Option<&str>,
    as_principal: Option<&str>,
    grant: &Grant,
    options: &StreamServeOptions,
    op: Op,
    input: &mut Option<BufReader<R>>,
    output: &mut BufWriter<W>,
) -> Result<(), Failure> {
    let acts_as = &ActsAs::new(pinned, as_principal, grant.principal());
    let pairing_id = options.pairing_id.as_deref();
    let abort_on_revoke = options.abort_on_revoke.clone();
    fn at<'a>(path: &'a str, name: &'a Option<String>) -> At<'a> {
        let name = name.as_deref();
        At { path, name }
    }
    match op {
        Op::Manifest {
            root,
            checksum,
            exclude,
        } => list(host, grant, &root, checksum, exclude, output),
        Op::Stat {
            path,
            name,
            checksum,
            if_size,
            if_hash,
            blocks,
        } => stat(
            host,
            config,
            acts_as,
            options,
            grant,
            at(&path, &name),
            checksum,
            if_size,
            if_hash.as_deref(),
            blocks,
            output,
        ),
        Op::Blocks {
            path,
            name,
            block,
            length,
        } => blocks(
            host,
            config,
            acts_as,
            options,
            grant,
            at(&path, &name),
            block,
            length,
            output,
        ),
        Op::Get {
            path,
            name,
            offset,
            length,
            ..
        } => get_range_framed(
            host,
            config,
            acts_as,
            grant,
            options,
            at(&path, &name),
            Part::From(offset, length),
            false,
            None,
            output,
        )
        .map(|_| ()),
        Op::GetRanges { path, name, ranges } => get_range_framed(
            host,
            config,
            acts_as,
            grant,
            options,
            at(&path, &name),
            Part::Ranges(ranges),
            false,
            None,
            output,
        )
        .map(|_| ()),
        Op::Put {
            path,
            name,
            size,
            hash,
            mode,
            mtime,
            if_exists,
        } => put(
            host,
            config,
            acts_as,
            grant,
            options,
            at(&path, &name),
            size,
            &hash,
            mode,
            mtime,
            if_exists,
            None,
            input,
            output,
        ),
        Op::Patch {
            path,
            name,
            size,
            hash,
            ranges,
            mode,
            mtime,
            if_exists,
        } => put(
            host,
            config,
            acts_as,
            grant,
            options,
            at(&path, &name),
            size,
            &hash,
            mode,
            mtime,
            if_exists,
            Some(&ranges),
            input,
            output,
        ),
        Op::Pack { root, names } => pack(
            host,
            config,
            acts_as,
            grant,
            pairing_id,
            abort_on_revoke,
            &root,
            &names,
            output,
        ),
        Op::Unpack {
            root,
            entries,
            if_exists,
        } => unpack(
            host, config, acts_as, grant, pairing_id, &root, &entries, if_exists, input, output,
        ),
        Op::Delete {
            root,
            names,
            dry_run,
            remove_root,
            expect_hashes,
            expect_root_hash,
            forbid_file_id,
            lock_id,
        } => {
            legion_xfer::sweep_abandoned_temps(
                host.paths.state_dir(),
                legion_xfer::PROBE_SWEEP_AGE,
            );
            delete(
                host.paths.state_dir(),
                grant,
                &root,
                &names,
                dry_run,
                remove_root,
                &expect_hashes,
                expect_root_hash,
                forbid_file_id,
                lock_id.as_deref(),
                output,
            )
        }
        Op::Relay { .. } => Err(Failure::Reply(ErrorBody::new(
            ErrorCode::Internal,
            "Relay operations are dispatched before local execution.",
        ))),
        Op::Tunnel => Err(Failure::Reply(ErrorBody::new(
            ErrorCode::Internal,
            "Tunnel operations are dispatched before local execution.",
        ))),
        Op::ProbeWrite {
            action,
            dir,
            marker,
            nearest_ancestor,
            hold,
        } => probe_write(
            host,
            grant,
            action,
            &dir,
            marker.as_deref(),
            nearest_ancestor,
            hold,
            input,
            output,
        ),
        Op::ProbeRead {
            dir,
            marker,
            subdirs,
        } => probe_read(grant, &dir, &marker, &subdirs, output),
        Op::Rename { from, to } => rename_same_file(host, grant, &from, &to, output),
        Op::Lock {
            paths,
            lease_ms,
            job_id,
        } => lock_paths(
            host,
            grant,
            pairing_id,
            &paths,
            lease_ms,
            job_id.as_deref(),
            input,
            output,
        ),
    }
}

fn flush_retry<W: Write>(output: &mut W) -> io::Result<()> {
    loop {
        match output.flush() {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

pub(crate) fn line<W: Write, T: Serialize>(output: &mut W, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *output, value).map_err(io::Error::other)?;
    output.write_all(b"\n")
}

fn reply<W: Write, T: Serialize>(output: &mut W, value: &T) -> Result<(), Failure> {
    line(output, value)
        .and_then(|()| flush_retry(output))
        .map_err(|error| Failure::Raw(gone(&error)))
}

pub(crate) fn reply_error<W: Write>(output: &mut W, error: &ErrorBody) -> io::Result<()> {
    line(output, &json!({ "error": error }))?;
    flush_retry(output)
}

pub(crate) fn gone(error: &io::Error) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Failed,
        format!("The other end of the stream went away: {error}."),
    )
}

fn can_write_rename_intent(grant: &Grant, parent: &Path, intent: &PendingRenameIntent) -> bool {
    grant.check_path(parent, Access::Write).is_ok()
        && legion_tools::fs::check_not_protected_tree(grant, parent).is_ok()
        && [
            intent.from_name.as_str(),
            intent.temp_name.as_str(),
            intent.to_name.as_str(),
        ]
        .iter()
        .all(|name| {
            let entry = parent.join(name);
            grant.check_path(&entry, Access::Write).is_ok()
                && legion_tools::fs::check_not_protected_tree(grant, &entry).is_ok()
        })
}

fn list<W: Write>(
    host: &Host,
    grant: &Grant,
    root: &str,
    checksum: bool,
    exclude: Vec<String>,
    output: &mut W,
) -> Result<(), Failure> {
    let root = resolve_root(grant, root, Access::Read)?;
    let options = ManifestOptions { checksum, exclude };
    let listing = busy(output, || manifest(grant, &host.paths, &root, &options))??;
    write_listing(output, listing.entries, listing.skipped)
        .map_err(|error| Failure::Raw(gone(&error)))
}

/// How much of the line that ends a listing may go to naming what could not be read, so the line
/// stays well inside what a reader takes.
const MOST_SKIPPED_BYTES: usize = 256 * 1024;

fn write_listing<W: Write>(
    output: &mut W,
    entries: Vec<Entry>,
    mut skipped: Vec<SkippedEntry>,
) -> io::Result<()> {
    for entry in &entries {
        line(output, entry)?;
    }
    let total = skipped.len();
    let mut used = 0;
    let kept = skipped
        .iter()
        .take_while(|entry| {
            used += entry.path.len() + entry.reason.len() + 32;
            used <= MOST_SKIPPED_BYTES
        })
        .count();
    skipped.truncate(kept);
    line(
        output,
        &ManifestDone {
            done: true,
            entries: entries.len() as u64,
            skipped,
            skipped_total: (kept < total).then_some(total as u64),
        },
    )?;
    flush_retry(output)
}

#[allow(clippy::too_many_arguments)]
fn stat<W: Write>(
    host: &Host,
    config: &Arc<ConfigStore>,
    acts_as: &ActsAs,
    options: &StreamServeOptions,
    grant: &Grant,
    at: At<'_>,
    checksum: bool,
    if_size: Option<u64>,
    if_hash: Option<&str>,
    with_blocks: bool,
    output: &mut W,
) -> Result<(), Failure> {
    // The partial file a `put` to this path would continue sits beside the path as given, a link
    // kept as a link, and is only looked at when it may be read itself and matches the expected
    // source size and hash. Sidecar metadata/locks live in the node's state directory.
    let path = at.check(grant, Access::Read)?;
    let given = match at.name {
        Some(_) => path.clone(),
        None => grant.check_path(at.path, Access::Read)?,
    };
    let state_dir = host.paths.state_dir();
    let is_symlink = fs::symlink_metadata(&given).is_ok_and(|meta| meta.file_type().is_symlink());
    let expected_hash = if_hash.and_then(|s| s.parse::<Hash>().ok());
    let partial = || {
        legion_xfer::part_path(&given)
            .ok()
            .filter(|part| grant.check_path(part, Access::Read).is_ok())
            .and_then(|_| match if_size {
                Some(expected_size) => legion_xfer::resume_offset_for_with_state(
                    state_dir,
                    &given,
                    expected_size,
                    expected_hash,
                )
                .ok(),
                None => legion_xfer::resume_offset_with_state(state_dir, &given).ok(),
            })
            .filter(|len| *len > 0)
    };
    let resolved_path = Some(path.to_string_lossy().into_owned());
    let parent_dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    let parent_id = parent_dir.and_then(|p| file_identity(p).ok());
    let parent_case_insensitive = parent_dir.and_then(case_insensitive_in_dir);
    let parent_unicode_normalizing = parent_dir.and_then(unicode_normalizing_in_dir);
    let ancestor_ids = || {
        let mut ids = Vec::new();
        for anc in path.ancestors().skip(1) {
            if anc.as_os_str().is_empty() {
                continue;
            }
            if let Ok(id) = file_identity(anc) {
                ids.push(id);
            }
        }
        ids
    };
    let found = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return reply(
                output,
                &StatReply {
                    kind: "missing".to_owned(),
                    partial: partial(),
                    case_insensitive: case_insensitive(&path),
                    unicode_normalizing: unicode_normalizing(&path),
                    parent_case_insensitive,
                    parent_unicode_normalizing,
                    resolved_path,
                    file_id: None,
                    parent_id,
                    ancestor_ids: ancestor_ids(),
                    ..StatReply::default()
                },
            );
        }
        Err(error) => return Err(Failure::Reply(io_error("look at", &path, &error))),
    };
    let fid = file_identity(&path).ok();
    let kind = found.file_type();
    let answer = if kind.is_dir() {
        StatReply {
            kind: "dir".to_owned(),
            case_insensitive: case_insensitive(&path),
            unicode_normalizing: unicode_normalizing(&path),
            parent_case_insensitive,
            parent_unicode_normalizing,
            resolved_path,
            file_id: fid,
            parent_id,
            ancestor_ids: ancestor_ids(),
            is_symlink,
            ..StatReply::default()
        }
    } else if kind.is_file() {
        let hash = checksum && if_size.is_none_or(|size| size == found.len());
        // Derived here, so that whoever asks need not know the size first.
        let block = block_len(found.len());
        let (entry, mtime, read) = busy(output, || {
            let list = |checksum| {
                let options = ManifestOptions {
                    checksum,
                    exclude: Vec::new(),
                };
                legion_xfer::manifest::build(&path, &options)
                    .map(|listed| listed.entries.into_iter().next())
            };
            // A file of one block is hashed as it is without them.
            let read = || {
                (with_blocks && found.len() > block)
                    .then(|| FileBlocks::read_whole(&path, block).ok().flatten())
                    .flatten()
            };
            look_at_file(hash, list, read)
        })?
        .map_err(xfer_error)?;
        let (blocks, whole) = read.unzip();
        let blocks = blocks.filter(|_| whole != expected_hash);
        StatReply {
            kind: "file".to_owned(),
            size: entry.as_ref().map_or(found.len(), |entry| entry.size),
            mode: entry.as_ref().and_then(|entry| entry.mode),
            mtime,
            hash: whole.or(entry.and_then(|entry| entry.hash)),
            block: blocks.as_ref().map(|_| block),
            blocks: blocks.map(|blocks| blocks.hashes),
            partial: partial(),
            case_insensitive: case_insensitive(&path),
            unicode_normalizing: unicode_normalizing(&path),
            parent_case_insensitive,
            parent_unicode_normalizing,
            resolved_path,
            file_id: fid,
            parent_id,
            ancestor_ids: Vec::new(),
            is_symlink,
        }
    } else {
        StatReply {
            kind: if kind.is_symlink() {
                "symlink"
            } else {
                "other"
            }
            .to_owned(),
            parent_case_insensitive,
            parent_unicode_normalizing,
            resolved_path,
            file_id: fid,
            parent_id,
            is_symlink: is_symlink || kind.is_symlink(),
            ..StatReply::default()
        }
    };
    if answer.blocks.is_some() {
        reply_with_blocks(host, config, acts_as, options, at, path, output, &answer)
    } else {
        reply(output, &answer)
    }
}

/// A file's blocks, and the hash of the whole from the same reading.
type ReadWhole = (FileBlocks, Hash);

/// What `list` says of a file, with its hash when asked, the time of what was hashed, and what `read`
/// found in it. When the file changed while it was read in blocks, if only its time, it is read once
/// more. One that changes again, or cannot be read in blocks, is hashed without them.
///
/// When it changed during that too, nobody knows which time belongs to the hash, and it is given
/// none. A copy that got the wrong one could pass for another version of the file, and a later sync
/// would leave it out. Whether size and hash belong together shows in the transfer.
fn look_at_file(
    hash: bool,
    mut list: impl FnMut(bool) -> legion_xfer::Result<Option<Entry>>,
    mut read: impl FnMut() -> Option<ReadWhole>,
) -> legion_xfer::Result<(Option<Entry>, Option<Timestamp>, Option<ReadWhole>)> {
    let state = |entry: &Option<Entry>| entry.as_ref().map(|entry| (entry.size, entry.mtime));
    for _ in 0..2 {
        // One that grew or shrank under the reading gives nothing either.
        let Some(read) = hash.then(&mut read).flatten() else {
            continue;
        };
        let entry = list(false)?;
        if state(&entry) == Some((read.0.size, read.0.mtime)) {
            return Ok((entry, Some(read.0.mtime), Some(read)));
        }
    }
    let entry = list(hash)?;
    // One that is gone by now was hashed all the same.
    let steady = !hash || list(false).is_ok_and(|now| state(&now) == state(&entry));
    let mtime = entry.as_ref().map(|entry| entry.mtime);
    Ok((entry, mtime.filter(|_| steady), None))
}

/// Refuses a block length that no list of hashes is made for.
fn check_block_len(block: u64) -> Result<(), ErrorBody> {
    if block >= MIN_BLOCK_LEN && block.is_power_of_two() {
        return Ok(());
    }
    Err(ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!("A file cannot be compared in blocks of {block} bytes."),
    )
    .with_hint(format!(
        "block is a power of two and at least {MIN_BLOCK_LEN}."
    )))
}

/// The hash of every block of a file. A hash says something about what the file holds, so this is
/// held to what a `get` of the whole file is.
#[allow(clippy::too_many_arguments)]
fn blocks<W: Write>(
    host: &Host,
    config: &Arc<ConfigStore>,
    acts_as: &ActsAs,
    options: &StreamServeOptions,
    grant: &Grant,
    at: At<'_>,
    block: u64,
    length: Option<u64>,
    output: &mut W,
) -> Result<(), Failure> {
    let checked = at.check(grant, Access::Read)?;
    check_block_len(block)?;
    let length = length.unwrap_or(u64::MAX);
    let read = busy(output, || FileBlocks::read(&checked, block, length))?.map_err(xfer_error)?;
    let answer = BlocksReply {
        size: read.size,
        mtime: read.mtime,
        block,
        hashes: read.hashes,
    };
    reply_with_blocks(host, config, acts_as, options, at, checked, output, &answer)
}

/// Answers with the hashes of blocks of `path`, which is where `at` was found. That can be some
/// megabytes, so as with the bytes of a `get` the right to read is looked at again first, and for as
/// long as it takes to send them.
#[allow(clippy::too_many_arguments)]
fn reply_with_blocks<W: Write>(
    host: &Host,
    config: &Arc<ConfigStore>,
    acts_as: &ActsAs,
    options: &StreamServeOptions,
    at: At<'_>,
    path: PathBuf,
    output: &mut W,
    answer: &impl Serialize,
) -> Result<(), Failure> {
    let pairing_id = options.pairing_id.as_deref();
    recheck_get_access(host, config, acts_as, pairing_id, at)?;
    let check = StreamAuthCheck::with_config(
        host,
        Arc::clone(config),
        acts_as,
        pairing_id,
        "fs.read",
        Effect::Read,
        path,
        Access::Read,
        None,
    );
    // The one that stops it while nothing is taken, which the writer does not notice.
    let _watchdog = RevokeWatchdog::start(
        check.clone(),
        options.abort_on_revoke.clone(),
        options.watchdog_poll,
    );
    let mut text = Vec::new();
    line(&mut text, answer).map_err(|error| Failure::Raw(gone(&error)))?;
    let mut guarded = RecheckingWriter::new(output, check.clone());
    text.chunks(OUTPUT_BUFFER)
        .try_for_each(|chunk| guarded.write_all(chunk))
        .and_then(|()| flush_retry(&mut guarded))
        .map_err(|error| Failure::Raw(check.take_denied().unwrap_or_else(|| gone(&error))))
}

/// What of a file is sent.
enum Part {
    /// From an offset on, all or so many bytes.
    From(u64, Option<u64>),
    Ranges(Vec<ByteRange>),
}

#[allow(clippy::too_many_arguments)]
fn get_range_framed<W: Write>(
    host: &Host,
    config: &Arc<ConfigStore>,
    acts_as: &ActsAs,
    grant: &Grant,
    options: &StreamServeOptions,
    at: At<'_>,
    part: Part,
    keep_open: bool,
    shared_watchdog: Option<&RevokeWatchdog>,
    output: &mut BufWriter<W>,
) -> Result<u64, Failure> {
    let checked_path = at.check(grant, Access::Read)?;
    let source = match part {
        Part::Ranges(ranges) => legion_xfer::open_get_ranges(&checked_path, ranges),
        Part::From(offset, length) => legion_xfer::open_get_range(&checked_path, offset, length),
    }
    .map_err(xfer_error)?;
    reply(
        output,
        &GetReady {
            size: source.size(),
            offset: source.offset(),
            length: source.length(),
            mtime: Some(source.mtime()),
            file_id: source.file_id(),
            keep_open: keep_open.then_some(true),
        },
    )?;

    let check = StreamAuthCheck::with_config(
        host,
        Arc::clone(config),
        acts_as,
        options.pairing_id.as_deref(),
        "fs.read",
        Effect::Read,
        checked_path,
        Access::Read,
        None,
    );
    let _owned_watchdog;
    let _armed_watchdog;
    if let Some(wd) = shared_watchdog {
        _armed_watchdog = Some(wd.arm(check.clone()));
        _owned_watchdog = None;
    } else {
        _owned_watchdog = Some(RevokeWatchdog::start(
            check.clone(),
            options.abort_on_revoke.clone(),
            options.watchdog_poll,
        ));
        _armed_watchdog = None;
    }
    // Write raw file bytes directly to the underlying writer (already flushed above) so slow links
    // never block inside a 64 KiB BufWriter drain before the 2-second re-auth timer fires.
    let mut guarded = RecheckingWriter::new(output.get_mut(), check.clone());

    let mut last_checked_bytes = 0u64;
    let mut last_checked_at = Instant::now();
    let recheck_bytes = options.recheck_bytes.max(1);
    let recheck_interval = options.recheck_interval;

    let written = source
        .stream_to_checked(&mut guarded, |written| {
            if options
                .shutdown
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(ErrorBody::new(
                    ErrorCode::Cancelled,
                    "The stream stopped because the node is shutting down.",
                ));
            }
            if written.saturating_sub(last_checked_bytes) < recheck_bytes
                && last_checked_at.elapsed() < recheck_interval
            {
                return Ok(());
            }
            last_checked_bytes = written;
            last_checked_at = Instant::now();
            recheck_get_access(host, config, acts_as, options.pairing_id.as_deref(), at)
        })
        .map_err(|err| {
            if let Some(denied) = check.take_denied() {
                return Failure::Raw(denied);
            }
            match err {
                StreamCheckedError::Xfer(error) => Failure::Raw(xfer_error(error)),
                StreamCheckedError::Aborted(error) => Failure::Raw(error),
            }
        })?;
    Ok(written)
}

/// Re-verifies whom the caller acts as, live `policy.toml` authorization for `fs.read` and `Grant::check_path` (plus
/// paired-device status when applicable) during a long `get` so revoking a principal's role,
/// narrowing its allowed paths, or removing its paired device stops active streams.
fn recheck_get_access(
    host: &Host,
    config: &ConfigStore,
    acts_as: &ActsAs,
    pairing_id: Option<&str>,
    at: At<'_>,
) -> Result<(), ErrorBody> {
    if let Some(pid) = pairing_id {
        check_pairing_not_revoked(config, pid)?;
    }
    let policy = config.get::<Policy>()?;
    let principal = acts_as.still(&policy)?;
    let spec = ToolSpec {
        name: "fs.read".to_owned(),
        description: String::new(),
        effect: Effect::Read,
        input_schema: json!({"type": "object"}),
    };
    let grant = policy.authorize(principal, &spec, &host.paths)?;
    at.check(&grant, Access::Read).map(drop)
}

#[allow(clippy::too_many_arguments)]
fn put<R: Read + Send + 'static, W: Write>(
    host: &Host,
    config: &Arc<ConfigStore>,
    acts_as: &ActsAs,
    grant: &Grant,
    options: &StreamServeOptions,
    at: At<'_>,
    size: u64,
    hash: &str,
    mode: Option<u32>,
    mtime: Option<Timestamp>,
    if_exists: IfExists,
    ranges: Option<&[ByteRange]>,
    input: &mut Option<BufReader<R>>,
    output: &mut BufWriter<W>,
) -> Result<(), Failure> {
    let target = at.check(grant, Access::Write)?;
    legion_tools::fs::check_not_protected_tree(grant, &target)?;
    grant.check_create(&target, CreateKind::File, true)?;
    let state_dir = host.paths.state_dir().to_path_buf();
    if let Some(parent) = target.parent() {
        recover_pending_renames_checked(
            &state_dir,
            Some(RenameRecoveryScope::ExactDir(parent)),
            |p, intent| can_write_rename_intent(grant, p, intent),
        );
    }
    legion_xfer::reclaim_stale_claim(&state_dir, &target);
    // Only the resumable `.legion-part` file sits beside the target; lock and metadata sidecars
    // live under the node's state directory.
    let part = legion_xfer::part_path(&target).map_err(xfer_error)?;
    grant.check_path(&part, Access::Write)?;
    grant.check_create(&part, CreateKind::File, true)?;
    let hash: Hash = hash.parse().map_err(xfer_error)?;
    if let Ok(meta) = fs::symlink_metadata(&target) {
        if if_exists == IfExists::Fail {
            return Err(Failure::Reply(
                ErrorBody::new(
                    ErrorCode::Exists,
                    format!("{} already exists.", target.display()),
                )
                .with_hint(
                    "Pass if_exists=\"replace\", \"skip\", or \"rename\", or choose another path.",
                ),
            ));
        }
        if if_exists == IfExists::Skip {
            reply(output, &PutReady { offset: size })?;
            return reply(
                output,
                &PutDone {
                    ok: true,
                    size: 0,
                    hash,
                    path: None,
                    skipped: true,
                    file_id: None,
                    mtime: None,
                },
            );
        }
        if if_exists == IfExists::Replace && meta.is_dir() {
            return Err(Failure::Reply(
                ErrorBody::new(
                    ErrorCode::Conflict,
                    format!(
                        "{} is a directory, and a file cannot replace it.",
                        target.display()
                    ),
                )
                .with_hint("Name the file inside it instead."),
            ));
        }
    }
    let mut check = StreamAuthCheck::with_config(
        host,
        Arc::clone(config),
        acts_as,
        options.pairing_id.as_deref(),
        "fs.write",
        Effect::Write,
        target.clone(),
        Access::Write,
        Some(CreateKind::File),
    );
    // What `ranges` leaves out comes from the file being replaced. Whoever sends chooses what that
    // is, and hears whether the result has the hash they named, so they must be allowed to read it,
    // and that until they hear it.
    let patch = match ranges {
        Some(ranges) => {
            if if_exists != IfExists::Replace {
                return Err(Failure::Reply(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    "A patch keeps part of the file it replaces, so it only works with if_exists=\"replace\".",
                )));
            }
            check_ranges(ranges, size).map_err(|reason| {
                ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("The ranges of the patch cannot be used: {reason}."),
                )
            })?;
            check = check.and_read();
            check.verify_once()?;
            let old = OldFile::open(&target, ranges, size).map_err(xfer_error)?;
            Some((ranges, old))
        }
        None => None,
    };
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| Failure::Reply(io_error("create", parent, &error)))?;
    }
    // The sender's offset is only a hint: what is on disk decides, so a sender that lost track
    // of an earlier attempt still continues it rather than starting over, while a concurrent
    // transfer to the same target falls back to its own private partial file.
    let session = PutSession::open_with_state(&state_dir, &target, size, hash, if_exists)
        .map_err(xfer_error)?;
    let offset = session.offset();
    reply(output, &PutReady { offset })?;
    let grant_for_check = grant.clone();
    let check_for_feed = check.clone();
    let asked_for = target.clone();
    let in_tree = at.name.is_some();
    let expected = match ranges {
        Some(ranges) => ranges_len(&ranges_from(ranges, offset)),
        None => size - offset,
    };
    let every = match ranges {
        Some(_) => PATCH_HEARTBEAT,
        None => PUT_HEARTBEAT,
    };
    let outcome = feed_while_wanted(
        input,
        Some(expected),
        output,
        Some(check.clone()),
        every,
        options.client_gone.clone(),
        move |fed, listener| {
            let patched = patch.is_some();
            let whole: Box<dyn Read> = match patch {
                Some((ranges, old)) => Box::new(PatchedReader::new(old, fed, ranges, offset, size)),
                None => Box::new(fed),
            };
            let guarded = WhileWanted {
                inner: RecheckingReader::new(whole, check_for_feed.clone()),
                listener: &listener,
            };
            let mut policy_err: Option<ErrorBody> = None;
            let check_target = |candidate: &Path| {
                if let Err(err) = grant_for_check
                    .check_path(candidate, Access::Write)
                    .and_then(|checked| {
                        legion_tools::fs::check_not_protected_tree(&grant_for_check, &checked)?;
                        grant_for_check.check_create(&checked, CreateKind::File, true)?;
                        // A link that got on the way since leads elsewhere.
                        if in_tree && checked != candidate {
                            return Err(out_of_tree(candidate));
                        }
                        Ok(())
                    })
                {
                    policy_err = Some(err);
                    return Err(legion_xfer::Error::PermissionDenied {
                        path: candidate.to_path_buf(),
                        source: io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "the target may not be written",
                        ),
                    });
                }
                Ok(())
            };
            let still_allowed = || {
                // Once refused it stays so, and there is little time to say so in which to look again.
                let mut due = u64::MAX;
                check_for_feed.maybe_recheck(&mut due).map_err(|source| {
                    legion_xfer::Error::PermissionDenied {
                        path: asked_for.clone(),
                        source,
                    }
                })
            };
            let mut may_read = || still_allowed();
            let mut still_wanted = || {
                delay_placing_in_tests(&listener);
                listener.ask()?;
                // A big file takes long to sync and hash, in which the right to write can go, too.
                // With ranges `may_read`, which is asked next, looks at both.
                if patched { Ok(()) } else { still_allowed() }
            };
            let res = session.finish_asking(
                hash,
                guarded,
                mode,
                check_target,
                PutQuestions {
                    may_read: patched.then_some(&mut may_read),
                    still_wanted: Some(&mut still_wanted),
                },
            );
            if let Some(denied) = check_for_feed.take_denied() {
                return Err(denied);
            }
            match (res, policy_err) {
                (Ok(done), _) => Ok(done),
                (Err(_), Some(err)) => Err(err),
                (Err(err), None) => Err(xfer_error(err)),
            }
        },
    )??;
    // The file is whole and in place; a time that cannot be set leaves it as it is, and a later
    // listing just sees it as changed.
    if let Some(ref final_path) = outcome.path
        && let Some(time) = mtime.and_then(system_time)
    {
        let _ = fs::set_times(final_path, FileTimes::new().set_modified(time));
    }
    let (placed_id, placed_mtime) = outcome
        .path
        .as_deref()
        .map(|final_path| {
            let fid = file_identity(final_path).ok();
            let mt = fs::symlink_metadata(final_path)
                .ok()
                .and_then(|m| m.modified().ok())
                .map(Timestamp::from_system_time);
            (fid, mt)
        })
        .unwrap_or((None, None));
    let renamed_path = outcome
        .path
        .filter(|final_path| final_path != &target)
        .map(|p| p.to_string_lossy().into_owned());
    reply(
        output,
        &PutDone {
            ok: true,
            size: outcome.report.size,
            hash: outcome.report.hash,
            path: renamed_path,
            skipped: outcome.skipped,
            file_id: placed_id,
            mtime: placed_mtime,
        },
    )
}

/// Holds back a debug build that a test asked to, until whoever sent the file is known to be gone.
fn delay_placing_in_tests(listener: &Listener) {
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("LEGION_TEST_PUT_PLACE_DELAY_MS")
        && let Ok(ms) = raw.trim().parse()
    {
        let until = Instant::now() + Duration::from_millis(ms);
        while listener.check().is_ok() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = listener;
}

#[allow(clippy::too_many_arguments)]
fn pack<W: Write>(
    host: &Host,
    config: &Arc<ConfigStore>,
    acts_as: &ActsAs,
    grant: &Grant,
    pairing_id: Option<&str>,
    abort_on_revoke: Option<CancellationToken>,
    root: &str,
    names: &[String],
    output: &mut BufWriter<W>,
) -> Result<(), Failure> {
    let root = resolve_root(grant, root, Access::Read)?;
    if !fs::metadata(&root).is_ok_and(|meta| meta.is_dir()) {
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::Conflict,
            format!(
                "{} is not a directory, so nothing can be packed from it.",
                root.display()
            ),
        )));
    }
    let mut ready = PackReady {
        ready: true,
        skipped: Vec::new(),
    };
    let mut keep = Vec::with_capacity(names.len());
    for name in names {
        let found = named(grant, &root, name, Access::Read).and_then(|path| {
            fs::symlink_metadata(&path)
                .map(|_| ())
                .map_err(|error| Named::Refused(error.to_string()))
        });
        match found {
            Ok(()) => keep.push(name.as_str()),
            Err(Named::Missing) => ready.skipped.push(SkippedEntry {
                path: name.clone(),
                reason: "it is no longer there since it was listed".to_owned(),
            }),
            Err(Named::Refused(reason)) => ready.skipped.push(SkippedEntry {
                path: name.clone(),
                reason,
            }),
        }
    }
    reply(output, &ready)?;
    let check = StreamAuthCheck::with_config(
        host,
        Arc::clone(config),
        acts_as,
        pairing_id,
        "fs.read",
        Effect::Read,
        root.clone(),
        Access::Read,
        None,
    );
    let _watchdog = RevokeWatchdog::start(check.clone(), abort_on_revoke, RECHECK_POLL_INTERVAL);
    let mut guarded = RecheckingWriter::new(output.get_mut(), check.clone());
    if let Err(error) = legion_xfer::pack(&root, &keep, &mut guarded) {
        if let Some(denied) = check.take_denied() {
            return Err(Failure::Raw(denied));
        }
        return Err(Failure::Raw(xfer_error(error)));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn unpack<R: Read + Send + 'static, W: Write>(
    host: &Host,
    config: &Arc<ConfigStore>,
    acts_as: &ActsAs,
    grant: &Grant,
    pairing_id: Option<&str>,
    root: &str,
    entries: &[Planned],
    if_exists: IfExists,
    input: &mut Option<BufReader<R>>,
    output: &mut BufWriter<W>,
) -> Result<(), Failure> {
    let root = resolve_root(grant, root, Access::Write)?;
    let state_dir = host.paths.state_dir().to_path_buf();
    recover_pending_renames_checked(
        &state_dir,
        Some(RenameRecoveryScope::WithinDir(&root)),
        |p, intent| can_write_rename_intent(grant, p, intent),
    );
    if fs::symlink_metadata(&root).is_err() {
        grant.check_create(&root, CreateKind::Dir, true)?;
    }
    let mut plan = HashMap::with_capacity(entries.len());
    for entry in entries {
        let name = legion_xfer::validate_relative_path(&entry.path).map_err(xfer_error)?;
        let incomplete = match entry.kind {
            EntryKind::File => entry.size.is_none(),
            EntryKind::Symlink => entry.target.is_none(),
            EntryKind::Dir => false,
        };
        let expected = Expected {
            kind: entry.kind,
            size: entry.size,
            hash: entry.hash,
            target: entry.target.clone(),
        };
        if incomplete || plan.insert(name, expected).is_some() {
            return Err(Failure::Reply(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "The unpack's plan lists {} twice, or without its size or link target.",
                    entry.path
                ),
            )));
        }
    }
    if fs::metadata(&root).is_ok_and(|meta| !meta.is_dir()) {
        return Err(Failure::Reply(
            ErrorBody::new(
                ErrorCode::Conflict,
                format!(
                    "{} is not a directory, so a tree cannot be written into it.",
                    root.display()
                ),
            )
            .with_hint("Name a directory, or a path that does not exist yet."),
        ));
    }
    reply(output, &UnpackReady { ready: true })?;
    let check = StreamAuthCheck::with_config(
        host,
        Arc::clone(config),
        acts_as,
        pairing_id,
        "fs.write",
        Effect::Write,
        root.clone(),
        Access::Write,
        None,
    );
    let check_for_feed = check.clone();
    let grant_for_unpack = grant.clone();
    let root_for_unpack = root.clone();
    let (report, mut refused, violation) =
        feed(input, None, output, Some(check.clone()), move |fed| {
            let rechecked = RecheckingReader::new(fed, check_for_feed.clone());
            let watch = Rc::new(RefCell::new(Watch::new(plan)));
            let mut refused: HashMap<String, String> = HashMap::new();
            let guarded = Guarded::new(rechecked, Rc::clone(&watch));
            let watch_for_hash = Rc::clone(&watch);
            let report = legion_xfer::unpack_with_options_hashes_and_state(
                &state_dir,
                &root_for_unpack,
                guarded,
                if_exists,
                |rel, kind| {
                    let mut watch = watch.borrow_mut();
                    // The entry the unpack is about to write must be the one whose header was checked.
                    let checked_entry = watch.current.take();
                    if checked_entry
                        .is_none_or(|(name, checked_kind)| name != rel || checked_kind != kind)
                    {
                        let _ = watch
                            .refuse(rel, "is not the entry whose header was checked".to_owned());
                        return false;
                    }
                    drop(watch);
                    let create_kind = match kind {
                        EntryKind::File => CreateKind::File,
                        EntryKind::Dir => CreateKind::Dir,
                        EntryKind::Symlink => CreateKind::Symlink,
                    };
                    match checked_create(&grant_for_unpack, &root_for_unpack, rel, create_kind) {
                        Ok(_) => true,
                        Err(error) => {
                            refused.insert(rel.to_owned(), error.message);
                            false
                        }
                    }
                },
                |candidate, kind| {
                    let create_kind = match kind {
                        EntryKind::File => CreateKind::File,
                        EntryKind::Dir => CreateKind::Dir,
                        EntryKind::Symlink => CreateKind::Symlink,
                    };
                    grant_for_unpack
                        .check_path(candidate, Access::Write)
                        .and_then(|checked| {
                            legion_tools::fs::check_not_protected_tree(
                                &grant_for_unpack,
                                &checked,
                            )?;
                            grant_for_unpack.check_create(&checked, create_kind, true)?;
                            Ok(())
                        })
                        .map_err(|_| legion_xfer::Error::PermissionDenied {
                            path: candidate.to_path_buf(),
                            source: io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "policy refused renamed target",
                            ),
                        })
                },
                |rel| {
                    watch_for_hash
                        .borrow()
                        .expected(rel)
                        .and_then(|expected| expected.hash)
                },
            );
            let watch = watch.borrow();
            let mut violation = watch.refused.clone();
            if violation.is_none()
                && let Ok(report) = &report
            {
                violation = unaccounted(&watch, report);
            }
            (report, refused, violation)
        })?;
    if let Some(denied) = check.take_denied() {
        return Err(Failure::Reply(denied));
    }
    if let Some((name, reason)) = violation {
        return Err(Failure::Reply(
            ErrorBody::new(
                ErrorCode::Failed,
                format!("The archive's entry {name} {reason}, so the unpack stopped there."),
            )
            .with_details(json!({"violation": {"path": name, "reason": reason}})),
        ));
    }
    let report = report.map_err(xfer_error)?;
    let mut skipped: Vec<SkippedEntry> = report
        .skipped
        .into_iter()
        .map(|entry| match refused.remove(&entry.path) {
            Some(reason) => SkippedEntry {
                path: entry.path,
                reason,
            },
            None => entry,
        })
        .collect();
    skipped.sort();
    let files_count = report.files.len() as u64;
    let dirs_count = report.dirs.len() as u64;
    let symlinks_count = report.symlinks.len() as u64;
    let files_skipped = report.skipped_existing.len() as u64;
    reply(
        output,
        &UnpackDone {
            ok: true,
            files: files_count,
            dirs: dirs_count,
            symlinks: symlinks_count,
            bytes: report.bytes,
            files_skipped,
            skipped,
            renamed: report.renamed,
            verified_files: report.files,
            verified_symlinks: report.symlinks,
            placed_meta: report.placed_meta,
            case_collisions: report.case_collisions,
        },
    )
}

/// The first planned entry an archive that ended well never accounted for: neither written nor
/// left out for a reason the unpack gave, and whether what was written adds up to the plan.
fn unaccounted(watch: &Watch, report: &legion_xfer::UnpackReport) -> Option<(String, String)> {
    let accounted: HashSet<&str> = report
        .files
        .iter()
        .chain(&report.dirs)
        .chain(&report.symlinks)
        .chain(&report.skipped_existing)
        .map(String::as_str)
        .chain(report.skipped.iter().map(|entry| entry.path.as_str()))
        .collect();
    let mut missing: Vec<&String> = watch
        .planned()
        .filter(|name| !accounted.contains(name.as_str()))
        .collect();
    missing.sort();
    if let Some(name) = missing.first() {
        return Some(((*name).clone(), "was planned and never came".to_owned()));
    }
    let planned_bytes: u64 = report
        .files
        .iter()
        .filter_map(|name| watch.expected(name).and_then(|expected| expected.size))
        .sum();
    (planned_bytes != report.bytes).then(|| {
        (
            "the archive".to_owned(),
            format!(
                "carried {} bytes of files planned at {planned_bytes}",
                report.bytes
            ),
        )
    })
}

#[cfg(debug_assertions)]
fn maybe_test_delete_hash_delay() {
    if let Ok(raw) = std::env::var("LEGION_TEST_DELETE_HASH_DELAY_MS")
        && let Ok(ms) = raw.parse::<u64>()
        && ms > 0
    {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

#[cfg(not(debug_assertions))]
fn maybe_test_delete_hash_delay() {}

fn move_lock_lost_error() -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Conflict,
        "The copy finished and the source was kept because the move lock expired or no longer covers this path.",
    )
    .with_hint("Run the transfer again to finish the move.")
}

enum RemoveOutcome {
    Removed,
    Absent,
    Skipped(String),
    LockLost,
}

#[allow(clippy::too_many_arguments)]
fn delete<W: Write>(
    state_dir: &Path,
    grant: &Grant,
    root: &str,
    names: &[String],
    dry_run: bool,
    remove_root: bool,
    expect_hashes: &HashMap<String, Hash>,
    expect_root_hash: Option<Hash>,
    forbid_file_id: Option<(u64, u64)>,
    lock_id: Option<&str>,
    output: &mut W,
) -> Result<(), Failure> {
    let checked_root = if remove_root {
        let checked = grant.check_path(root, Access::Write)?;
        legion_tools::fs::check_not_protected_tree(grant, &checked)?;
        if fs::symlink_metadata(&checked).is_ok_and(|meta| meta.file_type().is_dir()) {
            grant.check_tree(&checked)?;
        }
        checked
    } else {
        resolve_root(grant, root, Access::Write)?
    };
    if dry_run {
        return reply(output, &DeleteDone::default());
    }
    // Pin the move lock FIRST before checking that it is live, closing any race where the lock
    // could expire between the initial check and pinning.
    let _lock_pin = if let Some(lid) = lock_id {
        if !is_valid_lock_id(lid) {
            return Err(Failure::Reply(move_lock_lost_error()));
        }
        let pin = MoveLockPinGuard::acquire(state_dir, lid)
            .map_err(|err| Failure::Reply(io_error("pin move lock", state_dir, &err)))?;
        if !verify_move_lock_active(state_dir, lid, grant.principal(), true) {
            return Err(Failure::Reply(move_lock_lost_error()));
        }
        Some(pin)
    } else {
        None
    };

    let mut done = DeleteDone::default();
    let mut valid: Vec<(usize, String)> = Vec::with_capacity(names.len());
    for name in names {
        match legion_xfer::validate_relative_path(name) {
            Ok(normal) => valid.push((normal.matches('/').count(), normal)),
            Err(error) => done.skipped.push(SkippedEntry {
                path: name.clone(),
                reason: xfer_error(error).message,
            }),
        }
    }
    // Deepest first, so a directory's children are gone before it is.
    valid.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    valid.dedup();
    let lock_lost = busy(output, || {
        for (_, name) in valid {
            let expected = expect_hashes.get(&name).copied();
            match remove_one(state_dir, grant, &checked_root, &name, expected, lock_id) {
                RemoveOutcome::Removed => done.removed += 1,
                RemoveOutcome::Absent => {}
                RemoveOutcome::Skipped(reason) => {
                    done.skipped.push(SkippedEntry { path: name, reason })
                }
                RemoveOutcome::LockLost => return true,
            }
        }
        if remove_root {
            match remove_root_path(
                state_dir,
                grant,
                &checked_root,
                expect_root_hash,
                forbid_file_id,
                lock_id,
            ) {
                RemoveOutcome::Removed => done.removed += 1,
                RemoveOutcome::Absent => {}
                RemoveOutcome::Skipped(reason) => done.skipped.push(SkippedEntry {
                    path: checked_root.to_string_lossy().into_owned(),
                    reason,
                }),
                RemoveOutcome::LockLost => return true,
            }
        }
        false
    })?;
    if lock_lost {
        return Err(Failure::Reply(move_lock_lost_error()));
    }
    done.skipped.sort();
    reply(output, &done)
}

/// Removes one name under `root`, never following a symbolic link; says whether there was
/// anything to remove, why it was left, or whether the move lock was lost before unlinking.
fn remove_one(
    state_dir: &Path,
    grant: &Grant,
    root: &Path,
    name: &str,
    expected_hash: Option<Hash>,
    lock_id: Option<&str>,
) -> RemoveOutcome {
    let path = match named(grant, root, name, Access::Write) {
        Ok(path) => path,
        Err(Named::Missing) => return RemoveOutcome::Absent,
        Err(Named::Refused(reason)) => return RemoveOutcome::Skipped(reason),
    };
    if let Err(error) = legion_tools::fs::check_not_protected_tree(grant, &path) {
        return RemoveOutcome::Skipped(error.message);
    }
    if path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(legion_xfer::is_legion_internal_name)
    {
        return RemoveOutcome::Skipped("it is an internal Legion transfer file".to_owned());
    }
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return RemoveOutcome::Absent,
        Err(error) => return RemoveOutcome::Skipped(error.to_string()),
    };
    let kind = meta.file_type();
    if kind.is_file()
        && let Some(expected) = expected_hash
    {
        maybe_test_delete_hash_delay();
        let current = match legion_xfer::hash::hash_file(&path) {
            Ok(h) => h,
            Err(error) => return RemoveOutcome::Skipped(error.to_string()),
        };
        if current != expected {
            return RemoveOutcome::Skipped(
                "it changed after it was copied, so the source was kept".to_owned(),
            );
        }
    }
    // Check immediately before unlinking (after hashing!) that the move lock is still live on this
    // node and covers this exact path.
    if let Some(lid) = lock_id
        && !verify_move_lock_covers(state_dir, lid, grant.principal(), &path)
    {
        return RemoveOutcome::LockLost;
    }
    let removed = if kind.is_dir() {
        if let Err(error) = grant.check_tree(&path) {
            return RemoveOutcome::Skipped(error.message);
        }
        fs::remove_dir(&path).map_err(|error| {
            if fs::read_dir(&path).is_ok_and(|mut entries| entries.next().is_some()) {
                "it is a directory that still holds entries the transfer left alone".to_owned()
            } else {
                error.to_string()
            }
        })
    } else if kind.is_symlink() {
        // A link to a directory is a directory entry on Windows and is removed as one there.
        fs::remove_file(&path)
            .or_else(|error| fs::remove_dir(&path).map_err(|_| error))
            .map_err(|error| error.to_string())
    } else {
        fs::remove_file(&path)
            .map(|()| {
                // No listing names what an interrupted transfer to it left, so nobody else would
                // remove that, nor could the directory go.
                if legion_xfer::part_path(&path)
                    .is_ok_and(|part| grant.check_path(&part, Access::Write).is_ok())
                {
                    legion_xfer::remove_recorded_part(state_dir, &path);
                }
            })
            .map_err(|error| error.to_string())
    };
    match removed {
        Ok(()) => RemoveOutcome::Removed,
        Err(reason) => RemoveOutcome::Skipped(reason),
    }
}

/// Removes the source root itself (a single file, symlink, or now-empty directory) after checking
/// its hash when `expected_hash` is given, refusing if its filesystem identity matches
/// `forbid_file_id`, and verifying the move lock immediately before unlink.
fn remove_root_path(
    state_dir: &Path,
    grant: &Grant,
    path: &Path,
    expected_hash: Option<Hash>,
    forbid_file_id: Option<(u64, u64)>,
    lock_id: Option<&str>,
) -> RemoveOutcome {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return RemoveOutcome::Absent,
        Err(error) => return RemoveOutcome::Skipped(error.to_string()),
    };
    if let Some((forbid_dev, forbid_ino)) = forbid_file_id
        && let Ok(current_id) = symlink_file_identity(path)
        && current_id.dev == forbid_dev
        && current_id.ino == forbid_ino
    {
        return RemoveOutcome::Skipped(
            "source and destination refer to the same file, so the source was kept".to_owned(),
        );
    }
    let kind = meta.file_type();
    if kind.is_file() {
        if let Some(expected) = expected_hash {
            maybe_test_delete_hash_delay();
            let current = match legion_xfer::hash::hash_file(path) {
                Ok(h) => h,
                Err(error) => return RemoveOutcome::Skipped(error.to_string()),
            };
            if current != expected {
                return RemoveOutcome::Skipped(
                    "it changed after it was copied, so the source was kept".to_owned(),
                );
            }
        }
        if let Some(lid) = lock_id
            && !verify_move_lock_covers(state_dir, lid, grant.principal(), path)
        {
            return RemoveOutcome::LockLost;
        }
        match fs::remove_file(path) {
            Ok(()) => RemoveOutcome::Removed,
            Err(error) => RemoveOutcome::Skipped(error.to_string()),
        }
    } else if kind.is_dir() {
        if let Err(error) = grant.check_tree(path) {
            return RemoveOutcome::Skipped(error.message);
        }
        if let Some(lid) = lock_id
            && !verify_move_lock_covers(state_dir, lid, grant.principal(), path)
        {
            return RemoveOutcome::LockLost;
        }
        match fs::remove_dir(path) {
            Ok(()) => RemoveOutcome::Removed,
            Err(error) => {
                if fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some()) {
                    RemoveOutcome::Absent
                } else {
                    RemoveOutcome::Skipped(error.to_string())
                }
            }
        }
    } else if kind.is_symlink() {
        if let Some(lid) = lock_id
            && !verify_move_lock_covers(state_dir, lid, grant.principal(), path)
        {
            return RemoveOutcome::LockLost;
        }
        match fs::remove_file(path).or_else(|error| fs::remove_dir(path).map_err(|_| error)) {
            Ok(()) => RemoveOutcome::Removed,
            Err(error) => RemoveOutcome::Skipped(error.to_string()),
        }
    } else {
        RemoveOutcome::Skipped(
            "only files, directories, and symbolic links can be removed".to_owned(),
        )
    }
}

fn validate_probe_marker(marker: &str) -> Result<(), Failure> {
    let ok = marker.starts_with(".legion-move-probe-")
        && marker.ends_with(".tmp")
        && marker.len() <= 128
        && !marker.contains(['/', '\\', '\0'])
        && !marker.contains("..");
    if !ok {
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("Invalid move probe marker {marker:?}."),
        )));
    }
    Ok(())
}

fn create_private_marker(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

#[allow(clippy::too_many_arguments)]
fn probe_write<R: Read + Send + 'static, W: Write>(
    host: &Host,
    grant: &Grant,
    action: ProbeWriteAction,
    dir: &str,
    marker: Option<&str>,
    nearest_ancestor: bool,
    hold: bool,
    input: &mut Option<BufReader<R>>,
    output: &mut W,
) -> Result<(), Failure> {
    let state_dir = host.paths.state_dir();
    legion_xfer::sweep_abandoned_temps(state_dir, legion_xfer::PROBE_SWEEP_AGE);
    match action {
        ProbeWriteAction::Create => {
            let checked = grant.check_path(dir, Access::Write)?;
            let probe_dir = if fs::metadata(&checked).is_ok_and(|m| m.is_dir()) {
                checked
            } else if nearest_ancestor {
                let mut found = None;
                for anc in checked.ancestors().skip(1) {
                    if anc.as_os_str().is_empty() {
                        continue;
                    }
                    if fs::metadata(anc).is_ok_and(|m| m.is_dir()) {
                        if let Ok(allowed) = grant.check_path(anc, Access::Write) {
                            found = Some(allowed);
                        }
                        break;
                    }
                }
                match found {
                    Some(d) => d,
                    None => {
                        return reply(output, &ProbeReply::default());
                    }
                }
            } else {
                return reply(output, &ProbeReply::default());
            };

            let pid = std::process::id();
            let now_nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            for _ in 0..32 {
                let seq = STREAM_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let name = format!(".legion-move-probe-{pid}-{now_nanos:x}-{seq}.tmp");
                let marker_path = probe_dir.join(&name);
                grant.check_path(&marker_path, Access::Write)?;
                grant.check_create(&marker_path, CreateKind::File, true)?;
                match create_private_marker(&marker_path) {
                    Ok(file) => {
                        let locality = ProbeFsLocality::from(
                            legion_os::fs_kind::detect_fs_locality(&probe_dir),
                        );
                        let network_fs = match &locality {
                            ProbeFsLocality::Network(name) => Some(name.clone()),
                            _ => None,
                        };
                        if hold {
                            let owned =
                                legion_xfer::register_owned_temp(state_dir, &marker_path, &file);
                            drop(file);
                            let res = reply(
                                output,
                                &ProbeReply {
                                    dir: Some(probe_dir.to_string_lossy().into_owned()),
                                    marker: Some(name),
                                    exists: true,
                                    network_fs,
                                    fs_locality: Some(locality),
                                    ..ProbeReply::default()
                                },
                            );
                            let mut confirm_requested = false;
                            if res.is_ok()
                                && let Some(reader) = input.as_mut()
                            {
                                // Hold the marker for as long as the probe's pipe stays open.
                                // Never self-expire on a wall-clock timeout: the caller sends
                                // `"confirm\n"` after its `probe_read` finishes, or closes stdin
                                // on abort.
                                let mut line = String::new();
                                if let Ok(n) = reader.read_line(&mut line)
                                    && n > 0
                                    && line.trim() == "confirm"
                                {
                                    confirm_requested = true;
                                }
                            }
                            let still_held = owned
                                .as_ref()
                                .is_some_and(legion_xfer::OwnedTempGuard::matches_unmodified_probe);
                            if let Some(ref guard) = owned {
                                guard.remove_matching_probe();
                            }
                            drop(owned);
                            if res.is_ok() && confirm_requested {
                                return reply(output, &ProbeConfirm { held: still_held });
                            }
                            return res;
                        }
                        legion_xfer::record_probe_marker(state_dir, &marker_path, &file);
                        drop(file);
                        return reply(
                            output,
                            &ProbeReply {
                                dir: Some(probe_dir.to_string_lossy().into_owned()),
                                marker: Some(name),
                                exists: true,
                                network_fs,
                                fs_locality: Some(locality),
                                ..ProbeReply::default()
                            },
                        );
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        return Err(Failure::Reply(io_error("create", &marker_path, &err)));
                    }
                }
            }
            Err(Failure::Reply(ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "Could not create a unique move probe marker in {}.",
                    probe_dir.display()
                ),
            )))
        }
        ProbeWriteAction::Remove => {
            let marker = marker.ok_or_else(|| {
                Failure::Reply(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    "probe_write remove requires `marker`.",
                ))
            })?;
            validate_probe_marker(marker)?;
            let checked_dir = grant.check_path(dir, Access::Write)?;
            let marker_path = checked_dir.join(marker);
            grant.check_path(&marker_path, Access::Write)?;
            let _ = legion_xfer::remove_owned_probe_marker(state_dir, &marker_path);
            reply(
                output,
                &ProbeReply {
                    dir: None,
                    marker: None,
                    exists: false,
                    ..ProbeReply::default()
                },
            )
        }
        ProbeWriteAction::Behavior => {
            let checked_dir = grant.check_path(dir, Access::Write)?;
            if !fs::metadata(&checked_dir).is_ok_and(|m| m.is_dir()) {
                return reply(output, &ProbeReply::default());
            }
            let behavior = probe_dir_name_behavior(&checked_dir);
            reply(
                output,
                &ProbeReply {
                    dir: Some(checked_dir.to_string_lossy().into_owned()),
                    case_insensitive: Some(behavior.case_insensitive),
                    unicode_normalizing: Some(behavior.unicode_normalizing),
                    ..ProbeReply::default()
                },
            )
        }
    }
}

fn probe_read<W: Write>(
    grant: &Grant,
    dir: &str,
    marker: &str,
    subdirs: &[String],
    output: &mut W,
) -> Result<(), Failure> {
    validate_probe_marker(marker)?;
    let checked_dir = grant.check_path(dir, Access::Read)?;
    let root_marker = grant.check_path(checked_dir.join(marker), Access::Read)?;
    let mut exists = fs::symlink_metadata(&root_marker).is_ok();
    if !exists {
        for sub in subdirs {
            if let Ok(sub_path) = named(grant, &checked_dir, sub, Access::Read)
                && let Ok(sub_marker) = grant.check_path(sub_path.join(marker), Access::Read)
                && fs::symlink_metadata(&sub_marker).is_ok()
            {
                exists = true;
                break;
            }
        }
    }
    let locality = ProbeFsLocality::from(legion_os::fs_kind::detect_fs_locality(&checked_dir));
    let network_fs = match &locality {
        ProbeFsLocality::Network(name) => Some(name.clone()),
        _ => None,
    };
    reply(
        output,
        &ProbeReply {
            exists,
            network_fs,
            fs_locality: Some(locality),
            ..ProbeReply::default()
        },
    )
}

/// Extracts the caller's exact final entry name before `canonicalize` can rewrite its case or
/// Unicode normalization on case-insensitive or normalizing filesystems. Falls back to the checked
/// path's final component when `raw` does not name an explicit entry (e.g. ends with `.`, `..`, or
/// `~`).
fn requested_entry_name(raw: &str, checked: &Path, windows_separators: bool) -> Option<OsString> {
    let trimmed = if windows_separators {
        raw.trim_end_matches(['/', '\\'])
    } else {
        raw.trim_end_matches('/')
    };
    let tail = if windows_separators {
        trimmed.rsplit(['/', '\\']).next().unwrap_or("")
    } else {
        trimmed.rsplit('/').next().unwrap_or("")
    };
    let explicit = !tail.is_empty()
        && tail != "."
        && tail != ".."
        && tail != "~"
        && !(windows_separators && tail.ends_with(':'));
    if explicit {
        Some(OsString::from(tail))
    } else {
        checked.file_name().map(OsStr::to_os_string)
    }
}

fn perform_recoverable_two_step_rename(
    state_dir: &Path,
    grant: &Grant,
    from_parent: &Path,
    from_name: &OsStr,
    to_name: &OsStr,
    create_kind: CreateKind,
) -> Result<(), Failure> {
    let from_path = from_parent.join(from_name);
    let to_path = from_parent.join(to_name);
    let pid = std::process::id();
    let mut temp_name = None;
    for _ in 0..32 {
        let seq = STREAM_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate_name = visible_rename_temp_name(from_name, pid, seq);
        let candidate_path = from_parent.join(&candidate_name);
        if fs::symlink_metadata(&candidate_path).is_err() {
            temp_name = Some(candidate_name);
            break;
        }
    }
    let temp_name = temp_name.ok_or_else(|| {
        Failure::Reply(ErrorBody::new(
            ErrorCode::Failed,
            "Could not allocate a temporary name for rename.",
        ))
    })?;
    let temp_path = from_parent.join(&temp_name);
    let temp_checked = grant.check_path(&temp_path, Access::Write)?;
    grant.check_create(&temp_checked, create_kind, false)?;

    let renames_dir = pending_renames_dir(state_dir);
    fs::create_dir_all(&renames_dir)
        .map_err(|err| Failure::Reply(io_error("create", &renames_dir, &err)))?;
    let key = rename_intent_key(from_parent, &temp_name);
    let lock_path = renames_dir.join(format!("{key}.lock"));
    let intent_path = renames_dir.join(format!("{key}.json"));
    let intent_lock = legion_xfer::try_lock_state_file(&lock_path)
        .map_err(xfer_error)?
        .ok_or_else(|| {
            Failure::Reply(ErrorBody::new(
                ErrorCode::Conflict,
                "Another rename is already in progress for this entry.",
            ))
        })?;
    let intent = PendingRenameIntent {
        parent: from_parent.to_string_lossy().into_owned(),
        from_name: from_name.to_string_lossy().into_owned(),
        temp_name: temp_name.clone(),
        to_name: to_name.to_string_lossy().into_owned(),
    };
    let intent_bytes = serde_json::to_vec(&intent).map_err(|err| {
        Failure::Reply(ErrorBody::new(
            ErrorCode::Internal,
            format!("Could not serialize rename recovery record: {err}."),
        ))
    })?;
    write_atomic(&intent_path, &intent_bytes, WriteOptions::with_mode(0o600)).map_err(|err| {
        Failure::Reply(ErrorBody::new(
            ErrorCode::Failed,
            format!("Could not write rename recovery record: {err}."),
        ))
    })?;

    if let Err(err) = move_no_replace_safe(state_dir, &from_path, &temp_path) {
        let _ = fs::remove_file(&intent_path);
        legion_xfer::unlink_held_lock(&lock_path, intent_lock);
        return Err(Failure::Reply(io_error("rename", &temp_path, &err)));
    }
    if let Err(err) = move_no_replace_safe(state_dir, &temp_path, &to_path) {
        // Never use a replacing rename for rollback: if a new entry appeared at `from_path`, keep
        // `temp_path` and the pending rename intent intact and report where the original entry is.
        if move_no_replace_safe(state_dir, &temp_path, &from_path).is_ok() {
            let _ = fs::remove_file(&intent_path);
            legion_xfer::unlink_held_lock(&lock_path, intent_lock);
            return Err(Failure::Reply(io_error("rename", &to_path, &err)));
        }
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::Conflict,
            format!(
                "Could not finish renaming {} to {} ({err}), and {} could not be restored without overwriting an existing entry; the original entry was kept at {}.",
                from_path.display(),
                to_path.display(),
                from_path.display(),
                temp_path.display(),
            ),
        )));
    }
    let _ = fs::remove_file(&intent_path);
    legion_xfer::unlink_held_lock(&lock_path, intent_lock);
    Ok(())
}

fn rename_same_file<W: Write>(
    host: &Host,
    grant: &Grant,
    from: &str,
    to: &str,
    output: &mut W,
) -> Result<(), Failure> {
    rename_same_file_with_behavior(host, grant, from, to, output, None)
}

fn rename_same_file_with_behavior<W: Write>(
    host: &Host,
    grant: &Grant,
    from: &str,
    to: &str,
    output: &mut W,
    behavior_override: Option<FsNameBehavior>,
) -> Result<(), Failure> {
    // Authorised as `fs.move` and subjected to the exact same path, `paths`, and protected-tree
    // checks as `fs.move`.
    let (from_checked, to_checked) = legion_tools::fs::check_move_paths(grant, from, to)?;
    let state_dir = host.paths.state_dir();
    if let Some(parent) = from_checked.parent() {
        recover_pending_renames_checked(
            state_dir,
            Some(RenameRecoveryScope::ExactDir(parent)),
            |p, intent| can_write_rename_intent(grant, p, intent),
        );
    }

    let (Some(from_parent), Some(to_parent)) = (from_checked.parent(), to_checked.parent()) else {
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "Cannot rename a filesystem root.",
        )));
    };
    let (Some(from_name), Some(to_name)) = (
        requested_entry_name(from, &from_checked, cfg!(windows)),
        requested_entry_name(to, &to_checked, cfg!(windows)),
    ) else {
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "Cannot rename a filesystem root.",
        )));
    };
    let from_path = from_parent.join(&from_name);
    let to_path = to_parent.join(&to_name);

    let from_meta = fs::symlink_metadata(&from_path)
        .map_err(|err| Failure::Reply(io_error("inspect", &from_path, &err)))?;
    let create_kind = if from_meta.file_type().is_symlink() {
        CreateKind::Symlink
    } else if from_meta.is_dir() {
        CreateKind::Dir
    } else {
        CreateKind::File
    };
    grant.check_create(&to_checked, create_kind, false)?;
    let from_id = symlink_file_identity(&from_path)
        .map_err(|err| Failure::Reply(io_error("inspect", &from_path, &err)))?;
    let (same_file, to_is_symlink) = match fs::symlink_metadata(&to_path) {
        Ok(to_meta) => {
            let to_id = symlink_file_identity(&to_path)
                .map_err(|err| Failure::Reply(io_error("inspect", &to_path, &err)))?;
            (from_id.same_file(&to_id), to_meta.file_type().is_symlink())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => (false, false),
        Err(err) => return Err(Failure::Reply(io_error("inspect", &to_path, &err))),
    };
    let from_parent_id = file_identity(from_parent)
        .map_err(|err| Failure::Reply(io_error("inspect", from_parent, &err)))?;
    let to_parent_id = file_identity(to_parent)
        .map_err(|err| Failure::Reply(io_error("inspect", to_parent, &err)))?;
    if !from_parent_id.same_file(&to_parent_id) {
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "Source and destination are not in the same directory.",
        )));
    }

    let either_symlink = from_meta.file_type().is_symlink() || to_is_symlink;
    let fs_behavior = behavior_override.unwrap_or_else(|| probe_dir_name_behavior(from_parent));
    let decision = classify_same_entry(
        Some(from_parent_id),
        Some(to_parent_id),
        &from_name,
        &to_name,
        same_file,
        either_symlink,
        fs_behavior,
    );
    // Stream `rename` is strictly limited to same-entry case or Unicode-normalization renames.
    // Every other rename (including arbitrary moves of distinct files) is refused here so callers
    // must use `fs.move` or the full transfer path.
    if decision != SameEntryDecision::CaseOrNormalizationRename {
        let message = match decision {
            SameEntryDecision::SameEntryNoOp => {
                format!("Cannot rename {} onto itself.", from_path.display())
            }
            SameEntryDecision::RefuseSameFileAlias => format!(
                "Cannot rename {} onto {} because they are different links to the same entry.",
                from_path.display(),
                to_path.display()
            ),
            SameEntryDecision::DistinctEntries => format!(
                "Stream rename only renames an entry's letter case or Unicode spelling in place; {} and {} are not the same entry.",
                from_path.display(),
                to_path.display()
            ),
            SameEntryDecision::CaseOrNormalizationRename => unreachable!(),
        };
        return Err(Failure::Reply(
            ErrorBody::new(ErrorCode::InvalidArgs, message)
                .with_hint("Use fs.move or fs.transfer to move distinct paths."),
        ));
    }

    // Try a direct rename first (succeeds in one kernel operation on modern APFS, NTFS, and most
    // folding filesystems). Fall back to the recoverable visible two-step route ONLY when the
    // direct rename leaves the old spelling in place or reports an error leaving `from` intact.
    let direct_ok = fs::rename(&from_path, &to_path).is_ok()
        && directory_contains_exact_name(from_parent, &to_name).unwrap_or(false);
    if !direct_ok {
        perform_recoverable_two_step_rename(
            state_dir,
            grant,
            from_parent,
            &from_name,
            &to_name,
            create_kind,
        )?;
    }

    #[cfg(unix)]
    if let Ok(dir_handle) = fs::File::open(from_parent) {
        let _ = dir_handle.sync_all();
    }

    // Verify by listing the directory and comparing entry name bytes (not `exists()`) that the
    // directory now holds the exact spelling the caller requested.
    if let Ok(found) = directory_contains_exact_name(from_parent, &to_name)
        && !found
    {
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "The filesystem did not store the renamed entry with the exact requested name {}.",
                to_path.display()
            ),
        )));
    }
    update_favorites_after_stream_rename(host, &from_path, &to_path, from, to, from_meta.is_dir());
    reply(output, &RenameDone { ok: true })
}

fn update_favorites_after_stream_rename(
    host: &Host,
    from: &Path,
    to: &Path,
    raw_from: &str,
    raw_to: &str,
    is_dir: bool,
) {
    let report = match legion_tools::fav::apply_path_change_with_aliases_blocking(
        &host.paths,
        &host.name,
        legion_tools::fav::PathChange::Moved {
            from: from.to_string_lossy().into_owned(),
            to: to.to_string_lossy().into_owned(),
            is_dir,
        },
        Some(legion_tools::fav::PathChange::Moved {
            from: raw_from.to_owned(),
            to: raw_to.to_owned(),
            is_dir,
        }),
    ) {
        Ok(report) => report,
        Err(err) => {
            let _ = writeln!(
                io::stderr(),
                "legion stream: failed to update favourites after rename: {}",
                err.message
            );
            return;
        }
    };
    if report.total_changed() == 0 {
        return;
    }
    let Some(node) = host.node().cloned() else {
        return;
    };
    let fut = legion_tools::fav::push_favorites_to_fleet(&node, Door::Stream, None, None);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.block_on(fut);
    } else if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        rt.block_on(fut);
    }
}

/// Default lease for stream `lock` calls before automatic expiry unless renewed (`renew\n`).
const MOVE_LOCK_DEFAULT_LEASE: Duration = Duration::from_secs(10);

/// Minimum and maximum caller-requested lease durations. A live holder that keeps renewing its
/// pipe never loses its lock (no total-hold cap).
const MOVE_LOCK_MIN_LEASE: Duration = Duration::from_millis(50);
const MOVE_LOCK_MAX_LEASE: Duration = Duration::from_secs(60);

/// Maximum number of concurrent move locks one principal may hold across all streams on a node.
const MAX_LOCKS_PER_PRINCIPAL: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MoveLockMeta {
    #[serde(default)]
    lock_id: String,
    principal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    expires_at_ms: u64,
}

fn default_move_lock_lease() -> Duration {
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("LEGION_TEST_MOVE_LOCK_LEASE_MS")
        && let Ok(ms) = raw.parse::<u64>()
    {
        return Duration::from_millis(ms).clamp(MOVE_LOCK_MIN_LEASE, MOVE_LOCK_MAX_LEASE);
    }
    MOVE_LOCK_DEFAULT_LEASE
}

fn generate_lock_id() -> Result<String, Failure> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|err| {
        Failure::Reply(ErrorBody::new(
            ErrorCode::Internal,
            format!("Could not generate move lock id: {err}."),
        ))
    })?;
    let mut hex = String::with_capacity(32);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn is_valid_lock_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn move_lock_id_path(state_dir: &Path, lock_id: &str) -> PathBuf {
    state_dir
        .join("xfer")
        .join("move-lock")
        .join(format!("id-{lock_id}.lock"))
}

fn move_lock_pins_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("xfer").join("move-lock-pins")
}

static MOVE_LOCK_PIN_SEQ: AtomicU64 = AtomicU64::new(0);

fn active_in_process_pins() -> &'static Mutex<HashMap<String, usize>> {
    static MAP: std::sync::OnceLock<Mutex<HashMap<String, usize>>> = std::sync::OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Pins a move lock while a destructive operation (`delete`) carrying its `lock_id` executes on
/// this node, preventing the lock holder from expiring the lock until `delete` finishes.
struct MoveLockPinGuard {
    lock_id: String,
    pin_path: PathBuf,
    pin_file: Option<fs::File>,
}

impl MoveLockPinGuard {
    fn acquire(state_dir: &Path, lock_id: &str) -> io::Result<Self> {
        let dir = move_lock_pins_dir(state_dir);
        fs::create_dir_all(&dir)?;
        let pid = std::process::id();
        let seq = MOVE_LOCK_PIN_SEQ.fetch_add(1, Ordering::Relaxed);
        let pin_path = dir.join(format!("{lock_id}.{pid}.{seq}.pin"));
        let pin_file = legion_xfer::try_lock_state_file(&pin_path)
            .map_err(|err| io::Error::other(err.to_string()))?
            .ok_or_else(|| io::Error::other("could not acquire move lock pin file"))?;
        if let Ok(mut map) = active_in_process_pins().lock() {
            *map.entry(lock_id.to_owned()).or_insert(0) += 1;
        }
        Ok(Self {
            lock_id: lock_id.to_owned(),
            pin_path,
            pin_file: Some(pin_file),
        })
    }
}

impl Drop for MoveLockPinGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = active_in_process_pins().lock()
            && let Some(count) = map.get_mut(&self.lock_id)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.lock_id);
            }
        }
        if let Some(file) = self.pin_file.take() {
            legion_xfer::unlink_held_lock(&self.pin_path, file);
        }
    }
}

/// Removes dead unlocked `.pin` files left behind in `move-lock-pins/` if a `delete` worker was
/// killed with `SIGKILL` before its [`MoveLockPinGuard`] could drop. Never touches live pins whose
/// OS lock is still held.
fn sweep_dead_move_lock_pins(state_dir: &Path) {
    let dir = move_lock_pins_dir(state_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(OsStr::to_str) != Some("pin") {
            continue;
        }
        let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        if file.try_lock().is_ok() {
            legion_xfer::unlink_held_lock(&path, file);
        }
    }
}

/// Returns `true` while any live `delete` operation on this node holds a pin for `lock_id`,
/// sweeping any dead unlocked `.pin` leftovers it encounters.
fn has_active_move_lock_pin(state_dir: &Path, lock_id: &str) -> bool {
    if active_in_process_pins()
        .lock()
        .is_ok_and(|map| map.get(lock_id).copied().unwrap_or(0) > 0)
    {
        return true;
    }
    let dir = move_lock_pins_dir(state_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    let prefix = format!("{lock_id}.");
    let mut found = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".pin") {
            continue;
        }
        let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        match file.try_lock() {
            Ok(()) => {
                // Dead leftover from a crashed `delete`: sweep cleanly.
                legion_xfer::unlink_held_lock(&path, file);
            }
            Err(_) => {
                found = true;
            }
        }
    }
    found
}

fn is_lock_file_held(lock_path: &Path) -> bool {
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
    else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            drop(file);
            false
        }
        Err(_) => true,
    }
}

/// Verifies that `lock_id` is currently held on this node by `principal`. When `check_expiry` is
/// `true` (on initial entry to `delete`), also requires the recorded lease expiry to lie in the
/// future so a resumed process cannot sneak past an already-expired lease before the lock thread
/// observes its deadline.
fn verify_move_lock_active(
    state_dir: &Path,
    lock_id: &str,
    principal: &str,
    check_expiry: bool,
) -> bool {
    if !is_valid_lock_id(lock_id) {
        return false;
    }
    let id_lock_path = move_lock_id_path(state_dir, lock_id);
    if !is_lock_file_held(&id_lock_path) {
        return false;
    }
    let Some(meta) = read_lock_meta(&id_lock_path) else {
        return false;
    };
    if meta.lock_id != lock_id || meta.principal != principal {
        return false;
    }
    if check_expiry && meta.expires_at_ms <= now_unix_ms() {
        return false;
    }
    true
}

/// Verifies immediately before unlinking `path` that `lock_id` is still live on this node, belongs
/// to `principal`, and actively locks `path`.
fn verify_move_lock_covers(state_dir: &Path, lock_id: &str, principal: &str, path: &Path) -> bool {
    if !verify_move_lock_active(state_dir, lock_id, principal, false) {
        return false;
    }
    let target_lock_path = legion_xfer::move_lock_state_path(state_dir, path);
    if !is_lock_file_held(&target_lock_path) {
        return false;
    }
    let Some(meta) = read_lock_meta(&target_lock_path) else {
        return false;
    };
    meta.lock_id == lock_id && meta.principal == principal
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Sibling metadata file (`<key>.meta`) paired with a move-lock `<key>.lock` file. Stored
/// separately from the locked file because Windows enforces mandatory byte-range locks that
/// prevent other processes from reading a locked `.lock` file.
fn move_lock_meta_path(lock_path: &Path) -> PathBuf {
    lock_path.with_extension("meta")
}

/// Writes ephemeral move-lock metadata (`<key>.meta`) atomically without fsyncing: move locks are
/// scoped to the holding process and vanish on exit or reboot, so calling `sync_all()` per path
/// adds seconds of NTFS flush latency on Windows (especially for 256-path batches) with no
/// durability benefit. Uses a sibling temp file + rename so concurrent readers never observe a
/// half-written JSON object.
fn write_lock_meta(lock_path: &Path, meta: &MoveLockMeta) {
    static META_SEQ: AtomicU64 = AtomicU64::new(0);
    let Ok(bytes) = serde_json::to_vec(meta) else {
        return;
    };
    let meta_path = move_lock_meta_path(lock_path);
    let seq = META_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{seq}",
        meta_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("lock"),
        std::process::id()
    );
    let tmp_path = meta_path.with_file_name(tmp_name);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if opts
        .open(&tmp_path)
        .and_then(|mut f| f.write_all(&bytes))
        .is_err()
    {
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    let mut renamed = false;
    for attempt in 0..5 {
        match fs::rename(&tmp_path, &meta_path) {
            Ok(()) => {
                renamed = true;
                break;
            }
            Err(_) if attempt < 4 => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break,
        }
    }
    if !renamed {
        let _ = fs::remove_file(&tmp_path);
    }
}

fn read_lock_meta(lock_path: &Path) -> Option<MoveLockMeta> {
    let bytes = fs::read(move_lock_meta_path(lock_path)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Drops acquired move locks cleanly by removing each sibling `.meta` and `.lock` file so normal
/// release, lease expiry, or partial-acquisition failure leaves zero stale lock files behind.
struct HeldLockFiles {
    files: Vec<(PathBuf, fs::File)>,
}

impl HeldLockFiles {
    fn new(cap: usize) -> Self {
        Self {
            files: Vec::with_capacity(cap),
        }
    }

    fn push(&mut self, path: PathBuf, file: fs::File) {
        self.files.push((path, file));
    }

    fn update_expiry(
        &mut self,
        lock_id: &str,
        principal: &str,
        job_id: Option<&str>,
        expires_at_ms: u64,
    ) {
        let Some((id_lock_path, _)) = self.files.first() else {
            return;
        };
        let meta = MoveLockMeta {
            lock_id: lock_id.to_owned(),
            principal: principal.to_owned(),
            job_id: job_id.map(str::to_owned),
            expires_at_ms,
        };
        // Only `id-<lock_id>.meta` carries the authoritative lease deadline checked by `delete`;
        // per-path `.meta` files record immutable holder/lock_id ownership.
        write_lock_meta(id_lock_path, &meta);
    }
}

impl Drop for HeldLockFiles {
    fn drop(&mut self) {
        for (path, file) in self.files.drain(..).rev() {
            let _ = fs::remove_file(move_lock_meta_path(&path));
            legion_xfer::unlink_held_lock(&path, file);
        }
    }
}

/// Clock and wait abstraction for [`hold_locks_loop`] so unit tests drive lease renewal, pinning,
/// and expiry deterministically without short wall-clock sleeps.
trait LockClock {
    fn now(&self) -> Duration;
    fn wait_cmd(
        &self,
        rx: &Receiver<String>,
        timeout: Duration,
    ) -> Result<String, RecvTimeoutError>;
}

struct RealLockClock {
    started: Instant,
}

impl RealLockClock {
    fn new() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl LockClock for RealLockClock {
    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    fn wait_cmd(
        &self,
        rx: &Receiver<String>,
        timeout: Duration,
    ) -> Result<String, RecvTimeoutError> {
        rx.recv_timeout(timeout)
    }
}

/// Holds `locks` on this stream until the caller sends `"release\n"`, closes stdin, or lets the
/// lease expire without an active `delete` pin. Every `"renew\n"` receives `{"status":"held"}`;
/// an unpinned lease expiry drops `locks`, replies `{"status":"lost"}`, and returns.
#[allow(clippy::too_many_arguments)]
fn hold_locks_loop<W: Write>(
    clock: &impl LockClock,
    state_dir: &Path,
    lock_id: &str,
    principal: &str,
    job_id: Option<&str>,
    lease: Duration,
    locks: HeldLockFiles,
    rx: &Receiver<String>,
    output: &mut W,
) {
    let mut locks = Some(locks);
    let mut lease_deadline = clock.now().saturating_add(lease);
    let lease_ms = u64::try_from(lease.as_millis()).unwrap_or(10_000);
    let pin_poll = lease.min(Duration::from_millis(50));

    loop {
        let now = clock.now();
        let wait = if now >= lease_deadline {
            if has_active_move_lock_pin(state_dir, lock_id) {
                // Pinned by a running `delete`: keep holding and refresh metadata so observers see
                // the lock stays live until `delete` finishes.
                lease_deadline = now.saturating_add(pin_poll);
                if let Some(ref mut held) = locks {
                    held.update_expiry(
                        lock_id,
                        principal,
                        job_id,
                        now_unix_ms().saturating_add(lease_ms),
                    );
                }
                pin_poll
            } else {
                // Lease expired without any active pin: drop all locks immediately and tell the
                // caller the lock was lost.
                locks.take();
                let _ = reply(
                    output,
                    &LockRenewReply {
                        status: "lost".to_owned(),
                    },
                );
                return;
            }
        } else {
            lease_deadline.saturating_sub(now)
        };

        match clock.wait_cmd(rx, wait) {
            Ok(cmd) if cmd == "renew" => {
                lease_deadline = clock.now().saturating_add(lease);
                if let Some(ref mut held) = locks {
                    held.update_expiry(
                        lock_id,
                        principal,
                        job_id,
                        now_unix_ms().saturating_add(lease_ms),
                    );
                }
                if reply(
                    output,
                    &LockRenewReply {
                        status: "held".to_owned(),
                    },
                )
                .is_err()
                {
                    return;
                }
            }
            Ok(_) | Err(RecvTimeoutError::Disconnected) => {
                // Explicit `"release\n"`, unknown control line, or closed pipe: release cleanly.
                return;
            }
            Err(RecvTimeoutError::Timeout) => {
                // Loop top re-checks `clock.now() >= lease_deadline` and active pins.
            }
        }
    }
}

/// Sweeps any unlocked `.lock` files (and orphaned `.meta` files) in `<state_dir>/xfer/move-lock/`
/// immediately and counts how many currently live target locks are held by `principal`.
fn sweep_and_count_principal_locks(state_dir: &Path, principal: &str) -> usize {
    let dir = state_dir.join("xfer").join("move-lock");
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut held_by_principal = 0usize;
    let mut meta_candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        match path.extension().and_then(OsStr::to_str) {
            Some("meta") => {
                meta_candidates.push(path);
                continue;
            }
            Some("lock") => {}
            _ => continue,
        }
        let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(&path) else {
            continue;
        };
        match file.try_lock() {
            Ok(()) => {
                // Unlocked leftover (for example after SIGKILL): remove cleanly.
                let _ = fs::remove_file(move_lock_meta_path(&path));
                legion_xfer::unlink_held_lock(&path, file);
            }
            Err(_) => {
                // Skip `id-*.lock` registry entries when counting per-target quota.
                let is_id_entry = path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|n| n.starts_with("id-"));
                if !is_id_entry
                    && let Some(meta) = read_lock_meta(&path)
                    && meta.principal == principal
                {
                    held_by_principal += 1;
                }
            }
        }
    }
    for meta_path in meta_candidates {
        if !meta_path.with_extension("lock").exists() {
            let _ = fs::remove_file(&meta_path);
        }
    }
    sweep_dead_move_lock_pins(state_dir);
    held_by_principal
}

/// Acquires exclusive per-path move locks in `<state_dir>/xfer/move-lock/` in deterministic sorted
/// path order, enforces a per-principal lock limit, returns an unguessable `lock_id` plus live
/// metadata ONLY for paths the caller may read (`fs.read`), and holds the locks for as long as the
/// pipe stays open and renews (or while pinned by a running `delete`).
#[allow(clippy::too_many_arguments)]
fn lock_paths<R: Read + Send + 'static, W: Write>(
    host: &Host,
    grant: &Grant,
    pairing_id: Option<&str>,
    paths: &[String],
    lease_ms: Option<u64>,
    job_id: Option<&str>,
    input: &mut Option<BufReader<R>>,
    output: &mut W,
) -> Result<(), Failure> {
    if paths.is_empty() || paths.len() > MAX_LOCKS_PER_PRINCIPAL {
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!(
                "lock requires between 1 and {MAX_LOCKS_PER_PRINCIPAL} paths, and {} were given.",
                paths.len()
            ),
        )));
    }
    let lease = lease_ms
        .map(|ms| Duration::from_millis(ms).clamp(MOVE_LOCK_MIN_LEASE, MOVE_LOCK_MAX_LEASE))
        .unwrap_or_else(default_move_lock_lease);
    let mut checked_pairs: Vec<(String, PathBuf)> = Vec::with_capacity(paths.len());
    for raw in paths {
        let checked = grant.check_path(raw, Access::Write)?;
        checked_pairs.push((raw.clone(), checked));
    }
    // Sort unique lock targets in deterministic byte order before taking any lock so concurrent
    // moves on this node can never deadlock.
    let mut lock_targets: Vec<PathBuf> = checked_pairs.iter().map(|(_, p)| p.clone()).collect();
    lock_targets.sort_by(|a, b| {
        a.as_os_str()
            .as_encoded_bytes()
            .cmp(b.as_os_str().as_encoded_bytes())
    });
    lock_targets.dedup();

    let state_dir = host.paths.state_dir();
    let held_count = sweep_and_count_principal_locks(state_dir, grant.principal());
    if held_count + lock_targets.len() > MAX_LOCKS_PER_PRINCIPAL {
        return Err(Failure::Reply(
            ErrorBody::new(
                ErrorCode::Busy,
                format!(
                    "{} already holds {held_count} move locks (limit {MAX_LOCKS_PER_PRINCIPAL}).",
                    grant.principal()
                ),
            )
            .with_hint(
                "Release existing locks or wait for their lease to expire before acquiring more.",
            ),
        ));
    }

    let lock_id = generate_lock_id()?;
    let lease_ms_u64 = u64::try_from(lease.as_millis()).unwrap_or(10_000);
    let initial_expiry_ms = now_unix_ms().saturating_add(lease_ms_u64);
    let meta = MoveLockMeta {
        lock_id: lock_id.clone(),
        principal: grant.principal().to_owned(),
        job_id: job_id.map(str::to_owned),
        expires_at_ms: initial_expiry_ms,
    };

    let mut locks = HeldLockFiles::new(lock_targets.len() + 1);
    let id_lock_path = move_lock_id_path(state_dir, &lock_id);
    match legion_xfer::try_lock_state_file(&id_lock_path) {
        Ok(Some(file)) => {
            write_lock_meta(&id_lock_path, &meta);
            locks.push(id_lock_path, file);
        }
        Ok(None) => {
            return Err(Failure::Reply(ErrorBody::new(
                ErrorCode::Conflict,
                "Move lock id collided; retry the transfer.",
            )));
        }
        Err(err) => return Err(Failure::Reply(xfer_error(err))),
    }

    for target in &lock_targets {
        let lock_path = legion_xfer::move_lock_state_path(state_dir, target);
        match legion_xfer::try_lock_state_file(&lock_path) {
            Ok(Some(file)) => {
                write_lock_meta(&lock_path, &meta);
                locks.push(lock_path, file);
            }
            Ok(None) => {
                let holder_info = read_lock_meta(&lock_path).and_then(|holder| {
                    let allowed = match holder.job_id.as_deref() {
                        Some(jid) => legion_tools::job::can_principal_see_job(
                            &host.paths,
                            grant,
                            pairing_id,
                            jid,
                        ),
                        None => holder.principal == grant.principal() || grant.roots().is_none(),
                    };
                    allowed.then_some(holder)
                });
                drop(locks);
                let mut err = match holder_info {
                    Some(holder) => {
                        let who = match holder.job_id.as_deref() {
                            Some(jid) => format!("job {jid} ({})", holder.principal),
                            None => holder.principal.clone(),
                        };
                        ErrorBody::new(
                            ErrorCode::Conflict,
                            format!(
                                "Another move or transfer ({who}) is currently finalizing {}.",
                                target.display()
                            ),
                        )
                        .with_details(json!({
                            "holder": holder.principal,
                            "job_id": holder.job_id,
                        }))
                    }
                    None => ErrorBody::new(
                        ErrorCode::Conflict,
                        format!(
                            "Another move or transfer is currently finalizing {}.",
                            target.display()
                        ),
                    ),
                };
                err = err.with_hint("Run the transfer again in a moment.");
                return Err(Failure::Reply(err));
            }
            Err(err) => {
                drop(locks);
                return Err(Failure::Reply(xfer_error(err)));
            }
        }
    }

    // Only return metadata that the caller could obtain from `stat` with its own `fs.read` rights.
    // A write-only role receives no existence, kind, size, mtime, or inode details.
    let read_grant = ConfigStore::new(host.paths.config_dir())
        .get::<Policy>()
        .ok()
        .and_then(|policy| {
            policy
                .authorize_name(
                    grant.principal(),
                    "fs.read",
                    Some(Effect::Read),
                    &host.paths,
                )
                .ok()
        });

    let mut entries = Vec::new();
    if let Some(ref rg) = read_grant {
        entries.reserve(checked_pairs.len());
        for (raw, checked) in &checked_pairs {
            if rg.check_path(raw, Access::Read).is_err() {
                continue;
            }
            let entry = match fs::symlink_metadata(checked) {
                Ok(meta) => {
                    let ft = meta.file_type();
                    let kind = if ft.is_file() {
                        "file"
                    } else if ft.is_dir() {
                        "dir"
                    } else if ft.is_symlink() {
                        "symlink"
                    } else {
                        "other"
                    };
                    let link_target = if ft.is_symlink() {
                        fs::read_link(checked)
                            .ok()
                            .map(|t| t.to_string_lossy().into_owned())
                    } else {
                        None
                    };
                    LockEntry {
                        path: raw.clone(),
                        exists: true,
                        kind: kind.to_owned(),
                        file_id: symlink_file_identity(checked).ok(),
                        size: if ft.is_file() { meta.len() } else { 0 },
                        mtime: meta.modified().ok().map(Timestamp::from_system_time),
                        link_target,
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => LockEntry {
                    path: raw.clone(),
                    exists: false,
                    kind: "missing".to_owned(),
                    ..LockEntry::default()
                },
                Err(err) => {
                    drop(locks);
                    return Err(Failure::Reply(io_error("inspect", checked, &err)));
                }
            };
            entries.push(entry);
        }
    }

    reply(
        output,
        &LockReady {
            locked: true,
            lock_id: lock_id.clone(),
            lease_ms: lease_ms_u64,
            entries,
        },
    )?;

    if let Some(mut reader) = input.take() {
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut line_buf = Vec::new();
            loop {
                line_buf.clear();
                match reader.read_until(b'\n', &mut line_buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line_buf).trim().to_owned();
                        let keep_going = text == "renew";
                        if tx.send(text).is_err() || !keep_going {
                            break;
                        }
                    }
                }
            }
        });
        let clock = RealLockClock::new();
        hold_locks_loop(
            &clock,
            state_dir,
            &lock_id,
            grant.principal(),
            job_id,
            lease,
            locks,
            &rx,
            output,
        );
    }
    Ok(())
}

/// Runs `work` on a thread of its own and says `{"busy": true}` every [`HEARTBEAT`] until it is
/// done, so a reader waiting for the next line knows the operation is at work, not stuck.
fn busy<W: Write, T: Send>(output: &mut W, work: impl FnOnce() -> T + Send) -> Result<T, Failure> {
    std::thread::scope(|scope| {
        let (done, finished) = mpsc::channel();
        scope.spawn(move || {
            let _ = done.send(work());
        });
        wait_for(&finished, output)
    })
}

/// Like [`busy`], for work that reads the operation's input: a dedicated reader thread passes the
/// input on in chunks (`limit` bytes at most, or to its end) while the work runs on its own, and
/// this thread waits for `work` (writing `{"busy": true}` every [`HEARTBEAT`]). Decoupling the
/// input reader from the scoped worker guarantees that a stalled sender (0 B/s) never blocks
/// mid-stream revocation: once `work` detects revocation on its 2-second timer and exits, this
/// function returns immediately so `serve` can write the `denied` reply and close the stream.
fn feed<R: Read + Send + 'static, W: Write, T: Send>(
    input: &mut Option<BufReader<R>>,
    limit: Option<u64>,
    output: &mut W,
    check: Option<StreamAuthCheck>,
    work: impl FnOnce(Fed) -> T + Send,
) -> Result<T, Failure> {
    feed_while_wanted(input, limit, output, check, HEARTBEAT, None, |fed, _| {
        work(fed)
    })
}

/// What work that [`feed_while_wanted`] runs knows about the end that waits for its answer.
#[derive(Clone)]
struct Listener {
    /// Set when a line could not be written.
    lost: Arc<AtomicBool>,
    /// Cancelled when the other end is seen to close the stream.
    client_gone: Option<CancellationToken>,
    /// Asks the thread that writes to say something now, and to answer whether that went well.
    asks: mpsc::Sender<mpsc::Sender<()>>,
}

impl Listener {
    /// Fails once the other end is known to be gone.
    fn check(&self) -> io::Result<()> {
        let closed = self
            .client_gone
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled);
        if closed || self.lost.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "whoever sent the file went away before it was in place",
            ));
        }
        Ok(())
    }

    /// Like [`Self::check`], but finds out, by writing a line: that the last one could be written
    /// says nothing about now, however short ago that was.
    fn ask(&self) -> io::Result<()> {
        let (answer, answered) = mpsc::channel();
        // No answer means that the thread stopped writing, which it notes before it does.
        if self.asks.send(answer).is_ok() {
            let _ = answered.recv();
        }
        self.check()
    }
}

/// Ends the input with an error once nobody listens for the result any more. Most of what it reads
/// can come from a file on this node, so that the input has ended says nothing.
struct WhileWanted<'a, R> {
    inner: R,
    listener: &'a Listener,
}

impl<R: Read> Read for WhileWanted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.listener.check()?;
        self.inner.read(buf)
    }
}

/// [`feed`] for work that is to stop, and can ask, when nobody listens for its result any more.
/// The thread scope waits for the work whatever happens to the stream, so it has to know itself. The
/// other end is told `every` so often that it goes on.
fn feed_while_wanted<R: Read + Send + 'static, W: Write, T: Send>(
    input: &mut Option<BufReader<R>>,
    limit: Option<u64>,
    output: &mut W,
    check: Option<StreamAuthCheck>,
    every: Duration,
    client_gone: Option<CancellationToken>,
    work: impl FnOnce(Fed, Listener) -> T + Send,
) -> Result<T, Failure> {
    let Some(mut reader) = input.take() else {
        return Err(Failure::Reply(ErrorBody::new(
            ErrorCode::Internal,
            "The stream input was already consumed.",
        )));
    };
    let (chunks, fed) = mpsc::sync_channel::<Vec<u8>>(QUEUED_CHUNKS);
    let check_for_reader = check.clone();
    std::thread::spawn(move || {
        let mut left = limit.unwrap_or(u64::MAX);
        let mut trailing = 0u64;
        let mut taking = true;
        while left > 0 && trailing <= MOST_TRAILING {
            if check_for_reader
                .as_ref()
                .is_some_and(StreamAuthCheck::is_denied)
            {
                break;
            }
            let available = match reader.fill_buf() {
                Ok([]) => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
                Ok(available) => available,
            };
            let take = usize::try_from(left)
                .unwrap_or(usize::MAX)
                .min(available.len());
            if taking && chunks.send(available[..take].to_vec()).is_err() {
                taking = false;
                if check_for_reader
                    .as_ref()
                    .is_some_and(StreamAuthCheck::is_denied)
                {
                    break;
                }
            }
            if !taking {
                trailing += take as u64;
            }
            reader.consume(take);
            left -= take as u64;
        }
        drop(chunks);
    });
    let (asks, asked) = mpsc::channel();
    let listener = Listener {
        lost: Arc::new(AtomicBool::new(false)),
        client_gone,
        asks,
    };
    let lost = Arc::clone(&listener.lost);
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            let fed = Fed {
                chunks: fed,
                chunk: Vec::new(),
                at: 0,
                check,
                listener: listener.clone(),
            };
            work(fed, listener)
        });
        let listened = listen(asked, every, &lost, output);
        let done = worker.join();
        listened?;
        done.map_err(|_| Failure::Reply(stopped_without_an_answer()))
    })
}

/// Says that the work goes on, `every` so often and when it asks, until it drops its end of `asked`
/// or a line cannot be written.
fn listen<W: Write>(
    asked: Receiver<mpsc::Sender<()>>,
    every: Duration,
    lost: &AtomicBool,
    output: &mut W,
) -> Result<(), Failure> {
    let mut said = Instant::now();
    loop {
        let answer = match asked.recv_timeout(every.saturating_sub(said.elapsed())) {
            Ok(answer) => Some(answer),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        // Before `asked` and `answer` are dropped, which is all that whoever asks gets to see.
        say_busy(output).inspect_err(|_| lost.store(true, Ordering::SeqCst))?;
        said = Instant::now();
        if let Some(answer) = answer {
            let _ = answer.send(());
        }
    }
}

fn say_busy<W: Write>(output: &mut W) -> Result<(), Failure> {
    line(output, &json!({"busy": true}))
        .and_then(|()| flush_retry(output))
        .map_err(|error| Failure::Raw(gone(&error)))
}

fn stopped_without_an_answer() -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Internal,
        "The stream operation stopped without an answer.",
    )
}

/// Waits for work to finish, saying it is busy every [`HEARTBEAT`].
fn wait_for<W: Write, T>(finished: &Receiver<T>, output: &mut W) -> Result<T, Failure> {
    loop {
        match finished.recv_timeout(HEARTBEAT) {
            Ok(result) => return Ok(result),
            Err(RecvTimeoutError::Timeout) => say_busy(output)?,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Failure::Reply(stopped_without_an_answer()));
            }
        }
    }
}

/// The input of an operation, as [`feed`] passes it on.
struct Fed {
    chunks: Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
    check: Option<StreamAuthCheck>,
    listener: Listener,
}

impl Read for Fed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at == self.chunk.len() {
            match self.chunks.recv_timeout(RECHECK_POLL_INTERVAL) {
                Ok(chunk) => {
                    self.chunk = chunk;
                    self.at = 0;
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.listener.check()?;
                    if let Some(ref check) = self.check {
                        let mut zero = 0u64;
                        check.maybe_recheck(&mut zero)?;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// A manifest's time as the system's, or nothing for one it cannot hold.
fn system_time(time: Timestamp) -> Option<SystemTime> {
    let nanos = Duration::from_nanos(u64::from(time.nanos));
    if time.secs >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(time.secs.unsigned_abs()))?
            .checked_add(nanos)
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs(time.secs.unsigned_abs()))?
            .checked_add(nanos)
    }
}

/// Why a name a peer sent cannot be used.
enum Named {
    /// A part of it does not exist.
    Missing,
    /// It may not be used, for this reason.
    Refused(String),
}

/// A relative name a peer sent for an entry under `root`, walked part by part without following
/// a symbolic link: every part before the last must be a real directory, so a link inside the tree
/// cannot lead a `pack` or `delete` somewhere else. The last part, when it is a link, is the link
/// itself. The path is then checked for `access` like any other.
fn named(grant: &Grant, root: &Path, name: &str, access: Access) -> Result<PathBuf, Named> {
    let name = legion_xfer::validate_relative_path(name)
        .map_err(|error| Named::Refused(xfer_error(error).message))?;
    let parts: Vec<&str> = name.split('/').collect();
    let mut path = root.to_path_buf();
    for (at, part) in parts.iter().enumerate() {
        path.push(part);
        if at + 1 == parts.len() {
            break;
        }
        let way = parts[..=at].join("/");
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Named::Refused(format!(
                    "{way} on its way is a symbolic link, which is never followed"
                )));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(Named::Refused(format!(
                    "{way} on its way is not a directory"
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(Named::Missing),
            Err(error) => return Err(Named::Refused(error.to_string())),
        }
    }
    grant
        .check_path(&path, access)
        .map_err(|error| Named::Refused(error.message))
}

/// What an operation on a single file is about: `path`, or the file `name` of the tree `path`. Only the
/// node itself knows how the two are joined on its system.
///
/// On top of the right to the path, a `name` is held to what an archive of the tree is, as the file may
/// be looked at long after the tree was listed: like `pack`, reading follows no link below the tree, and
/// like `unpack`, writing none that leads out of it.
#[derive(Clone, Copy)]
struct At<'a> {
    path: &'a str,
    name: Option<&'a str>,
}

impl At<'_> {
    /// Checks the right to the file and says where it is. Whoever checks the `name` again finds what is
    /// there then, so the work is done with this path.
    fn check(self, grant: &Grant, access: Access) -> Result<PathBuf, ErrorBody> {
        let Some(name) = self.name else {
            return match access {
                Access::Read => resolve_root(grant, self.path, access),
                Access::Write => grant.check_path(self.path, access),
            };
        };
        let root = resolve_root(grant, self.path, access)?;
        let refused = |reason: &str| {
            ErrorBody::new(
                ErrorCode::Conflict,
                format!("{name} in {} cannot be read: {reason}.", root.display()),
            )
        };
        let path = match access {
            Access::Read => named(grant, &root, name, access).map_err(|error| match error {
                Named::Missing => ErrorBody::new(
                    ErrorCode::NotFound,
                    format!("{name} does not exist in {}.", root.display()),
                ),
                Named::Refused(reason) => refused(&reason),
            })?,
            Access::Write => {
                let path = resolve_relative_path(&root, name).map_err(xfer_error)?;
                grant.check_path(path, access)?
            }
        };
        if access == Access::Read && path.is_symlink() {
            return Err(refused("it is a symbolic link, which is never followed"));
        }
        let real_root =
            dunce::canonicalize(&root).map_err(|error| io_error("look at", &root, &error))?;
        if !without_verbatim(&path).starts_with(without_verbatim(&real_root)) {
            return Err(out_of_tree(&path));
        }
        Ok(path)
    }
}

/// `path` without the `\\?\` that Windows paths have before their drive when they are long, and only
/// then: a file can have it where the directory above it does not.
fn without_verbatim(path: &Path) -> &Path {
    let plain = path.to_str().and_then(|text| text.strip_prefix(r"\\?\"));
    let plain = plain.filter(|text| text.as_bytes().get(1) == Some(&b':'));
    plain.map_or(path, Path::new)
}

fn out_of_tree(path: &Path) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Conflict,
        format!(
            "{} cannot be used as a file of its tree: a symbolic link on the way leads elsewhere.",
            path.display()
        ),
    )
}

/// A relative name under `root`, validated as a transfer path and checked for creating or
/// replacing an entry of `kind` (including any missing parent directories).
fn checked_create(
    grant: &Grant,
    root: &Path,
    name: &str,
    kind: CreateKind,
) -> Result<PathBuf, ErrorBody> {
    let path = resolve_relative_path(root, name).map_err(xfer_error)?;
    let checked = grant.check_path(&path, Access::Write)?;
    legion_tools::fs::check_not_protected_tree(grant, &checked)?;
    grant.check_create(&checked, kind, true)?;
    Ok(checked)
}

fn io_error(action: &str, path: &Path, error: &io::Error) -> ErrorBody {
    let code = match error.kind() {
        io::ErrorKind::NotFound => ErrorCode::NotFound,
        io::ErrorKind::PermissionDenied => ErrorCode::Denied,
        _ => ErrorCode::Failed,
    };
    ErrorBody::new(
        code,
        format!("Could not {action} {}: {error}.", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(dev: u64, ino: u64, nlink: u64) -> FileIdentity {
        FileIdentity { dev, ino, nlink }
    }

    const CASE_SENSITIVE_RAW: FsNameBehavior = FsNameBehavior {
        case_insensitive: false,
        unicode_normalizing: false,
    };
    const CASE_INSENSITIVE_RAW: FsNameBehavior = FsNameBehavior {
        case_insensitive: true,
        unicode_normalizing: false,
    };
    const CASE_SENSITIVE_NORM: FsNameBehavior = FsNameBehavior {
        case_insensitive: false,
        unicode_normalizing: true,
    };
    const CASE_INSENSITIVE_NORM: FsNameBehavior = FsNameBehavior {
        case_insensitive: true,
        unicode_normalizing: true,
    };

    fn parsed(header: &str) -> Result<(Header, Value), ErrorBody> {
        read_header(&mut header.as_bytes())
    }

    /// What a header says must not depend on how its values are counted: a field given twice, say,
    /// would otherwise be one thing to this node and another to one that it is passed on to.
    #[test]
    fn a_header_is_read_as_any_other_json_is() {
        for text in [
            r#"{"op":"stat","path":"a","op":"get","path":"b","x":{"y":1,"y":[2]}}"#,
            r#"{"\u006fp":"\ud83d\ude00\n\"","":null," ":[true,false,[],{}]}"#,
            "[0,-0,-1,1.0,1e2,-0.0,18446744073709551615,18446744073709551616,-9223372036854775808]",
            " [ ] \r\n",
            "\"text\"",
        ] {
            let plain: Value = serde_json::from_str(text).unwrap();
            let counted = header_value(text.as_bytes()).unwrap();
            assert_eq!(counted.to_string(), plain.to_string());
        }
        let deep = "[".repeat(200);
        for text in [
            "",
            "{",
            "[1,]",
            "{} {}",
            "1e999",
            r#"{"a":"\ud800"}"#,
            &deep,
        ] {
            let plain = serde_json::from_str::<Value>(text).unwrap_err();
            let refused = header_value(text.as_bytes()).unwrap_err();
            let said = format!("The stream's header is not JSON: {plain}.");
            assert_eq!(refused.message, said);
        }
    }

    /// The most that a transfer of any version sends: [`MAX_BLOCKS`] ranges, and 20,000 entries or
    /// names at once.
    #[test]
    fn the_longest_headers_a_transfer_sends_are_read() {
        let name = |at: usize| format!("{at:05}/{}", "n".repeat(200));
        let names: Vec<String> = (0..20_000).map(name).collect();
        let hash = legion_xfer::hash::hash_bytes(b"x");
        // No kind of entry has a size and a target, and one day one may.
        let entries: Vec<Value> = names
            .iter()
            .map(|n| json!({"path": n, "kind": "file", "size": 1, "hash": hash, "target": n}))
            .collect();
        let ranges: Vec<ByteRange> = (0..MAX_BLOCKS).map(|at| (at << 40, 1 << 39)).collect();
        for request in [
            json!({"op": "pack", "root": "~/a", "names": names}),
            json!({"op": "delete", "root": "~/a", "names": names}),
            json!({"op": "unpack", "root": "~/a", "entries": entries, "if_exists": "skip"}),
            json!({"op": "get_ranges", "path": "~/a", "ranges": ranges}),
            json!({
                "op": "patch", "path": "~/a", "size": 1, "hash": hash, "ranges": ranges,
                "mode": 1, "mtime": {"secs": 1, "nanos": 1}, "if_exists": "replace",
            }),
        ] {
            let mut request = request;
            request["protocol"] = json!(1);
            request["as"] = json!("owner");
            let relayed = json!({
                "op": "relay", "protocol": 1, "on": "studio", "hops": 1, "as": "owner",
                "request": request,
            });
            let (direct, recorded) = parsed(&request.to_string()).unwrap();
            assert_eq!(direct.op.name(), request["op"]);
            // The log is told where it was and how long the list, and not as whom.
            let mut short = request.clone();
            short.as_object_mut().unwrap().remove("as");
            for list in ["names", "entries", "ranges"] {
                if let Some(items) = request[list].as_array() {
                    short[list] = json!(items.len());
                }
            }
            assert_eq!(recorded, short);
            let (relay, recorded) = parsed(&relayed.to_string()).unwrap();
            let Op::Relay { request: inner, .. } = relay.op else {
                panic!("{relayed}");
            };
            assert!(inner == request);
            let logged = json!({
                "op": "relay", "protocol": 1, "on": "studio", "hops": 1, "request": short,
            });
            assert_eq!(recorded, logged);
        }
    }

    /// A list goes into the log for as long as the log has room for it, and beyond that only its
    /// length, with which the rest of the line stays.
    #[test]
    fn the_log_is_told_what_a_short_list_holds_and_how_long_a_long_one_is() {
        for (names, kept) in [(3, true), (300, true), (600, false)] {
            let names: Vec<String> = (0..names).map(|at| format!("{at:030}")).collect();
            let request = json!({"op": "pack", "protocol": 1, "root": "~/a", "names": names});
            let relayed = json!({"op": "relay", "protocol": 1, "on": "b", "request": request});
            for (header, place) in [(request, "/names"), (relayed, "/request/names")] {
                let (_, recorded) = parsed(&header.to_string()).unwrap();
                let mut logged = header.clone();
                if !kept {
                    *logged.pointer_mut(place).unwrap() = json!(names.len());
                }
                assert_eq!(audit::redact(&recorded), logged);
            }
        }
        // What is not a list stays as it is, and whether blocks were asked for with it.
        let stat = json!({"op": "stat", "protocol": 1, "path": "~/a", "blocks": true});
        let mut asked = stat.clone();
        asked["as"] = json!("owner");
        asked["x"] = json!(vec![0; 10_000]);
        for (place, header) in [
            ("", asked.clone()),
            (
                "/request",
                json!({"op": "relay", "protocol": 1, "on": "b", "request": asked}),
            ),
        ] {
            let mut logged = parsed(&header.to_string()).unwrap().1;
            let request = logged.pointer_mut(place).unwrap();
            assert_eq!(
                request.as_object_mut().unwrap().remove("x"),
                Some(json!(10_000))
            );
            assert_eq!(*request, stat);
        }
    }

    /// Each of these takes some hundred times the memory of its text. What comes after the value too
    /// many is no JSON, so a node that says so has read on.
    #[test]
    fn a_header_of_too_many_values_is_refused_where_they_are_too_many() {
        for (item, values) in [("[0]", 2), ("[[]]", 2), (r#"{"":0}"#, 3), (r#""""#, 1)] {
            let list = |values: usize| [item].repeat(values).join(",");
            let most = MOST_VALUES / values;
            for (before, after) in [
                (r#"{"op":"pack","protocol":1,"root":"a","names":["#, "]}"),
                (
                    r#"{"op":"stat","protocol":1,"path":"a","blocks":true,"x":["#,
                    "]}",
                ),
                (
                    r#"{"op":"relay","protocol":1,"on":"b","request":{"blocks":true,"x":["#,
                    "]}}",
                ),
            ] {
                let refused = parsed(&format!("{before}{},?{after}", list(most))).unwrap_err();
                assert_eq!(refused.code, ErrorCode::InvalidArgs);
                let said = "The stream's header has more than 262144 values.";
                assert_eq!(refused.message, said, "{before}{item}");
                let fewer = header_value(format!("{before}{}{after}", list(most - 20)).as_bytes());
                assert!(fewer.is_ok(), "{before}{item}");
            }
        }
    }

    /// Hashing a big file takes a while. When it changes meanwhile, if only its time, what is said of
    /// it is what it holds afterwards, with its blocks unless it changes each time it is read. Only
    /// one that changes under the last hash as well has no time, as it may not be that of the hash.
    #[test]
    fn a_file_that_changes_while_its_blocks_are_read_is_still_hashed() {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let block = MIN_BLOCK_LEN;
        let old = vec![1; 3 * usize::try_from(block).unwrap()];
        let list = |checksum| {
            let options = ManifestOptions {
                checksum,
                exclude: Vec::new(),
            };
            legion_xfer::manifest::build(&path, &options).map(|mut listed| listed.entries.pop())
        };
        // In `grown` the file grows before its end is read, and there is nothing to say of it.
        for (changes, appended, grown) in [
            (0, "", false),
            (1, "", false),
            (1, "more", false),
            (1, "more", true),
            (2, "", false),
            (2, "more", false),
            (3, "", false),
        ] {
            fs::write(&path, &old).unwrap();
            let readings = Cell::new(0);
            let change = || {
                readings.set(readings.get() + 1);
                if readings.get() > changes {
                    return false;
                }
                let mut file = fs::File::options().append(true).open(&path).unwrap();
                file.write_all(appended.as_bytes()).unwrap();
                drop(file);
                let file = fs::File::options().write(true).open(&path).unwrap();
                let time = SystemTime::now() + Duration::from_secs(60 * readings.get());
                file.set_modified(time).unwrap();
                true
            };
            let hashed = |checksum| {
                let listed = list(checksum);
                if checksum {
                    change();
                }
                listed
            };
            let (entry, mtime, read) = look_at_file(true, hashed, || {
                let read = FileBlocks::read_whole(&path, block).unwrap();
                read.filter(|_| !change() || !grown)
            })
            .unwrap();
            let what = format!("{changes} changes, {appended:?} appended, grown {grown}");
            assert_eq!(read.is_some(), changes < 2, "{what}");
            let now = fs::read(&path).unwrap();
            let entry = entry.unwrap();
            assert_eq!(entry.size, now.len() as u64, "{what}");
            let after = list(false).unwrap().unwrap().mtime;
            assert_eq!(mtime, (changes < 3).then_some(after), "{what}");
            if let Some((blocks, _)) = &read {
                let whole = FileBlocks::read(&path, block, u64::MAX).unwrap();
                assert_eq!(blocks.hashes, whole.hashes, "{what}");
            }
            let hash = read.map(|(_, hash)| hash).or(entry.hash);
            assert_eq!(hash, Some(legion_xfer::hash::hash_bytes(&now)), "{what}");
        }

        // One that goes away right after it was hashed has a hash, and no time.
        let gone = |checksum| {
            let listed = list(checksum);
            if checksum {
                fs::remove_file(&path).unwrap();
            }
            listed
        };
        let (entry, mtime, _) = look_at_file(true, gone, || None).unwrap();
        assert!(entry.unwrap().hash.is_some());
        assert_eq!(mtime, None);
    }

    /// Released apps count these lines over all of a `put`, its upload included, and give up at the
    /// 61st. A node that wrote one every 10 seconds, and did not ask, set the measure.
    #[test]
    fn a_put_that_asks_is_no_more_often_busy_than_one_that_did_not() {
        for seconds in 100..3600 {
            let now = seconds / PUT_HEARTBEAT.as_secs() + 1;
            assert!(now <= seconds / 10, "{now} lines in {seconds} seconds");
        }
    }

    #[test]
    fn classify_same_entry_covers_case_normalization_identities_and_aliases() {
        let dir_a = Some(id(1, 10, 2));
        let dir_b = Some(id(1, 20, 2));

        // 1. Identical byte-for-byte names in the same parent are always a no-op, under every FS
        // behavior and whether or not file identity was observed.
        for fs_mode in [
            CASE_SENSITIVE_RAW,
            CASE_INSENSITIVE_RAW,
            CASE_SENSITIVE_NORM,
            CASE_INSENSITIVE_NORM,
        ] {
            for same_file in [true, false] {
                for either_symlink in [false, true] {
                    assert_eq!(
                        classify_same_entry(
                            dir_a,
                            dir_a,
                            OsStr::new("Report.txt"),
                            OsStr::new("Report.txt"),
                            same_file,
                            either_symlink,
                            fs_mode,
                        ),
                        SameEntryDecision::SameEntryNoOp,
                        "identical name must be no-op under {fs_mode:?}"
                    );
                }
            }
        }

        // 2. ASCII case difference (`Report.txt` vs `report.txt`) resolving to the same file in
        // the same parent:
        // - case-insensitive (NTFS, default APFS): folding rename
        // - case-sensitive (Linux ext4, case-sensitive APFS): hardlink alias, refuse
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                OsStr::new("Report.txt"),
                OsStr::new("report.txt"),
                true,
                false,
                CASE_INSENSITIVE_RAW,
            ),
            SameEntryDecision::CaseOrNormalizationRename
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                OsStr::new("Report.txt"),
                OsStr::new("report.txt"),
                true,
                false,
                CASE_INSENSITIVE_NORM,
            ),
            SameEntryDecision::CaseOrNormalizationRename
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                OsStr::new("Report.txt"),
                OsStr::new("report.txt"),
                true,
                false,
                CASE_SENSITIVE_RAW,
            ),
            SameEntryDecision::RefuseSameFileAlias
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                OsStr::new("Report.txt"),
                OsStr::new("report.txt"),
                true,
                false,
                CASE_SENSITIVE_NORM,
            ),
            SameEntryDecision::RefuseSameFileAlias
        );

        // 3. Non-ASCII case difference (`Ärger.txt` vs `ärger.txt`) resolving to the same file:
        let upper_umlaut = OsStr::new("\u{00c4}rger.txt");
        let lower_umlaut = OsStr::new("\u{00e4}rger.txt");
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                upper_umlaut,
                lower_umlaut,
                true,
                false,
                CASE_INSENSITIVE_RAW,
            ),
            SameEntryDecision::CaseOrNormalizationRename
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                upper_umlaut,
                lower_umlaut,
                true,
                false,
                CASE_INSENSITIVE_NORM,
            ),
            SameEntryDecision::CaseOrNormalizationRename
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                upper_umlaut,
                lower_umlaut,
                true,
                false,
                CASE_SENSITIVE_RAW,
            ),
            SameEntryDecision::RefuseSameFileAlias
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                upper_umlaut,
                lower_umlaut,
                true,
                false,
                CASE_SENSITIVE_NORM,
            ),
            SameEntryDecision::RefuseSameFileAlias
        );

        // 4. Unicode NFC vs NFD (`caf\u{00e9}.txt` vs `cafe\u{0301}.txt`) resolving to the same
        // file:
        // - normalizing (APFS, HFS+, whether case-sensitive or case-insensitive): folding rename
        // - non-normalizing (Linux ext4, Windows NTFS): hardlink alias, refuse
        let nfc = OsStr::new("caf\u{00e9}.txt");
        let nfd = OsStr::new("cafe\u{0301}.txt");
        assert_eq!(
            classify_same_entry(dir_a, dir_a, nfd, nfc, true, false, CASE_SENSITIVE_NORM),
            SameEntryDecision::CaseOrNormalizationRename
        );
        assert_eq!(
            classify_same_entry(dir_a, dir_a, nfd, nfc, true, false, CASE_INSENSITIVE_NORM),
            SameEntryDecision::CaseOrNormalizationRename
        );
        assert_eq!(
            classify_same_entry(dir_a, dir_a, nfd, nfc, true, false, CASE_SENSITIVE_RAW),
            SameEntryDecision::RefuseSameFileAlias
        );
        assert_eq!(
            classify_same_entry(dir_a, dir_a, nfd, nfc, true, false, CASE_INSENSITIVE_RAW),
            SameEntryDecision::RefuseSameFileAlias
        );

        // 5. Combined non-ASCII case + NFC vs NFD (`Ä` vs `a\u{0308}`): folding rename only when
        // BOTH case-insensitive AND normalizing.
        let precomposed_upper = OsStr::new("\u{00c4}.txt");
        let decomposed_lower = OsStr::new("a\u{0308}.txt");
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                precomposed_upper,
                decomposed_lower,
                true,
                false,
                CASE_INSENSITIVE_NORM,
            ),
            SameEntryDecision::CaseOrNormalizationRename
        );
        for fs_mode in [
            CASE_SENSITIVE_RAW,
            CASE_INSENSITIVE_RAW,
            CASE_SENSITIVE_NORM,
        ] {
            assert_eq!(
                classify_same_entry(
                    dir_a,
                    dir_a,
                    precomposed_upper,
                    decomposed_lower,
                    true,
                    false,
                    fs_mode,
                ),
                SameEntryDecision::RefuseSameFileAlias,
                "combined case+norm mismatch must refuse under {fs_mode:?}"
            );
        }

        // 6. Different files that merely have case-different names on a case-sensitive filesystem
        // (e.g. `Report.txt` and `report.txt` are distinct inodes): DistinctEntries.
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                OsStr::new("Report.txt"),
                OsStr::new("report.txt"),
                false,
                false,
                CASE_SENSITIVE_RAW,
            ),
            SameEntryDecision::DistinctEntries
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                upper_umlaut,
                lower_umlaut,
                false,
                false,
                CASE_SENSITIVE_RAW,
            ),
            SameEntryDecision::DistinctEntries
        );

        // 7. Hard links with unrelated names, symlinks, and different-parent aliases are always
        // refused even on case-insensitive normalizing filesystems.
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                OsStr::new("a.txt"),
                OsStr::new("b.txt"),
                true,
                false,
                CASE_INSENSITIVE_NORM,
            ),
            SameEntryDecision::RefuseSameFileAlias
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_a,
                OsStr::new("Report.txt"),
                OsStr::new("report.txt"),
                true,
                true,
                CASE_INSENSITIVE_NORM,
            ),
            SameEntryDecision::RefuseSameFileAlias
        );
        assert_eq!(
            classify_same_entry(
                dir_a,
                dir_b,
                OsStr::new("Report.txt"),
                OsStr::new("report.txt"),
                true,
                false,
                CASE_INSENSITIVE_NORM,
            ),
            SameEntryDecision::RefuseSameFileAlias
        );
    }

    #[test]
    fn requested_entry_name_preserves_caller_spelling_across_unix_and_windows() {
        let checked = Path::new("/home/me/Report.txt");
        assert_eq!(
            requested_entry_name("~/report.txt", checked, false),
            Some(OsString::from("report.txt"))
        );
        assert_eq!(
            requested_entry_name("~/report.txt/", checked, false),
            Some(OsString::from("report.txt"))
        );
        assert_eq!(
            requested_entry_name(r"C:\Users\me\report.txt", checked, true),
            Some(OsString::from("report.txt"))
        );
        assert_eq!(
            requested_entry_name("~/report.txt", checked, true),
            Some(OsString::from("report.txt"))
        );
        assert_eq!(
            requested_entry_name("~/sub/.", checked, false),
            Some(OsString::from("Report.txt"))
        );
        assert_eq!(
            requested_entry_name("~/sub/..", checked, false),
            Some(OsString::from("Report.txt"))
        );
        assert_eq!(
            requested_entry_name("~", checked, false),
            Some(OsString::from("Report.txt"))
        );
    }

    #[test]
    fn decide_pending_rename_recovery_covers_every_state_on_sensitive_and_folding_models() {
        let from = OsStr::new("Notes.txt");
        let temp = OsStr::new("legion-renaming-42-8-Notes.txt");
        let to = OsStr::new("notes.txt");
        let list = |names: &[&str]| -> Vec<OsString> { names.iter().map(OsString::from).collect() };

        for fs_mode in [
            CASE_SENSITIVE_RAW,
            CASE_INSENSITIVE_RAW,
            CASE_SENSITIVE_NORM,
            CASE_INSENSITIVE_NORM,
        ] {
            // 1. Only original spelling present (crash before step 1 or already rolled back).
            assert_eq!(
                decide_pending_rename_recovery(&list(&["Notes.txt"]), from, temp, to, fs_mode),
                PendingRenameRecovery::DropStaleIntent,
                "only original under {fs_mode:?}"
            );
            // 2. Only temporary name present (crash between step 1 and step 2).
            assert_eq!(
                decide_pending_rename_recovery(
                    &list(&["legion-renaming-42-8-Notes.txt"]),
                    from,
                    temp,
                    to,
                    fs_mode,
                ),
                PendingRenameRecovery::CompleteToFinal,
                "only temp under {fs_mode:?}"
            );
            // 3. Only final spelling present (crash after step 2, before deleting intent).
            assert_eq!(
                decide_pending_rename_recovery(&list(&["notes.txt"]), from, temp, to, fs_mode),
                PendingRenameRecovery::DropStaleIntent,
                "only final under {fs_mode:?}"
            );
            // 4. Directory empty (user already removed or moved entry).
            assert_eq!(
                decide_pending_rename_recovery(&list(&[]), from, temp, to, fs_mode),
                PendingRenameRecovery::DropStaleIntent,
                "empty under {fs_mode:?}"
            );
            // 5. All three present -> keep everything untouched.
            assert_eq!(
                decide_pending_rename_recovery(
                    &list(&["Notes.txt", "legion-renaming-42-8-Notes.txt", "notes.txt"]),
                    from,
                    temp,
                    to,
                    fs_mode,
                ),
                PendingRenameRecovery::KeepBoth,
                "all three under {fs_mode:?}"
            );
        }

        // 6. Temporary and original both present:
        //    - Case-sensitive: `notes.txt` is a distinct free slot -> complete `temp -> to`.
        //    - Case-insensitive: `Notes.txt` occupies `notes.txt`'s folded slot -> keep both.
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-8-Notes.txt", "Notes.txt"]),
                from,
                temp,
                to,
                CASE_SENSITIVE_RAW,
            ),
            PendingRenameRecovery::CompleteToFinal
        );
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-8-Notes.txt", "Notes.txt"]),
                from,
                temp,
                to,
                CASE_INSENSITIVE_RAW,
            ),
            PendingRenameRecovery::KeepBoth
        );
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-8-Notes.txt", "Notes.txt"]),
                from,
                temp,
                to,
                CASE_INSENSITIVE_NORM,
            ),
            PendingRenameRecovery::KeepBoth
        );

        // 7. Temporary and final both present:
        //    - Case-sensitive: `Notes.txt` is a distinct free slot -> reverse `temp -> from`.
        //    - Case-insensitive: `notes.txt` occupies `Notes.txt`'s folded slot -> keep both.
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-8-Notes.txt", "notes.txt"]),
                from,
                temp,
                to,
                CASE_SENSITIVE_RAW,
            ),
            PendingRenameRecovery::ReverseToOriginal
        );
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-8-Notes.txt", "notes.txt"]),
                from,
                temp,
                to,
                CASE_INSENSITIVE_RAW,
            ),
            PendingRenameRecovery::KeepBoth
        );
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-8-Notes.txt", "notes.txt"]),
                from,
                temp,
                to,
                CASE_INSENSITIVE_NORM,
            ),
            PendingRenameRecovery::KeepBoth
        );

        // 8. Temporary and a third case-folded variant (`NOTES.TXT`) present:
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-8-Notes.txt", "NOTES.TXT"]),
                from,
                temp,
                to,
                CASE_SENSITIVE_RAW,
            ),
            PendingRenameRecovery::CompleteToFinal
        );
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-8-Notes.txt", "NOTES.TXT"]),
                from,
                temp,
                to,
                CASE_INSENSITIVE_RAW,
            ),
            PendingRenameRecovery::KeepBoth
        );

        // 9. Unicode NFC vs NFD normalization folding (`cafe\u{0301}.txt` -> `caf\u{00e9}.txt`):
        let nfd = OsStr::new("cafe\u{0301}.txt");
        let nfc = OsStr::new("caf\u{00e9}.txt");
        let temp_u = OsStr::new("legion-renaming-42-9-cafe\u{0301}.txt");
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-9-cafe\u{0301}.txt", "caf\u{00e9}.txt"]),
                nfd,
                temp_u,
                nfc,
                CASE_SENSITIVE_NORM,
            ),
            PendingRenameRecovery::KeepBoth
        );
        assert_eq!(
            decide_pending_rename_recovery(
                &list(&["legion-renaming-42-9-cafe\u{0301}.txt", "caf\u{00e9}.txt"]),
                nfd,
                temp_u,
                nfc,
                CASE_SENSITIVE_RAW,
            ),
            PendingRenameRecovery::ReverseToOriginal
        );
    }

    #[test]
    fn visible_rename_temp_is_not_hidden_and_recovery_completes_or_reverses() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let work_dir = dir.path().join("work");
        fs::create_dir_all(&work_dir).unwrap();
        let renames_dir = pending_renames_dir(&state_dir);
        fs::create_dir_all(&renames_dir).unwrap();

        let has_exact_entry = |name: &str| -> bool {
            directory_contains_exact_name(&work_dir, OsStr::new(name)).unwrap()
        };
        let write_intent = |from_name: &str, temp_name: &str, to_name: &str| -> PathBuf {
            let key = rename_intent_key(&work_dir, temp_name);
            let intent_path = renames_dir.join(format!("{key}.json"));
            let intent = PendingRenameIntent {
                parent: work_dir.to_string_lossy().into_owned(),
                from_name: from_name.to_owned(),
                temp_name: temp_name.to_owned(),
                to_name: to_name.to_owned(),
            };
            write_atomic(
                &intent_path,
                &serde_json::to_vec(&intent).unwrap(),
                WriteOptions::with_mode(0o600),
            )
            .unwrap();
            intent_path
        };

        let temp_name = visible_rename_temp_name(OsStr::new("Report.txt"), 42, 7);
        assert!(
            !temp_name.starts_with('.'),
            "intermediate rename name must be visible (not dot-prefixed): {temp_name}"
        );
        assert!(
            !legion_xfer::is_legion_internal_name(&temp_name),
            "intermediate rename name must not be hidden from manifests/listings: {temp_name}"
        );

        // Case 1: Only temp present (crash between step 1 and step 2) -> completes `temp -> to`.
        fs::write(work_dir.join(&temp_name), b"important").unwrap();
        let intent_path = write_intent("Report.txt", &temp_name, "report.txt");
        recover_pending_renames(&state_dir, Some(RenameRecoveryScope::ExactDir(&work_dir)));
        assert!(!has_exact_entry(&temp_name));
        assert!(has_exact_entry("report.txt"));
        assert!(!has_exact_entry("Report.txt"));
        assert_eq!(fs::read(work_dir.join("report.txt")).unwrap(), b"important");
        assert!(!intent_path.exists());

        // Probe the host filesystem's actual folding behavior using the real directory.
        let host_fs = probe_dir_name_behavior(&work_dir);

        // Case 2: Only original spelling present (crash before step 1) -> drops stale intent.
        fs::write(work_dir.join("OnlyOrig.txt"), b"orig-only").unwrap();
        let temp_orig = visible_rename_temp_name(OsStr::new("OnlyOrig.txt"), 42, 10);
        let intent_orig = write_intent("OnlyOrig.txt", &temp_orig, "onlyorig.txt");
        recover_pending_renames(&state_dir, Some(RenameRecoveryScope::ExactDir(&work_dir)));
        assert!(has_exact_entry("OnlyOrig.txt"));
        assert!(!has_exact_entry(&temp_orig));
        assert!(!intent_orig.exists());

        // Case 3: Only final spelling present (crash after step 2) -> drops stale intent.
        fs::write(work_dir.join("onlyfinal.txt"), b"final-only").unwrap();
        let temp_final = visible_rename_temp_name(OsStr::new("OnlyFinal.txt"), 42, 11);
        let intent_final = write_intent("OnlyFinal.txt", &temp_final, "onlyfinal.txt");
        recover_pending_renames(&state_dir, Some(RenameRecoveryScope::ExactDir(&work_dir)));
        assert!(has_exact_entry("onlyfinal.txt"));
        assert!(!has_exact_entry(&temp_final));
        assert!(!intent_final.exists());

        // Case 4: Both `temp` and `to` (`notes.txt`) present.
        let temp_name2 = visible_rename_temp_name(OsStr::new("Notes.txt"), 42, 8);
        fs::write(work_dir.join(&temp_name2), b"original").unwrap();
        fs::write(work_dir.join("notes.txt"), b"occupant").unwrap();
        let intent_path2 = write_intent("Notes.txt", &temp_name2, "notes.txt");

        recover_pending_renames(&state_dir, Some(RenameRecoveryScope::ExactDir(&work_dir)));
        if host_fs.case_insensitive {
            // On NTFS / case-insensitive APFS, `notes.txt` occupies `Notes.txt`'s folded slot, so
            // recovery MUST preserve both visible `temp_name2` and `notes.txt` without overwriting!
            assert!(has_exact_entry(&temp_name2));
            assert!(has_exact_entry("notes.txt"));
            assert_eq!(fs::read(work_dir.join(&temp_name2)).unwrap(), b"original");
            assert_eq!(fs::read(work_dir.join("notes.txt")).unwrap(), b"occupant");
            assert!(intent_path2.exists());

            // Once the conflicting occupant is moved away, recovery completes cleanly to `notes.txt`.
            fs::remove_file(work_dir.join("notes.txt")).unwrap();
            recover_pending_renames(&state_dir, Some(RenameRecoveryScope::ExactDir(&work_dir)));
            assert!(!has_exact_entry(&temp_name2));
            assert!(has_exact_entry("notes.txt"));
            assert_eq!(fs::read(work_dir.join("notes.txt")).unwrap(), b"original");
            assert!(!intent_path2.exists());
        } else {
            // On a case-sensitive volume, `Notes.txt` is free, so recovery reverses `temp -> from`.
            assert!(!has_exact_entry(&temp_name2));
            assert!(has_exact_entry("Notes.txt"));
            assert!(has_exact_entry("notes.txt"));
            assert_eq!(fs::read(work_dir.join("Notes.txt")).unwrap(), b"original");
            assert_eq!(fs::read(work_dir.join("notes.txt")).unwrap(), b"occupant");
            assert!(!intent_path2.exists());
        }

        // Case 5: Both `temp` and `from` (`Draft.txt`) present.
        let temp_name3 = visible_rename_temp_name(OsStr::new("Draft.txt"), 42, 9);
        fs::write(work_dir.join(&temp_name3), b"in-flight").unwrap();
        fs::write(work_dir.join("Draft.txt"), b"recreated").unwrap();
        let intent_path3 = write_intent("Draft.txt", &temp_name3, "draft.txt");

        recover_pending_renames(&state_dir, Some(RenameRecoveryScope::ExactDir(&work_dir)));
        if host_fs.case_insensitive {
            assert!(has_exact_entry(&temp_name3));
            assert!(has_exact_entry("Draft.txt"));
            assert_eq!(fs::read(work_dir.join(&temp_name3)).unwrap(), b"in-flight");
            assert_eq!(fs::read(work_dir.join("Draft.txt")).unwrap(), b"recreated");
            assert!(intent_path3.exists());
        } else {
            assert!(!has_exact_entry(&temp_name3));
            assert!(has_exact_entry("Draft.txt"));
            assert!(has_exact_entry("draft.txt"));
            assert_eq!(fs::read(work_dir.join("Draft.txt")).unwrap(), b"recreated");
            assert_eq!(fs::read(work_dir.join("draft.txt")).unwrap(), b"in-flight");
            assert!(!intent_path3.exists());
        }
    }

    #[derive(Clone)]
    struct SyncRng(u64);

    impl SyncRng {
        fn new(seed: u64) -> Self {
            Self(seed ^ 0xa076_1d64_78bd_642f)
        }

        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn range(&mut self, upper: usize) -> usize {
            if upper <= 1 {
                0
            } else {
                (self.next() as usize) % upper
            }
        }
    }

    /// Deterministic adversarial `std::io::Read` that delivers 1-byte or random short reads,
    /// injects `ErrorKind::Interrupted`, and optionally triggers time-based re-auth ticks between
    /// operations by backdating `StreamAuthCheck::last_check`.
    struct AdversarialSyncRead {
        data: Vec<u8>,
        pos: usize,
        rng: SyncRng,
        single_byte: bool,
        inject_interrupted: bool,
        tick_check: Option<StreamAuthCheck>,
    }

    impl Read for AdversarialSyncRead {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(ref check) = self.tick_check
                && self.rng.range(13) == 0
                && let Ok(mut last) = check.last_check.lock()
            {
                *last = Instant::now() - RECHECK_INTERVAL_TIME - Duration::from_millis(1);
            }
            if self.inject_interrupted && self.rng.range(9) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "adversarial sync read eintr",
                ));
            }
            let remaining = self.data.len() - self.pos;
            if remaining == 0 || buf.is_empty() {
                return Ok(0);
            }
            let max_take = remaining.min(buf.len());
            let take = if self.single_byte {
                1
            } else {
                1 + self.rng.range(max_take.min(2048))
            };
            let take = take.min(max_take);
            buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
            self.pos += take;
            Ok(take)
        }
    }

    /// Deterministic adversarial `std::io::Write` that performs 1-byte or random short writes,
    /// injects `ErrorKind::Interrupted`, and optionally triggers time-based re-auth ticks between
    /// writes.
    struct AdversarialSyncWrite {
        out: Vec<u8>,
        rng: SyncRng,
        single_byte: bool,
        inject_interrupted: bool,
        tick_check: Option<StreamAuthCheck>,
    }

    impl Write for AdversarialSyncWrite {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(ref check) = self.tick_check
                && self.rng.range(13) == 0
                && let Ok(mut last) = check.last_check.lock()
            {
                *last = Instant::now() - RECHECK_INTERVAL_TIME - Duration::from_millis(1);
            }
            if self.inject_interrupted && self.rng.range(9) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "adversarial sync write eintr",
                ));
            }
            if buf.is_empty() {
                return Ok(0);
            }
            let take = if self.single_byte {
                1
            } else {
                1 + self.rng.range(buf.len().min(2048))
            };
            let take = take.min(buf.len());
            self.out.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.inject_interrupted && self.rng.range(11) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "adversarial sync flush eintr",
                ));
            }
            Ok(())
        }
    }

    fn make_sync_payload(seed: u64, len: usize) -> Vec<u8> {
        let mut rng = SyncRng::new(seed);
        let mut out = vec![0u8; len];
        for chunk in out.chunks_mut(8) {
            let bytes = rng.next().to_le_bytes();
            let n = chunk.len();
            chunk.copy_from_slice(&bytes[..n]);
        }
        out
    }

    #[test]
    fn adversarial_io_preserves_bytes_across_rechecking_fed_and_all_stream_ops() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let paths = legion_core::Paths::under(dir.path());
        let config = ConfigStore::new(paths.config_dir());
        let host = Host::new(paths.clone(), "box".to_owned());
        let policy = config.get::<Policy>().unwrap();
        let read_spec = ToolSpec {
            name: "fs.read".to_owned(),
            description: String::new(),
            effect: Effect::Read,
            input_schema: json!({"type": "object"}),
        };
        let write_spec = ToolSpec {
            name: "fs.write".to_owned(),
            description: String::new(),
            effect: Effect::Write,
            input_schema: json!({"type": "object"}),
        };
        let read_grant = policy.authorize("owner", &read_spec, &paths).unwrap();
        let write_grant = policy.authorize("owner", &write_spec, &paths).unwrap();

        // 1. Direct adversarial tests of `RecheckingReader`, `RecheckingWriter`, and `Fed`
        // across 32 deterministic seeds with short reads/writes, `Interrupted`, and forced re-auth
        // timer ticks between operations.
        for seed in 0u64..32 {
            let single_byte = seed % 8 == 0;
            let len = if single_byte {
                2_000 + (seed as usize) * 29
            } else {
                25_000 + (seed as usize) * 997
            };
            let payload = make_sync_payload(seed + 100, len);
            let sample_path = home.join("sample.bin");

            let rcheck = StreamAuthCheck::new(
                &host,
                &read_grant,
                None,
                "fs.read",
                Effect::Read,
                sample_path.clone(),
                Access::Read,
                None,
            );
            let mut r = RecheckingReader::new(
                AdversarialSyncRead {
                    data: payload.clone(),
                    pos: 0,
                    rng: SyncRng::new(seed * 3 + 1),
                    single_byte,
                    inject_interrupted: true,
                    tick_check: Some(rcheck.clone()),
                },
                rcheck,
            );
            let mut read_out = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match r.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => read_out.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("RecheckingReader failed on seed {seed}: {e}"),
                }
            }
            assert_eq!(
                read_out, payload,
                "RecheckingReader mismatch on seed {seed}"
            );

            let wcheck = StreamAuthCheck::new(
                &host,
                &write_grant,
                None,
                "fs.write",
                Effect::Write,
                sample_path.clone(),
                Access::Write,
                Some(CreateKind::File),
            );
            let mut w = RecheckingWriter::new(
                AdversarialSyncWrite {
                    out: Vec::new(),
                    rng: SyncRng::new(seed * 5 + 2),
                    single_byte,
                    inject_interrupted: true,
                    tick_check: Some(wcheck.clone()),
                },
                wcheck,
            );
            w.write_all(&payload).unwrap();
            w.flush().unwrap();
            assert_eq!(
                w.inner.out, payload,
                "RecheckingWriter mismatch on seed {seed}"
            );

            // `feed` + `Fed` with both bounded (`Some(limit)`) and unbounded (`None`) input.
            let fcheck = StreamAuthCheck::new(
                &host,
                &write_grant,
                None,
                "fs.write",
                Effect::Write,
                sample_path,
                Access::Write,
                Some(CreateKind::File),
            );
            let mut input_opt = Some(BufReader::with_capacity(
                if single_byte { 16 } else { 1024 },
                AdversarialSyncRead {
                    data: payload.clone(),
                    pos: 0,
                    rng: SyncRng::new(seed * 7 + 3),
                    single_byte,
                    inject_interrupted: true,
                    tick_check: Some(fcheck.clone()),
                },
            ));
            let mut out_sink = Vec::new();
            let limit = if seed % 2 == 0 {
                Some(payload.len() as u64)
            } else {
                None
            };
            let fed_bytes = feed(
                &mut input_opt,
                limit,
                &mut out_sink,
                Some(fcheck),
                |mut fed| {
                    let mut got = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        match fed.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => got.extend_from_slice(&buf[..n]),
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => panic!("Fed::read failed on seed {seed}: {e}"),
                        }
                    }
                    got
                },
            )
            .unwrap();
            assert_eq!(fed_bytes, payload, "Fed mismatch on seed {seed}");
        }

        // 2. End-to-end `serve` across `get`, `put`, `pack`, and `unpack` driven through
        // adversarial short reads/writes and `Interrupted` errors across 16 deterministic seeds.
        fn split_header_lines(raw: &[u8], count: usize) -> (Vec<Value>, &[u8]) {
            let mut rest = raw;
            let mut lines = Vec::with_capacity(count);
            for _ in 0..count {
                let nl = rest.iter().position(|&b| b == b'\n').unwrap();
                let val: Value = serde_json::from_slice(&rest[..nl]).unwrap();
                lines.push(val);
                rest = &rest[nl + 1..];
            }
            (lines, rest)
        }

        for seed in 0u64..16 {
            let single_byte = seed % 4 == 0;
            let file_len = if single_byte {
                1_500 + (seed as usize) * 53
            } else {
                40_000 + (seed as usize) * 1_319
            };
            let payload = make_sync_payload(seed + 500, file_len);
            let src_file = home.join(format!("src-{seed}.bin"));
            let dst_file = home.join(format!("dst-{seed}.bin"));
            fs::write(&src_file, &payload).unwrap();
            let expected_hash = legion_xfer::hash::hash_file(&src_file).unwrap();

            // `get` through adversarial writer -> verify raw bytes match file byte-for-byte.
            let get_hdr = format!(
                "{}\n",
                json!({
                    "protocol": STREAM_PROTOCOL,
                    "op": "get",
                    "path": src_file.to_string_lossy(),
                    "offset": 0
                })
            );
            let get_in = AdversarialSyncRead {
                data: get_hdr.into_bytes(),
                pos: 0,
                rng: SyncRng::new(seed * 11 + 1),
                single_byte,
                inject_interrupted: true,
                tick_check: None,
            };
            let mut get_out = AdversarialSyncWrite {
                out: Vec::new(),
                rng: SyncRng::new(seed * 11 + 2),
                single_byte,
                inject_interrupted: true,
                tick_check: None,
            };
            serve(&host, Some("owner"), get_in, &mut get_out).unwrap();
            let (get_lines, raw_file) = split_header_lines(&get_out.out, 2);
            assert_eq!(get_lines[1]["size"], json!(file_len));
            assert_eq!(raw_file, payload.as_slice(), "get mismatch on seed {seed}");

            // `put` receiving those exact bytes through adversarial reader & writer.
            let mut put_bytes = format!(
                "{}\n",
                json!({
                    "protocol": STREAM_PROTOCOL,
                    "op": "put",
                    "path": dst_file.to_string_lossy(),
                    "size": file_len,
                    "hash": expected_hash.to_string(),
                })
            )
            .into_bytes();
            put_bytes.extend_from_slice(raw_file);
            let put_in = AdversarialSyncRead {
                data: put_bytes,
                pos: 0,
                rng: SyncRng::new(seed * 13 + 3),
                single_byte,
                inject_interrupted: true,
                tick_check: None,
            };
            let mut put_out = AdversarialSyncWrite {
                out: Vec::new(),
                rng: SyncRng::new(seed * 13 + 4),
                single_byte,
                inject_interrupted: true,
                tick_check: None,
            };
            serve(&host, Some("owner"), put_in, &mut put_out).unwrap();
            // Before the last line it asks with another whether it is still listened to.
            let (put_lines, _) = split_header_lines(&put_out.out, 4);
            assert_eq!(put_lines[2], json!({"busy": true}), "put on seed {seed}");
            assert_eq!(put_lines[3]["ok"], Value::Bool(true), "put on seed {seed}");
            assert_eq!(
                fs::read(&dst_file).unwrap(),
                payload,
                "put bytes on seed {seed}"
            );

            // `pack` -> `unpack` on a multi-file directory tree through adversarial reader & writer.
            let src_tree = home.join(format!("tree-src-{seed}"));
            let dst_tree = home.join(format!("tree-dst-{seed}"));
            fs::create_dir_all(src_tree.join("sub")).unwrap();
            let a_bytes = make_sync_payload(seed + 1000, if single_byte { 777 } else { 9_001 });
            let b_bytes = make_sync_payload(seed + 2000, if single_byte { 513 } else { 14_333 });
            fs::write(src_tree.join("a.bin"), &a_bytes).unwrap();
            fs::write(src_tree.join("sub/b.bin"), &b_bytes).unwrap();
            let a_hash = legion_xfer::hash::hash_file(&src_tree.join("a.bin")).unwrap();
            let b_hash = legion_xfer::hash::hash_file(&src_tree.join("sub/b.bin")).unwrap();

            let pack_hdr = format!(
                "{}\n",
                json!({
                    "protocol": STREAM_PROTOCOL,
                    "op": "pack",
                    "root": src_tree.to_string_lossy(),
                    "names": ["sub", "a.bin", "sub/b.bin"],
                })
            );
            let pack_in = AdversarialSyncRead {
                data: pack_hdr.into_bytes(),
                pos: 0,
                rng: SyncRng::new(seed * 17 + 5),
                single_byte,
                inject_interrupted: true,
                tick_check: None,
            };
            let mut pack_out = AdversarialSyncWrite {
                out: Vec::new(),
                rng: SyncRng::new(seed * 17 + 6),
                single_byte,
                inject_interrupted: true,
                tick_check: None,
            };
            serve(&host, Some("owner"), pack_in, &mut pack_out).unwrap();
            let (pack_lines, tar_bytes) = split_header_lines(&pack_out.out, 2);
            assert_eq!(pack_lines[1]["ready"], Value::Bool(true));

            let mut unpack_bytes = format!(
                "{}\n",
                json!({
                    "protocol": STREAM_PROTOCOL,
                    "op": "unpack",
                    "root": dst_tree.to_string_lossy(),
                    "entries": [
                        {"path": "sub", "kind": "dir"},
                        {"path": "a.bin", "kind": "file", "size": a_bytes.len(), "hash": a_hash.to_string()},
                        {"path": "sub/b.bin", "kind": "file", "size": b_bytes.len(), "hash": b_hash.to_string()},
                    ],
                })
            )
            .into_bytes();
            unpack_bytes.extend_from_slice(tar_bytes);
            let unpack_in = AdversarialSyncRead {
                data: unpack_bytes,
                pos: 0,
                rng: SyncRng::new(seed * 19 + 7),
                single_byte,
                inject_interrupted: true,
                tick_check: None,
            };
            let mut unpack_out = AdversarialSyncWrite {
                out: Vec::new(),
                rng: SyncRng::new(seed * 19 + 8),
                single_byte,
                inject_interrupted: true,
                tick_check: None,
            };
            serve(&host, Some("owner"), unpack_in, &mut unpack_out).unwrap();
            let (unpack_lines, _) = split_header_lines(&unpack_out.out, 3);
            assert_eq!(
                unpack_lines[2]["ok"],
                Value::Bool(true),
                "unpack on seed {seed}"
            );
            assert_eq!(
                fs::read(dst_tree.join("a.bin")).unwrap(),
                a_bytes,
                "unpack a.bin mismatch on seed {seed}"
            );
            assert_eq!(
                fs::read(dst_tree.join("sub/b.bin")).unwrap(),
                b_bytes,
                "unpack sub/b.bin mismatch on seed {seed}"
            );
        }
    }

    #[test]
    fn stream_auth_recheck_tolerates_transient_inplace_save_and_rejects_real_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let paths = legion_core::Paths::under(dir.path());
        fs::create_dir_all(paths.config_dir()).unwrap();
        let policy_path = paths.config_file("policy.toml");
        let valid_policy = "default = \"mover\"\n[principals.mover]\nrole = \"m\"\n[roles.m]\nallow = [\"effect:read\", \"effect:write\"]\n";
        fs::write(&policy_path, valid_policy).unwrap();

        let host = Host::new(paths.clone(), "box".to_owned());
        let config = ConfigStore::new(paths.config_dir());
        let policy = config.get::<Policy>().unwrap();
        let write_spec = ToolSpec {
            name: "fs.write".to_owned(),
            description: String::new(),
            effect: Effect::Write,
            input_schema: json!({"type": "object"}),
        };
        let grant = policy.authorize("mover", &write_spec, &paths).unwrap();
        let target = home.join("file.bin");
        let check = StreamAuthCheck::new(
            &host,
            &grant,
            None,
            "fs.write",
            Effect::Write,
            target,
            Access::Write,
            Some(CreateKind::File),
        );

        // 1. Transient half-written `policy.toml` restored before the first confirmation retry
        //    must pass without triggering revocation.
        fs::write(&policy_path, &valid_policy[..12]).unwrap();
        let mut pauses = Vec::new();
        assert!(
            check
                .verify_with_pause(|d| {
                    pauses.push(d);
                    if pauses.len() == 1 {
                        fs::write(&policy_path, valid_policy).unwrap();
                    }
                })
                .is_ok(),
            "transient in-place save must not trigger revocation"
        );
        assert_eq!(pauses, vec![Duration::from_millis(200)]);
        assert!(!check.is_denied());

        // 2. Genuinely broken `policy.toml` fails closed after exactly two confirmation pauses.
        fs::write(&policy_path, "this is = [broken toml\n").unwrap();
        pauses.clear();
        assert!(check.verify_with_pause(|d| pauses.push(d)).is_err());
        assert_eq!(
            pauses,
            vec![Duration::from_millis(200), Duration::from_millis(200)]
        );
        assert!(check.is_denied());
        let _ = check.take_denied();

        // 3. Genuine right narrowing (`effect:read` only) fails closed after two confirmation pauses.
        fs::write(
            &policy_path,
            valid_policy.replace("effect:write", "effect:read"),
        )
        .unwrap();
        pauses.clear();
        assert!(check.verify_with_pause(|d| pauses.push(d)).is_err());
        assert_eq!(
            pauses,
            vec![Duration::from_millis(200), Duration::from_millis(200)]
        );
        assert!(check.is_denied());
    }

    #[test]
    fn move_lock_clock_driven_renewal_pinning_and_expiry_without_sleeps() {
        use std::collections::VecDeque;

        struct ScriptedClock {
            now: Mutex<Duration>,
            steps: Mutex<VecDeque<ClockStep>>,
        }

        enum ClockStep {
            Cmd {
                advance: Duration,
                cmd: String,
            },
            Timeout {
                advance: Duration,
                on_timeout: Option<Box<dyn FnOnce() + Send>>,
            },
        }

        impl LockClock for ScriptedClock {
            fn now(&self) -> Duration {
                *self.now.lock().unwrap()
            }

            fn wait_cmd(
                &self,
                _rx: &Receiver<String>,
                _timeout: Duration,
            ) -> Result<String, RecvTimeoutError> {
                let step = self.steps.lock().unwrap().pop_front();
                match step {
                    Some(ClockStep::Cmd { advance, cmd }) => {
                        *self.now.lock().unwrap() += advance;
                        Ok(cmd)
                    }
                    Some(ClockStep::Timeout {
                        advance,
                        on_timeout,
                    }) => {
                        *self.now.lock().unwrap() += advance;
                        if let Some(cb) = on_timeout {
                            cb();
                        }
                        Err(RecvTimeoutError::Timeout)
                    }
                    None => Err(RecvTimeoutError::Disconnected),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let target = dir.path().join("sample.bin");
        fs::write(&target, b"keep").unwrap();

        let lock_id = generate_lock_id().unwrap();
        let id_lock_path = move_lock_id_path(&state_dir, &lock_id);
        let target_lock_path = legion_xfer::move_lock_state_path(&state_dir, &target);
        let lease = Duration::from_secs(10);
        let meta = MoveLockMeta {
            lock_id: lock_id.clone(),
            principal: "owner".to_owned(),
            job_id: None,
            expires_at_ms: now_unix_ms().saturating_add(10_000),
        };
        let mut held = HeldLockFiles::new(2);
        let id_file = legion_xfer::try_lock_state_file(&id_lock_path)
            .unwrap()
            .unwrap();
        write_lock_meta(&id_lock_path, &meta);
        held.push(id_lock_path.clone(), id_file);
        let target_file = legion_xfer::try_lock_state_file(&target_lock_path)
            .unwrap()
            .unwrap();
        write_lock_meta(&target_lock_path, &meta);
        held.push(target_lock_path.clone(), target_file);

        let pin_slot: Arc<Mutex<Option<MoveLockPinGuard>>> = Arc::new(Mutex::new(Some(
            MoveLockPinGuard::acquire(&state_dir, &lock_id).unwrap(),
        )));

        // 1. Renew 12 times at 8-second intervals (96 s total — well past old 60 s max hold!):
        //    every renew answers `{"status":"held"}`.
        // 2. Stop renewing while pinned: advance 35 s (3.5x lease) -> lock stays live!
        // 3. Drop the pin and advance -> lock expires, releases files, replies `{"status":"lost"}`.
        let mut steps = VecDeque::new();
        for _ in 0..12 {
            steps.push_back(ClockStep::Cmd {
                advance: Duration::from_secs(8),
                cmd: "renew".to_owned(),
            });
        }
        let state_check1 = state_dir.clone();
        let lock_id_check1 = lock_id.clone();
        let target_check1 = target.clone();
        steps.push_back(ClockStep::Timeout {
            advance: Duration::from_secs(15),
            on_timeout: Some(Box::new(move || {
                assert!(
                    verify_move_lock_covers(
                        &state_check1,
                        &lock_id_check1,
                        "owner",
                        &target_check1
                    ),
                    "lock must stay live while pinned even after lease expires"
                );
            })),
        });
        let pin_to_drop = Arc::clone(&pin_slot);
        let state_check2 = state_dir.clone();
        let lock_id_check2 = lock_id.clone();
        let target_check2 = target.clone();
        steps.push_back(ClockStep::Timeout {
            advance: Duration::from_secs(20),
            on_timeout: Some(Box::new(move || {
                assert!(
                    verify_move_lock_covers(
                        &state_check2,
                        &lock_id_check2,
                        "owner",
                        &target_check2
                    ),
                    "lock must STILL stay live after multiple lease intervals while pinned"
                );
                pin_to_drop.lock().unwrap().take();
            })),
        });
        steps.push_back(ClockStep::Timeout {
            advance: Duration::from_secs(1),
            on_timeout: None,
        });

        let clock = ScriptedClock {
            now: Mutex::new(Duration::ZERO),
            steps: Mutex::new(steps),
        };
        let (_tx, rx) = mpsc::channel();
        let mut out = Vec::new();
        hold_locks_loop(
            &clock, &state_dir, &lock_id, "owner", None, lease, held, &rx, &mut out,
        );

        let lines: Vec<LockRenewReply> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 13, "expected 12 held replies + 1 lost reply");
        assert!(lines[..12].iter().all(|r| r.status == "held"));
        assert_eq!(lines[12].status, "lost");
        assert!(
            !verify_move_lock_covers(&state_dir, &lock_id, "owner", &target),
            "lock must be released after unpinned expiry"
        );
        assert!(!id_lock_path.exists());
        assert!(!target_lock_path.exists());
    }

    /// `fs.read` can go while the file is hashed, and while the list is sent.
    #[test]
    fn a_list_of_blocks_needs_the_right_to_read_until_its_end() {
        const REVOKED: &str = "default = \"reader\"\n\n[principals.reader]\nrole = \"none\"\n\n[roles.none]\nallow = []\n";
        struct Caller {
            policy: PathBuf,
            taken: usize,
        }
        impl Write for Caller {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.taken += buf.len();
                fs::write(&self.policy, REVOKED)?;
                // From then on the next look is due.
                std::thread::sleep(RECHECK_INTERVAL_TIME);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("legion"));
        fs::create_dir_all(paths.config_dir()).unwrap();
        let policy = paths.config_dir().join("policy.toml");
        let host = Host::new(paths.clone(), "box");
        let file = dir.path().join("f.bin");
        fs::write(&file, "x").unwrap();
        let answer = json!({ "hashes": "0".repeat(4 * OUTPUT_BUFFER) });
        for (before, taken) in [
            (REVOKED, 0),
            (&REVOKED.replace("[]", "[\"fs.read\"]"), OUTPUT_BUFFER),
        ] {
            fs::write(&policy, before).unwrap();
            let mut caller = Caller {
                policy: policy.clone(),
                taken: 0,
            };
            let refused = reply_with_blocks(
                &host,
                &Arc::new(ConfigStore::new(paths.config_dir())),
                &ActsAs::new(Some("reader"), None, "reader"),
                &StreamServeOptions::default(),
                At {
                    path: file.to_str().unwrap(),
                    name: None,
                },
                file.clone(),
                &mut caller,
                &answer,
            );
            let (Failure::Raw(error) | Failure::Reply(error)) = refused.unwrap_err();
            assert_eq!(error.code, ErrorCode::Denied, "{error:?}");
            assert_eq!(caller.taken, taken);
        }
    }

    #[test]
    fn revoke_watchdog_drops_promptly_and_still_aborts_on_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::from_explicit_home(dir.path()).unwrap();
        fs::create_dir_all(paths.config_dir()).unwrap();
        fs::create_dir_all(paths.state_dir()).unwrap();
        let data_file = dir.path().join("sample.bin");
        fs::write(&data_file, vec![0xABu8; 4096]).unwrap();

        fs::write(
            paths.config_file("policy.toml"),
            format!(
                "default = \"owner\"\n\n[principals.reader]\nrole = \"ro\"\n\n[roles.ro]\nallow = [\"effect:read\"]\npaths = [{:?}]\n",
                dir.path().to_string_lossy()
            ),
        )
        .unwrap();

        let host = Host::new(paths.clone(), "tower");
        let config = ConfigStore::new(paths.config_dir());
        let policy = config.get::<Policy>().unwrap();
        let spec = ToolSpec {
            name: "fs.read".to_owned(),
            description: String::new(),
            effect: Effect::Read,
            input_schema: json!({"type": "object"}),
        };
        let grant = policy.authorize("reader", &spec, &paths).unwrap();

        // 1. Dropping a live watchdog must wake it and not wait for its next poll, which here is an
        //    hour away.
        let check = StreamAuthCheck::new(
            &host,
            &grant,
            None,
            "fs.read",
            Effect::Read,
            data_file.clone(),
            Access::Read,
            None,
        );
        let (dropped, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..5 {
                let abort = CancellationToken::new();
                let hour = Duration::from_secs(3600);
                let wd = RevokeWatchdog::start(check.clone(), Some(abort.clone()), hour);
                // Give the background thread a moment to enter wait_timeout.
                std::thread::sleep(Duration::from_millis(15));
                drop(wd);
                assert!(!abort.is_cancelled());
            }
            dropped.send(()).unwrap();
        });
        wait.recv_timeout(Duration::from_secs(60))
            .expect("RevokeWatchdog::drop waited for the next poll");

        // 2. While armed with an expired check interval, revoking policy must still cancel
        //    `abort_on_revoke` promptly even when no bytes are flowing.
        let revoke_abort = CancellationToken::new();
        let reusable =
            RevokeWatchdog::start_reusable(Some(revoke_abort.clone()), RECHECK_POLL_INTERVAL);
        let check_rev = StreamAuthCheck::new(
            &host,
            &grant,
            None,
            "fs.read",
            Effect::Read,
            data_file,
            Access::Read,
            None,
        );
        // Backdate last_check past RECHECK_INTERVAL_TIME so the next poll tick verifies right away.
        *check_rev.last_check.lock().unwrap() = Instant::now()
            .checked_sub(RECHECK_INTERVAL_TIME * 2)
            .unwrap();
        fs::write(
            paths.config_file("policy.toml"),
            "default = \"owner\"\n\n[principals.reader]\nrole = \"none\"\n\n[roles.none]\nallow = []\n",
        )
        .unwrap();
        let _armed = reusable.arm(check_rev);
        // The check is due, so the first look has to find it. Three seconds, but counted in waits:
        // a busy machine delays them and the watchdog alike.
        let waits = (0..60)
            .take_while(|_| {
                std::thread::sleep(Duration::from_millis(50));
                !revoke_abort.is_cancelled()
            })
            .count();
        assert!(
            waits < 60,
            "reusable RevokeWatchdog did not cancel abort_on_revoke after policy revocation"
        );
    }

    #[test]
    fn long_windows_paths_compare_with_short_ones() {
        for (path, plain) in [
            (r"\\?\C:\d\f", r"C:\d\f"),
            (r"C:\d\f", r"C:\d\f"),
            (r"\\?\UNC\pi\d\f", r"\\?\UNC\pi\d\f"),
            ("/d/f", "/d/f"),
        ] {
            assert_eq!(without_verbatim(Path::new(path)), Path::new(plain));
        }
    }

    /// The tree has a short path and the file in it a long one, which Windows writes in another way.
    #[test]
    fn a_file_deep_in_a_tree_is_found_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let name = format!("{0}/{0}/f", "a".repeat(150));
        let file = name
            .split('/')
            .fold(root.clone(), |path, part| path.join(part));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"deep").unwrap();
        let paths = Paths::under(dir.path().join("legion"));
        let policy = ConfigStore::new(paths.config_dir())
            .get::<Policy>()
            .unwrap();
        let at = At {
            path: root.to_str().unwrap(),
            name: Some(&name),
        };
        for (tool, effect, access) in [
            ("fs.read", Effect::Read, Access::Read),
            ("fs.write", Effect::Write, Access::Write),
        ] {
            let spec = ToolSpec {
                name: tool.to_owned(),
                description: String::new(),
                effect,
                input_schema: json!({"type": "object"}),
            };
            let grant = policy.authorize("owner", &spec, &paths).unwrap();
            let found = at.check(&grant, access).unwrap();
            assert_eq!(without_verbatim(&found), file);
        }
    }

    #[test]
    fn stream_rename_updates_favorites_and_tolerates_corrupt_favorites_file() {
        struct RecordingSyncTool {
            spec: legion_core::proto::ToolSpec,
            pushed: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        }
        impl legion_core::Tool for RecordingSyncTool {
            fn spec(&self) -> &legion_core::proto::ToolSpec {
                &self.spec
            }
            fn call<'a>(
                &'a self,
                _ctx: &'a legion_core::Ctx,
                args: serde_json::Value,
            ) -> legion_core::BoxFuture<'a, Result<serde_json::Value, legion_core::ToolError>>
            {
                let pushed = Arc::clone(&self.pushed);
                Box::pin(async move {
                    pushed.lock().unwrap().push(args);
                    Ok(serde_json::json!({
                        "machines": {
                            "pi": { "state": "ok" }
                        }
                    }))
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);
        fs::create_dir_all(paths.config_dir()).unwrap();
        fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        fs::write(
            paths.config_file("fleet.toml"),
            "[machines.pi]\nconnector = \"ssh\"\ntarget = \"pi\"\n",
        )
        .unwrap();

        let pushed_docs: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = legion_core::Registry::new();
        registry.add(RecordingSyncTool {
            spec: legion_core::proto::ToolSpec {
                name: "fleet.sync".to_owned(),
                description: "Test stub for fleet.sync.".to_owned(),
                effect: legion_core::proto::Effect::Admin,
                input_schema: legion_core::input_schema::<serde_json::Value>(),
            },
            pushed: Arc::clone(&pushed_docs),
        });
        let node = legion_core::Node::new(paths.clone(), registry);
        let host = Host::new(paths.clone(), "tower").with_node(node);

        let old_path = home.join("Plan.md");
        let new_path = home.join("plan.md");
        fs::write(&old_path, b"notes").unwrap();

        let t1 = "2026-01-10T10:00:00.000Z";
        let old_str = old_path.to_string_lossy().into_owned();
        let new_str = new_path.to_string_lossy().into_owned();
        let old_id = legion_tools::fav::favorite_id("tower", &old_str);
        let mut favs = legion_tools::fav::FavoritesFile::default();
        favs.entries.insert(
            old_id.clone(),
            legion_tools::fav::FavoriteRecord {
                machine: "tower".to_owned(),
                path: old_str.clone(),
                kind: legion_tools::fav::FavoriteKind::File,
                label: Some("Plan".to_owned()),
                pinned: true,
                added_at: t1.to_owned(),
                added_by: "owner".to_owned(),
                updated_at: t1.to_owned(),
                updated_on: "tower".to_owned(),
                label_updated_at: t1.to_owned(),
                label_updated_on: "tower".to_owned(),
                pinned_updated_at: t1.to_owned(),
                pinned_updated_on: "tower".to_owned(),
            },
        );
        let fav_file = paths.config_file("favorites.toml");
        fs::create_dir_all(fav_file.parent().unwrap()).unwrap();
        fs::write(&fav_file, favs.to_toml_string()).unwrap();

        let grant = Grant::owner(&paths);
        let case_insensitive = probe_dir_name_behavior(&home).case_insensitive;
        let mut out = Vec::new();
        if case_insensitive {
            rename_same_file(&host, &grant, &old_str, &new_str, &mut out).unwrap();
        } else {
            // On case-sensitive filesystems, hardlink the target so `from` and `to` share the same
            // file identity, then exercise the real `rename_same_file_with_behavior` path directly.
            fs::hard_link(&old_path, &new_path).unwrap();
            rename_same_file_with_behavior(
                &host,
                &grant,
                &old_str,
                &new_str,
                &mut out,
                Some(FsNameBehavior {
                    case_insensitive: true,
                    unicode_normalizing: false,
                }),
            )
            .unwrap();
        }

        let after_bytes = fs::read(&fav_file).unwrap();
        let after = legion_tools::fav::parse_favorites_bytes(&fav_file, &after_bytes).unwrap();
        let new_id = legion_tools::fav::favorite_id("tower", &new_str);
        assert!(after.entries.contains_key(&new_id));
        assert_eq!(after.entries[&new_id].path, new_str);
        assert!(after.entries[&new_id].pinned);
        assert_eq!(after.entries[&new_id].label.as_deref(), Some("Plan"));

        let pushes = pushed_docs.lock().unwrap();
        assert_eq!(
            pushes.len(),
            1,
            "stream rename must push updated favourites to fleet, got {pushes:?}"
        );
        assert_eq!(pushes[0]["direction"], serde_json::json!("push"));
        assert_eq!(
            pushes[0]["documents"],
            serde_json::json!(["favorites.toml"])
        );
        drop(pushes);

        // Corrupt favorites.toml must not fail or panic during stream rename.
        fs::write(&fav_file, b"[[[ broken").unwrap();
        let mut out2 = Vec::new();
        if case_insensitive {
            rename_same_file(&host, &grant, &new_str, &old_str, &mut out2).unwrap();
        } else {
            let _ = fs::remove_file(&old_path);
            fs::hard_link(&new_path, &old_path).unwrap();
            rename_same_file_with_behavior(
                &host,
                &grant,
                &new_str,
                &old_str,
                &mut out2,
                Some(FsNameBehavior {
                    case_insensitive: true,
                    unicode_normalizing: false,
                }),
            )
            .unwrap();
        }
    }
}

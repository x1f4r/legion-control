//! The audit log: one JSON line per call in `state/audit.jsonl`, appended and never rewritten.
//!
//! Writers and readers take a kernel lock on `state/audit.lock` first, so lines from processes
//! calling at the same moment never interleave, and a lock left by a process that died is released
//! with it.
//!
//! Arguments, and the message of a call that failed, which can echo them, are recorded with what
//! must not be kept replaced by `{"redacted_bytes": <size>}`. Each rule is a table below; when a
//! rule is unsure it redacts, since a size lost costs little and a secret kept costs a lot.
//!
//! - file contents, which a tool takes in a field named `content`, `contents`, `data`, `bytes`,
//!   `body`, `stdin`, `old` or `new`;
//! - values inside an object under a key named `env`, keeping the variable names;
//! - values under a key that names a secret, however it is spelt (`password`, `X-API-Key`,
//!   `apiKey`, `signing_key`, `auth`, …);
//! - in a list of arguments, the value after a flag that takes a secret (`--password`, `-p`,
//!   `--token`, `-u`);
//! - strings that carry one anywhere: a private key, an `Authorization` scheme, a known token
//!   prefix, a fleet code, a JWT, credentials in a URL, `password = …` or `?token=…`, or a flag that
//!   takes a secret followed by its value;
//! - a list of arguments over which a fleet code is spread, group by group;
//! - any string longer than 4 KiB, which is content whatever its field is called, and all of the
//!   arguments when together they pass 16 KiB.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use legion_proto::ErrorCode;
use legion_wire::secret::{PREFIXES, contains_secret};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::{ConfigStore, NodeFile, NodeName};
use crate::ctx::{CallPeer, Door};
use crate::glob;
use crate::paths::Paths;

/// One call, as the log records it.
#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    /// When the call finished, RFC 3339 in UTC to the millisecond.
    pub time: String,
    /// The principal it acted as; `null` when the call failed before that was known.
    pub principal: Option<String>,
    /// The door it came through.
    pub door: Door,
    /// The paired device name when the call arrived through `legion gate --device <name>` (or
    /// completed `device.enrol`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Who it came from, when it came over the mesh.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer: Option<AuditPeer>,
    /// The tool it called.
    pub tool: String,
    /// The machine it ran on.
    pub target: String,
    /// `ok`, or the error code it failed with.
    pub outcome: Outcome,
    /// How long it took, in seconds.
    pub duration: f64,
    /// Its arguments, from [`redact`].
    pub args: Value,
    /// The error message, when it failed, from [`redact_message`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Value>,
}

/// A machine, a device or a guest on the mesh, as the log names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuditPeer {
    /// Its name in our list.
    pub name: String,
    /// The first ten digits of its key, enough to find it in the list and no more.
    pub key: String,
    /// The number of the connection, by which the lines about it belong together.
    pub conn: u64,
}

impl From<&CallPeer> for AuditPeer {
    fn from(peer: &CallPeer) -> AuditPeer {
        AuditPeer {
            name: peer.name.clone(),
            key: peer.key.short(),
            conn: peer.conn,
        }
    }
}

/// How a call ended: written `ok` or as the error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It returned a result.
    Ok,
    /// It failed with this code.
    Error(ErrorCode),
}

impl Outcome {
    /// The outcome as the log spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Error(code) => code.as_str(),
        }
    }
}

impl Serialize for Outcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The current time as the log writes it.
pub fn now() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// The audit log of one node.
#[derive(Clone, Debug)]
pub struct AuditLog {
    log: PathBuf,
    lock: PathBuf,
    config: PathBuf,
    /// The refusals that were not written down one by one.
    refused: Arc<Mutex<Refusals>>,
}

/// The event of a connection that was not let in. Anybody can cause one, and as many as he likes.
const REFUSED: &str = "mesh.refused";
/// How often one range of addresses gets a line about that.
const REFUSED_EVERY: Duration = Duration::from_secs(60);
/// How many ranges have lines of their own at a time. All others share one.
const REFUSED_RANGES: usize = 64;

/// Where a refused connection came from, as coarse as networks are given to one owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Range {
    /// The first 24 bits of an IPv4 address.
    V4([u8; 3]),
    /// The first 48 bits of an IPv6 address.
    V6([u8; 6]),
    /// Through a relay, from nowhere that is known, or one range too many.
    Other,
}

impl Range {
    /// The range of the address under `from`, with a port or without.
    fn of(args: &Value) -> Range {
        let from = args.get("from").and_then(Value::as_str);
        let address = from.and_then(|from| {
            let with_port = from.parse::<SocketAddr>().map(|address| address.ip());
            with_port.or_else(|_| from.parse::<IpAddr>()).ok()
        });
        match address.map(|address| address.to_canonical()) {
            Some(IpAddr::V4(address)) => {
                let [a, b, c, _] = address.octets();
                Range::V4([a, b, c])
            }
            Some(IpAddr::V6(address)) => {
                let [a, b, c, d, e, f, ..] = address.octets();
                Range::V6([a, b, c, d, e, f])
            }
            None => Range::Other,
        }
    }
}

/// What was refused lately: one line a minute for each range, which says how many it stands for. So
/// nobody can fill the disk by knocking, and every knock is still counted.
#[derive(Debug, Default)]
struct Refusals(HashMap<Range, Refused>);

#[derive(Debug)]
struct Refused {
    /// When this range got its last line.
    written: Instant,
    /// How many came since, and the last of them.
    waiting: Option<(u64, Entry)>,
}

impl Refusals {
    /// Counts one more, and gives the lines to write now.
    fn note(&mut self, range: Range, entry: Entry, now: Instant) -> Vec<Entry> {
        let mut lines = self.due(now);
        let full = self.0.len() >= REFUSED_RANGES;
        let range = if full && !self.0.contains_key(&range) {
            Range::Other
        } else {
            range
        };
        // Whoever reports it may have counted some already.
        let count = entry.args.get("count").and_then(Value::as_u64).unwrap_or(1);
        match self.0.get_mut(&range) {
            Some(known) => {
                let before = known.waiting.take().map_or(0, |(before, _)| before);
                known.waiting = Some((before.saturating_add(count), entry));
            }
            None => {
                let first = Refused {
                    written: now,
                    waiting: None,
                };
                self.0.insert(range, first);
                lines.push(counted(entry, count));
            }
        }
        lines
    }

    /// The lines whose minute is over.
    fn due(&mut self, now: Instant) -> Vec<Entry> {
        let mut lines = Vec::new();
        self.0.retain(|range, known| {
            if now.saturating_duration_since(known.written) < REFUSED_EVERY {
                return true;
            }
            let Some((count, entry)) = known.waiting.take() else {
                return false;
            };
            known.written = now;
            lines.push((*range, counted(entry, count)));
            true
        });
        in_order(lines)
    }

    /// Everything that was not written yet.
    fn rest(&mut self) -> Vec<Entry> {
        let waiting = self.0.drain().filter_map(|(range, known)| {
            let (count, entry) = known.waiting?;
            Some((range, counted(entry, count)))
        });
        in_order(waiting.collect())
    }
}

/// The lines in the order in which they happened.
fn in_order(mut lines: Vec<(Range, Entry)>) -> Vec<Entry> {
    lines.sort_by(|(one, first), (other, second)| (&first.time, one).cmp(&(&second.time, other)));
    lines.into_iter().map(|(_, entry)| entry).collect()
}

/// The line, and how many it stands for.
fn counted(mut entry: Entry, count: u64) -> Entry {
    if entry.args.is_null() {
        entry.args = json!({});
    }
    if let Some(args) = entry.args.as_object_mut() {
        args.insert("count".to_owned(), json!(count));
    }
    entry
}

/// Which entries [`AuditLog::tail`] returns; every field that is set must match.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    /// The principal, exactly.
    pub principal: Option<String>,
    /// The tool, as a glob such as `fs.*`.
    pub tool: Option<String>,
    /// `ok` or an error code.
    pub outcome: Option<String>,
}

impl Filter {
    fn matches(&self, entry: &Value) -> bool {
        let field = |name: &str| entry.get(name).and_then(Value::as_str);
        self.principal
            .as_deref()
            .is_none_or(|want| field("principal") == Some(want))
            && self
                .tool
                .as_deref()
                .is_none_or(|want| field("tool").is_some_and(|tool| glob::matches(want, tool)))
            && self
                .outcome
                .as_deref()
                .is_none_or(|want| field("outcome") == Some(want))
    }
}

/// The last entries of the log.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Tail {
    /// The entries, oldest first.
    pub entries: Vec<Value>,
    /// Whether older matching entries were left out.
    pub truncated: bool,
    /// How many lines among those read were not entries: cut short by a crash, damaged, or longer
    /// than any entry the log writes.
    pub skipped: usize,
}

/// How much of the log is read at a time, backwards from its end.
const BLOCK: usize = 64 * 1024;

/// The longest line [`AuditLog::tail`] reads as an entry. One the log wrote stays well below it,
/// since its arguments are held to [`LARGEST_ARGS`] and its message to [`LONGEST_KEPT`]; a longer
/// line is damage, and is skipped without being gathered into memory.
const LONGEST_ENTRY: usize = 64 * 1024;

/// The audit lock, held until it is dropped, so every way out of a function gives it back.
/// Released explicitly rather than left to the file closing: Windows frees a lock left at close
/// only when it gets round to it.
struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Creates a private directory (such as a node's state directory), and those above it that are
/// missing: with mode `0o700` on Unix, and without the rights that the directory above hands on to
/// what is made in it, as it does on Windows and macOS.
pub(crate) fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    let mut new = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        new.mode(0o700);
    }
    // The highest new one is closed while it is still empty, and has nothing to hand on then.
    let missing = |dir: &&Path| !dir.as_os_str().is_empty() && !dir.exists();
    if let Some(highest) = dir.ancestors().take_while(missing).last()
        && new.create(highest).is_ok()
    {
        // A disk that knows no such rights can hold everything that is no secret, and a file that is
        // one is refused there by itself.
        let _ = legion_os::private::make_private(highest);
    }
    new.recursive(true).create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = std::fs::symlink_metadata(dir)
            && meta.is_dir()
            && !meta.file_type().is_symlink()
            && meta.permissions().mode() & 0o077 != 0
        {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

fn private_open_options() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut opts = OpenOptions::new();
        opts.mode(0o600);
        opts
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
    }
}

fn tighten_private_file(file: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = file.metadata()
            && meta.permissions().mode() & 0o077 != 0
        {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
}

impl AuditLog {
    /// The audit log under a node's state directory.
    pub fn new(paths: &Paths) -> AuditLog {
        AuditLog {
            log: paths.audit_log(),
            lock: paths.audit_lock(),
            config: paths.config_dir().to_owned(),
            refused: Arc::default(),
        }
    }

    /// Where the log is.
    pub fn path(&self) -> &std::path::Path {
        &self.log
    }

    fn lock_file(&self) -> io::Result<File> {
        if let Some(dir) = self.lock.parent() {
            create_private_dir_all(dir)?;
        }
        let file = private_open_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock)?;
        tighten_private_file(&file);
        Ok(file)
    }

    fn hold(&self, shared: bool) -> io::Result<Held> {
        let file = self.lock_file()?;
        if shared {
            file.lock_shared()?;
        } else {
            file.lock()?;
        }
        Ok(Held(file))
    }

    /// Appends one entry as one line, under the lock.
    pub fn append(&self, entry: &Entry) -> io::Result<()> {
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        let _held = self.hold(false)?;
        let mut log = private_open_options()
            .append(true)
            .create(true)
            .open(&self.log)?;
        tighten_private_file(&log);
        log.write_all(&line)
    }

    /// Appends a line for something that happened on the mesh and is no call of a tool, such as
    /// `mesh.connect` or `term.close`. `principal` is the one it ran as, once that was known, and
    /// `args` what there is to say about it; of both the log keeps what it keeps of a call.
    ///
    /// `mesh.refused` gets at most one line a minute for each range of addresses, with the field
    /// `count`. The address is what `args` has under `from`, with a port or without, and everything
    /// that came from elsewhere, such as through a relay, counts as one range. What could not be
    /// written at once comes with the next event after that minute, whatever it is, or when nobody
    /// has this log any more.
    ///
    /// The event has happened whether it is written down or not, so a failure is said on stderr, as
    /// for a call.
    pub fn event(
        &self,
        tool: &str,
        peer: Option<AuditPeer>,
        principal: Option<&str>,
        outcome: Outcome,
        args: Value,
    ) {
        let node = ConfigStore::new(&self.config)
            .get::<NodeFile>()
            .map_or_else(|_| NodeName::from_host(), |file| file.name_or_host());
        let entry = Entry {
            time: now(),
            principal: principal.map(str::to_owned),
            door: Door::Mesh,
            device: None,
            peer,
            tool: tool.to_owned(),
            target: node.to_string(),
            outcome,
            duration: 0.0,
            args: redact(&args),
            message: None,
        };
        let lines = if tool == REFUSED {
            self.refused().note(Range::of(&args), entry, Instant::now())
        } else {
            let mut lines = self.refused().due(Instant::now());
            lines.push(entry);
            lines
        };
        self.append_all(&lines);
    }

    fn refused(&self) -> MutexGuard<'_, Refusals> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Appends what has happened, and says on stderr what could not be written.
    fn append_all(&self, lines: &[Entry]) {
        for entry in lines {
            if let Err(error) = self.append(entry) {
                let problem = format!(
                    "legion: {} could not be written to the audit log {}: {error}\n",
                    entry.tool,
                    self.log.display()
                );
                let _ = io::stderr().write_all(problem.as_bytes());
            }
        }
    }

    /// The last `limit` entries that match `filter`, oldest first.
    ///
    /// The log is read backwards a block at a time and only as far as needed, so a long log costs
    /// no more than its tail, and no line is gathered beyond [`LONGEST_ENTRY`], so a damaged log
    /// costs no more memory than a sound one. Lines that are not entries are skipped and counted.
    ///
    /// A filter that matches little can still read the whole log, so `cancel` is checked before
    /// every block, and a cancelled read fails with [`io::ErrorKind::Interrupted`].
    pub fn tail(
        &self,
        limit: usize,
        filter: &Filter,
        cancel: &CancellationToken,
    ) -> io::Result<Tail> {
        let _held = self.hold(true)?;
        let mut file = match File::open(&self.log) {
            Ok(file) => {
                tighten_private_file(&file);
                file
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Tail::default()),
            Err(error) => return Err(error),
        };

        let mut tail = Tail::default();
        let mut buffer = vec![0; BLOCK];
        // The end of the earliest line found so far, whose start is in a block not read yet; `None`
        // while that line has grown past LONGEST_ENTRY and is being passed over.
        let mut carried: Option<Vec<u8>> = Some(Vec::new());
        let metadata = file.metadata()?;
        if metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "audit log path is a directory",
            ));
        }
        let mut end = metadata.len();
        'blocks: while end > 0 {
            if cancel.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let start = end.saturating_sub(BLOCK as u64);
            let block = &mut buffer[..usize::try_from(end - start).unwrap_or(BLOCK)];
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(block)?;
            end = start;

            // Newest first. The first part ends the line carried from the block after this one; the
            // last begins in the block before, unless this block starts the file.
            let parts: Vec<&[u8]> = block.rsplit(|byte| *byte == b'\n').collect();
            let earliest = parts.len() - 1;
            for (index, part) in parts.into_iter().enumerate() {
                let line: Option<Cow<'_, [u8]>> = if index == 0 {
                    carried.take().and_then(|after| {
                        (part.len() + after.len() <= LONGEST_ENTRY).then(|| {
                            let mut line = part.to_vec();
                            line.extend_from_slice(&after);
                            Cow::Owned(line)
                        })
                    })
                } else {
                    (part.len() <= LONGEST_ENTRY).then_some(Cow::Borrowed(part))
                };
                if index == earliest && start > 0 {
                    carried = line.map(Cow::into_owned);
                    break;
                }
                let Some(line) = line else {
                    tail.skipped += 1;
                    continue;
                };
                let line = line.strip_suffix(b"\r").unwrap_or(&line);
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(entry) = serde_json::from_slice::<Value>(line) else {
                    tail.skipped += 1;
                    continue;
                };
                if !filter.matches(&entry) {
                    continue;
                }
                if tail.entries.len() == limit {
                    tail.truncated = true;
                    break 'blocks;
                }
                tail.entries.push(entry);
            }
        }
        tail.entries.reverse();
        Ok(tail)
    }
}

impl Drop for AuditLog {
    fn drop(&mut self) {
        if Arc::strong_count(&self.refused) == 1 {
            let rest = self.refused().rest();
            self.append_all(&rest);
        }
    }
}

const CONTENT_KEYS: [&str; 8] = [
    "content", "contents", "data", "bytes", "body", "stdin", "old", "new",
];
/// Keys whose object value holds name-to-secret pairs: the names are kept so the audit log shows
/// what was set, while every value is replaced by its byte size.
const SECRET_VALUE_MAP_KEYS: [&str; 1] = ["env"];
const SECRET_WORDS: [&str; 12] = [
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "credential",
    "cookie",
    "authorization",
    "api_key",
    "apikey",
    "private_key",
    "access_key",
];
/// Keys that are a secret only when they are the whole key, after `-` is read as `_`: as part of a
/// longer key they mean too many other things. `SSHPASS` is the password `sshpass -e` reads.
const SECRET_KEYS: [&str; 5] = ["auth", "pass", "pw", "pwd", "sshpass"];
/// Endings that make a key a secret, after `-` is read as `_`: `signing_key`, `basic_auth`,
/// `MYSQL_PWD`.
const SECRET_KEY_ENDINGS: [&str; 4] = ["_key", "_auth", "_pass", "_pwd"];
/// Flags whose value is a secret besides those named like a secret key: `-p` takes a password for
/// `sshpass` and others, and `-u`/`--user` takes `user:password` for `curl`.
const SECRET_FLAGS: [&str; 3] = ["p", "u", "user"];
/// Programs that take a secret written against a short flag in the same word, and the flag: a
/// password against `-p` (`mysql -phunter2`, `sshpass -phunter2`, `7z x -phunter2`,
/// `mongodump -phunter2`), and `user:password` against `-u` (`curl -ume:hunter2`). Other programs
/// use `-p` and `-u` for ports, paths and much else (`ssh -p2222`, `patch -p1`, `find -print0`),
/// so only these are read so. (`mongosh` takes the value so only when it starts with a digit or a
/// sign, but its `-p` is its password whatever follows.)
const ATTACHED_SECRET_FLAGS: [(&str, char); 45] = [
    ("mysql", 'p'),
    ("mysqladmin", 'p'),
    ("mysqlbinlog", 'p'),
    ("mysqlcheck", 'p'),
    ("mysqldump", 'p'),
    ("mysqlimport", 'p'),
    ("mysqlpump", 'p'),
    ("mysqlsh", 'p'),
    ("mysqlshow", 'p'),
    ("mysqlslap", 'p'),
    ("mysql_upgrade", 'p'),
    ("mariadb", 'p'),
    ("mariadb-admin", 'p'),
    ("mariadb-backup", 'p'),
    ("mariadb-binlog", 'p'),
    ("mariadb-check", 'p'),
    ("mariadb-dump", 'p'),
    ("mariadb-import", 'p'),
    ("mariadb-show", 'p'),
    ("mariadb-slap", 'p'),
    ("mariadb-upgrade", 'p'),
    ("mariabackup", 'p'),
    ("xtrabackup", 'p'),
    ("mydumper", 'p'),
    ("myloader", 'p'),
    ("mongo", 'p'),
    ("mongosh", 'p'),
    ("mongodump", 'p'),
    ("mongoexport", 'p'),
    ("mongofiles", 'p'),
    ("mongoimport", 'p'),
    ("mongorestore", 'p'),
    ("mongostat", 'p'),
    ("mongotop", 'p'),
    ("sshpass", 'p'),
    ("7z", 'p'),
    ("7za", 'p'),
    ("7zr", 'p'),
    ("7zz", 'p'),
    ("7zzs", 'p'),
    ("rar", 'p'),
    ("unrar", 'p'),
    ("unrar-free", 'p'),
    ("unrar-nonfree", 'p'),
    ("curl", 'u'),
];
/// What gives a secret away wherever it stands in a string, compared in lower case: a PEM block
/// such as a private key, and a bearer token.
const SECRET_MARKERS: [&str; 2] = ["-----begin", "bearer "];
/// `Authorization` schemes, which give a secret away at the start of a string, compared in lower
/// case. In the middle of one they are too often ordinary words.
const AUTH_SCHEMES: [&str; 4] = ["basic ", "digest ", "bearer ", "token "];
/// The ways a string can show it carries a secret.
const STRING_RULES: [fn(&str) -> bool; 7] = [
    has_a_marker,
    has_a_token,
    holds_a_known_secret,
    assigns_a_secret,
    passes_a_secret_flag,
    attaches_a_secret_flag,
    has_credentials_in_a_url,
];
const LONGEST_KEPT: usize = 4096;
/// The most the arguments of one call take up in the log, as JSON; past it they are content,
/// however they are split up.
pub const LARGEST_ARGS: usize = 16 * 1024;

/// Arguments as the log records them.
pub fn redact(args: &Value) -> Value {
    let redacted = redact_value(None, args);
    if redacted.to_string().len() > LARGEST_ARGS {
        size_of(args)
    } else {
        redacted
    }
}

/// A failed call's message as the log records it: messages can echo the arguments they are about.
pub fn redact_message(message: &str) -> Value {
    redact_value(None, &Value::String(message.to_owned()))
}

/// What [`redact_command`] puts in place of a secret.
pub const REDACTED: &str = "[redacted]";

/// A command line's arguments as a person may be shown them, by the rules the log applies to
/// argument lists: the value after a secret flag (`--password x`, `-p x`), the value of a secret
/// assignment (`--token=x` keeps `--token=`), and any argument that gives a secret away by itself
/// (a known token, a URL with credentials, a bearer header) become [`REDACTED`]. So does everything
/// behind the program if a fleet code is spread over several arguments.
pub fn redact_command(args: &[String]) -> Vec<String> {
    if spreads_a_secret(args.iter().map(String::as_str)) {
        // Which of them belong to it is not worth a guess. The program is no part of it.
        let shown = args.iter().enumerate();
        return shown
            .map(|(at, arg)| if at == 0 { arg } else { REDACTED }.to_owned())
            .collect();
    }
    let mut follows_flag = false;
    let mut attached = AttachedSecrets::default();
    args.iter()
        .map(|arg| {
            let attached_flag = attached.flag_of(arg);
            let shown = if follows_flag {
                REDACTED.to_owned()
            } else if let Some((name, _)) = arg.split_once('=')
                && (takes_secret(name) || is_sensitive_key(name.trim_start_matches('-')))
            {
                format!("{name}={REDACTED}")
            } else if let Some(flag) = attached_flag {
                format!("{flag}{REDACTED}")
            } else if looks_secret(arg) {
                REDACTED.to_owned()
            } else {
                arg.clone()
            };
            follows_flag = takes_secret(arg);
            shown
        })
        .collect()
}

fn redact_value(key: Option<&str>, value: &Value) -> Value {
    if key.is_some_and(is_sensitive_key) {
        return size_of(value);
    }
    if key.is_some_and(is_secret_value_map_key) {
        return match value {
            Value::Null => Value::Null,
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(name, val)| (name.clone(), size_of(val)))
                    .collect::<Map<String, Value>>(),
            ),
            other => size_of(other),
        };
    }
    match value {
        Value::String(text) if text.len() > LONGEST_KEPT || looks_secret(text) => size_of(value),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), redact_value(Some(key), value)))
                .collect::<Map<String, Value>>(),
        ),
        Value::Array(items) if spreads_a_secret(items.iter().filter_map(Value::as_str)) => {
            size_of(value)
        }
        Value::Array(items) => {
            let mut follows_flag = false;
            let mut attached = AttachedSecrets::default();
            Value::Array(
                items
                    .iter()
                    .map(|item| {
                        let attached_flag = item.as_str().and_then(|text| attached.flag_of(text));
                        let recorded = if follows_flag || attached_flag.is_some() {
                            size_of(item)
                        } else {
                            redact_value(None, item)
                        };
                        follows_flag = item.as_str().is_some_and(takes_secret);
                        recorded
                    })
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// A key or a flag's name the way the rules compare it: lower case, with `-` read as `_`.
fn normalise(name: &str) -> String {
    name.to_ascii_lowercase().replace('-', "_")
}

fn is_secret_value_map_key(key: &str) -> bool {
    let key = normalise(key);
    SECRET_VALUE_MAP_KEYS.contains(&key.as_str())
}

fn is_sensitive_key(key: &str) -> bool {
    let key = normalise(key);
    CONTENT_KEYS.contains(&key.as_str())
        || SECRET_WORDS.iter().any(|word| key.contains(word))
        || SECRET_KEYS.contains(&key.as_str())
        || SECRET_KEY_ENDINGS
            .iter()
            .any(|ending| key.ends_with(ending))
}

/// Whether an argument is a flag whose value comes next and is a secret: `--password`, `-p`,
/// `--api-key`. A flag written `--password=…` carries its value itself, which
/// [`assigns_a_secret`] finds.
fn takes_secret(arg: &str) -> bool {
    let Some(flag) = arg.strip_prefix('-') else {
        return false;
    };
    let name = flag.strip_prefix('-').unwrap_or(flag);
    !name.is_empty()
        && !name.contains('=')
        && (SECRET_FLAGS.contains(&normalise(name).as_str()) || is_sensitive_key(name))
}

fn looks_secret(text: &str) -> bool {
    STRING_RULES.iter().any(|rule| rule(text))
}

fn has_a_marker(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    SECRET_MARKERS.iter().any(|marker| lower.contains(marker))
        || AUTH_SCHEMES.iter().any(|scheme| lower.starts_with(scheme))
}

/// A word that starts like a known token, or a JWT: three base64 parts, the first `eyJ`.
fn has_a_token(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
        .any(|word| {
            PREFIXES.iter().any(|prefix| word.starts_with(prefix))
                || (word.starts_with("eyJ") && word.contains('.'))
        })
}

/// What the whole of Legion takes for a secret, such as a fleet code, which looks like no token and
/// is known by the check in it.
fn holds_a_known_secret(text: &str) -> bool {
    contains_secret(text.as_bytes())
}

/// Whether a fleet code stands in several of these together and in none alone, as somebody would
/// type its groups on a command line.
fn spreads_a_secret<'a>(words: impl Iterator<Item = &'a str>) -> bool {
    let words: Vec<&str> = words.filter(|word| !holds_a_known_secret(word)).collect();
    words.len() > 1 && holds_a_known_secret(&words.join(" "))
}

/// `password=…`, `password = …`, `"api-key": …`, `?access_token=…`: a secret's name followed by
/// `=` or `:`, with spaces or quotes between. Or a key or flag that names a secret only as a whole
/// or by how it ends, given a value with `=`: `DB_PASS=…`, `--pass=…`, `--user=me:…`.
fn assigns_a_secret(text: &str) -> bool {
    let lower = normalise(text);
    SECRET_WORDS.iter().any(|word| {
        lower.match_indices(word).any(|(at, _)| {
            lower[at + word.len()..]
                .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`'))
                .starts_with(['=', ':'])
        })
    }) || text.match_indices('=').any(|(at, _)| {
        let key = text[..at]
            .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`'))
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
            .next()
            .unwrap_or_default();
        let name = normalise(key.trim_start_matches('-'));
        // `:` is left out, as `auth: failed` is how a message reads, and so is the shell's own
        // `PWD`, its working directory.
        key != "PWD"
            && (SECRET_KEYS.contains(&name.as_str())
                || SECRET_KEY_ENDINGS
                    .iter()
                    .any(|ending| name.ends_with(ending))
                || (key.starts_with('-') && SECRET_FLAGS.contains(&name.as_str())))
    })
}

/// A command line in one string that passes a secret flag its value: `mysql --password hunter2`.
fn passes_a_secret_flag(text: &str) -> bool {
    let mut words = text
        .split_whitespace()
        .map(|word| word.trim_matches(|c| matches!(c, '"' | '\'')));
    let mut previous = words.next();
    for word in words {
        if previous.is_some_and(takes_secret) && !word.is_empty() {
            return true;
        }
        previous = Some(word);
    }
    false
}

/// A command line in one string with a secret written against its short flag: `mysql -phunter2`.
/// It is split as a shell splits it, which needs no space around `;`, `|`, `&` or a line break:
/// they end a word wherever they stand (`echo hi;mysql`), and outside quotes they end the command
/// too. A backslash outside single quotes makes the next character an ordinary one (`\"`, `\;`).
/// The `(`, `)` and backticks of a group or command substitution end a word as well, so a program
/// glued to text before it is still found (`OUT=$(mysql`). Quotes are not part of a word.
fn attaches_a_secret_flag(text: &str) -> bool {
    let mut attached = AttachedSecrets::default();
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0;
    for (at, c) in text.char_indices().chain([(text.len(), ' ')]) {
        // The space after the end always ends the last word, even after a backslash.
        if escaped && at < text.len() {
            escaped = false;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        let separates = matches!(c, ';' | '|' | '&' | '\n');
        if !(separates || matches!(c, '(' | ')' | '`') || c.is_whitespace()) {
            if matches!(c, '"' | '\'') {
                quote = match quote {
                    None => Some(c),
                    Some(open) if open == c => None,
                    open => open,
                };
            }
            continue;
        }
        let word = text[start..at]
            .trim_start_matches(['(', '$', '`', '"', '\''])
            .trim_end_matches([')', '`', '"', '\'']);
        if attached.flag_of(word).is_some() {
            return true;
        }
        if separates && quote.is_none() {
            attached.flags.clear();
        }
        start = at + c.len_utf8();
    }
    false
}

/// The words of one command line read in turn, for secrets written against a short flag by the
/// programs in [`ATTACHED_SECRET_FLAGS`], wherever they stand in it (`sudo mysql -phunter2`).
#[derive(Default)]
struct AttachedSecrets {
    /// The flags of the programs named so far, each once.
    flags: Vec<char>,
}

impl AttachedSecrets {
    /// The flag `word` writes a secret against, such as `-p` in `-phunter2` after `mysql`.
    fn flag_of<'a>(&mut self, word: &'a str) -> Option<&'a str> {
        if matches!(word, "|" | "||" | "&&" | ";" | "&") {
            self.flags.clear();
            return None;
        }
        if let Some(flag) = attached_secret_flag_of(word) {
            if !self.flags.contains(&flag) {
                self.flags.push(flag);
            }
            return None;
        }
        let mut chars = word.strip_prefix('-')?.chars();
        let name = chars.next()?;
        let value = chars.as_str();
        // `-uroot` names only a user; `-ume:hunter2` gives the password with it.
        (self.flags.contains(&name) && !value.is_empty() && (name != 'u' || value.contains(':')))
            .then(|| &word[..2])
    }
}

/// The flag the program `word` names takes a secret against, as `-p` for `/usr/bin/mysql`, or for
/// `mysql.exe` or a `mysql.cmd` shim on Windows.
fn attached_secret_flag_of(word: &str) -> Option<char> {
    let name = word.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let name = [".exe", ".cmd", ".bat", ".com"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
        .unwrap_or(&name);
    ATTACHED_SECRET_FLAGS
        .iter()
        .find(|(program, _)| *program == name)
        .map(|(_, flag)| *flag)
}

/// `scheme://user:password@host`, or a token as the user: `https://ghp_…@github.com`.
fn has_credentials_in_a_url(text: &str) -> bool {
    text.match_indices("://").any(|(at, _)| {
        let rest = &text[at + 3..];
        let authority = rest
            .split(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\''))
            .next()
            .unwrap_or_default();
        authority
            .rsplit_once('@')
            .is_some_and(|(user, _)| user.contains(':') || has_a_token(user))
    })
}

/// What a redacted value is replaced by: its size, in bytes of UTF-8 for a string and of JSON for
/// anything else.
fn size_of(value: &Value) -> Value {
    let bytes = match value {
        Value::String(text) => text.len(),
        other => other.to_string().len(),
    };
    json!({"redacted_bytes": bytes})
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn entry(tool: &str, principal: &str, outcome: Outcome) -> Entry {
        Entry {
            time: now(),
            principal: Some(principal.to_owned()),
            door: Door::Cli,
            device: None,
            peer: None,
            tool: tool.to_owned(),
            target: "tower".to_owned(),
            outcome,
            duration: 0.001,
            args: json!({}),
            message: None,
        }
    }

    #[test]
    fn time_is_rfc_3339_utc_to_the_millisecond() {
        let time = now();
        assert_eq!(time.len(), "2026-01-02T03:04:05.678Z".len(), "{time}");
        assert!(time.ends_with('Z'));
        assert_eq!(&time[10..11], "T");
    }

    #[test]
    fn contents_and_secrets_are_replaced_by_their_size() {
        let args = json!({
            "path": "/home/me/notes.txt",
            "content": "twelve bytes",
            "old": "before",
            "new": "afterwards",
            "env": {"GITHUB_TOKEN": "x", "LANG": "C"},
            "argv": ["mysql", "--password=hunter2", "-h", "db"],
            "header": "Bearer abc",
            "jwt": "eyJhbGciOi.eyJzdWIiOi.c2lnbmF0dXJl",
            "count": 3,
            "nested": {"api_key": {"a": 1}},
            "huge": "x".repeat(5000),
        });
        let redacted = redact(&args);
        assert_eq!(redacted["path"], json!("/home/me/notes.txt"));
        assert_eq!(redacted["content"], json!({"redacted_bytes": 12}));
        assert_eq!(redacted["old"], json!({"redacted_bytes": 6}));
        assert_eq!(redacted["new"], json!({"redacted_bytes": 10}));
        assert_eq!(
            redacted["env"]["GITHUB_TOKEN"],
            json!({"redacted_bytes": 1})
        );
        assert_eq!(redacted["env"]["LANG"], json!({"redacted_bytes": 1}));
        assert_eq!(redacted["argv"][0], json!("mysql"));
        assert_eq!(redacted["argv"][1], json!({"redacted_bytes": 18}));
        assert_eq!(redacted["argv"][3], json!("db"));
        assert_eq!(redacted["header"], json!({"redacted_bytes": 10}));
        assert_eq!(redacted["jwt"]["redacted_bytes"], json!(34));
        assert_eq!(redacted["count"], json!(3));
        assert_eq!(redacted["nested"]["api_key"], json!({"redacted_bytes": 7}));
        assert_eq!(redacted["huge"], json!({"redacted_bytes": 5000}));
        assert_eq!(
            redact(&json!({"key": "build-7", "tokens": 3}))["key"],
            json!("build-7")
        );
    }

    /// Arguments under `x`, as the log would record them.
    fn recorded(value: Value) -> Value {
        redact(&json!({ "x": value }))["x"].clone()
    }

    fn is_redacted(value: &Value) -> bool {
        value.get("redacted_bytes").is_some()
    }

    #[test]
    fn strings_that_carry_a_secret_anywhere_are_redacted() {
        for secret in [
            "Bearer abc",
            "bearer abc",
            "BASIC dXNlcjpwYXNz",
            "Authorization: Bearer abc",
            "https://me:hunter2@example.com/repo.git",
            "https://ghp_abc@github.com/me/repo",
            "https://example.com/api?token=abc",
            "https://example.com/api?x=1&access_token=abc",
            "PASSWORD=hunter2",
            "password = hunter2",
            "the db password: hunter2",
            r#"{"password": "hunter2"}"#,
            "eyJhbGciOi.eyJzdWIiOi.c2lnbmF0dXJl\n",
            "jwt eyJhbGciOi.eyJzdWIiOi.c2lnbmF0dXJl",
            "mysql --password hunter2 db",
            "curl -u me:hunter2 https://example.com",
            "gh auth login --with-token ghp_abc",
            "export GH=ghp_abc",
            "curl -H x:lgn_Zm9v-YmFy_ https://tower.example",
            "legion-invite-1.eyJ2IjoxLCJrZXkiOiJzZWNyZXQifQ",
            "  -----BEGIN OPENSSH PRIVATE KEY-----",
        ] {
            assert!(is_redacted(&recorded(json!(secret))), "{secret:?} was kept");
        }
        for plain in [
            "/home/me/projects/app",
            "build-7",
            "ssh://me@tower/srv",
            "https://example.com/docs?page=2",
            "tokens are counted",
            "a basic fix",
            "eyJ is how a JWT starts",
            r"C:\Users\me\notes.txt",
        ] {
            assert_eq!(recorded(json!(plain)), json!(plain));
        }
    }

    #[test]
    fn the_value_after_a_secret_flag_in_an_argument_list_is_redacted() {
        for (argv, secret) in [
            (json!(["mysql", "--password", "hunter2", "db"]), 2),
            (json!(["sshpass", "-p", "hunter2", "ssh", "tower"]), 2),
            (json!(["gh", "--token", "abc"]), 2),
            (json!(["tool", "--api-key", "abc"]), 2),
            (json!(["tool", "--API_KEY", "abc"]), 2),
            (
                json!(["curl", "-u", "me:hunter2", "https://example.com"]),
                2,
            ),
            (json!(["curl", "--user", "me:hunter2"]), 2),
        ] {
            let kept = recorded(argv.clone());
            assert!(is_redacted(&kept[secret]), "{argv} kept {kept}");
            assert_eq!(kept[0], argv[0]);
            assert_eq!(kept[secret - 1], argv[secret - 1]);
        }
        let kept = recorded(json!(["ls", "-l", "/home/me"]));
        assert_eq!(kept, json!(["ls", "-l", "/home/me"]));
    }

    fn words(line: &[&str]) -> Vec<String> {
        line.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn a_secret_written_against_its_short_flag_is_redacted() {
        // `mysql -phunter2` and `curl -ume:hunter2` give the value in the same word as the flag.
        let argv = json!(["mysqldump", "-uroot", "-phunter2", "db"]);
        let kept = recorded(argv.clone());
        assert!(is_redacted(&kept[2]), "{kept}");
        assert_eq!(kept[0], argv[0]);
        assert_eq!(kept[1], argv[1]);
        assert_eq!(kept[3], argv[3]);
        let kept = recorded(json!(["curl", "-ume:hunter2", "https://example.com"]));
        assert!(is_redacted(&kept[1]), "{kept}");
        for line in [
            "mysqldump -uroot -phunter2 db",
            "sshpass -phunter2 ssh tower",
            "curl -ume:hunter2 https://example.com",
            "mysql '-phunter2'",
            "/usr/bin/mysql -phunter2",
            "sudo mariadb -phunter2",
            "7z x -phunter2 backup.7z",
            r"C:\Tools\7z.exe x -phunter2 backup.7z",
            "sh -c 'mysql -phunter2 db'",
        ] {
            assert!(is_redacted(&recorded(json!(line))), "{line:?} was kept");
        }
        assert_eq!(
            redact_command(&words(&["mysql", "-uroot", "-phunter2", "-h", "db", "-la"])),
            ["mysql", "-uroot", "-p[redacted]", "-h", "db", "-la"]
        );
        assert_eq!(
            redact_command(&words(&["curl", "-ume:hunter2", "https://example.com"])),
            ["curl", "-u[redacted]", "https://example.com"]
        );
        assert_eq!(
            redact_command(&words(&["sh", "-c", "mysql -phunter2 db"])),
            ["sh", "-c", REDACTED]
        );
    }

    #[test]
    fn a_secret_assigned_to_a_key_or_flag_that_names_one_is_redacted() {
        // Keys and flags that name a secret only as a whole, or by how they end, given a value
        // with `=` inside a string: an argument list already redacts them one by one.
        for secret in [
            "curl --user=me:hunter2 https://example.com",
            "tool --pass=hunter2",
            "deploy --signing-key=abc",
            "DB_PASS=hunter2 ./migrate",
            "MYSQL_PWD=hunter2 mysql db",
            "SSHPASS=hunter2 sshpass -e ssh tower",
            "https://example.com/hook?auth=abc",
            "sh -c 'curl --user=me:hunter2 https://example.com'",
        ] {
            assert!(is_redacted(&recorded(json!(secret))), "{secret:?} was kept");
            assert!(is_redacted(&redact_message(secret)), "{secret:?} was kept");
        }
        let kept = recorded(json!(["curl", "--user=me:hunter2", "https://example.com"]));
        assert!(is_redacted(&kept[1]), "{kept}");
        let sshpass = ["env", "SSHPASS=hunter2", "sshpass", "-e", "ssh", "tower"];
        let kept = recorded(json!(sshpass));
        assert!(is_redacted(&kept[1]), "{kept}");
        assert_eq!(kept[2], json!("sshpass"));
        assert_eq!(
            redact_command(&words(&sshpass)),
            ["env", "SSHPASS=[redacted]", "sshpass", "-e", "ssh", "tower"]
        );
        assert_eq!(
            redact_command(&words(&[
                "sh",
                "-c",
                "curl --user=me:hunter2 https://example.com"
            ])),
            ["sh", "-c", REDACTED]
        );
        for plain in [
            "user=me",
            "PWD=/home/me",
            "OLDPWD=/home/me",
            "ssh -o PasswordAuthentication=no tower",
            "auth: failed",
            "monkey=1",
            "a == b",
            "https://example.com/docs?page=2",
        ] {
            assert_eq!(recorded(json!(plain)), json!(plain), "{plain:?}");
            assert_eq!(redact_message(plain), json!(plain), "{plain:?}");
        }
    }

    #[test]
    fn naming_a_program_again_adds_no_flag_to_look_for() {
        // A process's command line has no length cap, and every later word is checked against
        // the flags noted, so they stay one per kind however often a program is named.
        let mut attached = AttachedSecrets::default();
        for word in ["mysql", "curl", "sshpass", "7z"].repeat(1000) {
            assert_eq!(attached.flag_of(word), None);
        }
        assert_eq!(attached.flags.len(), 2);
    }

    #[test]
    fn a_windows_program_is_found_whatever_runnable_extension_it_has() {
        for line in [
            "mongosh.cmd -p1234",
            r"C:\shims\mysql.CMD -phunter2",
            "7z.bat x -phunter2 backup.7z",
            "MARIADB.Com -phunter2",
            "MySqL.ExE -phunter2",
        ] {
            assert!(is_redacted(&recorded(json!(line))), "{line:?} was kept");
        }
        assert_eq!(
            redact_command(&words(&["mysql.cmd", "-phunter2"])),
            ["mysql.cmd", "-p[redacted]"]
        );
        for line in ["mysql.txt -p1", "notes.cmd -phunter"] {
            assert_eq!(recorded(json!(line)), json!(line), "{line:?}");
        }
    }

    #[test]
    fn an_escaped_quote_does_not_end_the_quoted_text() {
        // `\"` inside double quotes is a quote character, not the end of the quoted text, so a
        // separator after it is still quoted and does not end the program's command.
        for line in [
            r#"curl -d "{\"url\":\"https://example.com/?a=1&b=2\"}" -ume:hunter2"#,
            r#"curl -d "{\"msg\":\"a;b\"}" -ume:hunter2"#,
            r#"curl -H "X-Note: \"a|b\"" -ume:hunter2"#,
            r#"mysql -e "SELECT \"a;b\"" -phunter2"#,
            r"mysql -e a\;b -phunter2",
            r"mysql -phunter2\",
        ] {
            assert!(is_redacted(&recorded(json!(line))), "{line:?} was kept");
        }
        for line in [r#"mysql -e "a\"b"; patch -p1"#, r"mysql -e 'a\'; patch -p1"] {
            assert_eq!(recorded(json!(line)), json!(line), "{line:?}");
        }
    }

    #[test]
    fn a_command_substitution_glued_to_text_is_read() {
        for line in [
            r#"OUT=$(mysql -phunter2 -N -e "SELECT 1")"#,
            "RES=$(curl -ume:hunter2 https://example.com)",
            "OUT=`mysql -phunter2`",
            r#"echo "res=$(mysql -phunter2)""#,
        ] {
            assert!(is_redacted(&recorded(json!(line))), "{line:?} was kept");
        }
        for line in ["OUT=$(ls -la) && patch -p1", "echo $(date) -p1"] {
            assert_eq!(recorded(json!(line)), json!(line), "{line:?}");
        }
    }

    #[test]
    fn only_the_shell_s_own_pwd_is_kept_and_spaces_before_the_value_are_read() {
        for secret in [
            "tool --pwd=hunter2",
            "tool -pwd=hunter2",
            "pwd=hunter2",
            "DB_PASS = hunter2",
            r#""db_pass" = "hunter2""#,
            "tool --pass =hunter2",
        ] {
            assert!(is_redacted(&recorded(json!(secret))), "{secret:?} was kept");
            assert!(is_redacted(&redact_message(secret)), "{secret:?} was kept");
        }
        let kept = recorded(json!(["tool", "--pwd=hunter2"]));
        assert!(is_redacted(&kept[1]), "{kept}");
        for plain in [
            "PWD=/home/me",
            "cd /home/me && PWD=/home/me make",
            "a = b",
            "x == y",
        ] {
            assert_eq!(recorded(json!(plain)), json!(plain), "{plain:?}");
        }
    }

    #[test]
    fn every_program_known_to_take_a_password_against_p_is_read_so() {
        for program in [
            "7zz",
            "7zzs",
            "unrar-nonfree",
            "unrar-free",
            "mariadb-backup",
            "mariabackup",
            "xtrabackup",
            "mydumper",
            "myloader",
            "mysqlslap",
            "mariadb-slap",
            "mysqlbinlog",
            "mariadb-binlog",
            "mysql_upgrade",
            "mariadb-upgrade",
            "mongodump",
            "mongorestore",
            "mongoexport",
            "mongoimport",
            "mongostat",
            "mongotop",
            "mongofiles",
            "mongo",
            "mongosh",
        ] {
            let line = format!("{program} -phunter2 db");
            assert!(is_redacted(&recorded(json!(line))), "{line:?} was kept");
            assert_eq!(
                redact_command(&words(&[program, "-phunter2", "db"])),
                [program, "-p[redacted]", "db"]
            );
        }
    }

    #[test]
    fn a_program_glued_to_a_shell_separator_or_group_is_still_found() {
        // A shell needs no space around `;`, `|`, `&` or a group, so neither does the program.
        for line in [
            "sh -c 'echo hi;mysql -phunter2'",
            "echo hi&&mysql -phunter2",
            "echo hi|mysql -phunter2",
            "echo hi||mysql -phunter2",
            "echo hi\nmysql -phunter2",
            "(mysql -phunter2)",
            "$(mysql -phunter2)",
            "`mysql -phunter2`",
            r#"cmd /c "echo ok&mysql -phunter2""#,
            "&'mysql.exe' -phunter2",
            r#"&"mysql" -phunter2"#,
            "curl 'https://example.com/?a=1&b=2' -ume:hunter2",
        ] {
            assert!(is_redacted(&recorded(json!(line))), "{line:?} was kept");
            assert!(is_redacted(&redact_message(line)), "{line:?} was kept");
        }
        assert_eq!(
            redact_command(&words(&["sh", "-c", "echo hi;mysql -phunter2"])),
            ["sh", "-c", REDACTED]
        );
        // A separator outside quotes ends the program's command.
        for line in [
            "mysql -e 'select 1'\npatch -p1",
            "mysql -e x;patch -p1",
            "mysql -e x&&patch -p1",
            "mysql -e x|patch -p1",
        ] {
            assert_eq!(recorded(json!(line)), json!(line), "{line:?}");
        }
    }

    #[test]
    fn short_flags_of_programs_that_take_no_secret_that_way_are_kept() {
        // Most programs use `-p` and `-u` for ports, paths, processes and much else.
        for line in [
            "find . -path '*.rs' -print0",
            "find . -perm 644",
            "find . -name target -prune",
            "ffmpeg -i in.mkv -pix_fmt yuv420p -preset fast -profile:v high out.mp4",
            "ffmpeg -protocol_whitelist file -use_absolute_path 1 -i list.txt",
            "gcc -pthread -pipe -pedantic main.c",
            "go test -parallel 4 ./...",
            "git status -uno",
            "diff -urN a b",
            "diff -u3 a b",
            "patch -p1",
            "mkdir -pv /home/me/a",
            "cp -pr a b",
            "docker run -p8080:80 nginx",
            "ssh -p2222 tower",
            "ps -p1234",
            "mysql -uroot db",
            "curl -uroot https://example.com",
            "mysql -e 'select 1' | patch -p1",
            "Cannot run patch -p1: not found.",
            "find: unknown predicate `-print0'",
            "ls -la /home/me",
            "-Phunter",
            "x-ploit",
        ] {
            assert_eq!(recorded(json!(line)), json!(line), "{line:?}");
            assert_eq!(redact_message(line), json!(line), "{line:?}");
            let argv: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(redact_command(&words(&argv)), argv, "{line:?}");
            assert_eq!(recorded(json!(argv)), json!(argv), "{line:?}");
        }
    }

    #[test]
    fn keys_that_name_a_secret_are_redacted_however_they_are_spelt() {
        for key in [
            "X-API-Key",
            "x_api_key",
            "apiKey",
            "api-key",
            "client-secret",
            "Authorization",
            "private-key",
            "GITHUB_TOKEN",
            "db_password",
            "signing_key",
            "auth",
        ] {
            let args = redact(&json!({ key: "x" }));
            assert!(is_redacted(&args[key]), "{key} was kept");
        }
        for key in ["key", "path", "author", "monkey", "keyboard"] {
            assert_eq!(redact(&json!({ key: "x" }))[key], json!("x"), "{key}");
        }
    }

    #[test]
    fn env_object_keeps_names_and_redacts_every_value() {
        let args = json!({
            "cmd": "echo hi",
            "env": {
                "MYVAR": "supersecretvalue123",
                "LANG": "C",
                "EMPTY": "",
            },
        });
        let redacted = redact(&args);
        assert_eq!(redacted["cmd"], json!("echo hi"));
        assert_eq!(
            redacted["env"],
            json!({
                "MYVAR": {"redacted_bytes": 19},
                "LANG": {"redacted_bytes": 1},
                "EMPTY": {"redacted_bytes": 0},
            })
        );
        assert_eq!(redact(&json!({"env": null}))["env"], Value::Null);
        assert!(is_redacted(&redact(&json!({"env": "RAW=secret"}))["env"]));
    }

    #[test]
    fn arguments_too_large_in_all_are_replaced_by_their_size() {
        let many: Vec<String> = (0..100)
            .map(|n| format!("{n}{}", "m".repeat(1000)))
            .collect();
        let args = redact(&json!({"argv": many}));
        assert!(is_redacted(&args), "{}", args.to_string().len());
        assert!(args.to_string().len() < LONGEST_KEPT);
    }

    #[test]
    fn a_message_that_echoes_a_secret_is_redacted() {
        assert!(is_redacted(&redact_message(
            "mysql failed: --password hunter2 was refused"
        )));
        assert_eq!(
            redact_message("There is no tool called fs.nope on tower."),
            json!("There is no tool called fs.nope on tower.")
        );
    }

    #[test]
    fn tail_skips_and_counts_lines_too_long_or_broken_without_reading_them_whole() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let log = AuditLog::new(&paths);
        log.append(&entry("meta.first", "owner", Outcome::Ok))
            .unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(paths.audit_log())
            .unwrap();
        // Garbage with no newline at all, longer than many blocks.
        file.write_all(&vec![b'x'; 8 * 1024 * 1024]).unwrap();
        file.write_all(b"\n").unwrap();
        // A line that is JSON, but longer than any entry the log writes.
        let long = json!({"tool": "meta.long", "pad": "p".repeat(LONGEST_ENTRY)});
        file.write_all(format!("{long}\n").as_bytes()).unwrap();
        file.write_all(b"not json\n").unwrap();
        drop(file);
        log.append(&entry("meta.last", "owner", Outcome::Ok))
            .unwrap();

        let tail = log
            .tail(10, &Filter::default(), &CancellationToken::new())
            .unwrap();
        let tools: Vec<&str> = tail
            .entries
            .iter()
            .filter_map(|e| e["tool"].as_str())
            .collect();
        assert_eq!(tools, ["meta.first", "meta.last"]);
        assert_eq!(tail.skipped, 3);
        assert!(!tail.truncated);
    }

    #[test]
    fn a_tail_that_fails_gives_the_lock_back() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.audit_log()).unwrap();
        let log = AuditLog::new(&paths);
        assert!(
            log.tail(1, &Filter::default(), &CancellationToken::new())
                .is_err()
        );
        let lock = File::create(paths.audit_lock()).unwrap();
        assert!(lock.try_lock().is_ok());
    }

    #[test]
    fn appended_entries_come_back_newest_last_and_filtered() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(&Paths::under(dir.path()));
        assert_eq!(
            log.tail(5, &Filter::default(), &CancellationToken::new())
                .unwrap()
                .entries,
            Vec::<Value>::new()
        );
        for n in 0..10 {
            let outcome = if n % 2 == 0 {
                Outcome::Ok
            } else {
                Outcome::Error(ErrorCode::Denied)
            };
            log.append(&entry(&format!("meta.t{n}"), "owner", outcome))
                .unwrap();
        }
        log.append(&entry("fs.read", "agent:claude", Outcome::Ok))
            .unwrap();

        let last = log
            .tail(3, &Filter::default(), &CancellationToken::new())
            .unwrap();
        let tools: Vec<&str> = last
            .entries
            .iter()
            .filter_map(|e| e["tool"].as_str())
            .collect();
        assert_eq!(tools, ["meta.t8", "meta.t9", "fs.read"]);
        assert!(last.truncated);

        let denied = Filter {
            outcome: Some("denied".to_owned()),
            ..Filter::default()
        };
        assert_eq!(
            log.tail(100, &denied, &CancellationToken::new())
                .unwrap()
                .entries
                .len(),
            5
        );
        let by_glob = Filter {
            tool: Some("fs.*".to_owned()),
            principal: Some("agent:claude".to_owned()),
            ..Filter::default()
        };
        let found = log.tail(100, &by_glob, &CancellationToken::new()).unwrap();
        assert_eq!(found.entries.len(), 1);
        assert!(!found.truncated);
    }

    #[test]
    fn tail_reads_across_blocks_and_skips_a_torn_line() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let log = AuditLog::new(&paths);
        let mut big = entry("meta.big", "owner", Outcome::Ok);
        big.args = json!({"note": "y".repeat(3000)});
        for _ in 0..60 {
            log.append(&big).unwrap();
        }
        std::fs::OpenOptions::new()
            .append(true)
            .open(paths.audit_log())
            .and_then(|mut file| file.write_all(b"{\"tool\": \"torn"))
            .unwrap();
        let tail = log
            .tail(50, &Filter::default(), &CancellationToken::new())
            .unwrap();
        assert_eq!(tail.entries.len(), 50);
        assert!(tail.truncated);
        assert!(tail.entries.iter().all(|e| e["tool"] == json!("meta.big")));
        assert_eq!(
            log.tail(1000, &Filter::default(), &CancellationToken::new())
                .unwrap()
                .entries
                .len(),
            60
        );
    }

    #[test]
    fn a_cancelled_tail_stops_before_reading_on() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(&Paths::under(dir.path()));
        log.append(&entry("meta.version", "owner", Outcome::Ok))
            .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = log.tail(10, &Filter::default(), &cancel).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        // The lock was given back: a writer can still append.
        log.append(&entry("meta.version", "owner", Outcome::Ok))
            .unwrap();
    }

    #[test]
    fn concurrent_writers_never_interleave_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(AuditLog::new(&Paths::under(dir.path())));
        let threads: Vec<_> = (0..8)
            .map(|n| {
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    let mut line = entry("meta.write", &format!("agent:{n}"), Outcome::Ok);
                    line.args = json!({"note": "z".repeat(2000)});
                    for _ in 0..25 {
                        log.append(&line).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let text = std::fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 200);
        assert!(
            lines
                .iter()
                .all(|line| serde_json::from_str::<Value>(line).is_ok())
        );
    }

    #[test]
    fn a_command_line_keeps_its_shape_and_loses_its_secrets() {
        let args: Vec<String> = [
            "mysql",
            "--user",
            "me",
            "--password",
            "hunter2",
            "--api-key=abc123",
            "--host=db",
            "https://me:pw@example.com/x",
            "ghp_0123456789abcdef",
            "plain",
        ]
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
        assert_eq!(
            redact_command(&args),
            [
                "mysql",
                "--user",
                REDACTED,
                "--password",
                REDACTED,
                "--api-key=[redacted]",
                "--host=db",
                REDACTED,
                REDACTED,
                "plain",
            ]
        );
    }

    #[test]
    fn a_fleet_code_is_found_however_it_was_typed() {
        let code = legion_wire::fleet_code::FleetCode::new().unwrap();
        let code = code.show();
        let together = code.replace('-', "");
        let typed = [
            code.as_str().to_owned(),
            code.replace('-', " ").to_lowercase(),
            together.clone(),
            format!("the code is {}, keep it", *code),
            format!("legion sign {together}"),
        ];
        for text in &typed {
            assert!(is_redacted(&recorded(json!(text))), "{text}");
            assert!(is_redacted(&redact_message(text)), "{text}");
            let shown = redact_command(&["legion".to_owned(), "sign".to_owned(), text.clone()]);
            assert_eq!(shown, ["legion", "sign", REDACTED]);
        }
        // One group in each argument, also beside one that is a secret by itself.
        let mut words: Vec<&str> = vec!["legion", "sign"];
        words.extend(code.split('-'));
        assert!(is_redacted(&recorded(json!(words))));
        words.insert(5, "ghp_abc");
        assert!(is_redacted(&recorded(json!(words))));
        let shown = redact_command(&self::words(&words));
        assert_eq!(shown[0], "legion");
        assert!(shown[1..].iter().all(|word| word == REDACTED), "{shown:?}");

        // With a wrong letter it is the code of nothing, as every other text of that form.
        let last = if together.ends_with('0') { "1" } else { "0" };
        let other = format!("{}{last}", &together[..together.len() - 1]);
        assert!(!is_redacted(&recorded(json!(other))));
    }

    fn refusal(from: &str, number: u64) -> (Range, Entry) {
        let args = json!({"from": from, "n": number});
        let mut entry = entry(REFUSED, "x", Outcome::Error(ErrorCode::Denied));
        // In the order of their numbers, which is the one in which they are written.
        entry.time = format!("{number:04}");
        entry.args = args.clone();
        (Range::of(&args), entry)
    }

    #[test]
    fn a_range_of_addresses_gets_one_line_a_minute_that_counts_the_rest() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut refusals = Refusals::default();
        let mut note = |from: &str, number: u64, seconds: u64| -> Vec<(u64, u64)> {
            let (range, entry) = refusal(from, number);
            let lines = refusals.note(range, entry, at(seconds));
            let said = |line: &Entry, key: &str| line.args[key].as_u64().unwrap();
            lines
                .iter()
                .map(|line| (said(line, "n"), said(line, "count")))
                .collect()
        };
        // The same network with other ports and addresses, and one beside it.
        assert_eq!(note("192.0.2.1:4000", 1, 0), [(1, 1)]);
        assert_eq!(note("192.0.2.200", 2, 1), []);
        assert_eq!(note("[::ffff:192.0.2.7]:1", 3, 59), []);
        assert_eq!(note("198.51.100.1:4000", 4, 59), [(4, 1)]);
        // The last one stands for those before it, once the minute is over.
        assert_eq!(note("192.0.2.1:4000", 5, 60), [(3, 2)]);
        assert_eq!(note("192.0.2.1:4000", 6, 119), []);
        // Another range brings the line, and after a quiet minute the first one counts alone again.
        assert_eq!(note("2001:db8::1", 7, 120), [(6, 2), (7, 1)]);
        assert_eq!(note("2001:db8:0:ffff::1", 8, 121), []);
        assert_eq!(note("192.0.2.1:4000", 9, 300), [(8, 1), (9, 1)]);
        // What came through a relay, or from nowhere that can be read, is one range.
        assert_eq!(note("relay", 10, 300), [(10, 1)]);
        assert_eq!(note("", 11, 301), []);
        let rest: Vec<u64> = refusals
            .rest()
            .iter()
            .map(|line| line.args["n"].as_u64().unwrap())
            .collect();
        assert_eq!(rest, [11]);
        assert!(refusals.due(at(1000)).is_empty());
    }

    #[test]
    fn many_ranges_at_once_cannot_fill_the_log() {
        let start = Instant::now();
        let mut refusals = Refusals::default();
        let (mut lines, mut counted) = (0, 0);
        let mut add = |new: Vec<Entry>| {
            lines += new.len();
            for line in new {
                counted += line.args["count"].as_u64().unwrap();
            }
        };
        for number in 0..10_000 {
            let from = format!("10.{}.{}.1:4000", number / 256, number % 256);
            let (range, entry) = refusal(&from, number);
            add(refusals.note(range, entry, start));
        }
        add(refusals.due(start + REFUSED_EVERY));
        // One each for the first ones, and two for all the others.
        assert_eq!((lines, counted), (REFUSED_RANGES + 2, 10_000));
        assert!(refusals.0.len() <= REFUSED_RANGES + 1);
    }

    #[test]
    fn a_log_writes_what_it_still_counts_before_it_goes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let log = AuditLog::new(&paths);
        let refuse = |log: &AuditLog, count: u64| {
            let args = json!({"from": "192.0.2.1:4000", "count": count});
            log.event(REFUSED, None, None, Outcome::Error(ErrorCode::Denied), args);
        };
        let counts = || {
            let tail = AuditLog::new(&paths)
                .tail(10, &Filter::default(), &CancellationToken::new())
                .unwrap();
            let count = |entry: &Value| entry["args"]["count"].as_u64().unwrap();
            tail.entries.iter().map(count).collect::<Vec<u64>>()
        };
        refuse(&log, 3);
        refuse(&log, 4);
        // Another handle counts with it.
        let other = log.clone();
        refuse(&other, 5);
        drop(other);
        assert_eq!(counts(), [3]);
        drop(log);
        assert_eq!(counts(), [3, 9]);
    }

    #[cfg(unix)]
    #[test]
    fn audit_log_lock_and_state_dir_are_created_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("legion"));
        let log = AuditLog::new(&paths);
        log.append(&entry("meta.version", "owner", Outcome::Ok))
            .unwrap();

        let state_mode = std::fs::metadata(paths.state_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let log_mode = std::fs::metadata(paths.audit_log())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let lock_mode = std::fs::metadata(paths.audit_lock())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(state_mode & 0o077, 0, "state dir too open: {state_mode:o}");
        assert_eq!(log_mode & 0o077, 0, "audit.jsonl too open: {log_mode:o}");
        assert_eq!(lock_mode & 0o077, 0, "audit.lock too open: {lock_mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn existing_loose_audit_log_lock_and_state_dir_are_tightened_on_open() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("legion"));
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        std::fs::write(paths.audit_log(), "").unwrap();
        std::fs::write(paths.audit_lock(), "").unwrap();
        std::fs::set_permissions(paths.state_dir(), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::fs::set_permissions(paths.audit_log(), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        std::fs::set_permissions(paths.audit_lock(), std::fs::Permissions::from_mode(0o644))
            .unwrap();

        let log = AuditLog::new(&paths);
        log.append(&entry("meta.version", "owner", Outcome::Ok))
            .unwrap();

        let state_mode = std::fs::metadata(paths.state_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let log_mode = std::fs::metadata(paths.audit_log())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let lock_mode = std::fs::metadata(paths.audit_lock())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            state_mode, 0o700,
            "state dir was not tightened: {state_mode:o}"
        );
        assert_eq!(
            log_mode, 0o600,
            "audit.jsonl was not tightened: {log_mode:o}"
        );
        assert_eq!(
            lock_mode, 0o600,
            "audit.lock was not tightened: {lock_mode:o}"
        );

        // Widening audit.jsonl again and opening it via tail also tightens it back to 0600.
        std::fs::set_permissions(paths.audit_log(), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let tail = log
            .tail(10, &Filter::default(), &CancellationToken::new())
            .unwrap();
        assert_eq!(tail.entries.len(), 1);
        let log_mode_after_tail = std::fs::metadata(paths.audit_log())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            log_mode_after_tail, 0o600,
            "audit.jsonl was not tightened on tail open: {log_mode_after_tail:o}"
        );
    }
}

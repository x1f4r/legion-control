//! One SSH connection for the calls of many `legion` processes.
//!
//! A command line, an agent's hook and a script each start a `legion` of their own, and each used
//! to pay for a whole SSH handshake to ask one question. On Unix, OpenSSH can keep the connection
//! of the first and carry the others over it (`ControlMaster`). This module decides when it may,
//! where the connection's socket is, and when it is given up.
//!
//! - **Only what would be the same connection is shared.** The socket is named after the target,
//!   everything `ssh -G` resolves for the very call (host, port, user, keys, host key alias, known
//!   hosts), the agent that holds the keys and where this process runs (see [`surroundings`]). Two
//!   names for one address, or one name after its configuration changed, never share.
//! - **What `ssh -G` does not show, or what belongs to one login, is not shared**: another host on
//!   the way, a forwarded agent, screen or port, delegated credentials, a command to run locally.
//! - **The user's own setting wins.** If their configuration sets `ControlMaster` or `ControlPath`,
//!   nothing is added. `ssh -G` does not tell `ControlMaster no` or `ControlPath none` from nothing.
//! - **A connection is not used for long.** It ends [`IDLE`] after its last session, and gets no
//!   new ones after [`AGE`], so a key, an `authorized_keys` line or a host key that changed is
//!   looked at again by then however busy the connection is.
//! - **Giving one up is putting a directory in the place of its socket.** Sessions that run over it
//!   go on, and it ends when they do. An `ssh` removes its socket by name when it ends, whoever made
//!   the one that has the name by then. The directory stays for a day, and neither can it be removed
//!   that way nor can another `ssh` take the name, so the connection that replaces this one gets
//!   another and keeps it.
//! - **A dead connection costs a moment, not the call, and a slow machine costs nothing.** What is
//!   opened over a connection that was already there has to answer before anything is asked of it.
//!   If that takes long, a new connection is tried beside it and the first to answer is used (see
//!   [`first`]). Only one that lost is given up. A caller can be killed before that, so each one
//!   leaves word on the socket that it waits, and the next tries a new connection at once.
//! - **A transfer only joins a connection over which `legion stream` greeted before.** One older
//!   than the greeting waits for a header instead, which cannot be sent before it is known which
//!   connection is used, so it would look like a dead one.
//! - **A transfer has a connection to itself**: neither the calls beside it nor another transfer
//!   waits for its bytes. Only transfers that follow each other share one.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::{Duration, SystemTime};

use legion_core::config::{ConfigStore, NodeFile};
use legion_link::Subcommand;
use legion_os::lock::{FileLock, LockMode};
use legion_os::run::{RunOptions, run};
use legion_os::shell::CommandSpec;

/// How long a connection without a session is kept.
const IDLE: Duration = Duration::from_secs(120);

/// For how long new sessions join a connection.
const AGE: Duration = Duration::from_secs(600);

/// The longest `ssh -G` may take. It connects to nothing.
const LOCAL_LIMIT: Duration = Duration::from_secs(2);

/// The longest socket path: macOS takes 103 bytes, and ssh first binds the path with 17 more.
const LONGEST_SOCKET: usize = 103 - 17;

/// How long a connection that was there may be silent before the next caller is told.
const DOUBT: Duration = Duration::from_millis(500);

/// How long after [`AGE`] the socket of a connection is removed, so that whoever chose it just
/// before still finds it.
const GRACE: Duration = Duration::from_secs(60);

/// How long the name of a connection that was given up is not used again.
const TAKEN: Duration = Duration::from_secs(24 * 60 * 60);

/// Where the connection for one `ssh` is, and whether it was there already.
#[derive(Debug)]
pub(crate) struct Shared {
    socket: Socket,
    found: bool,
    /// Held for as long as a transfer uses the connection.
    lane: Option<FileLock>,
}

/// The socket of one connection: what it is for, and a number that grows with each that replaces
/// another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Socket {
    dir: PathBuf,
    stem: String,
    number: u64,
}

impl Socket {
    fn path(&self) -> PathBuf {
        self.dir.join(format!("{}-{:09x}", self.stem, self.number))
    }

    /// The one in `dir` whose name is `name`.
    fn named(dir: &Path, name: &str) -> Option<Socket> {
        let (stem, number) = name.split_once('-')?;
        let hash = stem.strip_prefix(['r', 's'])?;
        let is_hex = |text: &str| text.bytes().all(|byte| byte.is_ascii_hexdigit());
        if hash.len() != STEM_DIGITS || !is_hex(hash) || number.len() != 9 || !is_hex(number) {
            return None;
        }
        Some(Socket {
            dir: dir.to_path_buf(),
            stem: stem.to_owned(),
            number: u64::from_str_radix(number, 16).ok()?,
        })
    }

    /// The next one after `last`. Processes that start at about the same time give the same answer,
    /// so that one connection is left behind and not one for each.
    fn next(dir: &Path, stem: &str, last: Option<u64>) -> Socket {
        let seconds = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |now| now.as_secs());
        Socket {
            dir: dir.to_path_buf(),
            stem: stem.to_owned(),
            number: (seconds / 10).max(last.map_or(0, |last| last + 1)),
        }
    }

    /// How old the connection is. `None` if its socket is gone or its time lies in the future.
    fn age(&self) -> Option<Duration> {
        let made = std::fs::symlink_metadata(self.path())
            .ok()?
            .modified()
            .ok()?;
        made.elapsed().ok()
    }

    /// Whether somebody waited for the connection and did not say that it answered.
    fn is_doubted(&self) -> bool {
        self.has(DOUBTED)
    }

    /// Says on the socket whether the connection is in doubt.
    fn doubt(&self, doubted: bool) {
        self.mark(DOUBTED, doubted);
    }

    /// Says on the socket that `legion stream` greets at the other end.
    pub(crate) fn greeted(&self) {
        self.mark(GREETED, true);
    }

    #[cfg(unix)]
    fn has(&self, mark: u32) -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::symlink_metadata(self.path())
            .is_ok_and(|meta| meta.permissions().mode() & mark != 0)
    }

    /// Sets or removes a permission to execute the socket, which means nothing for one, lets nobody
    /// in, and is gone with it.
    #[cfg(unix)]
    fn mark(&self, mark: u32, on: bool) {
        use std::os::unix::fs::PermissionsExt as _;
        let Ok(meta) = std::fs::symlink_metadata(self.path()) else {
            return;
        };
        let old = meta.permissions().mode() & (DOUBTED | GREETED);
        let mode = 0o600 | if on { old | mark } else { old & !mark };
        if !meta.is_dir() {
            let _ = std::fs::set_permissions(self.path(), std::fs::Permissions::from_mode(mode));
        }
    }

    #[cfg(not(unix))]
    fn has(&self, _mark: u32) -> bool {
        false
    }

    #[cfg(not(unix))]
    fn mark(&self, _mark: u32, _on: bool) {}

    /// Whether the connection was given up, so that only its name is left.
    fn is_given_up(&self) -> bool {
        std::fs::symlink_metadata(self.path()).is_ok_and(|meta| meta.is_dir())
    }

    /// Lets nobody join the connection any more, nor use its name. Gives whether that worked.
    fn give_up(&self) -> bool {
        let path = self.path();
        // An `ssh` that chose the name before can put its socket there in between.
        for _ in 0..5 {
            match std::fs::create_dir(&path) {
                Ok(()) => return true,
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return false,
                // Somebody else was faster.
                Err(_) if self.is_given_up() => return true,
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        false
    }
}

/// The permission that [`Socket::doubt`] sets, for the owner.
const DOUBTED: u32 = 0o100;

/// The permission that [`Socket::greeted`] sets, for a group that cannot enter the directory.
const GREETED: u32 = 0o010;

/// Every socket in `dir`.
fn sockets(dir: &Path) -> Vec<Socket> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Socket::named(dir, entry.file_name().to_str()?))
        .collect()
}

impl Shared {
    /// Whether the connection was there before this `ssh`, so it may be dead.
    pub(crate) fn was_there(&self) -> bool {
        self.found
    }

    /// The options that make `ssh` use this connection, or make it if it is not there.
    pub(crate) fn args(&self) -> Vec<String> {
        vec![
            "-S".to_owned(),
            self.socket.path().to_string_lossy().into_owned(),
            "-o".to_owned(),
            "ControlMaster=auto".to_owned(),
            "-o".to_owned(),
            format!("ControlPersist={}", IDLE.as_secs()),
        ]
    }

    /// Opens something over this connection, which was there, or over a new one: see [`first`].
    /// `timeout` is that for reaching the machine.
    pub(crate) async fn first<T>(
        &self,
        reused: impl Future<Output = T>,
        fresh: impl Future<Output = T>,
        timeout: Duration,
        reached: impl Fn(&T) -> bool,
    ) -> First<T> {
        let patience = head_start(timeout);
        let doubted = self.socket.is_doubted();
        let alone = if doubted { Duration::ZERO } else { patience };
        let watched = async {
            let mut reused = pin!(reused);
            if !doubted {
                if let Ok(answer) = tokio::time::timeout(DOUBT, &mut reused).await {
                    return answer;
                }
                self.socket.doubt(true);
            }
            let answer = reused.await;
            if reached(&answer) {
                self.socket.doubt(false);
            }
            answer
        };
        first(watched, alone, patience, fresh, &reached).await
    }

    /// Says that the connection is good although what was asked of it failed.
    pub(crate) fn keep(self) {
        self.socket.doubt(false);
    }

    /// What to keep until the transfer over this connection is over, and where to say that the
    /// other end greeted.
    pub(crate) fn into_transfer(self) -> (Socket, Option<FileLock>) {
        (self.socket, self.lane)
    }

    /// Gives up the connection that was there. What comes back is where to make the next one, or
    /// `None` if this one cannot be given up, and would be found again.
    pub(crate) fn retire(self) -> Option<Shared> {
        if !self.socket.give_up() {
            return None;
        }
        let Socket { dir, stem, number } = self.socket;
        Some(Shared {
            socket: Socket::next(&dir, &stem, Some(number)),
            found: false,
            lane: self.lane,
        })
    }
}

/// How long a session over a connection that was already there is waited for alone, out of the
/// `timeout` for reaching the machine.
fn head_start(timeout: Duration) -> Duration {
    (timeout / 4).min(Duration::from_millis(2500))
}

/// Who answered first.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum First<T> {
    /// The connection that was already there.
    Reused(T),
    /// A new one that shares nothing, after the other was silent for too long, or failed. How it
    /// failed comes second, if it did.
    Fresh(T, Option<T>),
    /// None: this is how the connection that was there failed before it was time to try a new one.
    Dead(T),
}

/// Opens something over the connection that was there and, when that takes longer than `alone`,
/// over a new one as well. Gives the first that `reached` the machine and drops the other. Silence can mean a dead connection or a machine that is slow to start `legion`, and this
/// way neither has to be told from the other. If the new one fails, the machine is most likely gone,
/// so the silent one gets no more than `patience`.
async fn first<T>(
    reused: impl Future<Output = T>,
    alone: Duration,
    patience: Duration,
    fresh: impl Future<Output = T>,
    reached: impl Fn(&T) -> bool,
) -> First<T> {
    let mut reused = pin!(reused);
    if let Ok(answer) = tokio::time::timeout(alone, &mut reused).await {
        return if reached(&answer) {
            First::Reused(answer)
        } else {
            First::Dead(answer)
        };
    }
    let mut fresh = pin!(fresh);
    tokio::select! {
        biased;
        answer = &mut reused => if reached(&answer) {
            First::Reused(answer)
        } else {
            First::Fresh(fresh.await, Some(answer))
        },
        answer = &mut fresh => {
            if reached(&answer) {
                return First::Fresh(answer, None);
            }
            match tokio::time::timeout(patience, reused).await {
                Ok(late) if reached(&late) => First::Reused(late),
                late => First::Fresh(answer, late.ok()),
            }
        }
    }
}

/// The connection to share for `subcommand` on `target`, or `None` to connect as before. `args` are
/// those of the `ssh` that will run, since a configuration can depend on them, and `timeout` is for
/// reaching the machine, of which this takes a part.
pub(crate) async fn plan(
    config: &ConfigStore,
    state_dir: &Path,
    target: &str,
    args: &[String],
    subcommand: Subcommand,
    timeout: Duration,
) -> Option<Shared> {
    if !cfg!(unix) || !config.get::<NodeFile>().is_ok_and(|node| node.ssh.reuse) {
        return None;
    }
    let dir = state_dir.join("ssh");
    // Before anything is run, since a directory that is too deep never changes.
    if !fits_ssh(&Socket::next(&dir, &stem(&[], subcommand), None).path()) {
        return None;
    }
    let question = ["-vv", "-G"].map(str::to_owned).into_iter();
    let question = question.chain(args.iter().cloned());
    let limit = head_start(timeout).min(LOCAL_LIMIT);
    // It holds nothing that it would have to put away first, so it is killed with what it started
    // by dropping it, and nothing waits until that is gone.
    let question = run(RunOptions::new(CommandSpec::argv("ssh", question)));
    let output = tokio::time::timeout(limit, question).await.ok()?.ok()?;
    let resolved = &output.stdout.text;
    // Two names that are not text read the same here.
    if resolved.contains(char::REPLACEMENT_CHARACTER) {
        return None;
    }
    let notes = &output.stderr;
    if !output.success() || output.stdout.truncated || notes.truncated {
        return None;
    }
    if !may_share(resolved, std::env::home_dir().as_deref()) || can_change(&notes.text) {
        return None;
    }
    private_dir(&dir).ok()?;
    let agent = std::env::var_os("SSH_AUTH_SOCK").unwrap_or_default();
    let tickets = std::env::var_os("KRB5CCNAME").unwrap_or_default();
    let provider = std::env::var_os("SSH_SK_PROVIDER").unwrap_or_default();
    if is_relative(&agent) || is_relative(ticket_file(&tickets)) || is_relative(&provider) {
        return None;
    }
    // Whether `legion stream` greets is known of one program, and another can be older.
    let command = match subcommand {
        Subcommand::Rpc => "",
        Subcommand::Stream => args.last()?.as_str(),
    };
    let identity = [
        target.as_bytes(),
        command.as_bytes(),
        &surroundings(),
        agent.as_encoded_bytes(),
        tickets.as_encoded_bytes(),
        provider.as_encoded_bytes(),
        // How long one call may take to connect does not make it another connection.
        &resolved
            .lines()
            .filter(|line| !line.starts_with("connecttimeout "))
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes(),
    ];
    let stem = stem(&identity, subcommand);
    let lane = match subcommand {
        Subcommand::Rpc => None,
        Subcommand::Stream => Some(lane(&dir, &stem)?),
    };
    let there = sockets(&dir);
    let newest = there
        .iter()
        .filter(|socket| socket.stem == stem)
        .max_by_key(|socket| socket.number);
    let newest_lives = newest.filter(|socket| !socket.is_given_up());
    if let Some(socket) = newest_lives
        && socket.age().is_some_and(|age| age < AGE)
    {
        // Nobody uses it now, so whoever made it got no greeting, or was stopped before.
        if subcommand == Subcommand::Stream && !socket.has(GREETED) {
            return None;
        }
        return Some(Shared {
            socket: socket.clone(),
            found: true,
            lane,
        });
    }
    // At the latest when a connection that is always in use is too old.
    sweep(&there);
    if let Some(socket) = newest_lives {
        let found = Shared {
            socket: socket.clone(),
            found: true,
            lane,
        };
        return found.retire();
    }
    let socket = Socket::next(&dir, &stem, newest.map(|socket| socket.number));
    takes_sockets(&socket.path()).then_some(Shared {
        socket,
        found: false,
        lane,
    })
}

/// The right to send a transfer over the connections called `stem`, or `None` while another has it:
/// two at once over one connection take longer than each over its own. The files are never removed,
/// since a lock on a removed one keeps nobody out, so there is a fixed number of them, and now and
/// then two that have nothing to do with each other use the same.
fn lane(dir: &Path, stem: &str) -> Option<FileLock> {
    let digits = stem.get(1..3)?;
    FileLock::try_acquire(dir.join(format!("lane-{digits}")), LockMode::Exclusive).ok()
}

/// Where this process runs, as far as a connection depends on it. The `ssh` that holds one ends
/// with the service, container or login session it was started in, and every session over it with
/// it, so only processes of the same one share. Another network can have another machine at the
/// same address.
#[cfg(target_os = "linux")]
fn surroundings() -> Vec<u8> {
    use std::os::unix::ffi::OsStringExt as _;
    let mut found = std::fs::read("/proc/self/cgroup").unwrap_or_default();
    for namespace in ["cgroup", "net", "pid"] {
        if let Ok(link) = std::fs::read_link(format!("/proc/self/ns/{namespace}")) {
            found.extend(link.into_os_string().into_vec());
        }
    }
    found
}

#[cfg(not(target_os = "linux"))]
fn surroundings() -> Vec<u8> {
    Vec::new()
}

/// Whether a socket can be made at `socket`. `ssh` fails where it cannot, instead of connecting
/// without, such as in a directory that may not be written or on a file system without sockets. It
/// makes the socket under another name first and then links it, so that is what is tried.
#[cfg(unix)]
fn takes_sockets(socket: &Path) -> bool {
    let named = |suffix: &str| {
        let mut path = socket.as_os_str().to_owned();
        path.push(format!(".{}{suffix}", std::process::id()));
        PathBuf::from(path)
    };
    let (first, second) = (named("a"), named("b"));
    let made = std::os::unix::net::UnixListener::bind(&first)
        .and_then(|_| std::fs::hard_link(&first, &second))
        .is_ok();
    let _ = std::fs::remove_file(&first);
    let _ = std::fs::remove_file(&second);
    made
}

#[cfg(not(unix))]
fn takes_sockets(_socket: &Path) -> bool {
    false
}

/// Whether the configuration `ssh -G` printed leaves sharing to Legion, and a second session would
/// get what a second connection would.
fn may_share(resolved: &str, home: Option<&Path>) -> bool {
    let mut is_config = false;
    for line in resolved.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        let leaves_it = match key {
            "hostname" => {
                is_config = true;
                true
            }
            "controlmaster"
            | "canonicalizehostname"
            | "tunnel"
            | "forwardagent"
            | "forwardx11"
            | "gssapidelegatecredentials"
            | "permitlocalcommand" => matches!(value, "no" | "false"),
            // `no` is the name of a file or a command here.
            "controlpath" | "proxyjump" | "proxycommand" | "knownhostscommand"
            | "pkcs11provider" => value == "none",
            "localforward" | "remoteforward" | "dynamicforward" => false,
            // What the environment names here is part of the socket's name.
            "identityagent" if value == "SSH_AUTH_SOCK" => true,
            "securitykeyprovider" if matches!(value, "internal" | "$SSH_SK_PROVIDER") => true,
            "identityfile"
            | "certificatefile"
            | "identityagent"
            | "securitykeyprovider"
            | "revokedhostkeys" => is_same_for_everybody(value),
            "userknownhostsfile" | "globalknownhostsfile" => is_one_list(value, home),
            _ => true,
        };
        if !leaves_it {
            return false;
        }
    }
    is_config
}

/// Whether a path in the configuration names one file whoever asks. `ssh -G` prints a variable of
/// the environment as it is written, and a relative path depends on the current directory.
fn is_same_for_everybody(path: &str) -> bool {
    path == "none" || (path.starts_with(['/', '~']) && !path.contains('$'))
}

/// Where `ssh` looks for the hosts that everybody on the machine knows: the system's, and that of
/// Homebrew on both kinds of Mac.
const EVERYBODYS_KNOWN_HOSTS: [&str; 3] = [
    "/etc/ssh/ssh_known_hosts",
    "/opt/homebrew/etc/ssh/ssh_known_hosts",
    "/usr/local/etc/ssh/ssh_known_hosts",
];

/// Whether `files` means one list of files. `ssh -G` prints one file with a space in its name like
/// two, so more than one are only taken if they are what `ssh` uses when nobody says, which for a
/// user is in `home`. One file that is called like those two together is still taken for them.
fn is_one_list(files: &str, home: Option<&Path>) -> bool {
    let first = files.split(' ').next().unwrap_or_default();
    let usual = EVERYBODYS_KNOWN_HOSTS.contains(&first)
        || home.is_some_and(|home| Path::new(first) == home.join(".ssh/known_hosts"));
    is_same_for_everybody(first)
        && (files == first || (usual && files == format!("{first} {first}2")))
}

/// Whether the `ssh` that connects can come to another configuration than the one that was asked a
/// moment before, and so to another machine: a command in it decides, or the network this one is
/// in. `notes` is what `ssh -vv -G` says about how it read the configuration. It repeats a `Match`
/// as it was written, so with capitals and quotes wherever they were, and cuts a long one off,
/// whose end is then not known.
fn can_change(notes: &str) -> bool {
    notes.lines().any(|line| {
        let plain = line.replace(['"', '\'', '\\'], "").to_lowercase();
        plain.contains("executing command:")
            || (plain.contains("checking match for")
                && (plain.contains("localnetwork") || line.len() >= LONGEST_NOTE))
    })
}

/// How long a line in the notes of `ssh` may be for it to be all of it. It cuts them at 1 KiB.
const LONGEST_NOTE: usize = 900;

/// Whether `path` is another one in another directory.
fn is_relative(path: &OsStr) -> bool {
    !path.is_empty() && !Path::new(path).has_root()
}

/// The path in what the environment says about a Kerberos ticket cache, if it is one. Its kind can
/// be in front (`FILE:`, `KCM:`).
fn ticket_file(tickets: &OsStr) -> &OsStr {
    let Some(text) = tickets.to_str() else {
        return tickets;
    };
    match text.split_once(':') {
        Some(("FILE" | "DIR", path)) => OsStr::new(path),
        Some((kind, _)) if !kind.contains('/') => OsStr::new(""),
        _ => tickets,
    }
}

/// What the sockets of connections for `subcommand` with this `identity` are called, before the
/// number. Every part of `identity` counts.
fn stem(identity: &[&[u8]], subcommand: Subcommand) -> String {
    let kind = match subcommand {
        Subcommand::Rpc => 'r',
        Subcommand::Stream => 's',
    };
    let mut hasher = blake3::Hasher::new();
    for part in identity {
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    format!("{kind}{}", &hasher.finalize().to_hex()[..STEM_DIGITS])
}

/// How much of the hash a socket's name has.
const STEM_DIGITS: usize = 20;

/// Whether `ssh` takes `socket` as it is written: it expands `%`, `$` and `~` in the path, and the
/// system limits how long it may be.
fn fits_ssh(socket: &Path) -> bool {
    socket.to_str().is_some_and(|path| {
        path.len() <= LONGEST_SOCKET
            && path.starts_with('/')
            && path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+".contains(&byte))
    })
}

/// Gives up the connections among `there` that nobody may join any more, such as those of a
/// configuration that changed, or whose `ssh` was killed, and forgets the names that were given up
/// long ago.
fn sweep(there: &[Socket]) {
    for socket in there {
        let age = socket.age();
        if socket.is_given_up() {
            if age.is_some_and(|age| age > TAKEN) {
                let _ = std::fs::remove_dir(socket.path());
            }
        } else if age.is_none_or(|age| age > AGE + GRACE) {
            socket.give_up();
        }
    }
}

/// Makes `dir` if it is not there and only lets its owner in: whoever can open a socket in it can
/// run commands on the machine behind it.
#[cfg(unix)]
fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(std::io::ErrorKind::NotADirectory.into());
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn private_dir(_dir: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const PLAIN: &str = "host pi\nuser me\nhostname 192.0.2.7\nport 22\ncontrolmaster false\n\
                         controlpersist no\nforwardagent no\nforwardx11 no\n\
                         permitlocalcommand no\ntunnel false\nclearallforwardings no\n";

    #[test]
    fn a_configuration_that_shares_or_belongs_to_one_login_is_left_alone() {
        let may_share = |resolved: &str| may_share(resolved, Some(Path::new("/home/me")));
        assert!(may_share(PLAIN));
        for usual in [
            "controlpath none",
            "identityfile ~/.ssh/id_ed25519",
            "identityagent SSH_AUTH_SOCK",
            "securitykeyprovider $SSH_SK_PROVIDER",
            "userknownhostsfile /home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
            "userknownhostsfile /home/me/known",
            "globalknownhostsfile /etc/ssh/ssh_known_hosts /etc/ssh/ssh_known_hosts2",
            "globalknownhostsfile /opt/homebrew/etc/ssh/ssh_known_hosts \
             /opt/homebrew/etc/ssh/ssh_known_hosts2",
            "globalknownhostsfile none",
        ] {
            assert!(may_share(&format!("{PLAIN}{usual}\n")), "{usual}");
        }
        for own in [
            "controlmaster auto",
            "controlmaster true",
            "controlpath /home/me/.ssh/%C",
            "localforward 8080 [localhost]:80",
            "remoteforward 8080 [localhost]:80",
            "dynamicforward 1080",
            "tunnel point-to-point",
            "proxyjump gate",
            "proxycommand nc %h %p",
            "forwardagent yes",
            "forwardagent /run/agent",
            "forwardx11 yes",
            "gssapidelegatecredentials yes",
            "permitlocalcommand yes",
            "identityfile ${KEY}",
            "identityfile keys/mine",
            "certificatefile ~/.ssh/${USER}-cert.pub",
            "identityagent $AGENT",
            "identityfile SSH_AUTH_SOCK",
            "securitykeyprovider $TOKEN",
            "securitykeyprovider token.so",
            "pkcs11provider /usr/lib/token.so",
            "knownhostscommand /usr/bin/keys %H",
            "userknownhostsfile /home/me/known known",
            "userknownhostsfile /home/me/known /home/me/others",
            "globalknownhostsfile /home/me/known  /home/me/known2",
            "userknownhostsfile /a/known_hosts /a/known_hosts2",
            "canonicalizehostname always",
            "controlpath no",
            "proxycommand false",
        ] {
            let plain: String = PLAIN
                .lines()
                .filter(|line| line.split(' ').next() != own.split(' ').next())
                .map(|line| format!("{line}\n"))
                .collect();
            assert!(!may_share(&format!("{plain}{own}\n")), "{own}");
        }
        // Whatever printed this is not the `ssh` that is known here.
        assert!(!may_share(""));
        assert!(!may_share("usage: ssh [-46AaCfGgKkMNnqsTtVvXxYy]"));
    }

    #[test]
    fn a_configuration_that_depends_on_the_moment_is_noticed() {
        let plain = "debug1: Reading configuration data /home/me/.ssh/config\n\
                     debug2: checking match for 'host pi' host pi originally pi\n";
        assert!(!can_change(plain));
        for more in [
            "debug1: Executing command: 'at-home'",
            "debug2: checking match for 'localnetwork 192.0.2.0/24' host pi originally pi",
            "debug2: checking match for 'LocalNetwork 192.0.2.0/24' host pi originally pi",
            "debug2: checking match for 'Local\"Network\" 192.0.2.0/24' host pi originally pi",
            &format!(
                "debug2: checking match for 'user '*' host {}",
                "a".repeat(1000)
            ),
        ] {
            assert!(can_change(&format!("{plain}{more}\n")), "{more}");
        }
    }

    #[test]
    fn a_socket_belongs_to_one_purpose_and_everything_it_is_named_after() {
        let first = stem(&[b"pi", b"agent"], Subcommand::Rpc);
        assert_eq!(first, stem(&[b"pi", b"agent"], Subcommand::Rpc));
        for other in [
            stem(&[b"pi", b"other"], Subcommand::Rpc),
            stem(&[b"pia", b"gent"], Subcommand::Rpc),
            stem(&[b"pi", b"agent"], Subcommand::Stream),
        ] {
            assert_ne!(first, other);
        }
        let dir = Path::new("/home/me/.local/state/legion/ssh");
        let socket = Socket::next(dir, &first, None);
        assert!(fits_ssh(&socket.path()), "{}", socket.path().display());
        let name = socket.path().file_name().unwrap().to_owned();
        assert_eq!(Socket::named(dir, name.to_str().unwrap()), Some(socket));
        for other in ["lane-0a", "notes", &first, &format!("{first}-12")] {
            assert_eq!(Socket::named(dir, other), None, "{other}");
        }
    }

    fn at_age(socket: &Socket, age: Duration) -> std::io::Result<()> {
        std::fs::File::create(socket.path())?.set_modified(SystemTime::now() - age)
    }

    #[test]
    fn giving_up_a_connection_leaves_the_one_that_replaced_it() {
        let home = tempfile::tempdir().unwrap();
        let old = Socket::next(home.path(), &stem(&[], Subcommand::Rpc), None);
        at_age(&old, Duration::ZERO).unwrap();
        // Two processes find the same dead connection.
        let seen = || Shared {
            socket: old.clone(),
            found: true,
            lane: None,
        };
        let (one, other) = (seen(), seen());
        let next = one.retire().unwrap();
        assert!(!next.was_there());
        assert!(old.is_given_up());
        assert!(next.socket.number > old.number);
        at_age(&next.socket, Duration::ZERO).unwrap();
        assert_eq!(other.retire().unwrap().socket, next.socket);
        assert!(!next.socket.is_given_up());
    }

    #[test]
    fn the_name_of_a_connection_that_was_given_up_stays_taken() {
        use std::os::unix::net::UnixListener;
        let home = tempfile::tempdir().unwrap();
        let old = Socket::next(home.path(), &stem(&[], Subcommand::Rpc), None);
        let listener = UnixListener::bind(old.path()).unwrap();
        assert!(old.give_up());
        assert!(old.give_up());
        // The `ssh` behind it ends and removes what has the name, and another one would take it.
        drop(listener);
        assert!(std::fs::remove_file(old.path()).is_err());
        assert!(UnixListener::bind(old.path()).is_err());
        // Whoever looks now finds no connection, but does not choose the same name.
        let there = sockets(home.path());
        assert_eq!(there, std::slice::from_ref(&old));
        assert!(Socket::next(home.path(), &old.stem, Some(old.number)).number > old.number);

        sweep(&there);
        assert!(old.is_given_up());
        let long_ago = SystemTime::now() - TAKEN - Duration::from_secs(1);
        let made = std::fs::File::open(old.path()).unwrap();
        made.set_modified(long_ago).unwrap();
        sweep(&there);
        assert!(!old.path().exists());
    }

    #[test]
    fn an_agent_or_ticket_cache_of_the_current_directory_is_noticed() {
        for path in ["", "/run/agent", "/run/a:b"] {
            assert!(!is_relative(OsStr::new(path)), "{path}");
        }
        for path in ["agent", "./agent", "agent:1"] {
            assert!(is_relative(OsStr::new(path)), "{path}");
        }
        for same in ["", "/tmp/cc", "FILE:/tmp/cc", "KCM:", "KEYRING:session:me"] {
            assert!(!is_relative(ticket_file(OsStr::new(same))), "{same}");
        }
        for other in ["cc", "./a:b", "FILE:cc", "DIR:cc"] {
            assert!(is_relative(ticket_file(OsStr::new(other))), "{other}");
        }
    }

    #[test]
    fn only_old_sockets_are_swept() {
        let home = tempfile::tempdir().unwrap();
        let old = AGE + GRACE + Duration::from_secs(1);
        let mut made = Vec::new();
        for (name, age) in [("a", old), ("b", AGE), ("c", Duration::ZERO)] {
            let socket = Socket::next(
                home.path(),
                &stem(&[name.as_bytes()], Subcommand::Rpc),
                None,
            );
            at_age(&socket, age).unwrap();
            made.push(socket.path());
        }
        std::fs::write(home.path().join("lane-00"), "").unwrap();
        let there = sockets(home.path());
        assert_eq!(there.len(), 3);
        sweep(&there);
        let left: Vec<bool> = made.iter().map(|path| path.is_file()).collect();
        assert_eq!(left, [false, true, true]);
    }

    #[test]
    fn a_path_that_ssh_or_the_system_would_read_otherwise_is_not_used() {
        for path in [
            "relative/socket",
            "/home/me/100%/socket",
            "/home/me/$HOME/socket",
            "/home/me/a b/socket",
        ] {
            assert!(!fits_ssh(Path::new(path)), "{path}");
        }
        let longest = format!("/{}", "a".repeat(LONGEST_SOCKET - 1));
        assert!(fits_ssh(Path::new(&longest)));
        assert!(!fits_ssh(Path::new(&format!("{longest}a"))));
    }

    /// Runs [`first`] with connections that answer after so many seconds, or fail then (`Err`).
    async fn race(reused: Result<u64, u64>, fresh: Result<u64, u64>) -> (First<bool>, u64) {
        let answer = |after: Result<u64, u64>| async move {
            let (Ok(seconds) | Err(seconds)) = after;
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            after.is_ok()
        };
        let started = tokio::time::Instant::now();
        let head_start = Duration::from_secs(2);
        let won = first(
            answer(reused),
            head_start,
            head_start,
            answer(fresh),
            |reached| *reached,
        )
        .await;
        (won, started.elapsed().as_secs())
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_connection_that_reaches_the_machine_is_used() {
        // Quick, slow but sooner than a new one, and dead without a word.
        assert_eq!(race(Ok(1), Ok(5)).await, (First::Reused(true), 1));
        assert_eq!(race(Ok(6), Ok(5)).await, (First::Reused(true), 6));
        assert_eq!(race(Ok(99), Ok(5)).await, (First::Fresh(true, None), 7));
        // It fails at once, or only after a new one was begun.
        assert_eq!(race(Err(1), Ok(5)).await, (First::Dead(false), 1));
        assert_eq!(
            race(Err(3), Ok(5)).await,
            (First::Fresh(true, Some(false)), 7)
        );
        // No new one is to be had.
        assert_eq!(race(Ok(4), Err(1)).await, (First::Reused(true), 4));
        assert_eq!(
            race(Err(4), Err(1)).await,
            (First::Fresh(false, Some(false)), 4)
        );
        // Nor is there an answer: the machine is gone, which is not waited for until the end.
        assert_eq!(race(Ok(99), Err(1)).await, (First::Fresh(false, None), 5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_did_not_answer_somebody_is_not_waited_for_alone() {
        use std::os::unix::net::UnixListener;
        let home = tempfile::tempdir().unwrap();
        let socket = Socket::next(home.path(), &stem(&[], Subcommand::Rpc), None);
        let _listener = UnixListener::bind(socket.path()).unwrap();
        let shared = Shared {
            socket: socket.clone(),
            found: true,
            lane: None,
        };
        let answer = async |after: u64| {
            tokio::time::sleep(Duration::from_millis(after)).await;
            after
        };
        let limit = Duration::from_secs(8);
        // A quick answer leaves no trace, and neither does a slow one.
        for after in [100, 1900] {
            let won = shared.first(answer(after), answer(100), limit, |_| true);
            assert_eq!(won.await, First::Reused(after));
            assert!(!socket.is_doubted());
        }
        // The caller is killed while it waits.
        let opening = shared.first(answer(99_000), answer(100), limit, |_| true);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), opening)
                .await
                .is_err()
        );
        assert!(socket.is_doubted());
        // The next one does not wait for the same.
        let started = tokio::time::Instant::now();
        let won = shared.first(answer(99_000), answer(100), limit, |_| true);
        assert_eq!(won.await, First::Fresh(100, None));
        assert!(started.elapsed() < Duration::from_millis(200));
        // It was only slow.
        let won = shared.first(answer(50), answer(100), limit, |_| true);
        assert_eq!(won.await, First::Reused(50));
        assert!(!socket.is_doubted());
    }

    #[test]
    fn a_connection_that_was_there_leaves_time_for_a_new_one() {
        for (timeout, alone) in [(10_000, 2500), (4000, 1000)] {
            assert_eq!(
                head_start(Duration::from_millis(timeout)),
                Duration::from_millis(alone)
            );
        }
    }

    #[test]
    fn a_transfer_has_its_connection_to_itself() {
        let home = tempfile::tempdir().unwrap();
        let stem = stem(&[], Subcommand::Stream);
        let held = lane(home.path(), &stem).unwrap();
        assert!(lane(home.path(), &stem).is_none());
        drop(held);
        assert!(lane(home.path(), &stem).is_some());
    }

    #[test]
    fn a_directory_that_takes_no_sockets_is_noticed() {
        let home = tempfile::tempdir().unwrap();
        assert!(takes_sockets(&home.path().join("socket")));
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
        assert!(!takes_sockets(&home.path().join("missing/socket")));
    }

    #[test]
    fn the_directory_of_the_sockets_is_private_and_not_followed() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("ssh");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        let link = home.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(private_dir(&link).is_err());
    }
}

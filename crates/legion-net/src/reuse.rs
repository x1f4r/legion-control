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
//!   nothing is added.
//! - **A connection is not used for long.** It ends [`IDLE`] after its last session, and takes no
//!   new ones after [`AGE`], so a key, an `authorized_keys` line or a host key that changed is
//!   looked at again by then however busy the connection is.
//! - **A dead connection costs a moment, not the call, and a slow machine costs nothing.** What is
//!   opened over a connection that was already there has to answer before anything is asked of it.
//!   If that takes long, a new connection is tried beside it and the first to answer is used (see
//!   [`first`]). Only one that lost is given up.
//! - **A transfer has a connection to itself**: neither the calls beside it nor another transfer
//!   waits for its bytes. Only transfers that follow each other share one.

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

/// The longest `ssh -G`, `ssh -O stop` or waiting for another process that does the latter may
/// take. All are local.
const LOCAL_LIMIT: Duration = Duration::from_secs(2);

/// The longest socket path: macOS takes 103 bytes, and ssh first binds the path with 17 more.
const LONGEST_SOCKET: usize = 103 - 17;

/// Held while a connection is taken out of use.
const LOCK: &str = "lock";

/// What the lock file of a transfer's connection adds to the name of its socket.
const LANE: &str = ".use";

/// Where the connection for one `ssh` is, and which one was there already.
#[derive(Debug)]
pub(crate) struct Shared {
    socket: PathBuf,
    found: Option<Found>,
    /// Held for as long as a transfer uses the connection.
    lane: Option<FileLock>,
}

/// What tells the socket of one connection from that of a later one with the same name. A file
/// system may give the number of a removed file to the next one, so the time is part of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Found {
    file: (u64, u64),
    made: SystemTime,
}

impl Found {
    fn at(socket: &Path) -> Option<Found> {
        let meta = std::fs::symlink_metadata(socket).ok()?;
        Some(Found {
            file: file_id(&meta),
            made: meta.modified().ok()?,
        })
    }

    /// Whether the connection may take new sessions. A time in the future says nothing about that.
    fn is_young(&self) -> bool {
        self.made.elapsed().is_ok_and(|age| age < AGE)
    }
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

impl Shared {
    /// Whether the connection was there before this `ssh`, so it may be dead.
    pub(crate) fn was_there(&self) -> bool {
        self.found.is_some()
    }

    /// The options that make `ssh` use this connection, or make it if it is not there.
    pub(crate) fn args(&self) -> Vec<String> {
        vec![
            "-S".to_owned(),
            self.socket.to_string_lossy().into_owned(),
            "-o".to_owned(),
            "ControlMaster=auto".to_owned(),
            "-o".to_owned(),
            format!("ControlPersist={}", IDLE.as_secs()),
        ]
    }

    /// What to keep until the transfer over this connection is over.
    pub(crate) fn take_lane(&mut self) -> Option<FileLock> {
        self.lane.take()
    }

    /// Takes the connection that was there out of use, unless another process already did.
    /// Sessions that still run over it go on. What comes back is where to make the next one, or
    /// `None` if this one is still in the way.
    pub(crate) async fn retire(self, target: &str) -> Option<Shared> {
        let Some(found) = self.found else {
            return Some(self);
        };
        let lock = self.socket.with_file_name(LOCK);
        let _lock = tokio::task::spawn_blocking(move || {
            FileLock::acquire_private_timeout(lock, LockMode::Exclusive, LOCAL_LIMIT)
        })
        .await
        .ok()?
        .ok()?;
        // Whoever held the lock before may have made room for a new connection, which is fine.
        if Found::at(&self.socket) == Some(found) {
            let args = [
                "-O",
                "stop",
                "-S",
                &self.socket.to_string_lossy(),
                "--",
                target,
            ]
            .map(str::to_owned);
            let options = RunOptions::new(CommandSpec::argv("ssh", args)).timeout(LOCAL_LIMIT);
            let _ = run(options).await;
            // ssh removes the socket itself, unless nobody answers on it any more.
            if Found::at(&self.socket) == Some(found) {
                std::fs::remove_file(&self.socket).ok()?;
            }
        }
        Some(Shared {
            found: None,
            ..self
        })
    }
}

/// How long a session over a connection that was already there is waited for alone, out of the
/// `timeout` for reaching the machine.
pub(crate) fn head_start(timeout: Duration) -> Duration {
    (timeout / 4).min(Duration::from_millis(2500))
}

/// Who answered first.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum First<T> {
    /// The connection that was already there.
    Reused(T),
    /// A new one that shares nothing, after the other was silent for too long, or failed.
    Fresh(T),
    /// None: the connection that was there failed before it was time to try a new one.
    Dead,
}

/// Opens something over the connection that was there and, when that takes longer than
/// `head_start`, over a new one as well. Gives the first that `reached` the machine and drops the
/// other. Silence can mean a dead connection or a machine that is slow to start `legion`, and this
/// way neither has to be told from the other.
pub(crate) async fn first<T>(
    reused: impl Future<Output = T>,
    head_start: Duration,
    fresh: impl Future<Output = T>,
    reached: impl Fn(&T) -> bool,
) -> First<T> {
    let mut reused = pin!(reused);
    if let Ok(answer) = tokio::time::timeout(head_start, &mut reused).await {
        return if reached(&answer) {
            First::Reused(answer)
        } else {
            First::Dead
        };
    }
    let mut fresh = pin!(fresh);
    tokio::select! {
        biased;
        answer = &mut reused => if reached(&answer) {
            First::Reused(answer)
        } else {
            First::Fresh(fresh.await)
        },
        answer = &mut fresh => {
            if !reached(&answer) {
                let late = reused.await;
                if reached(&late) {
                    return First::Reused(late);
                }
            }
            First::Fresh(answer)
        }
    }
}

/// The connection to share for `subcommand` on `target`, or `None` to connect as before. `args` are
/// those of the `ssh` that will run, since a configuration can depend on them.
pub(crate) async fn plan(
    config: &ConfigStore,
    state_dir: &Path,
    target: &str,
    args: &[String],
    subcommand: Subcommand,
) -> Option<Shared> {
    if !cfg!(unix) || !config.get::<NodeFile>().is_ok_and(|node| node.ssh.reuse) {
        return None;
    }
    let dir = state_dir.join("ssh");
    // Before anything is run, since a directory that is too deep never changes.
    if !fits_ssh(&socket_path(&dir, &[], subcommand)) {
        return None;
    }
    let args = std::iter::once("-G".to_owned()).chain(args.iter().cloned());
    let output = run(RunOptions::new(CommandSpec::argv("ssh", args)).timeout(LOCAL_LIMIT))
        .await
        .ok()?;
    let resolved = &output.stdout.text;
    if !output.success() || output.stdout.truncated || !may_share(resolved) {
        return None;
    }
    private_dir(&dir).ok()?;
    let agent = std::env::var_os("SSH_AUTH_SOCK").unwrap_or_default();
    let tickets = std::env::var_os("KRB5CCNAME").unwrap_or_default();
    let identity = [
        target.as_bytes(),
        &surroundings(),
        agent.as_encoded_bytes(),
        tickets.as_encoded_bytes(),
        // How long one call may take to connect does not make it another connection.
        &resolved
            .lines()
            .filter(|line| !line.starts_with("connecttimeout "))
            .collect::<Vec<_>>()
            .join("\n")
            .into_bytes(),
    ];
    let socket = socket_path(&dir, &identity, subcommand);
    let lane = match subcommand {
        Subcommand::Rpc => None,
        Subcommand::Stream => Some(lane(&socket)?),
    };
    let found = Found::at(&socket);
    let shared = Shared {
        socket,
        found,
        lane,
    };
    match found {
        Some(found) if found.is_young() => Some(shared),
        Some(_) => shared.retire(target).await,
        None => {
            sweep(&dir);
            takes_sockets(&shared.socket).then_some(shared)
        }
    }
}

/// The right to send a transfer over the connection at `socket`, or `None` while another has it:
/// two at once over one connection take longer than each over its own.
fn lane(socket: &Path) -> Option<FileLock> {
    let mut path = socket.as_os_str().to_owned();
    path.push(LANE);
    FileLock::try_acquire(PathBuf::from(path), LockMode::Exclusive).ok()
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
fn may_share(resolved: &str) -> bool {
    let mut is_config = false;
    for line in resolved.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        let on = !matches!(value, "no" | "false" | "none" | "");
        match key {
            "hostname" => is_config = true,
            "controlmaster"
            | "controlpath"
            | "tunnel"
            | "proxyjump"
            | "proxycommand"
            | "forwardagent"
            | "forwardx11"
            | "gssapidelegatecredentials"
            | "permitlocalcommand"
                if on =>
            {
                return false;
            }
            "localforward" | "remoteforward" | "dynamicforward" => return false,
            _ => {}
        }
    }
    is_config
}

/// Names the socket after every part of `identity`.
fn socket_path(dir: &Path, identity: &[&[u8]], subcommand: Subcommand) -> PathBuf {
    let kind = match subcommand {
        Subcommand::Rpc => 'r',
        Subcommand::Stream => 's',
    };
    let mut hasher = blake3::Hasher::new();
    for part in identity {
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    let name = &hasher.finalize().to_hex()[..SOCKET_DIGITS];
    dir.join(format!("{kind}{name}"))
}

/// How much of the hash a socket's name has.
const SOCKET_DIGITS: usize = 24;

/// Whether `name` is one that [`socket_path`] gives.
fn is_socket_name(name: &str) -> bool {
    name.strip_prefix(['r', 's']).is_some_and(|hash| {
        hash.len() == SOCKET_DIGITS && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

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

/// Removes the sockets of connections nobody may join any more, such as those of a configuration
/// that changed, or left behind by an `ssh` that was killed. One that still listens only loses its
/// name.
fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let (path, name) = (entry.path(), entry.file_name());
        let name = name.to_str().unwrap_or_default();
        if Found::at(&path).is_none_or(|found| found.is_young()) {
            continue;
        }
        let unused = match name.strip_suffix(LANE) {
            Some(name) => {
                is_socket_name(name) && FileLock::try_acquire(&path, LockMode::Exclusive).is_ok()
            }
            None => is_socket_name(name),
        };
        if unused {
            let _ = std::fs::remove_file(path);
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
        assert!(may_share(PLAIN));
        assert!(may_share(&format!("{PLAIN}controlpath none\n")));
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
    fn a_socket_belongs_to_one_purpose_and_everything_it_is_named_after() {
        let dir = Path::new("/home/me/.local/state/legion/ssh");
        let path = |identity: &[&[u8]], subcommand| socket_path(dir, identity, subcommand);
        let first = path(&[b"pi", b"agent"], Subcommand::Rpc);
        assert_eq!(first, path(&[b"pi", b"agent"], Subcommand::Rpc));
        assert!(fits_ssh(&first), "{}", first.display());
        assert!(is_socket_name(first.file_name().unwrap().to_str().unwrap()));
        for other in [
            path(&[b"pi", b"other"], Subcommand::Rpc),
            path(&[b"pia", b"gent"], Subcommand::Rpc),
            path(&[b"pi", b"agent"], Subcommand::Stream),
        ] {
            assert_ne!(first, other);
        }
    }

    fn at_age(path: &Path, age: Duration) -> std::io::Result<()> {
        std::fs::File::create(path)?.set_modified(SystemTime::now() - age)
    }

    #[tokio::test]
    async fn only_the_connection_that_was_seen_is_retired() {
        let home = tempfile::tempdir().unwrap();
        let socket = home.path().join("socket");
        at_age(&socket, Duration::from_secs(60)).unwrap();
        let found = Found::at(&socket);
        let seen = || Shared {
            socket: socket.clone(),
            found,
            lane: None,
        };
        assert!(seen().was_there());
        // Another process was faster and made a new one.
        std::fs::remove_file(&socket).unwrap();
        at_age(&socket, Duration::ZERO).unwrap();
        let replacement = Found::at(&socket);
        let next = seen().retire("pi").await.unwrap();
        assert!(!next.was_there());
        assert_eq!(Found::at(&socket), replacement);

        // Nobody else may be at it at the same time.
        let held = FileLock::acquire(home.path().join(LOCK), LockMode::Exclusive).unwrap();
        assert!(seen().retire("pi").await.is_none());
        drop(held);
    }

    #[test]
    fn only_old_sockets_are_swept() {
        let home = tempfile::tempdir().unwrap();
        let name = |letter: &str| format!("r{}", letter.repeat(SOCKET_DIGITS));
        let old = AGE + Duration::from_secs(1);
        for (name, age) in [
            (name("a"), old),
            (name("b"), Duration::ZERO),
            (name("c") + LANE, old),
            (name("d") + LANE, old),
            (LOCK.to_owned(), old),
            ("notes".to_owned(), old),
        ] {
            at_age(&home.path().join(name), age).unwrap();
        }
        let _used = lane(&home.path().join(name("d"))).unwrap();
        sweep(home.path());
        for gone in [name("a"), name("c") + LANE] {
            assert!(!home.path().join(&gone).exists(), "{gone}");
        }
        for kept in [&name("b"), &(name("d") + LANE), LOCK, "notes"] {
            assert!(home.path().join(kept).exists(), "{kept}");
        }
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
        let won = first(answer(reused), head_start, answer(fresh), |reached| {
            *reached
        })
        .await;
        (won, started.elapsed().as_secs())
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_connection_that_reaches_the_machine_is_used() {
        // Quick, slow but sooner than a new one, and dead without a word.
        assert_eq!(race(Ok(1), Ok(5)).await, (First::Reused(true), 1));
        assert_eq!(race(Ok(6), Ok(5)).await, (First::Reused(true), 6));
        assert_eq!(race(Ok(99), Ok(5)).await, (First::Fresh(true), 7));
        // It fails at once, or only after a new one was begun.
        assert_eq!(race(Err(1), Ok(5)).await, (First::Dead, 1));
        assert_eq!(race(Err(3), Ok(5)).await, (First::Fresh(true), 7));
        // No new one is to be had.
        assert_eq!(race(Ok(9), Err(1)).await, (First::Reused(true), 9));
        assert_eq!(race(Err(9), Err(1)).await, (First::Fresh(false), 9));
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
        let socket = home.path().join("socket");
        let held = lane(&socket).unwrap();
        assert!(lane(&socket).is_none());
        drop(held);
        assert!(lane(&socket).is_some());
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

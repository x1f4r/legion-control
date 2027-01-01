//! One SSH connection for the calls of many `legion` processes.
//!
//! A command line, an agent's hook and a script each start a `legion` of their own, and each used
//! to pay for a whole SSH handshake to ask one question. On Unix, OpenSSH can keep the connection
//! of the first and carry the others over it (`ControlMaster`). This module decides when it may,
//! where the connection's socket is, and when it is given up.
//!
//! - **Only what would be the same connection is shared.** The socket is named after the target and
//!   everything `ssh -G` resolves for it: host, port, user, keys, host key alias, known hosts,
//!   proxies. Two names for one address, or one name after its configuration changed, never share.
//! - **The user's own setting wins.** If their configuration sets `ControlMaster` or `ControlPath`,
//!   nothing is added. Neither is it where a connection would hold forwarded ports open.
//! - **A connection is not used for long.** It ends [`IDLE_S`] after its last session, and takes no
//!   new ones after [`AGE_S`], so a key, an `authorized_keys` line or a host key that changed is
//!   looked at again by then however busy the connection is.
//! - **A dead connection costs a moment, not the call.** What is opened over a connection that was
//!   already there has to answer before anything is asked of it (see [`first_answer_within`]). If
//!   it does not, the connection takes no more sessions and a new one is made.
//! - **Calls and bulk data are apart**, so a transfer does not hold up the calls beside it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use legion_core::config::{ConfigStore, NodeFile};
use legion_link::Subcommand;
use legion_os::run::{RunOptions, run};
use legion_os::shell::CommandSpec;

/// How long a connection without a session is kept, in seconds.
const IDLE_S: u64 = 120;

/// For how long new sessions join a connection, in seconds.
const AGE_S: u64 = 600;

/// The longest `ssh -G` or `ssh -O stop` may take. Both are local.
const LOCAL_LIMIT: Duration = Duration::from_secs(2);

/// The longest socket path: macOS takes 103 bytes, and ssh first binds the path with 17 more.
const LONGEST_SOCKET: usize = 103 - 17;

/// Where the connection for one `ssh` is, and whether it was there already.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Shared {
    socket: PathBuf,
    /// Whether the socket was there before this `ssh`, so the connection behind it may be dead.
    pub(crate) found: bool,
}

impl Shared {
    /// The options that make `ssh` use this connection, or make it if it is not there.
    pub(crate) fn args(&self) -> Vec<String> {
        vec![
            "-S".to_owned(),
            self.socket.to_string_lossy().into_owned(),
            "-o".to_owned(),
            "ControlMaster=auto".to_owned(),
            "-o".to_owned(),
            format!("ControlPersist={IDLE_S}"),
        ]
    }

    /// Takes the connection out of use. Sessions of other processes that still run over it go on.
    pub(crate) async fn retire(&self, target: &str) {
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
        // ssh removes the socket itself, unless nobody listens on it any more.
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// How long a session over a connection that was already there may take to say its first word, out
/// of the `timeout` for reaching the machine. It leaves the rest for a new connection.
pub(crate) fn first_answer_within(timeout: Duration) -> Duration {
    (timeout / 4).min(Duration::from_millis(2500))
}

/// The connection to share for `subcommand` on `target`, or `None` to connect as before.
pub(crate) async fn plan(
    config: &ConfigStore,
    state_dir: &Path,
    target: &str,
    subcommand: Subcommand,
) -> Option<Shared> {
    if !cfg!(unix) || !config.get::<NodeFile>().is_ok_and(|node| node.ssh.reuse) {
        return None;
    }
    let dir = state_dir.join("ssh");
    // Before anything is run, since a directory that is too deep never changes.
    let socket = socket_path(&dir, 0, "", "", subcommand);
    if !usable(&socket) {
        return None;
    }
    let args = ["-G", "--", target].map(str::to_owned);
    let output = run(RunOptions::new(CommandSpec::argv("ssh", args)).timeout(LOCAL_LIMIT))
        .await
        .ok()?;
    let resolved = &output.stdout.text;
    if !output.success() || output.stdout.truncated || !may_share(resolved) {
        return None;
    }
    private_dir(&dir).ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let socket = socket_path(&dir, now / AGE_S, target, resolved, subcommand);
    let found = std::fs::symlink_metadata(&socket).is_ok();
    if !found {
        sweep(&dir);
    }
    Some(Shared { socket, found })
}

/// Whether the configuration `ssh -G` printed leaves sharing to Legion.
fn may_share(resolved: &str) -> bool {
    let mut is_config = false;
    for line in resolved.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "hostname" => is_config = true,
            "controlmaster" if value != "false" && value != "no" => return false,
            "controlpath" if value != "none" => return false,
            "localforward" | "remoteforward" | "dynamicforward" => return false,
            "tunnel" if value != "false" && value != "no" => return false,
            _ => {}
        }
    }
    is_config
}

fn socket_path(
    dir: &Path,
    period: u64,
    target: &str,
    resolved: &str,
    subcommand: Subcommand,
) -> PathBuf {
    let kind = match subcommand {
        Subcommand::Rpc => 'r',
        Subcommand::Stream => 's',
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(target.as_bytes());
    hasher.update(b"\n");
    hasher.update(resolved.as_bytes());
    let name = &hasher.finalize().to_hex()[..20];
    dir.join(format!("{kind}{name}-{period:08x}"))
}

/// Whether `ssh` takes `socket` as it is written: it expands `%`, `$` and `~` in the path, and the
/// system limits how long it may be.
fn usable(socket: &Path) -> bool {
    socket.to_str().is_some_and(|path| {
        path.len() <= LONGEST_SOCKET
            && path.starts_with('/')
            && path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+".contains(&byte))
    })
}

/// Removes the sockets of connections nobody may join any more, such as those left behind by an
/// `ssh` that was killed. One that still listens only loses its name.
fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|made| made.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(2 * AGE_S));
        if old {
            let _ = std::fs::remove_file(entry.path());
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
                         controlpersist no\nforwardagent no\ntunnel false\nclearallforwardings no\n";

    #[test]
    fn a_configuration_that_shares_or_forwards_is_left_alone() {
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
    fn a_socket_belongs_to_one_target_configuration_purpose_and_time() {
        let dir = Path::new("/home/me/.local/state/legion/ssh");
        let path = |period, target, resolved, subcommand| {
            socket_path(dir, period, target, resolved, subcommand)
        };
        let first = path(5, "pi", PLAIN, Subcommand::Rpc);
        assert_eq!(first, path(5, "pi", PLAIN, Subcommand::Rpc));
        assert!(usable(&first), "{}", first.display());
        let changed = PLAIN.replace("port 22", "port 2222");
        for other in [
            path(6, "pi", PLAIN, Subcommand::Rpc),
            path(5, "tower", PLAIN, Subcommand::Rpc),
            path(5, "pi", &changed, Subcommand::Rpc),
            path(5, "pi", PLAIN, Subcommand::Stream),
        ] {
            assert_ne!(first, other);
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
            assert!(!usable(Path::new(path)), "{path}");
        }
        let longest = format!("/{}", "a".repeat(LONGEST_SOCKET - 1));
        assert!(usable(Path::new(&longest)));
        assert!(!usable(Path::new(&format!("{longest}a"))));
    }

    #[test]
    fn a_connection_that_was_there_leaves_time_for_a_new_one() {
        assert_eq!(
            first_answer_within(Duration::from_secs(10)),
            Duration::from_millis(2500)
        );
        assert_eq!(
            first_answer_within(Duration::from_secs(4)),
            Duration::from_secs(1)
        );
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

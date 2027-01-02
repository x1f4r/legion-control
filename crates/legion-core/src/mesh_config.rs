//! `mesh.toml`: what this machine does on the mesh.
//!
//! The file can only be read as a whole. Anything wrong in it is an error and never a default: a
//! node that cannot read it opens nothing to the network, and nobody is let in. Each version that
//! could be read is copied to `state/mesh/mesh.good.toml`. So a file that is lost is told from one
//! that never was, and losing it does not open a port that was closed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::{DEFAULT_PORT, Range};
use serde::Deserialize;
use toml_edit::Value;

use crate::config::{ConfigStore, Document, NodeName, parse};
use crate::paths::Paths;
use crate::peers::{edit, files};
use crate::policy::Principal;

/// What Tailscale gives its machines. Legion is to work without it, so the way through it comes last.
const AVOID: [&str; 2] = ["100.64.0.0/10", "fd7a:115c:a1e0::/48"];

/// The most the file may hold.
const MOST: u64 = 1024 * 1024;

/// What the installation writes. It says what is true without it, and how to change that.
const DEFAULTS: &str = r#"# What this machine does on the mesh. A running node reads it again by itself.
version = 1

# false: only programs on this machine reach its node, and nothing is open to the network.
enabled = true
# The UDP port.
port = 41414

# Networks that are used last, such as the one of another VPN. avoid_mode = "never" does not use them.
avoid = ["100.64.0.0/10", "fd7a:115c:a1e0::/48"]
avoid_mode = "last"
# Names of network interfaces that are not used. A * at the end stands for any rest.
ignore_interfaces = []
# PEM files, for a relay that has a certificate of its own.
relay_roots = []

# Ports on this computer alone. 0 means off.
web_port = 0
proxy_port = 0
# false: every program and every account of this computer may use the proxy.
proxy_login = true

compress = true

# A machine can get less here than the list of the fleet gives it, never more:
#
# [principals]
# default = "observer"   # for every machine with the owner role
# tower = "owner"        # for this one, by its name in the list
"#;

/// The whole file, with its defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct MeshFile {
    /// Whether the node opens its port at all. Without it, only the local socket is there.
    pub enabled: bool,
    /// The UDP port it listens on.
    pub port: u16,
    /// Networks that are used last, such as the one of another VPN.
    pub avoid: Vec<Range>,
    /// Whether they are not used at all.
    pub avoid_never: bool,
    /// Interfaces that are not used: names, with `*` at the end for any rest.
    pub ignore_interfaces: Vec<String>,
    /// PEM files with the roots of relays that have a certificate of their own.
    pub relay_roots: Vec<String>,
    /// The port of the web front on the loopback, 0 for none.
    pub web_port: u16,
    /// The port of the proxy on the loopback, 0 for none.
    pub proxy_port: u16,
    /// Whether the proxy asks for its password.
    pub proxy_login: bool,
    /// Whether frames are packed where that is worth it.
    pub compress: bool,
    /// Whom this machine gives less than the list of the fleet does.
    pub principals: LowerPrincipals,
}

/// The part `[principals]`: what machines may do here, if that is less than the list says. The list
/// alone decides who comes in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LowerPrincipals {
    /// What every machine with the owner role gets here in its place.
    pub default: Option<Principal>,
    /// What one machine gets, by its name in the list.
    pub machines: BTreeMap<String, Principal>,
}

impl Default for MeshFile {
    fn default() -> MeshFile {
        MeshFile {
            enabled: true,
            port: DEFAULT_PORT,
            avoid: AVOID
                .iter()
                .filter_map(|range| range.parse().ok())
                .collect(),
            avoid_never: false,
            ignore_interfaces: Vec::new(),
            relay_roots: Vec::new(),
            web_port: 0,
            proxy_port: 0,
            proxy_login: true,
            compress: true,
            principals: LowerPrincipals::default(),
        }
    }
}

/// The file as it is written. Every key may be missing and none may be unknown.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    version: Option<u32>,
    enabled: Option<bool>,
    port: Option<u16>,
    avoid: Option<Vec<Range>>,
    avoid_mode: Option<AvoidMode>,
    ignore_interfaces: Option<Vec<String>>,
    relay_roots: Option<Vec<String>>,
    web_port: Option<u16>,
    proxy_port: Option<u16>,
    proxy_login: Option<bool>,
    compress: Option<bool>,
    #[serde(default)]
    principals: BTreeMap<String, Principal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum AvoidMode {
    Last,
    Never,
}

/// The name under `[principals]` that stands for every machine.
const EVERY: &str = "default";

impl Document for Written {
    const FILE: &'static str = "mesh.toml";

    fn validate(&self) -> Result<(), String> {
        if let Some(version) = self.version.filter(|version| *version != 1) {
            return Err(format!(
                "it has version = {version}, and this legion knows only version 1"
            ));
        }
        for name in self.ignore_interfaces.iter().flatten() {
            let plain = name.strip_suffix('*').unwrap_or(name);
            if name.is_empty() || plain.contains('*') || plain.contains(char::is_whitespace) {
                return Err(format!(
                    "ignore_interfaces has {name:?}, which is no name of an interface, with * at the end or not"
                ));
            }
        }
        if self.relay_roots.iter().flatten().any(String::is_empty) {
            return Err("relay_roots has an empty name of a file".to_owned());
        }
        let port = self.web_port.unwrap_or_default();
        if port != 0 && self.proxy_port == Some(port) {
            return Err(format!("web_port and proxy_port are both {port}"));
        }
        for name in self.principals.keys() {
            // A name that no machine can have would be a line that does nothing, in silence.
            if NodeName::try_from(name.clone()).is_err() {
                return Err(format!(
                    "[principals] has a line for {name:?}, which cannot be the name of a machine"
                ));
            }
        }
        Ok(())
    }
}

impl From<Written> for MeshFile {
    fn from(written: Written) -> MeshFile {
        let other = MeshFile::default();
        let mut machines = written.principals;
        let default = machines.remove(EVERY);
        MeshFile {
            enabled: written.enabled.unwrap_or(other.enabled),
            port: written.port.unwrap_or(other.port),
            avoid: written.avoid.unwrap_or(other.avoid),
            avoid_never: written
                .avoid_mode
                .map_or(other.avoid_never, |mode| mode == AvoidMode::Never),
            ignore_interfaces: written.ignore_interfaces.unwrap_or(other.ignore_interfaces),
            relay_roots: written.relay_roots.unwrap_or(other.relay_roots),
            web_port: written.web_port.unwrap_or(other.web_port),
            proxy_port: written.proxy_port.unwrap_or(other.proxy_port),
            proxy_login: written.proxy_login.unwrap_or(other.proxy_login),
            compress: written.compress.unwrap_or(other.compress),
            principals: LowerPrincipals { default, machines },
        }
    }
}

impl MeshFile {
    /// Reads the file. Anything wrong in it is an error and never a default, and so is a missing
    /// file of which a good copy exists: a lost line must not open a port that was closed.
    pub fn load(paths: &Paths, store: &ConfigStore) -> Result<MeshFile, ErrorBody> {
        Ok(read(paths, store)?.map_or_else(MeshFile::default, |(_, file)| file))
    }

    /// Changes the file under its lock, from what is on disk then, and keeps its comments.
    pub fn edit<T>(
        paths: &Paths,
        store: &ConfigStore,
        change: impl FnOnce(&mut MeshFile) -> Result<T, ErrorBody>,
    ) -> Result<T, ErrorBody> {
        let path = place(store);
        files::locked(&files::lock_beside(&path), || {
            let (text, old) = match read(paths, store)? {
                Some(there) => there,
                None => (DEFAULTS.to_owned(), MeshFile::default()),
            };
            let mut new = old.clone();
            let done = change(&mut new)?;
            let text = written(&text, &old, &new)?;
            let again = understand(&path, text.as_bytes())?;
            if again != new {
                return Err(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("{} cannot say what was asked for.", path.display()),
                ));
            }
            files::write(&path, text.as_bytes())?;
            keep_good(paths, text.as_bytes());
            Ok(done)
        })
    }

    /// Writes the defaults on a machine that never had the file, and says whether it did.
    pub fn write_default_if_new(paths: &Paths, store: &ConfigStore) -> Result<bool, ErrorBody> {
        // Most nodes find the file, and need neither the lock nor a folder they may write to.
        if place(store).exists() || good(paths).exists() {
            return Ok(false);
        }
        let path = place(store);
        files::locked(&files::lock_beside(&path), || {
            if path.exists() || good(paths).exists() {
                return Ok(false);
            }
            write_defaults(paths, &path)
        })
    }

    /// Writes the defaults where the file is missing, also if this machine had one before, and says
    /// whether it did. Only for a person who asks for that, as with `legion node install`. A file
    /// that is there stays, whatever it holds.
    pub fn restore_default(paths: &Paths, store: &ConfigStore) -> Result<bool, ErrorBody> {
        let path = place(store);
        files::locked(&files::lock_beside(&path), || {
            if path.exists() {
                return Ok(false);
            }
            write_defaults(paths, &path)
        })
    }
}

fn write_defaults(paths: &Paths, path: &Path) -> Result<bool, ErrorBody> {
    files::write(path, DEFAULTS.as_bytes())?;
    keep_good(paths, DEFAULTS.as_bytes());
    Ok(true)
}

fn place(store: &ConfigStore) -> PathBuf {
    store.path_of::<Written>()
}

/// Where the last version that could be read is kept.
fn good(paths: &Paths) -> PathBuf {
    paths.state_dir().join("mesh").join("mesh.good.toml")
}

/// The text of the file and what it says, `None` on a machine that never had one.
fn read(paths: &Paths, store: &ConfigStore) -> Result<Option<(String, MeshFile)>, ErrorBody> {
    let (path, good) = (place(store), good(paths));
    let bytes = files::read(&path, MOST).map_err(|why| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} cannot be used: {why}.", path.display()),
        )
        .with_hint("Until it can be read, nothing of this machine is open to the network.")
    })?;
    let Some(bytes) = bytes else {
        // Whatever lies there, and also if it cannot be looked at: there was a file once.
        if matches!(good.try_exists(), Ok(false)) {
            return Ok(None);
        }
        return Err(ErrorBody::new(
            ErrorCode::Failed,
            format!("{} is missing, and this machine had one.", path.display()),
        )
        .with_hint(format!(
            "Nothing of this machine is open to the network until it is back. Its last version is {}. `legion node install` writes the defaults.",
            good.display()
        )));
    };
    let file = understand(&path, &bytes)?;
    keep_good(paths, &bytes);
    Ok(Some((String::from_utf8_lossy(&bytes).into_owned(), file)))
}

fn understand(path: &Path, bytes: &[u8]) -> Result<MeshFile, ErrorBody> {
    parse::<Written>(path, bytes).map(MeshFile::from)
}

/// Keeps a copy of a version that could be read. Where that fails, as on a full disk, the file
/// itself is still there, and the next look at it tries again.
fn keep_good(paths: &Paths, bytes: &[u8]) {
    let good = good(paths);
    if files::read(&good, MOST).is_ok_and(|known| known.as_deref() == Some(bytes)) {
        return;
    }
    if let Some(folder) = good.parent()
        && files::private_folder(folder).is_ok()
    {
        let _ = files::write(&good, bytes);
    }
}

/// The text with what is different in `new`.
fn written(text: &str, old: &MeshFile, new: &MeshFile) -> Result<String, ErrorBody> {
    let mut doc = edit::document(text)?;
    let mode = |never: bool| if never { "never" } else { "last" };
    let port = |port: u16| Value::from(i64::from(port));
    let values = [
        (
            old.enabled != new.enabled,
            "enabled",
            Value::from(new.enabled),
        ),
        (old.port != new.port, "port", port(new.port)),
        (old.avoid != new.avoid, "avoid", edit::texts(&new.avoid)),
        (
            old.avoid_never != new.avoid_never,
            "avoid_mode",
            Value::from(mode(new.avoid_never)),
        ),
        (
            old.ignore_interfaces != new.ignore_interfaces,
            "ignore_interfaces",
            edit::texts(&new.ignore_interfaces),
        ),
        (
            old.relay_roots != new.relay_roots,
            "relay_roots",
            edit::texts(&new.relay_roots),
        ),
        (old.web_port != new.web_port, "web_port", port(new.web_port)),
        (
            old.proxy_port != new.proxy_port,
            "proxy_port",
            port(new.proxy_port),
        ),
        (
            old.proxy_login != new.proxy_login,
            "proxy_login",
            Value::from(new.proxy_login),
        ),
        (
            old.compress != new.compress,
            "compress",
            Value::from(new.compress),
        ),
    ];
    for (different, key, value) in values {
        if different {
            edit::set(doc.as_table_mut(), key, Some(value));
        }
    }
    let lines = |lower: &LowerPrincipals| {
        let mut lines = lower.machines.clone();
        // A machine cannot be told apart from the line for all, so one of that name has none.
        lines.extend(lower.default.clone().map(|line| (EVERY.to_owned(), line)));
        lines
    };
    let (was, now) = (lines(&old.principals), lines(&new.principals));
    if was != now
        && let Some(table) = edit::table(&mut doc, "principals")
    {
        for name in was.keys().filter(|name| !now.contains_key(*name)) {
            edit::set(table, name, None);
        }
        for (name, line) in now
            .iter()
            .filter(|(name, line)| was.get(*name) != Some(*line))
        {
            edit::set(table, name, Some(Value::from(line.as_str())));
        }
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_avoid_the_networks_of_another_vpn() {
        let file = MeshFile::default();
        assert_eq!(file.avoid.len(), AVOID.len());
        for address in ["100.100.1.2", "fd7a:115c:a1e0::53"] {
            let address = address.parse().unwrap();
            assert!(file.avoid.iter().any(|range| range.contains(address)));
        }
        let own = "192.0.2.10".parse().unwrap();
        assert!(!file.avoid.iter().any(|range| range.contains(own)));
    }
}

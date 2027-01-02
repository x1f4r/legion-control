//! `mesh.toml`: what this machine does on the mesh.
//!
//! Only the seam: this version neither reads nor writes the file, and a node that cannot read it
//! opens nothing to the network.

use std::collections::BTreeMap;

use legion_proto::ErrorBody;
use legion_wire::{DEFAULT_PORT, Range, not_yet};

use crate::config::ConfigStore;
use crate::paths::Paths;
use crate::policy::Principal;

// Changes the file and keeps its comments, once it is written.
use toml_edit as _;

/// What Tailscale gives its machines. Legion is to work without it, so the way through it comes last.
const AVOID: [&str; 2] = ["100.64.0.0/10", "fd7a:115c:a1e0::/48"];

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

impl MeshFile {
    /// Reads the file. Anything wrong in it is an error and never a default, and so is a missing
    /// file of which a good copy exists: a lost line must not open a port that was closed.
    pub fn load(paths: &Paths, store: &ConfigStore) -> Result<MeshFile, ErrorBody> {
        let _ = (paths, store);
        Err(not_yet("read mesh.toml"))
    }

    /// Changes the file under its lock, from what is on disk then, and keeps its comments.
    pub fn edit<T>(
        paths: &Paths,
        store: &ConfigStore,
        change: impl FnOnce(&mut MeshFile) -> Result<T, ErrorBody>,
    ) -> Result<T, ErrorBody> {
        let _ = (paths, store, change);
        Err(not_yet("write mesh.toml"))
    }

    /// Writes the defaults on a machine that never had the file, and says whether it did.
    pub fn write_default_if_new(paths: &Paths, store: &ConfigStore) -> Result<bool, ErrorBody> {
        let _ = (paths, store);
        Err(not_yet("write mesh.toml"))
    }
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

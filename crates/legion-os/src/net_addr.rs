//! The IP addresses assigned to this machine's network interfaces.
//!
//! Read from the operating system's own interface table (`getifaddrs` on Unix,
//! `GetAdaptersAddresses` on Windows), so an address is listed only while an interface holds it.
//! Nothing is bound or sent to find out.

use std::net::IpAddr;

/// One address an interface holds, with the prefix length of its network.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InterfaceAddr {
    /// The address itself.
    pub addr: IpAddr,
    /// The prefix length of the network the interface reaches with it (`8` for `127.0.0.1/8`).
    pub prefix: u8,
}

/// Every address currently assigned to a network interface on this machine, loopback included.
///
/// Returns an empty list when the interface table cannot be read; callers that use the list to
/// allow something must then allow nothing.
pub fn assigned_addresses() -> Vec<InterfaceAddr> {
    let Ok(networks) = sysinfo::Networks::new_with_refreshed_list() else {
        return Vec::new();
    };
    let mut out: Vec<InterfaceAddr> = networks
        .values()
        .flat_map(|data| {
            data.ip_networks().iter().map(|net| InterfaceAddr {
                addr: net.addr,
                prefix: net.prefix,
            })
        })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn lists_loopback_and_never_an_unspecified_address() {
        let addrs = assigned_addresses();
        assert!(
            addrs
                .iter()
                .any(|a| a.addr == IpAddr::V4(Ipv4Addr::LOCALHOST)
                    || a.addr == IpAddr::V6(Ipv6Addr::LOCALHOST)),
            "no loopback address among {addrs:?}"
        );
        assert!(addrs.iter().all(|a| !a.addr.is_unspecified()), "{addrs:?}");
    }
}

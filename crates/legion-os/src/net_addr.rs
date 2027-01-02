//! The IP addresses assigned to this machine's network interfaces.
//!
//! Read straight from the operating system's own interface table (`getifaddrs` on Unix,
//! `GetAdaptersAddresses` on Windows), so an address is listed only while an interface that is up
//! holds it. Nothing is bound or sent to find out. Every kind of interface counts: loopback,
//! Ethernet and Wi-Fi, and tunnel adapters without a hardware address (WireGuard, Wintun, a
//! tailnet's TUN device), which a filter on hardware addresses would drop. An interface that is
//! down keeps its addresses configured but reaches nothing with them, so they are left out.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// One address an interface holds, with the prefix length of its network.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InterfaceAddr {
    /// The address itself.
    pub addr: IpAddr,
    /// The prefix length of the network the interface reaches with it (`8` for `127.0.0.1/8`).
    pub prefix: u8,
}

/// Every address currently assigned to a network interface that is up on this machine, loopback
/// included.
///
/// Returns an empty list when the interface table cannot be read; callers that use the list to
/// allow something must then allow nothing.
pub fn assigned_addresses() -> Vec<InterfaceAddr> {
    let Some(table) = sys::read_interface_table() else {
        return Vec::new();
    };
    held_now(table)
}

/// The name of the interface that holds `addr`. Not known yet.
pub fn interface_of(addr: IpAddr) -> Option<String> {
    let _ = addr;
    None
}

/// Comes back when the interfaces or their addresses are not what they were when `last` was written,
/// and writes what they are now. `last` starts as 0. Never yet.
pub async fn interfaces_changed(last: &mut u64) {
    let _ = last;
    std::future::pending().await
}

/// One address the interface table lists, with whether its interface is up.
#[derive(Clone, Copy, Debug)]
struct TableEntry {
    held: InterfaceAddr,
    up: bool,
}

/// The addresses in `table` this machine holds now: on an interface that is up, and neither
/// unspecified nor multicast. Sorted, without repeats.
fn held_now(table: Vec<TableEntry>) -> Vec<InterfaceAddr> {
    let mut out: Vec<InterfaceAddr> = table
        .into_iter()
        .filter(|entry| entry.up)
        .map(|entry| entry.held)
        .filter(|held| !held.addr.is_unspecified() && !held.addr.is_multicast())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Bytes in a `sockaddr_in6`, the largest socket address read here.
const SOCKADDR_LEN: usize = 28;

/// A socket address copied out of the system's table, zero-filled past what the system wrote.
type SockaddrBytes = [u8; SOCKADDR_LEN];

/// The IPv4 address inside a `sockaddr_in`: bytes 4..8 on every system Legion runs on (after a
/// 16-bit family, or a length and family byte on BSD, and a 16-bit port).
fn v4_in(bytes: &SockaddrBytes) -> Ipv4Addr {
    Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7])
}

/// The IPv6 address inside a `sockaddr_in6`: bytes 8..24 on every system Legion runs on (after
/// the family, port and 32-bit flow label).
fn v6_in(bytes: &SockaddrBytes) -> Ipv6Addr {
    let mut octets = [0u8; 16];
    octets.copy_from_slice(&bytes[8..24]);
    Ipv6Addr::from(octets)
}

/// The prefix length a netmask spells (`255.255.0.0` is 16), counting its leading one bits.
/// Windows states the prefix length itself.
#[cfg_attr(windows, allow(dead_code))]
fn prefix_of(mask: IpAddr) -> u8 {
    let ones = match mask {
        IpAddr::V4(mask) => u32::from(mask).leading_ones(),
        IpAddr::V6(mask) => u128::from(mask).leading_ones(),
    };
    u8::try_from(ones).unwrap_or(u8::MAX)
}

/// The longest prefix `addr`'s family allows: the address alone.
fn host_prefix(addr: IpAddr) -> u8 {
    match addr {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

/// `addr` without the interface index BSD kernels (macOS included) write into the second 16-bit
/// group of a link-local address (`fe80:4::1` for `fe80::1` on interface 4), so it compares equal
/// to the address as written anywhere else.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )),
    allow(dead_code)
)]
fn without_embedded_scope(addr: Ipv6Addr) -> Ipv6Addr {
    let mut segments = addr.segments();
    if segments[0] & 0xffc0 == 0xfe80 {
        segments[1] = 0;
        return Ipv6Addr::from(segments);
    }
    addr
}

#[cfg(unix)]
mod sys {
    use std::net::IpAddr;

    use super::{
        InterfaceAddr, SOCKADDR_LEN, SockaddrBytes, TableEntry, host_prefix, prefix_of, v4_in,
        v6_in,
    };

    /// The list `getifaddrs` returned, freed exactly once when this goes out of scope, however the
    /// walk over it ends.
    struct IfAddrs(*mut libc::ifaddrs);

    impl Drop for IfAddrs {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer came from a successful `getifaddrs` and is freed only here.
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    /// Lists every IPv4 and IPv6 address in `getifaddrs` with whether its interface is up
    /// (`IFF_UP`), or `None` when the call fails.
    #[allow(unsafe_code)]
    pub(super) fn read_interface_table() -> Option<Vec<TableEntry>> {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: `getifaddrs` points `head` at a list this function owns until `freeifaddrs`.
        if unsafe { libc::getifaddrs(&raw mut head) } != 0 {
            return None;
        }
        let list = IfAddrs(head);
        let mut out = Vec::new();
        let mut cursor = list.0;
        while !cursor.is_null() {
            // SAFETY: `cursor` is a node of `list`, which stays alive until it is dropped.
            let entry = unsafe { &*cursor };
            // SAFETY: `ifa_addr` and `ifa_netmask` are null or point at socket addresses in that
            // list.
            if let Some(held) = unsafe { interface_addr(entry.ifa_addr, entry.ifa_netmask) } {
                out.push(TableEntry {
                    held,
                    up: is_up(entry.ifa_flags),
                });
            }
            cursor = entry.ifa_next;
        }
        Some(out)
    }

    /// Whether `getifaddrs` flags mark the interface up.
    pub(super) fn is_up(flags: libc::c_uint) -> bool {
        libc::c_uint::try_from(libc::IFF_UP).is_ok_and(|up| flags & up != 0)
    }

    /// Reads one `getifaddrs` entry's address and netmask.
    ///
    /// The netmask is read in the address's family: macOS may leave the netmask's own family
    /// unset and shortens it to the bytes before its trailing zeros.
    ///
    /// # Safety
    ///
    /// `addr` and `mask` must each be null or point at a socket address `getifaddrs` returned.
    #[allow(unsafe_code)]
    unsafe fn interface_addr(
        addr: *const libc::sockaddr,
        mask: *const libc::sockaddr,
    ) -> Option<InterfaceAddr> {
        if addr.is_null() {
            return None;
        }
        // SAFETY: `addr` is non-null and points at a socket address, per this function's contract.
        let family = i32::from(unsafe { (*addr).sa_family });
        let (bytes, len) = match family {
            // SAFETY: as above.
            libc::AF_INET | libc::AF_INET6 => unsafe { copy_sockaddr(addr, family) },
            _ => return None,
        };
        let ip = if family == libc::AF_INET {
            if len < 8 {
                return None;
            }
            IpAddr::V4(v4_in(&bytes))
        } else {
            if len < 24 {
                return None;
            }
            IpAddr::V6(local_form(v6_in(&bytes)))
        };
        let prefix = if mask.is_null() {
            host_prefix(ip)
        } else {
            // SAFETY: `mask` is non-null and points at a socket address, per this function's
            // contract.
            let (mask_bytes, _) = unsafe { copy_sockaddr(mask, family) };
            let mask = match ip {
                IpAddr::V4(_) => IpAddr::V4(v4_in(&mask_bytes)),
                IpAddr::V6(_) => IpAddr::V6(v6_in(&mask_bytes)),
            };
            prefix_of(mask).min(host_prefix(ip))
        };
        Some(InterfaceAddr { addr: ip, prefix })
    }

    /// Copies the bytes `sa` holds (at most a `sockaddr_in6`) and returns them with their count.
    ///
    /// On BSD the structure states its own length; elsewhere `getifaddrs` allocates a whole
    /// structure of `family`'s size.
    ///
    /// # Safety
    ///
    /// `sa` must be non-null and point at a socket address `getifaddrs` returned.
    #[allow(unsafe_code)]
    unsafe fn copy_sockaddr(sa: *const libc::sockaddr, family: i32) -> (SockaddrBytes, usize) {
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        // SAFETY: `sa` is non-null and points at a socket address, per this function's contract.
        let len = usize::from(unsafe { (*sa).sa_len });
        #[cfg(not(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        )))]
        let len = if family == libc::AF_INET6 {
            size_of::<libc::sockaddr_in6>()
        } else {
            size_of::<libc::sockaddr_in>()
        };
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        let _ = family;
        let len = len.min(SOCKADDR_LEN);
        let mut bytes = [0u8; SOCKADDR_LEN];
        // SAFETY: the system wrote at least `len` bytes at `sa` (see above), and `bytes` holds
        // `SOCKADDR_LEN >= len` bytes; the two never overlap.
        unsafe { std::ptr::copy_nonoverlapping(sa.cast::<u8>(), bytes.as_mut_ptr(), len) };
        (bytes, len)
    }

    /// The address as the rest of the system writes it.
    fn local_form(addr: std::net::Ipv6Addr) -> std::net::Ipv6Addr {
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        let addr = super::without_embedded_scope(addr);
        addr
    }
}

#[cfg(windows)]
mod sys {
    use std::net::IpAddr;

    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_FRIENDLY_NAME,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
        IP_ADAPTER_UNICAST_ADDRESS_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, IpDadStateDeprecated, IpDadStatePreferred,
    };

    use super::{
        InterfaceAddr, SOCKADDR_LEN, SockaddrBytes, TableEntry, host_prefix, v4_in, v6_in,
    };

    /// How many times to grow the buffer when adapters appear between the size query and the read.
    const ATTEMPTS: usize = 4;

    /// Lists the unicast addresses of every adapter with whether the adapter is up
    /// (`OperStatus` is `IfOperStatusUp`), or `None` when the table cannot be read.
    ///
    /// Every adapter counts, the loopback pseudo-interface and tunnel adapters without a hardware
    /// address included. An address still checking for duplicates, or found on another host
    /// (`DadState` other than preferred or deprecated), is left out: this machine does not hold it.
    #[allow(unsafe_code)]
    pub(super) fn read_interface_table() -> Option<Vec<TableEntry>> {
        let flags = GAA_FLAG_SKIP_ANYCAST
            | GAA_FLAG_SKIP_MULTICAST
            | GAA_FLAG_SKIP_DNS_SERVER
            | GAA_FLAG_SKIP_FRIENDLY_NAME;
        let mut size: u32 = 16 * 1024;
        for _ in 0..ATTEMPTS {
            // A size of zero would hand the call a buffer it cannot write to.
            if size == 0 {
                return None;
            }
            // Whole `u64`s keep the buffer aligned for the structures written into it.
            let mut buf = vec![0u64; usize::try_from(size).ok()?.div_ceil(8)];
            let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            // SAFETY: `first` points at `size` writable, aligned bytes owned by `buf`; the call
            // fills them, or reports the size it needs in `size`.
            let status = unsafe {
                GetAdaptersAddresses(
                    u32::from(AF_UNSPEC.0),
                    flags,
                    None,
                    Some(first),
                    &raw mut size,
                )
            };
            if status == ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            if status == ERROR_NO_DATA.0 {
                return Some(Vec::new());
            }
            if status != NO_ERROR.0 {
                return None;
            }
            let mut out = Vec::new();
            let mut adapter = first.cast_const();
            while !adapter.is_null() {
                // SAFETY: the adapter list lives in `buf`, which outlives this loop.
                let entry = unsafe { &*adapter };
                let up = entry.OperStatus == IfOperStatusUp;
                let mut unicast = entry.FirstUnicastAddress.cast_const();
                while !unicast.is_null() {
                    // SAFETY: as above; the unicast list also lives in `buf`.
                    let held = unsafe { &*unicast };
                    // SAFETY: `held` is in the list `GetAdaptersAddresses` just wrote into `buf`.
                    if let Some(addr) = unsafe { unicast_addr(held) } {
                        out.push(TableEntry { held: addr, up });
                    }
                    unicast = held.Next.cast_const();
                }
                adapter = entry.Next.cast_const();
            }
            return Some(out);
        }
        None
    }

    /// Reads one unicast entry, if this machine holds its address.
    ///
    /// # Safety
    ///
    /// `held` must come from a list `GetAdaptersAddresses` wrote and that is still alive.
    #[allow(unsafe_code)]
    unsafe fn unicast_addr(held: &IP_ADAPTER_UNICAST_ADDRESS_LH) -> Option<InterfaceAddr> {
        if held.DadState != IpDadStatePreferred && held.DadState != IpDadStateDeprecated {
            return None;
        }
        let sa = held.Address.lpSockaddr;
        if sa.is_null() {
            return None;
        }
        let len = usize::try_from(held.Address.iSockaddrLength)
            .unwrap_or(0)
            .min(SOCKADDR_LEN);
        let mut bytes: SockaddrBytes = [0u8; SOCKADDR_LEN];
        // SAFETY: the system wrote `iSockaddrLength` bytes at `sa`, and `bytes` holds at least
        // `len` of them; the two never overlap.
        unsafe { std::ptr::copy_nonoverlapping(sa.cast::<u8>(), bytes.as_mut_ptr(), len) };
        let family = u16::from_ne_bytes([bytes[0], bytes[1]]);
        let addr = if family == AF_INET.0 && len >= 8 {
            IpAddr::V4(v4_in(&bytes))
        } else if family == AF_INET6.0 && len >= 24 {
            IpAddr::V6(v6_in(&bytes))
        } else {
            return None;
        };
        Some(InterfaceAddr {
            addr,
            prefix: held.OnLinkPrefixLength.min(host_prefix(addr)),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    /// Every system lists loopback, at its real prefix; a list without it means interfaces were
    /// dropped (as a filter on hardware addresses drops Windows' loopback pseudo-interface).
    #[test]
    fn lists_loopback_at_its_prefix_and_never_an_unspecified_address() {
        let addrs = assigned_addresses();
        assert!(
            addrs.contains(&InterfaceAddr {
                addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
                prefix: 8,
            }),
            "127.0.0.1/8 missing from {addrs:?}"
        );
        if std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
            assert!(
                addrs.contains(&InterfaceAddr {
                    addr: IpAddr::V6(Ipv6Addr::LOCALHOST),
                    prefix: 128,
                }),
                "::1/128 missing from {addrs:?}"
            );
        }
        assert!(
            addrs
                .iter()
                .all(|a| !a.addr.is_unspecified() && !a.addr.is_multicast()),
            "{addrs:?}"
        );
        assert!(
            addrs.iter().all(|a| a.prefix <= host_prefix(a.addr)),
            "{addrs:?}"
        );
    }

    #[test]
    fn an_address_on_an_interface_that_is_down_is_not_held() {
        let at = |addr: &str, prefix: u8, up: bool| TableEntry {
            held: InterfaceAddr {
                addr: addr.parse().unwrap(),
                prefix,
            },
            up,
        };
        let table = vec![
            at("192.0.2.7", 24, false),
            at("127.0.0.1", 8, true),
            at("100.64.0.9", 32, true),
            at("198.51.100.4", 24, false),
            at("2001:db8::7", 64, false),
            at("100.64.0.9", 32, true),
            at("0.0.0.0", 0, true),
        ];
        let held = held_now(table);
        let want: Vec<InterfaceAddr> = [("100.64.0.9", 32), ("127.0.0.1", 8)]
            .into_iter()
            .map(|(addr, prefix)| InterfaceAddr {
                addr: addr.parse().unwrap(),
                prefix,
            })
            .collect();
        assert_eq!(held, want);
    }

    #[cfg(unix)]
    #[test]
    fn interface_flags_without_iff_up_are_down() {
        let up = libc::c_uint::try_from(libc::IFF_UP).unwrap();
        let loopback = libc::c_uint::try_from(libc::IFF_LOOPBACK).unwrap();
        assert!(sys::is_up(up));
        assert!(sys::is_up(up | loopback));
        assert!(!sys::is_up(loopback));
        assert!(!sys::is_up(0));
    }

    #[test]
    fn reads_addresses_at_the_same_offsets_on_every_system() {
        let mut v4 = [0u8; SOCKADDR_LEN];
        v4[4..8].copy_from_slice(&[192, 0, 2, 7]);
        assert_eq!(v4_in(&v4), Ipv4Addr::new(192, 0, 2, 7));
        let mut v6 = [0u8; SOCKADDR_LEN];
        let want: Ipv6Addr = "2001:db8::7".parse().unwrap();
        v6[8..24].copy_from_slice(&want.octets());
        assert_eq!(v6_in(&v6), want);
    }

    #[test]
    fn netmasks_become_prefix_lengths() {
        let cases = [
            ("255.0.0.0", 8),
            ("255.255.255.0", 24),
            ("255.255.255.255", 32),
            ("0.0.0.0", 0),
            ("ffff:ffff:ffff:ffff::", 64),
            ("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", 128),
        ];
        for (mask, want) in cases {
            assert_eq!(prefix_of(mask.parse().unwrap()), want, "{mask}");
        }
    }

    #[test]
    fn a_link_local_address_loses_the_scope_bsd_embeds_in_it() {
        let cases = [
            ("fe80:4::1", "fe80::1"),
            ("fe80::1", "fe80::1"),
            ("febf:12::9", "febf::9"),
            ("2001:db8:4::1", "2001:db8:4::1"),
            ("::1", "::1"),
        ];
        for (seen, want) in cases {
            assert_eq!(
                without_embedded_scope(seen.parse().unwrap()),
                want.parse::<Ipv6Addr>().unwrap(),
                "{seen}"
            );
        }
    }
}

//! The IP addresses assigned to this machine's network interfaces.
//!
//! Read straight from the operating system's own interface table (`getifaddrs` on Unix,
//! `GetAdaptersAddresses` on Windows), so an address is listed only while an interface that is up
//! holds it. Nothing is bound or sent to find out. Every kind of interface counts: loopback,
//! Ethernet and Wi-Fi, and tunnel adapters without a hardware address (WireGuard, Wintun, a
//! tailnet's TUN device), which a filter on hardware addresses would drop. An interface that is
//! down keeps its addresses configured but reaches nothing with them, so they are left out.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// How long the table has to settle after a change. An interface that comes up gets its addresses
/// one after the other.
const SETTLE: Duration = Duration::from_millis(100);
/// How often the table is read where the system does not tell of changes.
const POLL: Duration = Duration::from_secs(5);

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

/// The name of the interface that is up and holds `addr`, as the system shows it to people: `eth0`,
/// `en0`, or on Windows `Ethernet 2`. `None` if this machine does not hold the address.
pub fn interface_of(addr: IpAddr) -> Option<String> {
    name_in(sys::read_interface_table()?, addr)
}

/// Comes back when the interfaces or their addresses are not what they were when `last` was written,
/// and writes what they are now. `last` starts as 0, which nothing is, so the first call comes back
/// at once.
///
/// The system says when to look, so waiting costs nothing. Only where it does not, as for an app on
/// Android, the table is read every few seconds. May be dropped at any time: the next call sees what
/// changed in between.
pub async fn interfaces_changed(last: &mut u64) {
    // First the watch and then the look, so that no change falls between them.
    let mut changes = sys::Changes::watch();
    loop {
        let now = fingerprint(sys::read_interface_table().unwrap_or_default());
        if now != *last {
            *last = now;
            return;
        }
        let told = match &mut changes {
            Some(changes) => changes.next().await,
            None => false,
        };
        if told {
            tokio::time::sleep(SETTLE).await;
        } else {
            changes = None;
            tokio::time::sleep(POLL).await;
        }
    }
}

/// One address the interface table lists, with its interface and whether that is up.
#[derive(Clone, Debug)]
struct TableEntry {
    held: InterfaceAddr,
    name: String,
    up: bool,
}

fn name_in(table: Vec<TableEntry>, addr: IpAddr) -> Option<String> {
    let addr = addr.to_canonical();
    table
        .into_iter()
        .find(|entry| entry.up && entry.held.addr == addr)
        .map(|entry| entry.name)
}

/// A number for what the table holds right now, whatever its order, and never 0.
fn fingerprint(table: Vec<TableEntry>) -> u64 {
    let mut held: Vec<(InterfaceAddr, String)> = table
        .into_iter()
        .filter(|entry| entry.up)
        .map(|entry| (entry.held, entry.name))
        .collect();
    held.sort_unstable();
    let mut hasher = DefaultHasher::new();
    held.hash(&mut hasher);
    hasher.finish().max(1)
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
    use std::ffi::CStr;
    use std::io;
    use std::net::IpAddr;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;

    use super::{
        InterfaceAddr, SOCKADDR_LEN, SockaddrBytes, TableEntry, host_prefix, prefix_of, v4_in,
        v6_in,
    };

    /// A socket on which the kernel tells that an interface or an address changed.
    pub(super) struct Changes(AsyncFd<OwnedFd>);

    impl Changes {
        /// `None` where a program may not have such a socket.
        #[allow(unsafe_code)]
        pub(super) fn watch() -> Option<Changes> {
            let socket = open().ok()?;
            // SAFETY: an OwnedFd is an open socket, stays the same one for as long as it lives, and
            // the AsyncFd owns it from here on.
            let socket = unsafe { AsyncFd::register_with_interest(socket, Interest::READABLE) };
            socket.ok().map(Changes)
        }

        /// Waits for the next change. `false` if the socket says no more.
        pub(super) async fn next(&mut self) -> bool {
            loop {
                let Ok(mut ready) = self.0.readable().await else {
                    return false;
                };
                match empty(ready.get_inner()) {
                    Ok(0) => ready.clear_ready(),
                    Ok(_) => return true,
                    Err(_) => return false,
                }
            }
        }
    }

    /// Takes everything out of the socket and says how many messages there were. What they say is
    /// left to the table, which is read anyway.
    #[allow(unsafe_code)]
    fn empty(socket: &OwnedFd) -> io::Result<usize> {
        let mut buffer = [0u8; 4096];
        let mut count = 0;
        loop {
            // SAFETY: the buffer has the size that is given, and the socket is open.
            let got = unsafe {
                libc::recv(
                    socket.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if got > 0 {
                count += 1;
                continue;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                _ if got == 0 => return Ok(count),
                Some(libc::EINTR) => {}
                // There were too many to keep, so something did change.
                Some(libc::ENOBUFS) => count += 1,
                _ if error.kind() == io::ErrorKind::WouldBlock => return Ok(count),
                _ => return Err(error),
            }
        }
    }

    /// What the kernel is to tell of: `RTMGRP_LINK`, `RTMGRP_IPV4_IFADDR` and `RTMGRP_IPV6_IFADDR`,
    /// which `libc` does not name for Android.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const TOLD: u32 = 0x1 | 0x10 | 0x100;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[allow(unsafe_code)]
    fn open() -> io::Result<OwnedFd> {
        // SAFETY: takes numbers only, and a socket that is made belongs to nobody else.
        let socket = unsafe {
            owned(libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_ROUTE,
            ))?
        };
        // SAFETY: all zeros is an address of this type, whose padding no program may name.
        let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        address.nl_groups = TOLD;
        // SAFETY: `address` lives until the call returns and has the size that is given.
        let done = unsafe {
            libc::bind(
                socket.as_raw_fd(),
                (&raw const address).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if done == 0 {
            Ok(socket)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[allow(unsafe_code)]
    fn open() -> io::Result<OwnedFd> {
        // SAFETY: takes numbers only, and a socket that is made belongs to nobody else.
        let socket = unsafe { owned(libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, 0))? };
        for (get, set, flag) in [
            (libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC),
            (libc::F_GETFL, libc::F_SETFL, libc::O_NONBLOCK),
        ] {
            // SAFETY: both calls take numbers only, and the socket is open.
            let done = unsafe {
                let flags = libc::fcntl(socket.as_raw_fd(), get);
                flags >= 0 && libc::fcntl(socket.as_raw_fd(), set, flags | flag) >= 0
            };
            if !done {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(socket)
    }

    /// # Safety
    ///
    /// `socket` must be what the system gave for a new one, or its -1.
    #[allow(unsafe_code)]
    unsafe fn owned(socket: libc::c_int) -> io::Result<OwnedFd> {
        if socket < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: open, and of nobody else, by the contract of this function.
        Ok(unsafe { OwnedFd::from_raw_fd(socket) })
    }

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
                let name = if entry.ifa_name.is_null() {
                    String::new()
                } else {
                    // SAFETY: the list holds a name that ends with a zero.
                    unsafe { CStr::from_ptr(entry.ifa_name) }
                        .to_string_lossy()
                        .into_owned()
                };
                out.push(TableEntry {
                    held,
                    name,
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
    use std::ffi::c_void;
    use std::net::IpAddr;
    use std::sync::Arc;

    use tokio::sync::Notify;
    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, HANDLE, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        CancelMibChangeNotify2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
        IP_ADAPTER_UNICAST_ADDRESS_LH, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
        MIB_UNICASTIPADDRESS_ROW, NotifyIpInterfaceChange, NotifyUnicastIpAddressChange,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, IpDadStateDeprecated, IpDadStatePreferred,
    };

    use super::{
        InterfaceAddr, SOCKADDR_LEN, SockaddrBytes, TableEntry, host_prefix, v4_in, v6_in,
    };

    /// Windows calls back when an interface or an address changed.
    pub(super) struct Changes {
        told: Arc<Notify>,
        calls: Vec<Call>,
    }

    /// One of the two calls, until it is cancelled.
    struct Call(HANDLE);

    // SAFETY: a number by which the system knows the call, from any thread.
    #[allow(unsafe_code)]
    unsafe impl Send for Call {}
    // SAFETY: as above, and nothing is done with it but to cancel it once.
    #[allow(unsafe_code)]
    unsafe impl Sync for Call {}

    impl Drop for Call {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: made by `watch` and cancelled only here. Comes back when no call is running any
            // more, and there is none after that. It may not be made by the callback itself, which
            // drops nothing.
            let _ = unsafe { CancelMibChangeNotify2(self.0) };
        }
    }

    impl Drop for Changes {
        fn drop(&mut self) {
            // Before `told`, which they use.
            self.calls.clear();
        }
    }

    impl Changes {
        #[allow(unsafe_code)]
        pub(super) fn watch() -> Option<Changes> {
            let told = Arc::new(Notify::new());
            let context: *const c_void = Arc::as_ptr(&told).cast();
            let mut changes = Changes {
                told,
                calls: Vec::new(),
            };
            let mut call = HANDLE::default();
            // SAFETY: `context` points to the `Notify` that `changes` holds, and `changes` cancels
            // the call before it lets go of it. `call` is a valid place for the answer.
            let status = unsafe {
                NotifyIpInterfaceChange(
                    AF_UNSPEC,
                    Some(interface_changed),
                    Some(context),
                    0,
                    &raw mut call,
                )
            };
            if status != NO_ERROR {
                return None;
            }
            changes.calls.push(Call(call));
            // SAFETY: as above.
            let status = unsafe {
                NotifyUnicastIpAddressChange(
                    AF_UNSPEC,
                    Some(address_changed),
                    Some(context),
                    0,
                    &raw mut call,
                )
            };
            if status != NO_ERROR {
                return None;
            }
            changes.calls.push(Call(call));
            Some(changes)
        }

        pub(super) async fn next(&mut self) -> bool {
            self.told.notified().await;
            true
        }
    }

    /// # Safety
    ///
    /// `context` must point to a `Notify` that is still there.
    #[allow(unsafe_code)]
    unsafe fn tell(context: *const c_void) {
        // SAFETY: by the contract of this function.
        unsafe { &*context.cast::<Notify>() }.notify_one();
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn interface_changed(
        context: *const c_void,
        _: *const MIB_IPINTERFACE_ROW,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        // SAFETY: the context that `watch` gave, which outlives the call.
        unsafe { tell(context) };
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn address_changed(
        context: *const c_void,
        _: *const MIB_UNICASTIPADDRESS_ROW,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        // SAFETY: the context that `watch` gave, which outlives the call.
        unsafe { tell(context) };
    }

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
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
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
                let name = if entry.FriendlyName.is_null() {
                    String::new()
                } else {
                    // SAFETY: a text that ends with a zero, which also lives in `buf`.
                    String::from_utf16_lossy(unsafe { entry.FriendlyName.as_wide() })
                };
                let mut unicast = entry.FirstUnicastAddress.cast_const();
                while !unicast.is_null() {
                    // SAFETY: as above; the unicast list also lives in `buf`.
                    let held = unsafe { &*unicast };
                    // SAFETY: `held` is in the list `GetAdaptersAddresses` just wrote into `buf`.
                    if let Some(addr) = unsafe { unicast_addr(held) } {
                        out.push(TableEntry {
                            held: addr,
                            name: name.clone(),
                            up,
                        });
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

    fn at(addr: &str, prefix: u8, up: bool) -> TableEntry {
        TableEntry {
            held: InterfaceAddr {
                addr: addr.parse().unwrap(),
                prefix,
            },
            name: "eth0".to_owned(),
            up,
        }
    }

    #[test]
    fn an_interface_is_found_by_an_address_it_holds() {
        let name = interface_of(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        assert!(!name.is_empty());
        #[cfg(target_os = "linux")]
        assert_eq!(name, "lo");
        #[cfg(target_os = "macos")]
        assert_eq!(name, "lo0");
        // The same address as a socket for both families shows it.
        let mapped = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(interface_of(mapped), Some(name));
        assert_eq!(interface_of("192.0.2.77".parse().unwrap()), None);

        let mut tunnel = at("100.64.0.9", 32, true);
        tunnel.name = "wg0".to_owned();
        let table = || vec![at("192.0.2.7", 24, true), tunnel.clone()];
        let name = |addr: &str| name_in(table(), addr.parse().unwrap());
        assert_eq!(name("100.64.0.9").as_deref(), Some("wg0"));
        assert_eq!(name("192.0.2.7").as_deref(), Some("eth0"));
        assert_eq!(
            name_in(
                vec![at("192.0.2.7", 24, false)],
                "192.0.2.7".parse().unwrap()
            ),
            None
        );
    }

    #[test]
    fn a_fingerprint_changes_with_what_is_held_and_not_with_its_order() {
        let (wired, wireless) = (at("192.0.2.7", 24, true), at("198.51.100.4", 24, true));
        let both = fingerprint(vec![wired.clone(), wireless.clone()]);
        assert_eq!(both, fingerprint(vec![wireless.clone(), wired.clone()]));
        let mut down = wireless.clone();
        down.up = false;
        let one = fingerprint(vec![wired.clone()]);
        assert_eq!(one, fingerprint(vec![wired.clone(), down]));
        let mut moved = wireless;
        moved.name = "wlan0".to_owned();
        let other = fingerprint(vec![wired, moved]);
        let none = fingerprint(Vec::new());
        let all = [both, one, other, none, 0];
        for (index, value) in all.iter().enumerate() {
            assert!(!all[..index].contains(value), "{all:?}");
        }
    }

    /// Held by a test that changes the network of this machine, or that wants it to stay as it is.
    static NETWORK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn a_change_is_told_once() {
        let _network = NETWORK.lock().await;
        let mut last = 0;
        interfaces_changed(&mut last).await;
        assert_ne!(last, 0);
        // Something may change on this machine just now, but not time after time.
        let mut quiet = false;
        for _ in 0..20 {
            let wait = Duration::from_millis(300);
            if tokio::time::timeout(wait, interfaces_changed(&mut last))
                .await
                .is_err()
            {
                quiet = true;
                break;
            }
        }
        assert!(quiet);
        let now = last;
        last ^= 1;
        interfaces_changed(&mut last).await;
        assert_eq!(last, now);
    }

    /// Waits for what the system says, and looks nowhere in between.
    #[cfg(any(target_os = "macos", windows))]
    async fn told_until(changes: &mut sys::Changes, what: &str, done: impl Fn() -> bool) {
        let told = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                assert!(changes.next().await, "the system says no more");
                if done() {
                    break;
                }
            }
        });
        told.await
            .unwrap_or_else(|_| panic!("the system did not tell of {what}"));
    }

    /// Every program with such a socket hears what any of them asks the kernel, and everybody may ask.
    /// So this needs no change of the network.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_kernel_is_heard() {
        let mut changes = sys::Changes::watch().unwrap();
        let asked = std::process::Command::new("/sbin/route")
            .args(["-n", "get", "127.0.0.1"])
            .output()
            .unwrap();
        assert!(asked.status.success());
        told_until(&mut changes, "a question", || true).await;
    }

    /// Adds an address to loopback and takes it away again, which only a throwaway machine may see:
    /// a runner of GitHub, or one on which `LEGION_TEST_NETWORK=change` says so.
    #[cfg(any(target_os = "macos", windows))]
    #[tokio::test]
    async fn a_new_address_of_loopback_is_noticed_at_once() {
        let is = |name: &str, value: &str| std::env::var_os(name).is_some_and(|it| it == value);
        if !is("RUNNER_ENVIRONMENT", "github-hosted") && !is("LEGION_TEST_NETWORK", "change") {
            eprintln!("not tested: this would change the network of this machine");
            return;
        }
        #[cfg(target_os = "macos")]
        let commands = [
            "sudo -n /sbin/ifconfig lo0 alias 198.51.100.233 netmask 255.255.255.255",
            "sudo -n /sbin/ifconfig lo0 -alias 198.51.100.233",
        ];
        // The first interface is always loopback.
        #[cfg(windows)]
        let commands = [
            "netsh interface ipv4 add address name=1 address=198.51.100.233 mask=255.255.255.255 store=active",
            "netsh interface ipv4 delete address name=1 address=198.51.100.233 store=active",
        ];
        let _network = NETWORK.lock().await;
        let held = || interface_of("198.51.100.233".parse().unwrap()).is_some();
        assert!(!held());
        let mut last = 0;
        interfaces_changed(&mut last).await;
        for (command, there) in commands.into_iter().zip([true, false]) {
            let mut changes = sys::Changes::watch().unwrap();
            let before = last;
            let told = tokio::spawn(async move {
                let mut last = before;
                // Something else may change as well.
                while held() != there {
                    interfaces_changed(&mut last).await;
                }
                last
            });
            tokio::task::yield_now().await;
            let words: Vec<&str> = command.split(' ').collect();
            let done = tokio::process::Command::new(words[0])
                .args(&words[1..])
                .output()
                .await
                .unwrap();
            assert!(done.status.success(), "{command}: {done:?}");
            told_until(&mut changes, command, || held() == there).await;
            let most = Duration::from_secs(30);
            last = tokio::time::timeout(most, told).await.unwrap().unwrap();
            assert_ne!(last, before);
        }
        println!("noticed");
    }

    /// The system itself says so, and nothing is read in between. Needs a network of its own, in
    /// which an address can be added: `unshare --user --map-root-user --net`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_address_is_noticed_at_once() {
        use std::process::Command;

        const INSIDE: &str = "LEGION_TEST_NETWORK";
        if std::env::var_os(INSIDE).is_none() {
            let space = |program: &std::ffi::OsStr| {
                let mut command = Command::new("unshare");
                command
                    .args(["--user", "--map-root-user", "--net"])
                    .arg(program);
                command
            };
            let works = space("ip".as_ref())
                .args(["link", "set", "lo", "up"])
                .output()
                .is_ok_and(|out| out.status.success());
            if !works {
                eprintln!("not tested: no network of its own can be made here");
                return;
            }
            let out = space(std::env::current_exe().unwrap().as_os_str())
                .args([
                    "--exact",
                    "net_addr::tests::a_new_address_is_noticed_at_once",
                ])
                .arg("--nocapture")
                .env(INSIDE, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            let errors = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{text}{errors}");
            assert!(text.contains("noticed"), "{text}");
            return;
        }
        let ip = |words: &str| {
            let done = Command::new("ip").args(words.split(' ')).status();
            assert!(done.unwrap().success(), "ip {words}");
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            ip("link set lo up");
            let mut last = 0;
            interfaces_changed(&mut last).await;
            // The addresses of loopback may come a moment later.
            while tokio::time::timeout(Duration::from_millis(500), interfaces_changed(&mut last))
                .await
                .is_ok()
            {}
            for words in [
                "address add 192.0.2.7/24 dev lo",
                "address del 192.0.2.7/24 dev lo",
            ] {
                let before = last;
                let waiting = tokio::time::timeout(POLL / 2, interfaces_changed(&mut last));
                let change = async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    ip(words);
                };
                let (told, ()) = tokio::join!(waiting, change);
                told.expect("the kernel told of it");
                assert_ne!(last, before);
            }
        });
        println!("noticed");
    }

    #[test]
    fn an_address_on_an_interface_that_is_down_is_not_held() {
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

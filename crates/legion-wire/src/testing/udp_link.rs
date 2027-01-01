//! A UDP way between two sockets that loses, delays and moves. Only the seam so far.

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;

/// Passes UDP packets on to an address, worse than the loopback does.
#[derive(Debug)]
pub struct UdpLink {
    none: Infallible,
}

impl UdpLink {
    /// A way to `target` with an address of its own.
    pub async fn start(target: SocketAddr) -> io::Result<UdpLink> {
        let _ = target;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// The address to send to in place of the target's.
    pub fn addr(&self) -> SocketAddr {
        match self.none {}
    }
}

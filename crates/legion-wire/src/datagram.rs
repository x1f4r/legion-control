//! Packets of UDP forwards in the datagrams of a connection, cut into pieces where they do not fit.
//!
//! Only the seam: this version carries no packet yet, and says so for each one.

use bytes::Bytes;
use tokio::time::Instant;

/// A packet cannot be carried, whatever the way is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a packet of {size} bytes does not fit")]
pub struct TooBig {
    /// Its size.
    pub size: usize,
}

/// A packet that arrived whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    /// The UDP forward it belongs to. Never 0.
    pub assoc: u32,
    /// The local sender, among those of the same forward.
    pub flow: u64,
    /// What it holds.
    pub payload: Bytes,
}

/// The datagrams that carry one packet, each at most `max` bytes. `next_packet` numbers the packets
/// that are cut.
pub fn split(
    assoc: u32,
    flow: u64,
    payload: &[u8],
    max: usize,
    next_packet: &mut u16,
) -> Result<Vec<Bytes>, TooBig> {
    let _ = (assoc, flow, max, next_packet);
    Err(TooBig {
        size: payload.len(),
    })
}

/// Puts the pieces of packets together again.
#[derive(Debug, Default)]
pub struct Join {}

impl Join {
    /// Nothing has arrived yet.
    pub fn new() -> Join {
        Join::default()
    }

    /// Takes a datagram and gives the packet it completes.
    pub fn push(&mut self, datagram: &[u8], now: Instant) -> Option<Packet> {
        let _ = (datagram, now);
        None
    }

    /// Forgets packets whose pieces did not all come in time, and says how many.
    pub fn expire(&mut self, now: Instant) -> u64 {
        let _ = now;
        0
    }
}

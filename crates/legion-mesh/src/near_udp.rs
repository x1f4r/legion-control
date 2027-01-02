//! The near half of a UDP forward: a socket on the loopback whose packets go to a target on another
//! machine.
//!
//! Only the seam: this version carries none, and says so.

use std::sync::Arc;
use std::time::Instant;

use legion_proto::ErrorBody;
use legion_wire::pipe::{Notice, Target};
use legion_wire::{Dialer, PeerRef, not_yet};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;

/// What happens to a UDP forward while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpNote {
    /// Packets reach the target.
    Up {
        /// The largest one that is carried.
        limit: u32,
    },
    /// The other machine is out of reach. Packets are lost until it is back.
    Away {
        /// Since when.
        since: Instant,
    },
    /// Packets were not carried since the last note.
    Lost(Notice),
}

/// Carries the packets of everybody who sends to `socket` to `target` on the machine `to`, as
/// `as_principal`, and the answers back, until `stop`.
pub async fn near_udp(
    dialer: Arc<dyn Dialer>,
    to: PeerRef,
    target: Target,
    as_principal: String,
    socket: UdpSocket,
    note: impl Fn(UdpNote) + Send + 'static,
    stop: CancellationToken,
) -> Result<(), ErrorBody> {
    let _ = (dialer, to, target, as_principal, socket, note, stop);
    Err(not_yet("forward UDP packets to another machine"))
}

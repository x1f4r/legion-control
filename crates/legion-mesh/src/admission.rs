//! Who is let in, and what is known about everybody: what an endpoint asks its node.

use std::sync::Arc;

use legion_wire::control::{Bye, HelloMsg, Note};
use legion_wire::{BoxFuture, Code, Kind, PeerFacts, PeerKey, PeerRef};

/// A key that may connect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Admitted {
    /// Its name here.
    pub name: String,
    /// How many streams it may have open at once.
    pub max_streams: u32,
    /// The one kind of stream that is served for it, if it may not open every kind:
    /// [`Kind::Claim`] for the temporary key of an invitation, and [`Kind::Peers`] for one without a
    /// right, such as a relay host, or a blocked one that may still hand over a list. Its HELLO says
    /// nothing about this machine then.
    pub only: Option<Kind>,
}

/// What happened around a peer.
#[derive(Clone, Debug)]
pub enum Heard {
    /// A connection is up, and its HELLO has come.
    Up {
        /// Its number.
        conn: u64,
        /// What the HELLO said.
        facts: Arc<PeerFacts>,
        /// Which list of machines the peer has. `None` if it says nothing of it.
        peers_rev: Option<String>,
    },
    /// The peer was reached at this address.
    Addr(String),
    /// Something changed at the peer.
    Note(Note),
    /// The peer is about to end the connection.
    Bye(Bye),
    /// A connection is gone.
    Closed {
        /// Its number.
        conn: u64,
        /// Why.
        code: Code,
        /// How many bytes went out on it.
        sent: u64,
        /// How many came in.
        received: u64,
    },
}

/// The list of machines, as an endpoint needs it.
pub trait Admission: Send + Sync + 'static {
    /// Whether this key may connect. Asked in the handshake, so it neither reads the disk nor waits.
    fn admit(&self, key: &PeerKey) -> Option<Admitted>;

    /// Reads the files behind [`Admission::admit`] again if the last look at them is older than a
    /// second, so that a removal made a moment ago counts.
    fn refresh(&self) -> BoxFuture<'_, ()>;

    /// The keys of a machine: several if it has several systems and none was named.
    fn find(&self, to: &PeerRef) -> Vec<PeerKey>;

    /// Where the peer may be found, as `ip:port` or `name:port`, the best first.
    fn addrs(&self, key: &PeerKey) -> Vec<String>;

    /// What the peer is told about this machine, by who it is. The endpoint fills in the addresses
    /// and the relay.
    fn hello(&self, key: &PeerKey) -> HelloMsg;

    /// Something happened around the peer.
    fn heard(&self, key: &PeerKey, what: Heard);
}

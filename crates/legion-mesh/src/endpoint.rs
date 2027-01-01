//! The endpoint of this machine: one key, one port, and the connections with every peer.

use std::convert::Infallible;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use legion_wire::control::{Bye, Note};
use legion_wire::{
    BoxFuture, Code, DEFAULT_PORT, DialError, Dialer, Kind, Opened, PathInfo, PeerKey, PeerRef,
    Range, StreamIo,
};
use zeroize::Zeroizing;

// The endpoint will stand on it. Named already, so that every build shows whether it can be made for
// that system.
use iroh as _;

use crate::{Admission, LinkStatus, StreamHandler};

/// What an endpoint is made from.
#[derive(Clone)]
pub struct MeshConfig {
    /// The secret key of this machine, or of its guest door.
    pub seed: Zeroizing<[u8; 32]>,
    /// This is the guest door, which is reached through a relay only and answers guests only.
    pub guest_door: bool,
    /// The UDP port. 0 for any.
    pub port: u16,
    /// Listen on the loopback only, as every test does.
    pub loopback_only: bool,
    /// The relays there are.
    pub relays: Vec<RelaySpec>,
    /// Roots for relays with a certificate of their own, each as the text of a PEM file.
    pub relay_roots: Vec<Vec<u8>>,
    /// Networks that are used last.
    pub avoid: Vec<Range>,
    /// Do not use them at all.
    pub avoid_never: bool,
    /// Interfaces that are used last: names, with `*` at the end for any rest.
    pub ignore_interfaces: Vec<String>,
    /// The name of the interface that holds an address of this machine.
    pub interface_of: Arc<dyn Fn(IpAddr) -> Option<String> + Send + Sync>,
    /// Names that are answered without asking the system. Only a relay host needs any.
    pub hosts: Vec<(String, IpAddr)>,
    /// Pack frames where that is worth it.
    pub compress: bool,
    /// How much of everything there may be.
    pub limits: Limits,
}

impl MeshConfig {
    /// The configuration of a machine with this key and no relay, with every default.
    pub fn new(seed: Zeroizing<[u8; 32]>) -> MeshConfig {
        MeshConfig {
            seed,
            guest_door: false,
            port: DEFAULT_PORT,
            loopback_only: false,
            relays: Vec::new(),
            relay_roots: Vec::new(),
            avoid: Vec::new(),
            avoid_never: false,
            ignore_interfaces: Vec::new(),
            interface_of: Arc::new(|_| None),
            hosts: Vec::new(),
            compress: true,
            limits: Limits::default(),
        }
    }
}

impl fmt::Debug for MeshConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the key.
        f.debug_struct("MeshConfig")
            .field("guest_door", &self.guest_door)
            .field("port", &self.port)
            .field("loopback_only", &self.loopback_only)
            .field("relays", &self.relays)
            .finish_non_exhaustive()
    }
}

/// A relay: the machines meet there when they do not reach each other, and it cannot read what
/// passes.
#[derive(Clone, PartialEq, Eq)]
pub struct RelaySpec {
    /// Its address, as `https://relay.example`.
    pub url: String,
    /// The port on which it says what our address looks like from outside. 0 if it does not.
    pub quic_port: u16,
    /// Use it only when no other is there.
    pub standby: bool,
    /// What lets us in if our key is not in its list yet.
    pub token: Option<String>,
}

impl fmt::Debug for RelaySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelaySpec")
            .field("url", &self.url)
            .field("quic_port", &self.quic_port)
            .field("standby", &self.standby)
            .field("token", &self.token.is_some())
            .finish()
    }
}

/// How much of everything there may be. The defaults are those of a machine; its guest door has
/// smaller ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Connections at once. `None` for any number.
    pub connections: Option<u32>,
    /// Streams a peer may have open at once.
    pub streams: u32,
    /// Handshakes at once.
    pub handshakes: u32,
    /// How many of them are kept for addresses at which a known peer was lately.
    pub handshakes_known: u32,
    /// From how many on a new address has to answer once before anything is computed for it.
    pub validate_above: u32,
    /// How long a handshake may take.
    pub handshake: Duration,
    /// Attempts from one address at once.
    pub attempts: u32,
    /// Attempts a second from one address, on average.
    pub attempts_per_second: u32,
    /// How many addresses are remembered for that.
    pub addresses: usize,
    /// Handshakes at once of unknown keys through a relay, while an invite is open.
    pub join_handshakes: u32,
    /// How many of those may begin in a second.
    pub joins_per_second: u32,
    /// How long a connection without a stream stays.
    pub idle: Duration,
    /// The least a peer may send before somebody reads it, over all its streams.
    pub window_min: u64,
    /// The most.
    pub window_max: u64,
    /// UDP forwards of one peer.
    pub associations: u32,
    /// Local senders of one peer, over all its UDP forwards.
    pub flows: u32,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            connections: None,
            streams: 1024,
            handshakes: 64,
            handshakes_known: 16,
            validate_above: 32,
            handshake: Duration::from_secs(5),
            attempts: 20,
            attempts_per_second: 10,
            addresses: 4096,
            join_handshakes: 4,
            joins_per_second: 2,
            idle: Duration::from_secs(120),
            window_min: 32 << 20,
            window_max: 1 << 30,
            associations: 16,
            flows: 1024,
        }
    }
}

impl Limits {
    /// The limits of a guest door.
    pub fn guest_door() -> Limits {
        Limits {
            connections: Some(8),
            streams: 32,
            associations: 2,
            flows: 128,
            ..Limits::default()
        }
    }
}

/// Why there is no endpoint.
#[derive(Debug)]
pub enum MeshError {
    /// No UDP socket could be opened.
    Bind(io::Error),
    /// Something in the configuration cannot be used.
    Config(String),
    /// This version of legion has no endpoint.
    Unsupported,
}

impl fmt::Display for MeshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MeshError::Bind(error) => write!(f, "no UDP socket could be opened: {error}"),
            MeshError::Config(what) => write!(f, "the mesh cannot be used as configured: {what}"),
            MeshError::Unsupported => {
                f.write_str("this version of legion has no endpoint on the mesh yet")
            }
        }
    }
}

impl std::error::Error for MeshError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MeshError::Bind(error) => Some(error),
            MeshError::Config(_) | MeshError::Unsupported => None,
        }
    }
}

/// The endpoint. None can be made yet.
#[derive(Debug)]
pub struct MeshEndpoint {
    none: Infallible,
}

impl MeshEndpoint {
    /// Opens the port. From then on peers that `admission` knows can connect, and `handler` serves
    /// their streams.
    pub async fn bind(
        config: MeshConfig,
        admission: Arc<dyn Admission>,
        handler: Arc<dyn StreamHandler>,
    ) -> Result<Arc<MeshEndpoint>, MeshError> {
        let _ = (config, admission, handler);
        Err(MeshError::Unsupported)
    }

    /// Opens a stream to the peer with this key. [`Kind::Dgram`] goes over the connection that
    /// carries packets.
    pub async fn open_key(
        &self,
        key: &PeerKey,
        kind: Kind,
        wait: Duration,
    ) -> Result<Opened, DialError> {
        let _ = (key, kind, wait);
        match self.none {}
    }
}

impl Dialer for MeshEndpoint {
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        let _ = (to, kind, wait);
        match self.none {}
    }

    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        let _ = to;
        match self.none {}
    }
}

/// What the node needs of its endpoint beyond dialling.
/// [`testing::FakeControl`](crate::testing::FakeControl) does it without a network.
pub trait MeshControl: Send + Sync + 'static {
    /// The public key of this machine.
    fn key(&self) -> PeerKey;

    /// Where peers can reach it, as `ip:port`.
    fn local_addrs(&self) -> Vec<String>;

    /// What was really bound. IPv6 may be missing.
    fn bound(&self) -> Vec<SocketAddr>;

    /// The URL of the relay it waits at.
    fn home_relay(&self) -> Option<String>;

    /// Every connection there is.
    fn status(&self) -> Vec<LinkStatus>;

    /// Closes every connection with this key.
    fn close_peer(&self, key: &PeerKey, code: Code);

    /// Opens a stream on a connection of its own, which ends with it.
    fn open_fresh<'a>(
        &'a self,
        key: &'a PeerKey,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>>;

    /// Opens the one stream by which an invited machine joins, and gives it with the value that
    /// only the two ends of its connection know.
    fn dial_join<'a>(
        &'a self,
        key: &'a PeerKey,
        addrs: &'a [String],
        relays: &'a [RelaySpec],
        wait: Duration,
    ) -> BoxFuture<'a, Result<(StreamIo, [u8; 32]), DialError>>;

    /// Asks [`Admission::admit`] again for every connection, and closes those that are refused now.
    fn readmit(&self);

    /// Lets machines in that are not in the list yet, for the one stream by which they join.
    fn set_join(&self, open: bool);

    /// Replaces the list of relays.
    fn set_relays(&self, relays: Vec<RelaySpec>);

    /// Tells a peer what changed here, or all of them that may know addresses.
    fn note(&self, key: Option<&PeerKey>, note: Note);

    /// Says whether a terminal is attached anywhere on this machine, for which the queue in the
    /// network has to stay short.
    fn terminal_attached(&self, now: bool);

    /// Looks at the network again, as after a wake.
    fn network_changed(&self) -> BoxFuture<'_, ()>;

    /// The last part of a drain: says goodbye to every peer, cuts the streams that run, and turns
    /// away new ones so that their callers know nothing ran. Comes back when the peers have heard
    /// it, and after `grace` in any case.
    fn bye(&self, why: Bye, grace: Duration) -> BoxFuture<'_, ()>;

    /// Closes everything.
    fn shutdown(&self, grace: Duration) -> BoxFuture<'_, ()>;
}

impl MeshControl for MeshEndpoint {
    fn key(&self) -> PeerKey {
        match self.none {}
    }

    fn local_addrs(&self) -> Vec<String> {
        match self.none {}
    }

    fn bound(&self) -> Vec<SocketAddr> {
        match self.none {}
    }

    fn home_relay(&self) -> Option<String> {
        match self.none {}
    }

    fn status(&self) -> Vec<LinkStatus> {
        match self.none {}
    }

    fn close_peer(&self, _: &PeerKey, _: Code) {
        match self.none {}
    }

    fn open_fresh<'a>(
        &'a self,
        _: &'a PeerKey,
        _: Kind,
        _: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        match self.none {}
    }

    fn dial_join<'a>(
        &'a self,
        _: &'a PeerKey,
        _: &'a [String],
        _: &'a [RelaySpec],
        _: Duration,
    ) -> BoxFuture<'a, Result<(StreamIo, [u8; 32]), DialError>> {
        match self.none {}
    }

    fn readmit(&self) {
        match self.none {}
    }

    fn set_join(&self, _: bool) {
        match self.none {}
    }

    fn set_relays(&self, _: Vec<RelaySpec>) {
        match self.none {}
    }

    fn note(&self, _: Option<&PeerKey>, _: Note) {
        match self.none {}
    }

    fn terminal_attached(&self, _: bool) {
        match self.none {}
    }

    fn network_changed(&self) -> BoxFuture<'_, ()> {
        match self.none {}
    }

    fn bye(&self, _: Bye, _: Duration) -> BoxFuture<'_, ()> {
        match self.none {}
    }

    fn shutdown(&self, _: Duration) -> BoxFuture<'_, ()> {
        match self.none {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_the_key_nor_a_token_shows_in_a_log() {
        let mut config = MeshConfig::new(Zeroizing::new([0xab; 32]));
        config.relays.push(RelaySpec {
            url: "https://relay.example".to_owned(),
            quic_port: 7842,
            standby: false,
            token: Some("lr1.abc".to_owned()),
        });
        let text = format!("{config:?}");
        assert!(text.contains("relay.example"));
        assert!(!text.contains("lr1.") && !text.contains("171") && !text.contains("seed"));
    }

    #[test]
    fn a_guest_door_is_narrower_than_the_machine() {
        let (machine, door) = (Limits::default(), Limits::guest_door());
        assert!(door.streams < machine.streams && door.flows < machine.flows);
        assert_eq!(door.connections, Some(8));
        assert!(machine.handshakes_known < machine.handshakes);
        assert!(machine.window_min < machine.window_max);
    }
}

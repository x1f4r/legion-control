//! The streams of peers, as the node gets them.

use std::fmt;
use std::sync::Arc;

use legion_wire::{BoxFuture, Code, PeerDatagrams, PeerKey, StreamIo};
use tokio_util::sync::CancellationToken;

/// The machine at the other end of a connection.
#[derive(Clone)]
pub struct Peer {
    /// Its key, which the handshake has proved.
    pub key: PeerKey,
    /// Its name here.
    pub name: String,
    /// The number of the connection.
    pub conn: u64,
    /// Cancelled when the connection is gone.
    pub gone: CancellationToken,
    /// A value only the two ends of this connection know; see [`legion_wire::Opened::binding`].
    pub binding: [u8; 32],
    /// Its datagrams, on a connection that carries packets.
    pub datagrams: Option<Arc<dyn PeerDatagrams>>,
}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Peer")
            .field("key", &self.key)
            .field("name", &self.name)
            .field("conn", &self.conn)
            .finish_non_exhaustive()
    }
}

/// Serves the streams that peers open.
pub trait StreamHandler: Send + Sync + 'static {
    /// Serves one stream of this kind, whose kind byte was read. An error before anything was
    /// written resets the stream with that code. `gone` is cancelled when the connection is.
    fn serve(
        &self,
        peer: Arc<Peer>,
        kind: u8,
        io: StreamIo,
        gone: CancellationToken,
    ) -> BoxFuture<'static, Result<(), Code>>;

    /// Serves the one stream of a machine that was invited and is not in the list yet. The endpoint
    /// closes the connection only after the other side did, or 3 s after this has returned.
    fn join(&self, key: PeerKey, binding: [u8; 32], io: StreamIo) -> BoxFuture<'static, ()>;
}

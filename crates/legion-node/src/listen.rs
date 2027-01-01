//! Ports and sockets that are open here for another machine, on the loopback only.
//!
//! Only the seam.

use std::path::PathBuf;
use std::sync::Arc;

use legion_core::{CancellationToken, Paths, Pinned};
use legion_mesh::Peer;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{Code, PeerKey, StreamIo, not_yet};
use serde_json::Value;

use crate::ctx::NodeCtx;

/// Everything that listens for others.
pub(crate) struct Listens {}

impl Listens {
    pub(crate) fn new(paths: &Paths) -> Listens {
        let _ = paths;
        Listens {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("listen for other machines"))
    }

    /// The socket that stands for the ssh agent of `peer` here, by the id the peer gave it.
    pub(crate) fn agent_socket(&self, peer: &PeerKey, listen: &str) -> Option<PathBuf> {
        let _ = (peer, listen);
        None
    }
}

/// Serves a stream of [`Kind::Listen`](legion_wire::Kind::Listen).
pub(crate) async fn serve(
    ctx: Arc<NodeCtx>,
    who: Arc<Pinned>,
    peer: Arc<Peer>,
    io: StreamIo,
    gone: CancellationToken,
) -> Result<(), Code> {
    let _ = (ctx, who, peer, io, gone);
    Err(Code::Unsupported)
}

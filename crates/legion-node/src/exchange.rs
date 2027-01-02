//! Keeps the list of machines the same on all of them.
//!
//! Only the seam.

use std::sync::Arc;
use std::time::Duration;

use legion_core::{CancellationToken, Paths, Pinned};
use legion_mesh::Peer;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{Code, PeerKey, StreamIo, not_yet};
use serde_json::Value;

use crate::ctx::NodeCtx;

/// What was told to whom.
pub(crate) struct Exchange {}

impl Exchange {
    pub(crate) fn new(paths: &Paths) -> Exchange {
        let _ = paths;
        Exchange {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("exchange the list of machines"))
    }

    /// Comes back when another machine than `from` has told us its list since this one was away, or
    /// after a second. Asked before a stream of `from` is served, which could have been removed in
    /// the meantime. There is no list yet and so nobody to wait for.
    pub(crate) async fn settled(&self, from: &PeerKey) {
        let _ = from;
    }

    /// Tells the relays which temporary keys they let through for this machine, and waits no longer
    /// than `wait` until one of them has. Whether one has.
    pub(crate) async fn push_relays(&self, wait: Duration) -> bool {
        let _ = wait;
        false
    }
}

/// Serves a stream of [`Kind::Peers`](legion_wire::Kind::Peers). Without `who`, the machine is blocked
/// here and may hand over a list, but is told nothing.
pub(crate) async fn serve(
    ctx: Arc<NodeCtx>,
    who: Option<Arc<Pinned>>,
    peer: Arc<Peer>,
    io: StreamIo,
    gone: CancellationToken,
) -> Result<(), Code> {
    let _ = (ctx, who, peer, io, gone);
    Err(Code::Unsupported)
}

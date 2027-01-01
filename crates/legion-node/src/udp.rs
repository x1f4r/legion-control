//! UDP between two machines, packet by packet, without anything being sent twice.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::{CancellationToken, Paths, Pinned};
use legion_mesh::Peer;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{Code, StreamIo, not_yet};
use serde_json::Value;

use crate::ctx::NodeCtx;

/// The senders that are remembered.
pub(crate) struct Udp {}

impl Udp {
    pub(crate) fn new(paths: &Paths) -> Udp {
        let _ = paths;
        Udp {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("forward UDP"))
    }
}

/// Serves a stream of [`Kind::Dgram`](legion_wire::Kind::Dgram).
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

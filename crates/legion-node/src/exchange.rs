//! Keeps the list of machines the same on all of them.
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
}

/// Serves a stream of [`Kind::Peers`](legion_wire::Kind::Peers).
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

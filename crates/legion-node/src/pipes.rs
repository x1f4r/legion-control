//! The far halves of pipes: what was not delivered yet is kept for a while when a connection breaks,
//! so the program at each end notices nothing.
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

/// Every pipe, running or waiting.
pub(crate) struct Pipes {}

impl Pipes {
    pub(crate) fn new(paths: &Paths) -> Pipes {
        let _ = paths;
        Pipes {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("carry a pipe for other machines"))
    }
}

/// Serves a stream of [`Kind::Pipe`](legion_wire::Kind::Pipe).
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

//! The door for guests: an endpoint of its own with a key of its own, open while somebody is invited.
//! Who is invited stands in [`legion_core::guests`].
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

/// The door.
pub(crate) struct Guests {}

impl Guests {
    pub(crate) fn new(paths: &Paths) -> Guests {
        let _ = paths;
        Guests {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("let guests in"))
    }
}

/// Serves a stream of a guest. He comes through the door and never through the node's own endpoint, so
/// this is called from here.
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

//! Finds out whether the program of an update does what the old one did, before the old one goes:
//! another machine has to reach it.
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

/// How far that is.
pub(crate) struct Confirm {}

impl Confirm {
    pub(crate) fn new(paths: &Paths) -> Confirm {
        let _ = paths;
        Confirm {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("prove an update"))
    }
}

/// Serves a stream of [`Kind::Probe`](legion_wire::Kind::Probe).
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

//! Calls and transfers: a child of its own for each, `legion rpc` or `legion stream`, as the principal
//! the peer has here. One is kept ready, so a call does not wait for a process.
//!
//! Only the seam.

use std::path::PathBuf;
use std::sync::Arc;

use legion_core::{CancellationToken, Paths, Pinned};
use legion_mesh::Peer;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{Code, Kind, StreamIo, not_yet};
use serde_json::Value;

use crate::ctx::NodeCtx;

/// Calls and transfers that run.
pub(crate) struct Children {}

impl Children {
    pub(crate) fn new(paths: &Paths) -> Children {
        let _ = paths;
        Children {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("answer calls of other machines"))
    }

    /// The file that children and holders are started from: that of this program, or a copy of it if
    /// an update has replaced it while this node goes on. `None` if there is neither, and then a new
    /// start is turned away until the node has started again.
    pub(crate) fn program(&self) -> Option<PathBuf> {
        None
    }

    /// Whether a call runs or a transfer moved lately, but for the child `but`, whose call is the
    /// one that waits for the answer.
    pub(crate) fn in_progress(&self, but: Option<u64>) -> bool {
        let _ = but;
        false
    }
}

/// Serves a stream of [`Kind::Rpc`] and [`Kind::Xfer`]. `kind` says which of the two it is.
pub(crate) async fn serve(
    ctx: Arc<NodeCtx>,
    who: Arc<Pinned>,
    peer: Arc<Peer>,
    kind: Kind,
    io: StreamIo,
    gone: CancellationToken,
) -> Result<(), Code> {
    let _ = (ctx, who, peer, kind, io, gone);
    Err(Code::Unsupported)
}

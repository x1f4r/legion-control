//! Invites for machines that are not on the list yet, and joining another fleet by one.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::Paths;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{PeerKey, StreamIo, not_yet};
use serde_json::Value;

use crate::ctx::NodeCtx;

/// The invites that are open. They are kept in memory only, so none outlives the node.
pub(crate) struct Invites {}

impl Invites {
    pub(crate) fn new(paths: &Paths) -> Invites {
        let _ = paths;
        Invites {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// `invite`, `uninvite` and `join`.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("invite machines or join by an invite"))
    }
}

/// Serves the one stream of a machine that is not on the list and has to show that it was invited.
/// `binding` is the value only the two ends of this connection know. The stream is closed unread:
/// nobody is invited yet, and a stranger learns nothing from us.
pub(crate) async fn serve(ctx: Arc<NodeCtx>, key: PeerKey, binding: [u8; 32], io: StreamIo) {
    let _ = (ctx, key, binding, io);
}

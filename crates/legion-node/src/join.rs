//! Invitations for machines and phones that are not on the list yet. The key in the line of one lets
//! its holder ask, over this machine, to be put on the list; a person decides that, and not the line.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::{CancellationToken, Paths};
use legion_mesh::Peer;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{Code, PeerKey, StreamIo, not_yet};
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

    /// `invite` and `uninvite`.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("invite machines"))
    }

    /// Whether this is the key of an invitation that is open. Such a key is let in to make its claim,
    /// and for nothing else.
    pub(crate) fn knows(&self, key: &PeerKey) -> bool {
        let _ = key;
        false
    }
}

/// Serves a stream of [`Kind::Claim`](legion_wire::Kind::Claim) that came with the key of an
/// invitation. Such a key is nobody, so there is no `who`.
pub(crate) async fn serve(
    ctx: Arc<NodeCtx>,
    peer: Arc<Peer>,
    io: StreamIo,
    gone: CancellationToken,
) -> Result<(), Code> {
    let _ = (ctx, peer, io, gone);
    Err(Code::Unsupported)
}

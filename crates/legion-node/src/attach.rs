//! Terminals and programs that outlive their connection: moves frames between a viewer and the process
//! that holds one, and only those the viewer may send.
//!
//! Only the seam.

use std::sync::Arc;

use jiff::Timestamp;
use legion_core::{CancellationToken, Paths, Pinned};
use legion_mesh::Peer;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{Code, PeerKey, StreamIo, not_yet};
use serde_json::Value;

use crate::ctx::NodeCtx;

/// The holders of this machine.
pub(crate) struct Holders {}

impl Holders {
    pub(crate) fn new(paths: &Paths) -> Holders {
        let _ = paths;
        Holders {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("open terminals for other machines"))
    }

    /// Ends every terminal and program whose start came, here or through others, from a key that was
    /// stolen. `stolen` is asked with the keys and the time of each start. Gives the ids of those
    /// that were ended.
    pub(crate) async fn end_from(
        &self,
        stolen: &(dyn Fn(&[PeerKey], Timestamp) -> bool + Sync),
    ) -> Vec<String> {
        let _ = stolen;
        Vec::new()
    }
}

/// Serves a stream of [`Kind::Hold`](legion_wire::Kind::Hold).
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

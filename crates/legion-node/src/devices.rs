//! Paired phones that come over the mesh with the key they were paired with.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::{Paths, Pinned};
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{PeerKey, not_yet};
use serde_json::Value;

use crate::ctx::NodeCtx;

/// The devices there are.
pub(crate) struct Devices {}

impl Devices {
    pub(crate) fn new(paths: &Paths) -> Devices {
        let _ = paths;
        Devices {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("let phones in over the mesh"))
    }

    /// The device with this key. None comes this way yet; over ssh they come as before.
    pub(crate) fn pin(&self, key: &PeerKey) -> Option<Pinned> {
        let _ = key;
        None
    }

    /// Whether the device is still paired, with the principal it came with.
    pub(crate) fn still(&self, who: &Pinned) -> bool {
        let _ = who;
        false
    }
}

//! The web services of all machines under names of their own, for a browser on this one.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::Paths;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::not_yet;
use serde_json::Value;

use crate::ctx::NodeCtx;

/// The web front.
pub(crate) struct Front {}

impl Front {
    pub(crate) fn new(paths: &Paths) -> Front {
        let _ = paths;
        Front {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("show web services by name"))
    }
}

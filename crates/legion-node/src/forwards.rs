//! Forwards of this machine: whoever connects to one here reaches something on another machine.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::Paths;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::not_yet;
use serde_json::Value;

use crate::ctx::NodeCtx;

/// The forwards there are.
pub(crate) struct Forwards {}

impl Forwards {
    pub(crate) fn new(paths: &Paths) -> Forwards {
        let _ = paths;
        Forwards {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// `fwd_add`, `fwd_list` and `fwd_remove`, also of those for UDP.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("keep a forward"))
    }
}

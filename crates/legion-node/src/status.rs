//! What a node tells about itself.
//!
//! Only the seam.

use std::sync::Arc;

use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::not_yet;
use serde_json::Value;

use crate::ctx::NodeCtx;

/// `status`, `link`, and `permissions`, which is the part of the status that only macOS has.
pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
    let _ = (ctx, op);
    Err(not_yet("tell how its node is"))
}

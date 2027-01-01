//! Ending a node without cutting off what it does: first it waits for the work in progress, then it
//! tells everybody that it will be back.
//!
//! Only the seam.

use std::sync::Arc;

use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::not_yet;
use serde_json::Value;

use crate::ctx::NodeCtx;

/// `drain`.
pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
    let _ = (ctx, op);
    Err(not_yet("end a node gracefully"))
}

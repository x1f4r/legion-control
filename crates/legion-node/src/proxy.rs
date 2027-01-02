//! A proxy on the loopback, for programs that reach other machines through one.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::Paths;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::not_yet;
use serde_json::Value;

use crate::ctx::NodeCtx;

/// The proxy.
pub(crate) struct Proxy {}

impl Proxy {
    pub(crate) fn new(paths: &Paths) -> Proxy {
        let _ = paths;
        Proxy {}
    }

    /// What it does in the background, until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// What local programs ask of it.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("be a proxy"))
    }
}

//! The local socket: streams to other machines for the programs of this one, and what they ask the
//! node itself.
//!
//! Only the seam: nothing listens yet. Which part answers what is settled.

use std::sync::Arc;

use legion_core::Paths;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::not_yet;
use serde_json::{Value, json};

use crate::ctx::NodeCtx;
use crate::{drain, forwards, join, lease, status};

/// The socket and the streams that run over it.
pub(crate) struct Local {}

impl Local {
    pub(crate) fn new(paths: &Paths) -> Local {
        let _ = paths;
        Local {}
    }

    /// Serves the socket until the node ends.
    pub(crate) async fn run(ctx: Arc<NodeCtx>) {
        ctx.drain.cancelled().await;
    }

    /// Answers what a program asks of the node itself.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        match op {
            SelfOp::Status | SelfOp::Link { .. } | SelfOp::Permissions { .. } => {
                status::op(ctx, op).await
            }
            SelfOp::Reload => lease::Leases::op(ctx, op).await,
            SelfOp::Invite { .. } | SelfOp::Uninvite { .. } | SelfOp::Join { .. } => {
                join::Invites::op(ctx, op).await
            }
            SelfOp::FwdAdd(_) | SelfOp::FwdList | SelfOp::FwdRemove { .. } => {
                forwards::Forwards::op(ctx, op).await
            }
            SelfOp::Drain { .. } => drain::op(ctx, op).await,
            SelfOp::NetworkChanged => {
                ctx.mesh.network_changed().await;
                Ok(json!({}))
            }
            // Answered on the socket itself, since it goes on until the program closes it.
            SelfOp::Watch => Err(not_yet("report what happens on the network")),
        }
    }

    /// Whether a stream of a local program to another machine carries a call or moved bytes lately,
    /// but for the one of the child `but`.
    pub(crate) fn in_progress(&self, but: Option<u64>) -> bool {
        let _ = but;
        false
    }
}

#[cfg(test)]
mod tests {
    use legion_proto::ErrorCode;
    use legion_wire::local::DrainWhy;

    use super::*;
    use crate::ctx::nowhere;

    #[tokio::test]
    async fn every_question_has_an_answer() {
        let home = tempfile::tempdir().unwrap();
        let ctx = NodeCtx::testing(Paths::under(home.path()), nowhere());
        let drain = SelfOp::Drain {
            why: DrainWhy::Restart,
            update: None,
            finish: None,
        };
        for op in [
            SelfOp::Status,
            SelfOp::Reload,
            SelfOp::FwdList,
            SelfOp::Uninvite {
                id: "0011".to_owned(),
            },
            SelfOp::Permissions { ask: false },
            SelfOp::Watch,
            drain,
        ] {
            let error = Local::op(ctx.clone(), op.clone()).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::Unsupported, "{op:?}");
        }
        assert!(
            !ctx.drain.is_cancelled(),
            "a node that cannot drain goes on"
        );
        let done = Local::op(ctx, SelfOp::NetworkChanged).await.unwrap();
        assert_eq!(done, json!({}));
    }
}

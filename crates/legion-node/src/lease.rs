//! Ends streams when the right they were opened with ends: a machine is removed, a role changes, a
//! share runs out.
//!
//! Only the seam: a lease of it has ended as soon as it was taken, so nothing that asks for one runs
//! on without being watched.

use std::path::PathBuf;
use std::sync::Arc;

use jiff::Timestamp;
use legion_core::Paths;
use legion_proto::ErrorBody;
use legion_wire::local::SelfOp;
use legion_wire::{BoxFuture, not_yet};
use serde_json::Value;

use crate::ctx::NodeCtx;

/// Every lease there is, with the files they depend on.
pub(crate) struct Leases {}

impl Leases {
    pub(crate) fn new(paths: &Paths) -> Leases {
        let _ = paths;
        Leases {}
    }

    /// A lease that lasts as long as `still` says so, which is asked again after each change of the
    /// configuration, and no longer than `until` by the clock on the wall. `watch` names files that
    /// count for this lease alone, such as the record of the terminal it is for.
    pub(crate) fn take(
        &self,
        watch: Vec<PathBuf>,
        until: Option<Timestamp>,
        still: impl Fn(&NodeCtx) -> bool + Send + Sync + 'static,
    ) -> Lease {
        let _ = (watch, until, still);
        Lease {}
    }

    /// A lease without a stream, which never ends by itself: as long as somebody holds one, the
    /// configuration is looked at every second. For a program that runs on although nobody is
    /// connected, and that ends when the right it was started under does.
    pub(crate) fn background(&self) -> Lease {
        Lease {}
    }

    /// Looks at the configuration again if the last look is older than a second. Before a stream is
    /// served and before a machine is let in.
    pub(crate) fn refresh(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// `reload`: looks at it again in any case.
    pub(crate) async fn op(ctx: Arc<NodeCtx>, op: SelfOp) -> Result<Value, ErrorBody> {
        let _ = (ctx, op);
        Err(not_yet("read its configuration again while it runs"))
    }
}

/// The right of one stream to go on.
pub(crate) struct Lease {}

impl Lease {
    /// Comes back when the right has ended.
    pub(crate) async fn lost(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_lease_nobody_watches_has_ended() {
        let home = tempfile::tempdir().unwrap();
        let leases = Leases::new(&Paths::under(home.path()));
        leases.refresh().await;
        leases.take(Vec::new(), None, |_| true).lost().await;
        leases.background().lost().await;
    }
}

//! The one place from which the node connects to anything for somebody else, and where it is decided
//! whether he may reach it.
//!
//! Only the seam.

use std::sync::Arc;

use legion_core::Pinned;
use legion_proto::ErrorBody;
use legion_wire::pipe::Target;
use legion_wire::{BoxRead, BoxWrite, not_yet};

use crate::ctx::NodeCtx;

/// What a pipe leads to, once it is open.
pub(crate) struct Reached {
    /// What it says.
    pub read: BoxRead,
    /// What it is told.
    pub write: BoxWrite,
    /// The name of the service, if it is one that was published.
    pub service: Option<String>,
}

/// Connects to `target` for `who`, who asks for it as the principal `requested`.
pub(crate) async fn reach(
    ctx: &Arc<NodeCtx>,
    who: &Pinned,
    requested: &str,
    target: &Target,
) -> Result<Reached, ErrorBody> {
    let _ = (ctx, who, requested, target);
    Err(not_yet("connect to anything for another machine"))
}

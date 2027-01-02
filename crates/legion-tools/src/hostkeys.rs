//! `node.hostkeys`: the keys by which the ssh server of this machine is known.
//!
//! Only the seam.

use legion_core::proto::Effect;
use legion_core::{Ctx, NoArgs, Registry, ToolError};
use legion_wire::not_yet;
use serde_json::Value;

/// Adds the tool.
pub fn register(registry: &mut Registry) {
    registry.add_fn(
        "node.hostkeys",
        Effect::Read,
        "Return the public host keys of the ssh server on this machine, and the account legion runs as. `legion ssh-config --sshd` writes them into the list of known hosts of another machine, which then need not trust the first answer it gets.",
        hostkeys,
    );
}

async fn hostkeys(_ctx: &Ctx, _args: NoArgs) -> Result<Value, ToolError> {
    Err(not_yet("read the keys of its ssh server"))
}

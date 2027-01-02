//! Files for `sftp`, `scp` and everything else that speaks that protocol, with the rights the
//! caller has for the file tools.
//!
//! Only the seam.

use legion_core::proto::ErrorBody;
use legion_core::{CancellationToken, Node};
use legion_wire::{BoxRead, BoxWrite, not_yet};

/// Serves one session of version 3 of the protocol as `principal`, until the client closes it or
/// `stop` is cancelled. Every operation asks the policy of `node` as `fs.read` or `fs.write` does.
pub async fn serve(
    node: &Node,
    principal: &str,
    read: BoxRead,
    write: BoxWrite,
    stop: CancellationToken,
) -> Result<(), ErrorBody> {
    let _ = (node, principal, read, write, stop);
    Err(not_yet("serve files over sftp"))
}

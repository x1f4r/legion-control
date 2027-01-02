//! Waiting for an update of another machine to show whether it works.
//!
//! Only the seam.

use legion_core::{CancellationToken, proto::ErrorBody};
use legion_wire::local::UpdateState;
use legion_wire::not_yet;

use crate::pool::Fleet;

/// How the update `update` of `machine` to the program with this SHA-256 ended: confirmed,
/// unconfirmed or rolled back. Asks the machine again and again on new connections, and fails if it
/// says nothing for too long.
pub async fn outcome(
    fleet: &Fleet,
    machine: &str,
    update: &str,
    sha256: &str,
    cancel: &CancellationToken,
) -> Result<UpdateState, ErrorBody> {
    let _ = (fleet, machine, update, sha256, cancel);
    Err(not_yet("follow an update that proves itself"))
}

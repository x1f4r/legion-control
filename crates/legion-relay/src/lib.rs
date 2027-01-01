//! The relay server: machines that cannot reach each other directly meet here. It passes on packets
//! it cannot read, for the keys on its list and nobody else.
//!
//! Only the seam: [`run`] says that it cannot yet.

#![forbid(unsafe_code)]

use legion_core::{CancellationToken, Paths};
use legion_proto::ErrorBody;
use legion_wire::not_yet;

// The relay will stand on them. Named already, so that every build shows whether it can be made for
// that system.
use iroh_relay as _;
use legion_mesh as _;

mod keys;
mod peers;
#[cfg(feature = "testing")]
mod testing;

#[cfg(feature = "testing")]
pub use testing::TestRelay;

/// Runs the relay that `relay.toml` describes until `stop` is cancelled.
pub async fn run(paths: Paths, stop: CancellationToken) -> Result<(), ErrorBody> {
    let _ = (paths, stop);
    Err(not_yet("run a relay"))
}

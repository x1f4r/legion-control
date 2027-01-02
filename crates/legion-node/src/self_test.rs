//! Shows that a program can run a node, before it takes the place of the one that does.
//!
//! Only the seam.

use std::process::ExitCode;

use legion_core::Paths;
use legion_proto::ErrorBody;
use legion_wire::not_yet;

/// Runs a node with a key and a folder of its own, on the loopback and a free port, and one call
/// through it to itself.
pub(crate) async fn run(paths: &Paths) -> Result<ExitCode, ErrorBody> {
    let _ = paths;
    Err(not_yet("test itself as a node"))
}

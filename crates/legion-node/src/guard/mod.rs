//! The guard: starts the node, notices when it ends or hangs, and puts the old program back if a
//! new one does not work. It opens nothing to the network and reads nothing that others write, so
//! there is little in it that could fail.
//!
//! Only the seam: [`main`] says that it cannot yet.

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

/// Runs the guard. `args` is what stands behind `legion guard`.
pub fn main(args: &[OsString]) -> ExitCode {
    let _ = args;
    let error = legion_wire::not_yet("guard a node");
    let _ = writeln!(std::io::stderr(), "legion: {}", error.message);
    ExitCode::FAILURE
}

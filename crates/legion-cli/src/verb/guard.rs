//! `legion guard`: starts this machine's node and keeps it running.

use std::ffi::OsString;
use std::process::ExitCode;

use legion_core::Paths;

/// `legion help guard`.
pub const HELP: &str = "\
Usage: legion guard

Started by the service manager, never by hand. It starts the node, starts it again when it ends, and
puts the last program that worked back if a new one does not. `legion node install` sets it up.";

/// Runs `legion guard`. It does not come back before the guard ends, and has the thread for itself.
pub async fn run(args: Vec<String>, _paths: Paths) -> ExitCode {
    let args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    legion_node::guard::main(&args)
}

//! `legion bridge`: carries one stream from an ssh connection to this machine's node.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help bridge`.
pub const HELP: &str = "\
Usage: legion bridge

Started by legion on another machine through ssh. It carries one stream between that connection and
the node of this machine, so that `legion term` and `legion exec` also work where only ssh does.";

/// Runs `legion bridge`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet_aside("carry a stream to this machine's node over ssh")
}

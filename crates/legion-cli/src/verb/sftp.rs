//! `legion sftp`: serves files to an sftp program.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help sftp`.
pub const HELP: &str = "\
Usage: legion sftp --as PRINCIPAL

Started by legion itself when an ssh program asks for sftp, never by hand. It serves the files that
PRINCIPAL may reach.";

/// Runs `legion sftp`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet_aside("serve files to sftp programs")
}

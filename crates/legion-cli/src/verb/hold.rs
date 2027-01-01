//! `legion hold`: keeps one program and its output when the connection to it is gone.

use std::process::ExitCode;

use legion_core::Paths;

use crate::args::UsageError;

/// `legion help hold`.
pub const HELP: &str = "\
Usage: legion hold <directory>

Started by legion itself, one for each terminal and each `legion exec`, never by hand.";

/// A holder never gets here: the program becomes one before it reads its command line. What does is
/// a mistake in it.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    crate::usage_error(&UsageError("hold takes one directory.".to_owned()))
}

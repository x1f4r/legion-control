//! `legion guest`: gives somebody else one service or one terminal, or uses what was given.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help guest`.
pub const HELP: &str = "\
Usage:
  legion guest
  legion guest invite name=NAME service=SERVICE | term=NAME [mode=watch|control] [valid=8h]
  legion guest list
  legion guest remove NAME

`legion guest invite` prints one line for somebody who has no machine in this fleet. It opens one
service or one terminal to them, for a limited time and nothing else. A terminal is given for
watching; mode=control hands over the account, since whoever types there can do all that you can.

`legion guest` alone asks for such a line, and opens what it is for. Do not write the line into the
command: every account on a computer can read the command lines of programs that run there.";

/// Runs `legion guest`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("let guests in")
}

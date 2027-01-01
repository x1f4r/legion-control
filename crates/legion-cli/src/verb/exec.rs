//! `legion exec`: runs a command on another machine, with its input and output here.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help exec`.
pub const HELP: &str = "\
Usage: legion exec <machine> [-t] [--cwd DIR] [--argv] [--json] [--] COMMAND...

Runs a command on a machine as ssh would: input, output and errors are passed on as they are, and
the exit code is that of the command. It goes on through a broken network and a new address. Several
words are joined to one line for the login shell.

  -t          give the command a terminal
  --cwd DIR   run it in this folder
  --argv      start the program itself, without a shell
  --json      print what happened as one JSON object";

/// Runs `legion exec`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet_aside("run commands on other machines")
}

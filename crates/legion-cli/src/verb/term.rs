//! `legion term`: a terminal on any machine, which stays when the connection goes.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help term`.
pub const HELP: &str = "\
Usage:
  legion term
  legion term <machine> [NAME] [--watch] [--new] [-- COMMAND...]

Opens a terminal on a machine. It stays when the window closes, the network changes or the computer
sleeps: the same command shows it again as it is now. Without a machine it lists the terminals that
are open everywhere.

  NAME       join the terminal of this name, or open one
  --watch    only look at it
  --new      open another one, even if there is one already
  -- COMMAND run this instead of the login shell";

/// Runs `legion term`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("open terminals")
}

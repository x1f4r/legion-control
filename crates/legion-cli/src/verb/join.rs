//! `legion join`: makes this machine one of a fleet.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help join`.
pub const HELP: &str = "\
Usage: legion join [--merge]

Makes this machine one of a fleet, with an invitation that `legion fleet.invite` prints on a machine
that is in it already. It asks for the invitation, so that it stands neither in the history of the
shell nor in the list of running programs. Every machine of that fleet will be able to do everything
on this computer, and `legion join` asks whether you want that.

  --merge    join although this machine has other machines already, and bring the two fleets together";

/// Runs `legion join`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("join a fleet")
}

//! `legion join`: makes this machine one of a fleet.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help join`.
pub const HELP: &str = "\
Usage: legion join [--replace]

Asks to become a machine of a fleet, with an invitation that `legion fleet.invite` prints on a machine
that is in it already. It asks for the invitation, so that it stands neither in the history of the
shell nor in the list of running programs. Then it shows a short key, which a person compares on the
other machine before signing this one in with `legion sign`.

The machines of that fleet will be able to do everything on this computer that its owner allows them,
and `legion join` asks whether you want that.

  --replace  leave the fleet that this machine is in";

/// Runs `legion join`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("join a fleet")
}

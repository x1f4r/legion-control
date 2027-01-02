//! `legion connect`: what an ssh program starts to reach a machine through Legion.

use std::process::ExitCode;

use legion_core::Paths;
// It will answer the ssh program. Named already, so that every build shows whether it can be made
// for that system.
use legion_ssh as _;

/// `legion help connect`.
pub const HELP: &str = "\
Usage: legion connect [--sshd] [--as PRINCIPAL] [--away-max SECONDS] [--quiet] <machine>

The ProxyCommand for ssh, scp, sftp, rsync, git and editors. It answers the ssh program itself and
carries what it asks for through Legion, so the machine needs neither an ssh server nor an open
port. `legion ssh-config` writes it into the ssh configuration.

  --sshd        carry the connection to the ssh server of the machine instead
  --as P        act as the principal P on that machine; the default is owner
  --away-max S  give up when the machine has not answered for S seconds; the default is a day
  --quiet       do not say on the error output that the machine does not answer";

/// Runs `legion connect`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet_aside("connect ssh programs to a machine")
}

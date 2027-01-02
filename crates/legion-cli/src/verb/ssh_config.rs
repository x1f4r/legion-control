//! `legion ssh-config`: tells the ssh programs of this machine about the fleet.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help ssh-config`.
pub const HELP: &str = "\
Usage:
  legion ssh-config [--sshd <machine>... | --sshd all]
  legion ssh-config --remove

Writes the machines of the fleet into a file of their own beside the ssh configuration, and one line
into ~/.ssh/config that reads it. Then `ssh <machine>`, and every program that uses ssh, goes through
Legion.

  --sshd M...  give these machines a second name, such as tower.sshd.legion, that leads to the ssh
               server which runs there, as an editor or a forwarded screen may need it
  --remove     take both away again";

/// Runs `legion ssh-config`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("write the ssh configuration")
}

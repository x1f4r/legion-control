//! `legion fwd`: brings a port of another machine here, or one of ours there.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help fwd`.
pub const HELP: &str = "\
Usage:
  legion fwd <machine>/<service> [PORT] [--on MACHINE]
  legion fwd <machine>:<port> [PORT] [--udp] [--unix PATH] [--pipe NAME] [--raw] [--on MACHINE]
  legion fwd here:<port> --on MACHINE [PORT]
  legion fwd list
  legion fwd remove <id>

Opens a port on this machine, for programs on this machine only, that leads to a service or a port
of another one. The node keeps it open and opens it again when it starts. With `here:` a port of
this machine is opened on the other one.

  --udp         carry UDP instead of TCP
  --unix PATH   listen on a unix socket instead of a port
  --pipe NAME   listen on a Windows named pipe instead of a port
  --raw         do not refuse requests that a web page elsewhere made a browser send
  --on M        open the port on machine M instead of this one

Every program and account on a computer can use a port that is open there.";

/// Runs `legion fwd`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("forward ports")
}

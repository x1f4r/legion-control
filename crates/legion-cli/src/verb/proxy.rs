//! `legion proxy`: lets programs on this machine reach the others by name.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help proxy`.
pub const HELP: &str = "\
Usage: legion proxy [PORT]

Opens a SOCKS5 and HTTP proxy for programs on this machine, on port 7781 if none is named, and prints
its address with the login it asks for. Through it, `<machine>.legion.internal:<port>` and
`<service>.<machine>.legion.internal` lead to the machines of the fleet. Every other name is refused.";

/// Runs `legion proxy`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("offer a proxy")
}

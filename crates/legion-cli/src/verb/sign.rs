//! `legion sign`: shows what was asked for the list of machines, and signs it with the fleet code.

use std::process::ExitCode;

use legion_core::Paths;
use serde_json::Value;

/// `legion help sign`.
pub const HELP: &str = "\
Usage: legion sign [--new-code]

Shows every change to the list of machines that was asked for on any of them, asks which of them you
want, and signs the new list with the fleet code that you type. Every machine takes a list that is
signed with it, and none without. The first time it makes the fleet and shows its code. Write the
code down: it is kept nowhere, and whoever has it can change who belongs to the fleet.

It needs a terminal. `legion fleet.join`, `legion fleet.invite`, `legion fleet.remove` and the other
commands that ask for a change go on into it by themselves when they run at one.

  --new-code   make a new fleet with a new code, because the old one was lost or somebody saw it;
               the machines move over, and you choose each of them again";

/// The tools whose calls ask for a change that a person has to sign.
const ASKING: &[&str] = &[
    "fleet.join",
    "fleet.invite",
    "fleet.set",
    "fleet.relay",
    "fleet.remove",
    "device.remove",
];

/// Whether a call of this tool goes on into signing when it runs at a terminal.
pub fn asks(tool: &str) -> bool {
    ASKING.contains(&tool)
}

/// Runs `legion sign`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("sign a list of machines")
}

/// Goes on after a call of `tool` that worked and answered `reply`, at the terminal where it ran. A
/// machine without a fleet files no request, and then the call has done all there was to do. That is
/// every machine as long as no fleet can be made.
pub async fn follow(tool: &str, reply: &Value, paths: &Paths) -> ExitCode {
    let _ = (tool, reply, paths);
    ExitCode::SUCCESS
}

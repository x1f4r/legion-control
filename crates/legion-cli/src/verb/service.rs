//! `legion service`: names what runs on this machine, and says who may reach it.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help service`.
pub const HELP: &str = "\
Usage:
  legion service list
  legion service add NAME ADDRESS [--http]
  legion service remove NAME
  legion service allow PRINCIPAL MACHINE/NAME [--until TIME]
  legion service deny PRINCIPAL MACHINE/NAME

Gives a program that listens on this machine a name, such as `legion service add notes 127.0.0.1:3000`.
Other machines reach it with `legion fwd` and `legion web`. The owner may reach every service; anybody
else only those that `allow` names.

  --http         it is a web page, so `legion web` offers it
  --until TIME   the permission ends at this time";

/// Runs `legion service`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("publish services")
}

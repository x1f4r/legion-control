//! `legion node`: the process through which other machines reach this one.

use std::process::ExitCode;

use legion_core::Paths;
use legion_node::NodeOptions;

use crate::args::UsageError;

/// `legion help node`.
pub const HELP: &str = "\
Usage:
  legion node install [--elevated | --full-disk] [--allow-lan CIDR]...
  legion node status
  legion node restart | stop | start | remove
  legion node run

The node is the process through which the machines of a fleet reach this one. `install` sets it up so
that it starts with the computer, and asks for the rights it needs. Nothing is installed and no port
is opened before that.

  install             set the node up, or bring an installed one up to date
    --elevated        on Windows: let it do what an administrator can
    --full-disk       on macOS: let it open all files, once you allow it in the system settings
    --allow-lan CIDR  on macOS: let it reach these networks without a question on the screen
  status              say whether it runs, and how it reaches the other machines
  restart             end it and start it again; terminals and commands go on
  stop                end it, and keep it from starting until `legion node start`
  start               start it again after `legion node stop`
  remove              stop it and take away what the installation made
  run                 run it here, without a service";

/// Runs `legion node ...`.
pub async fn run(args: Vec<String>, paths: Paths) -> ExitCode {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let under_guard = match words.as_slice() {
        ["run"] => false,
        ["run", "--under-guard"] => true,
        ["install", ..]
        | [
            "status" | "restart" | "stop" | "start" | "remove" | "self-test",
            ..,
        ] => {
            return super::not_yet("run as a service");
        }
        _ => {
            return crate::usage_error(&UsageError(
                "node takes install, status, restart, stop, start, remove or run.".to_owned(),
            ));
        }
    };
    let options = NodeOptions {
        paths,
        under_guard,
        self_test: false,
    };
    match legion_node::run(options).await {
        Ok(code) => code,
        Err(error) => crate::failed(&error, false),
    }
}

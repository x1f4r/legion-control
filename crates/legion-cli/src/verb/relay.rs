//! `legion relay`: a meeting point for machines that cannot reach each other directly.

use std::process::ExitCode;

use legion_core::Paths;
#[cfg(not(feature = "relay"))]
use legion_core::proto::{ErrorBody, ErrorCode};

#[cfg(feature = "relay")]
use crate::args::UsageError;

/// `legion help relay`.
pub const HELP: &str = "\
Usage:
  legion relay
  legion relay status

Runs a relay, for a server that all machines can reach. It passes on packets that it cannot read, and
only for the machines of the fleet and their guests. `relay.toml` names its host name and ports.

Only a legion that was built with the feature `relay` has it.";

/// Runs `legion relay ...`.
#[cfg(feature = "relay")]
pub async fn run(args: Vec<String>, paths: Paths) -> ExitCode {
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => {}
        ["status"] => return super::not_yet("ask a relay how it is"),
        _ => {
            return crate::usage_error(&UsageError("relay takes status or nothing.".to_owned()));
        }
    }
    match legion_relay::run(paths, crate::install_shutdown_token()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => crate::failed(&error, false),
    }
}

/// Says that this program has no relay in it.
#[cfg(not(feature = "relay"))]
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    let error = ErrorBody::new(
        ErrorCode::Unsupported,
        "This legion was built without the relay server.",
    )
    .with_hint("Build it with `cargo build --release -p legion-cli --features relay`.");
    crate::failed(&error, false)
}

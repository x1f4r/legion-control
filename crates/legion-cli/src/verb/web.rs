//! `legion web`: opens the web pages that the machines of the fleet offer.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help web`.
pub const HELP: &str = "\
Usage:
  legion web
  legion web open SERVICE [--print]

Lists the web pages that machines offer with `legion service add ... --http`, and opens one in the
browser, under an address that only this account knows and that stays the same.

  --print    only print the address, for a browser on this computer";

/// Runs `legion web`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("open web pages of other machines")
}

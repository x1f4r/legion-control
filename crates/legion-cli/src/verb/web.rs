//! `legion web`: opens the web pages that the machines of the fleet offer.

use std::process::ExitCode;

use legion_core::Paths;

/// `legion help web`.
pub const HELP: &str = "\
Usage:
  legion web
  legion web open SERVICE [--print]

Lists the web pages that machines offer with `legion service add ... --http`, and opens one in the
browser, under an address that only this account knows.

  --print    print an address to paste into a browser; it works once and for a minute";

/// Runs `legion web`.
pub async fn run(_args: Vec<String>, _paths: Paths) -> ExitCode {
    super::not_yet("open web pages of other machines")
}

//! The process that holds a terminal or a program.

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

/// The word with which `legion` starts itself as a holder.
const COMMAND: &str = "hold";

/// Runs as a holder if `args`, the command line without the program, are `hold <directory>`. Called
/// before anything else in `main`, so that a holder costs as little as possible.
pub fn try_hold_cli(args: &[OsString]) -> Option<ExitCode> {
    let [command, directory] = args else {
        return None;
    };
    if command != COMMAND || directory.as_encoded_bytes().starts_with(b"-") {
        return None;
    }
    let error = crate::not_yet();
    let _ = writeln!(std::io::stderr(), "legion: {}", error.message);
    Some(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_its_own_command_line_makes_a_holder() {
        let run = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            try_hold_cli(&args).is_some()
        };
        assert!(run(&["hold", "/home/me/state/hold/k3f9q2ab"]));
        for other in [
            &[][..],
            &["hold"],
            &["hold", "--help"],
            &["hold", "a", "b"],
            &["term", "tower"],
        ] {
            assert!(!run(other), "{other:?}");
        }
    }
}

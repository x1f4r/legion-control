//! A child that ends with its parent, whatever happens to the parent, and the check that a process
//! is still the one that was meant.
//!
//! Only the seam.

use std::convert::Infallible;
use std::ffi::OsString;
use std::io;
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus};

use crate::{OsError, Result};

/// A child that does not outlive this process.
#[derive(Debug)]
pub struct BoundChild {
    /// What it reads. Closing it asks the child to end.
    pub stdin: Option<ChildStdin>,
    /// What it writes.
    pub stdout: Option<ChildStdout>,
    none: Infallible,
}

impl BoundChild {
    /// Its number.
    pub fn id(&self) -> u32 {
        match self.none {}
    }

    /// How it ended, if it has.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.none {}
    }

    /// Ends it at once.
    pub fn kill(&mut self) -> io::Result<()> {
        match self.none {}
    }
}

/// Starts such a child. It has to be called on a thread that lives as long as this process wants the
/// child to, because Linux ends the child with the thread that started it.
pub fn spawn_bound(command: Command) -> Result<BoundChild> {
    let _ = command;
    Err(OsError::not_yet("a child that ends with its parent"))
}

/// Runs this program once more with `args`, bound to this process and without the rights of an
/// administrator, and waits for its exit code. `None` if this process has no such rights to give
/// up, which is always so outside of Windows: then the caller goes on by itself.
///
/// A task of Windows that runs without a password has all the rights of its account, whatever its
/// run level says, so the guard has to give them up by itself.
pub fn run_limited(args: &[OsString]) -> Result<Option<i32>> {
    let _ = args;
    Ok(None)
}

/// In such a child: reads the lines of the parent from stdin on a thread of its own and hands them
/// to `lines`. When the parent is gone it calls `stop`, and ends the process
/// [`NODE_STOP`](crate::service_install::NODE_STOP) later in any case. Fails if the child could not
/// be bound to its parent that way, and must then not go on.
pub fn end_with_parent(
    lines: impl Fn(String) + Send + 'static,
    stop: impl FnOnce() + Send + 'static,
) -> Result<()> {
    let _ = (lines, stop);
    Err(OsError::not_yet("ending with the parent process"))
}

/// What is known of a process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessFacts {
    /// The account it runs as: a number on Unix, a SID on Windows.
    pub account: String,
    /// Its command line.
    pub args: Vec<OsString>,
    /// The process that started it.
    pub parent: Option<u32>,
}

/// What is known of the process `pid` if it is still the one that started at `start_time`, in the
/// units of [`ProcessId`](crate::procid::ProcessId). `None` if another one has its number now, and
/// always for now, so nobody ends a process he did not mean.
pub fn same_process(pid: u32, start_time: u64) -> Option<ProcessFacts> {
    let _ = (pid, start_time);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_started_that_could_outlive_us() {
        let command = Command::new("legion-probe-does-not-exist");
        assert!(matches!(
            spawn_bound(command),
            Err(OsError::Unsupported { .. })
        ));
        assert!(same_process(std::process::id(), 0).is_none());
        assert!(end_with_parent(|_| (), || ()).is_err());
        assert_eq!(run_limited(&["--version".into()]).unwrap(), None);
    }
}

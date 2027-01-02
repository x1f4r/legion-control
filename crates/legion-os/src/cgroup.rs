//! Control groups of Linux, by which a process is ended together with everything it started.
//!
//! Only the seam: there is no group on any system yet.

use std::convert::Infallible;
use std::io;
use std::time::Duration;

/// Moves this process into the group `name` below the one the service was given, so that others can
/// be made beside it. `None` without a group of our own.
pub fn enter_subgroup(name: &str) -> Option<()> {
    let _ = name;
    None
}

/// A group beside the one of this process: a new one, or the one with this name that is there
/// already, so that a node that started again finds what it had. `None` where we may make none.
pub fn own_subgroup(name: &str) -> Option<Subgroup> {
    let _ = name;
    None
}

/// A group of processes.
#[derive(Debug)]
pub struct Subgroup {
    none: Infallible,
}

impl Subgroup {
    /// Moves a process into it, and with it everything that process starts from then on.
    pub fn adopt(&self, _: u32) -> io::Result<()> {
        match self.none {}
    }

    /// Ends all of it at once.
    pub fn kill(&self) -> io::Result<()> {
        match self.none {}
    }

    /// How much time of a processor it has used.
    pub fn cpu(&self) -> Option<Duration> {
        match self.none {}
    }

    /// Takes the group away as soon as nothing runs in it.
    pub fn remove_when_empty(self) {
        match self.none {}
    }
}

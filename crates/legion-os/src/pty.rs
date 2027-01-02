//! Programs in a terminal of their own or at the end of pipes, with everything they start.
//!
//! Only the seam: no program can be started yet.

use std::convert::Infallible;
use std::io::{Read, Write};

use crate::login::LoginCommand;
use crate::{OsError, Result};

/// The size of a terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Size {
    /// Characters in a line.
    pub cols: u16,
    /// Lines.
    pub rows: u16,
    /// Its width in pixels, or 0 if nobody knows it.
    pub xpixel: u16,
    /// Its height in pixels, or 0.
    pub ypixel: u16,
}

/// A program that was started, and its streams.
pub struct Spawned {
    /// The program with everything it starts.
    pub tree: Tree,
    /// What it reads.
    pub stdin: Box<dyn Write + Send>,
    /// What it writes. In a terminal, errors too.
    pub stdout: Box<dyn Read + Send>,
    /// What it writes of errors, without a terminal.
    pub stderr: Option<Box<dyn Read + Send>>,
}

/// Starts a program in a new terminal of this size. `modes` are set before it starts, as numbers and
/// values of RFC 4254, section 8; a console of Windows has none.
pub fn spawn_tty(command: &LoginCommand, size: Size, modes: &[(u8, u32)]) -> Result<Spawned> {
    let _ = (command, size, modes);
    Err(OsError::not_yet("a terminal for a program"))
}

/// Starts a program without a terminal, with its three streams apart.
pub fn spawn_pipes(command: &LoginCommand) -> Result<Spawned> {
    let _ = command;
    Err(OsError::not_yet("a program that outlives its caller"))
}

/// A program and everything it started.
#[derive(Debug)]
pub struct Tree {
    none: Infallible,
}

impl Tree {
    /// The number of the program itself.
    pub fn pid(&self) -> u32 {
        match self.none {}
    }

    /// Gives its terminal another size.
    pub fn resize(&self, _: Size) -> Result<()> {
        match self.none {}
    }

    /// Sends a signal by its name without `SIG`, such as `INT`.
    pub fn signal(&self, _: &str) -> Result<()> {
        match self.none {}
    }

    /// Ends all of it at once.
    pub fn kill(&self) -> Result<()> {
        match self.none {}
    }

    /// Waits until the program itself has ended. It blocks, so it needs a thread of its own.
    pub fn wait(&self) -> Result<TreeExit> {
        match self.none {}
    }

    /// Closes the terminal, which tells whatever still runs in it that nobody is there any more.
    pub fn close_console(&self) {
        match self.none {}
    }
}

/// How a program ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeExit {
    /// Its exit code as a shell shows it: 128 and the number of the signal if one ended it.
    pub code: i32,
    /// The name of that signal, without `SIG`.
    pub signal: Option<String>,
    /// What the system said, unchanged. On Windows, all 32 bits.
    pub native: i64,
}

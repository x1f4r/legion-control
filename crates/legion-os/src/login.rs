//! What a person gets who logs in to this machine: the shell, its environment and the directory it
//! starts in, as sshd would give them.
//!
//! Only the seam.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::{OsError, Result};

/// What is to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginRun {
    /// The login shell, for a person.
    Shell,
    /// A line for the login shell.
    Line(String),
    /// A program with its arguments and no shell around it.
    Argv(Vec<OsString>),
}

/// A program as it is to be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginCommand {
    /// Its file.
    pub program: PathBuf,
    /// The name it is told it was called by, if that is another one.
    pub arg0: Option<OsString>,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// Its whole environment. Nothing else is inherited.
    pub env: Vec<(OsString, OsString)>,
    /// The directory it starts in.
    pub cwd: PathBuf,
}

/// Works out the program for `run`. `viewer_env` is what the person's own terminal says of itself;
/// only what sshd would take over is taken over. Without `cwd` it starts in the home directory.
pub fn login_command(
    run: &LoginRun,
    viewer_env: &[(String, String)],
    cwd: Option<&Path>,
) -> Result<LoginCommand> {
    let _ = (run, viewer_env, cwd);
    Err(OsError::not_yet("logging in without sshd"))
}

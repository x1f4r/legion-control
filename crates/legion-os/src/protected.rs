//! Folders and networks that macOS lets a program use only after a person was asked. A program that
//! nobody allowed gets no error for them: the call waits until somebody answers on the screen.
//!
//! Only the seam: everything counts as allowed, as it was before.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Whether a protected folder can be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderState {
    /// It can.
    Open,
    /// A person said no.
    Refused,
    /// The question is on the screen and nobody has answered it.
    Asking,
}

/// Whether the local network can be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanState {
    /// It can.
    Open,
    /// A person said no, or was never asked.
    Refused,
}

/// The protected folder that `path` lies in: Desktop, Documents or Downloads of this account.
/// Nothing in it is touched to find out.
pub fn guarded(path: &Path) -> Option<PathBuf> {
    let _ = path;
    None
}

/// Whether `folder` can be used, found out within `wait` by a process that may be left hanging.
pub fn probe(folder: &Path, wait: Duration) -> FolderState {
    let _ = (folder, wait);
    FolderState::Open
}

/// Whether the local network can be used, found out by sending something to everybody in it. What
/// goes to the gateway alone is let through without a permission and would prove nothing.
pub fn lan_state() -> LanState {
    LanState::Open
}

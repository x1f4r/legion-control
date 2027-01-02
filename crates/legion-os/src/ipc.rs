//! Sockets between the programs of one account on one machine: unix sockets, and named pipes on
//! Windows. One path names a socket on every system, and the other side is always the same account.
//!
//! Only the seam: no socket can be opened yet.

use std::convert::Infallible;
use std::io;
use std::path::Path;

// The name of a pipe on Windows is random. Named already, so that every build shows whether it can
// be made for that system.
use getrandom as _;
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient;

/// The reading half of a byte stream.
pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
/// The writing half of a byte stream.
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// A socket that programs of this account connect to.
#[derive(Debug)]
pub struct LocalListener {
    none: Infallible,
}

impl LocalListener {
    /// Opens the socket at `place` and makes its directory private.
    pub fn bind(place: &Path) -> io::Result<LocalListener> {
        let _ = place;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Opens the pipe with exactly this name behind `\\.\pipe\`, for programs that expect it there. It
    /// is as private as any other socket here, and a name that is taken is an error.
    #[cfg(windows)]
    pub fn bind_pipe(name: &str) -> io::Result<LocalListener> {
        let _ = name;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Waits for the next program. One of another account never gets this far.
    pub async fn accept(&self) -> io::Result<(LocalStream, LocalPeer)> {
        match self.none {}
    }
}

/// A connection over such a socket.
#[derive(Debug)]
pub struct LocalStream {
    none: Infallible,
}

impl LocalStream {
    /// Connects to the socket at `place`. Fails with [`io::ErrorKind::PermissionDenied`] if it
    /// belongs to another account.
    pub async fn connect(place: &Path) -> io::Result<LocalStream> {
        let _ = place;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// The two halves of it.
    ///
    /// `shutdown` of the writer only flushes: a pipe of Windows cannot be closed in one direction.
    /// Whoever wants to say that no more will come says it in what he writes.
    pub fn split(self) -> (BoxRead, BoxWrite) {
        match self.none {}
    }
}

/// The program at the other end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalPeer {
    /// Its number, for messages only: it may be another program's by the time somebody looks.
    pub pid: Option<u32>,
    /// On Windows, whether it has the rights of an administrator.
    pub elevated: bool,
}

/// Whether the program behind this pipe writes messages and not bytes. Then an empty one is its way
/// to say that no more will come.
#[cfg(windows)]
pub fn pipe_is_message(pipe: &NamedPipeClient) -> io::Result<bool> {
    let _ = pipe;
    Err(io::ErrorKind::Unsupported.into())
}

/// Writes an empty message, which says to such a program that no more will come.
#[cfg(windows)]
pub async fn write_empty_message(pipe: &NamedPipeClient) -> io::Result<()> {
    let _ = pipe;
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_socket_is_left_where_none_can_be_opened() {
        let home = tempfile::tempdir().unwrap();
        let place = home.path().join("node.sock");
        let error = LocalListener::bind(&place).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let error = LocalStream::connect(&place).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(!place.exists());
    }
}

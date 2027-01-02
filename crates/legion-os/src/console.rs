//! The terminal this program was started in: its size, its input key by key, and its bytes as they
//! are.
//!
//! Only the seam, but for [`is_terminal`].

use std::convert::Infallible;
use std::io::{self, IsTerminal};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::ipc::{BoxRead, BoxWrite};
use crate::pty::Size;
use crate::{OsError, Result};

/// One of the three streams a program starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Std {
    /// What it reads.
    In,
    /// What it writes.
    Out,
    /// Where it writes what went wrong.
    Err,
}

/// The terminal hands on every key as it is typed. Dropping this puts back what was before, also
/// after a panic.
#[derive(Debug)]
pub struct RawMode {
    _none: Infallible,
}

impl RawMode {
    /// Switches the terminal over.
    pub fn enter() -> Result<RawMode> {
        Err(OsError::not_yet("reading a terminal key by key"))
    }
}

/// How large the terminal is, if there is one and it says so.
pub fn size() -> Option<Size> {
    None
}

/// Whether this stream leads to a terminal.
pub fn is_terminal(which: Std) -> bool {
    match which {
        Std::In => io::stdin().is_terminal(),
        Std::Out => io::stdout().is_terminal(),
        Std::Err => io::stderr().is_terminal(),
    }
}

/// Comes back with the size of the terminal as soon as it is another one than `last`, and keeps it
/// there. Never yet.
pub async fn resized(last: &mut Option<Size>) -> Size {
    let _ = last;
    std::future::pending().await
}

/// What this program reads, writes, and writes of errors, as bytes that nobody converts. A thread for
/// each direction moves them with a buffer of 256 KiB and blocks in the system: the flag that would
/// spare the threads belongs to the terminal and would hit every other program that uses it too. Each
/// use of them fails for now.
pub fn binary_stdio() -> (BoxRead, BoxWrite, BoxWrite) {
    (Box::new(Nothing), Box::new(Nothing), Box::new(Nothing))
}

/// A stream that is none.
struct Nothing;

impl AsyncRead for Nothing {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
    }
}

impl AsyncWrite for Nothing {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn bytes_are_refused_and_not_lost() {
        let (mut read, mut write, _) = binary_stdio();
        let error = read.read_u8().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let error = write.write_all(b"x").await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(matches!(RawMode::enter(), Err(OsError::Unsupported { .. })));
    }
}

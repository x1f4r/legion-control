//! Sockets between the programs of one account on one machine: unix sockets, and named pipes on
//! Windows. One path names a socket on every system, and the other side is always the same account.
//!
//! On Unix the socket lies at the path itself, or under `/tmp/legion-<uid>` if the path is too long
//! for one. On Windows a small file lies at the path and holds the random name of the pipe. Who opens
//! a socket holds the lock file beside the path as long as it listens, so what a program left that
//! died is replaced, and what belongs to a living one never is.
//!
//! Both sides look who is at the other end, and neither trusts a process id for that: it may be
//! another program's by the time somebody looks.

use std::fmt;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient;

use crate::OsError;
use crate::lock::{FileLock, LockMode};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

#[cfg(test)]
mod tests;

/// The reading half of a byte stream.
pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
/// The writing half of a byte stream.
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// How long a new owner waits for the lock of the one before. That one is ending, or somebody looks
/// for a moment whether it lives.
const LOCK_WAIT: Duration = Duration::from_millis(250);
/// How long a connect waits for a listener that lives and has no room right now.
const ROOM_WAIT: Duration = Duration::from_secs(3);
/// How often [`LocalStream::gone`] looks.
const LOOK: Duration = Duration::from_millis(100);
/// How long the listener rests when the system has no room for one more connection.
const NO_ROOM: Duration = Duration::from_millis(100);

/// A socket that programs of this account connect to.
pub struct LocalListener {
    inner: sys::Listener,
    /// What [`remove`](LocalListener::remove) takes away. Empty for a pipe with a chosen name, which
    /// has no file.
    files: Vec<PathBuf>,
    /// Dropped after the socket is closed.
    _lock: Option<FileLock>,
}

impl LocalListener {
    /// Opens the socket at `place` and makes its directory private.
    ///
    /// Fails with [`io::ErrorKind::AddrInUse`] while another program listens there. What lies there
    /// otherwise is replaced in one step, so a program that connects meanwhile is refused at worst
    /// and never finds nothing. Like every call here it needs a running tokio runtime.
    pub fn bind(place: &Path) -> io::Result<LocalListener> {
        let place = sys::private_place(place)?;
        let lock = owner_lock(&place)?;
        let (inner, files) = sys::Listener::bind(&place)?;
        Ok(LocalListener {
            inner,
            files,
            _lock: Some(lock),
        })
    }

    /// Opens the pipe with exactly this name behind `\\.\pipe\`, for programs that expect it there. It
    /// is as private as any other socket here, and a name that is taken is an error.
    ///
    /// Windows frees the name when the listener and every connection made through it are gone.
    #[cfg(windows)]
    pub fn bind_pipe(name: &str) -> io::Result<LocalListener> {
        Ok(LocalListener {
            inner: sys::Listener::bind_pipe(name)?,
            files: Vec::new(),
            _lock: None,
        })
    }

    /// Waits for the next program. One of another account never gets this far.
    ///
    /// Windows tells who a program is only once it has sent something. So there a program that
    /// connects to [`bind`](LocalListener::bind) is handed out with its first bytes, and one that
    /// says nothing never is. A pipe of `bind_pipe` may belong to a protocol in which the other side
    /// speaks first: a program that stays silent is handed out after a moment as one without the
    /// rights of an administrator, and is looked at as soon as it says something.
    ///
    /// May be dropped at any time, as in a `select!`, and loses nobody.
    pub async fn accept(&self) -> io::Result<(LocalStream, LocalPeer)> {
        let (inner, peer) = self.inner.accept().await?;
        Ok((LocalStream { inner }, peer))
    }

    /// Takes the socket away as well. For a program that ends for good: one that only starts again
    /// leaves it where it is, so that whoever connects is refused and tries once more, and does not
    /// take it for one that was never there.
    pub fn remove(self) {
        // While the lock is still held, so that nothing of a successor is taken away.
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
    }
}

impl fmt::Debug for LocalListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalListener")
            .field("files", &self.files)
            .finish_non_exhaustive()
    }
}

/// Whether somebody listens at `place`. Nothing is opened for that, so the other side does not
/// notice.
pub fn somebody_listens(place: &Path) -> bool {
    // Shared, so that two who look at the same time do not take each other for him.
    File::open(lock_file(place))
        .is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

/// A connection over such a socket.
pub struct LocalStream {
    inner: sys::Stream,
}

impl LocalStream {
    /// Connects to the socket at `place`. Fails with [`io::ErrorKind::PermissionDenied`] if it
    /// belongs to another account, before a byte is sent to it, with [`io::ErrorKind::NotFound`] if
    /// there is none, with [`io::ErrorKind::ConnectionRefused`] if nobody listens there any more, and
    /// with [`io::ErrorKind::ResourceBusy`] if somebody does and has had no room for 3 s.
    pub async fn connect(place: &Path) -> io::Result<LocalStream> {
        match sys::Stream::connect(place).await {
            Ok(inner) => Ok(LocalStream { inner }),
            // It ended between the two halves of a connect, which each system calls something else.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::NotConnected
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                Err(nobody_listens(place))
            }
            Err(error) => Err(error),
        }
    }

    /// Comes back once the program at the other end closed the connection or died, however much of
    /// what it sent is still unread. It looks a few times a second, so it is meant for whoever cannot
    /// read on right now, because nobody takes what he has read already.
    pub fn gone(&self) -> impl Future<Output = ()> + Send + use<> {
        let other = self.inner.other_end();
        async move {
            while !other.is_gone() {
                tokio::time::sleep(LOOK).await;
            }
        }
    }

    /// The two halves of it. The connection ends when both are dropped.
    ///
    /// `flush` and `shutdown` of the writer come back when the system has every byte, so that they
    /// arrive even if this program ends right then. `shutdown` does no more than that: a pipe of
    /// Windows cannot be closed in one direction. Whoever wants to say that no more will come says it
    /// in what he writes.
    pub fn split(self) -> (BoxRead, BoxWrite) {
        self.inner.split()
    }
}

impl fmt::Debug for LocalStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalStream").finish_non_exhaustive()
    }
}

/// The program at the other end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalPeer {
    /// Its number, for messages only: it may be another program's by the time somebody looks.
    /// macOS does not know it any more once the program has left.
    pub pid: Option<u32>,
    /// On Windows, whether it has the rights of an administrator.
    pub elevated: bool,
}

/// Whether the program behind this pipe writes messages and not bytes. Then an empty one is its way
/// to say that no more will come.
#[cfg(windows)]
pub fn pipe_is_message(pipe: &NamedPipeClient) -> io::Result<bool> {
    use tokio::net::windows::named_pipe::PipeMode;

    Ok(matches!(pipe.info()?.mode, PipeMode::Message))
}

/// Writes an empty message, which says to such a program that no more will come.
#[cfg(windows)]
pub async fn write_empty_message(pipe: &NamedPipeClient) -> io::Result<()> {
    loop {
        // Also waits for what was written before.
        pipe.writable().await?;
        match pipe.try_write(&[]) {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
    }
}

/// The lock file of the socket at `place`.
fn lock_file(place: &Path) -> PathBuf {
    let mut name = place.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Takes the lock that says that somebody listens at `place`.
fn owner_lock(place: &Path) -> io::Result<FileLock> {
    let file = lock_file(place);
    FileLock::acquire_private_timeout(&file, LockMode::Exclusive, LOCK_WAIT).map_err(|error| {
        match error {
            OsError::TimedOut { .. } | OsError::WouldBlock { .. } => fail(
                io::ErrorKind::AddrInUse,
                format!(
                    "another program of this account already listens at {}",
                    place.display()
                ),
            ),
            other => io::Error::other(other),
        }
    })
}

fn nobody_listens(place: &Path) -> io::Error {
    fail(
        io::ErrorKind::ConnectionRefused,
        format!("nobody listens at {} any more", place.display()),
    )
}

fn no_room(place: &Path) -> io::Error {
    fail(
        io::ErrorKind::ResourceBusy,
        format!(
            "the program that listens at {} has no room for another connection right now",
            place.display()
        ),
    )
}

/// An error with a sentence for a person.
fn fail(kind: io::ErrorKind, text: String) -> io::Error {
    io::Error::new(kind, text)
}

/// The pause before the next of several tries, which grows while they fail.
fn longer(pause: Duration) -> Duration {
    (pause * 2).min(Duration::from_millis(20))
}

//! Unix sockets, and who is at their other end.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, Metadata};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{Instant, sleep, timeout};

use super::{
    BoxRead, BoxWrite, LocalPeer, NO_ROOM, ROOM_WAIT, fail, longer, no_room, somebody_listens,
};

/// The longest path a socket gets directly. The system takes 107 bytes, macOS 103, and one more is
/// needed while the socket is made.
const MAX_PATH: usize = 100;
/// How long one connect may take, which the system answers at once.
const ANSWER: Duration = Duration::from_millis(500);

pub(super) struct Listener {
    pub(super) socket: UnixListener,
}

impl Listener {
    /// Opens the socket of `place`, which [`private_place`] gave, and whose lock the caller holds.
    /// Also gives what lies on the disk for it.
    pub(super) fn bind(place: &Path) -> io::Result<(Listener, Vec<PathBuf>)> {
        let address = address(place);
        if address != place {
            private_folder(&folder_of(&address)?, false)?;
        }
        match fs::symlink_metadata(&address) {
            Ok(old) if !old.file_type().is_socket() => {
                return Err(fail(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} is in the way of a socket and is not one: move it away",
                        address.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // Under another name first and then moved over what is there, so that there is no moment in
        // which nothing lies at the address.
        let mut fresh = OsString::from(&address);
        fresh.push("~");
        let fresh = PathBuf::from(fresh);
        match fs::remove_file(&fresh) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let socket = UnixListener::bind(&fresh)?;
        let placed = fs::set_permissions(&fresh, fs::Permissions::from_mode(0o600))
            .and_then(|()| fs::rename(&fresh, &address));
        if let Err(error) = placed {
            let _ = fs::remove_file(&fresh);
            return Err(error);
        }
        Ok((Listener { socket }, vec![address]))
    }

    pub(super) async fn accept(&self) -> io::Result<(Stream, LocalPeer)> {
        loop {
            let stream = match self.socket.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => match error.raw_os_error() {
                    // It left before its turn came.
                    Some(libc::ECONNABORTED | libc::EINTR) => continue,
                    // It waits in the queue until there is room again.
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM) => {
                        sleep(NO_ROOM).await;
                        continue;
                    }
                    _ => return Err(error),
                },
            };
            if account(&stream).is_ok_and(|uid| uid == our_uid()) {
                // macOS has no number any more for one that is gone already, whose last words still
                // wait here.
                let pid = stream.peer_cred().ok().and_then(|peer| peer.pid());
                let peer = LocalPeer {
                    pid: pid.and_then(|pid| u32::try_from(pid).ok()),
                    elevated: false,
                };
                return Ok((Stream::new(stream), peer));
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Drop for Listener {
    /// A program that is being started has a copy of every socket until it runs, and whoever
    /// connected to that one would wait for nobody. macOS has no way to end the copies.
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: takes numbers only, and the socket is open until this returns.
        unsafe { libc::shutdown(self.socket.as_raw_fd(), libc::SHUT_RDWR) };
    }
}

pub(super) struct Stream {
    socket: Arc<UnixStream>,
}

impl Stream {
    pub(super) async fn connect(place: &Path) -> io::Result<Stream> {
        let place = real_place(place)?;
        let address = address(&place);
        if address != place {
            // Everybody may make a folder there, so one of somebody else says who made this one.
            let folder = folder_of(&address)?;
            owned(&folder, &fs::symlink_metadata(&folder)?)?;
        }
        let until = Instant::now() + ROOM_WAIT;
        let mut pause = Duration::from_millis(1);
        let socket = loop {
            let error = match timeout(ANSWER, UnixStream::connect(&address)).await {
                Ok(Ok(socket)) => break socket,
                Ok(Err(error)) => error,
                // With macOS a listener that closes at this very moment now and then leaves a
                // connection to nobody, which never gets ready and never ends.
                Err(_) => io::ErrorKind::ConnectionRefused.into(),
            };
            // Linux says so when the queue of the listener is full. macOS refuses then, as it does
            // when nobody listens.
            let full = error.kind() == io::ErrorKind::WouldBlock
                || (cfg!(target_vendor = "apple")
                    && error.kind() == io::ErrorKind::ConnectionRefused
                    && somebody_listens(&place));
            if !full {
                return Err(error);
            }
            if Instant::now() >= until {
                return Err(no_room(&place));
            }
            sleep(pause).await;
            pause = longer(pause);
        };
        // On macOS this fails if it has closed the connection already. Nothing was said yet, so it
        // counts as one that does not listen any more.
        if socket.peer_cred()?.uid() == our_uid() {
            Ok(Stream::new(socket))
        } else {
            Err(foreign(&address))
        }
    }

    fn new(socket: UnixStream) -> Stream {
        Stream {
            socket: Arc::new(socket),
        }
    }

    pub(super) fn split(self) -> (BoxRead, BoxWrite) {
        let reader = Reader(Arc::clone(&self.socket));
        (Box::new(reader), Box::new(Writer(self.socket)))
    }

    /// Does not keep the connection open.
    pub(super) fn other_end(&self) -> OtherEnd {
        OtherEnd(Arc::downgrade(&self.socket))
    }
}

pub(super) struct OtherEnd(Weak<UnixStream>);

impl OtherEnd {
    #[allow(unsafe_code)]
    pub(super) fn is_gone(&self) -> bool {
        let Some(socket) = self.0.upgrade() else {
            return true;
        };
        // Linux tells an end that is behind unread bytes only when it is asked for.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let ended = libc::POLLRDHUP;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let ended = 0;
        let mut look = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN | ended,
            revents: 0,
        };
        // SAFETY: one structure, which lives until the call returns, as does the socket in it. It
        // does not wait.
        let found = unsafe { libc::poll(&raw mut look, 1, 0) };
        found > 0 && look.revents & (libc::POLLHUP | libc::POLLERR | ended) != 0
    }
}

// Not the halves of tokio: its writer ends its direction when it is dropped, and the other side takes
// an end of what it reads for a program that is gone.
struct Reader(Arc<UnixStream>);
struct Writer(Arc<UnixStream>);

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            ready!(self.0.poll_read_ready(cx))?;
            match self.0.try_read_buf(into) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                done => return Poll::Ready(done.map(drop)),
            }
        }
    }
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.0.poll_write_ready(cx))?;
            match self.0.try_write(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                done => return Poll::Ready(done),
            }
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        parts: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.0.poll_write_ready(cx))?;
            match self.0.try_write_vectored(parts) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                done => return Poll::Ready(done),
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        // What was written is the system's already.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// `place` with its directory made, if there was none, and private.
pub(super) fn private_place(place: &Path) -> io::Result<PathBuf> {
    private_folder(&folder_of(place)?, true)?;
    real_place(place)
}

/// `place` without links on the way to it, so that both sides come to the same address whichever way
/// each of them went.
fn real_place(place: &Path) -> io::Result<PathBuf> {
    let name = place.file_name().ok_or_else(|| {
        fail(
            io::ErrorKind::InvalidInput,
            format!("{} names no file", place.display()),
        )
    })?;
    Ok(fs::canonicalize(folder_of(place)?)?.join(name))
}

fn folder_of(place: &Path) -> io::Result<PathBuf> {
    match place.parent() {
        Some(folder) if folder.as_os_str().is_empty() => Ok(PathBuf::from(".")),
        Some(folder) => Ok(folder.to_owned()),
        None => Err(io::ErrorKind::InvalidInput.into()),
    }
}

/// The folder in which every account may make one of its own.
#[cfg(not(test))]
fn shared_folder() -> PathBuf {
    PathBuf::from("/tmp")
}

#[cfg(test)]
thread_local! {
    /// What a test has in its place, for the thread it runs in.
    pub(super) static SHARED: std::cell::RefCell<PathBuf> = PathBuf::from("/tmp").into();
}

#[cfg(test)]
fn shared_folder() -> PathBuf {
    SHARED.with_borrow(PathBuf::clone)
}

/// Where the socket of `place` lies: there, or in `/tmp` under a name made from it if it is too long.
fn address(place: &Path) -> PathBuf {
    let bytes = place.as_os_str().as_bytes();
    if bytes.len() <= MAX_PATH {
        return place.to_owned();
    }
    let hash = blake3::hash(bytes).to_hex();
    shared_folder()
        .join(format!("legion-{}", our_uid()))
        .join(format!("{}.sock", &hash[..16]))
}

/// Makes `folder` if it is missing, and closes it to everybody else if it is ours. With `linked` a
/// link to a folder counts as one.
fn private_folder(folder: &Path, linked: bool) -> io::Result<()> {
    match DirBuilder::new()
        .recursive(linked)
        .mode(0o700)
        .create(folder)
    {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let facts = if linked {
        fs::metadata(folder)?
    } else {
        fs::symlink_metadata(folder)?
    };
    owned(folder, &facts)?;
    // A folder in which everybody may make files belongs to all, also where root asks.
    if facts.mode() & 0o1000 != 0 {
        return Err(fail(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is shared by all accounts, and a socket needs a folder of its own",
                folder.display()
            ),
        ));
    }
    if facts.mode() & 0o077 != 0 {
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Fails unless this is a folder of this account.
fn owned(folder: &Path, facts: &Metadata) -> io::Result<()> {
    if !facts.is_dir() {
        Err(fail(
            io::ErrorKind::NotADirectory,
            format!("{} is not a folder: move it away", folder.display()),
        ))
    } else if facts.uid() != our_uid() {
        Err(foreign(folder))
    } else {
        Ok(())
    }
}

fn foreign(what: &Path) -> io::Error {
    fail(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} belongs to another account, so nothing is sent to it",
            what.display()
        ),
    )
}

fn our_uid() -> u32 {
    nix::unistd::Uid::effective().as_raw()
}

/// The account of the program that connected, which is known also if it is gone by now.
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
fn account(socket: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the socket is open, and both places are valid for a number.
    let done = unsafe { libc::getpeereid(socket.as_raw_fd(), &raw mut uid, &raw mut gid) };
    if done == 0 {
        Ok(uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_vendor = "apple"))]
fn account(socket: &UnixStream) -> io::Result<u32> {
    socket.peer_cred().map(|peer| peer.uid())
}

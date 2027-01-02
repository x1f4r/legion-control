//! Named pipes that only this account can open, and who is at their other end.

use std::ffi::c_void;
use std::fs::File;
use std::future::{Future, poll_fn};
use std::io::{self, Write as _};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle, FromRawHandle as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};
use windows::Wdk::Storage::FileSystem::{
    FILE_PIPE_CONNECTED_STATE, FILE_PIPE_LOCAL_INFORMATION, FilePipeLocalInformation,
    NtQueryInformationFile,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
    ERROR_SHARING_VIOLATION, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf,
    SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
    TokenElevation, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, SECURITY_IDENTIFICATION,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::Win32::System::Pipes::{GetNamedPipeClientProcessId, ImpersonateNamedPipeClient};
use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
use windows::core::{PCWSTR, PWSTR};

use super::{
    BoxRead, BoxWrite, LocalPeer, NO_ROOM, ROOM_WAIT, fail, longer, no_room, nobody_listens,
};
use crate::atomic::replace_file;

/// What the name of a pipe starts with.
const PREFIX: &str = r"\\.\pipe\";
/// What the random names of ours start with. Nobody is led to such a pipe from another machine.
const OURS: &str = "legion-";
/// How many pipes wait for a client at any time. Another program may not try again if the one that
/// waited was just taken.
const WAITING: usize = 4;
/// How long a client of a pipe with a chosen name may be silent before it is handed out unseen.
const SILENT: Duration = Duration::from_millis(250);
/// The most that is written at once, because it is copied for the system.
const ONE_WRITE: usize = 256 * 1024;
/// The room for the first bytes of a client.
const FIRST: usize = 4 * 1024;
/// The longest name of a pipe, which Windows limits to 256 with what stands before it.
const LONGEST: usize = 200;
/// The most bytes of an account id.
const SID: usize = 68;

/// A name, and the account its pipes belong to.
struct Name {
    pipe: String,
    sid: String,
}

impl Name {
    fn new(name: &str) -> io::Result<Name> {
        Ok(Name {
            pipe: format!("{PREFIX}{name}"),
            sid: our_sid()?,
        })
    }

    /// One more pipe with this name. The first of them fails if the name is taken.
    #[allow(unsafe_code)]
    fn pipe(&self, first: bool) -> io::Result<NamedPipeServer> {
        let descriptor = Descriptor::new(&private(&self.sid))?;
        let mut attributes = descriptor.attributes();
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(true);
        // SAFETY: `attributes` and the descriptor it points to live until the call returns.
        let pipe = unsafe {
            options.create_with_security_attributes_raw(
                &self.pipe,
                (&raw mut attributes).cast::<c_void>(),
            )
        }?;
        // A further one joins whatever has the name, which is ours as long as one of ours exists.
        if !first && owner(&pipe)? != self.sid {
            return Err(foreign(&self.pipe));
        }
        Ok(pipe)
    }
}

/// A pipe that waits for its client.
type Waiting = Pin<Box<dyn Future<Output = NamedPipeServer> + Send>>;

/// Waits for a client on this pipe, or on a new one if that fails.
fn wait_for_client(name: &Arc<Name>, mut pipe: io::Result<NamedPipeServer>) -> Waiting {
    let name = Arc::clone(name);
    Box::pin(async move {
        loop {
            if let Ok(pipe) = pipe
                && pipe.connect().await.is_ok()
            {
                return pipe;
            }
            sleep(NO_ROOM).await;
            pipe = name.pipe(false);
        }
    })
}

/// Somebody who connected and was looked at, or nobody if he is not to be let in.
type Guest = Option<(Stream, LocalPeer)>;

struct State {
    waiting: Vec<Waiting>,
    /// Those who connected and have said nothing yet.
    arriving: JoinSet<Guest>,
}

enum Event {
    /// The pipe with this number has a client.
    Connected(usize, NamedPipeServer),
    Looked(Guest),
}

pub(super) struct Listener {
    name: Arc<Name>,
    state: Mutex<State>,
    /// How long a client may be silent, if not for ever.
    silent: Option<Duration>,
}

impl Listener {
    /// Opens a pipe with a random name and writes that name to `place`, which [`private_place`] gave,
    /// and whose lock the caller holds. Also gives what lies on the disk for it.
    pub(super) fn bind(place: &Path) -> io::Result<(Listener, Vec<PathBuf>)> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let digits: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let name = format!("{OURS}{digits}");
        let listener = Listener::open(&name, None)?;
        // Only now, so that whoever reads the name finds the pipe.
        write_name(place, &name, &listener.name.sid)?;
        Ok((listener, vec![place.to_owned()]))
    }

    pub(super) fn bind_pipe(name: &str) -> io::Result<Listener> {
        if name.is_empty() || name.contains(['\\', '\0']) || name.encode_utf16().count() > LONGEST {
            return Err(fail(
                io::ErrorKind::InvalidInput,
                format!(
                    "the name of a pipe has 1 to {LONGEST} characters and no backslash, and {name:?} does not"
                ),
            ));
        }
        Listener::open(name, Some(SILENT))
    }

    fn open(name: &str, silent: Option<Duration>) -> io::Result<Listener> {
        let name = Arc::new(Name::new(name)?);
        let first = name.pipe(true).map_err(|error| {
            if is(&error, ERROR_ACCESS_DENIED) || is(&error, ERROR_PIPE_BUSY) {
                fail(
                    io::ErrorKind::AddrInUse,
                    format!("another program already has the pipe {}", name.pipe),
                )
            } else {
                error
            }
        })?;
        let mut waiting = vec![wait_for_client(&name, Ok(first))];
        for _ in 1..WAITING {
            waiting.push(wait_for_client(&name, name.pipe(false)));
        }
        Ok(Listener {
            name,
            state: Mutex::new(State {
                waiting,
                arriving: JoinSet::new(),
            }),
            silent,
        })
    }

    pub(super) async fn accept(&self) -> io::Result<(Stream, LocalPeer)> {
        let mut state = self.state.lock().await;
        loop {
            match poll_fn(|cx| state.poll(cx)).await {
                Event::Connected(number, pipe) => {
                    // The next one is there before this client is handed on, so a pipe of ours keeps
                    // the name whatever becomes of the client.
                    state.waiting[number] = wait_for_client(&self.name, self.name.pipe(false));
                    state
                        .arriving
                        .spawn(look_at(pipe, Arc::clone(&self.name), self.silent));
                }
                Event::Looked(Some(guest)) => return Ok(guest),
                Event::Looked(None) => {}
            }
        }
    }
}

impl State {
    /// What happens next. Nothing is lost if nobody waits for it any more.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Event> {
        for (number, waiting) in self.waiting.iter_mut().enumerate() {
            if let Poll::Ready(pipe) = waiting.as_mut().poll(cx) {
                return Poll::Ready(Event::Connected(number, pipe));
            }
        }
        match self.arriving.poll_join_next(cx) {
            Poll::Ready(Some(guest)) => Poll::Ready(Event::Looked(guest.unwrap_or(None))),
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }
}

/// Waits for the first bytes of a client and looks who sent them.
async fn look_at(pipe: NamedPipeServer, name: Arc<Name>, silent: Option<Duration>) -> Guest {
    let first = match silent {
        None => first_bytes(&pipe).await?,
        Some(silent) => match timeout(silent, first_bytes(&pipe)).await {
            Ok(first) => first?,
            // Most likely the other side is to speak first.
            Err(_) => Vec::new(),
        },
    };
    let pid = client_pid(&pipe);
    let (elevated, unseen) = if first.is_empty() {
        (false, Some(name))
    } else {
        let caller = who_wrote(&pipe).ok()?;
        if caller.sid != name.sid {
            return None;
        }
        (caller.elevated, None)
    };
    let stream = Stream::new(Pipe::Server(pipe), first, unseen);
    Some((stream, LocalPeer { pid, elevated }))
}

/// `None` if the client left.
async fn first_bytes(pipe: &NamedPipeServer) -> Option<Vec<u8>> {
    let mut first = Vec::with_capacity(FIRST);
    loop {
        pipe.readable().await.ok()?;
        match pipe.try_read_buf(&mut first) {
            Ok(0) => return None,
            Ok(_) => return Some(first),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => return None,
        }
    }
}

enum Pipe {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

/// Calls the same method on either end of a pipe.
macro_rules! either {
    ($pipe:expr, $end:ident => $call:expr) => {
        match $pipe {
            Pipe::Server($end) => $call,
            Pipe::Client($end) => $call,
        }
    };
}

impl Pipe {
    /// Hands bytes to the system. The pipe counts as writable again once all of them are in it.
    fn start_write(&self, bytes: &[u8]) -> io::Result<usize> {
        let mut taken = None;
        // tokio takes a pipe for writable until a write has to wait, also while one is under way. So
        // it is told that this one had to. If it is done by now, tokio has heard that meanwhile, and
        // does not take the word of something older.
        let refused = either!(self, end => end.try_io(Interest::WRITABLE, || {
            taken = Some(end.try_write(bytes)?);
            Err::<usize, _>(io::ErrorKind::WouldBlock.into())
        }));
        taken.map_or(refused, Ok)
    }
}

pub(super) struct Stream {
    shared: Arc<Shared>,
    /// What was read before the client was handed out.
    first: Vec<u8>,
    /// Set for a client that had said nothing when it was handed out.
    unseen: Option<Arc<Name>>,
}

impl Stream {
    fn new(pipe: Pipe, first: Vec<u8>, unseen: Option<Arc<Name>>) -> Stream {
        let shared = Shared {
            pipe,
            refused: AtomicBool::new(false),
        };
        Stream {
            shared: Arc::new(shared),
            first,
            unseen,
        }
    }

    pub(super) async fn connect(place: &Path) -> io::Result<Stream> {
        let name = read_name(place).await?;
        let mut options = ClientOptions::new();
        // The server learns who this is and cannot act as him.
        options.security_qos_flags(SECURITY_IDENTIFICATION.0);
        let until = Instant::now() + ROOM_WAIT;
        let mut pause = Duration::from_millis(1);
        let pipe = loop {
            match options.open(&name) {
                Ok(pipe) => break pipe,
                // Every pipe has a client, and the next one is being made.
                Err(error) if is(&error, ERROR_PIPE_BUSY) => {
                    if Instant::now() >= until {
                        return Err(no_room(place));
                    }
                }
                // The file is there and the pipe is not: its owner died, or is starting again.
                Err(error) if is(&error, ERROR_FILE_NOT_FOUND) => {
                    return Err(nobody_listens(place));
                }
                Err(error) => return Err(error),
            }
            sleep(pause).await;
            pause = longer(pause);
        };
        // Another program may have taken the name after ours had died.
        if owner(&pipe)? != our_sid()? {
            return Err(foreign(&name));
        }
        Ok(Stream::new(Pipe::Client(pipe), Vec::new(), None))
    }

    pub(super) fn split(self) -> (BoxRead, BoxWrite) {
        (
            Box::new(Reader {
                shared: Arc::clone(&self.shared),
                first: io::Cursor::new(self.first),
                unseen: self.unseen,
            }),
            Box::new(Writer {
                shared: self.shared,
            }),
        )
    }

    /// Does not keep the connection open.
    pub(super) fn other_end(&self) -> OtherEnd {
        OtherEnd(Arc::downgrade(&self.shared))
    }
}

pub(super) struct OtherEnd(Weak<Shared>);

impl OtherEnd {
    pub(super) fn is_gone(&self) -> bool {
        self.0
            .upgrade()
            .is_none_or(|shared| either!(&shared.pipe, end => is_closing(end)))
    }
}

/// What the halves of a stream have in common.
struct Shared {
    pipe: Pipe,
    /// The client turned out to be somebody else.
    refused: AtomicBool,
}

impl Shared {
    fn check(&self) -> io::Result<()> {
        if self.refused.load(Ordering::Acquire) {
            Err(io::ErrorKind::PermissionDenied.into())
        } else {
            Ok(())
        }
    }
}

struct Reader {
    shared: Arc<Shared>,
    first: io::Cursor<Vec<u8>>,
    unseen: Option<Arc<Name>>,
}

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        this.shared.check()?;
        let start = usize::try_from(this.first.position()).unwrap_or(usize::MAX);
        if let Some(left) = this
            .first
            .get_ref()
            .get(start..)
            .filter(|left| !left.is_empty())
        {
            let count = left.len().min(into.remaining());
            into.put_slice(&left[..count]);
            this.first.set_position((start + count) as u64);
            return Poll::Ready(Ok(()));
        }
        let pipe = &this.shared.pipe;
        loop {
            ready!(either!(pipe, end => end.poll_read_ready(cx)))?;
            let before = into.filled().len();
            match either!(pipe, end => end.try_read_buf(into)) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) => return Poll::Ready(Err(error)),
            }
            if let Pipe::Server(server) = pipe
                && into.filled().len() > before
                && let Some(name) = this.unseen.take()
                && !who_wrote(server).is_ok_and(|caller| caller.sid == name.sid)
            {
                into.set_filled(before);
                this.shared.refused.store(true, Ordering::Release);
                return Poll::Ready(this.shared.check());
            }
            return Poll::Ready(Ok(()));
        }
    }
}

struct Writer {
    shared: Arc<Shared>,
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.shared.check()?;
        // The other side would take an empty write for the end.
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let bytes = &bytes[..bytes.len().min(ONE_WRITE)];
        let pipe = &self.shared.pipe;
        loop {
            ready!(either!(pipe, end => end.poll_write_ready(cx)))?;
            match pipe.start_write(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                done => return Poll::Ready(done),
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        either!(&self.shared.pipe, end => end.poll_write_ready(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// `place` with its directory made, if there was none. What lies in the profile of an account is
/// private to it already, and the pipe behind the name checks for itself.
pub(super) fn private_place(place: &Path) -> io::Result<PathBuf> {
    if let Some(folder) = place
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        std::fs::create_dir_all(folder)?;
    }
    Ok(place.to_owned())
}

/// Writes the name of a pipe to `place`, in one step and for this account alone.
#[allow(unsafe_code)]
fn write_name(place: &Path, name: &str, sid: &str) -> io::Result<()> {
    let mut fresh = place.as_os_str().to_owned();
    fresh.push("~");
    let fresh = PathBuf::from(fresh);
    // One that was left there would keep the rights it has.
    match std::fs::remove_file(&fresh) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let descriptor = Descriptor::new(&private(sid))?;
    let attributes = descriptor.attributes();
    let path: Vec<u16> = fresh.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the path ends with a zero, and it, `attributes` and the descriptor live until the call
    // returns. The handle that comes back belongs to nobody else.
    let mut file = unsafe {
        let handle = CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            Some(&raw const attributes),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )?;
        File::from_raw_handle(handle.0)
    };
    file.write_all(name.as_bytes())?;
    drop(file);
    replace_file(&fresh, place).map_err(io::Error::other)
}

/// The full name of the pipe that the file at `place` holds.
async fn read_name(place: &Path) -> io::Result<String> {
    let until = Instant::now() + Duration::from_millis(250);
    let text = loop {
        match std::fs::read_to_string(place) {
            Ok(text) => break text,
            // It is being replaced right now.
            Err(error)
                if (is(&error, ERROR_SHARING_VIOLATION) || is(&error, ERROR_ACCESS_DENIED))
                    && Instant::now() < until => {}
            Err(error) => return Err(error),
        }
        sleep(Duration::from_millis(5)).await;
    };
    let digits = text.strip_prefix(OURS).unwrap_or_default();
    if digits.len() == 32 && digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
        Ok(format!("{PREFIX}{text}"))
    } else {
        Err(fail(
            io::ErrorKind::InvalidData,
            format!("{} does not hold the name of a socket", place.display()),
        ))
    }
}

fn is(error: &io::Error, code: WIN32_ERROR) -> bool {
    error.raw_os_error().and_then(|raw| u32::try_from(raw).ok()) == Some(code.0)
}

fn foreign(name: &str) -> io::Error {
    fail(
        io::ErrorKind::PermissionDenied,
        format!("the pipe {name} belongs to another account, so nothing is sent to it"),
    )
}

fn our_sid() -> io::Result<String> {
    crate::user::current_windows_sid()
        .ok_or_else(|| io::Error::other("Windows does not say which account this program runs as"))
}

/// Who sent something through a pipe.
struct Caller {
    sid: String,
    elevated: bool,
}

/// Who sent what was last read from this pipe.
///
/// Acting as somebody belongs to the thread. So this is one piece without an `await`, during which
/// nothing else can run on it.
#[allow(unsafe_code)]
fn who_wrote(pipe: &NamedPipeServer) -> io::Result<Caller> {
    let mut token = Owned(HANDLE::default());
    // SAFETY: the handle is the one of `pipe`, which outlives the call.
    unsafe { ImpersonateNamedPipeClient(HANDLE(pipe.as_raw_handle())) }?;
    // SAFETY: the handle of the current thread needs no closing, and `token` is a valid place for
    // the new one. It is opened with the rights of this program (`OpenAsSelf`), since the client let
    // itself only be identified, and with that nothing can be opened.
    let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token.0) };
    // SAFETY: takes nothing.
    if unsafe { RevertToSelf() }.is_err() {
        // This thread would go on as somebody else, and everything on it.
        std::process::abort();
    }
    opened?;
    let user = token_part::<TOKEN_USER>(&token, TokenUser, SID)?;
    let elevation = token_part::<TOKEN_ELEVATION>(&token, TokenElevation, 0)?;
    // SAFETY: the system wrote one structure of this type at the start of each, and the id that the
    // first one points to lies behind it.
    unsafe {
        Ok(Caller {
            sid: sid_text((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid)?,
            elevated: (*elevation.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated != 0,
        })
    }
}

/// One part of what a token says, in a buffer that starts with a `T` and is aligned for it. `behind`
/// is the room for what follows it: for a part without any, Windows takes only the exact size.
#[allow(unsafe_code)]
fn token_part<T>(
    token: &Owned,
    part: TOKEN_INFORMATION_CLASS,
    behind: usize,
) -> io::Result<Vec<u64>> {
    let size = size_of::<T>() + behind;
    let mut out = vec![0u64; size.div_ceil(8)];
    let mut used = 0;
    // SAFETY: `out` has at least the size that is given and lives until the call returns.
    unsafe {
        GetTokenInformation(
            token.0,
            part,
            Some(out.as_mut_ptr().cast()),
            size as u32,
            &mut used,
        )
    }?;
    if (used as usize) < size_of::<T>() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(out)
}

/// The account that a pipe belongs to.
#[allow(unsafe_code)]
fn owner(pipe: &impl AsRawHandle) -> io::Result<String> {
    let (mut owner, mut descriptor) = (PSID::default(), PSECURITY_DESCRIPTOR::default());
    // SAFETY: the handle outlives the call, and both places are valid for what is written there.
    unsafe {
        GetSecurityInfo(
            HANDLE(pipe.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    }
    .ok()?;
    // Holds what `owner` points to.
    let _descriptor = Descriptor(descriptor);
    sid_text(owner)
}

/// An account id as text. `sid` must point to one, or to nothing.
#[allow(unsafe_code)]
fn sid_text(sid: PSID) -> io::Result<String> {
    if sid.is_invalid() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut text = PWSTR::null();
    // SAFETY: every caller gives the id out of a structure that the system has just written and that
    // is still there. What comes back ends with a zero and is freed once, after it was copied.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
        let copy = String::from_utf16_lossy(text.as_wide());
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(copy)
    }
}

/// Whether the other end of a pipe is closed, also if something it wrote is still unread.
#[allow(unsafe_code)]
fn is_closing(pipe: &impl AsRawHandle) -> bool {
    let mut state = FILE_PIPE_LOCAL_INFORMATION::default();
    let mut outcome = IO_STATUS_BLOCK::default();
    // SAFETY: the handle outlives the call, and both places are valid for what is written there, the
    // first with the size that is given. This question is answered at once.
    let status = unsafe {
        NtQueryInformationFile(
            HANDLE(pipe.as_raw_handle()),
            &raw mut outcome,
            (&raw mut state).cast(),
            size_of::<FILE_PIPE_LOCAL_INFORMATION>() as u32,
            FilePipeLocalInformation,
        )
    };
    status.is_err() || state.NamedPipeState != FILE_PIPE_CONNECTED_STATE
}

/// The number of the program at the other end, for messages.
#[allow(unsafe_code)]
fn client_pid(pipe: &NamedPipeServer) -> Option<u32> {
    let mut pid = 0;
    // SAFETY: the handle outlives the call, and `pid` is a valid place for a number.
    unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }.ok()?;
    Some(pid)
}

/// A handle that is closed when this is dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: opened by this module and closed only here.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// Owned by the account itself, since an elevated program would make the administrators the owner,
/// and open to nobody else: there is no entry for the system or the administrators either.
fn private(sid: &str) -> String {
    format!("O:{sid}D:P(A;;FA;;;{sid})")
}

/// Who may do what, in memory of the system.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    #[allow(unsafe_code)]
    fn new(text: &str) -> io::Result<Descriptor> {
        let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let mut out = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the text ends with a zero, and `out` is a valid place for a pointer.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(text.as_ptr()),
                SDDL_REVISION_1,
                &mut out,
                None,
            )
        }?;
        Ok(Descriptor(out))
    }

    /// For a call that makes something with these rights. They point to this, which has to live as
    /// long.
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for Descriptor {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: made by the system for this module, and freed only here.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

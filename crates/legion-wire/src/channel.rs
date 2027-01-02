//! The bytes of `legion rpc` and `legion stream` over frames: [`channel`] for the side that asks,
//! [`serve_child`] for the side where the program runs.
//!
//! An end is only clean if an END frame says so. Whatever else happens to the stream is a cut, and
//! after a cut nobody knows whether the request ran, unless the far side said that nothing did.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use legion_proto::{ErrorBody, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::sync::{CancellationToken, DropGuard, PollSender, WaitForCancellationFutureOwned};

use crate::code::{Code, Ended, ended};
use crate::dial::{ResetCode, StreamIo};
use crate::frame::{Frame, FrameReader, FrameWriter, WireError, Zip, tag};
use crate::lines::Gatherer;
use crate::mem::LAST_WAIT;
use crate::{BoxFuture, BoxRead, BoxWrite, clean_json, clean_lines};

pub use crate::lines::has_id;
pub use crate::progress::Progress;

/// When bytes become a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gather {
    /// At each newline, for JSON-RPC: one message is one frame, and a [`tag::MARK`] if it has an
    /// `id`.
    Line,
    /// At 1 MiB, or when the source pauses, for file contents.
    Block,
}

/// How long a source of blocks may pause before what it gave is sent.
const PAUSE: Duration = Duration::from_millis(2);
/// How much is kept of what the far program wrote to its standard error.
const TAIL: usize = 8 * 1024;
/// The largest piece a writer hands over at once, and how many of them may wait.
const PIECE: usize = 256 * 1024;
const PIECES: usize = 4;

/// The body of END.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndMsg {
    /// The exit code of the program.
    pub code: i32,
    /// The signal that ended it, if one did.
    #[serde(default)]
    pub signal: Option<String>,
    /// On a PEERS stream: whether the list that was sent was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub took: Option<bool>,
    /// On a PEERS stream: the revision of the list here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
}

/// The body of FAIL. That of a peer is read with [`FailMsg::read`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FailMsg {
    /// What went wrong.
    pub error: ErrorBody,
    /// Whether any byte of the stream was handed on before. Only a plain `false` allows a request
    /// to be made once more.
    #[serde(default = "yes")]
    pub ran: bool,
}

fn yes() -> bool {
    true
}

impl FailMsg {
    /// Reads the FAIL of a peer, and takes control characters out of every text in it, since a
    /// reason is made to be shown.
    pub fn read(frame: &Frame) -> Result<FailMsg, WireError> {
        if frame.tag != tag::FAIL {
            return Err(WireError::Bad("this frame is no FAIL"));
        }
        let mut fail: Value = frame.parse()?;
        clean_json(&mut fail);
        serde_json::from_value(fail).map_err(|_| WireError::Bad("a FAIL gives no reason"))
    }

    /// What a reset means that says that nothing ran, or `None` for one that does not say it. So a
    /// caller sees the same answer whether the far side could still write a FAIL or not.
    pub fn of_reset(ended: &Ended) -> Option<FailMsg> {
        if !ended.nothing_ran() {
            return None;
        }
        let error = match ended.code {
            Code::Unsupported => ErrorBody::new(
                ErrorCode::Unsupported,
                "The legion on the other machine does not know this kind of stream.",
            )
            .with_hint("Update legion there with `legion meta.update`."),
            Code::NotAdmitted => ErrorBody::new(
                ErrorCode::Denied,
                "The other machine does not let this machine in.",
            ),
            Code::Restart => ErrorBody::new(
                ErrorCode::Busy,
                "Legion on the other machine is restarting. Nothing was run.",
            )
            .with_hint("Try again in a moment."),
            _ => ErrorBody::new(
                ErrorCode::Busy,
                "The other machine has no room for another stream. Nothing was run.",
            )
            .with_hint("Try again in a moment."),
        };
        Some(FailMsg { error, ran: false })
    }

    /// The frame that says it.
    pub fn frame(&self) -> Frame {
        Frame::json(tag::FAIL, self)
    }
}

/// How a stream ended.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    /// The program at the far end ended and everything arrived.
    Clean {
        /// Its exit code.
        code: i32,
    },
    /// The far side said why it did not go on.
    Failed(ErrorBody),
    /// The stream broke, for this reason. The request may have run.
    Cut(String),
}

/// What failed, kept so that it can be given more than once.
#[derive(Clone)]
enum Broke {
    Ended(Ended),
    Io(io::ErrorKind, String),
}

impl Broke {
    fn of(error: &WireError) -> Broke {
        match error {
            WireError::End(ended) => Broke::Ended(*ended),
            WireError::Io(error) => match ended(error) {
                Some(ended) => Broke::Ended(*ended),
                None => Broke::Io(error.kind(), error.to_string()),
            },
            other => Broke::Io(io::ErrorKind::InvalidData, other.to_string()),
        }
    }

    fn error(&self) -> io::Error {
        match self {
            Broke::Ended(ended) => (*ended).into(),
            Broke::Io(kind, text) => io::Error::new(*kind, text.clone()),
        }
    }
}

struct Shared {
    /// How the stream ended, once it has.
    end: watch::Sender<Option<End>>,
    kept: Mutex<Kept>,
    reset_with: ResetCode,
    /// Nobody wants the stream any more.
    aborted: CancellationToken,
}

#[derive(Default)]
struct Kept {
    nothing_ran: Option<ErrorBody>,
    stderr: VecDeque<u8>,
    /// The far side said that its data ended, before the stream did.
    eof: bool,
    /// Why the reading half broke, and why the writing half did.
    read: Option<Broke>,
    write: Option<Broke>,
}

impl Shared {
    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Only the first end counts.
    fn finish(&self, end: End) {
        self.end.send_if_modified(|now| {
            let first = now.is_none();
            if first {
                *now = Some(end);
            }
            first
        });
    }
}

/// What the reader, the writer and the [`ChannelEnd`]s have in common. Once the last of them is
/// dropped, nobody can learn anything more from the stream, so it is given up.
struct Handle(Arc<Shared>);

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.aborted.cancel();
    }
}

/// The near end of a stream to a program on another machine: what it says, where to write to it,
/// and how it ended.
///
/// The writer's `shutdown` says that there is no more input, and the stream goes on until the
/// program has ended. Dropping the writer before that is a cut, and the far side ends the program.
/// A write that fails leaves the reader as it is, since the far side may just have refused the
/// request and its reason is still on the way.
///
/// # Panics
///
/// If it is called outside of a Tokio runtime.
pub fn channel(
    io: StreamIo,
    gather: Gather,
    zip: Zip,
) -> (ChannelReader, ChannelWriter, ChannelEnd) {
    let shared = Arc::new(Shared {
        end: watch::Sender::new(None),
        kept: Mutex::default(),
        reset_with: io.reset_with,
        aborted: CancellationToken::new(),
    });
    let (data, ready) = mpsc::channel(1);
    let (pieces, waiting) = mpsc::channel(PIECES);
    let of_lines = matches!(gather, Gather::Line);
    let dropped = CancellationToken::new();
    let taken = CancellationToken::new();
    let gone = Box::pin(taken.clone().cancelled_owned());
    tokio::spawn(read_all(io.recv, data, of_lines, Arc::clone(&shared)));
    tokio::spawn(write_all(
        FrameWriter::new(io.send, zip),
        Gatherer::new(gather),
        Waiting {
            pieces: waiting,
            _taken: taken.drop_guard(),
        },
        dropped.clone(),
        Arc::clone(&shared),
    ));
    let handle = Arc::new(Handle(shared));
    (
        ChannelReader {
            ready,
            now: Bytes::new(),
            handle: Arc::clone(&handle),
        },
        ChannelWriter {
            pieces: PollSender::new(pieces),
            asked: None,
            gone,
            closed: false,
            dropped,
            handle: Arc::clone(&handle),
        },
        ChannelEnd(handle),
    )
}

/// Reads the frames of the far side until the stream ends.
async fn read_all(recv: BoxRead, data: mpsc::Sender<Bytes>, of_lines: bool, shared: Arc<Shared>) {
    let mut data = Some(data);
    let end = tokio::select! {
        biased;
        () = shared.aborted.cancelled() => End::Cut("the stream was given up".to_owned()),
        end = read_frames(recv, &mut data, &shared) => end,
    };
    if of_lines && end == (End::Clean { code: 0 }) {
        shared.kept().nothing_ran.get_or_insert_with(|| {
            ErrorBody::new(
                ErrorCode::Unreachable,
                "The other machine ended the stream before it took this request.",
            )
            .with_hint("Try again.")
        });
    }
    // Before the last sender goes, so that the reader finds it.
    shared.finish(end);
}

async fn read_frames(
    recv: BoxRead,
    data: &mut Option<mpsc::Sender<Bytes>>,
    shared: &Shared,
) -> End {
    let mut frames = FrameReader::new(recv);
    let mut first = true;
    let error = loop {
        let frame = match frames.next().await {
            Ok(Some(frame)) => frame,
            Ok(None) => break WireError::Io(io::ErrorKind::UnexpectedEof.into()),
            Err(error) => break error,
        };
        match frame.tag {
            tag::DATA | tag::MARK => match data {
                // The reader may be gone while the writer still has something to send.
                Some(data) => _ = data.send(frame.body).await,
                None => break WireError::Bad("data came after the end of the data"),
            },
            tag::EOF => {
                shared.kept().eof = true;
                *data = None;
            }
            tag::ERR => {
                let mut kept = shared.kept();
                kept.stderr.extend(frame.body.iter());
                let over = kept.stderr.len().saturating_sub(TAIL);
                kept.stderr.drain(..over);
            }
            tag::END => match frame.parse::<EndMsg>() {
                Ok(end) => return End::Clean { code: end.code },
                Err(error) => break error,
            },
            tag::FAIL => match FailMsg::read(&frame) {
                Ok(fail) => {
                    if first && !fail.ran {
                        shared.kept().nothing_ran = Some(fail.error.clone());
                    }
                    return End::Failed(fail.error);
                }
                Err(error) => break error,
            },
            other => break WireError::Unknown { tag: other },
        }
        first = false;
    };
    let broke = Broke::of(&error);
    if let Broke::Ended(ended) = &broke
        && first
        && let Some(fail) = FailMsg::of_reset(ended)
    {
        shared.kept().nothing_ran = Some(fail.error.clone());
        return End::Failed(fail.error);
    }
    if error.code() == Code::Protocol {
        shared.reset_with.set(Code::Protocol);
    }
    let text = match &error {
        WireError::Io(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            "the other machine stopped in the middle".to_owned()
        }
        other => other.to_string(),
    };
    shared.kept().read = Some(broke);
    End::Cut(text)
}

enum Piece {
    Bytes(Bytes),
    /// Send what waits and say when it is out.
    Flush(oneshot::Sender<()>),
    /// The same, and it was the last.
    Eof(oneshot::Sender<()>),
}

/// What the writer has handed over. Once this is dropped, nothing is taken from it any more.
struct Waiting {
    pieces: mpsc::Receiver<Piece>,
    _taken: DropGuard,
}

/// Sends what the writer hands over until it is shut down or dropped.
async fn write_all(
    mut out: FrameWriter<BoxWrite>,
    gatherer: Gatherer,
    waiting: Waiting,
    dropped: CancellationToken,
    shared: Arc<Shared>,
) {
    let mut end = shared.end.subscribe();
    let wrote = tokio::select! {
        biased;
        // The program has ended and takes nothing more.
        _ = end.wait_for(Option::is_some) => Ok(true),
        () = shared.aborted.cancelled() => return,
        // Heard here and not behind the pieces, which wait while the far side takes nothing.
        () = dropped.cancelled() => return,
        wrote = write_frames(&mut out, gatherer, waiting) => wrote,
    };
    match wrote {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            shared.kept().write = Some(Broke::of(&error));
            return;
        }
    }
    // Our direction stays open until the far side has ended, so that a near program that goes away
    // in between is still told apart from one that waits.
    let clean = tokio::select! {
        biased;
        end = end.wait_for(Option::is_some) => {
            matches!(end.as_deref(), Ok(Some(End::Clean { .. })))
        }
        () = shared.aborted.cancelled() => false,
    };
    if clean {
        // The far side has said its last word, so there is nobody to tell of a failure here.
        let _ = out.finish().await;
    }
}

/// `true` after a shutdown, `false` after a drop.
async fn write_frames(
    out: &mut FrameWriter<BoxWrite>,
    mut gatherer: Gatherer,
    mut waiting: Waiting,
) -> Result<bool, WireError> {
    let pieces = &mut waiting.pieces;
    let mut frames = Vec::new();
    loop {
        let piece = if gatherer.waits() {
            match timeout(PAUSE, pieces.recv()).await {
                Ok(piece) => piece,
                Err(_) => {
                    gatherer.rest(&mut frames);
                    out.send_all(std::mem::take(&mut frames)).await?;
                    continue;
                }
            }
        } else {
            pieces.recv().await
        };
        let asked = match piece {
            None => return Ok(false),
            Some(Piece::Bytes(bytes)) => {
                gatherer.buffer().extend_from_slice(&bytes);
                gatherer.full(&mut frames);
                None
            }
            Some(Piece::Flush(asked)) => {
                gatherer.rest(&mut frames);
                Some((asked, false))
            }
            Some(Piece::Eof(asked)) => {
                gatherer.rest(&mut frames);
                frames.push(Frame::new(tag::EOF, Bytes::new()));
                Some((asked, true))
            }
        };
        if !frames.is_empty() {
            out.send_all(std::mem::take(&mut frames)).await?;
        }
        if let Some((asked, last)) = asked {
            let _ = asked.send(());
            if last {
                return Ok(true);
            }
        }
    }
}

/// What the far program writes to its standard output. It ends only where the far side says so; any
/// other end is an error.
pub struct ChannelReader {
    ready: mpsc::Receiver<Bytes>,
    now: Bytes,
    handle: Arc<Handle>,
}

impl AsyncRead for ChannelReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        while self.now.is_empty() {
            match ready!(self.ready.poll_recv(cx)) {
                Some(part) => self.now = part,
                None => {
                    let shared = &self.handle.0;
                    if shared.kept().eof {
                        return Poll::Ready(Ok(()));
                    }
                    let error = match &*shared.end.borrow() {
                        Some(End::Clean { .. }) => return Poll::Ready(Ok(())),
                        Some(End::Failed(error)) => io::Error::other(error.clone()),
                        Some(End::Cut(text)) => match &shared.kept().read {
                            Some(broke) => broke.error(),
                            None => io::Error::new(io::ErrorKind::ConnectionAborted, text.clone()),
                        },
                        None => io::ErrorKind::UnexpectedEof.into(),
                    };
                    return Poll::Ready(Err(error));
                }
            }
        }
        let count = self.now.len().min(into.remaining());
        into.put_slice(&self.now[..count]);
        self.now.advance(count);
        Poll::Ready(Ok(()))
    }
}

/// What goes to the standard input of the far program. `flush` comes back when everything was given
/// to the connection, `shutdown` when the end of the input was as well.
pub struct ChannelWriter {
    pieces: PollSender<Piece>,
    asked: Option<oneshot::Receiver<()>>,
    /// Done once nobody takes the pieces any more. A piece that is handed over in that moment stays
    /// in the queue, and who waits for the answer to it would wait for ever.
    gone: Pin<Box<WaitForCancellationFutureOwned>>,
    /// The end of the input was handed over.
    closed: bool,
    /// Cancelled when the writer is dropped before that.
    dropped: CancellationToken,
    handle: Arc<Handle>,
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        if !self.closed {
            self.dropped.cancel();
        }
    }
}

impl ChannelWriter {
    fn broken(&self) -> io::Error {
        match &self.handle.0.kept().write {
            Some(broke) => broke.error(),
            // The far program ended, or the stream was given up.
            None => io::ErrorKind::BrokenPipe.into(),
        }
    }

    /// Hands a flush or the end over and waits until it is done.
    fn poll_asked(&mut self, cx: &mut Context<'_>, last: bool) -> Poll<io::Result<()>> {
        if self.asked.is_none() {
            if ready!(self.pieces.poll_reserve(cx)).is_err() {
                return Poll::Ready(Err(self.broken()));
            }
            let (done, asked) = oneshot::channel();
            let piece = if last {
                Piece::Eof(done)
            } else {
                Piece::Flush(done)
            };
            if self.pieces.send_item(piece).is_err() {
                return Poll::Ready(Err(self.broken()));
            }
            self.closed = last;
            self.asked = Some(asked);
        }
        let Some(asked) = &mut self.asked else {
            return Poll::Ready(Ok(()));
        };
        let done = match Pin::new(&mut *asked).poll(cx) {
            Poll::Ready(done) => done.is_ok(),
            Poll::Pending => {
                ready!(self.gone.as_mut().poll(cx));
                // It may have been the last thing that was done.
                asked.try_recv().is_ok()
            }
        };
        self.asked = None;
        Poll::Ready(if done { Ok(()) } else { Err(self.broken()) })
    }
}

impl AsyncWrite for ChannelWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if ready!(self.pieces.poll_reserve(cx)).is_err() {
            return Poll::Ready(Err(self.broken()));
        }
        // The answer to a flush that nobody waits for any more is not the one to the next.
        self.asked = None;
        let count = bytes.len().min(PIECE);
        let piece = Piece::Bytes(Bytes::copy_from_slice(&bytes[..count]));
        if self.pieces.send_item(piece).is_err() {
            return Poll::Ready(Err(self.broken()));
        }
        Poll::Ready(Ok(count))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.closed && self.asked.is_none() {
            return Poll::Ready(Ok(()));
        }
        self.poll_asked(cx, false)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if self.closed && self.asked.is_none() {
                return Poll::Ready(Ok(()));
            }
            // A flush that was dropped half way is waited for first.
            ready!(self.poll_asked(cx, true))?;
        }
    }
}

impl fmt::Debug for ChannelReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelReader").finish_non_exhaustive()
    }
}

impl fmt::Debug for ChannelWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelWriter").finish_non_exhaustive()
    }
}

/// How the stream of a [`channel`] ended, or will.
#[derive(Clone)]
pub struct ChannelEnd(Arc<Handle>);

impl ChannelEnd {
    /// The reason of the far side, if nothing was run: then a request may be made once more, or over
    /// another way.
    ///
    /// Either it said so of the whole stream, or its program ended by itself without an error. Such
    /// a program answers every line that it has read before it goes, so on a channel of lines that
    /// speaks of each request which has no answer yet. It says nothing of those that have one, and
    /// nothing on a channel of blocks.
    pub fn nothing_ran(&self) -> Option<ErrorBody> {
        self.0.0.kept().nothing_ran.clone()
    }

    /// The last 8 KiB the far program wrote to its standard error, without the control characters
    /// in it other than newlines and tabs.
    pub fn stderr_tail(&self) -> String {
        let (front, back) = {
            let kept = self.0.0.kept();
            let (front, back) = kept.stderr.as_slices();
            (front.to_vec(), back.to_vec())
        };
        clean_lines(&String::from_utf8_lossy(&[front, back].concat()))
    }

    /// Waits for the end. What the reader has not taken yet must still be read.
    pub async fn finished(&self) -> End {
        let mut end = self.0.0.end.subscribe();
        match end.wait_for(Option::is_some).await.as_deref() {
            Ok(Some(end)) => end.clone(),
            // The sender lives in `self`, so this cannot be.
            _ => End::Cut("the stream was given up".to_owned()),
        }
    }

    /// Gives the stream up at once because nobody wants it any more. The far side ends the program,
    /// as with a cut, and also whatever outlives one.
    pub fn abort(&self) {
        self.0.0.reset_with.set(Code::Cancelled);
        self.0.0.aborted.cancel();
    }
}

impl fmt::Debug for ChannelEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ChannelEnd")
            .field(&*self.0.0.end.borrow())
            .finish()
    }
}

/// A program whose input and output go over a stream.
pub struct ChildIo {
    /// Its standard input.
    pub stdin: BoxWrite,
    /// Its standard output.
    pub stdout: BoxRead,
    /// Its standard error.
    pub stderr: BoxRead,
    /// Comes with its exit code.
    pub exit: BoxFuture<'static, i32>,
    /// Ends it and everything it started.
    pub stop: Box<dyn FnOnce() + Send>,
}

impl fmt::Debug for ChildIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildIo").finish_non_exhaustive()
    }
}

/// How long output is waited for that something else still holds open after the program has ended.
/// Time in which the near side took nothing does not count.
const LEFTOVER: Duration = Duration::from_secs(5);
/// How long a program may take to end after it was stopped.
const STOPPED: Duration = Duration::from_secs(10);

/// Why the far side ends a stream.
enum Why {
    Exit(i32),
    Gone,
    Broke(String),
}

/// Copies between a stream and a program until the program has ended, and says END.
///
/// If the stream breaks, the program is stopped at once, also while it does not take its input:
/// nobody gets its answer. The same happens when `gone` is cancelled, which means that the peer has
/// lost its right to be here, and then it is told so.
pub async fn serve_child(
    io: StreamIo,
    child: ChildIo,
    zip: Zip,
    gather: Gather,
    progress: Progress,
    gone: CancellationToken,
) -> End {
    let reset_with = io.reset_with;
    let recv = Watched {
        inner: io.recv,
        progress: progress.clone(),
        to_far: true,
    };
    let send = Watched {
        inner: io.send,
        progress,
        to_far: false,
    };
    let mut out = FrameWriter::new(send, zip);
    let mut program = Program {
        stdout: Some(child.stdout),
        stderr: Some(child.stderr),
        exit: child.exit,
        code: None,
    };
    let why = tokio::select! {
        biased;
        () = gone.cancelled() => Why::Gone,
        error = feed_child(FrameReader::new(recv), child.stdin) => {
            if error.code() == Code::Protocol {
                reset_with.set(Code::Protocol);
            }
            Why::Broke(error.to_string())
        }
        // The stream is not read while the program does not take its input.
        ended = io.broken => Why::Broke(WireError::End(ended).to_string()),
        sent = program.send_output(&mut out, Gatherer::new(gather)) => match sent {
            Ok(code) => Why::Exit(code),
            Err(error) => Why::Broke(error.to_string()),
        },
    };
    let end = match why {
        Why::Exit(code) => {
            // Everything was sent, and this only waits until it has arrived.
            let _ = out.finish().await;
            return End::Clean { code };
        }
        Why::Gone => {
            (child.stop)();
            let fail = FailMsg {
                error: ErrorBody::new(
                    ErrorCode::Denied,
                    "The right of this machine to be here ended while the call was running.",
                ),
                ran: true,
            };
            // A peer that reads nothing must not hold this up.
            let _ = timeout(LAST_WAIT, async {
                out.send(fail.frame()).await?;
                out.finish().await
            })
            .await;
            End::Failed(fail.error)
        }
        Why::Broke(text) => {
            (child.stop)();
            End::Cut(text)
        }
    };
    drop(out);
    // A program that cannot write may not notice that it should end.
    let _ = timeout(STOPPED, program.run_dry()).await;
    end
}

/// Gives the program what the near side sends. Comes back only when the stream broke.
async fn feed_child(mut frames: FrameReader<Watched<BoxRead>>, stdin: BoxWrite) -> WireError {
    let mut stdin = Some(stdin);
    let mut ended = false;
    loop {
        let frame = match frames.next().await {
            Ok(Some(frame)) => frame,
            // The near side finishes its direction after our END, or after its own EOF.
            Ok(None) if ended => std::future::pending().await,
            Ok(None) => return WireError::Io(io::ErrorKind::UnexpectedEof.into()),
            Err(error) => return error,
        };
        match frame.tag {
            tag::DATA | tag::MARK if !ended => {
                if let Some(input) = &mut stdin {
                    let wrote = match input.write_all(&frame.body).await {
                        Ok(()) => input.flush().await,
                        failed => failed,
                    };
                    // A program that reads no more may still have something to say.
                    if wrote.is_err() {
                        stdin = None;
                    }
                }
            }
            tag::EOF if !ended => {
                ended = true;
                if let Some(mut input) = stdin.take() {
                    let _ = input.shutdown().await;
                }
            }
            tag::DATA | tag::MARK | tag::EOF => {
                return WireError::Bad("data came after the end of the data");
            }
            other => return WireError::Unknown { tag: other },
        }
    }
}

struct Program {
    stdout: Option<BoxRead>,
    stderr: Option<BoxRead>,
    exit: BoxFuture<'static, i32>,
    code: Option<i32>,
}

/// Something the program did.
enum Did {
    Write(io::Result<usize>),
    Complain(io::Result<usize>),
    Exit(i32),
}

impl Program {
    /// Waits for the next thing it does. May be dropped at any time.
    async fn next(&mut self, out: &mut BytesMut, err: &mut BytesMut) -> Did {
        tokio::select! {
            count = read_some(&mut self.stdout, out) => Did::Write(count),
            count = read_some(&mut self.stderr, err) => Did::Complain(count),
            code = &mut self.exit, if self.code.is_none() => Did::Exit(code),
        }
    }

    /// Sends what it writes, and END once it has ended and everything was sent.
    async fn send_output(
        &mut self,
        out: &mut FrameWriter<Watched<BoxWrite>>,
        mut gatherer: Gatherer,
    ) -> Result<i32, WireError> {
        let mut frames = Vec::new();
        let mut errors = BytesMut::new();
        let mut leftover = Instant::now();
        let code = loop {
            if let Some(code) = self.code
                && self.stdout.is_none()
                && self.stderr.is_none()
            {
                break code;
            }
            let waits = gatherer.waits();
            let did = tokio::select! {
                // What is there is read, however late it is.
                biased;
                did = self.next(gatherer.buffer(), &mut errors) => Some(did),
                () = sleep(PAUSE), if waits => None,
                () = sleep_until(leftover), if self.code.is_some() => {
                    self.stdout = None;
                    self.stderr = None;
                    continue;
                }
            };
            match did {
                None => gatherer.rest(&mut frames),
                Some(Did::Write(Ok(1..))) => gatherer.full(&mut frames),
                // An output that cannot be read has ended as well.
                Some(Did::Write(_)) => self.stdout = None,
                Some(Did::Complain(Ok(1..))) => {
                    frames.push(Frame::new(tag::ERR, errors.split().freeze()));
                }
                Some(Did::Complain(_)) => self.stderr = None,
                Some(Did::Exit(code)) => self.code = Some(code),
            }
            if !frames.is_empty() {
                out.send_all(std::mem::take(&mut frames)).await?;
            }
            // Only now, since nothing is read while the near side takes nothing.
            leftover = Instant::now() + LEFTOVER;
        };
        gatherer.rest(&mut frames);
        frames.push(Frame::json(
            tag::END,
            &EndMsg {
                code,
                ..EndMsg::default()
            },
        ));
        out.send_all(frames).await?;
        Ok(code)
    }

    /// Reads and forgets what it writes until it has ended.
    async fn run_dry(&mut self) {
        let (mut out, mut err) = (BytesMut::new(), BytesMut::new());
        while self.code.is_none() {
            match self.next(&mut out, &mut err).await {
                Did::Write(Ok(1..)) => out.clear(),
                Did::Write(_) => self.stdout = None,
                Did::Complain(Ok(1..)) => err.clear(),
                Did::Complain(_) => self.stderr = None,
                Did::Exit(code) => self.code = Some(code),
            }
        }
    }
}

/// How much is read at once: as much as a pipe holds on most systems.
const READ: usize = 64 * 1024;

/// Appends what comes next. Waits for ever once there is no source any more.
async fn read_some(from: &mut Option<BoxRead>, into: &mut BytesMut) -> io::Result<usize> {
    match from {
        Some(from) => {
            into.reserve(READ);
            // A buffer that grew offers more room than a frame may hold.
            (&mut *from).take(READ as u64).read_buf(into).await
        }
        None => std::future::pending().await,
    }
}

/// Tells a [`Progress`] what passes.
struct Watched<T> {
    inner: T,
    progress: Progress,
    to_far: bool,
}

impl<T: AsyncRead + Unpin> AsyncRead for Watched<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = into.filled().len();
        ready!(Pin::new(&mut self.inner).poll_read(cx, into))?;
        self.progress.feed(self.to_far, &into.filled()[before..]);
        Poll::Ready(Ok(()))
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Watched<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let count = ready!(Pin::new(&mut self.inner).poll_write(cx, bytes))?;
        self.progress.feed(self.to_far, &bytes[..count]);
        Poll::Ready(Ok(count))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(io: StreamIo) -> (ChannelReader, ChannelWriter, ChannelEnd) {
        channel(io, Gather::Line, Zip::Auto)
    }

    #[tokio::test(start_paused = true)]
    async fn a_flush_that_nobody_takes_any_more_is_not_waited_for() {
        for last in [false, true] {
            let (io, _far) = StreamIo::pair(1024);
            let (_reader, mut writer, _end) = near(io);
            // The queue as it is when a piece comes in just after the task has emptied it for the
            // last time: it takes the piece, and nobody looks into it.
            let (pieces, _queue) = mpsc::channel(PIECES);
            let taken = CancellationToken::new();
            writer.pieces = PollSender::new(pieces);
            writer.gone = Box::pin(taken.clone().cancelled_owned());
            let asked = async {
                if last {
                    writer.shutdown().await
                } else {
                    writer.flush().await
                }
            };
            let end = async {
                sleep(Duration::from_secs(1)).await;
                taken.cancel();
            };
            let both = async { tokio::join!(asked, end).0 };
            let answer = timeout(Duration::from_secs(60), both).await;
            let error = answer.expect("it still waits").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe, "last: {last}");
        }
    }

    #[tokio::test]
    async fn a_writer_learns_that_nothing_is_taken_any_more() {
        let (io, far) = StreamIo::pair(1024);
        let (_reader, mut writer, _end) = near(io);
        writer.write_all(b"{}\n").await.unwrap();
        writer.flush().await.unwrap();
        let waits = timeout(Duration::from_millis(50), writer.gone.as_mut()).await;
        assert!(waits.is_err(), "the stream is whole");
        drop(far);
        let gone = timeout(Duration::from_secs(10), writer.gone.as_mut()).await;
        gone.expect("nobody said so");
        assert!(writer.flush().await.is_err());
    }
}

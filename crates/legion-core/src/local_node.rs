//! The node of this machine, as the other programs of the same account reach it: over its local
//! socket.
//!
//! A program sends one OPEN. For a stream to a peer the node answers READY, and from then on the
//! socket is that stream; for a question to the node itself it answers OK. FAIL says why not. A node
//! that starts again is away for a moment, so a socket that is refused is tried again for 3 s, and one
//! that closes before the answer is asked again, twice at most. Nobody who asks for a stream notices
//! a restart that is over by then.

use std::io;
use std::mem;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Wake, Waker, ready};
use std::time::Duration;

use legion_os::ipc::{LocalStream, somebody_listens};
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::frame::{Frame, FrameReader, FrameWriter, WireError, Zip, tag};
use legion_wire::local::{DialFail, LocalOpen, NodeEvent, OpenReq, Ready, SelfOp};
use legion_wire::{
    BoxFuture, BoxRead, BoxWrite, Code, DialError, Dialer, Ended, Kind, MAX_DATA, Opened, PathInfo,
    PeerRef, ResetCode, StreamIo,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::bytes::{Buf, Bytes};

use crate::paths::Paths;

/// How long a node may be away before it counts as one that does not run.
const AWAY: Duration = Duration::from_secs(3);
/// What a node gets beyond the time the caller gives it, before it counts as one that hangs.
const GRACE: Duration = Duration::from_secs(2);
/// How often a node is asked again that closed the socket with the question in hand. What is asked
/// may be what ends it, and then it ends every one that comes after it as well.
const REPEATS: u32 = 2;
/// What a connect may take however little time is left. It takes longer only without room.
const CONNECT: Duration = Duration::from_secs(1);
/// The first pause between two tries, and the longest.
const PAUSE: Duration = Duration::from_millis(10);
const LONGEST_PAUSE: Duration = Duration::from_millis(100);
/// How often somebody who waits for a hint looks for a node where there is none.
const NO_NODE: Duration = Duration::from_secs(1);
/// How many events wait for a program that watches.
const EVENTS: usize = 64;

/// The way to the node of this machine. Cheap to make: nothing is opened before it is asked.
#[derive(Clone, Debug)]
pub struct LocalNode {
    socket: PathBuf,
}

/// The first frame a node sent, and the connection behind it.
struct Answer {
    frame: Frame,
    reader: FrameReader<BoxRead>,
    writer: BoxWrite,
    /// Comes back once the node has closed the connection, however much of it is unread.
    gone: BoxFuture<'static, ()>,
    /// The node was away when it was asked first.
    was_away: bool,
}

/// Why there is no answer.
enum Silent {
    /// No node runs.
    NoNode,
    /// The node was asked and ended before it answered.
    Ended,
    /// It runs and has no room for another connection.
    Busy,
    /// Something else, for a person.
    Other(String),
}

/// What became of one try.
enum Tried {
    Answered(Answer),
    Failed(Silent),
    /// Nobody listens, or not any more.
    Refused,
    /// It closed the socket before it answered.
    Closed,
}

impl LocalNode {
    /// The node that keeps its state in these directories.
    pub fn new(paths: &Paths) -> LocalNode {
        LocalNode {
            socket: paths.state_dir().join("node").join("node.sock"),
        }
    }

    /// Where its socket is.
    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    /// Whether it runs and has its socket open. Asks only the system, so it says nothing about a node
    /// that hangs.
    pub fn is_running(&self) -> bool {
        somebody_listens(&self.socket)
    }

    /// Asks the node itself something.
    ///
    /// Waits for as long as the node takes. One that ends before it answers may have done what it was
    /// asked, so only what does no harm when it is done twice is asked again.
    pub async fn ask(&self, op: &SelfOp) -> Result<Value, ErrorBody> {
        let answer = self.ask_open(op).await?;
        match answer.frame.tag {
            tag::OK if answer.frame.body.is_empty() => Ok(Value::Null),
            tag::OK => answer.frame.parse().map_err(|error| strange(&error)),
            _ => Err(strange(&WireError::Unknown {
                tag: answer.frame.tag,
            })),
        }
    }

    /// What happens around the node from now on, until the receiver is dropped or the node ends.
    ///
    /// The node says OK and then sends each event. Whoever takes them too slowly holds up only his
    /// own socket.
    pub async fn watch(&self) -> Result<mpsc::Receiver<NodeEvent>, ErrorBody> {
        Ok(self.events().await?.0)
    }

    /// As [`watch`](LocalNode::watch), and whether the node was away just now.
    async fn events(&self) -> Result<(mpsc::Receiver<NodeEvent>, bool), ErrorBody> {
        let Answer {
            frame,
            mut reader,
            writer,
            was_away,
            ..
        } = self.ask_open(&SelfOp::Watch).await?;
        let (events, receiver) = mpsc::channel(EVENTS);
        match frame.tag {
            tag::OK => {}
            tag::NOTE => {
                if let Ok(event) = frame.parse() {
                    let _ = events.try_send(event);
                }
            }
            tag => return Err(strange(&WireError::Unknown { tag })),
        }
        tokio::spawn(async move {
            // The node takes a socket that closes for a program that left.
            let _writer = writer;
            loop {
                let frame = tokio::select! {
                    () = events.closed() => return,
                    frame = reader.next() => frame,
                };
                let Ok(Some(frame)) = frame else {
                    return;
                };
                // A newer node may say more than this version knows.
                if frame.tag == tag::NOTE
                    && let Ok(event) = frame.parse()
                    && events.send(event).await.is_err()
                {
                    return;
                }
            }
        });
        Ok((receiver, was_away))
    }

    /// The first answer to a question for the node itself, which is no FAIL.
    async fn ask_open(&self, op: &SelfOp) -> Result<Answer, ErrorBody> {
        let open = LocalOpen::Node(Box::new(op.clone())).frame();
        let answer = self
            .talk(|_| open.clone(), None, may_repeat(op))
            .await
            .map_err(|silent| match silent {
                Silent::NoNode => ErrorBody::new(
                    ErrorCode::Unreachable,
                    "The legion node of this machine is not running.",
                )
                .with_hint("`legion node status` says why, and `legion node install` sets it up."),
                Silent::Ended => ErrorBody::new(
                    ErrorCode::Failed,
                    "The legion node of this machine ended before it answered, so this may be done or not.",
                )
                .with_hint("`legion node status` shows how it is now."),
                Silent::Busy => ErrorBody::new(
                    ErrorCode::Busy,
                    "The legion node of this machine has no room for another program right now.",
                )
                .with_hint("Try again in a moment."),
                Silent::Other(text) => ErrorBody::new(
                    ErrorCode::Failed,
                    format!("The legion node of this machine cannot be asked: {text}"),
                ),
            })?;
        if answer.frame.tag == tag::FAIL {
            let fail: DialFail = answer.frame.parse().map_err(|error| strange(&error))?;
            return Err(fail.error);
        }
        Ok(answer)
    }

    /// Sends an OPEN and waits for the first answer, as long as `wait` if there is such a limit. What
    /// is left of that goes into the OPEN. A node that went away after it was asked is asked again
    /// only with `repeat`, and then not for ever.
    async fn talk(
        &self,
        open: impl Fn(Duration) -> Frame,
        wait: Option<Duration>,
        repeat: bool,
    ) -> Result<Answer, Silent> {
        let started = Instant::now();
        let left = || {
            wait.unwrap_or(Duration::MAX)
                .saturating_sub(started.elapsed())
        };
        let mut closed = 0;
        // Since when nobody listens.
        let mut away = started;
        let mut pause = PAUSE;
        let mut tried_before = false;
        loop {
            match self.try_once(&open, &left).await {
                Tried::Answered(mut answer) => {
                    answer.was_away = tried_before;
                    return Ok(answer);
                }
                Tried::Failed(silent) => return Err(silent),
                Tried::Refused => {}
                Tried::Closed if !repeat || closed == REPEATS => return Err(Silent::Ended),
                // It was there until now, however long it had the question.
                Tried::Closed => {
                    closed += 1;
                    away = Instant::now();
                    pause = PAUSE;
                }
            }
            if away.elapsed() >= AWAY || left().is_zero() {
                return Err(if closed == 0 {
                    Silent::NoNode
                } else {
                    Silent::Ended
                });
            }
            sleep(pause.min(left())).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
            tried_before = true;
        }
    }

    async fn try_once(
        &self,
        open: impl Fn(Duration) -> Frame,
        left: impl Fn() -> Duration,
    ) -> Tried {
        let connect = timeout(left().max(CONNECT), LocalStream::connect(&self.socket));
        let stream = match connect.await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                return match error.kind() {
                    io::ErrorKind::NotFound => Tried::Failed(Silent::NoNode),
                    io::ErrorKind::ConnectionRefused => Tried::Refused,
                    io::ErrorKind::ResourceBusy => Tried::Failed(Silent::Busy),
                    _ => Tried::Failed(Silent::Other(error.to_string())),
                };
            }
            Err(_) => return Tried::Failed(Silent::Busy),
        };
        let gone = Box::pin(stream.gone());
        let (reader, writer) = stream.split();
        let mut writer = FrameWriter::new(writer, Zip::Off);
        match writer.send(open(left())).await {
            Ok(()) => {}
            Err(WireError::Io(_)) => return Tried::Closed,
            Err(error) => return Tried::Failed(Silent::Other(error.to_string())),
        }
        // An answer here may be longer than one from another machine.
        let mut reader = FrameReader::with_limit(reader, MAX_DATA);
        match reader.next().await {
            Ok(Some(frame)) => Tried::Answered(Answer {
                frame,
                reader,
                writer: writer.into_inner(),
                gone,
                was_away: false,
            }),
            Ok(None) | Err(WireError::Io(_)) => Tried::Closed,
            Err(error) => Tried::Failed(Silent::Other(error.to_string())),
        }
    }

    async fn dial(&self, to: &PeerRef, kind: Kind, wait: Duration) -> Result<Opened, DialError> {
        if kind == Kind::Dgram {
            return Err(DialError::Unsupported {
                needs: kind.cap().to_owned(),
            });
        }
        let io = |message: String| DialError::Io { message };
        let open = |left| LocalOpen::Stream(OpenReq::new(to.clone(), kind, left)).frame();
        let answer = timeout(
            wait.saturating_add(GRACE),
            self.talk(open, Some(wait), true),
        )
        .await
        .map_err(|_| io("the legion node of this machine does not answer".to_owned()))?
        .map_err(|silent| match silent {
            Silent::NoNode | Silent::Ended => DialError::NoNode,
            Silent::Busy => DialError::Busy,
            Silent::Other(text) => io(text),
        })?;
        match answer.frame.tag {
            tag::READY => {
                let ready: Ready = answer
                    .frame
                    .parse()
                    .map_err(|error| io(error.to_string()))?;
                let (reader, first) = answer.reader.into_parts();
                Ok(Opened {
                    io: stream(reader, first, answer.writer, answer.gone),
                    facts: Arc::new(ready.facts),
                    binding: [0; 32],
                    datagrams: None,
                })
            }
            tag::FAIL => {
                let fail: DialFail = answer
                    .frame
                    .parse()
                    .map_err(|error| io(error.to_string()))?;
                Err(fail.dial.unwrap_or_else(|| io(fail.error.message)))
            }
            tag => Err(io(WireError::Unknown { tag }.to_string())),
        }
    }
}

impl Dialer for LocalNode {
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        Box::pin(self.dial(to, kind, wait))
    }

    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        Box::pin(async move {
            let link = SelfOp::Link {
                machine: Some(to.machine.clone()),
                system: to.system.clone(),
                dial: false,
            };
            let answer = self.ask(&link).await.ok()?;
            serde_json::from_value(answer.get("path")?.clone()).ok()
        })
    }

    fn hint<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // A node that is there again after it was away can dial, whatever there was before.
            let mut was_away = false;
            loop {
                if let Ok((mut events, just_now)) = self.events().await {
                    if was_away || just_now {
                        return;
                    }
                    while let Some(event) = events.recv().await {
                        let up = event.state.as_deref() == Some("up");
                        if event.network || (up && event.peer.as_deref() == Some(&*to.machine)) {
                            return;
                        }
                    }
                }
                was_away = true;
                sleep(NO_NODE).await;
            }
        })
    }
}

/// Whether the node may be asked this twice, although it may have done it the first time.
fn may_repeat(op: &SelfOp) -> bool {
    match op {
        SelfOp::Status
        | SelfOp::Link { .. }
        | SelfOp::Reload
        | SelfOp::Invite { .. }
        | SelfOp::Uninvite { .. }
        | SelfOp::FwdList
        | SelfOp::Watch
        | SelfOp::NetworkChanged => true,
        // A second forward, an error for one that is gone already, a node that ends twice, and a
        // question that a person has answered.
        SelfOp::FwdAdd(_)
        | SelfOp::FwdRemove { .. }
        | SelfOp::Drain { .. }
        | SelfOp::Permissions { .. } => false,
    }
}

/// The node said something that this version does not understand.
fn strange(error: &WireError) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Failed,
        format!("The answer of the legion node of this machine cannot be read: {error}."),
    )
    .with_hint("It may be another version: `legion node status` shows which one runs.")
}

/// A stream to a peer over the socket, whose node has said READY. `gone` comes back once the node has
/// closed the socket.
///
/// The socket can say less than a stream between machines: it is open or closed, without a code. So
/// its end counts as a cut, for every kind says its end in a frame before. And a sender that is
/// dropped before its time closes all of it, which the node passes on as the end of this program.
fn stream(
    reader: BoxRead,
    first: Bytes,
    writer: BoxWrite,
    gone: BoxFuture<'static, ()>,
) -> StreamIo {
    let waits = Arc::new(Waits::default());
    let shared = Arc::new(Shared(Mutex::new(State {
        reader: Some(reader),
        finished: false,
        broke: None,
        waits: Arc::clone(&waits),
    })));
    StreamIo {
        recv: Box::new(Receiver {
            first,
            wakes: Waker::from(waits),
            shared: Arc::clone(&shared),
        }),
        send: Box::new(Sender {
            writer: Some(writer),
            over: false,
            shared: Arc::clone(&shared),
        }),
        // The node cannot be told a code.
        reset_with: ResetCode::default(),
        broken: Box::pin(Broken { shared, gone }),
    }
}

/// How every stream over the socket breaks.
fn cut() -> Ended {
    Ended::stream(Code::Cut)
}

/// What the halves of a stream have in common.
struct Shared(Mutex<State>);

struct State {
    /// Gone once all was read, or the sender was dropped before its time.
    reader: Option<BoxRead>,
    /// Nothing more comes from here: the shutdown of the sender has begun.
    finished: bool,
    /// The node takes nothing any more, whatever is still to be read.
    broke: Option<Ended>,
    /// Who is waiting. Locked only after the state.
    waits: Arc<Waits>,
}

/// The tasks that wait for the socket, one to read and one for the stream to break.
///
/// The socket wakes both. While a read waits, whoever waits for a break relies on that and does not
/// look himself. Once something happens he has to, for the read may have got some bytes and nobody
/// reads on, or nobody asks for its bytes any more.
#[derive(Default)]
struct Waits(Mutex<Waiting>);

#[derive(Default)]
struct Waiting {
    /// A read waits, so the socket wakes both as soon as anything happens.
    armed: bool,
    reading: Option<Waker>,
    watching: Option<Waker>,
}

impl Waits {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets both look for themselves.
    fn wake_both(&self) {
        let woken = mem::take(&mut *self.lock());
        for waker in [woken.reading, woken.watching].into_iter().flatten() {
            waker.wake();
        }
    }
}

impl Wake for Waits {
    fn wake(self: Arc<Self>) {
        self.wake_both();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wake_both();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    /// The node is gone. What it sent before can still be read.
    fn broke(&mut self) -> Ended {
        let ended = *self.broke.get_or_insert(cut());
        self.waits.wake_both();
        ended
    }

    /// Nothing can be read any more either.
    fn end(&mut self) -> Ended {
        self.reader = None;
        self.broke()
    }
}

/// Waits for the stream to break.
///
/// A node that closed the socket takes nothing more from here, which counts as on any other stream,
/// however much is unread. After a shutdown nothing more was to come from here anyway, and then the
/// node closes the socket also because all is well. Only what is unread says which it is, so then
/// this waits until the reader has all of it.
struct Broken {
    shared: Arc<Shared>,
    gone: BoxFuture<'static, ()>,
}

impl Future for Broken {
    type Output = Ended;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Ended> {
        {
            let state = self.shared.lock();
            if let Some(ended) = state.broke {
                return Poll::Ready(ended);
            }
            let mut waiting = state.waits.lock();
            waiting.watching = Some(cx.waker().clone());
            // While a read waits, the socket says when to look, so there is no need to do it time and
            // again although nothing happens.
            if state.finished || waiting.armed {
                return Poll::Pending;
            }
        }
        ready!(self.gone.as_mut().poll(cx));
        // Another task may have shut the sender down since, and the node closed the socket for that.
        let mut state = self.shared.lock();
        if state.finished && state.broke.is_none() {
            return Poll::Pending;
        }
        Poll::Ready(state.broke())
    }
}

struct Receiver {
    /// What came right behind READY.
    first: Bytes,
    /// What the socket is to wake: everybody in [`Waits`].
    wakes: Waker,
    shared: Arc<Shared>,
}

impl AsyncRead for Receiver {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if into.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if !self.first.is_empty() {
            let count = self.first.len().min(into.remaining());
            into.put_slice(&self.first[..count]);
            self.first.advance(count);
            return Poll::Ready(Ok(()));
        }
        let mut state = self.shared.lock();
        let State { reader, waits, .. } = &mut *state;
        let Some(reader) = reader else {
            return Poll::Ready(Err(cut().into()));
        };
        // Before the read, for the socket may wake them while it still runs.
        let waited = {
            let mut waiting = waits.lock();
            waiting.reading = Some(cx.waker().clone());
            mem::replace(&mut waiting.armed, true)
        };
        let before = into.filled().len();
        let read = Pin::new(reader).poll_read(&mut Context::from_waker(&self.wakes), into);
        if read.is_pending() {
            return Poll::Pending;
        }
        waits.lock().armed = false;
        if waited {
            // Its wake is still to come, and somebody may rely on it.
            waits.wake_both();
        }
        if matches!(read, Poll::Ready(Ok(()))) && into.filled().len() > before {
            Poll::Ready(Ok(()))
        } else {
            Poll::Ready(Err(state.end().into()))
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.reader = None;
        state.waits.wake_both();
    }
}

struct Sender {
    /// Gone after a shutdown.
    writer: Option<BoxWrite>,
    /// It was shut down, or a write failed and the reason may still be on its way to the reader.
    over: bool,
    shared: Arc<Shared>,
}

impl Sender {
    /// What every call gives once the other side is gone.
    fn failed<T>(&mut self, done: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        Poll::Ready(ready!(done).map_err(|_| {
            self.over = true;
            self.shared.lock().broke().into()
        }))
    }
}

impl AsyncWrite for Sender {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let Some(writer) = &mut self.writer else {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        };
        let done = Pin::new(writer).poll_write(cx, bytes);
        self.failed(done)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(writer) = &mut self.writer else {
            return Poll::Ready(Ok(()));
        };
        let done = Pin::new(writer).poll_flush(cx);
        self.failed(done)
    }

    /// Only flushes: the end of a direction is a frame, and the node reads on until the socket is
    /// closed.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // First of all, for the node may close the socket before this task hears that the last bytes
        // are through.
        self.shared.lock().finished = true;
        ready!(self.as_mut().poll_flush(cx))?;
        self.over = true;
        self.writer = None;
        Poll::Ready(Ok(()))
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.writer = None;
        if !self.over {
            self.shared.lock().end();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::future::{pending, poll_fn};
    use std::sync::atomic::{AtomicBool, Ordering};

    use legion_os::ipc::LocalListener;
    use legion_proto::ErrorBody;
    use legion_wire::channel::{ChildIo, End, Gather, Progress, channel, serve_child};
    use legion_wire::local::DrainWhy;
    use legion_wire::{PeerFacts, Via, ended};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    use super::*;

    const SOON: Duration = Duration::from_secs(10);

    struct Home {
        _folder: tempfile::TempDir,
        node: LocalNode,
    }

    fn home() -> Home {
        let folder = tempfile::tempdir().unwrap();
        let node = LocalNode::new(&Paths::under(folder.path()));
        Home {
            _folder: folder,
            node,
        }
    }

    impl Home {
        fn listen(&self) -> LocalListener {
            LocalListener::bind(self.node.socket()).unwrap()
        }

        /// The place of a node that ran here once and does not now.
        fn was_here(&self) {
            drop(self.listen());
        }
    }

    /// The node's side of one connection.
    struct Asked {
        open: LocalOpen,
        reader: FrameReader<BoxRead>,
        writer: BoxWrite,
        gone: BoxFuture<'static, ()>,
    }

    impl Asked {
        /// The next program and what it wants.
        async fn next(listener: &LocalListener) -> Asked {
            let (stream, _) = listener.accept().await.unwrap();
            let gone = Box::pin(stream.gone());
            let (reader, writer) = stream.split();
            let mut reader = FrameReader::new(reader);
            let open = reader.next().await.unwrap().expect("an OPEN");
            Asked {
                open: LocalOpen::read(&open).unwrap(),
                reader,
                writer,
                gone,
            }
        }

        async fn say(&mut self, frame: Frame) {
            let mut writer = FrameWriter::new(&mut self.writer, Zip::Off);
            writer.send(frame).await.unwrap();
        }

        async fn ready(&mut self) {
            let ready = Ready {
                v: 1,
                facts: facts(),
            };
            self.say(Frame::json(tag::READY, &ready)).await;
        }
    }

    fn tower() -> PeerRef {
        PeerRef {
            machine: "tower".to_owned(),
            system: Some("linux".to_owned()),
        }
    }

    fn path() -> PathInfo {
        PathInfo {
            via: Via::Direct,
            remote: "192.0.2.7:47600".to_owned(),
            interface: None,
            rtt_us: 900,
            avoided_open: false,
        }
    }

    fn facts() -> PeerFacts {
        PeerFacts {
            key: None,
            machine: "tower".to_owned(),
            system: Some("linux".to_owned()),
            hello: None,
            account: Some("me".to_owned()),
            tools: "abc".to_owned(),
            caps: vec!["rpc".to_owned()],
            label: None,
            path: path(),
            compress: false,
        }
    }

    async fn soon<T>(work: impl Future<Output = T>) -> T {
        timeout(SOON, work).await.expect("in time")
    }

    async fn dial(home: &Home, wait: Duration) -> Result<Opened, DialError> {
        home.node.open(&tower(), Kind::Rpc, wait).await
    }

    #[tokio::test]
    async fn a_stream_starts_right_behind_the_open() {
        let home = home();
        let listener = home.listen();
        assert!(home.node.is_running());
        let node = async {
            let mut asked = Asked::next(&listener).await;
            let LocalOpen::Stream(open) = &asked.open else {
                panic!("{:?}", asked.open);
            };
            assert_eq!((&open.to, open.kind), (&tower(), Kind::Rpc as u8));
            assert!((1..=5000).contains(&open.wait_ms), "{}", open.wait_ms);
            // READY and the first bytes of the peer in one write, as they may well arrive.
            let mut both = Vec::new();
            let mut writer = FrameWriter::new(&mut both, Zip::Off);
            let ready = Ready {
                v: 1,
                facts: facts(),
            };
            writer.send(Frame::json(tag::READY, &ready)).await.unwrap();
            both.extend(b"first");
            asked.writer.write_all(&both).await.unwrap();
            asked.writer.flush().await.unwrap();
            let (mut reader, early) = asked.reader.into_parts();
            let mut all = early.to_vec();
            while all.len() < 7 {
                all.push(reader.read_u8().await.unwrap());
            }
            assert_eq!(all, b"request");
            asked.writer.write_all(b" second").await.unwrap();
            asked.writer.flush().await.unwrap();
            // Until the program has read it all.
            assert!(reader.read_u8().await.is_err());
        };
        let program = async {
            let opened = dial(&home, Duration::from_secs(5)).await.unwrap();
            assert_eq!(*opened.facts, facts());
            assert!(opened.datagrams.is_none());
            let StreamIo {
                mut recv, mut send, ..
            } = opened.io;
            send.write_all(b"request").await.unwrap();
            send.flush().await.unwrap();
            let mut got = [0; 12];
            recv.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"first second");
        };
        soon(async { tokio::join!(node, program) }).await;
    }

    #[tokio::test]
    async fn every_reason_of_the_node_comes_through() {
        let home = home();
        let listener = home.listen();
        let reasons = [
            DialError::NoNode,
            DialError::NoKey,
            DialError::Unreachable {
                tried: vec!["192.0.2.7:47600".to_owned()],
                waited_ms: 2500,
            },
            DialError::Refused {
                reason: "this key was removed".to_owned(),
            },
            DialError::Busy,
            DialError::Unsupported {
                needs: "pty".to_owned(),
            },
            DialError::Cancelled,
            DialError::Io {
                message: "no socket".to_owned(),
            },
        ];
        for reason in reasons {
            let node = async {
                let mut asked = Asked::next(&listener).await;
                let fail = DialFail::of(reason.clone(), "tower");
                asked.say(Frame::json(tag::FAIL, &fail)).await;
                asked
            };
            let (_asked, opened) =
                soon(async { tokio::join!(node, dial(&home, Duration::from_secs(5))) }).await;
            assert_eq!(opened.unwrap_err(), reason);
        }
        // One without such a reason still says what a person is told.
        let node = async {
            let mut asked = Asked::next(&listener).await;
            let fail = DialFail {
                error: ErrorBody::new(ErrorCode::InvalidArgs, "not like this"),
                ran: false,
                dial: None,
            };
            asked.say(Frame::json(tag::FAIL, &fail)).await;
            asked
        };
        let (_asked, opened) =
            soon(async { tokio::join!(node, dial(&home, Duration::from_secs(5))) }).await;
        let message = "not like this".to_owned();
        assert_eq!(opened.unwrap_err(), DialError::Io { message });
    }

    #[tokio::test]
    async fn without_a_node_nobody_waits() {
        let home = home();
        assert!(!home.node.is_running());
        let started = Instant::now();
        let error = dial(&home, Duration::from_secs(30)).await.unwrap_err();
        assert_eq!(error, DialError::NoNode);
        let error = home.node.ask(&SelfOp::Status).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Unreachable);
        assert!(home.node.watch().await.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_node_that_stays_away_is_given_up_after_three_seconds() {
        let home = home();
        home.was_here();
        let started = Instant::now();
        let error = dial(&home, Duration::from_secs(30)).await.unwrap_err();
        assert_eq!(error, DialError::NoNode);
        let waited = started.elapsed();
        assert!(
            (AWAY..AWAY + Duration::from_secs(2)).contains(&waited),
            "{waited:?}"
        );
        // And never longer than the caller waits.
        let started = Instant::now();
        let error = dial(&home, Duration::from_millis(300)).await.unwrap_err();
        assert_eq!(error, DialError::NoNode);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn a_restart_before_the_answer_is_not_noticed() {
        let home = home();
        home.was_here();
        let node = async {
            // Away at first, and then it goes twice with the question in hand.
            sleep(Duration::from_millis(300)).await;
            for _ in 0..2 {
                let listener = home.listen();
                let asked = Asked::next(&listener).await;
                drop((asked, listener));
                sleep(Duration::from_millis(200)).await;
            }
            let listener = home.listen();
            let mut asked = Asked::next(&listener).await;
            let LocalOpen::Stream(open) = &asked.open else {
                panic!("{:?}", asked.open);
            };
            // What is left of the time, and not all of it again.
            assert!(open.wait_ms < 9_500, "{}", open.wait_ms);
            asked.ready().await;
            (asked, listener)
        };
        let (_node, opened) =
            soon(async { tokio::join!(node, dial(&home, Duration::from_secs(10))) }).await;
        opened.unwrap();
    }

    /// It may be the question that ends the node.
    #[tokio::test]
    async fn a_question_does_not_end_one_node_after_the_other() {
        // Whether the node works on it for a while makes no difference.
        for works in [AWAY + Duration::from_millis(50), Duration::ZERO] {
            let home = home();
            let asked = std::cell::Cell::new(0);
            let nodes = async {
                loop {
                    let listener = home.listen();
                    let question = Asked::next(&listener).await;
                    asked.set(asked.get() + 1);
                    sleep(works).await;
                    drop((question, listener));
                }
            };
            let answer = async {
                while !home.node.is_running() {
                    sleep(Duration::from_millis(5)).await;
                }
                let most = Duration::from_secs(20);
                timeout(most, home.node.ask(&SelfOp::Status)).await
            };
            let error = tokio::select! {
                () = nodes => unreachable!(),
                answer = answer => answer.expect("it goes on and on").unwrap_err(),
            };
            assert!(error.message.contains("may be done or not"), "{error:?}");
            assert_eq!(asked.get(), 3);
        }
    }

    #[tokio::test]
    async fn a_node_without_room_is_busy_and_not_gone() {
        // Linux has room for 4,096.
        legion_os::oom::raise_open_files();
        let home = home();
        let _listener = home.listen();
        let mut waiting = Vec::new();
        let full = loop {
            match LocalStream::connect(home.node.socket()).await {
                Ok(stream) => waiting.push(stream),
                Err(error) => break error,
            }
        };
        // Not every process may have so many files: `EMFILE` on every Unix.
        if full.raw_os_error() == Some(24) {
            eprintln!("not tested: {} connections and then {full}", waiting.len());
            return;
        }
        assert_eq!(full.kind(), io::ErrorKind::ResourceBusy, "{full}");
        assert!(home.node.is_running());
        let started = Instant::now();
        let (long, short, asked) = tokio::join!(
            dial(&home, Duration::from_secs(30)),
            dial(&home, Duration::from_millis(100)),
            home.node.ask(&SelfOp::Status),
        );
        assert_eq!(long.unwrap_err(), DialError::Busy);
        assert_eq!(short.unwrap_err(), DialError::Busy);
        let error = asked.unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy, "{error:?}");
        assert!(started.elapsed() < AWAY + Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_node_that_ends_later_is_a_cut() {
        let home = home();
        let listener = home.listen();
        let node = async {
            let mut asked = Asked::next(&listener).await;
            asked.ready().await;
            asked.writer.write_all(b"half an ans").await.unwrap();
            asked.writer.flush().await.unwrap();
            drop((asked, listener));
        };
        let ((), opened) =
            soon(async { tokio::join!(node, dial(&home, Duration::from_secs(5))) }).await;
        let mut io = opened.unwrap().io;
        let mut got = Vec::new();
        let error = soon(io.recv.read_to_end(&mut got)).await.unwrap_err();
        assert_eq!(got, b"half an ans");
        assert_eq!(ended(&error), Some(&Ended::stream(Code::Cut)), "{error}");
        assert_eq!(soon(io.broken).await, Ended::stream(Code::Cut));
        // And it stays one, for both halves.
        assert!(io.recv.read_u8().await.is_err());
        let error = soon(async {
            loop {
                if let Err(error) = io.send.write_all(b"more").await {
                    break error;
                }
            }
        })
        .await;
        assert_eq!(ended(&error), Some(&Ended::stream(Code::Cut)), "{error}");
    }

    /// A stream whose node has sent `the end` and is gone, none of which was read yet.
    async fn cut_behind_bytes(home: &Home) -> StreamIo {
        let listener = home.listen();
        let node = async {
            let mut asked = Asked::next(&listener).await;
            asked.ready().await;
            asked.writer.write_all(b"the end").await.unwrap();
            asked.writer.flush().await.unwrap();
        };
        let ((), opened) =
            soon(async { tokio::join!(node, dial(home, Duration::from_secs(5))) }).await;
        opened.unwrap().io
    }

    async fn read_the_end(recv: &mut BoxRead) {
        let mut got = [0; 7];
        recv.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"the end");
        let error = recv.read_u8().await.unwrap_err();
        assert_eq!(ended(&error), Some(&Ended::stream(Code::Cut)), "{error}");
    }

    #[tokio::test]
    async fn a_break_is_told_although_much_is_unread() {
        let home = home();
        for writes in [false, true] {
            let mut io = cut_behind_bytes(&home).await;
            if writes {
                // Whoever writes learns it there, and then waiting for it takes no time.
                while io.send.write_all(b"more").await.is_ok() {}
                let at_once = timeout(Duration::ZERO, &mut io.broken).await;
                assert_eq!(at_once, Ok(Ended::stream(Code::Cut)));
            } else {
                assert_eq!(soon(&mut io.broken).await, Ended::stream(Code::Cut));
            }
            // It takes nothing from the reader.
            read_the_end(&mut io.recv).await;
        }
        // Also if somebody waited for more before, and does not any more.
        let listener = home.listen();
        let (mut asked, mut io) = open_stream(&home, &listener).await;
        let nothing = timeout(Duration::from_millis(200), async {
            tokio::select! {
                read = io.recv.read_u8() => panic!("{read:?}"),
                ended = &mut io.broken => panic!("{ended:?}"),
            }
        });
        assert!(nothing.await.is_err());
        let gone = async {
            sleep(Duration::from_millis(200)).await;
            asked.writer.write_all(b"the end").await.unwrap();
            asked.writer.flush().await.unwrap();
            drop(asked);
        };
        let (ended, ()) = soon(async { tokio::join!(&mut io.broken, gone) }).await;
        assert_eq!(ended, Ended::stream(Code::Cut));
        read_the_end(&mut io.recv).await;
    }

    /// A stream that is open, and the node's side of it.
    async fn open_stream(home: &Home, listener: &LocalListener) -> (Asked, StreamIo) {
        let node = async {
            let mut asked = Asked::next(listener).await;
            asked.ready().await;
            asked
        };
        let (asked, opened) =
            soon(async { tokio::join!(node, dial(home, Duration::from_secs(5))) }).await;
        (asked, opened.unwrap().io)
    }

    #[tokio::test]
    async fn a_break_is_told_whatever_became_of_the_read_that_waited() {
        let home = home();
        let listener = home.listen();
        let mut silent = Vec::new();
        for becomes in ["ready", "given up", "dropped"] {
            for broken_first in [false, true] {
                let (mut asked, io) = open_stream(&home, &listener).await;
                let (mut recv, _send, mut broken) = (io.recv, io.send, io.broken);
                let soon_over = Arc::new(AtomicBool::new(false));
                let over = Arc::clone(&soon_over);
                // In a task of its own, or it would wake the other two as well.
                let node = tokio::spawn(async move {
                    // Until nobody looks at the socket any more and both wait for it.
                    sleep(Duration::from_millis(350)).await;
                    over.store(true, Ordering::Relaxed);
                    asked.writer.write_all(b"the end").await.unwrap();
                    asked.writer.flush().await.unwrap();
                    sleep(Duration::from_millis(50)).await;
                    drop(asked);
                });
                // Waits for the bytes, and then does nothing more.
                let mut read: BoxFuture<'_, ()> = match becomes {
                    "ready" => Box::pin(async move {
                        assert_eq!(recv.read_u8().await.unwrap(), b't');
                        pending::<()>().await;
                    }),
                    _ => {
                        let mut recv = Some(recv);
                        Box::pin(poll_fn(move |cx| {
                            if !soon_over.load(Ordering::Relaxed) {
                                let recv = recv.as_mut().unwrap();
                                let mut byte = [0];
                                let read =
                                    Pin::new(recv).poll_read(cx, &mut ReadBuf::new(&mut byte));
                                assert!(read.is_pending(), "{read:?}");
                            } else if becomes == "dropped" {
                                recv = None;
                            }
                            Poll::Pending
                        }))
                    }
                };
                let told = async {
                    if broken_first {
                        tokio::select! {
                            biased;
                            ended = &mut broken => ended,
                            () = &mut read => unreachable!(),
                        }
                    } else {
                        tokio::select! {
                            biased;
                            () = &mut read => unreachable!(),
                            ended = &mut broken => ended,
                        }
                    }
                };
                let started = Instant::now();
                let told = timeout(SOON, told).await;
                // The time limit asks once more as well, which nobody else would have done.
                if started.elapsed() < SOON {
                    assert_eq!(told, Ok(Ended::stream(Code::Cut)));
                } else {
                    silent.push((becomes, broken_first));
                }
                node.await.unwrap();
            }
        }
        assert!(silent.is_empty(), "never told: {silent:?}");
    }

    #[tokio::test]
    async fn a_stream_on_which_nothing_happens_costs_nothing() {
        let home = home();
        let listener = home.listen();
        for broken_first in [false, true] {
            let (_asked, mut io) = open_stream(&home, &listener).await;
            let mut byte = [0];
            let mut read = Box::pin(io.recv.read(&mut byte));
            let mut rounds = 0;
            let both = poll_fn(|cx| {
                rounds += 1;
                if broken_first {
                    assert!(io.broken.as_mut().poll(cx).is_pending());
                }
                assert!(read.as_mut().poll(cx).is_pending());
                if !broken_first {
                    assert!(io.broken.as_mut().poll(cx).is_pending());
                }
                Poll::<()>::Pending
            });
            assert!(timeout(Duration::from_secs(2), both).await.is_err());
            // At first nobody knows that the read will wait, and the last one is the time limit.
            assert!(rounds <= 5, "{rounds} in 2 s, broken first: {broken_first}");
        }
    }

    #[tokio::test]
    async fn after_the_own_end_a_break_is_told_once_all_was_read() {
        let home = home();
        let mut io = cut_behind_bytes(&home).await;
        // Nothing more is to come from here, so the node may have closed the socket because all is
        // well. Only what is still unread says that.
        io.send.shutdown().await.unwrap();
        let early = timeout(Duration::from_millis(300), &mut io.broken).await;
        assert!(early.is_err(), "{early:?}");
        read_the_end(&mut io.recv).await;
        soon(io.broken).await;
    }

    /// A stream whose node has sent `the end`, and is gone when `gone` comes back.
    fn with_the_end(writer: BoxWrite, gone: BoxFuture<'static, ()>) -> StreamIo {
        stream(Box::new(&b"the end"[..]), Bytes::new(), writer, gone)
    }

    /// The node may have closed the socket because all is well, so nothing is told before the rest
    /// was read.
    async fn told_once_all_was_read(mut recv: BoxRead, mut broken: BoxFuture<'static, Ended>) {
        let early = timeout(Duration::from_millis(50), &mut broken).await;
        assert!(early.is_err(), "{early:?}");
        read_the_end(&mut recv).await;
        assert_eq!(soon(broken).await, Ended::stream(Code::Cut));
    }

    #[tokio::test]
    async fn an_own_end_just_before_the_look_at_the_socket_counts() {
        // All of this happens after the question whether the sender was shut down, and before the
        // answer that the node is gone.
        let (hand_over, sender) = oneshot::channel::<BoxWrite>();
        let gone = Box::pin(async move { sender.await.unwrap().shutdown().await.unwrap() });
        let io = with_the_end(Box::new(tokio::io::sink()), gone);
        assert!(hand_over.send(io.send).is_ok());
        told_once_all_was_read(io.recv, io.broken).await;
    }

    /// Has its last bytes on the way until it is let go, as a full pipe of Windows.
    struct Holding(Arc<AtomicBool>);

    impl AsyncWrite for Holding {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.0.load(Ordering::Relaxed) {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    #[tokio::test]
    async fn an_own_end_counts_before_the_last_bytes_are_known_to_be_through() {
        let let_go = Arc::new(AtomicBool::new(false));
        let writer = Box::new(Holding(Arc::clone(&let_go)));
        let mut io = with_the_end(writer, Box::pin(async {}));
        let mut shutdown = Box::pin(io.send.shutdown());
        assert!(timeout(Duration::ZERO, &mut shutdown).await.is_err());
        // The node has them and closed the socket, and the task that writes has yet to hear of it.
        told_once_all_was_read(io.recv, io.broken).await;
        let_go.store(true, Ordering::Relaxed);
        shutdown.await.unwrap();
    }

    #[tokio::test]
    async fn a_program_that_gives_up_closes_the_socket() {
        let home = home();
        let listener = home.listen();
        for shut_down in [false, true] {
            let node = async {
                let mut asked = Asked::next(&listener).await;
                asked.ready().await;
                asked
            };
            let (asked, opened) =
                soon(async { tokio::join!(node, dial(&home, Duration::from_secs(5))) }).await;
            let StreamIo { recv, mut send, .. } = opened.unwrap().io;
            if shut_down {
                send.shutdown().await.unwrap();
            }
            drop(send);
            let (mut reader, _) = asked.reader.into_parts();
            let end = timeout(Duration::from_millis(300), reader.read_u8()).await;
            // A direction that ended in order leaves the other one open.
            assert_eq!(end.is_err(), shut_down, "{end:?}");
            drop(recv);
            assert!(soon(reader.read_u8()).await.is_err());
        }
    }

    #[tokio::test]
    async fn a_call_ends_its_input_and_still_gets_its_answer() {
        let home = home();
        let listener = home.listen();
        // `wc -c`, in place of a program on another machine.
        let node = async {
            let mut asked = Asked::next(&listener).await;
            asked.ready().await;
            let (reader, first) = asked.reader.into_parts();
            let (stdin, mut input) = tokio::io::duplex(64 * 1024);
            let (mut output, stdout) = tokio::io::duplex(1024);
            let (done, exit) = oneshot::channel();
            tokio::spawn(async move {
                let count = tokio::io::copy(&mut input, &mut tokio::io::sink()).await;
                let text = format!("{}\n", count.unwrap());
                output.write_all(text.as_bytes()).await.unwrap();
                done.send(7).unwrap();
            });
            let child = ChildIo {
                stdin: Box::new(stdin),
                stdout: Box::new(stdout),
                stderr: Box::new(tokio::io::empty()),
                exit: Box::pin(async { exit.await.unwrap() }),
                stop: Box::new(|| {}),
            };
            let io = stream(reader, first, asked.writer, asked.gone);
            let gone = CancellationToken::new();
            let progress = Progress::default();
            serve_child(io, child, Zip::Off, Gather::Line, progress, gone).await
        };
        let program = async {
            let opened = dial(&home, Duration::from_secs(5)).await.unwrap();
            let (mut reader, mut writer, end) = channel(opened.io, Gather::Line, Zip::Off);
            writer.write_all(&[b'\n'; 300_000]).await.unwrap();
            writer.shutdown().await.unwrap();
            let mut answer = String::new();
            reader.read_to_string(&mut answer).await.unwrap();
            (answer, end.finished().await)
        };
        let (served, got) = soon(async { tokio::join!(node, program) }).await;
        assert_eq!(served, End::Clean { code: 7 });
        assert_eq!(got, ("300000\n".to_owned(), End::Clean { code: 7 }));
    }

    #[tokio::test]
    async fn packets_do_not_go_through_this_socket() {
        let home = home();
        let _listener = home.listen();
        let dgram = home
            .node
            .open(&tower(), Kind::Dgram, Duration::from_secs(5))
            .await;
        let needs = "dgram".to_owned();
        assert_eq!(dgram.unwrap_err(), DialError::Unsupported { needs });
    }

    #[tokio::test]
    async fn a_question_is_answered() {
        let home = home();
        let listener = home.listen();
        let answers = [
            (Frame::json(tag::OK, &json!({"v": 1})), Ok(json!({"v": 1}))),
            (Frame::new(tag::OK, Bytes::new()), Ok(Value::Null)),
            (
                Frame::json(
                    tag::FAIL,
                    &DialFail {
                        error: ErrorBody::new(ErrorCode::InvalidArgs, "no such forward"),
                        ran: false,
                        dial: None,
                    },
                ),
                Err((ErrorCode::InvalidArgs, "no such forward")),
            ),
        ];
        for (frame, expected) in answers {
            let node = async {
                let mut asked = Asked::next(&listener).await;
                assert_eq!(asked.open, LocalOpen::Node(Box::new(SelfOp::Status)));
                asked.say(frame).await;
                asked
            };
            let (_asked, answer) =
                soon(async { tokio::join!(node, home.node.ask(&SelfOp::Status)) }).await;
            match (answer, expected) {
                (Ok(answer), Ok(expected)) => assert_eq!(answer, expected),
                (Err(error), Err((code, message))) => {
                    assert_eq!((error.code, error.message.as_str()), (code, message));
                }
                other => panic!("{other:?}"),
            }
        }
        // What it does not understand is said, and not taken for an answer.
        let node = async {
            let mut asked = Asked::next(&listener).await;
            asked.say(Frame::json(tag::READY, &json!({}))).await;
            asked
        };
        let (_asked, answer) =
            soon(async { tokio::join!(node, home.node.ask(&SelfOp::Status)) }).await;
        assert_eq!(answer.unwrap_err().code, ErrorCode::Failed);
    }

    #[tokio::test]
    async fn only_a_harmless_question_is_asked_again() {
        let home = home();
        let drain = SelfOp::Drain {
            why: DrainWhy::Restart,
            update: None,
            finish: None,
        };
        for (op, repeated) in [(SelfOp::Status, true), (drain, false)] {
            let node = async {
                let listener = home.listen();
                drop(Asked::next(&listener).await);
                let second = timeout(Duration::from_secs(1), Asked::next(&listener)).await;
                let Ok(mut asked) = second else {
                    return false;
                };
                asked.say(Frame::json(tag::OK, &json!("done"))).await;
                true
            };
            let (again, answer) = soon(async { tokio::join!(node, home.node.ask(&op)) }).await;
            assert_eq!((again, answer.is_ok()), (repeated, repeated), "{answer:?}");
            if let Err(error) = answer {
                assert!(error.message.contains("may be done or not"), "{error:?}");
            }
        }
    }

    #[tokio::test]
    async fn events_come_until_the_node_ends() {
        let home = home();
        let listener = home.listen();
        let node = async {
            let mut asked = Asked::next(&listener).await;
            assert_eq!(asked.open, LocalOpen::Node(Box::new(SelfOp::Watch)));
            asked.say(Frame::json(tag::OK, &json!({}))).await;
            asked
        };
        let (mut asked, events) = soon(async { tokio::join!(node, home.node.watch()) }).await;
        let mut events = events.unwrap();
        let event = NodeEvent {
            network: false,
            peer: Some("tower".to_owned()),
            state: Some("up".to_owned()),
        };
        asked.say(Frame::json(tag::NOTE, &event)).await;
        assert_eq!(soon(events.recv()).await, Some(event));
        drop(asked);
        assert_eq!(soon(events.recv()).await, None);

        // The other way round: the node learns that nobody watches any more.
        let node = async {
            let mut asked = Asked::next(&listener).await;
            asked.say(Frame::json(tag::OK, &json!({}))).await;
            asked
        };
        let (mut asked, events) = soon(async { tokio::join!(node, home.node.watch()) }).await;
        drop(events);
        assert!(!matches!(soon(asked.reader.next()).await, Ok(Some(_))));
    }

    #[tokio::test]
    async fn a_hint_comes_when_it_is_worth_a_try() {
        let home = home();
        let listener = home.listen();
        let event = |peer: Option<&str>, state: Option<&str>| NodeEvent {
            network: peer.is_none(),
            peer: peer.map(str::to_owned),
            state: state.map(str::to_owned),
        };
        for (silent, telling) in [
            (
                event(Some("tower"), Some("down")),
                event(Some("tower"), Some("up")),
            ),
            (event(Some("nas"), Some("up")), event(None, None)),
        ] {
            let node = async {
                let mut asked = Asked::next(&listener).await;
                asked.say(Frame::json(tag::OK, &json!({}))).await;
                asked.say(Frame::json(tag::NOTE, &silent)).await;
                sleep(Duration::from_millis(200)).await;
                let said = Instant::now();
                asked.say(Frame::json(tag::NOTE, &telling)).await;
                (asked, said)
            };
            let tower = tower();
            let hint = async {
                home.node.hint(&tower).await;
                Instant::now()
            };
            let ((_asked, said), hinted) = soon(async { tokio::join!(node, hint) }).await;
            assert!(hinted >= said, "the wrong event was taken");
        }
        drop(listener);
        // A node that is back again can dial, whatever it says, and whether it went with the question
        // in hand or later.
        for answers in [false, true] {
            let tower = tower();
            let back = async {
                let listener = home.listen();
                let mut asked = Asked::next(&listener).await;
                if answers {
                    asked.say(Frame::json(tag::OK, &json!({}))).await;
                }
                drop((asked, listener));
                sleep(Duration::from_millis(100)).await;
                let listener = home.listen();
                let mut asked = Asked::next(&listener).await;
                asked.say(Frame::json(tag::OK, &json!({}))).await;
                (asked, listener)
            };
            let hint = async {
                // Otherwise it would be away at first.
                while !home.node.is_running() {
                    sleep(Duration::from_millis(5)).await;
                }
                home.node.hint(&tower).await;
            };
            soon(async { tokio::join!(back, hint) }).await;
        }
    }

    #[tokio::test]
    async fn the_path_to_a_peer_is_asked_for() {
        let home = home();
        let listener = home.listen();
        for (answer, expected) in [
            (json!({"machine": "tower", "path": path()}), Some(path())),
            (json!({"machine": "tower", "path": null}), None),
            (json!({}), None),
        ] {
            let node = async {
                let mut asked = Asked::next(&listener).await;
                let link = SelfOp::Link {
                    machine: Some("tower".to_owned()),
                    system: Some("linux".to_owned()),
                    dial: false,
                };
                assert_eq!(asked.open, LocalOpen::Node(Box::new(link)));
                asked.say(Frame::json(tag::OK, &answer)).await;
                asked
            };
            let tower = tower();
            let (_asked, path) = soon(async { tokio::join!(node, home.node.path(&tower)) }).await;
            assert_eq!(path, expected);
        }
    }

    #[tokio::test]
    async fn what_is_in_the_way_is_named() {
        let home = home();
        fs::create_dir_all(home.node.socket()).unwrap();
        let error = home.node.ask(&SelfOp::Status).await.unwrap_err();
        // A folder is no socket, which the systems call by different names.
        assert!(
            matches!(error.code, ErrorCode::Failed | ErrorCode::Unreachable),
            "{error:?}"
        );
        assert!(!error.message.is_empty());
    }

    /// A second and a third thing at once: none of them waits for another.
    #[tokio::test]
    async fn many_ask_at_the_same_time() {
        let home = Arc::new(home());
        let listener = home.listen();
        let (answers, mut done): (_, UnboundedReceiver<Value>) = mpsc::unbounded_channel();
        for _ in 0..50 {
            let (home, answers) = (Arc::clone(&home), answers.clone());
            tokio::spawn(async move {
                let answer = home.node.ask(&SelfOp::FwdList).await.unwrap();
                answers.send(answer).unwrap();
            });
        }
        // Answered only when all of them have asked.
        let mut all = Vec::new();
        for _ in 0..50 {
            all.push(soon(Asked::next(&listener)).await);
        }
        for asked in &mut all {
            asked.say(Frame::json(tag::OK, &json!([]))).await;
        }
        for _ in 0..50 {
            assert_eq!(soon(done.recv()).await, Some(json!([])));
        }
    }
}

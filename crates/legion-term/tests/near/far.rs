//! A machine with its node and holders, played by the test. It is strict about everything the near
//! side sends, and its link breaks at whichever byte a test names.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::hold::{
    Close, HoldExit, HoldHello, HoldKind, HoldOk, HoldOpen, HoldState, Input, InputAck, Mode,
    Output, OutputFrom, Resize, Signal, SignalName, Snapshot,
};
use legion_wire::testing::MemDialer;
use legion_wire::{
    BoxRead, BoxWrite, Code, Ended, Frame, FrameReader, FrameWriter, Kind, PathInfo, PeerFacts,
    StreamIo, Via, WireError, Zip, tag,
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio::time::Instant;

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * KIB;

pub fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Small, quick and the same on every machine.
pub struct Dice(u64);

impl Dice {
    pub fn new(seed: u64) -> Dice {
        Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % limit
    }
}

/// A prime, so that no piece that is lost or doubled leaves the rest looking right.
const BLOCK: u64 = 1_048_573;

/// What every program here writes at this offset.
pub fn made(at: u64, len: u64) -> Bytes {
    static TWICE: OnceLock<Bytes> = OnceLock::new();
    let twice = TWICE.get_or_init(|| {
        let mut dice = Dice::new(1);
        let one: Vec<u8> = (0..BLOCK).map(|_| dice.below(256) as u8).collect();
        [&one[..], &one[..]].concat().into()
    });
    let from = (at % BLOCK) as usize;
    twice.slice(from..from + len as usize)
}

/// How long the program goes on writing to the same of its two outputs.
const TURN: u64 = 100_000;

/// Where a program on pipes writes at this offset, and where that changes.
pub fn channel(kind: HoldKind, at: u64) -> (OutputFrom, u64) {
    match kind {
        HoldKind::Tty => (OutputFrom::Terminal, u64::MAX),
        HoldKind::Pipes => {
            let turn = at / TURN;
            let from = if turn % 3 == 2 {
                OutputFrom::Stderr
            } else {
                OutputFrom::Stdout
            };
            (from, (turn + 1) * TURN)
        }
    }
}

/// How what is started behaves.
#[derive(Clone, Copy, Debug)]
pub struct Program {
    /// How much it writes by itself.
    pub writes: u64,
    /// The code it ends with, once it has written everything.
    pub exits: Option<i32>,
    /// It ends only after the end of its input.
    pub until_eof: bool,
    /// It reads its input at once.
    pub reads: bool,
}

impl Program {
    pub fn writes(writes: u64) -> Program {
        Program {
            writes,
            exits: None,
            until_eof: false,
            reads: true,
        }
    }

    pub fn exits(self, code: i32) -> Program {
        Program {
            exits: Some(code),
            ..self
        }
    }
}

/// What the holder knows of one viewer.
#[derive(Debug, Default)]
pub struct Viewer {
    pub epoch: u64,
    /// All input that was received.
    pub input: Vec<u8>,
    /// How much of it the program has taken.
    pub taken: u64,
    /// How often the end of the input came.
    pub eofs: u32,
    pub signals: Vec<SignalName>,
    pub closes: u32,
    /// The last signal or CLOSE that was done.
    pub done: u64,
    pub sizes: Vec<Resize>,
    /// How far it has said that it is.
    pub acked: u64,
    pub detached: u32,
    pub cancelled: u32,
    attached: bool,
}

impl Viewer {
    fn received(&self) -> u64 {
        self.input.len() as u64 + u64::from(self.eofs)
    }
}

pub struct Inside {
    pub program: Program,
    /// How much the program has written.
    pub newest: u64,
    pub viewers: HashMap<String, Viewer>,
    pub title: Option<String>,
    /// How often it was painted.
    pub pictures: u32,
    /// The program has ended, and with what.
    pub end: Option<HoldExit>,
    /// The end was acknowledged.
    pub heard_end: bool,
}

pub struct Session {
    pub id: String,
    pub kind: HoldKind,
    pub ssh: bool,
    inside: Mutex<Inside>,
    changed: Notify,
}

impl Session {
    pub fn now(&self) -> MutexGuard<'_, Inside> {
        lock(&self.inside)
    }

    /// Changes something, and whoever looks hears of it.
    pub fn set<T>(&self, change: impl FnOnce(&mut Inside) -> T) -> T {
        let out = change(&mut self.now());
        self.changed.notify_waiters();
        out
    }

    /// The program writes so much more.
    pub fn write(&self, more: u64) {
        self.set(|inside| inside.program.writes += more);
    }

    pub fn exit(&self, code: i32) {
        self.set(|inside| inside.program.exits = Some(code));
    }

    /// Looks at the viewer with this name.
    pub fn viewer<T>(&self, name: &str, look: impl FnOnce(&mut Viewer) -> T) -> T {
        look(self.now().viewers.entry(name.to_owned()).or_default())
    }

    fn every_byte(&self) -> bool {
        self.ssh || self.kind == HoldKind::Pipes
    }

    fn input_limit(&self) -> u64 {
        match self.kind {
            HoldKind::Tty => MIB,
            HoldKind::Pipes => 4 * MIB,
        }
    }

    /// Lets the program go on as far as it may.
    fn run(&self, inside: &mut Inside) {
        for viewer in inside.viewers.values_mut() {
            if inside.program.reads {
                viewer.taken = viewer.input.len() as u64;
            }
        }
        if inside.end.is_some() {
            return;
        }
        let viewer = inside.viewers.values().next();
        let acked = viewer.map_or(0, |viewer| viewer.acked);
        let most = match (self.kind, self.ssh) {
            (HoldKind::Pipes, _) => acked + 4 * MIB,
            (_, true) if viewer.is_some_and(|viewer| viewer.attached) => acked + 64 * KIB,
            (_, true) => acked + MIB,
            // The screen takes everything.
            _ => u64::MAX,
        };
        inside.newest = inside.newest.max(inside.program.writes.min(most));
        let closed = inside.viewers.values().any(|viewer| viewer.closes > 0);
        let eof = inside.viewers.values().any(|viewer| viewer.eofs > 0);
        let may = inside.newest == inside.program.writes && (eof || !inside.program.until_eof);
        let (code, signal) = match inside.program.exits {
            _ if closed => (143, Some("TERM".to_owned())),
            Some(code) if may => (code, None),
            _ => return,
        };
        inside.end = Some(HoldExit {
            v: 1,
            code,
            signal,
            native: i64::from(code),
            ended: "2026-01-01T00:00:00Z".to_owned(),
            lost: false,
        });
    }
}

/// After how many bytes the link breaks.
#[derive(Clone, Copy, Debug, Default)]
pub struct Breaks {
    /// Of what the far side reads.
    pub there: Option<u64>,
    /// Of what it writes.
    pub back: Option<u64>,
    /// Without a word, as when the node of this machine is killed and its socket just ends.
    pub quiet: bool,
}

impl Breaks {
    pub fn there(after: u64) -> Breaks {
        Breaks {
            there: Some(after),
            ..Breaks::default()
        }
    }

    pub fn back(after: u64) -> Breaks {
        Breaks {
            back: Some(after),
            ..Breaks::default()
        }
    }
}

/// What a test may change while it runs.
pub struct Rules {
    /// What a start makes.
    pub program: Program,
    /// How the stream with this number breaks.
    pub breaks: Box<dyn FnMut(usize) -> Breaks + Send>,
    /// Every OPEN is answered with this frame.
    pub answer: Option<Frame>,
    /// An OPEN is never answered.
    pub silent: bool,
    /// Output begins so many bytes before what was asked for.
    pub again: u64,
    /// Output begins so many bytes behind it.
    pub hole: u64,
    /// Nothing is read until so much was written.
    pub deaf: u64,
    /// Nothing at all is read behind OPEN, and the other side is told so.
    pub stops: bool,
    /// No INPUT_ACK but the one after HELLO.
    pub mute: bool,
    /// Whoever comes may only look, whatever he asked for.
    pub watch: bool,
}

/// What came from the near side, and when.
#[derive(Clone, Debug)]
pub struct Heard {
    pub at: Instant,
    pub stream: usize,
    pub tag: u8,
    pub number: u64,
}

pub struct Far {
    pub dialer: Arc<MemDialer>,
    pub rules: Mutex<Rules>,
    pub sessions: Mutex<Vec<Arc<Session>>>,
    pub opens: Mutex<Vec<(Instant, HoldOpen)>>,
    pub heard: Mutex<Vec<Heard>>,
    /// How many bytes it has read and written.
    pub bytes: Mutex<[u64; 2]>,
    /// Streams that broke at a byte.
    pub broken: Mutex<u64>,
    /// What the near side did wrong.
    pub faults: Mutex<Vec<String>>,
}

fn facts() -> PeerFacts {
    PeerFacts {
        key: None,
        machine: "tower".to_owned(),
        system: None,
        hello: None,
        account: None,
        tools: String::new(),
        caps: Kind::ALL.map(|kind| kind.cap().to_owned()).to_vec(),
        label: None,
        path: PathInfo {
            via: Via::Direct,
            remote: "192.0.2.10:41414".to_owned(),
            interface: None,
            rtt_us: 500,
            avoided_open: false,
        },
        compress: true,
    }
}

/// A machine of the test that breaks down looks like a cut to the near side, which goes on. So it is
/// written down, and [`Far::check`] finds it.
struct Up(Arc<Far>);

impl Drop for Up {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.fault("the far side of the test panicked");
        }
    }
}

impl Far {
    pub fn new(program: Program) -> Arc<Far> {
        Arc::new_cyclic(|far: &std::sync::Weak<Far>| {
            let far = far.clone();
            Far {
                dialer: MemDialer::new(facts(), move |kind, io| {
                    let far = far.upgrade();
                    Box::pin(async move {
                        if let Some(far) = far {
                            let _up = Up(Arc::clone(&far));
                            if kind != Kind::Hold {
                                far.fault(format!("a stream of kind {kind:?}"));
                            }
                            far.serve(io).await;
                        }
                    })
                }),
                rules: Mutex::new(Rules {
                    program,
                    breaks: Box::new(|_| Breaks::default()),
                    answer: None,
                    silent: false,
                    again: 0,
                    hole: 0,
                    deaf: 0,
                    stops: false,
                    mute: false,
                    watch: false,
                }),
                sessions: Mutex::default(),
                opens: Mutex::default(),
                heard: Mutex::default(),
                bytes: Mutex::default(),
                broken: Mutex::default(),
                faults: Mutex::default(),
            }
        })
    }

    pub fn rules(&self) -> MutexGuard<'_, Rules> {
        lock(&self.rules)
    }

    /// From now on each stream breaks as `breaks` says for its number.
    pub fn breaks(&self, breaks: impl FnMut(usize) -> Breaks + Send + 'static) {
        self.rules().breaks = Box::new(breaks);
    }

    /// The only program that was ever started here.
    pub fn only(&self) -> Arc<Session> {
        let sessions = lock(&self.sessions);
        assert_eq!(sessions.len(), 1, "one start and no other");
        Arc::clone(&sessions[0])
    }

    /// The near side did nothing wrong, and neither did this one.
    pub fn check(&self) {
        assert_eq!(*lock(&self.faults), [""; 0]);
    }

    /// What came with this type: when, on which stream, and its number.
    pub fn heard(&self, tag: u8) -> Vec<Heard> {
        let heard = lock(&self.heard);
        heard.iter().filter(|one| one.tag == tag).cloned().collect()
    }

    pub fn opens(&self) -> Vec<HoldOpen> {
        let opens = lock(&self.opens);
        opens.iter().map(|(_, open)| open.clone()).collect()
    }

    fn fault(&self, what: impl Into<String>) {
        lock(&self.faults).push(what.into());
    }

    async fn serve(self: Arc<Far>, io: StreamIo) {
        let number = self.dialer.opened() - 1;
        let (breaks, silent, answer) = {
            let mut rules = self.rules();
            let breaks = (rules.breaks)(number);
            (breaks, rules.silent, rules.answer.clone())
        };
        let StreamIo {
            recv,
            send,
            reset_with,
            ..
        } = io;
        let brittle = |left, way| Brittle {
            far: Arc::clone(&self),
            left,
            way,
            quiet: breaks.quiet,
        };
        if breaks.there == Some(0) || breaks.back == Some(0) {
            *lock(&self.broken) += 1;
            return self.dialer.cut_all();
        }
        let mut frames = FrameReader::new(BrittleRead(recv, brittle(breaks.there, 0)));
        let mut out = FrameWriter::new(BrittleWrite(send, brittle(breaks.back, 1)), Zip::Off);

        let open: HoldOpen = match frames.next().await {
            Ok(Some(frame)) if frame.tag == tag::OPEN => match frame.parse() {
                Ok(open) => open,
                Err(error) => return self.fault(format!("a wrong OPEN: {error}")),
            },
            // It broke before all of it was there.
            Ok(None) | Err(WireError::End(_)) => return,
            other => return self.fault(format!("no OPEN but {other:?}")),
        };
        lock(&self.opens).push((Instant::now(), open.clone()));
        if silent {
            return std::future::pending().await;
        }
        let session = match answer {
            Some(frame) => Err(frame),
            None => self.find(&open).map_err(|error| refused(&error)),
        };
        let session = match session {
            Ok(session) => session,
            Err(frame) => {
                if out.send(frame).await.is_ok() {
                    let _ = out.finish().await;
                }
                return;
            }
        };
        let mut view = View::new(&self, &session, &open, number);
        let hello = view.hello();
        if out.send_all(hello).await.is_err() {
            return;
        }
        let view = Mutex::new(view);

        let (deaf, stops) = {
            let rules = self.rules();
            (rules.deaf, rules.stops)
        };
        let mut frames = (!stops).then_some(frames);
        let reads = async {
            let Some(frames) = &mut frames else {
                return std::future::pending().await;
            };
            while lock(&view).sent < deaf {
                session.changed.notified().await;
            }
            loop {
                let frame = match frames.next().await {
                    Ok(Some(frame)) => frame,
                    Ok(None) => return Over::Broken,
                    Err(WireError::End(ended)) if ended.code == Code::Cancelled => {
                        return Over::Cancelled;
                    }
                    Err(WireError::End(_)) => return Over::Broken,
                    Err(error) => {
                        self.fault(format!("a broken frame: {error}"));
                        return Over::Fault;
                    }
                };
                let over = lock(&view).take(&frame);
                session.changed.notify_waiters();
                if let Some(over) = over {
                    return over;
                }
            }
        };
        let writes = async {
            loop {
                let changed = session.changed.notified();
                let frames = lock(&view).frames();
                match frames {
                    None => return Over::Old,
                    Some(frames) if frames.is_empty() => changed.await,
                    Some(frames) => {
                        if out.send_all(frames).await.is_err() {
                            // The reader learns why.
                            return std::future::pending().await;
                        }
                        // One who waits until enough was written.
                        session.changed.notify_waiters();
                    }
                }
            }
        };
        let over = tokio::select! {
            biased;
            over = reads => over,
            over = writes => over,
        };
        lock(&view).end(over);
        match over {
            Over::Done => {
                let _ = out.finish().await;
            }
            Over::Fault => reset_with.set(Code::Protocol),
            Over::Old | Over::Broken | Over::Cancelled => {}
        }
    }

    /// What an OPEN asks for.
    fn find(&self, open: &HoldOpen) -> Result<Arc<Session>, ErrorBody> {
        let mut sessions = lock(&self.sessions);
        let found = sessions.iter().find(|session| match &open.attach {
            Some(id) => session.id == *id,
            None => session.now().viewers.contains_key(&open.viewer),
        });
        let session = match (found, &open.start) {
            (Some(session), _) => Arc::clone(session),
            (None, None) => {
                return Err(ErrorBody::new(ErrorCode::NotFound, "There is no such one."));
            }
            (None, Some(start)) => {
                let session = Arc::new(Session {
                    id: format!("k3f9q2a{}", sessions.len()),
                    kind: start.kind,
                    ssh: start.ssh.is_some(),
                    inside: Mutex::new(Inside {
                        program: self.rules().program,
                        newest: 0,
                        viewers: HashMap::new(),
                        title: None,
                        pictures: 0,
                        end: None,
                        heard_end: false,
                    }),
                    changed: Notify::new(),
                });
                sessions.push(Arc::clone(&session));
                session
            }
        };
        let higher = session.viewer(&open.viewer, |viewer| {
            let higher = open.epoch > viewer.epoch;
            viewer.epoch = viewer.epoch.max(open.epoch);
            higher
        });
        if !higher {
            return Err(ErrorBody::new(
                ErrorCode::Conflict,
                "Another window looks at it under this name.",
            ));
        }
        Ok(session)
    }
}

pub fn refused(error: &ErrorBody) -> Frame {
    Frame::json(tag::REFUSED, error)
}

/// How a stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Over {
    /// The viewer left or has seen the end.
    Done,
    /// A newer stream of the same viewer is there.
    Old,
    Broken,
    Cancelled,
    Fault,
}

/// One stream of a viewer.
struct View {
    far: Arc<Far>,
    session: Arc<Session>,
    number: usize,
    viewer: String,
    epoch: u64,
    control: bool,
    /// A picture of the screen comes first.
    paint: bool,
    /// The offset from which the window counts, until an ACK is beyond it.
    from: u64,
    /// The offset that goes out next.
    sent: u64,
    /// The last ACK of this stream.
    acked: u64,
    /// The last INPUT_ACK of this stream.
    told: (u64, u64),
    title: Option<String>,
    exit_sent: bool,
}

impl View {
    fn new(far: &Arc<Far>, session: &Arc<Session>, open: &HoldOpen, number: usize) -> View {
        session.viewer(&open.viewer, |viewer| {
            viewer.attached = true;
            // For pipes it counts as an acknowledgement, and for the window of all others, too.
            viewer.acked = viewer.acked.max(open.have.unwrap_or(0));
        });
        let (again, hole, watch) = {
            let rules = far.rules();
            (rules.again, rules.hole, rules.watch)
        };
        View {
            far: Arc::clone(far),
            session: Arc::clone(session),
            number,
            viewer: open.viewer.clone(),
            epoch: open.epoch,
            control: open.mode == Mode::Control && !watch,
            paint: open.have.is_none() && !session.every_byte(),
            from: open.have.unwrap_or(0),
            sent: open.have.unwrap_or(0).saturating_sub(again) + hole,
            acked: 0,
            told: (0, 0),
            title: None,
            exit_sent: false,
        }
    }

    fn hello(&mut self) -> Vec<Frame> {
        let mut inside = self.session.now();
        let inside = &mut *inside;
        self.session.run(inside);
        let viewer = &inside.viewers[&self.viewer];
        let mode = if self.control {
            Mode::Control
        } else {
            Mode::Watch
        };
        let ok = HoldOk {
            id: self.session.id.clone(),
            name: None,
            mode,
            kind: self.session.kind,
        };
        let hello = HoldHello {
            v: 1,
            caps: Vec::new(),
            id: self.session.id.clone(),
            kind: self.session.kind,
            cols: 80,
            rows: 24,
            oldest: 0,
            newest: inside.newest,
            input_at: viewer.received(),
            signal_at: viewer.done,
        };
        let taken = viewer.taken + u64::from(viewer.eofs);
        self.told = (taken, viewer.done);
        vec![
            Frame::json(tag::OK, &ok),
            Frame::json(tag::HOLD_HELLO, &hello),
            InputAck {
                at: taken,
                signal: viewer.done,
            }
            .frame(),
        ]
    }

    /// What goes out now. `None` if a newer stream took its place.
    fn frames(&mut self) -> Option<Vec<Frame>> {
        let mute = self.far.rules().mute;
        let mut inside = self.session.now();
        let inside = &mut *inside;
        // One that was forgotten meanwhile has lost its place, too.
        let viewer = inside.viewers.get(&self.viewer);
        if viewer.is_none_or(|viewer| viewer.epoch != self.epoch) {
            return None;
        }
        self.session.run(inside);
        let viewer = &inside.viewers[&self.viewer];
        let mut frames = Vec::new();

        let told = (viewer.taken + u64::from(viewer.eofs), viewer.done);
        if told != self.told && !mute {
            self.told = told;
            let (at, signal) = told;
            frames.push(InputAck { at, signal }.frame());
        }
        if inside.title != self.title {
            self.title = inside.title.clone();
            frames.push(Frame::json(
                tag::STATE,
                &HoldState {
                    title: inside.title.clone(),
                    cols: 80,
                    rows: 24,
                    viewers: 1,
                    alt: false,
                },
            ));
        }

        let newest = inside.newest;
        // Behind a hole it is ahead of the program.
        let skipped = newest.saturating_sub(self.sent);
        let behind = skipped > MIB && !self.session.every_byte();
        if self.paint || behind {
            // The size of a picture does not grow with what was written.
            inside.pictures += 1;
            frames.push(
                Snapshot {
                    at: newest,
                    cols: 80,
                    rows: 24,
                    skipped,
                    bytes: Bytes::from(format!("screen at {newest}")),
                }
                .frame(),
            );
            self.sent = newest;
            self.from = newest;
            self.paint = false;
        }
        let window = match self.session.kind {
            HoldKind::Pipes => 4 * MIB,
            HoldKind::Tty => 64 * KIB,
        };
        let seen = inside.viewers[&self.viewer].acked.max(self.from);
        let most = newest.min(seen + window);
        for _ in 0..4 {
            if self.sent >= most {
                break;
            }
            let (from, border) = channel(self.session.kind, self.sent);
            let len = (most - self.sent).min(border - self.sent).min(64 * KIB);
            let output = Output {
                at: self.sent,
                from,
                bytes: made(self.sent, len),
            };
            frames.push(output.frame());
            self.sent += len;
        }
        if let Some(end) = &inside.end
            && self.sent == newest
            && !self.exit_sent
        {
            self.exit_sent = true;
            frames.push(Frame::json(tag::EXIT, end));
        }
        Some(frames)
    }

    fn take(&mut self, frame: &Frame) -> Option<Over> {
        let (number, signal_or_offset) = (self.number, frame.as_number().unwrap_or(0));
        lock(&self.far.heard).push(Heard {
            at: Instant::now(),
            stream: number,
            tag: frame.tag,
            number: signal_or_offset,
        });
        match self.took(frame) {
            Ok(over) => over,
            Err(what) => {
                let tag = frame.tag;
                self.far
                    .fault(format!("stream {number}, frame {tag:#x}: {what}"));
                Some(Over::Fault)
            }
        }
    }

    fn took(&mut self, frame: &Frame) -> Result<Option<Over>, String> {
        let mut inside = self.session.now();
        let inside = &mut *inside;
        let limit = self.session.input_limit();
        let newest = inside.newest;
        let viewer = match inside.viewers.get_mut(&self.viewer) {
            Some(viewer) if viewer.epoch == self.epoch => viewer,
            _ => return Ok(Some(Over::Old)),
        };
        if !self.control && !matches!(frame.tag, tag::HOLD_ACK | tag::DETACH) {
            return Err("one who looks may not say this".to_owned());
        }
        let bad = |error: WireError| error.to_string();
        let received = viewer.input.len() as u64;
        match frame.tag {
            tag::INPUT => {
                let input = Input::read(frame).map_err(bad)?;
                let end = input.at + input.bytes.len() as u64;
                if input.at > received {
                    return Err(format!(
                        "a gap in the input from {received} to {}",
                        input.at
                    ));
                }
                if end > self.told.0 + limit {
                    return Err(format!("{end} bytes of input after {}", self.told.0));
                }
                if viewer.eofs > 0 && end > received {
                    return Err("input after its end".to_owned());
                }
                let known = (received.min(end) - input.at) as usize;
                let at = input.at as usize;
                if viewer.input[at..at + known] != input.bytes[..known] {
                    return Err(format!("other input at {at} than before"));
                }
                viewer.input.extend_from_slice(&input.bytes[known..]);
            }
            tag::INEOF => {
                let at = frame.as_number().map_err(bad)?;
                if at != received {
                    return Err(format!("the input ends at {at} and not at {received}"));
                }
                viewer.eofs = 1;
            }
            tag::HOLD_ACK => {
                let at = frame.as_number().map_err(bad)?;
                if at <= self.acked {
                    return Err(format!("{at} acknowledged after {}", self.acked));
                }
                if at > self.sent + u64::from(self.exit_sent) {
                    return Err(format!("{at} acknowledged and {} sent", self.sent));
                }
                self.acked = at;
                viewer.acked = viewer.acked.max(at.min(newest));
                if at > newest {
                    inside.heard_end = true;
                    return Ok(Some(Over::Done));
                }
            }
            tag::SIGNAL | tag::HOLD_CLOSE => {
                let (number, name) = if frame.tag == tag::SIGNAL {
                    let signal = Signal::read(frame).map_err(bad)?;
                    (signal.number, Some(signal.name))
                } else {
                    let close = Close::read(frame).map_err(bad)?;
                    if close.everything {
                        return Err("only a node may end everything".to_owned());
                    }
                    (close.number, None)
                };
                if number > viewer.done + 1 {
                    return Err(format!("number {number} after {}", viewer.done));
                }
                if number == viewer.done + 1 {
                    viewer.done = number;
                    match name {
                        Some(name) => viewer.signals.push(name),
                        None => viewer.closes += 1,
                    }
                }
            }
            tag::RESIZE => viewer.sizes.push(Resize::read(frame).map_err(bad)?),
            tag::DETACH => {
                viewer.detached += 1;
                return Ok(Some(Over::Done));
            }
            _ => return Err("nothing that belongs here".to_owned()),
        }
        Ok(None)
    }

    fn end(&mut self, over: Over) {
        self.session.set(|inside| {
            if let Some(viewer) = inside.viewers.get_mut(&self.viewer)
                && viewer.epoch == self.epoch
            {
                viewer.attached = false;
                viewer.cancelled += u32::from(over == Over::Cancelled);
            }
        });
    }
}

/// Counts down to the byte at which the link breaks.
struct Brittle {
    far: Arc<Far>,
    left: Option<u64>,
    /// Which of the two directions.
    way: usize,
    quiet: bool,
}

impl Brittle {
    /// How many of `count` bytes still go through.
    fn through(&self, count: usize) -> io::Result<usize> {
        match self.left {
            Some(0) => Err(Ended::connection(Code::Cut).into()),
            Some(left) => Ok(usize::try_from(left).map_or(count, |left| left.min(count))),
            None => Ok(count),
        }
    }

    /// So many went through. Behind the last one it breaks at once, before anybody can answer.
    fn went(&mut self, count: usize) {
        lock(&self.far.bytes)[self.way] += count as u64;
        if let Some(left) = &mut self.left {
            *left -= count as u64;
            if *left == 0 {
                *lock(&self.far.broken) += 1;
                if !self.quiet {
                    self.far.dialer.cut_all();
                }
            }
        }
    }
}

struct BrittleRead(BoxRead, Brittle);

impl AsyncRead for BrittleRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let BrittleRead(inner, brittle) = &mut *self;
        let most = brittle.through(into.remaining())?;
        let mut part = ReadBuf::new(into.initialize_unfilled_to(most));
        std::task::ready!(Pin::new(inner).poll_read(cx, &mut part))?;
        let count = part.filled().len();
        into.advance(count);
        brittle.went(count);
        Poll::Ready(Ok(()))
    }
}

struct BrittleWrite(BoxWrite, Brittle);

impl AsyncWrite for BrittleWrite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let BrittleWrite(inner, brittle) = &mut *self;
        let most = brittle.through(bytes.len())?;
        let count = std::task::ready!(Pin::new(&mut *inner).poll_write(cx, &bytes[..most]))?;
        brittle.went(count);
        if brittle.quiet && brittle.left == Some(0) {
            // Ends it at once. Whether the other side has heard it is no matter.
            let _ = Pin::new(inner).poll_shutdown(cx);
        }
        Poll::Ready(Ok(count))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// An error as a node gives it.
pub fn interrupted() -> ErrorBody {
    ErrorBody::new(ErrorCode::Failed, "Its holder is gone without a record.")
        .with_details(json!({ "state": "interrupted" }))
}

/// Long enough for everything that is on its way, and short beside every pause.
pub const A_MOMENT: Duration = Duration::from_millis(40);

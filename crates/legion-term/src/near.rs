//! The caller's half of a terminal or a program on another machine. It dials again by itself after a
//! cut, sends again what the other side has not taken, and goes on where the output stopped.
//!
//! ```text
//! Connecting --OK, HELLO--> Live --the stream breaks--> Away --HELLO--> Live
//! Connecting --the stream breaks--> Connecting      the same start, the same viewer, a higher epoch
//! Live, Away --EXIT--> Ended        also for one that ended meanwhile: its last screen comes first
//! Connecting, Live, Away --refused, unknown there, or away for too long--> Gone
//! Connecting, Live, Away --detach--> Detached
//! ```
//!
//! What keeps every byte in its place, whatever the link does:
//!
//! - **Input** stays on a [`Tape`] until INPUT_ACK covers it. After a cut the other side says in
//!   HELLO how much it has, and the rest is sent again. The end of the input counts as one more byte.
//! - **Signals and CLOSE** have a number each, and are sent again until one is reported as done.
//! - **Output** has offsets. What was there already is dropped, and anything missing is a fault. The
//!   caller says with [`shown`](NearHandle::shown) how far it is, and only that is acknowledged. So
//!   one who is slow holds the program back and not this process's memory.
//! - **The start** is repeated with the same viewer until the first answer, and afterwards it is
//!   never sent again: a program that is gone is not started a second time.
//!
//! Whoever reads frames here never waits for whoever shows them, nor for a write to the network.
//! Otherwise two full directions would wait for each other for ever.
//!
//! No terminal and no process is touched here, since the phone app uses this as it is.

use std::collections::VecDeque;
use std::fmt;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::{Bytes, BytesMut};
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::channel::FailMsg;
use legion_wire::hold::{
    Close, HoldExit, HoldHello, HoldKind, HoldOk, HoldOpen, HoldState, Input, InputAck, Mode,
    Output, OutputFrom, Resize, Signal, SignalName, Snapshot,
};
use legion_wire::tape::Tape;
use legion_wire::{
    BoxRead, BoxWrite, Code, DialError, Dialer, Frame, FrameReader, FrameWriter, Kind, PeerRef,
    StreamIo, WireError, Zip, clean, tag,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

/// How much input of a program on pipes may wait for its acknowledgement. The holder queues as much.
const PIPES_INPUT: usize = 4 * 1024 * 1024;
/// The same for a terminal.
const TTY_INPUT: usize = 1024 * 1024;
/// How much a person may type into a terminal that is out of reach.
const KEYS_AWAY: usize = 4 * 1024;
/// How much output of a program on pipes comes without an acknowledgement.
const PIPES_OUTPUT: u64 = 4 * 1024 * 1024;
/// The same for a terminal: what a holder keeps of it while nobody looks, and the window of a viewer.
const TTY_OUTPUT: u64 = 1024 * 1024 + 64 * 1024;
/// One who counts to the end of a frame sends that much more.
const ONE_MORE: u64 = 1024 * 1024;
/// Output that was shown is acknowledged at once when it is so much.
const ACK_BYTES: u64 = 16 * 1024;
/// And less than that after this time.
const ACK_TIME: Duration = Duration::from_millis(50);
/// How much input goes out in one write. A signal waits for no more than that.
const PIECE: usize = 64 * 1024;
/// No stream ever gets so far. An offset beyond this is no offset, and counting on from it could run
/// over.
const FARTHEST: u64 = 1 << 60;
/// More signals than anybody sends into a link that is down.
const MAX_ORDERS: usize = 256;
/// Output below this size is put together while it waits, or a program that writes single bytes
/// would fill the memory with what surrounds them.
const SMALL: usize = 1024;
/// Nothing more is put to so much of it. With one piece more, a length still fits into 16 bits.
const TOGETHER: usize = 16 * 1024;

/// How long a goodbye waits until the other side has heard it, one new connection included.
const GOODBYE: Duration = Duration::from_secs(2);
/// Once nothing can be written any more, the other side is listened to as long as it says something
/// within this time.
const SILENCE: Duration = Duration::from_secs(2);
/// How long one attempt to get back may take.
const REDIAL_WAIT: Duration = Duration::from_secs(5);
/// What a dialler may take longer than it was told.
const DIAL_GRACE: Duration = Duration::from_secs(1);
/// The time away is counted in steps of at most this length, so that sleep can be told from it.
const STEP: Duration = Duration::from_secs(5);
/// A step that took so much longer than it should was spent asleep.
const ASLEEP: Duration = Duration::from_secs(5);
/// A stream that lived so long was a good one: the row of pauses begins anew, without a pause.
const LIVED: Duration = Duration::from_secs(1);
/// One that was shorter and moved so much was worth having, too. But whatever it moved, the next one
/// is not dialled at once, or a link that breaks all the time would be dialled all the time.
const MOVED: u64 = 64 * 1024;
/// The pauses before each new attempt, in milliseconds. The last one is for all that follow.
const PAUSES: [u64; 7] = [0, 250, 500, 1000, 2000, 4000, 5000];
/// The pauses while the other machine changes its version of legion, which takes it a second.
const UPDATE_PAUSES: [u64; 5] = [300, 600, 1000, 2000, 5000];
/// A hint ends the pause at once. Hints without end still leave so much between two attempts.
const HINT_PAUSE: Duration = Duration::from_millis(50);
/// How often a machine without room is asked again at first, before the caller hears of it.
const ASK_AGAIN: u32 = 3;

/// For how long a machine that is out of reach is waited for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AwayLimit {
    /// Until the caller leaves.
    #[default]
    Endless,
    /// So long, without the time in which this machine was asleep.
    Awake(Duration),
    /// So long by the clock on the wall, sleep included.
    Wall(Duration),
}

/// How a [`NearHold`] behaves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NearOptions {
    /// How long it may take until the machine is reached for the first time.
    pub wait: Duration,
    /// How long it may take from then on until it has answered. The start of a program can take a
    /// few seconds on a slow machine.
    pub answer: Duration,
    /// How long the machine is waited for when it goes away. Before its first answer, too: what was
    /// to be started may run there, and nobody else would ever hear of it.
    pub away: AwayLimit,
    /// Every byte of a terminal counts, as for an ssh client, which cannot take a picture in place
    /// of them: output begins at `have` of the OPEN, or at 0, and a SNAPSHOT is a fault. It is always
    /// so for pipes and for what was started for ssh.
    pub every_byte: bool,
}

impl Default for NearOptions {
    /// As `legion term` needs it.
    fn default() -> NearOptions {
        NearOptions {
            wait: Duration::from_millis(2500),
            answer: Duration::from_secs(30),
            away: AwayLimit::Endless,
            every_byte: false,
        }
    }
}

/// What happens at a terminal or a program.
#[derive(Clone, Debug, PartialEq)]
pub enum NearEvent {
    /// It wrote something. Goes on from where the last one ended.
    Output(Output),
    /// Paint this in place of everything there is. The output goes on behind it.
    Snapshot(Snapshot),
    /// The title, the size or the number of viewers changed.
    State(HoldState),
    /// The machine is out of reach. It is dialled until it is back.
    Away {
        /// Since when.
        since: Instant,
    },
    /// It goes on.
    Back {
        /// After how long.
        after: Duration,
    },
    /// The program ended, and everything it wrote came before this. The last event.
    Exit(HoldExit),
    /// It could not be opened, it is not there any more, or it was waited for long enough. The last
    /// event.
    Gone(ErrorBody),
}

impl NearEvent {
    /// The offset to give to [`NearHandle::shown`] once this was shown, if it is something to show.
    pub fn upto(&self) -> Option<u64> {
        match self {
            NearEvent::Output(output) => Some(output.at + output.bytes.len() as u64),
            NearEvent::Snapshot(snapshot) => Some(snapshot.at),
            _ => None,
        }
    }
}

/// How it is with a [`NearHold`].
#[derive(Clone, Debug, PartialEq)]
pub enum NearState {
    /// It has not answered yet.
    Connecting,
    /// It is there.
    Live,
    /// It is out of reach.
    Away {
        /// Since when.
        since: Instant,
        /// How many bytes were typed since then and will be sent.
        kept: u64,
        /// How many were refused, see [`NearHandle::try_input`].
        refused: u64,
    },
    /// The program ended, or was ended.
    Ended,
    /// It is not there any more, or was given up.
    Gone(ErrorBody),
    /// This side left.
    Detached,
}

/// 16 random hex digits: the name of one viewer, for [`HoldOpen::viewer`].
pub fn new_viewer() -> Result<String, ErrorBody> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Could not read random bytes from the operating system: {error}."),
        )
    })?;
    Ok(format!("{:016x}", u64::from_be_bytes(bytes)))
}

/// An open terminal or program under [`view`](crate::view) and [`exec`](crate::exec).
///
/// It is kept open by a task of its own. Whoever holds this takes the events with
/// [`next`](NearHold::next), and everything else goes through its [`handle`](NearHold::handle).
///
/// [`close`](NearHold::close) ends the program and [`detach`](NearHold::detach) leaves it. Dropping
/// this without either means that the program here is gone: that ends what runs on pipes or was
/// started for ssh, and only detaches from any other terminal.
pub struct NearHold {
    handle: NearHandle,
    /// Cancelled when this is dropped.
    gone: CancellationToken,
}

/// The way to a [`NearHold`] for other tasks than the one that takes its events.
#[derive(Clone)]
pub struct NearHandle {
    shared: Arc<Shared>,
}

impl NearHold {
    /// Opens it. Comes back when the other side has answered, or with the reason why it did not
    /// within the time of `options`. A start is repeated with the same viewer until then, so it is
    /// never made twice.
    ///
    /// If the link breaks before the answer, this waits as long as [`NearOptions::away`] says. Who
    /// wants to leave earlier uses [`start`](NearHold::start).
    pub async fn open(
        dialer: Arc<dyn Dialer>,
        to: PeerRef,
        open: HoldOpen,
        options: NearOptions,
    ) -> Result<NearHold, ErrorBody> {
        let hold = NearHold::start(dialer, to, open, options);
        hold.opened().await?;
        Ok(hold)
    }

    /// Begins to open it and comes back at once, so that input can be taken before the other side
    /// has answered. Called inside a tokio runtime.
    ///
    /// `open` names the viewer ([`new_viewer`]) and its first epoch. The size in it follows
    /// [`resize`](NearHandle::resize).
    pub fn start(
        dialer: Arc<dyn Dialer>,
        to: PeerRef,
        open: HoldOpen,
        options: NearOptions,
    ) -> NearHold {
        let wrong = wrong_in(&open);
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new(open, options.every_byte)),
            ok: OnceLock::new(),
            changed: Notify::new(),
            out: Notify::new(),
            kick: Notify::new(),
        });
        let gone = CancellationToken::new();
        if let Some(wrong) = wrong {
            shared.state().give_up(wrong);
        } else {
            let mut driver = Driver::new(Arc::clone(&shared), dialer, to, &options);
            let (shared, gone) = (Arc::clone(&shared), gone.clone());
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    () = shared.abandoned(&gone) => {}
                    () = driver.run() => {}
                }
            });
        }
        NearHold {
            handle: NearHandle { shared },
            gone,
        }
    }

    /// Waits until the other side has answered, or says why it never will.
    pub async fn opened(&self) -> Result<(), ErrorBody> {
        let opened = |state: &mut State| {
            if state.known {
                return Some(Ok(()));
            }
            match &state.link {
                Link::Gone(error) => Some(Err(error.clone())),
                _ => None,
            }
        };
        self.handle.shared.until(opened).await
    }

    /// What the other side answered when it was opened. `None` before that.
    pub fn ok(&self) -> Option<&HoldOk> {
        self.handle.shared.ok.get()
    }

    /// The next event, or `None` after the last one. Nothing is lost if this is dropped while it
    /// waits, as in a `select!`.
    ///
    /// What is there is given out even if the machine is away, and [`NearEvent::Away`] and
    /// [`NearEvent::Back`] come before it. Several short cuts in a row can look like one.
    pub async fn next(&mut self) -> Option<NearEvent> {
        let shared = &self.handle.shared;
        let event = shared.until(State::next_event).await;
        if matches!(event, Some(NearEvent::Exit(_))) {
            // Only now may its acknowledgement go out.
            shared.out.notify_one();
        }
        event
    }

    /// The way to it for other tasks.
    pub fn handle(&self) -> &NearHandle {
        &self.handle
    }

    /// Ends the program, and waits until the other side has taken that: at most 2 s, one new
    /// connection included. `false` if that is not known.
    pub async fn close(self) -> bool {
        let shared = &self.handle.shared;
        let Some(number) = shared.state().close() else {
            return shared.state().is_over_there();
        };
        shared.changed.notify_waiters();
        shared.out.notify_one();
        shared.kick.notify_one();
        let heard = shared.until(|state| state.closed(number));
        let heard = timeout(GOODBYE, heard).await.unwrap_or(false);
        shared.state().leave(heard);
        heard
    }

    /// Leaves the terminal, and the program goes on. Input and signals that are still here are sent
    /// first, and that is waited for: at most 2 s, one new connection included. `false` if it is not
    /// known whether all of it arrived, or if some was thrown away because this viewer may only look.
    /// Whether the goodbye itself was heard makes no difference to that.
    ///
    /// A program on pipes has only this one viewer, and ends without it.
    pub async fn detach(self) -> bool {
        let shared = &self.handle.shared;
        shared.state().detach();
        shared.changed.notify_waiters();
        shared.out.notify_one();
        shared.kick.notify_one();
        let left = shared.until(|state| state.detached());
        let left = timeout(GOODBYE, left).await;
        let mut state = shared.state();
        // That nobody heard the goodbye casts no doubt on what arrived before it.
        let arrived = left.unwrap_or_else(|_| state.nothing_lost());
        state.leave(false);
        arrived
    }
}

impl Drop for NearHold {
    fn drop(&mut self) {
        let shared = &self.handle.shared;
        shared.state().abandon();
        shared.changed.notify_waiters();
        shared.out.notify_one();
        self.gone.cancel();
    }
}

impl fmt::Debug for NearHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NearHold")
            .field("state", &self.handle.state())
            .finish_non_exhaustive()
    }
}

impl NearHandle {
    /// How it is right now.
    pub fn state(&self) -> NearState {
        self.shared.state().now()
    }

    /// Everything before this offset of the output was shown, or written to where it belongs, and
    /// may be acknowledged ([`NearEvent::upto`]). Without this the program stops writing after a
    /// while.
    pub fn shown(&self, upto: u64) {
        self.shared.state().output.shown(upto, Instant::now());
        self.shared.out.notify_one();
    }

    /// Gives `bytes` to the program, also while the machine is away, and waits while there is no
    /// room: at most 4 MiB may be on their way to a program on pipes, and 1 MiB to a terminal, which
    /// takes only 4 KiB while it is away. `false` if nothing more is taken, because the program
    /// ended, the input was finished or this viewer may only look.
    ///
    /// What is taken leaves `bytes` at its front. So if this is dropped while it waits, `bytes` is
    /// exactly what was not taken. Only one task at a time should call it, or the parts mix.
    ///
    /// If the next answer says that this viewer may only look, what was given before it and has not
    /// arrived is thrown away. It never runs later, when he may do more again.
    pub async fn input(&self, bytes: &mut Bytes) -> bool {
        while !bytes.is_empty() {
            let taken = self.shared.until(|state| state.take_input(bytes)).await;
            if !taken {
                return false;
            }
            self.shared.out.notify_one();
        }
        self.shared.state().takes_input()
    }

    /// Gives keys to a terminal if there is room for all of them, and never waits. `false` if none
    /// of them was taken.
    ///
    /// While a terminal is away it takes 4 KiB. After the first keys that were refused it takes none
    /// until it is back, so that no command ever arrives with a hole in it. How many were kept and
    /// refused stands in [`NearState::Away`]. For one who may only look by then, they are thrown away
    /// as in [`input`](NearHandle::input).
    pub fn try_input(&self, keys: &[u8]) -> bool {
        let taken = self.shared.state().try_input(keys);
        self.shared.out.notify_one();
        taken
    }

    /// Ends the input. The program sees that after the last byte, and a terminal takes no notice.
    pub fn finish(&self) {
        self.shared.state().input.finish();
        self.shared.changed.notify_waiters();
        self.shared.out.notify_one();
    }

    /// Sends a signal to the program, once, as soon as the machine is there. `false` if it cannot be
    /// sent any more. For one who may only look by then, it is thrown away.
    pub fn signal(&self, name: SignalName) -> bool {
        let taken = self.shared.state().signal(name);
        self.shared.out.notify_one();
        taken
    }

    /// The window has this size now.
    pub fn resize(&self, size: Resize) {
        self.shared.state().resize(size);
        self.shared.out.notify_one();
    }
}

impl fmt::Debug for NearHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NearHandle")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

/// What makes an OPEN useless wherever it is sent.
fn wrong_in(open: &HoldOpen) -> Option<ErrorBody> {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let wrong = if open.viewer.len() != 16 || !open.viewer.bytes().all(hex) {
        "The name of a viewer is 16 hex digits."
    } else if open.start.is_some() == open.attach.is_some() {
        "Say either what to start or what to look at."
    } else if open.epoch.max(open.have.unwrap_or(0)) > FARTHEST {
        "The epoch or the offset is too large."
    } else {
        return None;
    };
    Some(ErrorBody::new(ErrorCode::InvalidArgs, wrong))
}

/// What the task that keeps it open shares with its callers.
struct Shared {
    state: Mutex<State>,
    /// The first answer.
    ok: OnceLock<HoldOk>,
    /// Told to all who wait for something in `state`.
    changed: Notify,
    /// Told to the writer when there may be something to send.
    out: Notify,
    /// Ends a pause between two attempts.
    kick: Notify,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing here can panic half way, so a poisoned lock still holds a whole state.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until `ready` gives something.
    async fn until<T>(&self, mut ready: impl FnMut(&mut State) -> Option<T>) -> T {
        loop {
            // Hears of everything from here on, before it is first asked.
            let changed = self.changed.notified();
            if let Some(out) = ready(&mut self.state()) {
                return out;
            }
            changed.await;
        }
    }

    /// Comes back when nobody holds the [`NearHold`] any more. One that has seen the program end is
    /// given a moment, in which the other side hears that and can clear away.
    async fn abandoned(&self, gone: &CancellationToken) {
        gone.cancelled().await;
        let seen = self.state().output.exit_given;
        if seen {
            sleep(GOODBYE).await;
        }
    }

    /// Reads frames until the stream ends, one way or another.
    async fn read(&self, frames: &mut FrameReader<BoxRead>) -> Stop {
        loop {
            let (frame, went) = match frames.next().await {
                Ok(Some(frame)) => (frame.tag, self.state().take(&frame)),
                // A stream that ends without having said so was cut, unless this side left.
                Ok(None) => {
                    self.state().ended_well = true;
                    return Stop::cut(false);
                }
                Err(error) => return Stop::from(error),
            };
            if frame == tag::OK
                && let Some(ok) = &self.state().ok
            {
                self.ok.get_or_init(|| ok.clone());
            }
            self.changed.notify_waiters();
            if frame == tag::HOLD_HELLO {
                self.out.notify_one();
            }
            if let Err(stop) = went {
                return stop;
            }
        }
    }

    /// Writes OPEN, and after the HELLO whatever there is to say. Comes back when nothing follows any
    /// more, or nothing can be written.
    async fn write(
        &self,
        frames: &mut FrameWriter<BoxWrite>,
        open: Frame,
    ) -> Result<(), WireError> {
        frames.send(open).await?;
        loop {
            let batch = self.state().outgoing(Instant::now());
            if !batch.frames.is_empty() {
                frames.send_all(batch.frames).await?;
                if batch.last {
                    return Ok(());
                }
                continue;
            }
            match batch.later {
                Some(at) => tokio::select! {
                    () = sleep_until(at) => {}
                    () = self.out.notified() => {}
                },
                None => self.out.notified().await,
            }
        }
    }
}

/// Frames to be sent now, and when to ask again.
#[derive(Default)]
struct Batch {
    frames: Vec<Frame>,
    later: Option<Instant>,
    /// Nothing comes after them.
    last: bool,
}

/// Why a stream is not used any more.
#[derive(Debug)]
enum Stop {
    /// It broke, or the other side has no time: dial again.
    Cut {
        /// What the other side gave as a reason.
        why: Option<ErrorBody>,
        /// Whether something may run there. Only the other side can say that nothing does.
        ran: bool,
        /// It is starting anew.
        restart: bool,
    },
    /// The other side does not want it.
    Refused {
        error: ErrorBody,
        /// As for a cut.
        ran: bool,
    },
    /// The other side does not keep to the rules.
    Fault(String),
    /// Output that had to come is not there.
    Missing,
    /// The machine has not answered in time.
    TooLate,
    /// The caller left before anything was sent.
    Left,
}

impl Stop {
    /// It broke without a word.
    fn cut(restart: bool) -> Stop {
        Stop::Cut {
            why: None,
            ran: true,
            restart,
        }
    }

    /// What a reason for not going on means. Some of them pass.
    fn refused(fail: FailMsg, restart: bool) -> Stop {
        let FailMsg { error, ran } = fail;
        match error.code {
            ErrorCode::Busy | ErrorCode::Timeout | ErrorCode::Unreachable => Stop::Cut {
                why: Some(error),
                ran,
                restart,
            },
            _ => Stop::Refused { error, ran },
        }
    }

    /// The code for the halves that are dropped now.
    fn code(&self) -> Code {
        match self {
            Stop::Cut { .. } => Code::Cut,
            Stop::Fault(_) => Code::Protocol,
            // Nobody comes back for it.
            Stop::Refused { .. } | Stop::Missing | Stop::TooLate | Stop::Left => Code::Cancelled,
        }
    }
}

impl From<WireError> for Stop {
    fn from(error: WireError) -> Stop {
        match error {
            WireError::Io(_) => Stop::cut(false),
            WireError::End(ended) => {
                let restart = ended.code == Code::Restart;
                match FailMsg::of_reset(&ended) {
                    Some(fail) => Stop::refused(fail, restart),
                    // It would say the same each time. But if the whole connection ended that way,
                    // it was about something else on it.
                    None if ended.code == Code::Protocol && !ended.whole_connection => {
                        Stop::Fault("it did not understand this side".to_owned())
                    }
                    None => Stop::cut(restart),
                }
            }
            other => Stop::Fault(other.to_string()),
        }
    }
}

/// What REFUSED says, without control characters. Whatever was refused does not run.
fn refusal(frame: &Frame) -> Result<FailMsg, WireError> {
    let error: Value = frame.parse()?;
    FailMsg::read(&Frame::json(
        tag::FAIL,
        &json!({ "error": error, "ran": false }),
    ))
}

/// How it is with the link.
#[derive(Clone, Debug)]
enum Link {
    Connecting,
    Live,
    Away { since: Instant },
    Ended,
    Gone(ErrorBody),
    Detached,
}

impl Link {
    fn is_final(&self) -> bool {
        matches!(self, Link::Ended | Link::Gone(_) | Link::Detached)
    }
}

/// How far the present stream is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// There is none.
    None,
    /// OPEN is on its way.
    Asked,
    /// OK came. HELLO follows.
    Answered,
    /// Everything may flow.
    Attached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leaving {
    Detach,
    Close,
}

/// All that is known of it. Pure: frames go in and come out, and nothing waits here.
struct State {
    /// What was asked for at first.
    open: HoldOpen,
    /// The epoch of the next stream.
    epoch: u64,
    /// Every byte of the output counts.
    every_byte: bool,
    link: Link,
    stage: Stage,
    /// An OPEN went out, so something may have been started.
    contacted: bool,
    /// A HELLO came at some time.
    known: bool,
    ok: Option<HoldOk>,
    kind: HoldKind,
    /// Whether this viewer may do more than look. An answer that takes this away counts at once, and
    /// one that gives it back from its HELLO on, when nothing from before is left.
    control: bool,
    /// What the last answer said about that.
    granted: bool,
    /// Something that was given was thrown away, because this viewer may only look.
    lost: bool,
    leaving: Option<Leaving>,
    /// DETACH was sent on the present stream.
    detach_sent: bool,
    /// The other side ended the present stream, and so has read all that was sent on it.
    ended_well: bool,
    /// When the HELLO of the present stream came.
    attached_at: Option<Instant>,
    /// When the last frame came.
    heard: Instant,
    size: Option<Resize>,
    /// The size has to be sent beside the one in OPEN.
    size_due: bool,
    input: ToProgram,
    orders: Orders,
    output: FromProgram,
    /// Since when it is away as far as the caller knows.
    gone_since: Instant,
    /// Events about the link, which overtake the output.
    away: Option<Instant>,
    back: Option<Duration>,
    /// The last event was given out.
    over: bool,
}

impl State {
    fn new(open: HoldOpen, every_byte: bool) -> State {
        // What is attached to is a terminal until the answer says otherwise.
        let kind = open
            .start
            .as_ref()
            .map_or(HoldKind::Tty, |start| start.kind);
        let ssh = open.start.as_ref().is_some_and(|start| start.ssh.is_some());
        let every_byte = every_byte || ssh || kind == HoldKind::Pipes;
        let size = open.start.as_ref().map(|start| (start.cols, start.rows));
        let size = match (open.cols, open.rows) {
            (Some(cols), Some(rows)) => Some((cols, rows)),
            _ => size,
        };
        let next = if every_byte {
            Some(open.have.unwrap_or(0))
        } else {
            open.have
        };
        State {
            epoch: open.epoch,
            every_byte,
            link: Link::Connecting,
            stage: Stage::None,
            contacted: false,
            known: false,
            ok: None,
            kind,
            control: open.mode == Mode::Control,
            granted: false,
            lost: false,
            leaving: None,
            detach_sent: false,
            ended_well: false,
            attached_at: None,
            heard: Instant::now(),
            size: size.map(|(cols, rows)| Resize {
                cols,
                rows,
                pixels: None,
            }),
            size_due: false,
            input: ToProgram::new(),
            orders: Orders::default(),
            output: FromProgram::new(next),
            gone_since: Instant::now(),
            away: None,
            back: None,
            over: false,
            open,
        }
    }

    fn now(&self) -> NearState {
        match &self.link {
            Link::Connecting => NearState::Connecting,
            Link::Live => NearState::Live,
            Link::Away { since } => NearState::Away {
                since: *since,
                // One who may only look by now has given it for nothing.
                kept: if self.control {
                    self.input.since_cut()
                } else {
                    0
                },
                refused: self.input.refused,
            },
            Link::Ended => NearState::Ended,
            Link::Gone(error) => NearState::Gone(error.clone()),
            Link::Detached => NearState::Detached,
        }
    }

    // What the caller does.

    fn takes_input(&self) -> bool {
        self.control && !self.input.finished && !self.link.is_final() && self.leaving.is_none()
    }

    /// How much input there is room for now.
    fn input_room(&self) -> usize {
        match self.kind {
            HoldKind::Pipes => self.input.room(PIPES_INPUT),
            HoldKind::Tty => {
                let room = self.input.room(TTY_INPUT);
                if matches!(self.link, Link::Live) {
                    return room;
                }
                let kept = usize::try_from(self.input.since_cut()).unwrap_or(usize::MAX);
                room.min(KEYS_AWAY.saturating_sub(kept))
            }
        }
    }

    /// Moves what there is room for from `bytes`. `None`: there is none now.
    fn take_input(&mut self, bytes: &mut Bytes) -> Option<bool> {
        if !self.takes_input() {
            return Some(false);
        }
        let room = self.input_room();
        if room == 0 {
            return None;
        }
        self.input.tape.push(bytes.split_to(room.min(bytes.len())));
        Some(true)
    }

    fn try_input(&mut self, keys: &[u8]) -> bool {
        if !self.takes_input() {
            return false;
        }
        let away = self.kind == HoldKind::Tty && !matches!(self.link, Link::Live);
        let fits = keys.len() <= self.input_room() && !(away && self.input.refused > 0);
        if fits {
            self.input.tape.push(Bytes::copy_from_slice(keys));
        } else {
            self.input.refused += keys.len() as u64;
        }
        fits
    }

    fn signal(&mut self, name: SignalName) -> bool {
        let may = self.control && !self.link.is_final() && self.leaving.is_none();
        may && self.orders.waiting.len() < MAX_ORDERS && {
            self.orders.add(Order::Signal(name));
            true
        }
    }

    fn resize(&mut self, size: Resize) {
        self.size_due |= self.size != Some(size);
        self.size = Some(size);
    }

    /// Wants the program to end. Gives the number to wait for, or `None` if there is nothing that
    /// could be told.
    fn close(&mut self) -> Option<u64> {
        if !self.contacted && !self.link.is_final() {
            // And nothing will be started.
            self.link = Link::Ended;
        }
        if self.link.is_final() || !self.control {
            return None;
        }
        self.leaving = Some(Leaving::Close);
        Some(self.orders.add(Order::Close))
    }

    /// Whether the program has surely ended, or never began.
    fn is_over_there(&self) -> bool {
        match &self.link {
            Link::Ended => true,
            Link::Gone(error) => !self.contacted || error.code == ErrorCode::NotFound,
            _ => false,
        }
    }

    fn closed(&self, number: u64) -> Option<bool> {
        if self.orders.done >= number || self.output.exit {
            return Some(true);
        }
        if self.orders.given < number {
            // It was thrown away.
            return Some(false);
        }
        self.link.is_final().then(|| self.is_over_there())
    }

    fn detach(&mut self) {
        if self.link.is_final() {
            return;
        }
        self.leaving = Some(Leaving::Detach);
        // Without a stream nobody looks from here, and if nothing waits there is nothing to say.
        if !self.contacted || (self.stage == Stage::None && self.arrived()) {
            self.link = Link::Detached;
        }
    }

    /// Once this side has left: whether all that was typed arrived.
    fn detached(&self) -> Option<bool> {
        self.link.is_final().then(|| self.nothing_lost())
    }

    /// Whether all that was typed is known to have arrived by now.
    fn nothing_lost(&self) -> bool {
        !self.lost && self.detached_by_this()
    }

    /// The caller said goodbye.
    fn leave(&mut self, ended: bool) {
        if !self.link.is_final() {
            self.link = if ended { Link::Ended } else { Link::Detached };
        }
    }

    /// The caller is gone.
    fn abandon(&mut self) {
        self.leave(false);
        if self.output.exit_given {
            // Who takes the end and goes has seen what came before it.
            self.output.shown(u64::MAX, Instant::now());
        }
    }

    fn next_event(&mut self) -> Option<Option<NearEvent>> {
        if let Some(since) = self.away.take() {
            return Some(Some(NearEvent::Away { since }));
        }
        if let Some(after) = self.back.take() {
            return Some(Some(NearEvent::Back { after }));
        }
        if let Some(event) = self.output.next_event() {
            self.over = matches!(event, NearEvent::Exit(_) | NearEvent::Gone(_));
            return Some(Some(event));
        }
        self.over.then_some(None)
    }

    // What the task does.

    /// A stream is there. Gives its OPEN, or nothing if the caller left before anything was sent.
    fn contact(&mut self) -> Option<HoldOpen> {
        if self.link.is_final() {
            return None;
        }
        let mut open = self.open.clone();
        if let Some(ok) = &self.ok {
            // It answered once, so it is there or gone. It must not be started a second time.
            open.start = None;
            open.attach = Some(ok.id.clone());
        }
        open.epoch = self.epoch;
        self.epoch += 1;
        if let Some(size) = self.size {
            (open.cols, open.rows) = (Some(size.cols), Some(size.rows));
        }
        // OPEN has no place for the pixels.
        self.size_due = self.size.is_some_and(|size| size.pixels.is_some());
        open.have = self.output.ask(self.output_window());
        self.contacted = true;
        self.stage = Stage::Asked;
        self.detach_sent = false;
        self.ended_well = false;
        self.attached_at = None;
        self.heard = Instant::now();
        Some(open)
    }

    fn output_window(&self) -> u64 {
        match self.kind {
            HoldKind::Tty => TTY_OUTPUT,
            HoldKind::Pipes => PIPES_OUTPUT,
        }
    }

    /// What a frame of the other side changes.
    fn take(&mut self, frame: &Frame) -> Result<(), Stop> {
        self.heard = Instant::now();
        if self.output.exit {
            // Everything was said.
            return Ok(());
        }
        match (self.stage, frame.tag) {
            (_, tag::FAIL) => Err(Stop::refused(FailMsg::read(frame)?, false)),
            (_, tag::REFUSED) => Err(Stop::refused(refusal(frame)?, false)),
            (Stage::Asked, tag::OK) => self.answered(frame.parse()?),
            (Stage::Answered, tag::HOLD_HELLO) => self.attached(&frame.parse()?),
            (Stage::Attached, tag::OUTPUT) => {
                let window = self.output_window();
                self.output.wrote(Output::read(frame)?, window)
            }
            (Stage::Attached, tag::SNAPSHOT) if self.every_byte => Err(Stop::Missing),
            (Stage::Attached, tag::SNAPSHOT) => {
                let snapshot = Snapshot::read(frame)?;
                if snapshot.at > FARTHEST {
                    return Err(WireError::Bad("a number is too large").into());
                }
                self.output.painted(snapshot);
                Ok(())
            }
            (Stage::Attached, tag::INPUT_ACK) => {
                let ack = InputAck::read(frame)?;
                self.orders.finished(ack.signal);
                Ok(self.input.ack(ack.at)?)
            }
            (Stage::Attached, tag::STATE) => {
                let mut state: HoldState = frame.parse()?;
                state.title = state.title.as_deref().map(clean);
                self.output.changed(state);
                Ok(())
            }
            (Stage::Attached, tag::EXIT) => {
                let mut exit: HoldExit = frame.parse()?;
                exit.signal = exit.signal.as_deref().map(clean);
                exit.ended = clean(&exit.ended);
                exit.lost |= self.every_byte && self.output.is_short();
                self.output.exited(exit);
                self.link = Link::Ended;
                Ok(())
            }
            _ if frame.skip => Ok(()),
            (_, tag) => Err(WireError::Unknown { tag }.into()),
        }
    }

    fn answered(&mut self, mut ok: HoldOk) -> Result<(), Stop> {
        ok.id = clean(&ok.id);
        ok.name = ok.name.as_deref().map(clean);
        if self.ok.as_ref().is_some_and(|before| before.id != ok.id) {
            return Err(Stop::Fault("another terminal answered".to_owned()));
        }
        self.kind = ok.kind;
        self.every_byte |= ok.kind == HoldKind::Pipes;
        self.granted = ok.mode == Mode::Control;
        self.control &= self.granted;
        self.stage = Stage::Answered;
        self.ok.get_or_insert(ok);
        Ok(())
    }

    fn attached(&mut self, hello: &HoldHello) -> Result<(), Stop> {
        let (input_at, signal_at) = (hello.input_at, hello.signal_at);
        if input_at.max(signal_at) > FARTHEST {
            return Err(WireError::Bad("a number is too large").into());
        }
        let first = !self.known;
        self.input.attached(input_at, first)?;
        self.orders.attached(signal_at, first);
        if !self.control {
            // It was given before anybody knew that this viewer may only look. If he may do more
            // some day, a command from long ago must not run then.
            self.lost |= !self.arrived();
            self.input.forget();
            self.orders.forget();
            // Once more without it, so that the other side finds no gap in what he gives then.
            self.input.attached(input_at, false)?;
            self.orders.attached(signal_at, false);
        }
        self.control = self.granted;
        self.output.attached(hello.newest);
        self.known = true;
        self.stage = Stage::Attached;
        self.attached_at = Some(Instant::now());
        if matches!(self.link, Link::Away { .. }) {
            self.back = Some(self.gone_since.elapsed());
        }
        self.link = Link::Live;
        Ok(())
    }

    /// What can be sent now.
    fn outgoing(&mut self, now: Instant) -> Batch {
        let mut batch = Batch::default();
        if self.stage != Stage::Attached {
            return batch;
        }
        match self.output.ack(now) {
            Ack::Now(offset) => batch.frames.push(Frame::number(tag::HOLD_ACK, offset)),
            Ack::Later(at) => batch.later = Some(at),
            Ack::Nothing => {}
        }
        if self.output.exit {
            batch.last = self.output.all_told();
            return batch;
        }
        if self.control {
            self.orders.send(&mut batch.frames);
            if self.leaving != Some(Leaving::Close) {
                if std::mem::take(&mut self.size_due)
                    && let Some(size) = self.size
                {
                    batch.frames.push(size.frame());
                }
                self.input.send(&mut batch.frames);
            }
        }
        if self.leaving == Some(Leaving::Detach) && (self.input.all_sent() || !self.control) {
            batch.frames.push(Frame::new(tag::DETACH, Bytes::new()));
            batch.last = true;
            self.detach_sent = true;
        }
        batch
    }

    /// Whether the other side has all input and every signal.
    fn arrived(&self) -> bool {
        // The end of the input is nothing to wait for if this viewer has none to give.
        let end = self.input.finished && self.control;
        let all = self.input.tape.end() + u64::from(end);
        self.input.has >= all && self.orders.waiting.is_empty()
    }

    /// Whether the end of the stream is all that was still to come.
    fn detached_by_this(&self) -> bool {
        self.arrived() || (self.detach_sent && self.ended_well)
    }

    /// The stream is gone. Whether it has to be opened again.
    fn cut(&mut self, now: Instant) -> bool {
        self.stage = Stage::None;
        if self.link.is_final() {
            return false;
        }
        if self.leaving == Some(Leaving::Detach) && self.detached_by_this() {
            self.link = Link::Detached;
            return false;
        }
        if matches!(self.link, Link::Live) {
            self.link = Link::Away { since: now };
            self.input.cut();
            // Who has not heard yet that it came back goes on waiting.
            if self.back.take().is_none() {
                self.gone_since = now;
                self.away = Some(now);
            }
        }
        true
    }

    fn give_up(&mut self, error: ErrorBody) {
        self.stage = Stage::None;
        if !self.link.is_final() {
            self.output
                .queue
                .push_back(Queued::Event(NearEvent::Gone(error.clone())));
            self.link = Link::Gone(error);
        }
    }

    /// How many bytes were moved so far, in both directions. A picture of the screen is none of
    /// them: the program may write much while hardly anything gets through.
    fn moved(&self) -> u64 {
        self.output.came + self.input.has
    }
}

/// The number on the wire for one that is counted from the beginning of this viewer. They differ if
/// somebody else used its name before, or if the holder has forgotten it since.
fn on_the_wire(number: u64, from: i64) -> u64 {
    number.saturating_add_signed(from)
}

/// The same backwards. What is before the beginning of this viewer is its beginning.
fn here(number: u64, from: i64) -> u64 {
    number.saturating_add_signed(-from)
}

/// What [`on_the_wire`] adds so that `number` becomes `wire`. Neither is beyond [`FARTHEST`].
fn offset_between(number: u64, wire: u64) -> i64 {
    wire.cast_signed() - number.cast_signed()
}

/// The input on its way to the program.
struct ToProgram {
    /// What INPUT_ACK has not covered.
    tape: Tape,
    /// What is added to an offset on the tape to get the one on the wire, see [`on_the_wire`].
    from: i64,
    /// How far the present stream is. Counted like the tape, as everything below.
    sent: u64,
    /// What the other side has for sure, the end of the input included.
    has: u64,
    /// There will be no more input. That counts as one byte behind the last one.
    finished: bool,
    finish_sent: bool,
    /// The end of the tape when the last stream broke.
    cut_at: u64,
    /// Bytes that were refused since then.
    refused: u64,
}

impl ToProgram {
    fn new() -> ToProgram {
        ToProgram {
            tape: Tape::new(PIPES_INPUT),
            from: 0,
            sent: 0,
            has: 0,
            finished: false,
            finish_sent: false,
            cut_at: 0,
            refused: 0,
        }
    }

    fn room(&self, limit: usize) -> usize {
        limit.saturating_sub((self.tape.end() - self.tape.base()) as usize)
    }

    fn finish(&mut self) {
        self.finished = true;
    }

    fn since_cut(&self) -> u64 {
        self.tape.end() - self.cut_at
    }

    fn cut(&mut self) {
        self.cut_at = self.tape.end();
        self.refused = 0;
    }

    fn all_sent(&self) -> bool {
        self.sent == self.tape.end() && self.finish_sent == self.finished
    }

    /// The other side has everything before `input_at`, and gets the rest.
    fn attached(&mut self, input_at: u64, first: bool) -> Result<(), WireError> {
        let (base, end) = (self.tape.base(), self.tape.end());
        // A holder knows only its last viewers. To one that has forgotten this one, it is a new one:
        // that does no harm if nothing is under way, and otherwise the holder refuses the gap.
        let forgotten = base == end && input_at < on_the_wire(end, self.from);
        if first || forgotten {
            self.from = offset_between(base, input_at);
        }
        let has = here(input_at, self.from);
        if has > self.tape.end() + u64::from(self.finished) {
            return Err(WireError::Bad("it has more input than there was"));
        }
        self.has = self.has.max(has);
        self.finish_sent = has > self.tape.end();
        // One that has less than it acknowledged says so when it gets what follows.
        self.sent = has.clamp(self.tape.base(), self.tape.end());
        Ok(())
    }

    /// Nothing that is here goes out any more.
    fn forget(&mut self) {
        let end = self.tape.end();
        let _ = self.tape.ack(end);
        self.has = self.has.max(end);
        self.sent = end;
    }

    fn ack(&mut self, at: u64) -> Result<(), WireError> {
        let (at, end) = (here(at, self.from), self.tape.end());
        if at > end + u64::from(self.finished) {
            return Err(WireError::Bad("it has taken more input than there was"));
        }
        self.has = self.has.max(at);
        // Not beyond the end, which is all that could be wrong with it.
        let _ = self.tape.ack(at.min(end));
        // What it has need not be sent, and is not on the tape any more.
        self.sent = self.sent.max(at.min(end));
        self.finish_sent |= at > end;
        Ok(())
    }

    /// The next piece.
    fn send(&mut self, frames: &mut Vec<Frame>) {
        let mut left = PIECE;
        // It never asks for what was acknowledged: `sent` is never behind that.
        for mut part in self.tape.since(self.sent).unwrap_or_default() {
            part.truncate(left);
            left -= part.len();
            let at = on_the_wire(self.sent, self.from);
            self.sent += part.len() as u64;
            frames.push(Input { at, bytes: part }.frame());
            if left == 0 {
                break;
            }
        }
        if self.finished && !self.finish_sent && self.sent == self.tape.end() {
            self.finish_sent = true;
            let at = on_the_wire(self.sent, self.from);
            frames.push(Frame::number(tag::INEOF, at));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    Signal(SignalName),
    Close,
}

/// What is done once, by its number.
#[derive(Default)]
struct Orders {
    /// Those that were not reported as done.
    waiting: VecDeque<(u64, Order)>,
    /// Like [`ToProgram::from`].
    from: i64,
    /// The last number that was given out, counted from 1 as everything below.
    given: u64,
    /// The last one that the present stream carried.
    sent: u64,
    /// The last one that was done.
    done: u64,
}

impl Orders {
    fn add(&mut self, order: Order) -> u64 {
        self.given += 1;
        self.waiting.push_back((self.given, order));
        self.given
    }

    fn attached(&mut self, signal_at: u64, first: bool) {
        let forgotten = self.waiting.is_empty() && signal_at < on_the_wire(self.done, self.from);
        if first || forgotten {
            self.from = offset_between(self.done, signal_at);
        }
        self.finished(signal_at);
        self.sent = self.done;
    }

    /// Nothing that waits goes out any more, and its numbers are free.
    fn forget(&mut self) {
        self.waiting.clear();
        self.given = self.done;
        self.sent = self.done;
    }

    fn finished(&mut self, signal_at: u64) {
        let done = here(signal_at, self.from).min(self.given);
        self.done = self.done.max(done);
        while self
            .waiting
            .front()
            .is_some_and(|(number, _)| *number <= self.done)
        {
            self.waiting.pop_front();
        }
    }

    fn send(&mut self, frames: &mut Vec<Frame>) {
        for (number, order) in &self.waiting {
            if *number <= self.sent {
                continue;
            }
            self.sent = *number;
            let number = on_the_wire(*number, self.from);
            frames.push(match order {
                Order::Signal(name) => Signal {
                    number,
                    name: *name,
                }
                .frame(),
                Order::Close => Close {
                    number,
                    everything: false,
                }
                .frame(),
            });
        }
    }
}

/// How many bytes are between two offsets.
fn between(from: u64, to: u64) -> usize {
    usize::try_from(to.saturating_sub(from)).unwrap_or(usize::MAX)
}

/// What waits for the caller.
enum Queued {
    Event(NearEvent),
    Small(Small),
}

/// Small pieces of output, put together also if the program writes to its two outputs in turns.
struct Small {
    at: u64,
    bytes: BytesMut,
    /// Where they were written and how many of them each time. Never empty, and no entry is 0.
    runs: VecDeque<(OutputFrom, u16)>,
}

impl Small {
    fn new(piece: &Output) -> Small {
        let mut small = Small {
            at: piece.at,
            bytes: BytesMut::new(),
            runs: VecDeque::new(),
        };
        small.push(piece);
        small
    }

    /// Adds what follows. Both are small enough for the length of a run.
    fn push(&mut self, piece: &Output) {
        let len = piece.bytes.len() as u16;
        self.bytes.extend_from_slice(&piece.bytes);
        match self.runs.back_mut() {
            Some((from, run)) if *from == piece.from => *run += len,
            _ => self.runs.push_back((piece.from, len)),
        }
    }

    /// Takes the first of them, all that were written to the same place.
    fn take(&mut self) -> Option<Output> {
        let (from, len) = self.runs.pop_front()?;
        let bytes = self.bytes.split_to(len.into()).freeze();
        let at = self.at;
        self.at += bytes.len() as u64;
        Some(Output { at, from, bytes })
    }

    /// Keeps only the first `len` bytes.
    fn truncate(&mut self, len: usize) {
        let mut more = self.bytes.len().saturating_sub(len);
        self.bytes.truncate(len);
        while more > 0
            && let Some((_, run)) = self.runs.back_mut()
        {
            let less = more.min(usize::from(*run));
            more -= less;
            *run -= less as u16;
            if *run == 0 {
                self.runs.pop_back();
            }
        }
    }
}

enum Ack {
    Nothing,
    Now(u64),
    Later(Instant),
}

/// The output on its way to the caller.
struct FromProgram {
    /// The offset that comes next. `None`: a picture of the screen.
    next: Option<u64>,
    /// How many bytes came, without those that were here already.
    came: u64,
    /// The offset behind what the caller took from here.
    given: u64,
    /// Where the present stream began.
    asked: u64,
    /// The offset behind the last picture.
    painted_at: u64,
    /// What the caller has shown, here or before it came here.
    shown: u64,
    /// The last acknowledgement on the present stream.
    told: u64,
    /// Since when something was shown that was not acknowledged.
    told_since: Option<Instant>,
    /// What the other side had written when the present stream began.
    promised: u64,
    queue: VecDeque<Queued>,
    /// EXIT came.
    exit: bool,
    /// The caller has it.
    exit_given: bool,
}

impl FromProgram {
    fn new(next: Option<u64>) -> FromProgram {
        FromProgram {
            next,
            came: 0,
            given: 0,
            asked: 0,
            painted_at: 0,
            shown: next.unwrap_or(0),
            told: 0,
            told_since: None,
            promised: 0,
            queue: VecDeque::new(),
            exit: false,
            exit_given: false,
        }
    }

    /// The offset to ask for.
    ///
    /// For pipes the other side takes it as an acknowledgement, and sends a whole window more. So with
    /// a caller who is slow, a link that breaks again and again would fill the memory. What is more
    /// than a window ahead of him is forgotten here, and comes again when he is that far.
    fn ask(&mut self, window: u64) -> Option<u64> {
        let most = self.seen().saturating_add(window).max(self.given);
        let have = self.next?.min(most);
        self.next = Some(have);
        self.asked = have;
        self.queue.retain_mut(|queued| match queued {
            Queued::Event(NearEvent::Output(Output { at, bytes, .. })) => {
                bytes.truncate(between(*at, have));
                !bytes.is_empty()
            }
            Queued::Small(small) => {
                small.truncate(between(small.at, have));
                !small.bytes.is_empty()
            }
            Queued::Event(_) => true,
        });
        Some(have)
    }

    /// How far the caller is, by all that is known.
    fn seen(&self) -> u64 {
        self.shown.max(self.painted_at)
    }

    fn attached(&mut self, newest: u64) {
        self.promised = newest;
        // An acknowledgement may have been lost with the link.
        self.told = 0;
        self.told_since = None;
    }

    fn wrote(&mut self, output: Output, window: u64) -> Result<(), Stop> {
        let next = self.next.unwrap_or(0);
        let end = output.at + output.bytes.len() as u64;
        if output.at > next {
            return Err(Stop::Missing);
        }
        if end <= next {
            return Ok(());
        }
        if end > self.seen().max(self.asked) + window + ONE_MORE {
            return Err(WireError::Bad("more output came than was to come").into());
        }
        let new = Output {
            at: next,
            from: output.from,
            bytes: output.bytes.slice((next - output.at) as usize..),
        };
        self.next = Some(end);
        self.came += new.bytes.len() as u64;
        if new.bytes.len() >= SMALL {
            self.queue.push_back(Queued::Event(NearEvent::Output(new)));
        } else if let Some(Queued::Small(last)) = self.queue.back_mut()
            && last.bytes.len() < TOGETHER
        {
            last.push(&new);
        } else {
            self.queue.push_back(Queued::Small(Small::new(&new)));
        }
        Ok(())
    }

    fn painted(&mut self, mut snapshot: Snapshot) {
        self.next = Some(snapshot.at);
        self.painted_at = snapshot.at;
        // A picture that nobody has seen is worth nothing beside this one, and neither is what came
        // after it. So a caller who is far behind never has more than one of them waiting.
        let older = |queued: &Queued| matches!(queued, Queued::Event(NearEvent::Snapshot(_)));
        if let Some(place) = self.queue.iter().position(older) {
            let mut state = None;
            for old in self.queue.drain(place..) {
                let skipped = match old {
                    Queued::Event(NearEvent::Snapshot(old)) => old.skipped,
                    Queued::Event(NearEvent::Output(old)) => old.bytes.len() as u64,
                    Queued::Small(small) => small.bytes.len() as u64,
                    Queued::Event(NearEvent::State(old)) => {
                        state = Some(old);
                        0
                    }
                    Queued::Event(_) => 0,
                };
                snapshot.skipped = snapshot.skipped.saturating_add(skipped);
            }
            if let Some(state) = state {
                self.changed(state);
            }
        }
        self.queue
            .push_back(Queued::Event(NearEvent::Snapshot(snapshot)));
    }

    /// Only the newest of them says anything.
    fn changed(&mut self, state: HoldState) {
        for queued in &mut self.queue {
            if let Queued::Event(NearEvent::State(waiting)) = queued {
                *waiting = state;
                return;
            }
        }
        self.queue.push_back(Queued::Event(NearEvent::State(state)));
    }

    /// The other side wrote more than it has sent.
    fn is_short(&self) -> bool {
        self.next.unwrap_or(0) < self.promised
    }

    fn exited(&mut self, exit: HoldExit) {
        self.exit = true;
        self.queue.push_back(Queued::Event(NearEvent::Exit(exit)));
    }

    fn next_event(&mut self) -> Option<NearEvent> {
        let event = match self.queue.pop_front()? {
            Queued::Event(event) => event,
            Queued::Small(mut small) => {
                let output = small.take()?;
                if !small.runs.is_empty() {
                    self.queue.push_front(Queued::Small(small));
                }
                NearEvent::Output(output)
            }
        };
        self.exit_given |= matches!(event, NearEvent::Exit(_));
        self.given = event.upto().unwrap_or(self.given);
        Some(event)
    }

    fn shown(&mut self, upto: u64, now: Instant) {
        let upto = upto.min(self.next.unwrap_or(0));
        if upto > self.shown {
            self.shown = upto;
            self.told_since.get_or_insert(now);
        }
    }

    /// What may be acknowledged. The end counts as one more byte.
    fn to_tell(&self) -> u64 {
        let end = self.next.unwrap_or(0);
        if self.exit_given && self.shown >= end {
            end + 1
        } else {
            self.shown
        }
    }

    fn all_told(&self) -> bool {
        self.exit_given && self.told > self.next.unwrap_or(0)
    }

    fn ack(&mut self, now: Instant) -> Ack {
        let to_tell = self.to_tell();
        if to_tell <= self.told {
            return Ack::Nothing;
        }
        // The first one of a stream, the last one of all, and one for a lot do not wait.
        if self.told > 0
            && !self.exit_given
            && to_tell - self.told < ACK_BYTES
            && let Some(since) = self.told_since
            && now < since + ACK_TIME
        {
            return Ack::Later(since + ACK_TIME);
        }
        self.told = to_tell;
        self.told_since = None;
        Ack::Now(to_tell)
    }
}

/// How long somebody still waits.
#[derive(Debug)]
enum Patience {
    /// For the first answer.
    Opening { until: Instant },
    /// For a machine that was there.
    Away(AwayClock),
}

impl Patience {
    /// `None` is without end.
    fn left(&self) -> Option<Duration> {
        match self {
            Patience::Opening { until } => Some(until.saturating_duration_since(Instant::now())),
            Patience::Away(clock) => clock.left(),
        }
    }

    fn is_over(&self) -> bool {
        self.left() == Some(Duration::ZERO)
    }

    /// At most `planned` was waited since the last step. Whether this machine slept meanwhile.
    fn step(&mut self, planned: Duration) -> bool {
        match self {
            Patience::Opening { .. } => false,
            Patience::Away(clock) => clock.step(planned, Instant::now(), SystemTime::now()),
        }
    }
}

/// Counts how long a machine is away.
///
/// The clock that tokio counts with stands still during sleep on Linux and macOS and goes on during
/// it on Windows. So sleep is known by a step that took far longer than it should, whichever clock
/// shows that.
#[derive(Debug)]
struct AwayClock {
    limit: AwayLimit,
    /// The time of the last step, by both clocks.
    last: (Instant, SystemTime),
    awake: Duration,
    all: Duration,
}

impl AwayClock {
    fn new(limit: AwayLimit, now: Instant, wall: SystemTime) -> AwayClock {
        AwayClock {
            limit,
            last: (now, wall),
            awake: Duration::ZERO,
            all: Duration::ZERO,
        }
    }

    fn step(&mut self, planned: Duration, now: Instant, wall: SystemTime) -> bool {
        let took = now.saturating_duration_since(self.last.0);
        // Somebody may have set it back, and then it says nothing.
        let on_the_wall = wall.duration_since(self.last.1).unwrap_or_default();
        self.last = (now, wall);
        let most = planned + ASLEEP;
        self.awake += if took > most { planned } else { took };
        // A clock on the wall that is a little off must not count.
        self.all += if on_the_wall > most {
            on_the_wall.max(took)
        } else {
            took
        };
        took > most || on_the_wall > most
    }

    fn left(&self) -> Option<Duration> {
        match self.limit {
            AwayLimit::Endless => None,
            AwayLimit::Awake(limit) => Some(limit.saturating_sub(self.awake)),
            AwayLimit::Wall(limit) => Some(limit.saturating_sub(self.all)),
        }
    }
}

/// The pauses between attempts.
#[derive(Debug)]
struct Row {
    pauses: &'static [u64],
    at: usize,
}

impl Row {
    fn usual() -> Row {
        Row {
            pauses: &PAUSES,
            at: 0,
        }
    }

    /// The same without the first attempt, which does not wait.
    fn short() -> Row {
        Row {
            pauses: &PAUSES,
            at: 1,
        }
    }

    fn pause(&self) -> Duration {
        Duration::from_millis(self.pauses[self.at])
    }

    fn step(&mut self) {
        self.at = (self.at + 1).min(self.pauses.len() - 1);
    }

    /// The other machine starts anew. Said again, it goes on with the row it is in.
    fn update(&mut self) {
        if self.pauses != UPDATE_PAUSES {
            *self = Row {
                pauses: &UPDATE_PAUSES,
                at: 0,
            };
        }
    }
}

/// The task that keeps it open.
struct Driver {
    shared: Arc<Shared>,
    dialer: Arc<dyn Dialer>,
    to: PeerRef,
    /// How long the first answer may take once the machine was reached.
    answer: Duration,
    limit: AwayLimit,
    patience: Patience,
    row: Row,
    /// What the pauses count from: the last attempt, or the end of the last stream.
    since: Instant,
    /// Whether an OPEN ever went out.
    contacted: bool,
    /// A stream broke or stayed silent after an OPEN, or the other side says that something may run,
    /// and there was no answer yet. So something may run there that nobody has heard of.
    unheard: bool,
    /// How often the machine said that it has no time, without having started anything.
    refused: u32,
    /// Why the last attempt failed.
    why: Option<ErrorBody>,
}

impl Driver {
    fn new(
        shared: Arc<Shared>,
        dialer: Arc<dyn Dialer>,
        to: PeerRef,
        options: &NearOptions,
    ) -> Driver {
        let now = Instant::now();
        Driver {
            shared,
            dialer,
            to,
            answer: options.answer,
            limit: options.away,
            patience: Patience::Opening {
                until: later(now, options.wait),
            },
            row: Row::usual(),
            since: now,
            contacted: false,
            unheard: false,
            refused: 0,
            why: None,
        }
    }

    async fn run(&mut self) {
        if let Err(error) = self.keep_open().await {
            self.shared.state().give_up(error);
        }
        self.shared.changed.notify_waiters();
    }

    /// Comes back when there is nothing left to keep open.
    async fn keep_open(&mut self) -> Result<(), ErrorBody> {
        loop {
            let io = self.dial().await?;
            let before = self.shared.state().moved();
            let stop = self.talk(io).await;
            self.since = Instant::now();
            let (attached_at, known, moved, over) = {
                let state = self.shared.state();
                (
                    state.attached_at,
                    state.known,
                    state.moved() - before,
                    state.link.is_final(),
                )
            };
            if over {
                return Ok(());
            }
            let (why, ran, restart) = match stop {
                Stop::Left => return Ok(()),
                Stop::TooLate => {
                    self.unheard = !known;
                    self.why = None;
                    return Err(self.too_late());
                }
                Stop::Refused { error, ran } => {
                    // This is the answer to every OPEN before it, too.
                    self.unheard = !known && ran;
                    return Err(self.refused(error));
                }
                Stop::Missing => return Err(self.missing()),
                Stop::Fault(what) => return Err(self.fault(&what)),
                Stop::Cut { why, ran, restart } => (why, ran, restart),
            };
            self.unheard = !known && (self.unheard || ran);
            let was_there = attached_at.is_some();
            let opening = self.is_opening();
            let first = opening && why.is_none();
            if first || attached_at.is_some_and(|at| self.since - at >= LIVED) {
                self.row = Row::usual();
            } else if moved >= MOVED {
                self.row = Row::short();
            }
            if first || was_there {
                self.went_away();
            } else if opening && let Some(why) = &why {
                // What may run there is asked for as long as an answer may take.
                self.refused += u32::from(!restart && !(ran && self.starts()));
                if self.refused > ASK_AGAIN {
                    return Err(self.may_run(why.clone()));
                }
            }
            self.why = why;
            if restart {
                self.row.update();
            }
            let again = self.shared.state().cut(self.since);
            self.shared.changed.notify_waiters();
            if !again {
                return Ok(());
            }
        }
    }

    /// Opens a stream, as often as it takes.
    async fn dial(&mut self) -> Result<StreamIo, ErrorBody> {
        let (dialer, to) = (Arc::clone(&self.dialer), self.to.clone());
        // Asked for before the first attempt, so that one that comes during it counts.
        let mut hint = dialer.hint(&to);
        let mut hinted = false;
        loop {
            let mut slept = false;
            loop {
                let pause = self.row.pause();
                let pause = if hinted { pause.min(HINT_PAUSE) } else { pause };
                let wait = (self.since + pause).saturating_duration_since(Instant::now());
                if wait.is_zero() {
                    break;
                }
                let wait = self.patience.left().map_or(wait, |left| left.min(wait));
                let kicked = tokio::select! {
                    biased;
                    () = self.shared.kick.notified() => true,
                    () = &mut hint, if !hinted => {
                        hinted = true;
                        false
                    }
                    () = sleep(wait) => false,
                };
                slept |= self.patience.step(wait);
                // Who has just woken up tries once in any case: that is when it can work.
                if self.patience.is_over() && !slept {
                    return Err(self.too_late());
                }
                if kicked || slept {
                    break;
                }
            }
            if hinted {
                self.row.at = 0;
                hint = dialer.hint(&to);
                hinted = false;
            }
            self.row.step();
            self.since = Instant::now();

            // Who was never there gets all the time there is, in one attempt.
            let most = if self.contacted {
                REDIAL_WAIT
            } else {
                Duration::MAX
            };
            let wait = match self.patience.left() {
                Some(left) if !left.is_zero() => left.min(most),
                _ => REDIAL_WAIT,
            };
            let planned = wait + DIAL_GRACE;
            let mut open = pin!(timeout(planned, dialer.open(&to, Kind::Hold, wait)));
            let opened = loop {
                tokio::select! {
                    opened = &mut open => break opened,
                    () = &mut hint, if !hinted => hinted = true,
                }
            };
            self.patience.step(planned);
            let error = match opened {
                Ok(Ok(opened)) => return Ok(opened.io),
                Ok(Err(error)) => error,
                Err(_) => DialError::Unreachable {
                    tried: Vec::new(),
                    waited_ms: u64::try_from(planned.as_millis()).unwrap_or(u64::MAX),
                },
            };
            let for_good = match &error {
                DialError::NoKey | DialError::Refused { .. } | DialError::Unsupported { .. } => {
                    true
                }
                // The node of this machine may be starting anew, too.
                DialError::NoNode | DialError::Cancelled => !self.contacted,
                DialError::Unreachable { .. } | DialError::Busy | DialError::Io { .. } => false,
            };
            // Whoever has no room is there.
            let gone = !matches!(error, DialError::Busy);
            let error = error.into_error(&self.to.machine);
            if for_good {
                return Err(error);
            }
            self.why = Some(error);
            if gone && self.unheard && self.is_opening() {
                self.went_away();
            }
            if self.patience.is_over() {
                return Err(self.too_late());
            }
        }
    }

    /// Uses a stream until it ends.
    async fn talk(&mut self, io: StreamIo) -> Stop {
        let StreamIo {
            recv,
            send,
            reset_with,
            ..
        } = io;
        // If this task is dropped, the program here is gone, and the other side should know.
        reset_with.set(Code::Cancelled);
        let Some(open) = self.shared.state().contact() else {
            return Stop::Left;
        };
        if !self.contacted {
            self.contacted = true;
            self.patience = Patience::Opening {
                until: later(Instant::now(), self.answer),
            };
        }
        let shared = Arc::clone(&self.shared);
        let mut frames = FrameReader::new(recv);
        // Nothing that goes this way is ever packed.
        let mut out = FrameWriter::new(send, Zip::Off);
        let stop = {
            let mut read = pin!(shared.read(&mut frames));
            let mut write = pin!(shared.write(&mut out, Frame::json(tag::OPEN, &open)));
            // Since when nothing is written any more.
            let mut written_at = None;
            let mut restart = false;
            loop {
                let (stage, heard) = {
                    let state = shared.state();
                    (state.stage, state.heard)
                };
                let wait = if let Some(at) = written_at {
                    // What was written last is still on its way, however long the other side had
                    // nothing to say before. Who leaves now takes it back.
                    let silent_at = heard.max(at) + SILENCE;
                    let wait = silent_at.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        break Stop::cut(restart);
                    }
                    Some(wait)
                } else if stage != Stage::Attached {
                    // A connection that is dead is ended by the node, and so is this stream. Only if
                    // nobody waits any longer may it be given up here: to the other side that looks
                    // as if the program at this end were gone, and it would end its own.
                    Some(self.patience.left().map_or(STEP, |left| left.min(STEP)))
                } else {
                    None
                };
                let pause = async {
                    match wait {
                        Some(wait) => sleep(wait).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    stop = &mut read => break match stop {
                        Stop::Cut { why, ran, restart: again } => Stop::Cut {
                            why,
                            ran,
                            restart: restart || again,
                        },
                        other => other,
                    },
                    written = &mut write, if written_at.is_none() => {
                        written_at = Some(Instant::now());
                        match written {
                            // What the other side still has to say is worth hearing in both cases.
                            Ok(()) | Err(WireError::Io(_)) => {}
                            Err(WireError::End(ended)) => restart = ended.code == Code::Restart,
                            Err(WireError::TooBig { .. }) => {
                                let error = ErrorBody::new(
                                    ErrorCode::InvalidArgs,
                                    "The command line and its environment are too long.",
                                );
                                break Stop::Refused { error, ran: false };
                            }
                            Err(other) => break Stop::Fault(other.to_string()),
                        }
                    }
                    () = pause => {
                        if written_at.is_none() && shared.state().stage != Stage::Attached {
                            self.patience.step(STEP);
                            if self.patience.is_over() {
                                break Stop::TooLate;
                            }
                        }
                    }
                }
            }
        };
        if shared.state().attached_at.is_none() {
            self.patience.step(STEP);
        }
        reset_with.set(stop.code());
        stop
    }

    fn is_opening(&self) -> bool {
        matches!(self.patience, Patience::Opening { .. })
    }

    /// From now on it is waited for as one that was there.
    fn went_away(&mut self) {
        let clock = AwayClock::new(self.limit, self.since, SystemTime::now());
        self.patience = Patience::Away(clock);
    }

    fn machine(&self) -> &str {
        &self.to.machine
    }

    /// It was waited for long enough.
    fn too_late(&mut self) -> ErrorBody {
        let machine = self.machine().to_owned();
        let why = self.why.take();
        let (code, text) = match &self.patience {
            Patience::Away(clock) => {
                let time = match clock.limit {
                    AwayLimit::Awake(time) | AwayLimit::Wall(time) => spell(time),
                    AwayLimit::Endless => "a long time".to_owned(),
                };
                let text = format!(
                    "{machine} did not come back for {time}, so it is not waited for any longer."
                );
                (ErrorCode::Unreachable, text)
            }
            Patience::Opening { .. } => {
                // Nobody knows more about a machine that was never there.
                if let Some(why) = why {
                    return self.may_run(why);
                }
                let text = format!("{machine} was reached and has not answered.");
                (ErrorCode::Timeout, text)
            }
        };
        let error = ErrorBody::new(code, text).with_hint("Try again in a moment.");
        let error = self.may_run(error);
        match why {
            Some(why) => error.with_details(json!({ "last": why })),
            None => error,
        }
    }

    /// The error, and beside it what nobody has heard of. Otherwise whoever reads it would start the
    /// same once more.
    fn may_run(&self, mut error: ErrorBody) -> ErrorBody {
        if self.unheard && self.starts() {
            let machine = self.machine();
            if !error.message.ends_with(['.', '!', '?']) {
                error.message.push('.');
            }
            error
                .message
                .push_str(" What was to be started there may run.");
            error.hint = Some(format!(
                "`legion --on {machine} term.list` shows what runs there."
            ));
        }
        self.named(error)
    }

    /// Whether this was to start something, and not to look at what runs.
    fn starts(&self) -> bool {
        self.shared.state().open.start.is_some()
    }

    /// The error with the machine it is about.
    fn named(&self, error: ErrorBody) -> ErrorBody {
        match error.machine {
            Some(_) => error,
            None => error.with_machine(self.machine()),
        }
    }

    fn refused(&self, error: ErrorBody) -> ErrorBody {
        let machine = self.machine();
        let was_there = self.shared.state().ok.is_some();
        if was_there && is_forgotten(&error) {
            return ErrorBody::new(
                ErrorCode::NotFound,
                format!("What ran on {machine} is gone: the machine was restarted, or it was ended while it was out of reach."),
            )
            .with_hint(format!("`legion --on {machine} term.list` shows what runs there."))
            .with_machine(machine)
            .with_details(json!({ "said": error }));
        }
        self.may_run(error)
    }

    fn missing(&self) -> ErrorBody {
        let machine = self.machine();
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Output of the program on {machine} is lost, so it cannot go on here."),
        )
        .with_machine(machine)
    }

    fn fault(&self, what: &str) -> ErrorBody {
        let machine = self.machine();
        ErrorBody::new(
            ErrorCode::Failed,
            format!("The legion on {machine} and this one do not understand each other: {what}."),
        )
        .with_hint(format!(
            "Update both with `legion meta.update` and `legion --on {machine} meta.update`."
        ))
        .with_machine(machine)
    }
}

/// A time that far from now, or one that never comes.
fn later(now: Instant, time: Duration) -> Instant {
    const YEARS: Duration = Duration::from_secs(10 * 365 * 24 * 3600);
    now + time.min(YEARS)
}

/// Whether the other side says that it has no such terminal any more. `interrupted` is how it calls
/// one whose holder vanished without a record.
fn is_forgotten(error: &ErrorBody) -> bool {
    let detail = |name: &str| {
        let details = error.details.as_ref()?;
        Some(details.get(name)?.as_str()? == "interrupted")
    };
    error.code == ErrorCode::NotFound
        || detail("unknown_code") == Some(true)
        || detail("state") == Some(true)
}

/// A time in words, for somebody who waited for it.
fn spell(time: Duration) -> String {
    let seconds = time.as_secs();
    let (count, unit) = match seconds {
        0 => return format!("{} ms", time.as_millis()),
        _ if seconds.is_multiple_of(3600) => (seconds / 3600, "hour"),
        _ if seconds.is_multiple_of(60) => (seconds / 60, "minute"),
        _ => (seconds, "second"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use legion_wire::hold::{HoldStart, Run};

    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const SECOND: Duration = Duration::from_secs(1);
    const HOUR: Duration = Duration::from_secs(3600);

    fn open(kind: HoldKind) -> HoldOpen {
        HoldOpen {
            v: 1,
            start: Some(HoldStart {
                kind,
                run: Run::Line("make".to_owned()),
                cwd: None,
                env: Vec::new(),
                cols: 80,
                rows: 24,
                xpixel: None,
                ypixel: None,
                modes: Vec::new(),
                name: None,
                ssh: None,
            }),
            attach: None,
            viewer: "00000000000000a1".to_owned(),
            epoch: 1,
            cols: None,
            rows: None,
            mode: Mode::Control,
            have: None,
            history: 0,
            colors: None,
            caps: Vec::new(),
            as_principal: "owner".to_owned(),
        }
    }

    fn output(at: u64, from: OutputFrom, bytes: &[u8]) -> Output {
        Output {
            at,
            from,
            bytes: Bytes::copy_from_slice(bytes),
        }
    }

    fn picture(at: u64, skipped: u64) -> Snapshot {
        Snapshot {
            at,
            cols: 80,
            rows: 24,
            skipped,
            bytes: Bytes::from_static(b"\x1b[H"),
        }
    }

    fn title(title: &str) -> HoldState {
        HoldState {
            title: Some(title.to_owned()),
            ..HoldState::default()
        }
    }

    fn events(from: &mut FromProgram) -> Vec<NearEvent> {
        std::iter::from_fn(|| from.next_event()).collect()
    }

    #[test]
    fn the_pauses_grow_to_five_seconds_and_are_short_during_an_update() {
        let take = |row: &mut Row, count: usize| {
            (0..count)
                .map(|_| {
                    let pause = row.pause();
                    row.step();
                    pause.as_millis()
                })
                .collect::<Vec<_>>()
        };
        let mut row = Row::usual();
        assert_eq!(
            take(&mut row, 9),
            [0, 250, 500, 1000, 2000, 4000, 5000, 5000, 5000]
        );
        row.update();
        assert_eq!(take(&mut row, 2), [300, 600]);
        row.update();
        assert_eq!(take(&mut row, 4), [1000, 2000, 5000, 5000]);
    }

    #[test]
    fn sleep_counts_only_by_the_clock_on_the_wall() {
        let (now, wall) = (Instant::now(), SystemTime::UNIX_EPOCH + 1000 * HOUR);
        let limit = 600 * SECOND;
        let clock = |limit| AwayClock::new(limit, now, wall);

        // Two hours asleep in the middle, once with a clock that stands still meanwhile and once
        // with one that goes on.
        for tokio_slept in [Duration::ZERO, 2 * HOUR] {
            let mut awake = clock(AwayLimit::Awake(limit));
            let mut on_the_wall = clock(AwayLimit::Wall(3 * HOUR));
            let mut times = (now, wall);
            for step in 0..119 {
                times = (times.0 + STEP, times.1 + STEP);
                let sleeps = step == 50;
                if sleeps {
                    times = (times.0 + tokio_slept, times.1 + 2 * HOUR);
                }
                assert_eq!(awake.step(STEP, times.0, times.1), sleeps);
                assert_eq!(on_the_wall.step(STEP, times.0, times.1), sleeps);
            }
            assert_eq!(awake.left(), Some(STEP));
            assert_eq!(on_the_wall.left(), Some(HOUR - 119 * STEP));
            awake.step(STEP, times.0 + STEP, times.1 + STEP);
            assert_eq!(awake.left(), Some(Duration::ZERO));
        }

        // Somebody sets the clock back by a day, and nothing is counted twice or not at all.
        let mut back = clock(AwayLimit::Wall(HOUR));
        assert!(!back.step(STEP, now + STEP, wall - 24 * HOUR));
        assert!(!back.step(STEP, now + 2 * STEP, wall - 24 * HOUR + STEP));
        assert_eq!(back.left(), Some(HOUR - 2 * STEP));

        // Nobody waits longer for a machine because steps ended early.
        let mut early = clock(AwayLimit::Awake(SECOND));
        early.step(STEP, now + 300 * MS, wall + 300 * MS);
        assert_eq!(early.left(), Some(700 * MS));
        assert_eq!(clock(AwayLimit::Endless).left(), None);
    }

    #[test]
    fn output_that_is_there_is_dropped_and_a_hole_is_a_fault() {
        let window = 1000;
        let mut from = FromProgram::new(Some(0));
        let whole: Vec<u8> = (0..100).collect();
        let mut wrote = |at: usize, end: usize| {
            from.wrote(
                output(at as u64, OutputFrom::Stdout, &whole[at..end]),
                window,
            )
        };
        wrote(0, 40).unwrap();
        wrote(0, 40).unwrap();
        wrote(10, 30).unwrap();
        wrote(30, 60).unwrap();
        wrote(60, 60).unwrap();
        assert!(matches!(wrote(61, 70), Err(Stop::Missing)));
        wrote(60, 100).unwrap();
        assert_eq!(
            events(&mut from),
            [NearEvent::Output(output(0, OutputFrom::Stdout, &whole))]
        );
    }

    #[test]
    fn what_nobody_takes_is_bounded() {
        let large = vec![7; 1024 * 1024];
        let mut from = FromProgram::new(Some(0));
        let mut at = 0;
        let stop = loop {
            match from.wrote(output(at, OutputFrom::Stdout, &large), PIPES_OUTPUT) {
                Ok(()) => at += large.len() as u64,
                Err(stop) => break stop,
            }
        };
        assert!(matches!(stop, Stop::Fault(_)), "{stop:?}");
        assert_eq!(at, PIPES_OUTPUT + ONE_MORE);

        // With cuts in between there is no more either: what is too far ahead comes again.
        assert_eq!(from.ask(PIPES_OUTPUT), Some(PIPES_OUTPUT));
        let waiting = |from: &FromProgram| -> usize {
            let len = |queued: &Queued| match queued {
                Queued::Event(NearEvent::Output(output)) => output.bytes.len(),
                _ => 0,
            };
            from.queue.iter().map(len).sum()
        };
        assert_eq!(waiting(&from) as u64, PIPES_OUTPUT);
        from.shown(1000, Instant::now());
        let more = output(PIPES_OUTPUT, OutputFrom::Stdout, &large);
        from.wrote(more, PIPES_OUTPUT).unwrap();
        assert_eq!(from.ask(PIPES_OUTPUT), Some(PIPES_OUTPUT + 1000));
        assert_eq!(waiting(&from) as u64, PIPES_OUTPUT + 1000);
        // What the caller has taken and not shown cannot be forgotten.
        let more = output(PIPES_OUTPUT + 1000, OutputFrom::Stdout, &large);
        from.wrote(more, PIPES_OUTPUT).unwrap();
        let taken = events(&mut from);
        let end = PIPES_OUTPUT + 1000 + large.len() as u64;
        assert_eq!(taken.last().unwrap().upto(), Some(end));
        assert_eq!(from.ask(PIPES_OUTPUT), Some(end));
    }

    #[test]
    fn small_pieces_wait_together_and_keep_their_channel() {
        let mut from = FromProgram::new(Some(0));
        let mut at = 0;
        let mut write = |from: &mut FromProgram, channel, bytes: &[u8]| {
            from.wrote(output(at, channel, bytes), PIPES_OUTPUT)
                .unwrap();
            at += bytes.len() as u64;
        };
        for _ in 0..TOGETHER {
            write(&mut from, OutputFrom::Stdout, b"o");
        }
        write(&mut from, OutputFrom::Stdout, b"p");
        write(&mut from, OutputFrom::Stderr, b"e");
        write(&mut from, OutputFrom::Stderr, b"f");
        write(&mut from, OutputFrom::Stdout, &[b'q'; SMALL]);
        let (stdout, stderr) = (OutputFrom::Stdout, OutputFrom::Stderr);
        let end = TOGETHER as u64;
        assert_eq!(
            events(&mut from),
            [
                NearEvent::Output(output(0, stdout, &[b'o'; TOGETHER])),
                NearEvent::Output(output(end, stdout, b"p")),
                NearEvent::Output(output(end + 1, stderr, b"ef")),
                NearEvent::Output(output(end + 3, stdout, &[b'q'; SMALL])),
            ]
        );
    }

    /// Each byte of it may come in a frame of its own. Whoever shows nothing for a while still has
    /// room for a whole window of them.
    #[test]
    fn single_bytes_to_two_outputs_in_turns_wait_together() {
        const COUNT: usize = 16 * TOGETHER;
        let channel = |at: usize| [OutputFrom::Stdout, OutputFrom::Stderr][at % 2];
        let mut from = FromProgram::new(Some(0));
        for at in 0..COUNT {
            let piece = output(at as u64, channel(at), &[at as u8]);
            from.wrote(piece, PIPES_OUTPUT).unwrap();
        }
        // So many allocations, and a few bytes for each run in them.
        assert_eq!(from.queue.len(), COUNT / TOGETHER);
        assert_eq!(size_of::<(OutputFrom, u16)>(), 4);
        for at in 0..COUNT {
            let expected = output(at as u64, channel(at), &[at as u8]);
            assert_eq!(from.next_event(), Some(NearEvent::Output(expected)));
        }
        assert_eq!(from.next_event(), None);
    }

    /// Pieces of every size, taken and forgotten at any place, against the plain list of bytes.
    #[test]
    fn every_byte_keeps_its_place_and_its_channel() {
        let mut dice = Dice(0xC0DE);
        for _ in 0..300 {
            let mut whole = Vec::new();
            let end = 1 + dice.below(40_000);
            while whole.len() < end {
                let from = [OutputFrom::Stdout, OutputFrom::Stderr][dice.below(2)];
                let most = [2, 5, 3000][dice.below(3)];
                for _ in 0..=dice.below(most) {
                    whole.push((from, dice.below(256) as u8));
                }
            }
            let window = 1 + dice.below(5000) as u64;
            let mut from = FromProgram::new(Some(0));
            let mut taken = Vec::new();
            while taken.len() < whole.len() {
                match dice.below(12) {
                    // A cut. What is too far ahead of the caller comes again.
                    0 => {
                        let have = from.ask(window).unwrap() as usize;
                        assert!(have >= taken.len() && have <= taken.len() + window as usize);
                    }
                    1..=4 => {
                        if let Some(NearEvent::Output(output)) = from.next_event() {
                            assert_eq!(output.at, taken.len() as u64);
                            taken.extend(output.bytes.iter().map(|byte| (output.from, *byte)));
                            from.shown(taken.len() as u64, Instant::now());
                        }
                    }
                    _ => {
                        let at = from.next.unwrap() as usize;
                        let Some((channel, _)) = whole.get(at) else {
                            continue;
                        };
                        let bytes: Vec<u8> = whole[at..]
                            .iter()
                            .take(1 + dice.below(2000))
                            .take_while(|(from, _)| from == channel)
                            .map(|(_, byte)| *byte)
                            .collect();
                        from.wrote(output(at as u64, *channel, &bytes), window)
                            .unwrap();
                    }
                }
            }
            assert!(taken == whole);
        }
    }

    #[test]
    fn one_picture_takes_the_place_of_those_nobody_saw() {
        let tty = OutputFrom::Terminal;
        let mut from = FromProgram::new(Some(0));
        from.wrote(output(0, tty, b"ls"), TTY_OUTPUT).unwrap();
        from.changed(title("one"));
        from.painted(picture(100, 98));
        from.wrote(output(100, tty, b"12345"), TTY_OUTPUT).unwrap();
        from.changed(title("two"));
        from.painted(picture(300, 195));
        from.wrote(output(300, tty, b"end"), TTY_OUTPUT).unwrap();
        assert_eq!(
            events(&mut from),
            [
                NearEvent::Output(output(0, tty, b"ls")),
                NearEvent::State(title("two")),
                // All that was not shown, counted from the first picture on.
                NearEvent::Snapshot(picture(300, 98 + 5 + 195)),
                NearEvent::Output(output(300, tty, b"end")),
            ]
        );
        assert_eq!(from.ask(TTY_OUTPUT), Some(303));
    }

    #[test]
    fn output_is_acknowledged_by_amount_or_time() {
        let told = |ack| match ack {
            Ack::Nothing => None,
            Ack::Now(offset) => Some(Ok(offset)),
            Ack::Later(at) => Some(Err(at)),
        };
        let now = Instant::now();
        let mut from = FromProgram::new(Some(0));
        from.attached(0);
        from.wrote(output(0, OutputFrom::Stdout, &[1; 65536]), PIPES_OUTPUT)
            .unwrap();
        assert_eq!(told(from.ack(now)), None);
        from.shown(10, now);
        assert_eq!(told(from.ack(now)), Some(Ok(10)));
        assert_eq!(told(from.ack(now)), None);
        // Little waits, counted from when it was shown, and much does not.
        from.shown(20, now + 5 * MS);
        from.shown(30, now + 40 * MS);
        let due = now + 55 * MS;
        assert_eq!(told(from.ack(now + 54 * MS)), Some(Err(due)));
        assert_eq!(told(from.ack(due)), Some(Ok(30)));
        from.shown(30 + ACK_BYTES, due);
        assert_eq!(told(from.ack(due)), Some(Ok(30 + ACK_BYTES)));
        // Nobody can have shown what has not come.
        from.shown(u64::MAX, due);
        assert_eq!(told(from.ack(due)), Some(Ok(65536)));

        // The next stream hears it again, and the end is one byte more, once it was given out.
        from.attached(65536);
        assert_eq!(told(from.ack(due)), Some(Ok(65536)));
        let exit = json!({ "v": 1, "code": 0, "ended": "2026-01-01T00:00:00Z" });
        from.exited(serde_json::from_value(exit).unwrap());
        assert_eq!(told(from.ack(due)), None);
        events(&mut from);
        assert_eq!(told(from.ack(due)), Some(Ok(65537)));
        assert!(from.all_told());
    }

    #[test]
    fn input_of_somebody_else_under_the_same_name_is_not_counted() {
        let mut input = ToProgram::new();
        input.tape.push(Bytes::from_static(b"hello"));
        input.attached(1000, true).unwrap();
        let mut frames = Vec::new();
        input.send(&mut frames);
        input.finish();
        input.send(&mut frames);
        assert_eq!(Input::read(&frames[0]).unwrap().at, 1000);
        assert_eq!(frames[1].as_number().unwrap(), 1005);
        input.ack(1003).unwrap();
        assert_eq!(input.has, 3);
        // It has the rest, which then goes out no more.
        input.attached(1006, false).unwrap();
        frames.clear();
        input.send(&mut frames);
        assert!(frames.is_empty() && input.has == 6);
        assert!(input.ack(1007).is_err());
        assert!(input.attached(1007, false).is_err());

        let mut orders = Orders::default();
        orders.add(Order::Signal(SignalName::Int));
        orders.add(Order::Close);
        orders.attached(7, true);
        let mut frames = Vec::new();
        orders.send(&mut frames);
        assert_eq!(Signal::read(&frames[0]).unwrap().number, 8);
        assert_eq!(Close::read(&frames[1]).unwrap().number, 9);
        orders.finished(8);
        orders.attached(8, false);
        frames.clear();
        orders.send(&mut frames);
        assert_eq!(frames.len(), 1);
        assert_eq!(Close::read(&frames[0]).unwrap().number, 9);
    }

    #[test]
    fn an_end_that_comes_before_all_output_says_that_some_is_lost() {
        let ok = |kind| json!({ "id": "k3f9q2ab", "mode": "control", "kind": kind });
        let hello = |kind| {
            json!({
                "v": 1, "id": "k3f9q2ab", "kind": kind, "cols": 80, "rows": 24,
                "oldest": 0, "newest": 9, "input_at": 0, "signal_at": 0,
            })
        };
        let exit = json!({ "v": 1, "code": 0, "ended": "2026-01-01T00:00:00Z" });
        for (kind, name, bytes, lost) in [
            (HoldKind::Pipes, "pipes", &b"12345678"[..], true),
            (HoldKind::Pipes, "pipes", b"123456789", false),
            // What a terminal wrote before may be older than its screen.
            (HoldKind::Tty, "tty", b"12345678", false),
        ] {
            let mut state = State::new(open(kind), false);
            state.contact().unwrap();
            for frame in [
                Frame::json(tag::OK, &ok(name)),
                Frame::json(tag::HOLD_HELLO, &hello(name)),
                output(0, OutputFrom::Stdout, bytes).frame(),
                Frame::json(tag::EXIT, &exit),
            ] {
                state.take(&frame).unwrap();
            }
            let Some(NearEvent::Exit(exit)) = events(&mut state.output).pop() else {
                panic!("no exit");
            };
            assert_eq!(exit.lost, lost, "{name} {}", bytes.len());
        }
    }

    #[test]
    fn a_holder_that_has_forgotten_this_viewer_gets_what_is_new() {
        let mut input = ToProgram::new();
        input.attached(0, true).unwrap();
        input.tape.push(Bytes::from_static(b"hello"));
        let mut frames = Vec::new();
        input.send(&mut frames);
        input.ack(5).unwrap();
        input.attached(0, false).unwrap();
        frames.clear();
        input.send(&mut frames);
        assert!(frames.is_empty(), "it was typed once");
        input.tape.push(Bytes::from_static(b"again"));
        input.send(&mut frames);
        let new = Input::read(&frames[0]).unwrap();
        assert_eq!((new.at, &new.bytes[..]), (0, &b"again"[..]));
        input.ack(5).unwrap();
        assert!(input.ack(6).is_err());
        assert_eq!(input.tape.base(), 10);

        // Nobody knows whether this arrived before it was forgotten. So it leaves a gap, which the
        // holder refuses, and is never typed twice.
        input.tape.push(Bytes::from_static(b"rm"));
        frames.clear();
        input.send(&mut frames);
        input.attached(0, false).unwrap();
        frames.clear();
        input.send(&mut frames);
        assert_eq!(Input::read(&frames[0]).unwrap().at, 5);

        let mut orders = Orders::default();
        orders.attached(0, true);
        orders.add(Order::Signal(SignalName::Int));
        orders.finished(1);
        orders.attached(0, false);
        orders.add(Order::Close);
        let mut frames = Vec::new();
        orders.send(&mut frames);
        assert_eq!(frames.len(), 1);
        assert_eq!(Close::read(&frames[0]).unwrap().number, 1);
        orders.finished(1);
        assert_eq!(orders.done, 2);
    }

    #[test]
    fn what_one_who_may_only_look_gave_before_is_thrown_away() {
        let now = Instant::now();
        let answer = |state: &mut State, mode: &str, hello: Option<(u64, u64)>| {
            state.contact().unwrap();
            let ok = json!({ "id": "k3f9q2ab", "mode": mode, "kind": "tty" });
            state.take(&Frame::json(tag::OK, &ok)).unwrap();
            let Some((input_at, signal_at)) = hello else {
                return;
            };
            let hello = json!({
                "v": 1, "id": "k3f9q2ab", "kind": "tty", "cols": 80, "rows": 24,
                "oldest": 0, "newest": 0, "input_at": input_at, "signal_at": signal_at,
            });
            state.take(&Frame::json(tag::HOLD_HELLO, &hello)).unwrap();
            let ack = InputAck {
                at: input_at,
                signal: signal_at,
            };
            state.take(&ack.frame()).unwrap();
        };
        // How much of it the other side has, and whether that is all. The last one remembers nothing
        // of this viewer.
        for (has, all) in [((7, 2), false), ((17, 3), true), ((0, 0), false)] {
            // Also if the stream breaks between the answer and its HELLO.
            for breaks in [false, true] {
                let mut state = State::new(open(HoldKind::Tty), false);
                answer(&mut state, "control", Some((0, 0)));
                assert!(state.try_input(b"ok") && state.signal(SignalName::Usr1));
                assert_eq!(state.outgoing(now).frames.len(), 2);
                let ack = InputAck { at: 2, signal: 1 };
                state.take(&ack.frame()).unwrap();
                assert!(state.try_input(b"hello world"));
                assert!(state.signal(SignalName::Int) && state.signal(SignalName::Term));
                assert_eq!(state.outgoing(now).frames.len(), 3);
                state.cut(now);
                assert!(state.try_input(b"more"));
                let kept = |state: &State| match state.now() {
                    NearState::Away { kept, .. } => kept,
                    other => panic!("{other:?}"),
                };
                assert_eq!(kept(&state), 4);

                answer(&mut state, "watch", (!breaks).then_some(has));
                assert!(!state.try_input(b"x") && !state.signal(SignalName::Int));
                assert!(state.outgoing(now).frames.is_empty());
                state.cut(now);
                assert_eq!(kept(&state), 0);
                assert!(!state.try_input(b"x"));

                // He may type again, and the other side finds no gap in it.
                answer(&mut state, "control", Some(has));
                assert!(state.outgoing(now).frames.is_empty());
                assert!(state.try_input(b"ls") && state.signal(SignalName::Hup));
                let frames = state.outgoing(now).frames;
                let hup = Signal::read(&frames[0]).unwrap();
                assert_eq!((hup.number, hup.name), (has.1 + 1, SignalName::Hup));
                let ls = Input::read(&frames[1]).unwrap();
                assert_eq!((ls.at, &ls.bytes[..]), (has.0, &b"ls"[..]));
                assert!(!state.arrived());
                let ack = InputAck {
                    at: has.0 + 2,
                    signal: has.1 + 1,
                };
                state.take(&ack.frame()).unwrap();
                assert!(state.arrived());

                // Who leaves hears whether all that he ever gave has arrived.
                state.detach();
                assert!(state.outgoing(now).last);
                state.cut(now);
                assert_eq!(state.detached(), Some(all));
            }
        }
    }

    #[test]
    fn an_acknowledgement_ahead_of_this_stream_loses_nothing() {
        let mut input = ToProgram::new();
        input.attached(0, true).unwrap();
        input.tape.push(Bytes::from_static(b"hello world"));
        input.finish();
        input.ack(6).unwrap();
        let mut frames = Vec::new();
        input.send(&mut frames);
        let rest = Input::read(&frames[0]).unwrap();
        assert_eq!((rest.at, &rest.bytes[..]), (6, &b"world"[..]));
        assert_eq!(frames[1].as_number().unwrap(), 11);
    }

    #[test]
    fn only_a_machine_that_forgot_it_says_so() {
        let error = |code, details: Value| ErrorBody::new(code, "x").with_details(details);
        for (error, forgotten) in [
            (error(ErrorCode::NotFound, json!({})), true),
            (
                error(ErrorCode::Failed, json!({ "state": "interrupted" })),
                true,
            ),
            (
                error(ErrorCode::Failed, json!({ "unknown_code": "interrupted" })),
                true,
            ),
            (error(ErrorCode::Failed, json!({ "state": "ended" })), false),
            (error(ErrorCode::Denied, json!({})), false),
        ] {
            assert_eq!(is_forgotten(&error), forgotten, "{error:?}");
        }
        for (seconds, words) in [
            (1, "1 second"),
            (90, "90 seconds"),
            (600, "10 minutes"),
            (86400, "24 hours"),
        ] {
            assert_eq!(spell(Duration::from_secs(seconds)), words);
        }
        assert_eq!(spell(20 * MS), "20 ms");
    }

    #[test]
    fn names_of_viewers_are_new_each_time() {
        let (one, two) = (new_viewer().unwrap(), new_viewer().unwrap());
        assert_ne!(one, two);
        for viewer in [one, two] {
            let open = HoldOpen {
                viewer,
                ..open(HoldKind::Tty)
            };
            assert_eq!(wrong_in(&open), None);
        }
        let short = HoldOpen {
            viewer: "a1".to_owned(),
            ..open(HoldKind::Tty)
        };
        let nothing = HoldOpen {
            start: None,
            ..open(HoldKind::Tty)
        };
        for wrong in [short, nothing] {
            assert_eq!(wrong_in(&wrong).unwrap().code, ErrorCode::InvalidArgs);
        }
    }

    /// Small, quick and the same on every machine.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % limit
        }
    }

    #[test]
    fn no_frame_of_the_other_side_can_do_harm() {
        let ok = json!({ "id": "k3f9q2ab", "mode": "control", "kind": "tty" });
        let hello = json!({
            "v": 1, "id": "k3f9q2ab", "kind": "tty", "cols": 80, "rows": 24,
            "oldest": 0, "newest": 9, "input_at": 3, "signal_at": 1,
        });
        let exit = json!({ "v": 1, "code": 3, "ended": "2026-01-01T00:00:00Z" });
        let good = [
            Frame::json(tag::OK, &ok),
            Frame::json(tag::HOLD_HELLO, &hello),
            output(0, OutputFrom::Terminal, b"hello").frame(),
            output(5, OutputFrom::Terminal, &[b'x'; 2000]).frame(),
            picture(4000, 1995).frame(),
            InputAck { at: 3, signal: 1 }.frame(),
            InputAck { at: 9, signal: 2 }.frame(),
            Frame::json(tag::STATE, &title("t")),
            Frame::json(tag::EXIT, &exit),
            Frame::json(tag::REFUSED, &ErrorBody::new(ErrorCode::Busy, "later")),
            Frame::json(tag::FAIL, &json!({ "error": { "code": "failed" } })),
        ];
        let mut dice = Dice(0x5EED);
        let (mut given, mut live, mut round) = (0, 0, 0);
        while given < 200_000 {
            round += 1;
            let mut open = open([HoldKind::Tty, HoldKind::Pipes][round % 2]);
            if round % 3 == 0 {
                open.have = Some(1 << dice.below(61));
            }
            let mut state = State::new(open, round % 5 == 0);
            assert!(state.try_input(b"typed"));
            assert!(state.signal(SignalName::Int));
            if round % 7 == 0 {
                state.input.finish();
            }
            state.contact().unwrap();
            let (mut upto, mut step) = (None, 0);
            for _ in 0..20 {
                // Two good ones first on most streams, or hardly anything would get further.
                let whole = step < 2 && dice.below(8) > 0;
                let place = if whole {
                    step
                } else if state.stage == Stage::Attached && dice.below(8) > 0 {
                    2 + dice.below(good.len() - 2)
                } else {
                    dice.below(good.len())
                };
                step += 1;
                let mut frame = good[place].clone();
                let mut body = frame.body.to_vec();
                let changes = if whole { 0 } else { dice.below(4) };
                for _ in 0..changes {
                    if body.is_empty() {
                        break;
                    }
                    let place = dice.below(body.len().min(24));
                    match dice.below(4) {
                        0 => body.truncate(place),
                        1 => body[place] = dice.below(256) as u8,
                        2 => body[place] ^= 1 << dice.below(8),
                        _ => body.insert(place, b'9'),
                    }
                }
                frame.body = body.into();
                if changes == 3 {
                    frame.tag = dice.below(64) as u8;
                }
                given += 1;
                live += u32::from(state.stage == Stage::Attached);
                let went = state.take(&frame);
                let _ = state.outgoing(Instant::now());
                while let Some(Some(event)) = state.next_event() {
                    if let NearEvent::Output(output) = &event {
                        assert!(upto.is_none_or(|upto| upto == output.at));
                    }
                    if let Some(end) = event.upto() {
                        upto = Some(end);
                        state.output.shown(end, Instant::now());
                    }
                }
                if went.is_err() {
                    step = 0;
                    if !state.cut(Instant::now()) || state.contact().is_none() {
                        break;
                    }
                }
            }
        }
        // Otherwise hardly anything behind the HELLO was tried.
        assert!(live > 50_000, "{live}");
    }
}

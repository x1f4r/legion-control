//! The reconnecting client against a machine that the tests play ([`far`]), whose link breaks at every
//! place where it can. The far side checks each byte that comes, and the viewer here each byte that it
//! is given: none may be missing, doubled or in another place.
//!
//! Nearly all of it runs on tokio's paused clock, so a day without the machine takes no time.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "near/far.rs"]
mod far;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use far::{A_MOMENT, Breaks, Dice, Far, KIB, MIB, Program, channel, interrupted, lock, made};
use legion_proto::{ErrorBody, ErrorCode};
use legion_term::near::{AwayLimit, NearEvent, NearHandle, NearHold, NearOptions, NearState};
use legion_wire::channel::FailMsg;
use legion_wire::hold::{
    HoldExit, HoldKind, HoldOpen, HoldStart, Mode, Resize, Run, SignalName, Snapshot, SshEnv,
};
use legion_wire::testing::MemDialer;
use legion_wire::{
    BoxFuture, Code, DialError, Dialer, Ended, Frame, Kind, Opened, PathInfo, PeerRef, tag,
};
use tokio::time::{Instant, advance, sleep, timeout};

const MS: Duration = Duration::from_millis(1);
const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
/// Nothing here takes so long, and on the paused clock a test that hangs is over at once.
const EVER: Duration = Duration::from_secs(40 * 3600);

const VIEWER: &str = "00000000000000a1";

fn tower() -> PeerRef {
    PeerRef {
        machine: "tower".to_owned(),
        system: None,
    }
}

fn start(kind: HoldKind) -> HoldOpen {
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
        viewer: VIEWER.to_owned(),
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

/// A terminal for an ssh program, which needs every byte.
fn start_for_ssh() -> HoldOpen {
    let mut open = start(HoldKind::Tty);
    open.start.as_mut().unwrap().ssh = Some(SshEnv::default());
    open
}

fn attach(id: &str) -> HoldOpen {
    HoldOpen {
        start: None,
        attach: Some(id.to_owned()),
        ..start(HoldKind::Tty)
    }
}

fn away(away: AwayLimit) -> NearOptions {
    NearOptions {
        away,
        ..NearOptions::default()
    }
}

fn unreachable() -> DialError {
    DialError::Unreachable {
        tried: Vec::new(),
        waited_ms: 0,
    }
}

async fn soon<T>(what: impl Future<Output = T>) -> T {
    timeout(EVER, what).await.expect("this never comes")
}

/// Waits until `done`.
async fn until(mut done: impl FnMut() -> bool) {
    let waited = async {
        let mut pause = MS;
        while !done() {
            sleep(pause).await;
            pause = SECOND.min(pause * 2);
        }
    };
    soon(waited).await;
}

/// Takes all that comes, compares it with what the program wrote, and says that it was shown.
struct Viewer {
    hold: NearHold,
    kind: HoldKind,
    /// The offset that has to come next.
    next: u64,
    pictures: Vec<Snapshot>,
    titles: Vec<String>,
    /// Since when it was away, each time, and after how long it was back.
    aways: Vec<Instant>,
    backs: Vec<Duration>,
}

impl Viewer {
    fn of(hold: NearHold, kind: HoldKind) -> Viewer {
        Viewer {
            hold,
            kind,
            next: 0,
            pictures: Vec::new(),
            titles: Vec::new(),
            aways: Vec::new(),
            backs: Vec::new(),
        }
    }

    fn start(far: &Far, open: HoldOpen, options: NearOptions) -> Viewer {
        let kind = open
            .start
            .as_ref()
            .map_or(HoldKind::Tty, |start| start.kind);
        Viewer::of(
            NearHold::start(far.dialer.clone(), tower(), open, options),
            kind,
        )
    }

    async fn open(far: &Far, open: HoldOpen, options: NearOptions) -> Viewer {
        let viewer = Viewer::start(far, open, options);
        soon(viewer.hold.opened()).await.unwrap();
        viewer
    }

    fn handle(&self) -> NearHandle {
        self.hold.handle().clone()
    }

    fn state(&self) -> NearState {
        self.hold.handle().state()
    }

    /// The next event, which was compared already. `None` after the last one.
    async fn event(&mut self) -> Option<NearEvent> {
        let event = soon(self.hold.next()).await?;
        match &event {
            NearEvent::Output(output) => {
                assert_eq!(output.at, self.next, "the output goes on where it was");
                let mut rest = &output.bytes[..];
                while !rest.is_empty() {
                    let (from, border) = channel(self.kind, self.next);
                    assert_eq!(output.from, from, "at {}", self.next);
                    let len = (rest.len() as u64).min(border - self.next).min(64 * KIB);
                    let (part, after) = rest.split_at(len as usize);
                    assert!(part == made(self.next, len), "others at {}", self.next);
                    self.next += len;
                    rest = after;
                }
            }
            NearEvent::Snapshot(picture) => {
                assert_eq!(picture.bytes, format!("screen at {}", picture.at));
                self.next = picture.at;
                self.pictures.push(picture.clone());
            }
            NearEvent::State(state) => self.titles.extend(state.title.clone()),
            NearEvent::Away { since } => self.aways.push(*since),
            NearEvent::Back { after } => self.backs.push(*after),
            NearEvent::Exit(_) | NearEvent::Gone(_) => {}
        }
        if let Some(upto) = event.upto() {
            self.hold.handle().shown(upto);
        }
        Some(event)
    }

    /// Takes what comes until all output before `offset` was there.
    async fn reach(&mut self, offset: u64) {
        while self.next < offset {
            let event = self.event().await;
            let over = matches!(event, None | Some(NearEvent::Exit(_) | NearEvent::Gone(_)));
            assert!(!over, "{event:?} at {} of {offset}", self.next);
        }
        assert_eq!(self.next, offset);
    }

    /// Takes what comes until nothing more does for a while.
    async fn rest(&mut self) {
        while let Ok(event) = timeout(A_MOMENT, self.event()).await {
            assert!(event.is_some(), "it is over");
        }
    }

    /// Takes everything there is, and gives the last event.
    async fn last(&mut self) -> NearEvent {
        let mut last = None;
        while let Some(event) = self.event().await {
            last = Some(event);
        }
        last.unwrap()
    }

    async fn exit(&mut self) -> HoldExit {
        match self.last().await {
            NearEvent::Exit(exit) => {
                assert_eq!(self.state(), NearState::Ended);
                exit
            }
            other => panic!("no exit but {other:?}"),
        }
    }

    async fn gone(&mut self) -> ErrorBody {
        match self.last().await {
            NearEvent::Gone(error) => {
                assert_eq!(self.state(), NearState::Gone(error.clone()));
                assert_eq!(error.machine.as_deref(), Some("tower"));
                error
            }
            other => panic!("not gone but {other:?}"),
        }
    }
}

/// A dialler that remembers when it was used.
struct Watched {
    inner: Arc<MemDialer>,
    tried: Mutex<Vec<Instant>>,
    /// Dialling is always worth it, if one believes the hints.
    eager: AtomicBool,
}

impl Watched {
    fn new(inner: &Arc<MemDialer>) -> Arc<Watched> {
        Arc::new(Watched {
            inner: Arc::clone(inner),
            tried: Mutex::default(),
            eager: AtomicBool::new(false),
        })
    }

    /// How long after `since` each attempt was made, in milliseconds.
    fn since(&self, since: Instant) -> Vec<u128> {
        let tried = lock(&self.tried);
        let after = |at: &Instant| Some(at.checked_duration_since(since)?.as_millis());
        tried.iter().filter_map(after).collect()
    }
}

impl Dialer for Watched {
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        assert!(wait > Duration::ZERO && *to == tower());
        lock(&self.tried).push(Instant::now());
        self.inner.open(to, kind, wait)
    }

    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        self.inner.path(to)
    }

    fn hint<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, ()> {
        if self.eager.load(Ordering::Relaxed) {
            return Box::pin(std::future::ready(()));
        }
        self.inner.hint(to)
    }
}

/// Whether `times` are these, but for what a timer is late.
fn assert_times(times: &[u128], expected: &[u128]) {
    let near = |(time, expected): (&u128, &u128)| (*expected..expected + 20).contains(time);
    let same = times.len() == expected.len() && times.iter().zip(expected).all(near);
    assert!(same, "{times:?} and not {expected:?}");
}

#[tokio::test(start_paused = true)]
async fn ten_thousand_lines_arrive_once_and_in_order_over_five_hundred_cuts() {
    const CUTS: u64 = 500;
    for (seed, kind) in [(1, HoldKind::Pipes), (2, HoldKind::Tty)] {
        for delay in [Duration::ZERO, 5 * MS] {
            let far = Far::new(Program {
                until_eof: kind == HoldKind::Pipes,
                ..Program::writes(0).exits(7)
            });
            if kind == HoldKind::Tty {
                // A terminal does not end with its input.
                far.rules().program.exits = None;
            }
            far.dialer.delay(delay);
            let mut dice = Dice::new(seed);
            let mut left = CUTS;
            far.breaks(move |_| {
                if left == 0 {
                    return Breaks::default();
                }
                left -= 1;
                // Somewhere in OPEN, in the input behind it, or in an answer.
                match dice.below(3) {
                    0 => Breaks {
                        back: Some(dice.below(400)),
                        ..Breaks::there(1200)
                    },
                    _ => Breaks::there(dice.below(1200)),
                }
            });
            let mut viewer = Viewer::start(&far, start(kind), NearOptions::default());
            let handle = viewer.handle();
            let typed = async {
                let mut all = Vec::new();
                for line in 0..10_000 {
                    let line = format!("line {line:05} of what somebody types into it\n");
                    all.extend_from_slice(line.as_bytes());
                    assert!(soon(handle.input(&mut Bytes::from(line))).await);
                }
                handle.finish();
                until(|| !lock(&far.sessions).is_empty()).await;
                let session = far.only();
                until(|| session.viewer(VIEWER, |viewer| viewer.eofs == 1)).await;
                session.exit(7);
                all
            };
            let (all, exit) = tokio::join!(typed, viewer.exit());
            assert_eq!(exit.code, 7);
            assert_eq!(*lock(&far.broken), CUTS);
            far.only().viewer(VIEWER, |viewer| {
                assert!(viewer.input == all, "{} bytes", viewer.input.len());
            });
            far.check();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn five_hundred_megabytes_of_output_arrive_whole_over_cuts() {
    const ALL: u64 = 500 * 1000 * 1000;
    let far = Far::new(Program::writes(ALL).exits(0));
    let mut dice = Dice::new(3);
    far.breaks(move |_| Breaks::back(dice.below(16 * MIB)));
    let mut viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
    let exit = viewer.exit().await;
    assert_eq!((viewer.next, exit.code, exit.lost), (ALL, 0, false));
    assert!(*lock(&far.broken) > 30);
    assert!(viewer.pictures.is_empty());
    assert!(!viewer.aways.is_empty() && viewer.aways.len() == viewer.backs.len());
    until(|| far.only().now().heard_end).await;
    far.check();
}

#[tokio::test(start_paused = true)]
async fn a_terminal_for_ssh_gets_every_byte_and_no_picture() {
    const ALL: u64 = 100 * 1000 * 1000;
    let far = Far::new(Program::writes(ALL).exits(0));
    let mut dice = Dice::new(4);
    far.breaks(move |number| Breaks {
        // Fifty cuts in the middle of it.
        back: (number < 50).then(|| 1000 + dice.below(3 * MIB)),
        ..Breaks::default()
    });
    let mut viewer = Viewer::open(&far, start_for_ssh(), NearOptions::default()).await;
    let exit = viewer.exit().await;
    assert_eq!((viewer.next, exit.lost), (ALL, false));
    assert_eq!((viewer.pictures.len(), *lock(&far.broken)), (0, 50));
    let opens = far.opens();
    assert_eq!(opens.len(), 51);
    assert!(opens.iter().all(|open| open.have.is_some()));
    far.check();

    // The same for one that another program started, if the caller says so.
    let far = Far::new(Program::writes(1000));
    let options = NearOptions {
        every_byte: true,
        ..NearOptions::default()
    };
    let mut viewer = Viewer::open(&far, start(HoldKind::Tty), options).await;
    viewer.reach(1000).await;
    assert!(viewer.pictures.is_empty());
    assert_eq!(far.opens()[0].have, Some(0));
}

/// What a holder must never do to one who needs every byte.
#[tokio::test(start_paused = true)]
async fn a_picture_or_a_hole_ends_what_needs_every_byte() {
    // This one leaves out a byte after each cut.
    for open in [start(HoldKind::Pipes), start_for_ssh()] {
        let far = Far::new(Program::writes(100_000));
        let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
        viewer.reach(100_000).await;
        far.rules().hole = 1;
        far.dialer.cut_all();
        sleep(A_MOMENT).await;
        far.only().write(10);
        let error = viewer.gone().await;
        assert_eq!(error.code, ErrorCode::Failed);
        assert!(error.message.contains("is lost"), "{error:?}");
        assert_eq!(viewer.next, 100_000, "nothing behind the hole was shown");
        // Nobody comes back for it.
        sleep(A_MOMENT).await;
        assert_eq!(far.only().viewer(VIEWER, |viewer| viewer.cancelled), 1);
        far.check();
    }

    // And this one does not know that it was asked for every byte.
    let far = Far::new(Program::writes(100_000));
    let options = NearOptions {
        every_byte: true,
        ..NearOptions::default()
    };
    let mut viewer = Viewer::open(&far, start(HoldKind::Tty), options).await;
    viewer.reach(100_000).await;
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    far.only().write(5 * MIB);
    far.dialer.refuse(None);
    let error = viewer.gone().await;
    assert!(error.message.contains("is lost"), "{error:?}");
    assert!(viewer.pictures.is_empty());
    far.check();
}

#[tokio::test(start_paused = true)]
async fn a_picture_takes_the_place_of_what_a_terminal_wrote_in_a_long_cut() {
    let far = Far::new(Program::writes(100_000));
    let mut viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    viewer.reach(100_000).await;
    assert_eq!(viewer.pictures.len(), 1, "the first thing to see");

    // A short one: all of it is still there.
    let cut = |far: &Far| {
        far.dialer.refuse(Some(unreachable()));
        far.dialer.cut_all();
    };
    cut(&far);
    far.only().write(500_000);
    sleep(MINUTE).await;
    far.dialer.refuse(None);
    viewer.reach(600_000).await;
    assert_eq!(viewer.pictures.len(), 1);
    assert_eq!((viewer.aways.len(), viewer.backs.len()), (1, 1));
    let after = viewer.backs[0];
    assert!(after >= MINUTE && after < MINUTE + 6 * SECOND, "{after:?}");

    // A long one, and the output goes on behind the picture.
    cut(&far);
    far.only().write(5 * MIB);
    sleep(MINUTE).await;
    far.dialer.refuse(None);
    far.dialer.hint_now();
    viewer.reach(600_000 + 5 * MIB).await;
    assert_eq!(viewer.pictures.len(), 2);
    assert_eq!(viewer.pictures[1].at, 600_000 + 5 * MIB);
    assert_eq!(viewer.pictures[1].skipped, 5 * MIB);
    far.only().write(12_345);
    viewer.reach(600_000 + 5 * MIB + 12_345).await;
    assert_eq!(viewer.pictures.len(), 2);

    // It knows how far it is, and asks for what follows.
    let have: Vec<Option<u64>> = far.opens().iter().map(|open| open.have).collect();
    assert_eq!(have, [None, Some(100_000), Some(600_000)]);
    far.check();
}

#[tokio::test(start_paused = true)]
async fn output_that_comes_again_is_dropped() {
    for open in [start(HoldKind::Pipes), start_for_ssh()] {
        let far = Far::new(Program::writes(3_000_000).exits(0));
        // Each stream goes back by more than the one before it has brought.
        far.rules().again = 150_000;
        let mut dice = Dice::new(5);
        far.breaks(move |number| Breaks {
            back: (number < 60).then(|| 1000 + dice.below(400_000)),
            ..Breaks::default()
        });
        let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
        viewer.exit().await;
        assert_eq!(viewer.next, 3_000_000);
        assert!(*lock(&far.broken) > 10);
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn input_goes_on_after_the_last_acknowledgement_was_lost() {
    for (kind, room) in [(HoldKind::Pipes, 4 * MIB), (HoldKind::Tty, MIB)] {
        let far = Far::new(Program::writes(0));
        far.rules().mute = true;
        let viewer = Viewer::open(&far, start(kind), NearOptions::default()).await;
        let handle = viewer.handle();
        let mut all = made(0, room / 4).repeat(4);
        all.extend_from_slice(b"and a little more");
        let mut rest = Bytes::from(all.clone());
        // As much as may be under way, and not a byte more.
        let input = timeout(SECOND, handle.input(&mut rest)).await;
        assert!(input.is_err());
        assert_eq!(rest, &b"and a little more"[..]);
        let session = far.only();
        session.viewer(VIEWER, |viewer| {
            assert_eq!(viewer.input.len() as u64, room);
        });

        // All of it was taken, and nobody here has heard of it.
        far.dialer.cut_all();
        assert!(soon(handle.input(&mut rest)).await);
        sleep(A_MOMENT).await;
        session.viewer(VIEWER, |viewer| assert!(viewer.input == all));
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn input_that_the_program_has_not_taken_counts_after_a_cut() {
    for (kind, room) in [(HoldKind::Pipes, 4 * MIB), (HoldKind::Tty, MIB)] {
        let far = Far::new(Program {
            reads: false,
            ..Program::writes(0)
        });
        let viewer = Viewer::open(&far, start(kind), NearOptions::default()).await;
        let handle = viewer.handle();
        let mut all = made(0, room / 4).repeat(4);
        assert!(handle.input(&mut Bytes::from(all.clone())).await);
        sleep(A_MOMENT).await;
        // The holder has all of it, and room for nothing more.
        far.dialer.cut_all();
        sleep(SECOND).await;
        let mut rest = Bytes::from_static(b"more");
        let input = timeout(MINUTE, handle.input(&mut rest)).await;
        assert!(input.is_err() && rest.len() == 4);
        far.check();
        far.only().set(|inside| inside.program.reads = true);
        assert!(soon(handle.input(&mut rest)).await);
        sleep(A_MOMENT).await;
        all.extend_from_slice(b"more");
        far.only()
            .viewer(VIEWER, |viewer| assert!(viewer.input == all));
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_never_comes_back_is_given_up_at_the_limit() {
    for (limit, sleeps, expected) in [
        // Ten minutes, three hours of sleep not counted.
        (AwayLimit::Awake(10 * MINUTE), 3 * HOUR, 10 * MINUTE),
        (AwayLimit::Awake(10 * MINUTE), Duration::ZERO, 10 * MINUTE),
        (AwayLimit::Wall(HOUR), Duration::ZERO, HOUR),
        // It is tried once after waking up, and that is all.
        (AwayLimit::Wall(HOUR), 3 * HOUR, 2 * MINUTE),
    ] {
        let far = Far::new(Program::writes(1000));
        let watched = Watched::new(&far.dialer);
        let hold = NearHold::start(
            watched.clone(),
            tower(),
            start(HoldKind::Pipes),
            away(limit),
        );
        let mut viewer = Viewer::of(hold, HoldKind::Pipes);
        viewer.reach(1000).await;
        far.dialer.refuse(Some(unreachable()));
        far.dialer.cut_all();
        let since = Instant::now();
        sleep(2 * MINUTE).await;
        // This is how it looks when the machine was asleep.
        advance(sleeps).await;
        let woke = Instant::now();
        let error = viewer.gone().await;
        let took = since.elapsed() - sleeps;
        // The pause in which it fell asleep counts as a whole one.
        assert!(
            took + 5 * SECOND >= expected && took < expected + 6 * SECOND,
            "{limit:?} {took:?}"
        );
        assert_eq!(error.code, ErrorCode::Unreachable);
        assert!(error.message.contains("did not come back"), "{error:?}");
        assert!(!error.message.contains("started"), "{error:?}");
        if !sleeps.is_zero() {
            // Waking up is when it can work, so it does not wait for the rest of a pause.
            assert!(watched.since(woke)[0] < 20);
        }
        far.check();
    }

    // Without a limit it goes on, and is there as soon as the machine is.
    let far = Far::new(Program::writes(0));
    let viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    sleep(30 * HOUR).await;
    assert!(matches!(viewer.state(), NearState::Away { .. }));
    far.dialer.refuse(None);
    sleep(6 * SECOND).await;
    assert_eq!(viewer.state(), NearState::Live);
    far.check();
}

/// How many bytes one whole run takes in each direction.
async fn undisturbed(run: impl AsyncFn(Arc<Far>), program: Program) -> [u64; 2] {
    let far = Far::new(program);
    run(Arc::clone(&far)).await;
    *lock(&far.bytes)
}

#[tokio::test(start_paused = true)]
async fn a_thousand_cuts_before_the_answer_start_it_once() {
    let program = Program::writes(300).exits(7);
    let run = async |far: Arc<Far>| {
        let mut viewer = Viewer::start(&far, start(HoldKind::Pipes), NearOptions::default());
        let exit = viewer.exit().await;
        assert_eq!((exit.code, viewer.next), (7, 300));
        far.only();
        far.check();
    };
    // OPEN is the longest thing that is said there, and OK comes first on the way back.
    let [there, _] = undisturbed(run, program).await;
    let (open, ok) = (there - 10, 60);
    let broken = move |dice: &mut Dice| match dice.below(2) {
        0 => Breaks::there(dice.below(open + 1)),
        _ => Breaks::back(dice.below(ok)),
    };

    // All of them in a row.
    let far = Far::new(program);
    let mut dice = Dice::new(6);
    far.breaks(move |number| match number {
        0..1000 => broken(&mut dice),
        _ => Breaks::default(),
    });
    run(Arc::clone(&far)).await;
    assert_eq!(*lock(&far.broken), 1000);
    assert_eq!(far.dialer.opened(), 1001);
    let opens = far.opens();
    assert!(opens.len() > 100, "some of them arrived");
    assert!(opens.is_sorted_by(|one, next| one.epoch < next.epoch));
    assert!(opens.iter().all(|open| open.start.is_some()));

    // And one or a few before each of a thousand starts.
    for seed in 0..1000 {
        let far = Far::new(program);
        let mut dice = Dice::new(1000 + seed);
        let cuts = 1 + dice.below(3) as usize;
        far.breaks(move |number| {
            if number < cuts {
                broken(&mut dice)
            } else {
                Breaks::default()
            }
        });
        run(far).await;
    }
}

/// A whole visit: output, input, a signal, the end of the input and the exit code. The link breaks
/// behind each single byte, in both directions, and then once more somewhere.
#[tokio::test(start_paused = true)]
async fn a_cut_at_any_byte_changes_nothing() {
    for open in [start(HoldKind::Pipes), start_for_ssh()] {
        let kind = open.start.as_ref().unwrap().kind;
        let program = Program {
            until_eof: true,
            ..Program::writes(200).exits(3)
        };
        let run = async |far: Arc<Far>| {
            let mut viewer = Viewer::start(&far, open.clone(), NearOptions::default());
            let handle = viewer.handle();
            let types = async {
                assert!(handle.input(&mut Bytes::from_static(b"first, ")).await);
                sleep(A_MOMENT).await;
                assert!(handle.signal(SignalName::Usr1));
                handle.resize(Resize {
                    cols: 100,
                    rows: 30,
                    pixels: Some((800, 600)),
                });
                assert!(handle.input(&mut Bytes::from_static(b"second")).await);
                sleep(A_MOMENT).await;
                assert!(handle.signal(SignalName::Int));
                handle.finish();
            };
            let ((), exit) = tokio::join!(types, viewer.exit());
            assert_eq!((viewer.next, exit.code, exit.lost), (200, 3, false));
            drop(viewer);
            far.only().viewer(VIEWER, |viewer| {
                assert_eq!(viewer.input, b"first, second");
                assert_eq!((viewer.eofs, viewer.closes), (1, 0));
                assert_eq!(viewer.signals, [SignalName::Usr1, SignalName::Int]);
            });
            far.check();
        };
        let [there, back] = undisturbed(run, program).await;
        assert!(there > 250 && back > 450, "{there} {back} {kind:?}");
        let mut dice = Dice::new(7);
        let cuts = (0..there)
            .map(Breaks::there)
            .chain((0..back).map(Breaks::back));
        let quiet = (1..back).map(|after| Breaks {
            quiet: true,
            ..Breaks::back(after)
        });
        for first in cuts.chain(quiet) {
            let second = Breaks::there(dice.below(there));
            let far = Far::new(program);
            far.breaks(move |number| match number {
                0 => first,
                1 => second,
                _ => Breaks::default(),
            });
            run(far).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_signal_and_a_close_into_a_dead_link_act_once() {
    for kind in [HoldKind::Pipes, HoldKind::Tty] {
        // Given while nothing can be reached.
        let far = Far::new(Program::writes(0));
        let viewer = Viewer::open(&far, start(kind), NearOptions::default()).await;
        let handle = viewer.handle();
        assert!(handle.signal(SignalName::Hup));
        sleep(A_MOMENT).await;
        far.dialer.refuse(Some(unreachable()));
        far.dialer.cut_all();
        sleep(A_MOMENT).await;
        assert!(handle.signal(SignalName::Int));
        assert!(handle.signal(SignalName::Term));
        far.dialer.refuse(None);
        // Done there by then, and nobody here has heard of it.
        far.rules().mute = true;
        sleep(MINUTE).await;
        let session = far.only();
        for _ in 0..3 {
            session.viewer(VIEWER, |viewer| {
                let all = [SignalName::Hup, SignalName::Int, SignalName::Term];
                assert_eq!((&viewer.signals[..], viewer.done), (&all[..], 3));
            });
            far.dialer.cut_all();
            sleep(MINUTE).await;
        }

        // And the same for the last thing one says, with one cut before it and one behind it.
        far.dialer.delay(10 * MS);
        far.dialer.cut_all();
        let cut = async {
            until(|| session.viewer(VIEWER, |viewer| viewer.closes > 0)).await;
            far.dialer.cut_all();
        };
        let (heard, ()) = tokio::join!(soon(viewer.hold.close()), cut);
        assert!(heard);
        session.viewer(VIEWER, |viewer| {
            assert_eq!((viewer.closes, viewer.done), (1, 4));
            assert_eq!(viewer.signals.len(), 3);
        });
        assert_eq!(handle.state(), NearState::Ended);
        assert!(!handle.signal(SignalName::Int), "nobody hears it any more");
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_program_that_reads_nothing_while_it_writes_holds_nobody_up() {
    for (open, all) in [(start(HoldKind::Pipes), 30 * MIB), (start_for_ssh(), MIB)] {
        let far = Far::new(Program {
            reads: false,
            ..Program::writes(all)
        });
        // And the machine does not even take the bytes off the line. An acknowledgement cannot get
        // through then, so this is as much as comes without one.
        let window = if all == MIB { 64 * KIB } else { 4 * MIB };
        far.rules().deaf = window;
        let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
        let handle = viewer.handle();
        let mut input = Bytes::from(made(0, MIB).to_vec());
        let typed = async {
            assert!(handle.input(&mut input).await);
            handle.finish();
        };
        tokio::join!(typed, viewer.reach(all));
        sleep(A_MOMENT).await;
        far.only().viewer(VIEWER, |viewer| {
            assert!(viewer.input == made(0, MIB));
            assert_eq!((viewer.taken, viewer.eofs), (0, 1));
        });
        far.check();
    }
}

/// Otherwise the end of a program is lost whenever it ends before its input does.
#[tokio::test(start_paused = true)]
async fn a_direction_that_ends_takes_nothing_from_the_other() {
    let far = Far::new(Program::writes(3 * MIB).exits(7));
    far.rules().stops = true;
    far.dialer.delay(100 * MS);
    let mut viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
    let handle = viewer.handle();
    let typed = async {
        // Until nobody takes it any more.
        while handle.input(&mut Bytes::from_static(b"more\n")).await {
            sleep(MS).await;
        }
    };
    let (exit, ()) = tokio::join!(viewer.exit(), typed);
    assert_eq!((exit.code, viewer.next), (7, 3 * MIB));
    assert_eq!(viewer.aways.len(), 0);
    assert_eq!(far.dialer.opened(), 1);
    far.check();
}

#[tokio::test(start_paused = true)]
async fn keys_beyond_four_kilobytes_are_refused_and_counted_while_away() {
    let far = Far::new(Program::writes(0));
    let mut viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    let handle = viewer.handle();
    assert!(
        handle.try_input(&[b'a'; 10_000]),
        "no such limit while live"
    );
    sleep(A_MOMENT).await;
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    sleep(A_MOMENT).await;
    assert!(handle.try_input(&[b'b'; 4000]));
    assert!(handle.try_input(&[b'c'; 96]));
    assert!(!handle.try_input(b"d"));
    let NearState::Away {
        since,
        kept,
        refused,
    } = handle.state()
    else {
        panic!("{:?}", handle.state());
    };
    assert_eq!((kept, refused), (4096, 1));
    assert!(since.elapsed() >= A_MOMENT && since.elapsed() < 2 * A_MOMENT);
    // Somebody who can wait is not refused, but waits.
    let mut pasted = Bytes::from_static(b"pasted");
    let waited = timeout(SECOND, handle.input(&mut pasted)).await;
    assert!(waited.is_err() && pasted.len() == 6);

    far.dialer.refuse(None);
    assert!(soon(handle.input(&mut pasted)).await);
    assert!(handle.try_input(b"e"));
    sleep(A_MOMENT).await;
    let mut all = [&[b'a'; 10_000][..], &[b'b'; 4000], &[b'c'; 96]].concat();
    all.extend_from_slice(b"pastede");
    far.only()
        .viewer(VIEWER, |viewer| assert!(viewer.input == all));

    // Once something was refused nothing is taken, or a command would arrive with a hole in it.
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    sleep(A_MOMENT).await;
    assert!(!handle.try_input(&[b'f'; 5000]));
    assert!(!handle.try_input(b"g"));
    let state = handle.state();
    assert!(
        matches!(
            state,
            NearState::Away {
                kept: 0,
                refused: 5001,
                ..
            }
        ),
        "{state:?}"
    );
    far.dialer.refuse(None);
    viewer.rest().await;
    while handle.state() != NearState::Live {
        viewer.event().await;
    }
    assert!(handle.try_input(b"h"));
    sleep(A_MOMENT).await;
    all.push(b'h');
    far.only()
        .viewer(VIEWER, |viewer| assert!(viewer.input == all));
    far.check();
}

#[tokio::test(start_paused = true)]
async fn leaving_sends_what_was_typed_and_the_program_goes_on() {
    // While it is there.
    let far = Far::new(Program::writes(0));
    let viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    let handle = viewer.handle();
    assert!(handle.try_input(b"make\n"));
    assert!(soon(viewer.hold.detach()).await);
    assert_eq!(handle.state(), NearState::Detached);
    assert!(!handle.try_input(b"x") && !handle.signal(SignalName::Int));
    far.only().viewer(VIEWER, |viewer| {
        assert_eq!(viewer.input, b"make\n");
        assert_eq!(
            (viewer.detached, viewer.closes, viewer.cancelled),
            (1, 0, 0)
        );
    });
    assert!(far.only().now().end.is_none());

    // While much of it is still on its way.
    let far = Far::new(Program::writes(0));
    far.dialer.delay(50 * MS);
    let viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    let pasted = made(0, 900_000);
    assert!(viewer.hold.handle().try_input(&pasted));
    assert!(soon(viewer.hold.detach()).await);
    far.only().viewer(VIEWER, |viewer| {
        assert!(viewer.input == pasted && viewer.detached == 1);
    });

    // While it is away and comes back within the two seconds.
    let far = Far::new(Program::writes(0));
    let viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    sleep(A_MOMENT).await;
    assert!(viewer.hold.handle().try_input(b"make\n"));
    let back = async {
        sleep(SECOND).await;
        far.dialer.refuse(None);
    };
    let (left, ()) = tokio::join!(soon(viewer.hold.detach()), back);
    assert!(left);
    far.only()
        .viewer(VIEWER, |viewer| assert_eq!(viewer.input, b"make\n"));
    far.check();

    // While it is away and stays there. Nobody waits longer than two seconds, and if nothing was
    // typed nobody waits at all.
    for (typed, waits) in [(&b"make\n"[..], 2), (b"", 0)] {
        let far = Far::new(Program::writes(0));
        let viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
        far.dialer.refuse(Some(unreachable()));
        far.dialer.cut_all();
        sleep(A_MOMENT).await;
        let handle = viewer.handle();
        handle.try_input(typed);
        let since = Instant::now();
        assert_eq!(soon(viewer.hold.detach()).await, typed.is_empty());
        assert_eq!(since.elapsed().as_secs(), waits);
        assert_eq!(handle.state(), NearState::Detached);
    }
}

/// Nobody hears a goodbye on a dead link, so it takes its two seconds. But only what was still here is
/// in doubt then. Who is told so without a reason may well say his last words a second time.
#[tokio::test(start_paused = true)]
async fn a_goodbye_that_nobody_hears_casts_no_doubt_on_what_arrived() {
    // On a stream that is dead without a word, and on one that was asked for and is never answered.
    for asked in [false, true] {
        for (before, after, signal) in [
            ("", "", false),
            ("ls\n", "", false),
            ("", "make\n", false),
            ("ls\n", "make\n", false),
            ("ls\n", "", true),
        ] {
            let far = Far::new(Program::writes(0));
            let viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
            let handle = viewer.handle();
            assert!(handle.try_input(before.as_bytes()));
            sleep(MINUTE).await;
            if asked {
                far.rules().silent = true;
                far.dialer.cut_all();
            } else {
                far.dialer.delay(HOUR);
            }
            sleep(SECOND).await;
            assert_eq!(far.dialer.opened(), if asked { 2 } else { 1 });
            assert!(handle.try_input(after.as_bytes()));
            assert!(!signal || handle.signal(SignalName::Int));

            let since = Instant::now();
            let arrived = soon(viewer.hold.detach()).await;
            let case = format!("{asked} {before:?} {after:?} {signal}");
            assert_eq!(arrived, after.is_empty() && !signal, "{case}");
            assert_eq!(since.elapsed().as_secs(), 2, "{case}");
            assert_eq!(handle.state(), NearState::Detached, "{case}");
            far.only().viewer(VIEWER, |viewer| {
                assert_eq!(viewer.input, before.as_bytes(), "{case}");
                assert_eq!((viewer.signals.len(), viewer.detached), (0, 0), "{case}");
            });
            far.check();
        }
    }

    // Nothing is left here of what was thrown away, and yet it has not arrived.
    let far = Far::new(Program::writes(0));
    far.rules().watch = true;
    let viewer = Viewer::start(&far, start(HoldKind::Tty), NearOptions::default());
    assert!(viewer.hold.handle().try_input(b"make\n"));
    soon(viewer.hold.opened()).await.unwrap();
    far.dialer.delay(HOUR);
    assert!(!soon(viewer.hold.detach()).await);
    far.check();
}

/// Whatever the link does meanwhile: a yes is always right, and who gave nothing has lost nothing.
#[tokio::test(start_paused = true)]
async fn a_goodbye_never_says_more_than_is_known() {
    let mut said = [0; 2];
    for seed in 1..=500 {
        let mut dice = Dice::new(seed);
        let far = Far::new(Program::writes(0));
        far.dialer.delay(MS * dice.below(40) as u32);
        let mut where_to = Dice::new(1000 + seed);
        far.breaks(move |_| match where_to.below(4) {
            0 => Breaks::there(where_to.below(700)),
            1 => Breaks::back(where_to.below(500)),
            _ => Breaks::default(),
        });
        let viewer = Viewer::start(&far, start(HoldKind::Tty), NearOptions::default());
        let handle = viewer.handle();
        let (mut typed, mut signals) = (Vec::new(), Vec::new());
        for step in 0..dice.below(8) {
            match dice.below(12) {
                0..=2 => {
                    let line = format!("line {step}\n");
                    if handle.try_input(line.as_bytes()) {
                        typed.extend_from_slice(line.as_bytes());
                    }
                }
                3 if handle.signal(SignalName::Int) => signals.push(SignalName::Int),
                4 => far.dialer.cut_all(),
                5 => far.dialer.delay(HOUR),
                6 => far.rules().silent = true,
                7 => far.rules().watch = step % 2 == 0,
                _ => sleep(MS * dice.below(300) as u32).await,
            }
        }
        let arrived = soon(viewer.hold.detach()).await;
        said[usize::from(arrived)] += 1;
        if typed.is_empty() && signals.is_empty() {
            assert!(arrived, "{seed}");
        } else if arrived {
            far.only().viewer(VIEWER, |viewer| {
                assert_eq!(viewer.input, typed, "{seed}");
                assert_eq!(viewer.signals, signals, "{seed}");
            });
        }
        far.check();
    }
    assert!(said.iter().all(|times| *times > 50), "{said:?}");
}

/// For how long the other side had nothing to say before somebody says his last words.
const SILENT: [Duration; 4] = [Duration::ZERO, SECOND, Duration::from_secs(5), HOUR];

/// What was typed last is still under way when nothing follows it. Who let go of the stream then,
/// because the terminal was quiet for a while, would take it back.
#[tokio::test(start_paused = true)]
async fn leaving_a_quiet_terminal_loses_nothing() {
    for silent in SILENT {
        let far = Far::new(Program::writes(10));
        far.dialer.delay(5 * MS);
        let mut viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
        viewer.reach(10).await;
        sleep(silent).await;
        // No second stream can help.
        far.dialer.refuse(Some(unreachable()));
        assert!(viewer.hold.handle().try_input(b"make\n"));
        assert!(soon(viewer.hold.detach()).await, "{silent:?}");
        far.only().viewer(VIEWER, |viewer| {
            assert_eq!((&viewer.input[..], viewer.detached), (&b"make\n"[..], 1));
        });
        far.check();
    }
}

/// The holder waits until it knows that the end was taken, which may be late behind a pager.
#[tokio::test(start_paused = true)]
async fn an_end_that_is_taken_late_is_acknowledged() {
    for silent in SILENT {
        for open in [start(HoldKind::Pipes), start_for_ssh()] {
            let far = Far::new(Program::writes(10).exits(0));
            far.dialer.delay(5 * MS);
            let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
            sleep(silent).await;
            viewer.exit().await;
            sleep(10 * SECOND).await;
            assert!(far.only().now().heard_end, "{silent:?}");
            assert_eq!(far.heard(tag::HOLD_ACK).last().unwrap().number, 11);
            assert_eq!(far.dialer.opened(), 1);
            far.check();
        }
    }
}

/// That the other side takes nothing more is known only when something is written. It has as long as
/// always to say why, or how the program ended.
#[tokio::test(start_paused = true)]
async fn one_who_takes_nothing_more_is_still_heard_after_a_silence() {
    for silent in SILENT {
        let far = Far::new(Program::writes(0));
        far.rules().stops = true;
        let mut viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
        sleep(silent).await;
        let handle = viewer.handle();
        assert!(handle.input(&mut Bytes::from_static(b"more")).await);
        let ends = async {
            sleep(SECOND).await;
            far.only().exit(7);
        };
        let (exit, ()) = tokio::join!(viewer.exit(), ends);
        assert_eq!((exit.code, viewer.aways.len()), (7, 0), "{silent:?}");
        assert_eq!(far.dialer.opened(), 1);
        far.check();

        // And if it says nothing at all, the stream is no good any more.
        let far = Far::new(Program::writes(0));
        far.rules().stops = true;
        let viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
        far.rules().stops = false;
        sleep(silent).await;
        let handle = viewer.handle();
        assert!(handle.input(&mut Bytes::from_static(b"more")).await);
        sleep(1900 * MS).await;
        assert_eq!((viewer.state(), far.dialer.opened()), (NearState::Live, 1));
        sleep(200 * MS).await;
        assert_eq!((viewer.state(), far.dialer.opened()), (NearState::Live, 2));
        far.only()
            .viewer(VIEWER, |viewer| assert_eq!(viewer.input, b"more"));
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn closing_waits_for_two_seconds_at_most() {
    // Nothing was started and nothing will be.
    let far = Far::new(Program::writes(0));
    far.dialer.refuse(Some(unreachable()));
    let viewer = Viewer::start(&far, start(HoldKind::Pipes), NearOptions::default());
    sleep(A_MOMENT).await;
    let handle = viewer.handle();
    assert!(soon(viewer.hold.close()).await);
    assert_eq!(handle.state(), NearState::Ended);
    far.dialer.refuse(None);
    sleep(MINUTE).await;
    assert!(lock(&far.sessions).is_empty());

    // The machine does not come back.
    let far = Far::new(Program::writes(0));
    let viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    let since = Instant::now();
    assert!(!soon(viewer.hold.close()).await);
    assert!(since.elapsed() >= 2 * SECOND && since.elapsed() < 2100 * MS);
    far.check();

    // It does, in the middle of a long pause, which the goodbye does not wait for.
    let far = Far::new(Program::writes(0));
    let viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    sleep(20 * SECOND + 500 * MS).await;
    far.dialer.refuse(None);
    let since = Instant::now();
    assert!(soon(viewer.hold.close()).await);
    assert!(since.elapsed() < A_MOMENT, "{:?}", since.elapsed());
    assert_eq!(far.only().viewer(VIEWER, |viewer| viewer.closes), 1);
    assert!(far.only().now().end.is_some());
    far.check();
}

#[tokio::test(start_paused = true)]
async fn a_viewer_that_is_dropped_is_gone_for_the_other_side() {
    let far = Far::new(Program::writes(0));
    let viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
    let handle = viewer.handle();
    drop(viewer);
    sleep(A_MOMENT).await;
    assert_eq!(handle.state(), NearState::Detached);
    far.only().viewer(VIEWER, |viewer| {
        assert_eq!(
            (viewer.cancelled, viewer.detached, viewer.closes),
            (1, 0, 0)
        );
    });
    // And nothing dials again.
    sleep(MINUTE).await;
    assert_eq!(far.dialer.opened(), 1);
    far.check();
}

#[tokio::test(start_paused = true)]
async fn what_ends_during_a_cut_shows_its_last_screen_and_its_code() {
    for (open, writes, pictures) in [
        // More than is kept of it: the last screen.
        (start(HoldKind::Tty), 5 * MIB, 2),
        (start(HoldKind::Tty), 1000, 1),
        (start(HoldKind::Pipes), 3 * MIB, 0),
    ] {
        let far = Far::new(Program::writes(1000));
        let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
        viewer.reach(1000).await;
        far.dialer.refuse(Some(unreachable()));
        far.dialer.cut_all();
        far.only().write(writes);
        far.only().exit(5);
        sleep(HOUR).await;
        far.dialer.refuse(None);
        let exit = viewer.exit().await;
        assert_eq!((exit.code, exit.lost), (5, false));
        assert_eq!(viewer.next, 1000 + writes);
        assert_eq!(viewer.pictures.len(), pictures);
        assert!(!viewer.handle().try_input(b"x"));
        assert!(viewer.event().await.is_none(), "and nothing after it");
        // The holder may go only when it knows that its end was seen.
        until(|| far.only().now().heard_end).await;
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn output_that_the_holder_lost_is_told() {
    let far = Far::new(Program::writes(1000));
    let mut viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
    viewer.reach(1000).await;
    let end = HoldExit {
        v: 1,
        code: 0,
        signal: None,
        native: 0,
        ended: "2026-01-01T00:00:00Z".to_owned(),
        lost: true,
    };
    far.only().set(|inside| inside.end = Some(end.clone()));
    assert_eq!(viewer.exit().await, end);
    far.check();
}

/// A text of the other machine may end up in a terminal or in a file.
#[tokio::test(start_paused = true)]
async fn no_text_of_an_end_or_a_reason_steers_a_terminal() {
    let evil = "TE\u{1b}]0;x\u{7}\r\nRM\u{9b}";
    let far = Far::new(Program::writes(10));
    let mut viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
    viewer.reach(10).await;
    far.only().set(|inside| {
        inside.end = Some(HoldExit {
            v: 1,
            code: 143,
            signal: Some(evil.to_owned()),
            native: 143,
            ended: evil.to_owned(),
            lost: false,
        });
    });
    let exit = viewer.exit().await;
    let signal = exit.signal.unwrap();
    assert_eq!((&signal[..], &exit.ended[..]), ("TE]0;xRM", "TE]0;xRM"));
    far.check();

    let reason = ErrorBody::new(ErrorCode::Denied, evil).with_hint(evil);
    for answer in [
        far::refused(&reason),
        FailMsg {
            error: reason.clone(),
            ran: false,
        }
        .frame(),
    ] {
        let far = Far::new(Program::writes(0));
        far.rules().answer = Some(answer);
        let mut viewer = Viewer::start(&far, start(HoldKind::Tty), NearOptions::default());
        let error = viewer.gone().await;
        assert_eq!(error.message, "TE]0;xRM");
        assert_eq!(error.hint.as_deref(), Some("TE]0;xRM"));
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_forgot_it_ends_it_with_a_clear_error() {
    let not_found = ErrorBody::new(ErrorCode::NotFound, "There is no such one.");
    let fail = |error: &ErrorBody| {
        let error = error.clone();
        FailMsg { error, ran: false }.frame()
    };
    for answer in [
        far::refused(&not_found),
        far::refused(&interrupted()),
        fail(&not_found),
        fail(&interrupted()),
    ] {
        let far = Far::new(Program::writes(1000));
        let mut viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
        viewer.reach(1000).await;
        far.rules().answer = Some(answer);
        far.dialer.cut_all();
        let error = viewer.gone().await;
        assert_eq!(error.code, ErrorCode::NotFound);
        assert!(error.message.contains("on tower is gone"), "{error:?}");
        assert!(error.hint.unwrap().contains("term.list"));
        assert!(!viewer.handle().try_input(b"x"));
        sleep(MINUTE).await;
        assert_eq!(far.dialer.opened(), 2, "it is not started again");
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_refusal_is_told_as_it_is() {
    let denied = ErrorBody::new(ErrorCode::Denied, "You may not do this here.");
    for (refuse, answer) in [
        (None, Some(far::refused(&denied))),
        (Some(DialError::NoKey), None),
        (
            Some(DialError::Refused {
                reason: "removed".to_owned(),
            }),
            None,
        ),
    ] {
        let far = Far::new(Program::writes(0));
        far.dialer.refuse(refuse.clone());
        far.rules().answer = answer.clone();
        let since = Instant::now();
        let error = NearHold::open(
            far.dialer.clone(),
            tower(),
            start(HoldKind::Tty),
            NearOptions::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.machine.as_deref(), Some("tower"));
        assert_eq!(
            since.elapsed(),
            Duration::ZERO,
            "nobody asks twice: {error:?}"
        );
        if answer.is_some() {
            assert_eq!(error, denied.clone().with_machine("tower"));
        }
        assert!(lock(&far.sessions).is_empty());
        far.check();

        // The same when it happens to one that was open, because its right was taken away.
        let far = Far::new(Program::writes(0));
        let mut viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
        far.dialer.refuse(refuse);
        far.rules().answer = answer;
        far.dialer.cut_all();
        assert_eq!(viewer.gone().await, error);
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn a_newer_window_takes_it_over_and_the_older_one_leaves() {
    let far = Far::new(Program::writes(1000));
    let mut old = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    old.reach(1000).await;
    let newer = HoldOpen {
        epoch: 10,
        ..attach(&far.only().id)
    };
    let mut new = Viewer::open(&far, newer, NearOptions::default()).await;
    let error = old.gone().await;
    assert_eq!(error.code, ErrorCode::Conflict);
    new.reach(1000).await;
    sleep(MINUTE).await;
    assert_eq!(new.state(), NearState::Live);
    assert_eq!(new.aways.len(), 0);
    assert!(new.handle().try_input(b"mine"));
    sleep(A_MOMENT).await;
    far.only()
        .viewer(VIEWER, |viewer| assert_eq!(viewer.input, b"mine"));
    far.check();
}

#[tokio::test(start_paused = true)]
async fn attempts_follow_the_row_and_a_hint_comes_first() {
    let gone = Ended::connection(Code::Cut);
    let usual = [0, 250, 750, 1750, 3750, 7750, 12750, 17750];
    let update = [300, 900, 1900, 3900, 8900, 13900];
    for (ended, expected) in [
        (gone, &usual[..]),
        // The other machine changes its version and is back in a moment.
        (Ended::connection(Code::Restart), &update),
        (Ended::stream(Code::Restart), &update),
    ] {
        let far = Far::new(Program::writes(0));
        let watched = Watched::new(&far.dialer);
        let options = NearOptions::default();
        let open = start(HoldKind::Tty);
        let mut hold = NearHold::open(watched.clone(), tower(), open, options)
            .await
            .unwrap();
        sleep(2 * SECOND).await;
        far.dialer.refuse(Some(unreachable()));
        far.dialer.break_all(ended);
        let since = Instant::now();
        sleep(Duration::from_millis(*expected.last().unwrap() as u64) + SECOND).await;
        assert_times(&watched.since(since), expected);

        // It comes in the middle of a pause, and the row begins anew behind it.
        let since = Instant::now();
        far.dialer.hint_now();
        sleep(700 * MS).await;
        let first = if ended == gone { 250 } else { 600 };
        assert_times(&watched.since(since)[..2], &[0, first]);

        // And the machine is there.
        far.dialer.refuse(None);
        far.dialer.hint_now();
        sleep(A_MOMENT).await;
        assert_eq!(hold.handle().state(), NearState::Live);
        assert!(matches!(hold.next().await, Some(NearEvent::Away { .. })));
        assert!(matches!(hold.next().await, Some(NearEvent::Back { .. })));
        far.check();
    }

    // Hints without end do not make it dial without end.
    let far = Far::new(Program::writes(0));
    let watched = Watched::new(&far.dialer);
    watched.eager.store(true, Ordering::Relaxed);
    let _hold = NearHold::open(
        watched.clone(),
        tower(),
        start(HoldKind::Tty),
        NearOptions::default(),
    )
    .await
    .unwrap();
    far.dialer.refuse(Some(unreachable()));
    let since = Instant::now();
    far.dialer.cut_all();
    sleep(10 * SECOND).await;
    let tried = watched.since(since).len();
    assert!((100..=201).contains(&tried), "{tried}");
    far.check();
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_breaks_each_time_is_not_dialled_without_a_pause() {
    let far = Far::new(Program::writes(0));
    // It answers, and breaks before anything was done.
    far.breaks(|number| Breaks {
        back: (number > 0).then_some(400),
        ..Breaks::default()
    });
    let watched = Watched::new(&far.dialer);
    let _hold = NearHold::open(
        watched.clone(),
        tower(),
        start(HoldKind::Tty),
        NearOptions::default(),
    )
    .await
    .unwrap();
    sleep(MS).await;
    far.dialer.cut_all();
    let since = Instant::now();
    far.only()
        .set(|inside| inside.title = Some("x".repeat(400)));
    sleep(20 * SECOND).await;
    let tried = watched.since(since);
    assert!((6..12).contains(&tried.len()), "{tried:?}");
    assert_times(&tried[..4], &[0, 250, 750, 1750]);
    assert_eq!(far.opens().len(), tried.len() + 1, "each of them was there");
    far.check();
}

/// A program that goes on writing over such a link is no reason for more.
#[tokio::test(start_paused = true)]
async fn a_stream_that_breaks_each_time_is_not_dialled_faster_for_what_it_brought() {
    for (writes, breaks, expected) in [
        // A kilobyte, which is nothing.
        (0, 1500, 5..=7),
        // So much that the link is worth it. But it has to live, too, to be dialled at once.
        (1024 * MIB, 200_000, 30..=40),
    ] {
        let far = Far::new(Program::writes(10));
        let watched = Watched::new(&far.dialer);
        let open = start(HoldKind::Pipes);
        let options = NearOptions::default();
        let hold = NearHold::open(watched.clone(), tower(), open, options)
            .await
            .unwrap();
        let mut viewer = Viewer::of(hold, HoldKind::Pipes);
        viewer.reach(10).await;
        sleep(2 * SECOND).await;
        far.breaks(move |_| Breaks::back(breaks));
        far.dialer.cut_all();
        let since = Instant::now();
        far.only().write(writes);
        let writes = async {
            loop {
                far.only().write(1);
                sleep(MS).await;
            }
        };
        let reads = async { while viewer.event().await.is_some() {} };
        let _ = timeout(10 * SECOND, async { tokio::join!(writes, reads) }).await;
        let tried = watched.since(since);
        assert!(tried[0] < 20, "the first one does not wait: {tried:?}");
        assert!(expected.contains(&tried.len()), "{tried:?}");
        let pauses = tried.windows(2).map(|pair| pair[1] - pair[0]);
        assert!(pauses.min().unwrap() >= 250, "{tried:?}");
        assert!(viewer.next > KIB, "they brought something");
        assert!(lock(&far.broken).abs_diff(tried.len() as u64) <= 1);
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn the_input_ends_once_behind_its_last_byte() {
    for kind in [HoldKind::Pipes, HoldKind::Tty] {
        // It ends while the machine is away.
        let far = Far::new(Program {
            until_eof: true,
            ..Program::writes(0).exits(0)
        });
        let mut viewer = Viewer::open(&far, start(kind), NearOptions::default()).await;
        let handle = viewer.handle();
        assert!(handle.input(&mut Bytes::from_static(b"one ")).await);
        sleep(A_MOMENT).await;
        far.dialer.refuse(Some(unreachable()));
        far.dialer.cut_all();
        sleep(A_MOMENT).await;
        assert!(handle.input(&mut Bytes::from_static(b"two")).await);
        handle.finish();
        assert!(!handle.input(&mut Bytes::from_static(b"three")).await);
        sleep(MINUTE).await;
        far.dialer.refuse(None);
        viewer.exit().await;
        let whole = |viewer: &mut far::Viewer| {
            assert_eq!((&viewer.input[..], viewer.eofs), (&b"one two"[..], 1));
        };
        far.only().viewer(VIEWER, whole);
        far.check();

        // The link breaks between the last acknowledgement and the end, and again right behind it.
        let far = Far::new(Program {
            until_eof: true,
            ..Program::writes(0).exits(0)
        });
        let mut viewer = Viewer::open(&far, start(kind), NearOptions::default()).await;
        let handle = viewer.handle();
        assert!(handle.input(&mut Bytes::from_static(b"one two")).await);
        sleep(A_MOMENT).await;
        let session = far.only();
        assert_eq!(session.viewer(VIEWER, |viewer| viewer.taken), 7);
        far.dialer.delay(10 * MS);
        handle.finish();
        sleep(5 * MS).await;
        // INEOF is on its way, and is lost.
        far.dialer.cut_all();
        assert_eq!(session.viewer(VIEWER, |viewer| viewer.eofs), 0);
        until(|| session.viewer(VIEWER, |viewer| viewer.eofs == 1)).await;
        // It arrived, and its acknowledgement is lost.
        far.dialer.cut_all();
        viewer.exit().await;
        session.viewer(VIEWER, whole);
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn who_shows_nothing_holds_the_program_back() {
    for (open, window) in [
        (start(HoldKind::Pipes), 4 * MIB),
        (start_for_ssh(), 64 * KIB),
    ] {
        let far = Far::new(Program::writes(20 * MIB).exits(0));
        let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
        let session = far.only();
        sleep(MINUTE).await;
        assert_eq!(session.now().newest, window);
        assert_eq!(far.heard(tag::HOLD_ACK).len(), 0);
        // What he takes without showing it changes nothing.
        let taken = soon(viewer.hold.next()).await.unwrap();
        sleep(MINUTE).await;
        assert_eq!(session.now().newest, window);
        let upto = taken.upto().unwrap();
        viewer.hold.handle().shown(upto);
        sleep(A_MOMENT).await;
        assert_eq!(session.now().newest, window + upto);

        viewer.next = upto;
        viewer.exit().await;
        assert_eq!(viewer.next, 20 * MIB);
        until(|| session.now().heard_end).await;
        far.check();
    }
}

#[tokio::test(start_paused = true)]
async fn acknowledgements_come_by_amount_or_time_and_after_each_answer() {
    let far = Far::new(Program::writes(0));
    let mut viewer = Viewer::open(&far, start(HoldKind::Pipes), NearOptions::default()).await;
    let session = far.only();
    // Little by little for two seconds.
    for _ in 0..1000 {
        session.write(10);
        timeout(2 * MS, viewer.event()).await.ok();
        sleep(2 * MS).await;
    }
    viewer.reach(10_000).await;
    sleep(100 * MS).await;
    let acks = far.heard(tag::HOLD_ACK);
    assert_eq!(acks.last().unwrap().number, 10_000);
    assert!((20..=90).contains(&acks.len()), "{}", acks.len());
    for pair in acks.windows(2).skip(1) {
        assert!(pair[1].at - pair[0].at >= 49 * MS, "{pair:?}");
    }

    // After a cut the last one is said again, since nobody knows whether it was heard.
    far.dialer.cut_all();
    sleep(100 * MS).await;
    let again = far.heard(tag::HOLD_ACK);
    assert_eq!(again.len(), acks.len() + 1);
    let last = again.last().unwrap();
    assert_eq!((last.stream, last.number), (1, 10_000));

    // Much at once does not wait.
    session.write(20 * KIB);
    viewer.reach(10_000 + 20 * KIB).await;
    sleep(MS).await;
    assert_eq!(
        far.heard(tag::HOLD_ACK).last().unwrap().number,
        10_000 + 20 * KIB
    );
    far.check();
}

#[tokio::test(start_paused = true)]
async fn a_holder_that_has_seen_many_others_since_still_takes_input() {
    let far = Far::new(Program::writes(0));
    let viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    let handle = viewer.handle();
    assert!(handle.try_input(b"make\n") && handle.signal(SignalName::Winch));
    sleep(A_MOMENT).await;
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    // It remembers the last 64 viewers and no more.
    far.only().set(|inside| inside.viewers.clear());
    far.dialer.refuse(None);
    sleep(SECOND).await;
    assert!(handle.try_input(b"ls\n") && handle.signal(SignalName::Int));
    sleep(A_MOMENT).await;
    far.only().viewer(VIEWER, |viewer| {
        assert_eq!(viewer.input, b"ls\n");
        assert_eq!(viewer.signals, [SignalName::Int]);
    });
    assert_eq!(handle.state(), NearState::Live);
    far.check();
}

#[tokio::test(start_paused = true)]
async fn each_stream_says_who_looks_and_how_large_the_window_is() {
    let far = Far::new(Program::writes(0));
    let open = HoldOpen {
        as_principal: "agent-a".to_owned(),
        history: 500,
        ..start(HoldKind::Tty)
    };
    let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
    let handle = viewer.handle();
    let size = |cols, rows, pixels| Resize { cols, rows, pixels };
    handle.resize(size(100, 30, None));
    handle.resize(size(100, 30, None));
    sleep(A_MOMENT).await;
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    sleep(A_MOMENT).await;
    handle.resize(size(90, 20, None));
    handle.resize(size(120, 40, None));
    far.dialer.refuse(None);
    far.dialer.hint_now();
    sleep(A_MOMENT).await;
    // OPEN has no place for pixels, so they follow it.
    handle.resize(size(120, 40, Some((1200, 800))));
    far.dialer.cut_all();
    sleep(SECOND).await;
    viewer.rest().await;

    let opens = far.opens();
    let said: Vec<_> = opens
        .iter()
        .map(|open| (open.epoch, open.cols, open.rows))
        .collect();
    let sizes = [(80, 24), (120, 40), (120, 40)];
    assert_eq!(said.len(), 3);
    for (said, (cols, rows)) in said.iter().zip(sizes) {
        assert_eq!((said.1, said.2), (Some(cols), Some(rows)));
    }
    assert!(said.is_sorted_by(|one, next| one.0 < next.0));
    for open in &opens {
        assert_eq!(
            (&open.as_principal[..], &open.viewer[..]),
            ("agent-a", VIEWER)
        );
        assert_eq!((open.mode, open.history), (Mode::Control, 500));
    }
    // Once it has answered it is never started again, only looked at.
    assert!(opens[0].start.is_some());
    for open in &opens[1..] {
        assert_eq!(open.start, None);
        assert_eq!(open.attach.as_ref(), Some(&far.only().id));
    }
    far.only().viewer(VIEWER, |viewer| {
        assert_eq!(viewer.sizes.first(), Some(&size(100, 30, None)));
        assert_eq!(viewer.sizes.last(), Some(&size(120, 40, Some((1200, 800)))));
    });
    far.check();
}

#[tokio::test(start_paused = true)]
async fn one_who_only_looks_says_nothing_else() {
    let far = Far::new(Program::writes(1000));
    let owner = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    let open = HoldOpen {
        viewer: "00000000000000b2".to_owned(),
        mode: Mode::Watch,
        ..attach(&far.only().id)
    };
    let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
    let handle = viewer.handle();
    viewer.reach(1000).await;
    far.only()
        .set(|inside| inside.title = Some("make \u{1b}]0;x\u{7}all".to_owned()));
    viewer.rest().await;
    assert_eq!(viewer.titles.len(), 1);
    let title = &viewer.titles[0];
    assert!(
        title.starts_with("make") && !title.contains(char::is_control),
        "{title:?}"
    );

    assert!(!handle.try_input(b"rm") && !handle.signal(SignalName::Int));
    assert!(!handle.input(&mut Bytes::from_static(b"rm")).await);
    handle.finish();
    handle.resize(Resize {
        cols: 1,
        rows: 1,
        pixels: None,
    });
    far.dialer.cut_all();
    sleep(A_MOMENT).await;
    viewer.rest().await;
    assert!(soon(viewer.hold.detach()).await);
    // The far side takes anything but ACK and DETACH from him for a fault.
    far.check();
    assert!(far.only().now().end.is_none());
    drop(owner);
}

/// Otherwise a command from long ago runs as soon as somebody may type again.
#[tokio::test(start_paused = true)]
async fn what_was_given_before_one_may_only_look_never_arrives() {
    // Before the first answer.
    let far = Far::new(Program::writes(0));
    far.rules().watch = true;
    let viewer = Viewer::start(&far, start(HoldKind::Tty), NearOptions::default());
    let handle = viewer.handle();
    assert!(handle.try_input(b"rm -rf build\n") && handle.signal(SignalName::Kill));
    soon(viewer.hold.opened()).await.unwrap();
    assert_eq!(viewer.hold.ok().unwrap().mode, Mode::Watch);
    let session = far.only();
    let again = async |may: bool| {
        far.rules().watch = !may;
        far.dialer.cut_all();
        sleep(6 * SECOND).await;
        assert_eq!(handle.try_input(b""), may);
        assert_eq!(handle.signal(SignalName::Winch), may);
        sleep(A_MOMENT).await;
    };
    assert!(!handle.try_input(b"x") && !handle.signal(SignalName::Int));
    sleep(HOUR).await;
    again(true).await;
    session.viewer(VIEWER, |viewer| {
        assert_eq!(viewer.input, b"");
        assert_eq!(viewer.signals, [SignalName::Winch]);
    });
    // What is given now arrives, and nobody finds a gap in front of it.
    assert!(handle.try_input(b"one ") && handle.signal(SignalName::Int));
    sleep(A_MOMENT).await;

    // While it is away, and the right is taken away meanwhile.
    far.dialer.refuse(Some(unreachable()));
    far.dialer.cut_all();
    sleep(A_MOMENT).await;
    assert!(handle.try_input(b"two ") && handle.signal(SignalName::Term));
    far.dialer.refuse(None);
    again(false).await;
    again(false).await;
    again(true).await;
    assert!(handle.try_input(b"three"));
    sleep(A_MOMENT).await;
    session.viewer(VIEWER, |viewer| {
        assert_eq!(viewer.input, b"one three");
        let (winch, int) = (SignalName::Winch, SignalName::Int);
        assert_eq!(viewer.signals, [winch, int, winch]);
    });
    far.check();

    // Who leaves hears that it has not arrived, and who wanted to end it that he may not.
    for close in [false, true] {
        let far = Far::new(Program::writes(0));
        far.rules().watch = true;
        let viewer = Viewer::start(&far, start(HoldKind::Tty), NearOptions::default());
        // So that the answer comes behind what is asked here.
        far.dialer.delay(50 * MS);
        let since = Instant::now();
        let heard = if close {
            sleep(A_MOMENT).await;
            soon(viewer.hold.close()).await
        } else {
            assert!(viewer.hold.handle().try_input(b"make\n"));
            sleep(A_MOMENT).await;
            soon(viewer.hold.detach()).await
        };
        assert!(!heard && since.elapsed() < SECOND, "{:?}", since.elapsed());
        sleep(SECOND).await;
        far.only().viewer(VIEWER, |viewer| {
            assert_eq!((&viewer.input[..], viewer.closes), (&b""[..], 0));
        });
        far.check();
    }
}

/// One who does not understand this stream says the same each time. But what ends the whole
/// connection may be about anything on it, and the terminal is still there.
#[tokio::test(start_paused = true)]
async fn only_a_stream_that_was_not_understood_is_given_up() {
    let far = Far::new(Program::writes(10));
    let mut viewer = Viewer::open(&far, start(HoldKind::Tty), NearOptions::default()).await;
    viewer.reach(10).await;
    far.dialer.break_all(Ended::connection(Code::Protocol));
    sleep(SECOND).await;
    assert_eq!(viewer.state(), NearState::Live);
    far.only().write(10);
    viewer.reach(20).await;
    assert_eq!((viewer.aways.len(), viewer.backs.len()), (1, 1));

    far.dialer.break_all(Ended::stream(Code::Protocol));
    let error = viewer.gone().await;
    assert!(error.message.contains("do not understand"), "{error:?}");
    sleep(MINUTE).await;
    assert_eq!(far.dialer.opened(), 2);
    far.check();
}

/// Only a plain `"ran": false` says that nothing runs there.
#[tokio::test(start_paused = true)]
async fn what_may_run_there_is_waited_for_and_told() {
    let text = "The holder did not answer in time.";
    let fail = |code, ran| {
        let error = ErrorBody::new(code, text);
        Some(FailMsg { error, ran }.frame())
    };
    let open = |far: &Far, options| {
        let open = start(HoldKind::Pipes);
        NearHold::open(far.dialer.clone(), tower(), open, options)
    };
    let told = |error: &ErrorBody| {
        let sentence = "What was to be started there may run.";
        let hint = error.hint.as_deref().unwrap_or_default();
        let told = error.message.contains(sentence);
        assert_eq!(told, hint.contains("term.list"), "{error:?}");
        assert_eq!(error.machine.as_deref(), Some("tower"));
        told
    };

    // It takes its time, and is there in the end.
    let far = Far::new(Program::writes(0));
    far.rules().answer = fail(ErrorCode::Timeout, true);
    let wait = async {
        sleep(20 * SECOND).await;
        far.rules().answer = None;
    };
    let (hold, ()) = tokio::join!(open(&far, NearOptions::default()), wait);
    assert_eq!(hold.unwrap().handle().state(), NearState::Live);
    far.only();
    far.check();

    // It never is. Nobody waits longer than for a machine that says nothing.
    let far = Far::new(Program::writes(0));
    far.rules().answer = fail(ErrorCode::Timeout, true);
    let since = Instant::now();
    let error = open(&far, NearOptions::default()).await.unwrap_err();
    let took = since.elapsed();
    assert!(
        took >= 30 * SECOND && took < 36 * SECOND && far.opens().len() > 5,
        "{took:?}"
    );
    assert!(error.code == ErrorCode::Timeout && error.message.starts_with(text));
    assert!(told(&error), "{error:?}");
    let opens = far.opens();
    assert!(opens.is_sorted_by(|one, next| one.epoch < next.epoch));
    assert!(opens.iter().all(|open| open.viewer == VIEWER));

    // It goes away after that, and then it is waited for as one that did.
    let far = Far::new(Program::writes(0));
    far.rules().answer = fail(ErrorCode::Timeout, true);
    let since = Instant::now();
    let goes = async {
        sleep(SECOND).await;
        far.dialer.refuse(Some(unreachable()));
    };
    let options = away(AwayLimit::Awake(10 * MINUTE));
    let (error, ()) = tokio::join!(open(&far, options), goes);
    let (error, took) = (error.unwrap_err(), since.elapsed());
    assert!(
        took >= 10 * MINUTE && took < 11 * MINUTE,
        "{took:?} {error:?}"
    );
    assert!(error.code == ErrorCode::Unreachable && told(&error));

    // A reason that does not pass is told at once, and the same beside it.
    for ran in [false, true] {
        let far = Far::new(Program::writes(0));
        far.rules().answer = fail(ErrorCode::Failed, ran);
        let error = open(&far, NearOptions::default()).await.unwrap_err();
        assert_eq!((far.opens().len(), error.code), (1, ErrorCode::Failed));
        assert_eq!(told(&error), ran, "{error:?}");
    }
    // Who only looks has started nothing.
    let far = Far::new(Program::writes(0));
    far.rules().answer = fail(ErrorCode::Timeout, true);
    let look = attach("k3f9q2a0");
    let error = NearHold::open(far.dialer.clone(), tower(), look, NearOptions::default())
        .await
        .unwrap_err();
    assert!(far.opens().len() == 4 && !told(&error), "{error:?}");
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_does_not_answer_is_not_waited_for_for_ever() {
    let open = |far: &Far, options| {
        let open = start(HoldKind::Pipes);
        NearHold::open(far.dialer.clone(), tower(), open, options)
    };
    let took = |since: Instant, least: Duration| {
        let took = since.elapsed();
        assert!(took >= least && took < least + 6 * SECOND, "{took:?}");
    };

    // Nobody is there.
    let far = Far::new(Program::writes(0));
    far.dialer.refuse(Some(unreachable()));
    let since = Instant::now();
    let error = open(&far, NearOptions::default()).await.unwrap_err();
    took(since, 2500 * MS);
    assert_eq!(error.code, ErrorCode::Unreachable);

    // It is reached and says nothing.
    let far = Far::new(Program::writes(0));
    far.rules().silent = true;
    let since = Instant::now();
    let error = open(&far, NearOptions::default()).await.unwrap_err();
    took(since, 30 * SECOND);
    assert_eq!(error.code, ErrorCode::Timeout);
    assert!(error.message.contains("may run"), "{error:?}");
    far.check();

    // It is reached, goes away before the answer, and something may run there by now. So it is waited
    // for as if it had answered.
    let far = Far::new(Program::writes(0));
    far.breaks(|_| Breaks::back(1));
    let since = Instant::now();
    let error = open(&far, away(AwayLimit::Awake(10 * MINUTE)))
        .await
        .unwrap_err();
    took(since, 10 * MINUTE);
    assert_eq!(error.code, ErrorCode::Unreachable);
    assert!(error.message.contains("may run"), "{error:?}");
    far.only();
    far.check();

    // It has no room. That may pass, and if it does not, nobody waits long for it.
    let busy = ErrorBody::new(ErrorCode::Busy, "There is no room.");
    let fail = FailMsg {
        error: busy.clone(),
        ran: false,
    };
    let far = Far::new(Program::writes(0));
    far.rules().answer = Some(fail.frame());
    let since = Instant::now();
    let error = open(&far, NearOptions::default()).await.unwrap_err();
    assert!(since.elapsed() < 2 * SECOND);
    assert_eq!(far.opens().len(), 4);
    assert_eq!(error, busy.with_machine("tower"));
    let wait = async {
        sleep(300 * MS).await;
        far.rules().answer = None;
    };
    let (hold, ()) = tokio::join!(open(&far, NearOptions::default()), wait);
    assert_eq!(hold.unwrap().handle().state(), NearState::Live);
    far.check();

    // One that was open is not given up because of that.
    let far = Far::new(Program::writes(0));
    let hold = open(&far, NearOptions::default()).await.unwrap();
    far.rules().answer = Some(fail.frame());
    far.dialer.cut_all();
    sleep(MINUTE).await;
    assert!(matches!(hold.handle().state(), NearState::Away { .. }));
    far.rules().answer = None;
    sleep(6 * SECOND).await;
    assert_eq!(hold.handle().state(), NearState::Live);
    far.check();
}

#[tokio::test(start_paused = true)]
async fn another_language_is_no_reason_to_go_on() {
    let pipes = Program::writes(0);
    for answer in [
        // An OUTPUT before the OK, a type that nobody knows, and an OK that is none.
        Frame::new(tag::OUTPUT, Bytes::from_static(&[0, 1, 1])),
        Frame::new(0x2F, Bytes::new()),
        Frame::new(tag::OK, Bytes::from_static(b"{}")),
    ] {
        let far = Far::new(pipes);
        far.rules().answer = Some(answer);
        let error = NearHold::open(
            far.dialer.clone(),
            tower(),
            start(HoldKind::Pipes),
            NearOptions::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::Failed);
        assert!(error.message.contains("do not understand"), "{error:?}");
        assert_eq!(far.dialer.opened(), 1);
        far.check();
    }
}

/// Everything at once on real threads and the real clock, where nothing takes turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cuts_from_another_thread_lose_nothing_either() {
    let (pipes, tty) = (start(HoldKind::Pipes), start_for_ssh());
    let (pipes, tty) = (everything_at_once(pipes), everything_at_once(tty));
    let (pipes, tty) = (tokio::spawn(pipes), tokio::spawn(tty));
    pipes.await.unwrap();
    tty.await.unwrap();
}

async fn everything_at_once(open: HoldOpen) {
    const LINES: usize = 20_000;
    const CUTS: usize = 100;
    let kind = open.start.as_ref().unwrap().kind;
    let far = Far::new(Program::writes(0));
    let mut viewer = Viewer::open(&far, open, NearOptions::default()).await;
    let handle = viewer.handle();
    let session = far.only();

    let cuts = {
        let (far, session) = (Arc::clone(&far), Arc::clone(&session));
        tokio::spawn(async move {
            let mut dice = Dice::new(8);
            for cut in 1..=CUTS {
                sleep(MS * dice.below(12) as u32).await;
                session.write(100_000 + dice.below(200_000));
                far.dialer.cut_all();
                // So that the next one meets a stream, and not one of the pauses between them, which
                // get longer over such a link.
                while far.dialer.opened() <= cut {
                    far.dialer.hint_now();
                    sleep(MS).await;
                }
            }
        })
    };
    let types = tokio::spawn(async move {
        let mut all = Vec::new();
        for line in 0..LINES {
            let text = format!("line {line}\n");
            all.extend_from_slice(text.as_bytes());
            assert!(handle.input(&mut Bytes::from(text)).await);
            if line % 100 == 0 {
                // For about as long as the cuts go on.
                sleep(25 * MS).await;
            }
            if line % 1000 == 0 {
                assert!(handle.signal(SignalName::Usr1));
            }
        }
        handle.finish();
        all
    });
    let ends = {
        let session = Arc::clone(&session);
        async move {
            cuts.await.unwrap();
            let all = types.await.unwrap();
            while session.viewer(VIEWER, |viewer| viewer.eofs == 0 || viewer.done < 20) {
                sleep(MS).await;
            }
            session.exit(9);
            all
        }
    };
    let (all, exit) = timeout(60 * SECOND, async { tokio::join!(ends, viewer.exit()) })
        .await
        .unwrap();
    assert_eq!((exit.code, exit.lost), (9, false));
    assert_eq!(viewer.next, session.now().newest);
    session.viewer(VIEWER, |viewer| {
        assert!(viewer.input == all);
        assert_eq!((viewer.eofs, viewer.signals.len()), (1, 20));
    });
    assert!(viewer.pictures.is_empty(), "{kind:?}");
    assert!(!viewer.aways.is_empty());
    assert!(far.dialer.opened() > CUTS, "each cut met a stream");
    far.check();
}

//! Every seam that other packages build on, used once in the form it has. What is missing or has another
//! form does not compile here, before anybody has built on it. What does something is only named and
//! never run: most of it is a stub, and whoever fills one in tests it where it stands.
//!
//! What only its own crate can see is used there: the controllers of legion-mesh, the keys of
//! legion-relay, and the commands and arguments of legion-cli in its `tests/cli.rs`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use legion_core::audit::Outcome;
use legion_core::{CancellationToken, Paths};
use legion_doors::front::gate::gate;
use legion_doors::front::rule::{Asked, judge};
use legion_doors::front::{FrontEntry, FrontOptions};
use legion_link::phone_mesh::PhoneMesh;
use legion_mesh::testing::FakeControl;
use legion_mesh::{
    Admitted, GuestNear, Heard, LOG_FILTER, LinkState, LinkStatus, MeshConfig, MeshControl,
    MeshEndpoint, OnePeer, Peer, RelaySpec, UdpNote, near_udp,
};
use legion_net::Fleet;
use legion_net::pool::FleetOptions;
use legion_os::guard_child::run_limited;
use legion_os::login::{LoginCommand, LoginRun, login_command};
use legion_os::protected::{LanState, lan_state};
use legion_os::pty::{Size, spawn_tty};
use legion_os::service_install::{Form, Places, ServicePlan, ServiceState};
use legion_os::wake::{StayAwake, awake_ms};
use legion_os::{cgroup, oom};
use legion_proto::ErrorBody;
use legion_ssh::SshTarget;
use legion_term::pool::Starter;
use legion_wire::codes::Claim;
use legion_wire::control::{GuestHttp, HelloMsg, Ping, put_ping, put_pong, take};
use legion_wire::guest_code::GuestCode;
use legion_wire::hold::{Close, HoldKind, HoldOpen, HoldStart, Mode, Resize, Run, Share, SshEnv};
use legion_wire::line::read_from;
use legion_wire::local::{InviteAsk, LocalOpen, OpenReq, SelfOp};
use legion_wire::near_pipe::{NearListen, NearPipe};
use legion_wire::pipe::{ListenAt, ListenOpen, PipeOpen, Target};
use legion_wire::secret::{PREFIXES, contains_secret};
use legion_wire::{
    BoxFuture, BoxRead, BoxWrite, Dialer, Kind, Opened, PeerDatagrams, PeerFacts, PeerKey, PeerRef,
    Sent, StreamIo, VERSION, Via,
};
use serde_json::Value;
use tokio::net::UdpSocket;
use zeroize::Zeroizing;

use crate::ctx::{NodeCtx, nowhere};
use crate::{exchange, join};

const KEY: PeerKey = PeerKey([7; 32]);
const WAIT: Duration = Duration::from_secs(1);

fn tower() -> PeerRef {
    PeerRef {
        machine: "tower".to_owned(),
        system: None,
    }
}

fn facts() -> PeerFacts {
    serde_json::from_str(r#"{"machine":"tower","path":{"via":"direct"}}"#).unwrap()
}

fn owner() -> String {
    "owner".to_owned()
}

#[test]
fn messages_between_machines() {
    // One ALPN less, and the limit of a claim is the one of a stranger.
    let alpns = [
        legion_wire::ALPN,
        legion_wire::ALPN_UDP,
        legion_wire::ALPN_GUEST,
        legion_wire::ALPN_GUEST_UDP,
    ];
    assert!(alpns.iter().all(|alpn| alpn.starts_with(b"legion")));
    assert_eq!(legion_wire::MAX_JOIN, 4 * 1024);
    for via in [Via::Direct, Via::Relay, Via::Avoided, Via::Local] {
        match via {
            Via::Direct | Via::Relay | Via::Avoided | Via::Local => {}
        }
    }
    // Only as datagrams.
    assert_eq!(take(&put_ping(5)), Some(Ping::Ping(5)));
    assert_eq!(take(&put_pong(5)), Some(Ping::Pong(5)));
    let hello = HelloMsg {
        http: Some(GuestHttp {
            host: Some("notes.example".to_owned()),
        }),
        ..HelloMsg::default()
    };
    assert!(
        serde_json::to_string(&hello)
            .unwrap()
            .contains("notes.example")
    );
    // No words for a token of a relay, and a fleet code is a secret.
    assert!(!PREFIXES.contains(&"lr1."));
    assert!(contains_secret(b"1110-03RY-5MY4-PPK9-F23S-D9DM-RF93-Z7XZ"));
    assert!(read_from(&b"nothing"[..]).is_err());

    let (io, _far) = StreamIo::pair(64);
    let opened = Opened {
        io,
        facts: Arc::new(facts()),
        binding: [3; 32],
        datagrams: None,
    };
    assert!(Claim::new(&[1; 32], &opened.binding).holds(&opened.binding));
}

#[test]
fn messages_of_terminals_and_pipes() {
    let start = HoldStart {
        kind: HoldKind::Tty,
        run: Run::LineBytes(vec![0xFF]),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        xpixel: Some(1600),
        ypixel: Some(900),
        modes: vec![(3, 127)],
        name: None,
        ssh: Some(SshEnv { agent: None }),
    };
    let open = HoldOpen {
        v: VERSION,
        start: Some(start),
        attach: None,
        viewer: "0011223344556677".to_owned(),
        epoch: 1,
        cols: Some(80),
        rows: Some(24),
        mode: Mode::Control,
        have: None,
        history: 0,
        colors: None,
        caps: Vec::new(),
        as_principal: owner(),
    };
    let text = serde_json::to_string(&open).unwrap();
    assert_eq!(serde_json::from_str::<HoldOpen>(&text).unwrap(), open);
    // A watcher gets nothing from before, and nobody can say otherwise.
    let share = Share {
        principal: owner(),
        mode: Mode::Watch,
        until: "2027-01-01T12:00:00Z".to_owned(),
        from: Some(9),
    };
    assert!(
        serde_json::to_value(&share)
            .unwrap()
            .get("history")
            .is_none()
    );
    let resize = Resize {
        cols: 80,
        rows: 24,
        pixels: Some((1600, 900)),
    };
    assert_eq!(Resize::read(&resize.frame()).unwrap(), resize);
    let close = Close {
        number: 0,
        everything: true,
    };
    assert_eq!(Close::read(&close.frame()).unwrap(), close);

    let pipe = PipeOpen {
        v: VERSION,
        id: "00".repeat(16),
        epoch: 1,
        fresh: true,
        to: Target::Sshd,
        recv: 0,
        ack: 0,
        win: 1,
        as_principal: owner(),
        ssh: true,
    };
    let listen = ListenOpen {
        v: VERSION,
        listen: "00".repeat(16),
        epoch: 1,
        at: ListenAt::Agent,
        label: String::new(),
        as_principal: owner(),
        ssh: true,
    };
    assert!(pipe.ssh && listen.ssh);
}

#[test]
fn what_programs_ask_their_node() {
    let request = OpenReq {
        v: VERSION,
        to: tower(),
        kind: Kind::Rpc as u8,
        wait_ms: 1000,
    };
    assert_eq!(request, OpenReq::new(tower(), Kind::Rpc, WAIT));
    for ask in [
        InviteAsk::Machine {
            name: Some("laptop".to_owned()),
            system: None,
            principal: owner(),
            by: vec![KEY],
        },
        InviteAsk::Device {
            id: "4f2a".to_owned(),
        },
        InviteAsk::Guest {
            id: "4f2a".to_owned(),
        },
    ] {
        for op in [
            SelfOp::Invite {
                key: KEY,
                ask,
                exp: 1_800_000_000,
            },
            SelfOp::Uninvite { key: Some(KEY) },
            SelfOp::Uninvite { key: None },
        ] {
            let asked = LocalOpen::Node(Box::new(op));
            assert_eq!(LocalOpen::read(&asked.frame()).unwrap(), asked);
        }
    }
}

/// The datagrams of a connection that has ended.
struct Ended;

impl PeerDatagrams for Ended {
    fn conn(&self) -> u64 {
        1
    }

    fn dialled(&self) -> bool {
        true
    }

    fn max(&self) -> Option<usize> {
        None
    }

    fn send(&self, _: &[Bytes]) -> Sent {
        Sent::Gone
    }

    fn recv<'a>(&'a self, _: &'a mut Vec<Bytes>) -> BoxFuture<'a, bool> {
        Box::pin(std::future::ready(false))
    }
}

#[test]
fn the_endpoint() {
    match Ended.send(&[Bytes::from_static(b"one"), Bytes::from_static(b"two")]) {
        Sent::Ok { full } => assert!(!full),
        Sent::TooLarge | Sent::Gone => {}
    }
    let config = MeshConfig {
        fallback_port: Some(0),
        relays: vec![RelaySpec {
            url: "https://relay.example".to_owned(),
            quic_port: 7842,
        }],
        ..MeshConfig::new(Zeroizing::new([0xAB; 32]))
    };
    assert!(!format!("{config:?}").to_lowercase().contains("abab"));
    assert!(LOG_FILTER.contains("iroh=warn"));
    // Whom a temporary key and a blocked one are.
    for only in [Kind::Claim, Kind::Peers] {
        let admitted = Admitted {
            name: String::new(),
            max_streams: 1,
            only: Some(only),
        };
        assert_eq!(admitted.only, Some(only));
    }
    let heard = Heard::Up {
        conn: 1,
        facts: Arc::new(facts()),
        peers_rev: Some("0011223344556677".to_owned()),
    };
    assert!(matches!(
        heard,
        Heard::Up {
            peers_rev: Some(_),
            ..
        }
    ));
    let status = LinkStatus {
        key: KEY,
        name: "tower".to_owned(),
        state: LinkState::Dialing,
        path: None,
        paths: Vec::new(),
        sent: 0,
        received: 0,
        streams: 0,
        unread: 0,
        since: 0,
        account_refused: true,
    };
    assert!(status.account_refused);
    let _ = async |endpoint: &MeshEndpoint| {
        endpoint.renew().await;
        endpoint.port()
    };
    let _ = |control: FakeControl| -> Arc<dyn MeshControl> { Arc::new(control) };
    let _ = async || {
        let one = Arc::new(OnePeer::new(KEY, Vec::new()));
        let config = || MeshConfig::new(Zeroizing::new([1; 32]));
        let phone = PhoneMesh::new(Arc::new(config), one);
        phone.moved().await;
        phone.suspend().await;
        phone.open(&tower(), Kind::Rpc, WAIT).await
    };
    let _ = async |code: &GuestCode| {
        let near: Arc<GuestNear> = GuestNear::open(code, &[2; 32]).await?;
        let _: Arc<HelloMsg> = near.hello();
        Ok::<(), ErrorBody>(())
    };
    let _ = async |target: Target, socket: UdpSocket, stop: CancellationToken| {
        let note = |note: UdpNote| match note {
            UdpNote::Up { .. } | UdpNote::Away { .. } | UdpNote::Lost(_) => {}
        };
        near_udp(nowhere(), tower(), target, owner(), socket, note, stop).await
    };
}

#[test]
fn near_halves_and_doors() {
    let _ = async || {
        let to = Target::Sshd;
        let pipe = NearPipe::open(nowhere(), tower(), to, owner(), true, WAIT).await?;
        let id = Some("00".repeat(16));
        let at = ListenAt::Agent;
        let listen =
            NearListen::open(nowhere(), tower(), at, "agent", id, owner(), true, WAIT).await?;
        Ok::<(NearPipe, NearListen), ErrorBody>((pipe, listen))
    };
    let asked = Asked {
        method: "GET",
        host: Some("127.0.0.1:8080"),
        origin: None,
        referer: Some("http://192.0.2.1/"),
        site: None,
        mode: None,
        dest: None,
    };
    let _ = judge(&asked, &|host| host == "127.0.0.1:8080");
    let _ = async |client: (BoxRead, BoxWrite), service: (BoxRead, BoxWrite)| {
        gate(client, service, Arc::new(|_| true)).await
    };
    let entry = FrontEntry {
        machine: "tower".to_owned(),
        service: "notes".to_owned(),
        address: "127.0.0.1:8080".to_owned(),
        host: None,
    };
    assert_eq!(entry.host, None);
    let options = FrontOptions { secret: [9; 32] };
    assert!(!format!("{options:?}").contains('9'));
    let _ = async |stdin: BoxRead, stdout: BoxWrite| {
        let target = SshTarget {
            dialer: nowhere(),
            to: tower(),
            as_principal: owner(),
            host_seed: Zeroizing::new([1; 32]),
            away_max: WAIT,
            quiet: true,
        };
        legion_ssh::serve(stdin, stdout, target).await
    };
}

#[test]
fn the_system() {
    let _ = || -> legion_os::Result<Option<i32>> { run_limited(&[]) };
    let _ = || {
        oom::reset_score();
        oom::raise_open_files();
        oom::reset_open_files();
    };
    let _ = || cgroup::own_subgroup("holders");
    let _ = |awake: &StayAwake| awake.set(true);
    let _ = || -> u64 { awake_ms() };
    let _ = || -> LanState { lan_state() };
    let size = Size {
        cols: 80,
        rows: 24,
        xpixel: 1600,
        ypixel: 900,
    };
    let command = LoginCommand {
        program: PathBuf::from("sh"),
        arg0: None,
        args: Vec::new(),
        raw: Some(OsString::from("/c dir")),
        env: Vec::new(),
        cwd: PathBuf::from("/"),
    };
    let _ = || spawn_tty(&command, size, &[(3, 127)]);
    let line = LoginRun::Line(OsString::from("ls"));
    let _ = || login_command(&line, &[], None, true);

    for form in [Form::Limited, Form::Elevated] {
        let plan = ServicePlan {
            account: "me".to_owned(),
            uid: Some(1000),
            sid: None,
            home: PathBuf::from("/home/me"),
            config: PathBuf::from("/home/me/.config/legion"),
            state: PathBuf::from("/home/me/.local/state/legion"),
            program: PathBuf::from("/home/me/bin/legion"),
            system: true,
            form,
        };
        match plan.form {
            Form::Limited | Form::Elevated => {}
        }
    }
    match ServiceState::Queued {
        ServiceState::Missing
        | ServiceState::Stopped
        | ServiceState::Queued
        | ServiceState::Running { .. } => {}
    }
    let _ = |places: Places| places.guard;

    #[cfg(windows)]
    {
        use legion_os::ipc::{LocalListener, pipe_is_message, write_empty_message};
        let _ = || LocalListener::bind_pipe("legion-probe");
        let _ = async |pipe: &tokio::net::windows::named_pipe::NamedPipeClient| {
            let _ = pipe_is_message(pipe);
            write_empty_message(pipe).await
        };
    }
}

#[test]
fn the_parts_of_a_node() {
    let _ = async |state: &Path, program: &Path, start: HoldStart| {
        let starter = Starter::new(state);
        starter.warm(program);
        let viewer = "0011223344556677";
        starter.start(program, start, "owner", viewer, &[KEY]).await
    };
    let _ = async |ctx: &NodeCtx| {
        let _: Option<PathBuf> = ctx.children.program();
        let _: Vec<String> = ctx.holders.end_from(&|keys| keys.contains(&KEY)).await;
        let _: bool = ctx.invites.knows(&KEY);
        ctx.exchange.settled(&KEY).await;
        let _: bool = ctx.exchange.push_relays(WAIT).await;
        ctx.leases.background().lost().await;
        let span = ctx
            .audit_open("term.open", "term.close", None, None, Value::Null)
            .await;
        span.moved(1, 2);
        span.end(Outcome::Ok, "it ended");
    };
    #[cfg(unix)]
    let _ = |path: &Path| crate::listen::bind_unix(path);
    // A temporary key is nobody, and a blocked one has no rights.
    let _ = async |ctx: Arc<NodeCtx>, peer: Arc<Peer>, io: StreamIo, gone: CancellationToken| {
        join::serve(ctx, peer, io, gone).await
    };
    let _ = async |ctx: Arc<NodeCtx>, peer: Arc<Peer>, io: StreamIo, gone: CancellationToken| {
        exchange::serve(ctx, None, peer, io, gone).await
    };
    // Streams of ours go through the node that runs here, whoever asks for them.
    let _ = |paths: &Paths, dialer: Arc<dyn Dialer>| {
        Fleet::with_dialer(paths, FleetOptions::default(), dialer)
    };
}

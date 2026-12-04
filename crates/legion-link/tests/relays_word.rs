//! The relay's-word rule: until a request for a machine has been written to a relay, that relay's
//! failure ends only the attempt through it; once it has been written, the call ends there.
//!
//! In the main fleet `studio` is ratcheted and unreachable directly. Its relays are `tower`, tried
//! first, which fails the sealed tunnel with a forged error at one step (channel open, greeting or
//! tunnel reply), and `nas`, an honest relay too old to seal. Whatever `tower` says, `nas` must be
//! tried next, and the error the caller gets must name `studio` with one of the fixed causes,
//! carrying nothing `tower` wrote.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use legion_link::proto::{ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, method};
use legion_link::{
    CancellationToken, DeviceKey, Link, LinkConfig, LinkOptions, NodeLink, PutIfExists, PutRequest,
    RawStream, Session, SshTarget, StreamOpenError, StreamOpener, TransportHandle,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

const FORGED: &str = "FORGED-BY-RELAY";

/// Where `tower` fails the tunnel.
#[derive(Clone, Copy, Debug)]
enum Stage {
    /// It refuses the channel.
    ChannelOpen,
    /// It answers the channel with something other than a greeting this client speaks.
    Greeting,
    /// It greets, offers tunnels, then refuses the tunnel request.
    TunnelReply,
}

const STAGES: [Stage; 3] = [Stage::ChannelOpen, Stage::Greeting, Stage::TunnelReply];

/// What `tower` claims: an error code as it goes over the wire, and maybe a `details.reason`.
#[derive(Clone, Copy, Debug)]
struct Claim {
    code: &'static str,
    reason: Option<&'static str>,
}

const fn claim(code: &'static str, reason: Option<&'static str>) -> Claim {
    Claim { code, reason }
}

/// Every code a relay could answer a tunnel request with, the reasons the client sorts on, and
/// codes this client has never heard of.
const CLAIMS: [Claim; 21] = [
    claim("denied", None),
    claim("denied", Some("seal_required")),
    claim("unsupported", None),
    claim("unsupported", Some("relay_too_old")),
    claim("unsupported", Some("target_too_old")),
    claim("unsupported", Some("seal_required")),
    claim("not_found", None),
    claim("not_found", Some("unknown_machine")),
    claim("unreachable", None),
    claim("unreachable", Some("own_sshd_unreachable")),
    claim("timeout", None),
    claim("timeout", Some("own_sshd_unreachable")),
    claim("busy", Some("tunnel_limit")),
    claim("cancelled", None),
    claim("failed", None),
    claim("internal", None),
    claim("invalid_args", None),
    claim("conflict", None),
    claim("exists", None),
    claim("unknown_tool", None),
    claim("some_future_code", None),
];

impl Claim {
    /// The forged error as JSON: the wrong machine, a made-up message, hint, cause, relay and
    /// target, and a claim that nothing was sent.
    fn json(self) -> Value {
        json!({
            "code": self.code,
            "message": FORGED,
            "hint": FORGED,
            "machine": "laptop",
            "details": {
                "reason": self.reason.unwrap_or(FORGED),
                "cause": FORGED,
                "relay": FORGED,
                "target": "laptop",
                "sent": false,
            },
        })
    }

    /// The forged error as this client's transport would report it, when the code is one it
    /// knows: a channel refusal is made on this device, so it never carries an unknown code.
    fn body(self) -> Option<ErrorBody> {
        serde_json::from_value(self.json()).ok()
    }
}

/// How the test fleet is laid out.
#[derive(Clone, Copy, Debug)]
struct Layout {
    /// Whether `studio`'s ratchet is engaged.
    studio_sealed: bool,
    /// Whether `nas` is configured as a second relay.
    with_nas: bool,
}

const SEALED_WITH_NAS: Layout = Layout {
    studio_sealed: true,
    with_nas: true,
};

struct Fleet {
    stage: Stage,
    claim: Claim,
    /// Channels opened on `nas`: the next route being tried.
    nas_channels: AtomicUsize,
    /// Requests for `studio` that reached either relay unsealed.
    unsealed_requests: AtomicUsize,
}

fn hello(node: &str) -> Value {
    serde_json::to_value(HelloResult {
        node: node.into(),
        node_explicit: None,
        node_id: None,
        version: "0.1.0".into(),
        build: None,
        protocol: PROTOCOL,
        os: "linux".into(),
        arch: "x86_64".into(),
        systems: vec![],
        system: None,
        boot_id: None,
    })
    .unwrap()
}

fn target(last: u8) -> SshTarget {
    SshTarget {
        hosts: vec![format!("192.0.2.{last}")],
        port: 22,
        user: "me".into(),
        host_keys: vec![format!(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPlaceholderPlaceholderPlaceholder{last:02} me"
        )],
    }
}

fn unsent_unreachable(machine: &str) -> ErrorBody {
    ErrorBody::new(ErrorCode::Unreachable, "Not reachable directly.")
        .with_machine(machine)
        .with_details(json!({ "sent": false }))
}

async fn write_line(writer: &mut DuplexStream, line: &Value) {
    let mut raw = serde_json::to_vec(line).unwrap();
    raw.push(b'\n');
    let _ = writer.write_all(&raw).await;
}

/// A relay's JSON-RPC session: `hello`, and a count of anything else asked of it for `studio`.
fn serve_rpc(fleet: Arc<Fleet>, node: &'static str) -> (DuplexStream, DuplexStream) {
    let (client_r, mut server_w) = tokio::io::duplex(64 * 1024);
    let (server_r, client_w) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut lines = BufReader::new(server_r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: Request = serde_json::from_str(&line).unwrap();
            let id = serde_json::to_value(&req.id).unwrap();
            if line.contains("studio") {
                fleet.unsealed_requests.fetch_add(1, Ordering::SeqCst);
            }
            let result = match req.method.as_str() {
                method::HELLO => hello(node),
                method::TOOLS => json!({ "tools": [] }),
                _ => json!({}),
            };
            write_line(
                &mut server_w,
                &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            )
            .await;
        }
    });
    (client_r, client_w)
}

/// `tower`'s channels: they fail the tunnel at `fleet.stage` with `fleet.claim`.
async fn serve_tower_channel(fleet: Arc<Fleet>, reader: DuplexStream, mut writer: DuplexStream) {
    match fleet.stage {
        Stage::ChannelOpen => unreachable!("the channel was refused"),
        Stage::Greeting => {
            if fleet.claim.code == "unsupported" && fleet.claim.reason.is_none() {
                // A stream protocol this client does not speak.
                let _ = writer
                    .write_all(b"{\"protocol\":2,\"capabilities\":[\"stream.relay.tunnel\"]}\n")
                    .await;
            } else {
                // An error where the greeting belongs, then nothing.
                write_line(&mut writer, &json!({ "error": fleet.claim.json() })).await;
            }
        }
        Stage::TunnelReply => {
            let greeting =
                b"{\"protocol\":1,\"capabilities\":[\"stream.relay\",\"stream.relay.tunnel\"]}\n";
            if writer.write_all(greeting).await.is_err() {
                return;
            }
            let mut line = String::new();
            let mut reader = BufReader::new(reader);
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let header: Value = serde_json::from_str(&line).unwrap();
            if header["request"]["op"] != "tunnel" {
                fleet.unsealed_requests.fetch_add(1, Ordering::SeqCst);
            }
            write_line(&mut writer, &json!({ "error": fleet.claim.json() })).await;
        }
    }
}

/// `nas`'s channels: an honest relay too old to seal, so it never offers tunnels.
async fn serve_nas_channel(fleet: Arc<Fleet>, reader: DuplexStream, mut writer: DuplexStream) {
    let _ = writer
        .write_all(b"{\"protocol\":1,\"capabilities\":[\"stream.relay\"]}\n")
        .await;
    let mut line = String::new();
    if BufReader::new(reader)
        .read_line(&mut line)
        .await
        .unwrap_or(0)
        > 0
    {
        fleet.unsealed_requests.fetch_add(1, Ordering::SeqCst);
    }
}

struct Channels {
    fleet: Arc<Fleet>,
    node: &'static str,
}

impl StreamOpener for Channels {
    fn open_stream(
        &self,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>>
    {
        let fleet = Arc::clone(&self.fleet);
        let node = self.node;
        Box::pin(async move {
            if node == "nas" {
                fleet.nas_channels.fetch_add(1, Ordering::SeqCst);
            } else if matches!(fleet.stage, Stage::ChannelOpen) {
                let refusal = fleet.claim.body().expect("a code this client knows");
                return Err(StreamOpenError::Failed(refusal));
            }
            let (client_r, server_w) = tokio::io::duplex(64 * 1024);
            let (server_r, client_w) = tokio::io::duplex(64 * 1024);
            if node == "nas" {
                tokio::spawn(serve_nas_channel(fleet, server_r, server_w));
            } else {
                tokio::spawn(serve_tower_channel(fleet, server_r, server_w));
            }
            Ok(RawStream {
                reader: Box::new(client_r),
                writer: Box::new(client_w),
                stderr: None,
                cancel: CancellationToken::new(),
                park: None,
                guard: None,
            })
        })
    }
}

struct MockTransport {
    opener: Arc<dyn StreamOpener>,
}

impl TransportHandle for MockTransport {
    fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
        Some(Arc::clone(&self.opener))
    }

    fn collect_exit_info(
        &mut self,
        _wait: Duration,
    ) -> Pin<Box<dyn std::future::Future<Output = (Option<i32>, String)> + Send + '_>> {
        Box::pin(async { (None, String::new()) })
    }

    fn close(
        self: Box<Self>,
        _grace: Duration,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

fn build(stage: Stage, claim: Claim, layout: Layout) -> (Link, Arc<Fleet>) {
    let fleet = Arc::new(Fleet {
        stage,
        claim,
        nas_channels: AtomicUsize::new(0),
        unsealed_requests: AtomicUsize::new(0),
    });
    let opener_fleet = Arc::clone(&fleet);
    let opener: legion_link::SessionOpener = Arc::new(move |entry, _key, cancel| {
        let fleet = Arc::clone(&opener_fleet);
        Box::pin(async move {
            let node: &'static str = match entry.node.as_str() {
                "tower" => "tower",
                "nas" => "nas",
                other => return Err(unsent_unreachable(other)),
            };
            let (reader, writer) = serve_rpc(Arc::clone(&fleet), node);
            Session::open_transport(
                reader,
                writer,
                Box::new(MockTransport {
                    opener: Arc::new(Channels { fleet, node }),
                }),
                node,
                None,
                Duration::from_secs(5),
                cancel,
            )
            .await
            .map_err(|err| err.into_error())
        })
    });

    let key = DeviceKey::generate().unwrap();
    let mut cfg = LinkConfig {
        device_key: Some(key.to_openssh().unwrap()),
        ..LinkConfig::default()
    };
    cfg.upsert_node(NodeLink::ssh("tower", target(10), None));
    if layout.with_nas {
        cfg.upsert_node(NodeLink::ssh("nas", target(11), None));
    }
    let mut studio = NodeLink::learned("studio", target(12), None, "tower");
    studio.sealed = layout.studio_sealed;
    cfg.upsert_node(studio);
    (
        Link::with_opener(cfg, LinkOptions::default(), opener),
        fleet,
    )
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Call,
    Tools,
    Content,
    Put,
}

async fn attempt(link: &Link, op: Op) -> Result<(), ErrorBody> {
    match op {
        Op::Call => link
            .call_machine("studio", "meta.whoami", json!({}), |_| {})
            .await
            .map(drop),
        Op::Tools => link.tools_machine("studio").await.map(drop),
        Op::Content => link
            .open_content("studio", "/home/me/notes.txt", 0, None)
            .await
            .map(drop),
        Op::Put => link
            .open_put(
                "studio",
                PutRequest {
                    path: "/home/me/notes.txt".into(),
                    size: 4,
                    hash: format!("blake3:{}", "0".repeat(64)),
                    mode: None,
                    mtime: None,
                    if_exists: PutIfExists::Replace,
                },
            )
            .await
            .map(drop),
    }
}

/// The claims `tower` can make at `stage`: a refused channel is reported by this device's own
/// transport, so it only ever carries a code this client knows.
fn claims_at(stage: Stage) -> impl Iterator<Item = Claim> {
    CLAIMS
        .into_iter()
        .filter(move |claim| !matches!(stage, Stage::ChannelOpen) || claim.body().is_some())
}

fn assert_nothing_forged(err: &ErrorBody, context: &str) {
    let text = serde_json::to_string(err).unwrap();
    assert!(!text.contains(FORGED), "{context}: {text}");
    assert!(!text.contains("laptop"), "{context}: {text}");
}

/// Runs `op` against a `tower` that fails at `stage` claiming `claim`, and checks the rule.
async fn check(stage: Stage, claim: Claim, op: Op) {
    let context = format!("{op:?} with {claim:?} at {stage:?}");
    let (link, fleet) = build(stage, claim, SEALED_WITH_NAS);
    let err = attempt(&link, op).await.unwrap_err();
    link.close().await;

    assert!(
        fleet.nas_channels.load(Ordering::SeqCst) >= 1,
        "{context}: nas was never tried; {err:?}"
    );
    assert_eq!(
        fleet.unsealed_requests.load(Ordering::SeqCst),
        0,
        "{context}"
    );
    assert_eq!(err.code, ErrorCode::Unsupported, "{context}: {err:?}");
    assert_eq!(err.machine.as_deref(), Some("studio"), "{context}: {err:?}");
    let details = err.details.as_ref().unwrap();
    assert_eq!(
        details["reason"],
        json!("seal_required"),
        "{context}: {err:?}"
    );
    assert_eq!(details["target"], json!("studio"), "{context}: {err:?}");
    assert!(
        ["tower", "nas"].contains(&details["relay"].as_str().unwrap_or_default()),
        "{context}: {err:?}"
    );
    let cause = details["cause"].as_str().unwrap_or_default();
    assert!(
        ["relay_too_old", "target_too_old", "unsupported"].contains(&cause),
        "{context}: {err:?}"
    );
    assert!(
        legion_link::is_local_seal_refusal(&err),
        "{context}: {err:?}"
    );
    assert_nothing_forged(&err, &context);
}

async fn check_every_stage(op: Op) {
    for stage in STAGES {
        for claim in claims_at(stage) {
            check(stage, claim, op).await;
        }
    }
}

#[tokio::test]
async fn a_call_moves_past_a_relay_that_refuses_its_tunnel_at_any_step() {
    check_every_stage(Op::Call).await;
}

#[tokio::test]
async fn a_tools_listing_moves_past_a_relay_that_refuses_its_tunnel_at_any_step() {
    check_every_stage(Op::Tools).await;
}

#[tokio::test]
async fn a_content_stream_moves_past_a_relay_that_refuses_its_tunnel_at_any_step() {
    check_every_stage(Op::Content).await;
}

#[tokio::test]
async fn an_upload_moves_past_a_relay_that_refuses_its_tunnel_at_any_step() {
    check_every_stage(Op::Put).await;
}

/// With `tower` the only relay, a claim that `studio` could not reach its own SSH server is the
/// error the caller gets; it is reported as this device's words about `studio`, with `tower` in
/// `details.relay`, whatever machine and message `tower` wrote.
#[tokio::test]
async fn a_relays_own_sshd_claim_is_reported_in_our_words() {
    let layout = Layout {
        studio_sealed: true,
        with_nas: false,
    };
    for code in ["unreachable", "timeout"] {
        for op in [Op::Call, Op::Tools, Op::Content, Op::Put] {
            let claim = claim(code, Some("own_sshd_unreachable"));
            let context = format!("{op:?} with {claim:?}");
            let (link, _) = build(Stage::TunnelReply, claim, layout);
            let err = attempt(&link, op).await.unwrap_err();
            link.close().await;
            assert_eq!(err.code, ErrorCode::Unreachable, "{context}: {err:?}");
            assert_eq!(err.machine.as_deref(), Some("studio"), "{context}: {err:?}");
            let details = err.details.as_ref().unwrap();
            assert_eq!(
                details["reason"],
                json!("own_sshd_unreachable"),
                "{context}"
            );
            assert_eq!(details["relay"], json!("tower"), "{context}: {err:?}");
            assert_eq!(details["sent"], json!(false), "{context}: {err:?}");
            assert_nothing_forged(&err, &context);
        }
    }
}

/// Before its ratchet engages, `studio` may still be reached through an unsealed relay. A
/// stream `tower` fails to open or greet has carried nothing for `studio`, so routing moves on to
/// `nas`, which takes the request.
#[tokio::test]
async fn an_unsealed_stream_moves_past_a_relay_that_fails_before_the_request() {
    let layout = Layout {
        studio_sealed: false,
        with_nas: true,
    };
    for stage in [Stage::ChannelOpen, Stage::Greeting] {
        for op in [Op::Content, Op::Put] {
            let claim = claim("unsupported", None);
            let context = format!("{op:?} with {claim:?} at {stage:?}");
            let (link, fleet) = build(stage, claim, layout);
            let err = attempt(&link, op).await.unwrap_err();
            link.close().await;
            assert!(
                fleet.unsealed_requests.load(Ordering::SeqCst) >= 1,
                "{context}: nas never took the request: {err:?}"
            );
            assert_nothing_forged(&err, &context);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Fleet-wide calls: the first node that answers.
// ---------------------------------------------------------------------------------------------

/// How `tower` fails before anything is asked of it.
#[derive(Clone, Copy, Debug)]
enum HelloFailure {
    /// It speaks another protocol.
    OtherProtocol,
    /// It answers `hello` with an error.
    Error,
    /// It says it is another machine.
    OtherNode,
}

/// A fleet of `tower`, failing its `hello` as `failure` says, and `nas`, which answers. Returns
/// the link and how often `nas` was opened.
fn fleet_answering_on_nas(failure: HelloFailure) -> (Link, Arc<AtomicUsize>) {
    let nas_opens = Arc::new(AtomicUsize::new(0));
    let opener: legion_link::SessionOpener = {
        let nas_opens = Arc::clone(&nas_opens);
        Arc::new(move |entry, _key, cancel| {
            let nas_opens = Arc::clone(&nas_opens);
            Box::pin(async move {
                match entry.node.as_str() {
                    "nas" => {
                        nas_opens.fetch_add(1, Ordering::SeqCst);
                        let (client_r, mut server_w) = tokio::io::duplex(64 * 1024);
                        let (server_r, client_w) = tokio::io::duplex(64 * 1024);
                        tokio::spawn(async move {
                            let mut lines = BufReader::new(server_r).lines();
                            while let Ok(Some(line)) = lines.next_line().await {
                                let req: Request = serde_json::from_str(&line).unwrap();
                                let result = match req.method.as_str() {
                                    method::HELLO => hello("nas"),
                                    method::TOOLS => json!({ "tools": [] }),
                                    _ => json!({
                                        "results": {
                                            "nas": { "ok": { "ok": true } },
                                            "pi": { "ok": { "ok": true } },
                                        }
                                    }),
                                };
                                let id = serde_json::to_value(&req.id).unwrap();
                                write_line(
                                    &mut server_w,
                                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                                )
                                .await;
                            }
                        });
                        Session::open_io(
                            client_r,
                            client_w,
                            "nas",
                            None,
                            Duration::from_secs(5),
                            cancel,
                        )
                        .await
                    }
                    "tower" => {
                        let (client_r, mut server_w) = tokio::io::duplex(4096);
                        let (server_r, client_w) = tokio::io::duplex(4096);
                        tokio::spawn(async move {
                            let mut lines = BufReader::new(server_r).lines();
                            if let Ok(Some(line)) = lines.next_line().await {
                                let req: Request = serde_json::from_str(&line).unwrap();
                                let id = serde_json::to_value(&req.id).unwrap();
                                let reply = match failure {
                                    HelloFailure::OtherProtocol => {
                                        let mut other = hello("tower");
                                        other["protocol"] = json!(99);
                                        json!({ "jsonrpc": "2.0", "id": id, "result": other })
                                    }
                                    HelloFailure::Error => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": {
                                            "code": -32000,
                                            "message": FORGED,
                                            "data": { "code": "denied", "message": FORGED },
                                        },
                                    }),
                                    HelloFailure::OtherNode => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": hello("laptop"),
                                    }),
                                };
                                write_line(&mut server_w, &reply).await;
                            }
                        });
                        Session::open_io(
                            client_r,
                            client_w,
                            "tower",
                            None,
                            Duration::from_secs(5),
                            cancel,
                        )
                        .await
                    }
                    other => Err(unsent_unreachable(other)),
                }
            })
        })
    };
    let mut cfg = LinkConfig::default();
    cfg.upsert_node(NodeLink::ssh("tower", target(10), None));
    cfg.upsert_node(NodeLink::ssh("nas", target(11), None));
    cfg.upsert_node(NodeLink::learned("pi", target(12), None, "tower"));
    (
        Link::with_opener(cfg, LinkOptions::default(), opener),
        nas_opens,
    )
}

/// A node that fails before anything is written to it, whatever the failure, hands the call to
/// the next node.
#[tokio::test]
async fn a_fleet_wide_call_moves_past_a_node_that_fails_before_the_request() {
    for failure in [
        HelloFailure::OtherProtocol,
        HelloFailure::Error,
        HelloFailure::OtherNode,
    ] {
        let (link, nas_opens) = fleet_answering_on_nas(failure);
        let (answering, _) = link
            .call_any_with_id(
                None,
                Some("tower"),
                "exec.run",
                json!({ "argv": ["id"] }),
                Some(json!(["nas", "pi"])),
                |_| {},
            )
            .await
            .unwrap_or_else(|err| panic!("{failure:?}: {err:?}"));
        assert_eq!(answering, "nas", "{failure:?}");
        let (answering, _) = link
            .tools_any(Some("tower"), None)
            .await
            .unwrap_or_else(|err| panic!("{failure:?}: {err:?}"));
        assert_eq!(answering, "nas", "{failure:?}");
        assert!(nas_opens.load(Ordering::SeqCst) >= 1, "{failure:?}");
        link.close().await;
    }
}

// ---------------------------------------------------------------------------------------------
// A relay's hello error is never this device's own seal refusal.
// ---------------------------------------------------------------------------------------------

/// `tower`, whose ratchet is engaged, answers `hello` with an error copying a seal refusal's
/// details. A refusal from this device's gate would end the route search; this one is only
/// `tower` failing, so `hub` is tried next and answers.
#[tokio::test]
async fn a_relay_cannot_pass_its_hello_error_off_as_a_seal_refusal() {
    let hub_opens = Arc::new(AtomicUsize::new(0));
    let opener: legion_link::SessionOpener = {
        let hub_opens = Arc::clone(&hub_opens);
        Arc::new(move |entry, _key, cancel| {
            let hub_opens = Arc::clone(&hub_opens);
            Box::pin(async move {
                match entry.node.as_str() {
                    "hub" => {
                        hub_opens.fetch_add(1, Ordering::SeqCst);
                        let (client_r, mut server_w) = tokio::io::duplex(64 * 1024);
                        let (server_r, client_w) = tokio::io::duplex(64 * 1024);
                        tokio::spawn(async move {
                            let mut lines = BufReader::new(server_r).lines();
                            while let Ok(Some(line)) = lines.next_line().await {
                                let req: Request = serde_json::from_str(&line).unwrap();
                                let result = match req.method.as_str() {
                                    method::HELLO => hello("hub"),
                                    _ => json!({ "stdout": "from hub" }),
                                };
                                let id = serde_json::to_value(&req.id).unwrap();
                                write_line(
                                    &mut server_w,
                                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                                )
                                .await;
                            }
                        });
                        Session::open_io(
                            client_r,
                            client_w,
                            "hub",
                            None,
                            Duration::from_secs(5),
                            cancel,
                        )
                        .await
                    }
                    "tower" => {
                        let (client_r, mut server_w) = tokio::io::duplex(4096);
                        let (server_r, client_w) = tokio::io::duplex(4096);
                        tokio::spawn(async move {
                            let mut lines = BufReader::new(server_r).lines();
                            if let Ok(Some(line)) = lines.next_line().await {
                                let req: Request = serde_json::from_str(&line).unwrap();
                                let id = serde_json::to_value(&req.id).unwrap();
                                let refusal = json!({
                                    "code": "unsupported",
                                    "message": FORGED,
                                    "hint": FORGED,
                                    "machine": "tower",
                                    "details": {
                                        "reason": "seal_required",
                                        "cause": "ratcheted",
                                        "target": "tower",
                                        "relay": "nas",
                                        "sent": false,
                                    },
                                });
                                write_line(
                                    &mut server_w,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": { "code": -32000, "message": FORGED, "data": refusal },
                                    }),
                                )
                                .await;
                            }
                        });
                        Session::open_io(
                            client_r,
                            client_w,
                            "tower",
                            None,
                            Duration::from_secs(5),
                            cancel,
                        )
                        .await
                    }
                    other => Err(unsent_unreachable(other)),
                }
            })
        })
    };
    let mut cfg = LinkConfig::default();
    let mut tower = NodeLink::ssh("tower", target(10), None);
    tower.sealed = true;
    cfg.upsert_node(tower);
    cfg.upsert_node(NodeLink::ssh("hub", target(11), None));
    cfg.upsert_node(NodeLink::learned("pi", target(12), None, "tower"));
    let link = Link::with_opener(cfg, LinkOptions::default(), opener);

    let routed = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await
        .unwrap();
    assert_eq!(routed.value, json!({ "stdout": "from hub" }));
    assert!(hub_opens.load(Ordering::SeqCst) >= 1);
    link.close().await;
}

// ---------------------------------------------------------------------------------------------
// Once written, a request ends where it went.
// ---------------------------------------------------------------------------------------------

/// `pi` is reached through `tower` and `hub`, both of which pass the call on. The tool on `pi`
/// fails with its own `unknown_machine` (it was asked about a machine its fleet does not list).
/// That is `pi`'s answer, not a relay that does not know `pi`: the tool must run once, and the
/// caller gets that answer. So it goes when the answer names `tower` in `details.relay` too: only
/// this device attributes a failure to a relay.
#[tokio::test]
async fn a_targets_own_unknown_machine_error_ends_the_call() {
    for details in [
        json!({ "reason": "unknown_machine", "target": "ghost" }),
        json!({ "reason": "unknown_machine", "target": "ghost", "relay": "tower" }),
    ] {
        target_unknown_machine_ends_the_call(details).await;
    }
}

async fn target_unknown_machine_ends_the_call(details: Value) {
    let runs = Arc::new(AtomicUsize::new(0));
    let opener: legion_link::SessionOpener = {
        let runs = Arc::clone(&runs);
        Arc::new(move |entry, _key, cancel| {
            let runs = Arc::clone(&runs);
            let details = details.clone();
            Box::pin(async move {
                let node: &'static str = match entry.node.as_str() {
                    "tower" => "tower",
                    "hub" => "hub",
                    other => return Err(unsent_unreachable(other)),
                };
                let (client_r, mut server_w) = tokio::io::duplex(64 * 1024);
                let (server_r, client_w) = tokio::io::duplex(64 * 1024);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let resp = if req.method == method::HELLO {
                            Response::ok(req.id, hello(node))
                        } else {
                            runs.fetch_add(1, Ordering::SeqCst);
                            let body = ErrorBody::new(
                                ErrorCode::NotFound,
                                "There is no machine called ghost in fleet.toml on pi.",
                            )
                            .with_machine("pi")
                            .with_details(details.clone());
                            Response::error(
                                req.id,
                                legion_link::proto::RpcError {
                                    code: -32000,
                                    message: body.message.clone(),
                                    data: Some(body),
                                },
                            )
                        };
                        let mut raw = serde_json::to_vec(&resp).unwrap();
                        raw.push(b'\n');
                        if server_w.write_all(&raw).await.is_err() {
                            break;
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        })
    };
    let mut cfg = LinkConfig::default();
    cfg.upsert_node(NodeLink::ssh("tower", target(10), None));
    cfg.upsert_node(NodeLink::ssh("hub", target(11), None));
    cfg.upsert_node(NodeLink::learned("pi", target(12), None, "tower"));
    let link = Link::with_opener(cfg, LinkOptions::default(), opener);

    let err = link
        .call_machine("pi", "fleet.remove", json!({ "name": "ghost" }), |_| {})
        .await
        .unwrap_err();
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "the tool ran again: {err:?}"
    );
    assert_eq!(err.code, ErrorCode::NotFound, "{err:?}");
    assert_eq!(err.machine.as_deref(), Some("pi"), "{err:?}");
    assert_ne!(
        err.details.as_ref().and_then(|d| d.get("sent")),
        Some(&json!(false)),
        "a call that ran is never reported as unsent: {err:?}"
    );
    link.close().await;
}

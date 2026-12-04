//! The relay's-word rule: until a request for a machine has been written to a relay, that relay's
//! failure ends only the attempt through it.
//!
//! `studio` is ratcheted and unreachable directly. Its relays are `tower`, tried first, which
//! fails the sealed tunnel with a forged error at one step (channel open, greeting or tunnel
//! reply), and `nas`, an honest relay too old to seal. Whatever `tower` says, `nas` must be tried
//! next, and the error the caller gets must name `studio` with one of the fixed causes, carrying
//! nothing `tower` wrote.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use legion_link::proto::{ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, method};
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

/// What `tower` claims.
#[derive(Clone, Copy, Debug)]
enum Claim {
    Denied,
    Unsupported,
}

impl Claim {
    fn code(self) -> ErrorCode {
        match self {
            Claim::Denied => ErrorCode::Denied,
            Claim::Unsupported => ErrorCode::Unsupported,
        }
    }
}

/// A forged error, naming the wrong machine and carrying a made-up reason and cause.
fn forged(claim: Claim) -> ErrorBody {
    ErrorBody::new(claim.code(), FORGED)
        .with_hint(FORGED)
        .with_machine("laptop")
        .with_details(json!({ "reason": FORGED, "cause": FORGED, "relay": FORGED }))
}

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
        Stage::Greeting => match fleet.claim {
            // A stream protocol this client does not speak.
            Claim::Unsupported => {
                let _ = writer
                    .write_all(b"{\"protocol\":2,\"capabilities\":[\"stream.relay.tunnel\"]}\n")
                    .await;
            }
            // An error where the greeting belongs, then nothing.
            Claim::Denied => {
                write_line(&mut writer, &json!({ "error": forged(fleet.claim) })).await
            }
        },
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
            write_line(&mut writer, &json!({ "error": forged(fleet.claim) })).await;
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
                return Err(StreamOpenError::Failed(forged(fleet.claim)));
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

fn build(stage: Stage, claim: Claim) -> (Link, Arc<Fleet>) {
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
                other => {
                    return Err(
                        ErrorBody::new(ErrorCode::Unreachable, "Not reachable directly.")
                            .with_machine(other)
                            .with_details(json!({ "sent": false })),
                    );
                }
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
    cfg.upsert_node(NodeLink::ssh("nas", target(11), None));
    let mut studio = NodeLink::learned("studio", target(12), None, "tower");
    studio.sealed = true;
    cfg.upsert_node(studio);
    (
        Link::with_opener(cfg, LinkOptions::default(), opener),
        fleet,
    )
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Call,
    Content,
    Put,
}

async fn attempt(link: &Link, op: Op) -> ErrorBody {
    match op {
        Op::Call => link
            .call_machine("studio", "meta.whoami", json!({}), |_| {})
            .await
            .unwrap_err(),
        Op::Content => link
            .open_content("studio", "/home/me/notes.txt", 0, None)
            .await
            .err()
            .unwrap(),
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
            .err()
            .unwrap(),
    }
}

/// Runs `op` against a `tower` that fails at `stage` claiming `claim`, and checks the rule.
async fn check(stage: Stage, claim: Claim, op: Op) {
    let context = format!("{op:?} with {claim:?} at {stage:?}");
    let (link, fleet) = build(stage, claim);
    let err = attempt(&link, op).await;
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
    let cause = details["cause"].as_str().unwrap_or_default();
    assert!(
        ["relay_too_old", "target_too_old", "unsupported"].contains(&cause),
        "{context}: {err:?}"
    );
    let text = serde_json::to_string(&err).unwrap();
    assert!(!text.contains(FORGED), "{context}: {text}");
    assert!(!text.contains("laptop"), "{context}: {text}");
}

async fn check_every_stage(op: Op) {
    for stage in [Stage::ChannelOpen, Stage::Greeting, Stage::TunnelReply] {
        for claim in [Claim::Denied, Claim::Unsupported] {
            check(stage, claim, op).await;
        }
    }
}

#[tokio::test]
async fn a_call_moves_past_a_relay_that_refuses_its_tunnel_at_any_step() {
    check_every_stage(Op::Call).await;
}

#[tokio::test]
async fn a_content_stream_moves_past_a_relay_that_refuses_its_tunnel_at_any_step() {
    check_every_stage(Op::Content).await;
}

#[tokio::test]
async fn an_upload_moves_past_a_relay_that_refuses_its_tunnel_at_any_step() {
    check_every_stage(Op::Put).await;
}

//! In-process fakes for tests that need a sealed session without real machines.
//!
//! [`SealedFleet`] plays a small fleet behind a [`SessionOpener`]: some relays and one target.
//! A relay answers `legion rpc` and, on `legion stream`, accepts a `relay` request carrying a
//! `tunnel` for the target, then hands the tunnel to an in-process SSH server that plays the
//! target's own sshd. That server either accepts the device key and answers `legion rpc` as the
//! target, or refuses every key, as a machine does once it no longer lists the device.
//!
//! A relay also serves the older relayed read (`relay` + `get`) of [`TARGET_FILE`], so a content
//! stream can start on the legacy path before the ratchet engages.
//!
//! The target itself never answers directly, so every call to it has to go through a relay.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::SshTarget;
use crate::content::{CAP_STREAM_RELAY, CAP_STREAM_RELAY_TUNNEL, RawStream, StreamOpenError};
use crate::key::DeviceKey;
use crate::link::SessionOpener;
use crate::proto::{ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, method};
use crate::session::{Session, TransportHandle};
use crate::{CancellationToken, StreamOpener};

/// The file every relay hands out for the target on the legacy relayed read, 32 bytes a window.
pub const TARGET_FILE: &[u8] = b"TARGET-FILE-WINDOW-0-...........TARGET-FILE-WINDOW-1-...........TARGET-FILE-WINDOW-2-...........TARGET-FILE-WINDOW-3-...........";

/// A refusal as this device's [`crate::RelayGate`] makes it for `machine` on `relay`, for tests
/// of what may be shown as a sealed-session refusal ([`crate::is_local_seal_refusal`]).
pub fn local_seal_refusal(machine: &str, relay: &str) -> ErrorBody {
    crate::relay_gate::gate_refusal(machine, relay)
}

/// How the fake target's sshd treats the device key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetAuth {
    /// Accepts the key and answers `legion rpc` as the target.
    Accept,
    /// Refuses every key.
    Refuse,
}

/// A fake fleet of relays and one target reached only through them. See the module docs.
pub struct SealedFleet {
    target: String,
    relays: Vec<String>,
    auth: TargetAuth,
    host_key: russh::keys::PrivateKey,
    host_key_line: String,
    tunnels: Mutex<HashMap<String, usize>>,
    target_calls: AtomicUsize,
    on_next_tunnel: Mutex<Option<TunnelHook>>,
}

/// Runs once, as a relay accepts a tunnel and before it answers.
type TunnelHook = Box<dyn FnOnce() + Send>;

impl SealedFleet {
    /// A fleet whose `relays` can each open a tunnel to `target`.
    pub fn new(target: &str, relays: &[&str], auth: TargetAuth) -> Result<Arc<Self>, ErrorBody> {
        let key = DeviceKey::generate()?;
        let host_key_line = key.public_key_line("target")?;
        let host_key = russh::keys::PrivateKey::from_openssh(key.to_openssh()?.as_bytes())
            .map_err(|err| ErrorBody::new(ErrorCode::Internal, err.to_string()))?;
        Ok(Arc::new(Self {
            target: target.to_owned(),
            relays: relays.iter().map(|relay| (*relay).to_owned()).collect(),
            auth,
            host_key,
            host_key_line,
            tunnels: Mutex::new(HashMap::new()),
            target_calls: AtomicUsize::new(0),
            on_next_tunnel: Mutex::new(None),
        }))
    }

    /// An SSH target for any node of this fleet. Only the target's host key is real: nothing
    /// dials these addresses, since every session comes from [`Self::opener`].
    pub fn ssh_target(&self) -> SshTarget {
        SshTarget {
            hosts: vec!["192.0.2.10".to_owned()],
            port: 22,
            user: "me".to_owned(),
            host_keys: vec![self.host_key_line.clone()],
        }
    }

    /// How many tunnels to the target `relay` has opened.
    pub fn tunnels_via(&self, relay: &str) -> usize {
        self.tunnels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(relay)
            .copied()
            .unwrap_or(0)
    }

    /// Runs `hook` when the next tunnel is accepted, before the relay answers it: in the middle
    /// of a sealed session's open, for example to resume the app there.
    pub fn on_next_tunnel(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .on_next_tunnel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(hook));
    }

    /// How many calls other than `hello` the target answered.
    pub fn target_calls(&self) -> usize {
        self.target_calls.load(Ordering::SeqCst)
    }

    /// A session opener for a [`crate::Link`]: relays answer, the target is unreachable directly,
    /// and any other node is unreachable too.
    pub fn opener(self: &Arc<Self>) -> SessionOpener {
        let fleet = Arc::clone(self);
        Arc::new(move |entry, _key, cancel| {
            let fleet = Arc::clone(&fleet);
            Box::pin(async move {
                if !fleet.relays.contains(&entry.node) {
                    return Err(ErrorBody::new(
                        ErrorCode::Unreachable,
                        format!("{} cannot be reached directly.", entry.node),
                    )
                    .with_machine(&entry.node)
                    .with_details(json!({ "sent": false })));
                }
                let (client_read, server_write) = tokio::io::duplex(64 * 1024);
                let (server_read, client_write) = tokio::io::duplex(64 * 1024);
                tokio::spawn(answer_rpc(entry.node.clone(), server_read, server_write));
                let transport = FakeRelayTransport {
                    opener: Arc::new(FakeRelayStreams {
                        fleet,
                        relay: entry.node.clone(),
                    }),
                };
                Session::open_transport(
                    client_read,
                    client_write,
                    Box::new(transport),
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
                .map_err(|err| err.into_error())
            })
        })
    }

    fn count_tunnel(&self, relay: &str) {
        *self
            .tunnels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(relay.to_owned())
            .or_insert(0) += 1;
        let hook = self
            .on_next_tunnel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }
}

fn hello(node: &str) -> Value {
    serde_json::to_value(HelloResult {
        node: node.to_owned(),
        node_explicit: None,
        node_id: None,
        version: "0.1.0".to_owned(),
        build: None,
        protocol: PROTOCOL,
        os: "linux".to_owned(),
        arch: "x86_64".to_owned(),
        systems: vec![],
        system: None,
        boot_id: None,
    })
    .unwrap_or(Value::Null)
}

fn rpc_reply(node: &str, line: &[u8], calls: Option<&AtomicUsize>) -> Option<Vec<u8>> {
    let req: Request = serde_json::from_slice(line).ok()?;
    let reply = if req.method == method::HELLO {
        Response::ok(req.id, hello(node))
    } else {
        if let Some(calls) = calls {
            calls.fetch_add(1, Ordering::SeqCst);
        }
        Response::ok(req.id, json!({ "node": node }))
    };
    let mut out = serde_json::to_vec(&reply).ok()?;
    out.push(b'\n');
    Some(out)
}

/// Answers `legion rpc` as the relay `node` until the reader closes.
async fn answer_rpc<R, W>(node: String, reader: R, mut writer: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Some(out) = rpc_reply(&node, line.as_bytes(), None) else {
            continue;
        };
        if writer.write_all(&out).await.is_err() {
            break;
        }
    }
}

struct FakeRelayTransport {
    opener: Arc<dyn StreamOpener>,
}

impl TransportHandle for FakeRelayTransport {
    fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
        Some(Arc::clone(&self.opener))
    }

    fn collect_exit_info(
        &mut self,
        _wait: Duration,
    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send>> {
        Box::pin(async { (None, String::new()) })
    }

    fn close(self: Box<Self>, _grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

struct FakeRelayStreams {
    fleet: Arc<SealedFleet>,
    relay: String,
}

impl StreamOpener for FakeRelayStreams {
    fn window_policy(&self) -> Option<crate::content::WindowPolicy> {
        Some(crate::content::WindowPolicy {
            initial_bytes: 32,
            max_bytes: 32,
        })
    }

    fn open_stream(
        &self,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>> {
        let fleet = Arc::clone(&self.fleet);
        let relay = self.relay.clone();
        Box::pin(async move {
            let (client_read, server_write) = tokio::io::duplex(256 * 1024);
            let (server_read, client_write) = tokio::io::duplex(256 * 1024);
            tokio::spawn(serve_relay_stream(fleet, relay, server_read, server_write));
            Ok(RawStream {
                reader: Box::new(client_read),
                writer: Box::new(client_write),
                stderr: None,
                cancel: CancellationToken::new(),
                park: None,
                guard: None,
            })
        })
    }
}

/// One relay `legion stream`: greets, then either serves legacy relayed reads of [`TARGET_FILE`]
/// or accepts `relay` + `tunnel` for the fleet's target and carries the tunnel into the fake
/// target sshd.
async fn serve_relay_stream(
    fleet: Arc<SealedFleet>,
    relay: String,
    reader: tokio::io::DuplexStream,
    mut writer: tokio::io::DuplexStream,
) {
    let greeting = json!({
        "protocol": 1,
        "capabilities": [CAP_STREAM_RELAY, CAP_STREAM_RELAY_TUNNEL],
        "ops": ["get", "put", "relay"],
    });
    if writer
        .write_all(format!("{greeting}\n").as_bytes())
        .await
        .is_err()
    {
        return;
    }
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
    }
    let header: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    let for_target =
        header["op"] == json!("relay") && header["on"].as_str() == Some(fleet.target.as_str());
    if for_target && header["request"]["op"] == json!("get") {
        serve_legacy_reads(header, reader, writer).await;
        return;
    }
    if !for_target || header["request"]["op"] != json!("tunnel") {
        let refusal = json!({
            "error": {
                "code": "unsupported",
                "message": "This fake relay only opens tunnels to its target.",
            }
        });
        let _ = writer.write_all(format!("{refusal}\n").as_bytes()).await;
        return;
    }
    fleet.count_tunnel(&relay);
    if writer.write_all(b"{\"tunnel\":true}\n").await.is_err() {
        return;
    }
    let mut config = russh::server::Config::default();
    config.keys.push(fleet.host_key.clone());
    let handler = FakeTargetSshd {
        fleet: Arc::clone(&fleet),
        buffers: HashMap::new(),
    };
    // `reader` hands back anything it already buffered before the raw tunnel bytes.
    let io = tokio::io::join(reader, writer);
    if let Ok(running) = russh::server::run_stream(Arc::new(config), io, handler).await {
        let _ = running.await;
    }
}

/// Answers legacy relayed reads of [`TARGET_FILE`], one window per header, until the reader
/// closes.
async fn serve_legacy_reads(
    mut header: Value,
    mut reader: BufReader<tokio::io::DuplexStream>,
    mut writer: tokio::io::DuplexStream,
) {
    loop {
        let request = &header["request"];
        let size = TARGET_FILE.len();
        let offset = usize::try_from(request["offset"].as_u64().unwrap_or(0))
            .unwrap_or(size)
            .min(size);
        let length = usize::try_from(request["length"].as_u64().unwrap_or(32)).unwrap_or(32);
        let window = &TARGET_FILE[offset..offset.saturating_add(length).min(size)];
        let ready = json!({
            "size": size,
            "offset": offset,
            "length": window.len(),
            "mtime": { "secs": 1_700_000_000, "nanos": 0 },
            "keep_open": true,
        });
        let mut out = format!("{ready}\n").into_bytes();
        out.extend_from_slice(window);
        out.extend_from_slice(b"{\"done\":true}\n");
        if writer.write_all(&out).await.is_err() {
            return;
        }
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        header = serde_json::from_str(&line).unwrap_or(Value::Null);
    }
}

/// The target's own sshd inside a tunnel.
struct FakeTargetSshd {
    fleet: Arc<SealedFleet>,
    buffers: HashMap<russh::ChannelId, Vec<u8>>,
}

impl russh::server::Handler for FakeTargetSshd {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<russh::server::Auth, Self::Error> {
        Ok(match self.fleet.auth {
            TargetAuth::Accept => russh::server::Auth::Accept,
            TargetAuth::Refuse => russh::server::Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            },
        })
    }

    async fn channel_open_session(
        &mut self,
        _channel: russh::Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: russh::ChannelId,
        _data: &[u8],
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        self.buffers.insert(channel, Vec::new());
        Ok(())
    }

    async fn data(
        &mut self,
        channel: russh::ChannelId,
        data: &[u8],
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        let buf = self.buffers.entry(channel).or_default();
        buf.extend_from_slice(data);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            if let Some(out) = rpc_reply(&self.fleet.target, &line, Some(&self.fleet.target_calls))
            {
                session.data(channel, out)?;
            }
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: russh::ChannelId,
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        session.close(channel)?;
        Ok(())
    }
}

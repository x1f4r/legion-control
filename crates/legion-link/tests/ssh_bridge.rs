//! The in-process SSH client's channel bridge against a scripted `russh` server on 127.0.0.1:
//! a peer that ignores the end of input still gets `SSH_MSG_CHANNEL_CLOSE`, so the channel and
//! the server's session slot are released.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use legion_link::proto::{HelloResult, PROTOCOL, Request, Response, method};
use legion_link::{DeviceKey, Link, LinkConfig, LinkOptions, NodeLink, SshTarget};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

/// A server that answers a stream request with 16 bytes and then ignores the client's end of
/// input.
struct ServerState {
    stream_eof: AtomicBool,
    stream_close: AtomicBool,
    calls: AtomicUsize,
}

struct Handler {
    state: Arc<ServerState>,
    commands: HashMap<russh::ChannelId, String>,
    buffers: HashMap<russh::ChannelId, Vec<u8>>,
    stream: Option<russh::ChannelId>,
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

impl russh::server::Handler for Handler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<russh::server::Auth, Self::Error> {
        Ok(russh::server::Auth::Accept)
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
        data: &[u8],
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        session.channel_success(channel)?;
        if command.contains("stream") {
            self.stream = Some(channel);
            let greeting = json!({
                "protocol": 1,
                "capabilities": ["stream.relay"],
                "ops": ["get", "put", "relay"],
            });
            session.data(channel, format!("{greeting}\n").into_bytes())?;
        }
        self.commands.insert(channel, command);
        Ok(())
    }

    async fn data(
        &mut self,
        channel: russh::ChannelId,
        data: &[u8],
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        let command = self.commands.get(&channel).cloned().unwrap_or_default();
        let buf = self.buffers.entry(channel).or_default();
        buf.extend_from_slice(data);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            if command.contains("rpc") {
                let Ok(req) = serde_json::from_slice::<Request>(&line) else {
                    continue;
                };
                let reply = if req.method == method::HELLO {
                    Response::ok(req.id, hello("relay"))
                } else {
                    self.state.calls.fetch_add(1, Ordering::SeqCst);
                    Response::ok(req.id, json!({ "answered": true }))
                };
                let mut out = serde_json::to_string(&reply).unwrap();
                out.push('\n');
                session.data(channel, out.into_bytes())?;
            } else if command.contains("stream") && Some(channel) == self.stream {
                let header: Value = serde_json::from_slice(&line).unwrap_or(Value::Null);
                let length = header["length"].as_u64().unwrap_or(256 * 1024);
                self.answer_stream(channel, length, session)?;
                break;
            }
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: russh::ChannelId,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        if self.stream == Some(channel) {
            self.state.stream_eof.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: russh::ChannelId,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        if self.stream == Some(channel) {
            self.state.stream_close.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

impl Handler {
    fn answer_stream(
        &self,
        channel: russh::ChannelId,
        length: u64,
        session: &mut russh::server::Session,
    ) -> Result<(), russh::Error> {
        let ready = |size: u64| {
            format!(
                "{}\n",
                json!({
                    "size": size,
                    "offset": 0,
                    "length": length.min(size),
                    "mtime": { "secs": 1_700_000_000, "nanos": 0 },
                    "keep_open": false,
                })
            )
            .into_bytes()
        };
        session.data(channel, ready(1024))?;
        session.data(channel, vec![b'X'; 16])?;
        Ok(())
    }
}

/// Starts a server for one connection on 127.0.0.1 and returns a [`Link`] whose node `relay`
/// reaches it.
async fn start() -> (Link, Arc<ServerState>, tokio::task::JoinHandle<()>) {
    let host_key = DeviceKey::generate().unwrap();
    let host_key_line = host_key.public_key_line("relay").unwrap();
    let mut config = russh::server::Config::default();
    config
        .keys
        .push(russh::keys::PrivateKey::from_openssh(host_key.to_openssh().unwrap()).unwrap());
    let config = Arc::new(config);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(ServerState {
        stream_eof: AtomicBool::new(false),
        stream_close: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
    });
    let server_state = Arc::clone(&state);
    let server = tokio::spawn(async move {
        if let Ok((tcp, _)) = listener.accept().await {
            let handler = Handler {
                state: server_state,
                commands: HashMap::new(),
                buffers: HashMap::new(),
                stream: None,
            };
            let _ = russh::server::run_stream(config, tcp, handler).await;
        }
    });

    let device_key = DeviceKey::generate().unwrap();
    let mut link_config = LinkConfig {
        device_key: Some(device_key.to_openssh().unwrap()),
        ..LinkConfig::default()
    };
    link_config.upsert_node(NodeLink::ssh(
        "relay",
        SshTarget {
            hosts: vec!["127.0.0.1".into()],
            port,
            user: "me".into(),
            host_keys: vec![host_key_line],
        },
        None,
    ));
    let link = Link::with_options(
        link_config,
        LinkOptions {
            allow_loopback_endpoints: true,
            ..LinkOptions::default()
        },
    );
    (link, state, server)
}

async fn wait_for(flag: &AtomicBool, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    flag.load(Ordering::SeqCst)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_ignores_end_of_input_still_gets_channel_close() {
    let (link, state, server) = start().await;
    let mut stream = link
        .open_content("relay", "~/small.bin", 0, None)
        .await
        .unwrap();
    let mut buf = [0u8; 16];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(buf, [b'X'; 16]);

    // Dropping the stream sends EOF; the server never answers with CHANNEL_CLOSE, so after its
    // 2 s grace the bridge must close the channel itself.
    drop(stream);
    assert!(wait_for(&state.stream_eof, Duration::from_secs(2)).await);
    assert!(
        wait_for(&state.stream_close, Duration::from_secs(6)).await,
        "the bridge never sent CHANNEL_CLOSE to a peer that ignored EOF"
    );

    link.close().await;
    server.abort();
}

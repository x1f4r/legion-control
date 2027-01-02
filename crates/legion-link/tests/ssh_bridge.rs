//! The in-process SSH client's channel bridge against a scripted `russh` server on 127.0.0.1:
//!
//! 1. A peer that floods 1-byte packets at a stream nobody reads: the receive queue's real memory
//!    stays close to the bytes it counts, and once the peer passes the channel's cap only that
//!    channel closes while the session keeps answering calls.
//! 2. A peer that ignores the end of input: the bridge still sends `SSH_MSG_CHANNEL_CLOSE`, so
//!    the channel and the server's session slot are released.
//! 3. A server that opens channels of its own: nobody here asked for one, so each is refused.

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
use tokio::sync::{Mutex, Notify};

/// The tests measure this process's memory, so they never run at the same time.
static SERIAL: Mutex<()> = Mutex::const_new(());

/// Cap on what one stream channel may hold unread (`SSH_STREAM_BUFFER_CAP` in `ssh.rs`).
const STREAM_CAP: usize = 2 * 4 * 1024 * 1024 + 256 * 1024;

#[derive(Clone, Copy)]
enum Mode {
    /// Answers a stream request, sends `small` 1-byte packets, waits for `go_on`, then sends
    /// 1 KiB packets until the client closes the channel or `limit` bytes have gone out.
    Flood { small: usize, limit: usize },
    /// Answers a stream request with 16 bytes and then ignores the client's end of input.
    IgnoreEof,
    /// Before it answers the first call, opens a channel of every kind to the client.
    OpensChannels,
}

struct ServerState {
    mode: Mode,
    small_sent: AtomicUsize,
    small_done: Notify,
    go_on: Notify,
    sent: AtomicUsize,
    stream_eof: AtomicBool,
    stream_close: AtomicBool,
    calls: AtomicUsize,
    /// The channels the server opened by itself, each with whether the client took it.
    opened: Mutex<Vec<(&'static str, bool)>>,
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
                    let first = self.state.calls.fetch_add(1, Ordering::SeqCst) == 0;
                    let reply = Response::ok(req.id, json!({ "answered": true }));
                    if first && matches!(self.state.mode, Mode::OpensChannels) {
                        let (handle, state) = (session.handle(), Arc::clone(&self.state));
                        tokio::spawn(async move {
                            open_every_kind(&handle, &state).await;
                            let line = format!("{}\n", serde_json::to_string(&reply).unwrap());
                            let _ = handle.data(channel, line.into_bytes()).await;
                        });
                        continue;
                    }
                    reply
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
        session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        if self.stream == Some(channel) {
            self.state.stream_eof.store(true, Ordering::SeqCst);
            if matches!(self.state.mode, Mode::Flood { .. }) {
                session.close(channel)?;
            }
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
        match self.state.mode {
            Mode::IgnoreEof | Mode::OpensChannels => {
                session.data(channel, ready(1024))?;
                session.data(channel, vec![b'X'; 16])?;
            }
            Mode::Flood { small, limit } => {
                session.data(channel, ready(1 << 40))?;
                let handle = session.handle();
                let state = Arc::clone(&self.state);
                tokio::spawn(async move {
                    for sent in 1..=small {
                        if handle.data(channel, vec![b'A']).await.is_err() {
                            break;
                        }
                        state.small_sent.store(sent, Ordering::SeqCst);
                        state.sent.store(sent, Ordering::SeqCst);
                    }
                    state.small_done.notify_one();
                    state.go_on.notified().await;
                    // `russh` accepts data for a channel the client has closed, so stop on EOF.
                    let chunk = vec![b'B'; 1024];
                    while state.sent.load(Ordering::SeqCst) < limit
                        && !state.stream_eof.load(Ordering::SeqCst)
                    {
                        if handle.data(channel, chunk.clone()).await.is_err() {
                            break;
                        }
                        state.sent.fetch_add(chunk.len(), Ordering::SeqCst);
                    }
                });
            }
        }
        Ok(())
    }
}

/// Opens one channel of every kind a server can, and notes which of them the client took.
async fn open_every_kind(handle: &russh::server::Handle, state: &ServerState) {
    let here = "127.0.0.1";
    let taken = [
        ("session", handle.channel_open_session().await.is_ok()),
        ("auth-agent", handle.channel_open_agent().await.is_ok()),
        ("x11", handle.channel_open_x11(here, 6000).await.is_ok()),
        ("direct-tcpip", {
            let opened = handle.channel_open_direct_tcpip(here, 22, here, 50000);
            opened.await.is_ok()
        }),
        ("direct-streamlocal", {
            let opened = handle.channel_open_direct_streamlocal("/run/legion.sock");
            opened.await.is_ok()
        }),
        ("forwarded-tcpip", {
            let opened = handle.channel_open_forwarded_tcpip(here, 22, here, 50000);
            opened.await.is_ok()
        }),
        ("forwarded-streamlocal", {
            let opened = handle.channel_open_forwarded_streamlocal("/run/legion.sock");
            opened.await.is_ok()
        }),
    ];
    state.opened.lock().await.extend(taken);
}

/// Starts a server for one connection on 127.0.0.1 and returns a [`Link`] whose node `relay`
/// reaches it.
async fn start(mode: Mode) -> (Link, Arc<ServerState>, tokio::task::JoinHandle<()>) {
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
        mode,
        small_sent: AtomicUsize::new(0),
        small_done: Notify::new(),
        go_on: Notify::new(),
        sent: AtomicUsize::new(0),
        stream_eof: AtomicBool::new(false),
        stream_close: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
        opened: Mutex::new(Vec::new()),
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

/// This process's resident memory in KiB (`None` where `/proc` is unavailable).
fn rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kib| kib.parse().ok())
}

/// Samples resident memory every 5 ms until `stop` is set and returns the highest value seen.
fn sample_peak_rss(stop: Arc<AtomicBool>) -> std::thread::JoinHandle<u64> {
    std::thread::spawn(move || {
        let mut peak = 0;
        while !stop.load(Ordering::SeqCst) {
            peak = peak.max(rss_kib().unwrap_or(0));
            std::thread::sleep(Duration::from_millis(5));
        }
        peak.max(rss_kib().unwrap_or(0))
    })
}

/// Waits until resident memory has not grown for 300 ms, or `limit` has passed.
async fn settle_rss(limit: Duration) -> u64 {
    let deadline = Instant::now() + limit;
    let mut last = rss_kib().unwrap_or(0);
    let mut steady_since = Instant::now();
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = rss_kib().unwrap_or(0);
        if now > last {
            last = now;
            steady_since = Instant::now();
        } else if steady_since.elapsed() >= Duration::from_millis(300) {
            break;
        }
    }
    last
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
async fn unread_small_packets_stay_within_the_cap_and_overflow_closes_only_that_channel() {
    let _serial = SERIAL.lock().await;
    // A quarter of a million 1-byte packets show whether each is held on its own: that took over
    // 25 MiB. The exact bound of the queue is checked beside it in `ssh.rs`. 1 KiB packets then
    // fill the rest of the cap in a second where 1-byte ones would take minutes.
    const SMALL: usize = 256 * 1024;
    let (link, state, server) = start(Mode::Flood {
        small: SMALL,
        limit: STREAM_CAP + 4 * 1024 * 1024,
    })
    .await;
    // Open the session first so only the stream's own memory is measured.
    link.call("relay", "meta.whoami", json!({}), None, |_| {})
        .await
        .unwrap();
    let before = settle_rss(Duration::from_secs(2)).await;
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = sample_peak_rss(Arc::clone(&stop));

    let stream = link
        .open_content("relay", "~/flood.bin", 0, None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(120), state.small_done.notified())
        .await
        .expect("the server sends its 1-byte packets within two minutes");
    assert_eq!(state.small_sent.load(Ordering::SeqCst), SMALL);
    let after_small = settle_rss(Duration::from_secs(5)).await;
    let small_growth = after_small.saturating_sub(before);
    let payload_kib = (SMALL / 1024) as u64;
    eprintln!(
        "{SMALL} unread 1-byte packets ({payload_kib} KiB): resident memory grew {small_growth} KiB"
    );
    let measured = rss_kib().is_some();
    if measured {
        // The counted bytes, two 64 KiB slabs, and room for allocator and runtime noise. Before
        // packets were copied into slabs, this grew by over 100 times the payload.
        assert!(
            small_growth <= 2 * payload_kib + 2 * 1024,
            "{SMALL} unread 1-byte packets ({payload_kib} KiB) grew resident memory by {small_growth} KiB"
        );
    }

    // Fill the rest of the cap and go past it while nothing reads the stream.
    state.go_on.notify_one();
    let closed = wait_for(&state.stream_eof, Duration::from_secs(60)).await;
    stop.store(true, Ordering::SeqCst);
    let peak = sampler.join().unwrap();
    let sent = state.sent.load(Ordering::SeqCst);
    assert!(
        closed,
        "the client never closed the stream channel after {sent} unread bytes (cap {STREAM_CAP})"
    );
    let cap_kib = (STREAM_CAP / 1024) as u64;
    let peak_growth = peak.saturating_sub(before);
    eprintln!(
        "closed after {sent} unread bytes: peak resident growth {peak_growth} KiB for a {cap_kib} KiB cap"
    );
    if measured {
        // The queue itself holds at most the cap plus two slabs; the rest is the server running
        // in this same process and the allocator.
        assert!(
            peak_growth <= 2 * cap_kib,
            "peak resident growth {peak_growth} KiB passed twice the {cap_kib} KiB cap"
        );
    }

    // Only that channel closed: the session still answers.
    let calls_before = state.calls.load(Ordering::SeqCst);
    let answer = link
        .call("relay", "meta.whoami", json!({}), None, |_| {})
        .await
        .unwrap();
    assert_eq!(answer, json!({ "answered": true }));
    assert_eq!(state.calls.load(Ordering::SeqCst), calls_before + 1);

    drop(stream);
    link.close().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_ignores_end_of_input_still_gets_channel_close() {
    let _serial = SERIAL.lock().await;
    let (link, state, server) = start(Mode::IgnoreEof).await;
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
    assert!(wait_for(&state.stream_eof, Duration::from_secs(60)).await);
    assert!(
        wait_for(&state.stream_close, Duration::from_secs(60)).await,
        "the bridge never sent CHANNEL_CLOSE to a peer that ignored EOF"
    );

    link.close().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_channel_that_the_server_opens_is_refused() {
    let _serial = SERIAL.lock().await;
    let (link, state, server) = start(Mode::OpensChannels).await;
    // The answer comes only after the client has said something about each of them.
    let first = link.call("relay", "meta.whoami", json!({}), None, |_| {});
    assert_eq!(first.await.unwrap(), json!({ "answered": true }));
    let opened = state.opened.lock().await.clone();
    assert_eq!(opened.len(), 7);
    assert!(opened.iter().all(|(_, taken)| !taken), "{opened:?}");

    // The session itself goes on.
    let second = link.call("relay", "meta.whoami", json!({}), None, |_| {});
    assert_eq!(second.await.unwrap(), json!({ "answered": true }));
    link.close().await;
    server.abort();
}

//! The send rule, swept step by step.
//!
//! Once a machine's ratchet has engaged, nothing new addressed to it may begin at an unsealed
//! relay (see `RelayGate` and `docs/legion/security.md`). The mock fleet here has `tower`, a relay
//! that cannot seal, and `pi`, reached through `tower` until its ratchet engages and over its own
//! route after. Every frame the client writes to `tower` is logged with whether `pi`'s ratchet had
//! engaged when its first byte was taken.
//!
//! Each operation runs once to count its pause points: every step `tower` takes and every
//! `poll_write` the client makes towards it. It then runs once per pause point, with `pi`'s
//! ratchet engaged at that point, so an await point added later is swept without a new test.
//! Wherever the ratchet lands:
//!
//! - no frame for `pi` other than a sealed tunnel begins at `tower` after it;
//! - `pi` runs a call at most once;
//! - the outcome is `tower`'s answer to a request written before it, `pi`'s own answer, or an
//!   error saying nothing was sent;
//! - content read and files uploaded are exact.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use legion_link::proto::{ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, method};
use legion_link::{
    CancellationToken, DeviceKey, Link, LinkConfig, LinkOptions, NodeLink, PutIfExists, PutRequest,
    RawStream, Route, Session, SshTarget, StreamOpenError, StreamOpener, TransportHandle,
};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
};

/// The file `pi` serves, through `tower` or itself: long enough that a parked stream has more
/// windows to reopen for.
const CONTENT: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ+/";
/// The bytes uploaded to `pi`.
const UPLOAD: &[u8] = b"data";
const PATH: &str = "/home/me/notes.bin";
const MTIME: &str = r#"{"secs":1700000000,"nanos":0}"#;
/// Every stream window is this long, so the file takes eight.
const WINDOW: u64 = 8;

// ---------------------------------------------------------------------------------------------
// The mock fleet
// ---------------------------------------------------------------------------------------------

/// How one run's fleet behaves.
#[derive(Clone, Copy, Default)]
struct Setup {
    /// `studio` is configured too, ratcheted from the start and never reachable, so fleet-wide
    /// calls are split from the start.
    studio: bool,
    /// `tower`'s windows say `keep_open`; otherwise content is read chunk by chunk.
    keep_open: bool,
    /// `tower` closes a content channel after its first window, so the stream must reopen.
    close_after_first_window: bool,
    /// The first request for `pi` written to `tower`'s session fails before its first byte, as on
    /// a session that has just died, so it is retried on a fresh session.
    break_first_write: bool,
}

/// One frame the client began writing to `tower`.
#[derive(Clone, Debug)]
struct WireFrame {
    /// The machines it is addressed to; `all` stands for every machine `tower` reaches.
    names: Vec<String>,
    /// What it is: an RPC method, `relay:<op>` for a relayed stream request, `window` for a later
    /// window on the same channel, `body` for upload bytes.
    kind: String,
    /// Whether `pi`'s ratchet had engaged when its first byte was taken.
    after_ratchet: bool,
}

impl WireFrame {
    fn reaches_pi(&self) -> bool {
        self.names.iter().any(|name| name == "pi" || name == "all")
    }

    fn is_tunnel(&self) -> bool {
        self.kind == "relay:tunnel"
    }
}

struct Fleet {
    setup: Setup,
    link: OnceLock<Link>,
    /// The pause point at which `pi`'s ratchet engages; `None` only counts the points.
    ratchet_at: Option<usize>,
    steps: AtomicUsize,
    ratcheted: AtomicBool,
    /// Writes paused until the ratchet has engaged.
    waiting: Mutex<Vec<Waker>>,
    wire: Mutex<Vec<WireFrame>>,
    /// Calls and tool listings `pi` ran, relayed or its own.
    pi_runs: AtomicUsize,
    /// The file uploaded to `pi`, once committed.
    pi_file: Mutex<Option<Vec<u8>>>,
    break_pending: AtomicBool,
}

impl Fleet {
    /// Counts one pause point; true at the one where `pi`'s ratchet engages.
    fn step(&self) -> bool {
        let step = self.steps.fetch_add(1, Ordering::SeqCst);
        self.ratchet_at == Some(step)
    }

    /// A pause point in a step a mock node takes.
    fn pause(&self) {
        if self.step() {
            self.engage();
        }
    }

    /// Engages `pi`'s ratchet, as a sealed session completed by another call would.
    fn engage(&self) {
        let link = self.link.get().unwrap();
        let mut entry = link.config().node("pi").unwrap().clone();
        entry.sealed = true;
        link.upsert_node(entry);
        self.ratcheted.store(true, Ordering::SeqCst);
        for waker in self.waiting.lock().unwrap().drain(..) {
            waker.wake();
        }
    }

    fn ratcheted(&self) -> bool {
        self.ratcheted.load(Ordering::SeqCst)
    }
}

/// The machines an `on` names: none, `all`, one, or a list.
fn names_in(on: Option<&Value>) -> Vec<String> {
    match on {
        Some(Value::String(name)) => vec![name.clone()],
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// The client's end of a pipe to `tower`. Every `poll_write` is a pause point, and every frame is
/// logged with whether `pi`'s ratchet had engaged when its first byte was taken.
struct Tap {
    inner: DuplexStream,
    fleet: Arc<Fleet>,
    /// A `legion stream` channel, not the JSON-RPC session.
    stream: bool,
    paused: bool,
    line: Vec<u8>,
    line_after: bool,
    /// The machines a stream channel's first header addressed; later frames on it go there too.
    channel: Option<Vec<String>>,
    /// The channel carries raw bytes from here on (an upload's body, a tunnel).
    raw: Option<&'static str>,
}

impl Tap {
    fn new(inner: DuplexStream, fleet: Arc<Fleet>, stream: bool) -> Self {
        Self {
            inner,
            fleet,
            stream,
            paused: false,
            line: Vec::new(),
            line_after: false,
            channel: None,
            raw: None,
        }
    }

    fn record(&mut self, mut bytes: &[u8], after: bool) {
        while !bytes.is_empty() {
            if let Some(kind) = self.raw {
                let names = self.channel.clone().unwrap_or_default();
                self.log(names, kind.to_owned(), after);
                return;
            }
            if self.line.is_empty() {
                self.line_after = after;
            }
            match bytes.iter().position(|&b| b == b'\n') {
                Some(end) => {
                    self.line.extend_from_slice(&bytes[..=end]);
                    bytes = &bytes[end + 1..];
                    self.finish_line();
                }
                None => {
                    self.line.extend_from_slice(bytes);
                    return;
                }
            }
        }
    }

    fn finish_line(&mut self) {
        let line = std::mem::take(&mut self.line);
        let frame: Value = serde_json::from_slice(&line).unwrap();
        let (names, kind) = if !self.stream {
            let mut names = names_in(frame["params"].get("on"));
            if names.is_empty() {
                names.push("tower".into());
            }
            (
                names,
                frame["method"].as_str().unwrap_or_default().to_owned(),
            )
        } else if let Some(names) = &self.channel {
            (names.clone(), "window".to_owned())
        } else {
            let relayed = frame["op"] == "relay";
            let (names, request) = if relayed {
                (names_in(frame.get("on")), &frame["request"])
            } else {
                (vec!["tower".to_owned()], &frame)
            };
            let op = request["op"].as_str().unwrap_or_default().to_owned();
            self.raw = match op.as_str() {
                "put" => Some("body"),
                "tunnel" => Some("relay:tunnel"),
                _ => None,
            };
            self.channel = Some(names.clone());
            (names, if relayed { format!("relay:{op}") } else { op })
        };
        let after = self.line_after;
        self.log(names, kind, after);
    }

    fn log(&self, names: Vec<String>, kind: String, after_ratchet: bool) {
        self.fleet.wire.lock().unwrap().push(WireFrame {
            names,
            kind,
            after_ratchet,
        });
    }
}

impl AsyncWrite for Tap {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.paused {
            if !this.fleet.ratcheted() {
                this.fleet.waiting.lock().unwrap().push(cx.waker().clone());
                return Poll::Pending;
            }
            this.paused = false;
        } else if this.fleet.step() {
            // This write may run inside the gate, which holds the lock the ratchet takes, so the
            // ratchet engages from another task while the write waits for it.
            this.paused = true;
            this.fleet.waiting.lock().unwrap().push(cx.waker().clone());
            let fleet = Arc::clone(&this.fleet);
            tokio::spawn(async move { fleet.engage() });
            return Poll::Pending;
        }
        if this.fleet.setup.break_first_write
            && !this.stream
            && this.line.is_empty()
            && buf.windows(9).any(|w| w == br#""on":"pi""#)
            && this.fleet.break_pending.swap(false, Ordering::SeqCst)
        {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "The session died before the request.",
            )));
        }
        let after = this.fleet.ratcheted();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(written)) => {
                this.record(&buf[..written], after);
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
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

fn target() -> SshTarget {
    SshTarget {
        hosts: vec!["192.0.2.10".into()],
        port: 22,
        user: "me".into(),
        host_keys: vec![
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPlaceholderPlaceholderPlaceholder00 me".into(),
        ],
    }
}

fn ok_line(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn event_line(id: Value, data: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": { "id": id, "kind": "stdout", "data": data },
    })
}

async fn write_line(writer: &mut (impl AsyncWriteExt + Unpin), line: &Value) -> bool {
    let mut raw = serde_json::to_string(line).unwrap();
    raw.push('\n');
    writer.write_all(raw.as_bytes()).await.is_ok() && writer.flush().await.is_ok()
}

/// What `tower` answers for `tool` on the machines `on` names.
fn tower_answer(setup: Setup, tool: &str, on: Option<&Value>) -> Value {
    let answer_for = |machine: &str| {
        if tool == "device.endpoint" {
            json!({ "node": machine })
        } else if machine == "tower" {
            json!({ "stdout": "tower" })
        } else {
            json!({ "stdout": format!("{machine} via tower") })
        }
    };
    match on {
        None if tool == "fleet.list" => {
            let mut machines = vec![json!({ "name": "tower" }), json!({ "name": "pi" })];
            if setup.studio {
                machines.push(json!({ "name": "studio" }));
            }
            json!({ "machines": machines })
        }
        None => answer_for("tower"),
        Some(Value::String(machine)) if machine != "all" => answer_for(machine),
        // A list naming one machine is that machine's own call, answered bare.
        Some(on @ Value::Array(_)) if names_in(Some(on)).len() == 1 => {
            answer_for(&names_in(Some(on))[0])
        }
        Some(on) => {
            let names = if on == "all" {
                let mut all = vec!["tower".to_owned(), "pi".to_owned()];
                if setup.studio {
                    all.push("studio".into());
                }
                all
            } else {
                names_in(Some(on))
            };
            let results: serde_json::Map<String, Value> = names
                .into_iter()
                .map(|machine| {
                    let entry = if machine == "studio" {
                        json!({ "error": { "code": "unreachable", "message": "Not reachable." } })
                    } else {
                        json!({ "ok": answer_for(&machine) })
                    };
                    (machine, entry)
                })
                .collect();
            json!({ "results": results })
        }
    }
}

/// Serves one JSON-RPC session for `node`. `tower` answers for whatever `on` names, sending one
/// event first for a single machine; `pi` answers for itself.
fn serve_rpc(fleet: Arc<Fleet>, node: &'static str) -> (DuplexStream, DuplexStream) {
    let (client_r, mut server_w) = tokio::io::duplex(64 * 1024);
    let (server_r, client_w) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut lines = BufReader::new(server_r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            fleet.pause();
            let req: Request = serde_json::from_str(&line).unwrap();
            let id = serde_json::to_value(&req.id).unwrap();
            let on = req.params.get("on");
            let reaches_pi = match node {
                "pi" => true,
                _ => names_in(on).iter().any(|n| n == "pi" || n == "all"),
            };
            let mut out = Vec::new();
            match req.method.as_str() {
                method::HELLO => out.push(ok_line(id, hello(node))),
                method::CALL => {
                    let tool = req.params["tool"].as_str().unwrap_or_default();
                    if reaches_pi {
                        fleet.pi_runs.fetch_add(1, Ordering::SeqCst);
                    }
                    let answer = match node {
                        "pi" if tool == "device.endpoint" => json!({ "node": "pi" }),
                        "pi" => json!({ "stdout": "pi" }),
                        _ => tower_answer(fleet.setup, tool, on),
                    };
                    if let Some(label) = answer.get("stdout").and_then(Value::as_str) {
                        out.push(event_line(id.clone(), label));
                    }
                    out.push(ok_line(id, answer));
                }
                method::TOOLS => {
                    if reaches_pi {
                        fleet.pi_runs.fetch_add(1, Ordering::SeqCst);
                    }
                    out.push(ok_line(id, json!({ "tools": [] })));
                }
                _ => out.push(ok_line(id, json!({}))),
            }
            for line in out {
                fleet.pause();
                if !write_line(&mut server_w, &line).await {
                    return;
                }
            }
        }
    });
    (client_r, client_w)
}

fn ready_header(offset: u64, length: u64, keep_open: bool) -> Vec<u8> {
    let size = CONTENT.len();
    format!(
        "{{\"size\":{size},\"offset\":{offset},\"length\":{length},\"mtime\":{MTIME},\"keep_open\":{keep_open}}}\n"
    )
    .into_bytes()
}

/// Serves one `get` window of [`CONTENT`].
async fn serve_window(
    fleet: &Fleet,
    request: &Value,
    keep_open: bool,
    writer: &mut DuplexStream,
) -> bool {
    let size = CONTENT.len() as u64;
    let offset = request["offset"].as_u64().unwrap_or(0).min(size);
    let length = request["length"]
        .as_u64()
        .unwrap_or(size - offset)
        .min(size - offset);
    let start = usize::try_from(offset).unwrap();
    let end = usize::try_from(offset + length).unwrap();
    fleet.pause();
    if writer
        .write_all(&ready_header(offset, length, keep_open))
        .await
        .is_err()
    {
        return false;
    }
    fleet.pause();
    if writer.write_all(&CONTENT[start..end]).await.is_err() {
        return false;
    }
    if keep_open {
        fleet.pause();
        if writer.write_all(b"{\"done\":true}\n").await.is_err() {
            return false;
        }
    }
    writer.flush().await.is_ok()
}

/// Takes one upload for `pi` and commits it once all of it is in.
async fn serve_put(
    fleet: &Fleet,
    request: &Value,
    reader: &mut BufReader<DuplexStream>,
    writer: &mut DuplexStream,
) {
    let size = request["size"].as_u64().unwrap();
    let hash = request["hash"].as_str().unwrap().to_owned();
    fleet.pause();
    if writer.write_all(b"{\"offset\":0}\n").await.is_err() {
        return;
    }
    let mut body = vec![0u8; usize::try_from(size).unwrap()];
    if reader.read_exact(&mut body).await.is_err() {
        return;
    }
    fleet.pause();
    *fleet.pi_file.lock().unwrap() = Some(body);
    fleet.pause();
    let _ = write_line(writer, &json!({ "ok": true, "size": size, "hash": hash })).await;
}

/// One `legion stream` channel on `tower` (relaying `get` and `put` for `pi`) or on `pi`.
async fn serve_channel(
    fleet: Arc<Fleet>,
    node: &'static str,
    reader: DuplexStream,
    mut writer: DuplexStream,
) {
    fleet.pause();
    let greeting: &[u8] =
        b"{\"protocol\":1,\"capabilities\":[\"stream.relay\"],\"ops\":[\"get\",\"put\",\"relay\"]}\n";
    if writer.write_all(greeting).await.is_err() {
        return;
    }
    let mut reader = BufReader::new(reader);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        fleet.pause();
        let header: Value = serde_json::from_str(&line).unwrap();
        let request = header.get("request").cloned().unwrap_or(header);
        if request["op"] == "put" {
            serve_put(&fleet, &request, &mut reader, &mut writer).await;
            return;
        }
        let keep_open = match node {
            "tower" => fleet.setup.keep_open,
            _ => request["keep_open"].as_bool().unwrap_or(false),
        };
        if !serve_window(&fleet, &request, keep_open, &mut writer).await {
            return;
        }
        if !keep_open || (node == "tower" && fleet.setup.close_after_first_window) {
            return;
        }
    }
}

struct Channels {
    fleet: Arc<Fleet>,
    node: &'static str,
}

impl StreamOpener for Channels {
    fn window_policy(&self) -> Option<legion_link::content::WindowPolicy> {
        Some(legion_link::content::WindowPolicy {
            initial_bytes: WINDOW,
            max_bytes: WINDOW,
        })
    }

    fn open_stream(
        &self,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>>
    {
        let fleet = Arc::clone(&self.fleet);
        let node = self.node;
        Box::pin(async move {
            let (client_r, server_w) = tokio::io::duplex(64 * 1024);
            let (server_r, client_w) = tokio::io::duplex(64 * 1024);
            // Parking closes the channel, as a real transport does.
            let park = CancellationToken::new();
            let parked = park.clone();
            let served = serve_channel(Arc::clone(&fleet), node, server_r, server_w);
            tokio::spawn(async move {
                tokio::select! {
                    () = parked.cancelled() => {}
                    () = served => {}
                }
            });
            let writer: Box<dyn AsyncWrite + Send + Unpin> = match node {
                "tower" => Box::new(Tap::new(client_w, fleet, true)),
                _ => Box::new(client_w),
            };
            Ok(RawStream {
                reader: Box::new(client_r),
                writer,
                stderr: None,
                cancel: CancellationToken::new(),
                park: Some(park),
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

async fn open_session<W>(
    reader: DuplexStream,
    writer: W,
    fleet: Arc<Fleet>,
    node: &'static str,
    cancel: CancellationToken,
) -> Result<Session, ErrorBody>
where
    W: AsyncWrite + Send + Unpin + 'static,
{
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
}

/// Builds the fleet: `tower`, paired and reachable; `pi`, learned through `tower`, reachable on
/// its own only once ratcheted; with `setup.studio`, `studio`, learned, ratcheted and unreachable.
fn build(setup: Setup, ratchet_at: Option<usize>) -> (Link, Arc<Fleet>) {
    let fleet = Arc::new(Fleet {
        setup,
        link: OnceLock::new(),
        ratchet_at,
        steps: AtomicUsize::new(0),
        ratcheted: AtomicBool::new(false),
        waiting: Mutex::new(Vec::new()),
        wire: Mutex::new(Vec::new()),
        pi_runs: AtomicUsize::new(0),
        pi_file: Mutex::new(None),
        break_pending: AtomicBool::new(setup.break_first_write),
    });
    let opener_fleet = Arc::clone(&fleet);
    let opener: legion_link::SessionOpener = Arc::new(move |entry, _key, cancel| {
        let fleet = Arc::clone(&opener_fleet);
        Box::pin(async move {
            match entry.node.as_str() {
                "tower" => {
                    let (reader, writer) = serve_rpc(Arc::clone(&fleet), "tower");
                    let tap = Tap::new(writer, Arc::clone(&fleet), false);
                    open_session(reader, tap, fleet, "tower", cancel).await
                }
                "pi" if fleet.ratcheted() => {
                    let (reader, writer) = serve_rpc(Arc::clone(&fleet), "pi");
                    open_session(reader, writer, fleet, "pi", cancel).await
                }
                other => Err(
                    ErrorBody::new(ErrorCode::Unreachable, "Not reachable directly.")
                        .with_machine(other)
                        .with_details(json!({ "sent": false })),
                ),
            }
        })
    });

    let key = DeviceKey::generate().unwrap();
    let mut cfg = LinkConfig {
        device_key: Some(key.to_openssh().unwrap()),
        ..LinkConfig::default()
    };
    cfg.upsert_node(NodeLink::ssh("tower", target(), None));
    cfg.upsert_node(NodeLink::learned("pi", target(), None, "tower"));
    if setup.studio {
        let mut studio = NodeLink::learned("studio", target(), None, "tower");
        studio.sealed = true;
        cfg.upsert_node(studio);
    }
    let link = Link::with_opener(cfg, LinkOptions::default(), opener);
    let _ = fleet.link.set(link.clone());
    (link, fleet)
}

// ---------------------------------------------------------------------------------------------
// Operations and what each may end with
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Op {
    CallMachine,
    ToolsMachine,
    CallAny(&'static str),
    LinkCall(&'static str),
    LinkTools,
    Read { park: bool },
    Upload,
    Learn,
}

/// How one run ended.
#[derive(Debug)]
enum Outcome {
    /// A routed answer, with the route and the events that came with it.
    Routed(Result<(Value, Route, Vec<Value>), ErrorBody>),
    Value(Result<Value, ErrorBody>),
    Bytes(Result<Vec<u8>, ErrorBody>),
    /// An upload, and whether it failed opening (before its stream was handed back) or later.
    Uploaded(Result<(), (UploadStage, ErrorBody)>),
}

/// Where an upload failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UploadStage {
    /// Opening it, before any of its bytes were handed over.
    Open,
    /// Writing or finishing it.
    Stream,
}

fn on_value(on: &str) -> Value {
    serde_json::from_str(on).unwrap_or_else(|_| json!(on))
}

async fn read_all(link: &Link, park: bool) -> Result<Vec<u8>, ErrorBody> {
    let mut stream = link.open_content("pi", PATH, 0, None).await?;
    let mut all = Vec::new();
    if park {
        let mut head = [0u8; 4];
        stream.read_exact(&mut head).await.unwrap();
        all.extend_from_slice(&head);
        // Longer than the idle time after which a keep-open stream parks its channel.
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    stream.read_to_end(&mut all).await.unwrap();
    Ok(all)
}

async fn upload(link: &Link) -> Result<(), (UploadStage, ErrorBody)> {
    let request = PutRequest {
        path: "/home/me/upload.bin".into(),
        size: UPLOAD.len() as u64,
        // The mock nodes never check it; any well-formed digest will do.
        hash: format!("blake3:{}", "0".repeat(64)),
        mode: None,
        mtime: None,
        if_exists: PutIfExists::Replace,
    };
    let mut put = link
        .open_put("pi", request)
        .await
        .map_err(|err| (UploadStage::Open, err))?;
    if put.write_all(UPLOAD).await.is_err() {
        let err = put.read_error_after_write_failure().await.unwrap();
        return Err((UploadStage::Stream, err));
    }
    put.finish()
        .await
        .map(drop)
        .map_err(|err| (UploadStage::Stream, err))
}

impl Op {
    async fn run(self, link: &Link) -> Outcome {
        let args = json!({ "argv": ["id"] });
        match self {
            Op::CallMachine => {
                let events = Arc::new(Mutex::new(Vec::new()));
                let sink = Arc::clone(&events);
                let routed = link
                    .call_machine("pi", "exec.run", args, move |event| {
                        sink.lock().unwrap().push(event["data"].clone());
                    })
                    .await;
                let events = events.lock().unwrap().clone();
                Outcome::Routed(routed.map(|routed| (routed.value, routed.route, events)))
            }
            Op::ToolsMachine => Outcome::Routed(
                link.tools_machine("pi")
                    .await
                    .map(|routed| (routed.value, routed.route, Vec::new())),
            ),
            Op::CallAny(on) => Outcome::Value(
                link.call_any_with_id(
                    None,
                    Some("tower"),
                    "exec.run",
                    args,
                    Some(on_value(on)),
                    |_| {},
                )
                .await
                .map(|(_, value)| value),
            ),
            Op::LinkCall(on) => Outcome::Value(
                link.call("tower", "exec.run", args, Some(on_value(on)), |_| {})
                    .await,
            ),
            Op::LinkTools => Outcome::Value(link.tools("tower", Some(json!("pi"))).await),
            Op::Read { park } => Outcome::Bytes(read_all(link, park).await),
            Op::Upload => Outcome::Uploaded(upload(link).await),
            Op::Learn => Outcome::Value(link.learn_from("tower").await.map(|_| Value::Null)),
        }
    }
}

/// What one run saw.
struct Run {
    outcome: Outcome,
    wire: Vec<WireFrame>,
    pi_runs: usize,
    pi_file: Option<Vec<u8>>,
    /// Pause points passed before the operation returned.
    steps: usize,
    ratcheted: bool,
}

fn run(setup: Setup, op: Op, ratchet_at: Option<usize>) -> Run {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (link, fleet) = build(setup, ratchet_at);
        let outcome = tokio::time::timeout(Duration::from_secs(600), op.run(&link))
            .await
            .unwrap_or_else(|_| panic!("{op:?} with the ratchet at {ratchet_at:?} hung"));
        let steps = fleet.steps.load(Ordering::SeqCst);
        link.close().await;
        Run {
            outcome,
            wire: fleet.wire.lock().unwrap().clone(),
            pi_runs: fleet.pi_runs.load(Ordering::SeqCst),
            pi_file: fleet.pi_file.lock().unwrap().clone(),
            steps,
            ratcheted: fleet.ratcheted(),
        }
    })
}

/// Which route answered for `pi`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Answered {
    /// `tower`, for a request written before the ratchet engaged.
    Relay,
    /// `pi` itself.
    Own,
    /// Nobody: the error says nothing was sent.
    Unsent,
}

/// An error that says nothing was sent: `sent: false`, or `seal_required`, which is only ever
/// given instead of sending.
fn is_unsent(err: &ErrorBody) -> bool {
    let details = err.details.as_ref();
    details.and_then(|d| d.get("sent")) == Some(&json!(false))
        || details.and_then(|d| d.get("reason")) == Some(&json!("seal_required"))
}

fn assert_gate_refusal(err: &ErrorBody, context: &str) {
    assert!(is_unsent(err), "{context}: {err:?}");
    assert_eq!(err.machine.as_deref(), Some("pi"), "{context}: {err:?}");
    let details = err.details.as_ref().unwrap();
    assert_eq!(
        details["reason"],
        json!("seal_required"),
        "{context}: {err:?}"
    );
    assert_eq!(details["relay"], json!("tower"), "{context}: {err:?}");
}

/// Classifies `pi`'s answer: `tower`'s relayed one or its own.
fn answered_by(answer: &Value, context: &str) -> Answered {
    match answer["stdout"].as_str() {
        Some("pi via tower") => Answered::Relay,
        Some("pi") => Answered::Own,
        _ => panic!("{context}: unexpected answer for pi: {answer}"),
    }
}

/// Classifies `pi`'s entry in a fan-out answer.
fn entry_for_pi(answer: &Value, context: &str) -> Answered {
    let entry = &answer["results"]["pi"];
    if let Some(ok) = entry.get("ok") {
        return answered_by(ok, context);
    }
    let err: ErrorBody = serde_json::from_value(entry["error"].clone())
        .unwrap_or_else(|_| panic!("{context}: no entry for pi: {answer}"));
    assert!(is_unsent(&err), "{context}: {answer}");
    Answered::Unsent
}

/// Checks one run against the send rule and the operation's own outcomes.
fn check(op: Op, setup: Setup, run: &Run, context: &str) -> Answered {
    for frame in &run.wire {
        assert!(
            !(frame.after_ratchet && frame.reaches_pi() && !frame.is_tunnel()),
            "{context}: {frame:?} began at tower after pi's ratchet engaged; wire: {:#?}",
            run.wire
        );
    }
    assert!(
        run.pi_runs <= 1,
        "{context}: pi ran {} times; wire: {:#?}",
        run.pi_runs,
        run.wire
    );
    match (&run.outcome, op) {
        (Outcome::Routed(Ok((value, route, events))), Op::CallMachine) => {
            let answered = answered_by(value, context);
            let expected = match answered {
                Answered::Relay => "pi via tower",
                _ => "pi",
            };
            assert!(
                events.iter().all(|event| event == expected),
                "{context}: events {events:?} with answer {value}"
            );
            assert_route(answered, route, context);
            answered
        }
        (Outcome::Routed(Ok((_, route, _))), Op::ToolsMachine) => {
            let answered = match route {
                Route::Relay { .. } => Answered::Relay,
                Route::Direct => Answered::Own,
            };
            assert_route(answered, route, context);
            answered
        }
        // Once `pi` ratchets it answers for itself, so a routed call kept from `tower` plans
        // its route again and reaches `pi`: it never ends unsent.
        (Outcome::Routed(Err(err)), _) => {
            panic!("{context}: a routed call ended without an answer: {err:?}")
        }
        (Outcome::Value(Ok(answer)), Op::CallAny(_)) => {
            if answer["results"].get("tower").is_some() {
                assert_eq!(
                    answer["results"]["tower"]["ok"]["stdout"],
                    json!("tower"),
                    "{context}: {answer}"
                );
            }
            if setup.studio && answer["results"].get("studio").is_some() {
                assert!(
                    answer["results"]["studio"].get("error").is_some(),
                    "{context}: {answer}"
                );
            }
            entry_for_pi(answer, context)
        }
        (Outcome::Value(Ok(answer)), Op::LinkCall("pi")) => {
            let answered = answered_by(answer, context);
            assert_eq!(answered, Answered::Relay, "{context}: {answer}");
            answered
        }
        (Outcome::Value(Ok(answer)), Op::LinkCall(_)) => {
            let answered = entry_for_pi(answer, context);
            assert_eq!(answered, Answered::Relay, "{context}: {answer}");
            answered
        }
        (Outcome::Value(Ok(_)), Op::LinkTools) => Answered::Relay,
        (Outcome::Value(Err(err)), Op::LinkCall(_) | Op::LinkTools) => {
            assert_gate_refusal(err, context);
            Answered::Unsent
        }
        (Outcome::Value(Ok(_)), Op::Learn) => {
            if run.ratcheted {
                Answered::Own
            } else {
                Answered::Relay
            }
        }
        // The same holds for a read, whether it is opening or between windows.
        (Outcome::Bytes(Err(err)), Op::Read { .. }) => {
            panic!("{context}: a read ended without its bytes: {err:?}")
        }
        (Outcome::Bytes(Ok(bytes)), Op::Read { .. }) => {
            assert_eq!(
                bytes.as_slice(),
                CONTENT,
                "{context}: read {:?}",
                String::from_utf8_lossy(bytes)
            );
            if run.ratcheted {
                Answered::Own
            } else {
                Answered::Relay
            }
        }
        (Outcome::Uploaded(Ok(())), Op::Upload) => {
            assert_eq!(run.pi_file.as_deref(), Some(UPLOAD), "{context}");
            if run.ratcheted {
                Answered::Own
            } else {
                Answered::Relay
            }
        }
        // An upload kept from `tower` while opening plans its route again too. One kept from
        // `tower` mid-stream ends unsent, for its caller to resume over `pi`'s own route.
        (Outcome::Uploaded(Err((UploadStage::Open, err))), Op::Upload) => {
            panic!("{context}: an upload failed to open: {err:?}")
        }
        (Outcome::Uploaded(Err((UploadStage::Stream, err))), Op::Upload) => {
            assert!(is_unsent(err), "{context}: {err:?}");
            assert_eq!(run.pi_file, None, "{context}: {err:?}");
            Answered::Unsent
        }
        (outcome, op) => panic!("{context}: {op:?} ended with {outcome:?}"),
    }
}

fn assert_route(answered: Answered, route: &Route, context: &str) {
    match (answered, route) {
        (Answered::Relay, Route::Relay { via }) => assert_eq!(via, "tower", "{context}"),
        (Answered::Own, Route::Direct) => {}
        _ => panic!("{context}: answered by {answered:?} over {route:?}"),
    }
}

/// Runs `op` once to count its pause points, then once with `pi`'s ratchet engaged at each, and
/// checks every run. Returns how `pi` was answered across the sweep.
fn sweep(setup: Setup, op: Op) -> BTreeSet<Answered> {
    let counted = run(setup, op, None);
    let points = counted.steps;
    assert!(points > 0, "{op:?}: no pause points");
    assert!(!counted.ratcheted);
    let mut seen = BTreeSet::from([check(op, setup, &counted, &format!("{op:?} unratcheted"))]);
    for at in 0..points {
        let run = run(setup, op, Some(at));
        let context = format!("{op:?} with the ratchet at pause {at} of {points}");
        assert!(run.ratcheted, "{context}: the ratchet never engaged");
        seen.insert(check(op, setup, &run, &context));
    }
    seen
}

/// Asserts the sweep saw `tower` answer and `pi` answer for itself, so it covered both sides of
/// the ratchet.
fn assert_both_routes(seen: &BTreeSet<Answered>) {
    assert!(seen.contains(&Answered::Relay), "{seen:?}");
    assert!(seen.contains(&Answered::Own), "{seen:?}");
}

// ---------------------------------------------------------------------------------------------
// The sweeps
// ---------------------------------------------------------------------------------------------

#[test]
fn a_machine_call_never_reaches_the_relay_once_its_ratchet_engages() {
    assert_both_routes(&sweep(Setup::default(), Op::CallMachine));
}

#[test]
fn a_machine_call_retried_on_a_fresh_session_asks_the_gate_again() {
    let setup = Setup {
        break_first_write: true,
        ..Setup::default()
    };
    assert_both_routes(&sweep(setup, Op::CallMachine));
}

#[test]
fn a_tools_listing_never_reaches_the_relay_once_its_ratchet_engages() {
    assert_both_routes(&sweep(Setup::default(), Op::ToolsMachine));
}

#[test]
fn a_tools_listing_retried_on_a_fresh_session_asks_the_gate_again() {
    let setup = Setup {
        break_first_write: true,
        ..Setup::default()
    };
    assert_both_routes(&sweep(setup, Op::ToolsMachine));
}

#[test]
fn a_listed_fan_out_never_reaches_the_relay_once_a_machine_ratchets() {
    assert_both_routes(&sweep(Setup::default(), Op::CallAny(r#"["tower","pi"]"#)));
}

#[test]
fn a_split_listed_fan_out_never_reaches_the_relay_once_a_machine_ratchets() {
    let setup = Setup {
        studio: true,
        ..Setup::default()
    };
    assert_both_routes(&sweep(setup, Op::CallAny(r#"["studio","pi"]"#)));
}

#[test]
fn a_fan_out_to_all_never_reaches_the_relay_once_a_machine_ratchets() {
    assert_both_routes(&sweep(Setup::default(), Op::CallAny("all")));
}

#[test]
fn a_split_fan_out_to_all_never_reaches_the_relay_once_a_machine_ratchets() {
    let setup = Setup {
        studio: true,
        ..Setup::default()
    };
    assert_both_routes(&sweep(setup, Op::CallAny("all")));
}

#[test]
fn a_raw_call_on_a_ratcheted_machine_is_refused_unsent() {
    let seen = sweep(Setup::default(), Op::LinkCall("pi"));
    assert_eq!(seen, BTreeSet::from([Answered::Relay, Answered::Unsent]));
}

#[test]
fn a_raw_call_on_a_list_with_a_ratcheted_machine_is_refused_unsent() {
    let seen = sweep(Setup::default(), Op::LinkCall(r#"["tower","pi"]"#));
    assert_eq!(seen, BTreeSet::from([Answered::Relay, Answered::Unsent]));
}

#[test]
fn a_raw_call_retried_on_a_fresh_session_asks_the_gate_again() {
    let setup = Setup {
        break_first_write: true,
        ..Setup::default()
    };
    let seen = sweep(setup, Op::LinkCall("pi"));
    assert_eq!(seen, BTreeSet::from([Answered::Relay, Answered::Unsent]));
}

#[test]
fn a_raw_tools_listing_on_a_ratcheted_machine_is_refused_unsent() {
    let seen = sweep(Setup::default(), Op::LinkTools);
    assert_eq!(seen, BTreeSet::from([Answered::Relay, Answered::Unsent]));
}

#[test]
fn a_raw_tools_listing_retried_on_a_fresh_session_asks_the_gate_again() {
    let setup = Setup {
        break_first_write: true,
        ..Setup::default()
    };
    let seen = sweep(setup, Op::LinkTools);
    assert_eq!(seen, BTreeSet::from([Answered::Relay, Answered::Unsent]));
}

#[test]
fn a_keep_open_read_moves_off_the_relay_at_its_next_window() {
    let setup = Setup {
        keep_open: true,
        ..Setup::default()
    };
    assert_both_routes(&sweep(setup, Op::Read { park: false }));
}

#[test]
fn a_keep_open_read_reopens_off_the_relay() {
    let setup = Setup {
        keep_open: true,
        close_after_first_window: true,
        ..Setup::default()
    };
    assert_both_routes(&sweep(setup, Op::Read { park: false }));
}

#[test]
fn a_parked_read_reopens_off_the_relay() {
    let setup = Setup {
        keep_open: true,
        ..Setup::default()
    };
    assert_both_routes(&sweep(setup, Op::Read { park: true }));
}

#[test]
fn a_chunked_read_moves_off_the_relay_at_its_next_chunk() {
    assert_both_routes(&sweep(Setup::default(), Op::Read { park: false }));
}

#[test]
fn an_upload_takes_no_byte_through_the_relay_once_the_ratchet_engages() {
    let seen = sweep(Setup::default(), Op::Upload);
    assert_both_routes(&seen);
    assert!(seen.contains(&Answered::Unsent), "{seen:?}");
}

#[test]
fn learning_never_asks_the_relay_about_a_ratcheted_machine() {
    assert_both_routes(&sweep(Setup::default(), Op::Learn));
}

#[test]
fn learning_split_from_the_start_never_asks_the_relay_about_a_ratcheted_machine() {
    let setup = Setup {
        studio: true,
        ..Setup::default()
    };
    assert_both_routes(&sweep(setup, Op::Learn));
}

/// The sweep's own wire log must see what it is meant to: here, the frames of one unratcheted
/// relayed read, its eight windows all addressed to `pi`.
#[test]
fn the_wire_log_sees_every_relayed_window() {
    let setup = Setup {
        keep_open: true,
        ..Setup::default()
    };
    let run = run(setup, Op::Read { park: false }, None);
    let to_pi: Vec<&str> = run
        .wire
        .iter()
        .filter(|frame| frame.reaches_pi())
        .map(|frame| frame.kind.as_str())
        .collect();
    let mut expected = vec!["relay:get"];
    expected.extend(["window"; 7]);
    assert_eq!(to_pi, expected, "{:#?}", run.wire);
}

/// A tools listing whose `on` names a list or `all` lists the answering node's own tools, so it
/// goes out without `on`: it asks nothing of another machine, and the gate has nothing to hold
/// it to, ratchet or not.
#[test]
fn a_tools_listing_on_a_list_or_all_lists_the_nodes_own_tools_without_on() {
    for on in [json!(["tower", "pi"]), json!("all")] {
        for ratcheted in [false, true] {
            let context = format!("on {on} with pi ratcheted: {ratcheted}");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            runtime.block_on(async {
                let (link, fleet) = build(Setup::default(), None);
                if ratcheted {
                    fleet.engage();
                }
                let listed = link.tools("tower", Some(on.clone())).await;
                assert_eq!(listed, Ok(json!({ "tools": [] })), "{context}");
                let wire = fleet.wire.lock().unwrap().clone();
                let tools: Vec<&WireFrame> = wire
                    .iter()
                    .filter(|frame| frame.kind == method::TOOLS)
                    .collect();
                assert_eq!(tools.len(), 1, "{context}: {wire:#?}");
                assert_eq!(tools[0].names, ["tower"], "{context}: {wire:#?}");
                assert_eq!(fleet.pi_runs.load(Ordering::SeqCst), 0, "{context}");
                link.close().await;
            });
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The shape of the code: relay frames are built only where the gate writes them
// ---------------------------------------------------------------------------------------------
//
// These scans read the crate's source as text, not as a parsed syntax tree. They read past
// comments, string and character literals and test modules, and they see any spacing, path
// calls (`Session::tools(`) and JSON keys set after their object is built (by index, `insert`,
// `get_mut` or `entry`). They cannot follow a name that exists only at run time: a JSON key
// built from a variable or reached through a JSON pointer, a `CallParams` built through a type
// alias or `Self { .. }`, or `Session::tools` passed around as a function value. Review has to
// catch those; the sweeps above still check every frame that actually reaches `tower`.

/// Every `.rs` file under `dir`, however deep.
fn rust_files(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

/// The crate's source as the scan reads it, file by file, named by their path under `src/`:
/// every file under `src/`, in any module directory, through [`scanned`].
fn sources() -> Vec<(String, String)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut paths = Vec::new();
    rust_files(&root, &mut paths);
    let mut files: Vec<(String, String)> = paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap();
            let name = path
                .strip_prefix(&root)
                .unwrap()
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            (name, scanned(&text))
        })
        .collect();
    files.sort();
    assert!(
        files.iter().any(|(name, _)| name == "link.rs"),
        "the scan found no source under {}",
        root.display()
    );
    files
}

/// One source file as the scan reads it: without comments, then without `#[cfg(test)]` modules.
/// Code after a test module stays in.
fn scanned(text: &str) -> String {
    without_test_modules(&without_comments(text))
}

/// `code` with every line and block comment (nested ones too) blanked out, byte for byte, so
/// nothing in a comment is read as code and every position stays where it was. Line breaks stay.
fn without_comments(code: &str) -> String {
    let mut bytes = code.as_bytes().to_vec();
    let mut at = 0;
    while at < bytes.len() {
        match literal_or_comment_end(&bytes, at) {
            Some(end) => {
                if bytes[at] == b'/' {
                    for byte in &mut bytes[at..=end] {
                        if *byte != b'\n' {
                            *byte = b' ';
                        }
                    }
                }
                at = end + 1;
            }
            None => at += 1,
        }
    }
    String::from_utf8(bytes).unwrap()
}

/// `code` without its inline `#[cfg(test)]` modules. Only a mark outside literals and comments
/// counts.
fn without_test_modules(code: &str) -> String {
    const MARK: &str = "#[cfg(test)]";
    let mut kept = String::new();
    let mut rest = code;
    while let Some(at) = find_outside_literals(rest, MARK) {
        let mut item = rest[at + MARK.len()..].trim_start();
        // Other attributes may sit between the mark and the item.
        while item.starts_with("#[") {
            let close = closing(item, 1).unwrap();
            item = item[close + 1..].trim_start();
        }
        let item_at = rest.len() - item.len();
        let is_module = item.strip_prefix("mod ").is_some_and(|tail| {
            tail.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
                .trim_start()
                .starts_with('{')
        });
        if is_module {
            let open = item_at + item.find('{').unwrap();
            let close = closing(rest, open).unwrap();
            kept.push_str(&rest[..at]);
            rest = &rest[close + 1..];
        } else {
            kept.push_str(&rest[..item_at]);
            rest = &rest[item_at..];
        }
    }
    kept.push_str(rest);
    kept
}

/// Where `needle` first occurs in `code` outside string and character literals and comments.
fn find_outside_literals(code: &str, needle: &str) -> Option<usize> {
    let bytes = code.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if let Some(end) = literal_or_comment_end(bytes, at) {
            at = end + 1;
        } else if code[at..].starts_with(needle) {
            return Some(at);
        } else {
            at += 1;
        }
    }
    None
}

/// Where each match of `needle` starts in `code`.
fn positions(code: &str, needle: &str) -> Vec<usize> {
    code.match_indices(needle).map(|(at, _)| at).collect()
}

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The name of the innermost `fn` whose body holds `at`, or `(item)` outside any.
fn enclosing_fn(code: &str, at: usize) -> String {
    let bytes = code.as_bytes();
    let mut end = at;
    while let Some(start) = code[..end].rfind("fn ") {
        end = start;
        if start > 0 && is_ident(bytes[start - 1]) {
            continue;
        }
        let name: String = code[start + 3..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        // The body opens at the first `{` after the name, unless a `;` ends a bodiless one first.
        let Some(open) = code[start..].find(['{', ';']).map(|n| start + n) else {
            continue;
        };
        if !name.is_empty()
            && bytes[open] == b'{'
            && closing(code, open).is_none_or(|close| at < close)
        {
            return name;
        }
    }
    "(item)".to_owned()
}

/// `code` before `at` with trailing whitespace dropped.
fn before(code: &str, at: usize) -> &str {
    code[..at].trim_end()
}

/// Where the bracket opening at `open` (`(`, `[` or `{`) closes, skipping brackets inside string
/// and character literals and comments.
fn closing(code: &str, open: usize) -> Option<usize> {
    let bytes = code.as_bytes();
    let (left, right) = match bytes[open] {
        b'(' => (b'(', b')'),
        b'[' => (b'[', b']'),
        _ => (b'{', b'}'),
    };
    let mut depth = 0usize;
    let mut at = open;
    while at < bytes.len() {
        if let Some(end) = literal_or_comment_end(bytes, at) {
            at = end + 1;
            continue;
        }
        match bytes[at] {
            byte if byte == left => depth += 1,
            byte if byte == right => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// The last byte of the string or character literal, or the line or block comment, that starts at
/// `at`, if one does. A line comment ends before its line break.
fn literal_or_comment_end(bytes: &[u8], at: usize) -> Option<usize> {
    let last = bytes.len().saturating_sub(1);
    match bytes[at] {
        b'"' => Some(string_end(bytes, at, None).min(last)),
        b'r' if starts_raw_string(bytes, at) => {
            let hashes = bytes[at + 1..].iter().take_while(|&&b| b == b'#').count();
            Some(string_end(bytes, at + 1 + hashes, Some(hashes)).min(last))
        }
        // A character literal such as '{' or '\'' (not a lifetime).
        b'\'' if bytes.get(at + 2) == Some(&b'\'') => Some(at + 2),
        b'\'' if bytes.get(at + 1) == Some(&b'\\') => bytes
            .get(at + 3..)
            .and_then(|tail| tail.iter().position(|&b| b == b'\''))
            .map(|n| at + 3 + n),
        b'/' if bytes.get(at + 1) == Some(&b'/') => Some(
            bytes[at..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(last, |n| at + n - 1),
        ),
        b'/' if bytes.get(at + 1) == Some(&b'*') => Some(block_comment_end(bytes, at)),
        _ => None,
    }
}

/// The last byte of the block comment opening at `open`, counting nested ones.
fn block_comment_end(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    let mut at = open;
    while at + 1 < bytes.len() {
        match (bytes[at], bytes[at + 1]) {
            (b'/', b'*') => {
                depth += 1;
                at += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                if depth == 0 {
                    return at + 1;
                }
                at += 2;
            }
            _ => at += 1,
        }
    }
    bytes.len() - 1
}

/// Whether a raw string (`r"`, `r#"`, `br"` and so on) starts at the `r` at `at`.
fn starts_raw_string(bytes: &[u8], at: usize) -> bool {
    let prefix_ok = match at.checked_sub(1).map(|i| bytes[i]) {
        None => true,
        Some(b'b') => at < 2 || !is_ident(bytes[at - 2]),
        Some(byte) => !is_ident(byte),
    };
    let hashes = bytes[at + 1..].iter().take_while(|&&b| b == b'#').count();
    prefix_ok && bytes.get(at + 1 + hashes) == Some(&b'"')
}

/// Where the string literal whose opening quote is at `quote` ends. `raw` is the number of `#`s
/// of a raw string, in which a backslash escapes nothing; the end is then the last of them.
fn string_end(bytes: &[u8], quote: usize, raw: Option<usize>) -> usize {
    let mut at = quote + 1;
    while at < bytes.len() {
        match (bytes[at], raw) {
            (b'\\', None) => at += 1,
            (b'"', None) => return at,
            (b'"', Some(hashes))
                if bytes.len() > at + hashes
                    && bytes[at + 1..=at + hashes].iter().all(|&b| b == b'#') =>
            {
                return at + hashes;
            }
            _ => {}
        }
        at += 1;
    }
    bytes.len()
}

/// The text between the bracket that opens at `open` and the one that closes it.
fn bracketed(code: &str, open: usize) -> &str {
    let close = closing(code, open).unwrap_or_else(|| panic!("unbalanced bracket at byte {open}"));
    &code[open + 1..close]
}

/// The top-level items of a comma-separated list: a call's arguments or a struct literal's fields.
/// Commas and brackets inside literals and comments are skipped.
fn arguments(list: &str) -> Vec<&str> {
    let bytes = list.as_bytes();
    let mut found = Vec::new();
    let (mut depth, mut start, mut at) = (0i32, 0, 0);
    while at < bytes.len() {
        if let Some(end) = literal_or_comment_end(bytes, at) {
            at = end + 1;
            continue;
        }
        match bytes[at] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                found.push(list[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
        at += 1;
    }
    if !list[start..].trim().is_empty() {
        found.push(list[start..].trim());
    }
    found
}

/// Whether the JSON key at `at` (a string literal) is set after its object is built: by index
/// (`value["key"] = …`), or through `insert("key"…`, `get_mut("key"…` or `entry("key"…`.
fn key_set_later(code: &str, at: usize, key: &str) -> bool {
    let tail = code[at + key.len()..].trim_start();
    let assigned = tail.strip_prefix(']').is_some_and(|tail| {
        let tail = tail.trim_start();
        tail.starts_with('=') && !tail.starts_with("==")
    });
    let lead = before(code, at);
    assigned
        || ["insert(", "get_mut(", "entry("]
            .iter()
            .any(|call| lead.ends_with(call))
}

/// Every place a stream relay envelope (`"op": "relay"`) is built, as `file::fn`. An `"op"` whose
/// value is not a string literal, an `"op"` set by index or inserted later, and `"relay"` bound by
/// `=` anywhere (a constant, a variable, a serde rename), count too, since any of them could build
/// one out of sight.
fn relay_envelopes(files: &[(String, String)]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (file, code) in files {
        for at in positions(code, "\"relay\"") {
            let lead = before(code, at);
            let named_op = lead.strip_suffix(':').is_some_and(|key| {
                let key = key.trim_end();
                key.ends_with("\"op\"")
                    || (key.ends_with("op")
                        && !is_ident(key.as_bytes()[key.len().saturating_sub(3)]))
            });
            if named_op || lead.ends_with('=') {
                found.insert(format!("{file}::{}", enclosing_fn(code, at)));
            }
        }
        for at in positions(code, "\"op\"") {
            let rest = code[at + "\"op\"".len()..].trim_start();
            if let Some(value) = rest.strip_prefix(':')
                && !value.trim_start().starts_with('"')
            {
                found.insert(format!(
                    "{file}::{} (op not a literal)",
                    enclosing_fn(code, at)
                ));
            }
            if key_set_later(code, at, "\"op\"") {
                found.insert(format!("{file}::{} (op set later)", enclosing_fn(code, at)));
            }
        }
    }
    found
}

/// Where each `CallParams` struct literal opens its fields (`CallParams {`, with any spacing or
/// none, path-qualified or not), leaving out the type named by an `impl`, a `struct`, a `for` or
/// a return type.
fn call_params_literals(code: &str) -> Vec<usize> {
    const NAME: &str = "CallParams";
    positions(code, NAME)
        .into_iter()
        .filter_map(|at| {
            let lead = before(code, at);
            let after = &code[at + NAME.len()..];
            let whole_name = !lead.bytes().last().is_some_and(is_ident)
                && !after.bytes().next().is_some_and(is_ident);
            let is_type = lead.ends_with("->")
                || ["impl", "struct", "for", "enum"].iter().any(|word| {
                    lead.strip_suffix(word)
                        .is_some_and(|rest| !rest.bytes().last().is_some_and(is_ident))
                });
            let open = at + NAME.len() + (after.len() - after.trim_start().len());
            (whole_name && !is_type && code.as_bytes().get(open) == Some(&b'{')).then_some(open)
        })
        .collect()
}

/// Every `CallParams` built with an `on` other than `None`, or whose `on` is set after it is
/// built, as `file::fn`.
fn calls_built_with_on(files: &[(String, String)]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (file, code) in files {
        for open in call_params_literals(code) {
            let fields = bracketed(code, open);
            let on = arguments(fields)
                .into_iter()
                .find_map(|field| {
                    field
                        .strip_prefix("on:")
                        .map(|value| value.trim().to_owned())
                        .or_else(|| (field == "on").then(|| "on".to_owned()))
                })
                .unwrap_or_else(|| "(not named)".to_owned());
            if on != "None" {
                found.insert(format!("{file}::{}", enclosing_fn(code, open)));
            }
        }
        for at in positions(code, ".on") {
            let tail = &code[at + ".on".len()..];
            if tail.as_bytes().first().is_some_and(|&b| is_ident(b)) {
                continue;
            }
            let tail = tail.trim_start();
            let assigned = tail.starts_with('=') && !tail.starts_with("==");
            let mutated = [".replace(", ".insert(", ".get_or_insert", ".as_mut("]
                .iter()
                .any(|call| tail.starts_with(call));
            if assigned || mutated || before(code, at).ends_with("&mut") {
                found.insert(format!("{file}::{} (on set)", enclosing_fn(code, at)));
            }
        }
    }
    found
}

/// Every JSON object built with an `"on"` key, or given one later by index or `insert`, as
/// `file::fn`.
fn json_built_with_on(files: &[(String, String)]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (file, code) in files {
        for at in positions(code, "\"on\"") {
            if code[at + "\"on\"".len()..].trim_start().starts_with(':')
                || key_set_later(code, at, "\"on\"")
            {
                found.insert(format!("{file}::{}", enclosing_fn(code, at)));
            }
        }
    }
    found
}

/// Every `Session::tools` asked with a target other than `None`, as `file::fn`: any `.tools(`
/// with `Session::tools`'s three arguments, whatever its receiver is called, and any path call
/// (`Session::tools(`, `Self::tools(`) with the receiver first and four.
fn session_tools_with_on(files: &[(String, String)]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (file, code) in files {
        for (needle, count, target) in [(".tools(", 3, 0), ("::tools(", 4, 1)] {
            for at in positions(code, needle) {
                let open = at + needle.len() - 1;
                let arguments = arguments(bracketed(code, open));
                if arguments.len() == count && arguments[target] != "None" {
                    found.insert(format!("{file}::{}", enclosing_fn(code, at)));
                }
            }
        }
    }
    found
}

#[test]
fn relay_envelopes_are_built_only_where_the_gate_writes_them() {
    assert_eq!(
        relay_envelopes(&sources()),
        BTreeSet::from([
            "content.rs::build_get_header".to_owned(),
            "link.rs::open_tunnel_io".to_owned(),
            "put.rs::build_put_header".to_owned(),
        ])
    );
}

#[test]
fn a_call_names_other_machines_only_where_send_call_gates_it() {
    assert_eq!(
        calls_built_with_on(&sources()),
        BTreeSet::from(["link.rs::send_call".to_owned()])
    );
}

/// Besides `CallParams`, a request names another machine only in a relay envelope or a tools
/// listing, each written through the gate.
#[test]
fn a_request_names_another_machine_in_json_only_where_the_gate_writes_it() {
    assert_eq!(
        json_built_with_on(&sources()),
        BTreeSet::from([
            "content.rs::build_get_header".to_owned(),
            "link.rs::open_tunnel_io".to_owned(),
            "put.rs::build_put_header".to_owned(),
            "session.rs::tools".to_owned(),
        ])
    );
}

#[test]
fn a_tools_listing_names_another_machine_only_where_link_tools_gates_it() {
    assert_eq!(
        session_tools_with_on(&sources()),
        BTreeSet::from(["link.rs::tools".to_owned()])
    );
}

/// The scan must see what it is meant to: code after a test module, brackets inside strings,
/// and each way of building a relay envelope or naming another machine out of its usual sight.
#[test]
fn the_structural_scan_sees_what_it_is_meant_to() {
    let code = r##"
fn a() {}
#[cfg(test)]
#[allow(dead_code)]
mod tests {
    fn hidden() { let s = "}"; let c = '{'; let p = r"C:\}\"; let op = "relay"; }
}
const OP: &str = "relay";
fn by_constant() { let header = json!({ "op": OP, "on": machine }); }
fn set_later() { let mut params = CallParams { tool, on: None }; params.on = Some(target); }
fn renamed_session(live: &Live) { let s = &live.session; s.tools(Some(target), cancel, None); }
"##;
    let kept = without_test_modules(code);
    assert!(!kept.contains("fn hidden"), "{kept}");
    assert!(kept.contains("fn renamed_session"), "{kept}");
    let files = [("probe.rs".to_owned(), kept)];
    assert_eq!(
        relay_envelopes(&files),
        BTreeSet::from([
            "probe.rs::(item)".to_owned(),
            "probe.rs::by_constant (op not a literal)".to_owned(),
        ])
    );
    assert_eq!(
        calls_built_with_on(&files),
        BTreeSet::from(["probe.rs::set_later (on set)".to_owned()])
    );
    assert_eq!(
        json_built_with_on(&files),
        BTreeSet::from(["probe.rs::by_constant".to_owned()])
    );
    assert_eq!(
        session_tools_with_on(&files),
        BTreeSet::from(["probe.rs::renamed_session".to_owned()])
    );
    assert_eq!(
        arguments("None, cancel, gate.as_ref()"),
        ["None", "cancel", "gate.as_ref()"]
    );
    assert_eq!(arguments("f(a, b), c"), ["f(a, b)", "c"]);
    assert_eq!(bracketed("x(\"(\", r#\")\"#, y)", 1), "\"(\", r#\")\"#, y");
}

#[test]
fn a_bracket_in_a_comment_leaves_a_test_module_where_it_ends() {
    // A bracket in a block comment or after code on a line inside a test module must not end
    // the module early or late and swallow the code after it.
    for module in [
        "#[cfg(test)]\n    mod tests {\n        /* { */\n    }",
        "#[cfg(test)]\n    mod tests {\n        let x = 1; // {\n    }",
        "#[cfg(test)]\n    mod tests {\n        /* } */ let y = '}';\n    }",
    ] {
        let code = format!(
            "mod outer {{\n    {module}\n    fn after_tests() {{ let h = json!({{ \"op\": \"relay\", \"on\": machine }}); }}\n}}\n"
        );
        let files = [("probe.rs".to_owned(), scanned(&code))];
        assert_eq!(
            relay_envelopes(&files),
            BTreeSet::from(["probe.rs::after_tests".to_owned()]),
            "{code}"
        );
        assert_eq!(
            json_built_with_on(&files),
            BTreeSet::from(["probe.rs::after_tests".to_owned()]),
            "{code}"
        );
    }
}

#[test]
fn a_test_module_mark_in_a_comment_or_a_string_hides_nothing() {
    // A test-module mark in a comment or a string is not a test module.
    for mark in [
        "/* #[cfg(test)] mod x { */",
        "// #[cfg(test)] mod x {",
        "let s = \"#[cfg(test)] mod x {\";",
    ] {
        let code = format!(
            "fn normal() {{\n    {mark}\n    let h = json!({{ \"op\": \"relay\" }});\n}}\n"
        );
        let files = [("probe.rs".to_owned(), scanned(&code))];
        assert_eq!(
            relay_envelopes(&files),
            BTreeSet::from(["probe.rs::normal".to_owned()]),
            "{code}"
        );
    }
}

#[test]
fn a_string_in_an_argument_list_neither_splits_nor_ends_it() {
    // Commas and brackets inside a string do not split or end an argument list.
    let files = [(
        "probe.rs".to_owned(),
        scanned(
            r#"
fn string_in_tools(s: &Session, cancel: CancellationToken) {
    s.tools(Some(Target::One("a)b,c".into())), cancel, None);
}
"#,
        ),
    )];
    assert_eq!(
        session_tools_with_on(&files),
        BTreeSet::from(["probe.rs::string_in_tools".to_owned()])
    );
    assert_eq!(
        arguments(r#""a)b,c", /* x, ( */ d"#),
        [r#""a)b,c""#, "/* x, ( */ d"]
    );
}

#[test]
fn a_json_key_set_after_its_object_is_built_is_seen() {
    // A key set by index or inserted after the object is built.
    let files = [(
        "probe.rs".to_owned(),
        scanned(
            r#"
fn by_index(machine: &str) {
    let mut envelope = json!({});
    envelope["op"] = json!("relay");
    envelope["on"] = json!(machine);
}
fn by_insert(map: &mut Map<String, Value>, machine: &str) {
    map.insert("op".to_owned(), json!("relay"));
    map.insert("on".into(), json!(machine));
}
fn only_read(envelope: &Value) -> bool {
    envelope["op"].is_string() || envelope["on"] == json!(null)
}
"#,
        ),
    )];
    assert_eq!(
        relay_envelopes(&files),
        BTreeSet::from([
            "probe.rs::by_index (op set later)".to_owned(),
            "probe.rs::by_insert (op set later)".to_owned(),
        ])
    );
    assert_eq!(
        json_built_with_on(&files),
        BTreeSet::from([
            "probe.rs::by_index".to_owned(),
            "probe.rs::by_insert".to_owned(),
        ])
    );
}

#[test]
fn session_tools_called_by_its_path_is_seen() {
    // `Session::tools` called by its path, with the receiver first.
    let files = [(
        "probe.rs".to_owned(),
        scanned(
            r#"
fn ufcs_tools(s: &Session, t: Target, cancel: CancellationToken) {
    Session::tools(s, Some(t), cancel, None);
}
fn ufcs_local(s: &Session, cancel: CancellationToken) {
    Session::tools(s, None, cancel, None);
}
"#,
        ),
    )];
    assert_eq!(
        session_tools_with_on(&files),
        BTreeSet::from(["probe.rs::ufcs_tools".to_owned()])
    );
}

#[test]
fn a_call_params_literal_is_seen_however_its_brace_is_spaced() {
    // A `CallParams` literal with no space, or a line break, before its brace; not the type an
    // `impl` or a return type names.
    let files = [(
        "probe.rs".to_owned(),
        scanned(
            r#"
fn compact(tool: String, target: Target) {
    let _p = CallParams{ tool, args: json!({}), as_principal: None, on: Some(target), hops: 0 };
}
fn broken(tool: String, target: Target) {
    let _p = legion_proto::CallParams
    { tool, on: Some(target) };
}
fn returned() -> CallParams { todo!() }
impl Clone for CallParams { fn clone(&self) -> Self { todo!() } }
"#,
        ),
    )];
    assert_eq!(
        calls_built_with_on(&files),
        BTreeSet::from([
            "probe.rs::broken".to_owned(),
            "probe.rs::compact".to_owned()
        ])
    );
}

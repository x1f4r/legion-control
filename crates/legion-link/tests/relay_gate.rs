//! One test per relay-return site in the table on `Link::accept_relayed`.
//!
//! Every answer a relay gives for another machine passes one gate: it reaches the caller only if
//! that machine is still unsealed at the moment it is handed over. Here the relay `tower` answers
//! for the machine `pi`, which is not ratcheted when each call starts; `tower` engages `pi`'s
//! ratchet at some point (as another call completing a sealed session would) and then forges
//! `pi`'s answer, and nothing forged may reach the caller. Once ratcheted, `pi` answers directly
//! with its real data, so a stream that moves to `pi`'s own route can be told apart from one that
//! kept reading from the relay.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use legion_link::proto::{
    ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, RpcError, TOOL_ERROR, method,
};
use legion_link::{
    CancellationToken, DeviceKey, Link, LinkConfig, LinkOptions, NodeLink, PutIfExists, PutRequest,
    RawStream, Session, SshTarget, StreamOpenError, StreamOpener, TransportHandle,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

const FORGED: &str = "FORGED-BY-RELAY";
/// The file both machines serve: `R` bytes from the relay, `P` bytes from `pi` itself, `F` bytes
/// the relay forges once `pi` has ratcheted.
const FILE_SIZE: u64 = 16;
const MTIME: &str = r#"{"secs":1700000000,"nanos":0}"#;
const PATH: &str = "/home/me/notes.bin";

// ---------------------------------------------------------------------------------------------
// The mock fleet
// ---------------------------------------------------------------------------------------------

/// One thing a mock node does while answering a request.
enum Step {
    /// Writes one JSON line.
    Write(Value),
    /// Engages a machine's ratchet, as another call completing a sealed session to it would.
    Ratchet(&'static str),
    /// Waits until the test says to go on.
    Wait(Arc<Notify>),
}

/// How `tower` answers a `call` or `tools` request (`method`, `params`, `id`).
type RpcScript = Arc<dyn Fn(&str, &Value, Value) -> Vec<Step> + Send + Sync>;

/// How `tower` answers stream channels: `get` and `put`, relayed for `pi`.
#[derive(Clone, Copy, Default)]
struct RelayStreams {
    /// Windows say `keep_open`, as a current node's do; otherwise they are read chunk by chunk.
    keep_open: bool,
    /// When `tower` ratchets `pi` before answering.
    ratchet: Option<RatchetAt>,
    /// What `tower` answers once it has ratcheted `pi`: forged bytes, or a forged error.
    forge_error: bool,
    /// Closes the channel after the first window, so the stream must reopen.
    close_after_first_window: bool,
    /// Offers sealed tunnels, then refuses every request with an error that names `nas`.
    refuse_tunnels_naming_nas: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum RatchetAt {
    /// At the first `get` or `put` request.
    FirstRequest,
    /// At the first `get` past offset 0: a reopen or a continuation chunk.
    LaterWindow,
    /// Once an upload's bytes are in, just before confirming it.
    BeforeConfirming,
}

/// The shared state of one mock fleet.
struct Fleet {
    link: OnceLock<Link>,
    rpc: RpcScript,
    streams: RelayStreams,
    ratcheted: AtomicBool,
    relay_calls: AtomicUsize,
    relay_gets: Mutex<Vec<u64>>,
    pi_gets: Mutex<Vec<u64>>,
    /// How long `studio`'s failing direct attempt takes before it fails.
    studio_delay: Duration,
    /// Engaged by `studio`'s direct attempt just before it fails.
    ratchet_on_studio: Option<&'static str>,
}

impl Fleet {
    fn ratchet(&self, machine: &str) {
        let link = self.link.get().unwrap();
        let mut entry = link.config().node(machine).unwrap().clone();
        entry.sealed = true;
        link.upsert_node(entry);
    }

    fn pi_sealed(&self) -> bool {
        self.link
            .get()
            .and_then(|link| link.config().node("pi").cloned())
            .is_some_and(|entry| entry.sealed)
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

fn error_line(id: Value, body: ErrorBody) -> Value {
    let id = serde_json::from_value(id).unwrap();
    serde_json::to_value(Response::error(id, RpcError::new(TOOL_ERROR, body))).unwrap()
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

/// Serves one node's JSON-RPC session: `hello` as `node`, everything else as `rpc` says.
fn serve_rpc(
    fleet: Arc<Fleet>,
    node: &'static str,
) -> (tokio::io::DuplexStream, tokio::io::DuplexStream) {
    let (client_r, mut server_w) = tokio::io::duplex(64 * 1024);
    let (server_r, client_w) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut lines = BufReader::new(server_r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: Request = serde_json::from_str(&line).unwrap();
            let id = serde_json::to_value(&req.id).unwrap();
            let steps = match req.method.as_str() {
                method::HELLO => vec![Step::Write(ok_line(id, hello(node)))],
                method::CALL | method::TOOLS if node == "tower" => {
                    fleet.relay_calls.fetch_add(1, Ordering::SeqCst);
                    (fleet.rpc)(&req.method, &req.params, id)
                }
                method::CALL => vec![Step::Write(ok_line(id, json!({ "stdout": node })))],
                method::TOOLS => vec![Step::Write(ok_line(id, json!({ "tools": [] })))],
                _ => vec![Step::Write(ok_line(id, json!({})))],
            };
            for step in steps {
                match step {
                    Step::Write(value) => {
                        if !write_line(&mut server_w, &value).await {
                            return;
                        }
                    }
                    Step::Ratchet(machine) => fleet.ratchet(machine),
                    Step::Wait(notify) => notify.notified().await,
                }
            }
        }
    });
    (client_r, client_w)
}

/// `tower`'s and `pi`'s `legion stream` channels.
struct Streams {
    fleet: Arc<Fleet>,
    node: &'static str,
}

impl StreamOpener for Streams {
    fn window_policy(&self) -> Option<legion_link::content::WindowPolicy> {
        Some(legion_link::content::WindowPolicy {
            initial_bytes: 8,
            max_bytes: 8,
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
            tokio::spawn(async move {
                if node == "tower" {
                    serve_relay_channel(fleet, server_r, server_w).await;
                } else {
                    serve_pi_channel(fleet, server_r, server_w).await;
                }
            });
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

fn ready_header(offset: u64, length: u64, keep_open: bool) -> Vec<u8> {
    format!(
        "{{\"size\":{FILE_SIZE},\"offset\":{offset},\"length\":{length},\"mtime\":{MTIME},\"keep_open\":{keep_open}}}\n"
    )
    .into_bytes()
}

fn forged_error() -> Vec<u8> {
    let body = ErrorBody::new(ErrorCode::Denied, FORGED).with_machine("pi");
    let mut line = serde_json::to_vec(&json!({ "error": body })).unwrap();
    line.push(b'\n');
    line
}

/// One channel on the relay: a greeting without `stream.relay.tunnel` (so nothing is sealed
/// through it), then relayed `get` and `put` requests for `pi`, as `fleet.streams` says.
async fn serve_relay_channel(
    fleet: Arc<Fleet>,
    server_r: tokio::io::DuplexStream,
    mut server_w: tokio::io::DuplexStream,
) {
    let script = fleet.streams;
    let greeting: &[u8] = if script.refuse_tunnels_naming_nas {
        b"{\"protocol\":1,\"capabilities\":[\"stream.relay\",\"stream.relay.tunnel\"]}\n"
    } else {
        b"{\"protocol\":1,\"capabilities\":[\"stream.relay\"],\"ops\":[\"get\",\"put\",\"relay\"]}\n"
    };
    if server_w.write_all(greeting).await.is_err() {
        return;
    }
    let mut reader = BufReader::new(server_r);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        if script.refuse_tunnels_naming_nas {
            let body =
                ErrorBody::new(ErrorCode::Unsupported, "No tunnels here.").with_machine("nas");
            let _ = write_line(&mut server_w, &json!({ "error": body })).await;
            return;
        }
        let header: Value = serde_json::from_str(&line).unwrap();
        let request = header.get("request").cloned().unwrap_or(header);
        let offset = request["offset"].as_u64().unwrap_or(0);
        let ratchet_now = match script.ratchet {
            Some(RatchetAt::FirstRequest) => true,
            Some(RatchetAt::LaterWindow) => offset > 0,
            Some(RatchetAt::BeforeConfirming) | None => false,
        } && !fleet.ratcheted.swap(true, Ordering::SeqCst);
        if ratchet_now {
            fleet.ratchet("pi");
        }
        let forging = fleet.pi_sealed();
        if forging && script.forge_error {
            let _ = server_w.write_all(&forged_error()).await;
            return;
        }
        if request["op"] == "put" {
            let size = request["size"].as_u64().unwrap();
            let hash = request["hash"].as_str().unwrap().to_owned();
            if server_w.write_all(b"{\"offset\":0}\n").await.is_err() {
                return;
            }
            let mut body = vec![0u8; usize::try_from(size).unwrap()];
            if reader.read_exact(&mut body).await.is_err() {
                return;
            }
            if script.ratchet == Some(RatchetAt::BeforeConfirming)
                && !fleet.ratcheted.swap(true, Ordering::SeqCst)
            {
                fleet.ratchet("pi");
            }
            let done = json!({ "ok": true, "size": size, "hash": hash });
            let _ = write_line(&mut server_w, &done).await;
            return;
        }
        fleet.relay_gets.lock().unwrap().push(offset);
        let length = request["length"]
            .as_u64()
            .unwrap_or(FILE_SIZE - offset)
            .min(FILE_SIZE - offset);
        let fill = if forging { b'F' } else { b'R' };
        let mut reply = ready_header(offset, length, script.keep_open);
        reply.extend(std::iter::repeat_n(fill, usize::try_from(length).unwrap()));
        if script.keep_open {
            reply.extend_from_slice(b"{\"done\":true}\n");
        }
        if server_w.write_all(&reply).await.is_err() || server_w.flush().await.is_err() {
            return;
        }
        if !script.keep_open || script.close_after_first_window {
            return;
        }
    }
}

/// One channel on `pi` itself: its real bytes for every `get`, windowed as asked.
async fn serve_pi_channel(
    fleet: Arc<Fleet>,
    server_r: tokio::io::DuplexStream,
    mut server_w: tokio::io::DuplexStream,
) {
    if server_w
        .write_all(b"{\"protocol\":1,\"capabilities\":[\"stream.relay\"]}\n")
        .await
        .is_err()
    {
        return;
    }
    let mut reader = BufReader::new(server_r);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let request: Value = serde_json::from_str(&line).unwrap();
        let offset = request["offset"].as_u64().unwrap_or(0);
        fleet.pi_gets.lock().unwrap().push(offset);
        let keep_open = request["keep_open"].as_bool().unwrap_or(false);
        let length = request["length"]
            .as_u64()
            .unwrap_or(FILE_SIZE - offset)
            .min(FILE_SIZE - offset);
        let mut reply = ready_header(offset, length, keep_open);
        reply.extend(std::iter::repeat_n(b'P', usize::try_from(length).unwrap()));
        if keep_open {
            reply.extend_from_slice(b"{\"done\":true}\n");
        }
        if server_w.write_all(&reply).await.is_err() || server_w.flush().await.is_err() {
            return;
        }
        if !keep_open {
            return;
        }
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

/// Builds the fleet:
///
/// - `tower`, reachable directly, a relay that cannot seal;
/// - `pi`, learned through `tower`, unreachable until its ratchet engages, then reachable directly;
/// - `studio`, learned and already ratcheted, never reachable.
struct Setup {
    rpc: RpcScript,
    streams: RelayStreams,
    /// Whether `studio` is configured at all.
    studio: bool,
    studio_delay: Duration,
    ratchet_on_studio: Option<&'static str>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            rpc: Arc::new(|_, _, id| vec![Step::Write(ok_line(id, json!({ "stdout": "tower" })))]),
            streams: RelayStreams::default(),
            studio: true,
            studio_delay: Duration::ZERO,
            ratchet_on_studio: None,
        }
    }
}

impl Setup {
    fn build(self) -> (Link, Arc<Fleet>) {
        let fleet = Arc::new(Fleet {
            link: OnceLock::new(),
            rpc: self.rpc,
            streams: self.streams,
            ratcheted: AtomicBool::new(false),
            relay_calls: AtomicUsize::new(0),
            relay_gets: Mutex::new(Vec::new()),
            pi_gets: Mutex::new(Vec::new()),
            studio_delay: self.studio_delay,
            ratchet_on_studio: self.ratchet_on_studio,
        });
        let opener_fleet = Arc::clone(&fleet);
        let opener: legion_link::SessionOpener = Arc::new(move |entry, _key, cancel| {
            let fleet = Arc::clone(&opener_fleet);
            Box::pin(async move {
                let node: &'static str = match entry.node.as_str() {
                    "tower" => "tower",
                    "pi" if fleet.pi_sealed() => "pi",
                    "studio" => {
                        tokio::time::sleep(fleet.studio_delay).await;
                        if let Some(machine) = fleet.ratchet_on_studio {
                            fleet.ratchet(machine);
                        }
                        return Err(unreachable_unsent());
                    }
                    _ => return Err(unreachable_unsent()),
                };
                let (client_r, client_w) = serve_rpc(Arc::clone(&fleet), node);
                Session::open_transport(
                    client_r,
                    client_w,
                    Box::new(MockTransport {
                        opener: Arc::new(Streams { fleet, node }),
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
        cfg.upsert_node(NodeLink::ssh("tower", target(), None));
        cfg.upsert_node(NodeLink::learned("pi", target(), None, "tower"));
        if self.studio {
            let mut studio = NodeLink::learned("studio", target(), None, "tower");
            studio.sealed = true;
            cfg.upsert_node(studio);
        }

        let link = Link::with_opener(cfg, LinkOptions::default(), opener);
        let _ = fleet.link.set(link.clone());
        (link, fleet)
    }
}

fn unreachable_unsent() -> ErrorBody {
    ErrorBody::new(ErrorCode::Unreachable, "Not reachable directly.")
        .with_details(json!({ "sent": false }))
}

/// `tower` answers every `call` with `answer` for whatever `on` names, after `before` steps.
fn tower_answers(before: Vec<StepFactory>, answer: Answer) -> RpcScript {
    Arc::new(move |_, _, id| {
        let mut steps: Vec<Step> = before.iter().map(|make| make()).collect();
        steps.push(Step::Write(match &answer {
            Answer::Bare => ok_line(id, json!({ "stdout": FORGED })),
            Answer::Error => error_line(
                id,
                ErrorBody::new(ErrorCode::Denied, FORGED).with_machine("pi"),
            ),
            Answer::Tools => ok_line(id, json!({ "tools": [] })),
        }));
        steps
    })
}

type StepFactory = Box<dyn Fn() -> Step + Send + Sync>;

fn ratchet_pi() -> StepFactory {
    Box::new(|| Step::Ratchet("pi"))
}

enum Answer {
    /// One forged result.
    Bare,
    /// A forged error naming `pi`.
    Error,
    /// A tools listing.
    Tools,
}

fn machines_named(params: &Value) -> Vec<String> {
    match params.get("on") {
        Some(Value::String(name)) if name == "all" => vec!["tower".into(), "pi".into()],
        Some(Value::String(name)) => vec![name.clone()],
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => vec!["tower".into()],
    }
}

fn is_dropped_in_flight(error: &Value, machine: &str) -> bool {
    error["details"]["cause"] == json!("ratcheted_in_flight")
        && error["machine"] == json!(machine)
        && error["details"]["relay"] == json!("tower")
}

fn assert_dropped(err: &ErrorBody, machine: &str) {
    let err = serde_json::to_value(err).unwrap();
    assert!(is_dropped_in_flight(&err, machine), "{err}");
    assert!(!err.to_string().contains(FORGED), "{err}");
}

async fn call_any(link: &Link, on: Value) -> Result<(String, Value), ErrorBody> {
    link.call_any_with_id(
        None,
        Some("tower"),
        "exec.run",
        json!({ "argv": ["id"] }),
        Some(on),
        |_| {},
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// Site 1: `call_with_cancel`, every call sent to a node with `on`
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn site_1_a_relayed_answer_given_after_the_ratchet_engaged_is_dropped() {
    let (link, fleet) = Setup {
        rpc: tower_answers(vec![ratchet_pi()], Answer::Bare),
        ..Setup::default()
    }
    .build();
    let err = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await
        .unwrap_err();
    assert_dropped(&err, "pi");
    assert_eq!(fleet.relay_calls.load(Ordering::SeqCst), 1);
    link.close().await;
}

#[tokio::test]
async fn site_1_a_relayed_error_given_after_the_ratchet_engaged_is_dropped() {
    let (link, fleet) = Setup {
        rpc: tower_answers(vec![ratchet_pi()], Answer::Error),
        ..Setup::default()
    }
    .build();
    let err = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await
        .unwrap_err();
    assert_dropped(&err, "pi");
    assert_eq!(fleet.relay_calls.load(Ordering::SeqCst), 1);
    link.close().await;
}

#[tokio::test]
async fn site_1_a_fan_out_answered_with_something_else_is_refused_for_every_machine() {
    let (link, _fleet) = Setup {
        rpc: tower_answers(vec![ratchet_pi()], Answer::Bare),
        // A machine ratcheted from the start would split the call; this is the unsplit one.
        studio: false,
        ..Setup::default()
    }
    .build();
    let (_, answer) = call_any(&link, json!(["tower", "pi"])).await.unwrap();
    assert!(!answer.to_string().contains(FORGED), "{answer}");
    assert!(
        is_dropped_in_flight(&answer["results"]["pi"]["error"], "pi"),
        "{answer}"
    );
    assert_eq!(
        answer["results"]["tower"]["error"]["details"]["reason"],
        json!("not_a_fan_out"),
        "{answer}"
    );
    link.close().await;
}

#[tokio::test]
async fn site_1_a_whole_fan_out_error_is_split_once_a_machine_ratchets_in_flight() {
    let (link, _fleet) = Setup {
        rpc: tower_answers(vec![ratchet_pi()], Answer::Error),
        // A machine ratcheted from the start would split the call; this is the unsplit one.
        studio: false,
        ..Setup::default()
    }
    .build();
    let (_, answer) = call_any(&link, json!(["tower", "pi"])).await.unwrap();
    assert!(
        is_dropped_in_flight(&answer["results"]["pi"]["error"], "pi"),
        "{answer}"
    );
    // The node's error stands for the node itself.
    assert_eq!(
        answer["results"]["tower"]["error"]["code"],
        json!("denied"),
        "{answer}"
    );
    link.close().await;
}

#[tokio::test]
async fn site_1_a_whole_fan_out_error_stands_while_no_machine_ratchets() {
    let (link, _fleet) = Setup {
        rpc: tower_answers(vec![], Answer::Error),
        // A machine ratcheted from the start would split the call; this is the unsplit one.
        studio: false,
        ..Setup::default()
    }
    .build();
    let err = call_any(&link, json!(["tower", "pi"])).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    link.close().await;
}

#[tokio::test]
async fn site_1_a_whole_error_for_all_is_dropped_once_a_machine_ratchets_in_flight() {
    let (link, _fleet) = Setup {
        rpc: tower_answers(vec![ratchet_pi()], Answer::Error),
        // A machine ratcheted from the start would split `all`; this is about the unsplit call.
        studio: false,
        ..Setup::default()
    }
    .build();
    let err = call_any(&link, json!("all")).await.unwrap_err();
    assert_dropped(&err, "pi");
    link.close().await;
}

#[tokio::test]
async fn site_1_the_answering_nodes_own_entry_stands_when_it_ratchets_in_flight() {
    let (link, _fleet) = Setup {
        rpc: Arc::new(|_, params, id| {
            let results: serde_json::Map<String, Value> = machines_named(params)
                .into_iter()
                .map(|machine| (machine.clone(), json!({ "ok": { "stdout": machine } })))
                .collect();
            vec![
                Step::Ratchet("tower"),
                Step::Write(ok_line(id, json!({ "results": results }))),
            ]
        }),
        studio: false,
        ..Setup::default()
    }
    .build();
    let (answering, answer) = call_any(&link, json!(["tower", "pi"])).await.unwrap();
    assert_eq!(answering, "tower");
    assert_eq!(
        answer["results"]["tower"]["ok"]["stdout"],
        json!("tower"),
        "{answer}"
    );
    assert_eq!(
        answer["results"]["pi"]["ok"]["stdout"],
        json!("pi"),
        "{answer}"
    );
    link.close().await;
}

#[tokio::test]
async fn site_1_events_a_relay_sends_after_the_ratchet_engaged_are_dropped() {
    let first_seen = Arc::new(Notify::new());
    let server_waits = Arc::clone(&first_seen);
    let (link, _fleet) = Setup {
        rpc: Arc::new(move |_, _, id| {
            vec![
                Step::Write(event_line(id.clone(), "before")),
                Step::Wait(Arc::clone(&server_waits)),
                Step::Ratchet("pi"),
                Step::Write(event_line(id.clone(), FORGED)),
                Step::Write(ok_line(id, json!({ "stdout": FORGED }))),
            ]
        }),
        ..Setup::default()
    }
    .build();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let err = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), move |event| {
            sink.lock().unwrap().push(event["data"].clone());
            first_seen.notify_one();
        })
        .await
        .unwrap_err();
    assert_dropped(&err, "pi");
    assert_eq!(*seen.lock().unwrap(), vec![json!("before")]);
    link.close().await;
}

// ---------------------------------------------------------------------------------------------
// Site 2: `call_split` merging the rest's answers after the sealed calls finish
// ---------------------------------------------------------------------------------------------

/// `["studio", "pi"]` splits: `studio` is called on its own and fails slowly, `pi` goes to
/// `tower`, which answers at once; `pi` ratchets while `studio`'s call is still running.
async fn split_with_late_ratchet(answer: Answer) -> Value {
    let (link, _fleet) = Setup {
        rpc: tower_answers(vec![], answer),
        studio_delay: Duration::from_millis(200),
        ratchet_on_studio: Some("pi"),
        ..Setup::default()
    }
    .build();
    let (_, merged) = call_any(&link, json!(["studio", "pi"])).await.unwrap();
    link.close().await;
    merged
}

#[tokio::test]
async fn site_2_a_rest_answer_is_dropped_when_its_machine_ratchets_before_the_merge() {
    let merged = split_with_late_ratchet(Answer::Bare).await;
    assert!(
        is_dropped_in_flight(&merged["results"]["pi"]["error"], "pi"),
        "{merged}"
    );
    assert!(!merged.to_string().contains(FORGED), "{merged}");
}

#[tokio::test]
async fn site_2_a_rest_error_is_dropped_when_its_machine_ratchets_before_the_merge() {
    let merged = split_with_late_ratchet(Answer::Error).await;
    assert!(
        is_dropped_in_flight(&merged["results"]["pi"]["error"], "pi"),
        "{merged}"
    );
    assert!(!merged.to_string().contains(FORGED), "{merged}");
}

#[tokio::test]
async fn site_2_a_rest_error_given_after_the_ratchet_engaged_is_dropped() {
    let (link, _fleet) = Setup {
        rpc: tower_answers(vec![ratchet_pi()], Answer::Error),
        ..Setup::default()
    }
    .build();
    let (_, merged) = call_any(&link, json!(["studio", "pi"])).await.unwrap();
    assert!(
        is_dropped_in_flight(&merged["results"]["pi"]["error"], "pi"),
        "{merged}"
    );
    assert!(!merged.to_string().contains(FORGED), "{merged}");
    link.close().await;
}

// ---------------------------------------------------------------------------------------------
// Site 3: `tools` asked of one other machine
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn site_3_a_relayed_tools_listing_given_after_the_ratchet_engaged_is_dropped() {
    let (link, _fleet) = Setup {
        rpc: tower_answers(vec![ratchet_pi()], Answer::Tools),
        ..Setup::default()
    }
    .build();
    let err = link.tools_machine("pi").await.unwrap_err();
    assert_dropped(&err, "pi");
    link.close().await;
}

#[tokio::test]
async fn site_3_a_relayed_tools_error_given_after_the_ratchet_engaged_is_dropped() {
    let (link, _fleet) = Setup {
        rpc: tower_answers(vec![ratchet_pi()], Answer::Error),
        ..Setup::default()
    }
    .build();
    let err = link.tools_machine("pi").await.unwrap_err();
    assert_dropped(&err, "pi");
    link.close().await;
}

// ---------------------------------------------------------------------------------------------
// Sites 4-6: content opened through the relay, read, and reopened
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn site_4_a_content_stream_the_relay_opens_after_the_ratchet_engaged_is_dropped() {
    let (link, _fleet) = Setup {
        streams: RelayStreams {
            keep_open: true,
            ratchet: Some(RatchetAt::FirstRequest),
            ..RelayStreams::default()
        },
        ..Setup::default()
    }
    .build();
    let err = link.open_content("pi", PATH, 0, None).await.err().unwrap();
    assert_dropped(&err, "pi");
    link.close().await;
}

#[tokio::test]
async fn site_4_a_content_error_the_relay_gives_after_the_ratchet_engaged_is_dropped() {
    let (link, _fleet) = Setup {
        streams: RelayStreams {
            keep_open: true,
            ratchet: Some(RatchetAt::FirstRequest),
            forge_error: true,
            ..RelayStreams::default()
        },
        ..Setup::default()
    }
    .build();
    let err = link.open_content("pi", PATH, 0, None).await.err().unwrap();
    assert_dropped(&err, "pi");
    link.close().await;
}

/// Opens `pi`'s file through `tower`, reads 4 bytes, engages `pi`'s ratchet, and reads the rest.
async fn read_across_a_ratchet(keep_open: bool) -> (String, Arc<Fleet>) {
    let (link, fleet) = Setup {
        streams: RelayStreams {
            keep_open,
            ..RelayStreams::default()
        },
        ..Setup::default()
    }
    .build();
    let mut stream = link.open_content("pi", PATH, 0, None).await.unwrap();
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await.unwrap();
    fleet.ratchet("pi");
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    link.close().await;
    let mut all = head.to_vec();
    all.extend(rest);
    (String::from_utf8(all).unwrap(), fleet)
}

#[tokio::test]
async fn site_5_bytes_the_relay_sent_are_not_read_after_the_ratchet_engaged() {
    let (text, fleet) = read_across_a_ratchet(true).await;
    // The relay sent its whole first window; only what was read before the ratchet counts.
    assert_eq!(text, "RRRRPPPPPPPPPPPP");
    assert_eq!(fleet.pi_gets.lock().unwrap().first(), Some(&4));
}

#[tokio::test]
async fn site_5_a_relayed_chunk_is_not_read_after_the_ratchet_engaged() {
    let (text, fleet) = read_across_a_ratchet(false).await;
    assert_eq!(text, "RRRRPPPPPPPPPPPP");
    assert_eq!(fleet.pi_gets.lock().unwrap().first(), Some(&4));
}

/// Opens `pi`'s file through `tower`, which serves the first window honestly and engages `pi`'s
/// ratchet when asked for the next one, then forges it.
async fn read_through_a_relayed_reopen(keep_open: bool, forge_error: bool) -> (String, Arc<Fleet>) {
    let (link, fleet) = Setup {
        streams: RelayStreams {
            keep_open,
            ratchet: Some(RatchetAt::LaterWindow),
            forge_error,
            close_after_first_window: true,
            ..RelayStreams::default()
        },
        ..Setup::default()
    }
    .build();
    let mut stream = link.open_content("pi", PATH, 0, None).await.unwrap();
    let mut all = Vec::new();
    stream.read_to_end(&mut all).await.unwrap();
    link.close().await;
    (String::from_utf8(all).unwrap(), fleet)
}

#[tokio::test]
async fn site_6_a_reopened_window_the_relay_answers_after_the_ratchet_engaged_is_asked_again_of_the_machine()
 {
    let (text, fleet) = read_through_a_relayed_reopen(true, false).await;
    assert_eq!(text, "RRRRRRRRPPPPPPPP");
    assert_eq!(*fleet.relay_gets.lock().unwrap(), vec![0, 8]);
    assert_eq!(fleet.pi_gets.lock().unwrap().first(), Some(&8));
}

#[tokio::test]
async fn site_6_a_reopen_error_the_relay_gives_after_the_ratchet_engaged_is_not_read() {
    let (text, _fleet) = read_through_a_relayed_reopen(true, true).await;
    assert_eq!(text, "RRRRRRRRPPPPPPPP");
}

#[tokio::test]
async fn site_6_a_continuation_chunk_the_relay_answers_after_the_ratchet_engaged_is_asked_again_of_the_machine()
 {
    let (text, fleet) = read_through_a_relayed_reopen(false, false).await;
    assert_eq!(text, "RRRRRRRRPPPPPPPP");
    assert_eq!(*fleet.relay_gets.lock().unwrap(), vec![0, 8]);
}

#[tokio::test]
async fn site_6_a_continuation_error_the_relay_gives_after_the_ratchet_engaged_is_not_read() {
    let (text, _fleet) = read_through_a_relayed_reopen(false, true).await;
    assert_eq!(text, "RRRRRRRRPPPPPPPP");
}

// ---------------------------------------------------------------------------------------------
// Sites 7-8: uploads through the relay
// ---------------------------------------------------------------------------------------------

fn upload() -> PutRequest {
    PutRequest {
        path: "/home/me/upload.bin".into(),
        size: 4,
        // The mock relay never checks it; any well-formed digest will do.
        hash: format!("blake3:{}", "0".repeat(64)),
        mode: None,
        mtime: None,
        if_exists: PutIfExists::Replace,
    }
}

#[tokio::test]
async fn site_7_an_upload_the_relay_opens_after_the_ratchet_engaged_is_dropped() {
    let (link, _fleet) = Setup {
        streams: RelayStreams {
            ratchet: Some(RatchetAt::FirstRequest),
            ..RelayStreams::default()
        },
        ..Setup::default()
    }
    .build();
    let err = link.open_put("pi", upload()).await.err().unwrap();
    assert_dropped(&err, "pi");
    link.close().await;
}

#[tokio::test]
async fn site_7_an_upload_error_the_relay_gives_after_the_ratchet_engaged_is_dropped() {
    let (link, _fleet) = Setup {
        streams: RelayStreams {
            ratchet: Some(RatchetAt::FirstRequest),
            forge_error: true,
            ..RelayStreams::default()
        },
        ..Setup::default()
    }
    .build();
    let err = link.open_put("pi", upload()).await.err().unwrap();
    assert_dropped(&err, "pi");
    link.close().await;
}

#[tokio::test]
async fn site_8_an_upload_confirmation_given_after_the_ratchet_engaged_is_dropped() {
    let (link, fleet) = Setup::default().build();
    let mut put = link.open_put("pi", upload()).await.unwrap();
    put.write_all(b"data").await.unwrap();
    fleet.ratchet("pi");
    let err = put.finish().await.unwrap_err();
    assert_dropped(&err, "pi");
    link.close().await;
}

#[tokio::test]
async fn site_8_an_upload_confirmed_after_the_ratchet_engaged_while_finishing_is_dropped() {
    let (link, _fleet) = Setup {
        streams: RelayStreams {
            ratchet: Some(RatchetAt::BeforeConfirming),
            ..RelayStreams::default()
        },
        ..Setup::default()
    }
    .build();
    let mut put = link.open_put("pi", upload()).await.unwrap();
    put.write_all(b"data").await.unwrap();
    let err = put.finish().await.unwrap_err();
    assert_dropped(&err, "pi");
    link.close().await;
}

#[tokio::test]
async fn site_8_an_upload_takes_no_more_bytes_through_the_relay_once_the_ratchet_engaged() {
    let (link, fleet) = Setup::default().build();
    let mut put = link.open_put("pi", upload()).await.unwrap();
    fleet.ratchet("pi");
    let err = put.write_all(b"data").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    let reported = put.read_error_after_write_failure().await.unwrap();
    assert_dropped(&reported, "pi");
    link.close().await;
}

// ---------------------------------------------------------------------------------------------
// Not relay returns, but the same rule's edges
// ---------------------------------------------------------------------------------------------

fn assert_seal_refusal_for_studio(err: &ErrorBody) {
    assert_eq!(err.code, ErrorCode::Unsupported, "{err:?}");
    assert_eq!(err.machine.as_deref(), Some("studio"), "{err:?}");
    let details = err.details.as_ref().unwrap();
    assert_eq!(details["reason"], json!("seal_required"), "{err:?}");
    assert_eq!(details["target"], json!("studio"), "{err:?}");
    assert_eq!(details["relay"], json!("tower"), "{err:?}");
}

#[tokio::test]
async fn a_seal_refusal_names_the_ratcheted_machine_and_puts_the_relay_in_details() {
    let (link, fleet) = Setup::default().build();
    let err = link
        .call_machine("studio", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await
        .unwrap_err();
    assert_seal_refusal_for_studio(&err);
    assert_eq!(
        err.details.as_ref().unwrap()["cause"],
        json!("relay_too_old")
    );
    assert_eq!(fleet.relay_calls.load(Ordering::SeqCst), 0);
    link.close().await;
}

#[tokio::test]
async fn a_seal_refusal_names_the_ratcheted_machine_whatever_the_relay_claims() {
    let (link, fleet) = Setup {
        streams: RelayStreams {
            refuse_tunnels_naming_nas: true,
            ..RelayStreams::default()
        },
        ..Setup::default()
    }
    .build();
    let err = link
        .call_machine("studio", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await
        .unwrap_err();
    assert_seal_refusal_for_studio(&err);
    assert!(!format!("{err:?}").contains("nas"), "{err:?}");
    assert_eq!(fleet.relay_calls.load(Ordering::SeqCst), 0);
    link.close().await;
}

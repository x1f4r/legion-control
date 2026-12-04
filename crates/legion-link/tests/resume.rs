//! Content reads around a suspended app, with paused time.
//!
//! A phone app is frozen in the background while the clock keeps running. A `get` that was waiting
//! for its reply when that happened must not fail the moment the app comes back, and a session
//! opened before the app was frozen must not be trusted afterwards. Only a `get`, which changes
//! nothing, is ever asked again, only once, and only when this device itself saw that it slept.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use legion_link::proto::{
    ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, VERSION, method,
};
use legion_link::{
    CancellationToken, Link, LinkConfig, LinkOptions, NodeLink, NodeOrigin, OpenError, PutIfExists,
    PutRequest, RawStream, Session, SessionOpener, SshTarget, StreamOpenError, StreamOpener,
    TransportHandle,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

const PATH: &str = "/home/me/Pictures/cat.png";
const SIZE: u64 = 1234;
const GET_TIMED_OUT: &str = "Timed out waiting for tower to answer stream get after 10s.";

/// How a session's `legion stream` channels answer a `get`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// At once.
    Now,
    /// Only once the test releases the reply (it arrives while the app is frozen and is read in
    /// on resume).
    OnRelease,
    /// Never: the connection was dropped while the app was frozen.
    Never,
}

/// A fake machine named `tower`, counting the sessions opened to it and closed, the `call`s and
/// `put`s it received, and answering each session's `get`s as `answers` says for that session (by
/// opening order, the last entry repeating).
struct Machine {
    answers: Vec<Answer>,
    opens: AtomicUsize,
    closes: Arc<AtomicUsize>,
    release: Arc<Notify>,
    /// Session index each received `get` header arrived on.
    headers: mpsc::UnboundedSender<usize>,
    calls: Arc<AtomicUsize>,
    /// When set, each `call` is answered only once the test lets one go.
    hold_calls: bool,
    calls_release: Arc<Notify>,
    puts: Arc<AtomicUsize>,
    /// When set, the first open, once its session is up, says so on `opening` and then waits for
    /// `open_release` before handing it over.
    hold_first_open: bool,
    opening: Arc<Notify>,
    open_release: Arc<Notify>,
    /// How long closing each session takes, as an SSH connection may wait out its close grace.
    close_takes: std::sync::Mutex<Duration>,
    /// When set, this token is cancelled as soon as a `get`'s channel is let go, which a read
    /// that gives up does only after it has found whether it slept.
    cancel_on_give_up: Arc<std::sync::Mutex<Option<CancellationToken>>>,
}

impl Machine {
    fn new(answers: Vec<Answer>) -> (Arc<Self>, mpsc::UnboundedReceiver<usize>) {
        Self::with(answers, false, false)
    }

    fn with(
        answers: Vec<Answer>,
        hold_calls: bool,
        hold_first_open: bool,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<usize>) {
        let (headers, seen) = mpsc::unbounded_channel();
        let machine = Arc::new(Machine {
            answers,
            opens: AtomicUsize::new(0),
            closes: Arc::new(AtomicUsize::new(0)),
            release: Arc::new(Notify::new()),
            headers,
            calls: Arc::new(AtomicUsize::new(0)),
            hold_calls,
            calls_release: Arc::new(Notify::new()),
            puts: Arc::new(AtomicUsize::new(0)),
            hold_first_open,
            opening: Arc::new(Notify::new()),
            open_release: Arc::new(Notify::new()),
            close_takes: std::sync::Mutex::new(Duration::ZERO),
            cancel_on_give_up: Arc::default(),
        });
        (machine, seen)
    }

    fn link(self: &Arc<Self>) -> Link {
        let machine = Arc::clone(self);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let machine = Arc::clone(&machine);
            Box::pin(async move {
                let index = machine.opens.fetch_add(1, Ordering::SeqCst);
                let answer = *machine
                    .answers
                    .get(index)
                    .or(machine.answers.last())
                    .unwrap();
                let (client_in, server_out) = tokio::io::duplex(16 * 1024);
                let (server_in, client_out) = tokio::io::duplex(16 * 1024);
                tokio::spawn(serve_rpc(
                    entry.node.clone(),
                    server_in,
                    server_out,
                    Arc::clone(&machine.calls),
                    machine
                        .hold_calls
                        .then(|| Arc::clone(&machine.calls_release)),
                ));
                let transport = FakeTransport {
                    streams: Some(Arc::new(FakeStreams {
                        session: index,
                        answer,
                        release: Arc::clone(&machine.release),
                        headers: machine.headers.clone(),
                        puts: Arc::clone(&machine.puts),
                        cancel_on_give_up: Arc::clone(&machine.cancel_on_give_up),
                    })),
                    closes: Arc::clone(&machine.closes),
                    close_takes: *machine.close_takes.lock().unwrap(),
                };
                let session = Session::open_transport(
                    client_in,
                    client_out,
                    Box::new(transport),
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
                .map_err(|err| err.into_error())?;
                if index == 0 && machine.hold_first_open {
                    machine.opening.notify_one();
                    machine.open_release.notified().await;
                }
                Ok(session)
            })
        });
        Link::with_opener(
            LinkConfig {
                nodes: vec![NodeLink::local("tower", "legion")],
                ..LinkConfig::default()
            },
            LinkOptions::default(),
            opener,
        )
    }

    fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    fn closes(&self) -> usize {
        self.closes.load(Ordering::SeqCst)
    }
}

fn hello(node: &str) -> Value {
    serde_json::to_value(HelloResult {
        node: node.to_owned(),
        node_explicit: None,
        node_id: None,
        version: VERSION.to_owned(),
        build: None,
        protocol: PROTOCOL,
        os: "linux".to_owned(),
        arch: "x86_64".to_owned(),
        systems: vec![],
        system: None,
        boot_id: None,
    })
    .unwrap()
}

async fn write_reply(out: &tokio::sync::Mutex<DuplexStream>, reply: &Response) -> bool {
    let text = format!("{}\n", serde_json::to_string(reply).unwrap());
    out.lock().await.write_all(text.as_bytes()).await.is_ok()
}

/// Plays a node's RPC pipe: answers `hello`, counts each `call` and answers it at once or, with
/// `calls_release`, once the test lets it go, and answers anything else with an empty object.
async fn serve_rpc(
    node: String,
    server_in: DuplexStream,
    server_out: DuplexStream,
    calls: Arc<AtomicUsize>,
    calls_release: Option<Arc<Notify>>,
) {
    let out = Arc::new(tokio::sync::Mutex::new(server_out));
    let mut lines = BufReader::new(server_in).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let req: Request = serde_json::from_str(&line).unwrap();
        let reply = match req.method.as_str() {
            method::HELLO => Response::ok(req.id, hello(&node)),
            method::CALL => {
                calls.fetch_add(1, Ordering::SeqCst);
                let reply = Response::ok(req.id, json!({ "ok": true }));
                if let Some(release) = &calls_release {
                    let release = Arc::clone(release);
                    let out = Arc::clone(&out);
                    tokio::spawn(async move {
                        release.notified().await;
                        write_reply(&out, &reply).await;
                    });
                    continue;
                }
                reply
            }
            _ => Response::ok(req.id, json!({})),
        };
        if !write_reply(&out, &reply).await {
            return;
        }
    }
}

struct FakeTransport {
    streams: Option<Arc<dyn StreamOpener>>,
    closes: Arc<AtomicUsize>,
    close_takes: Duration,
}

impl TransportHandle for FakeTransport {
    fn collect_exit_info(
        &mut self,
        _: Duration,
    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
        Box::pin(async { (Some(0), String::new()) })
    }

    fn close(self: Box<Self>, _: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.closes.fetch_add(1, Ordering::SeqCst);
        let takes = self.close_takes;
        Box::pin(async move {
            if !takes.is_zero() {
                tokio::time::sleep(takes).await;
            }
        })
    }

    fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
        self.streams.clone()
    }
}

fn raw_stream(reader: DuplexStream, writer: DuplexStream) -> RawStream {
    RawStream {
        reader: Box::new(reader),
        writer: Box::new(writer),
        stderr: None,
        cancel: CancellationToken::new(),
        park: None,
        guard: None,
    }
}

/// `legion stream` channels of one session: `get`s answered as `answer` says, `put`s counted and
/// never answered.
struct FakeStreams {
    session: usize,
    answer: Answer,
    release: Arc<Notify>,
    headers: mpsc::UnboundedSender<usize>,
    puts: Arc<AtomicUsize>,
    cancel_on_give_up: Arc<std::sync::Mutex<Option<CancellationToken>>>,
}

impl StreamOpener for FakeStreams {
    fn open_stream(
        &self,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>> {
        Box::pin(async move {
            let (client_in, mut server_out) = tokio::io::duplex(16 * 1024);
            let (server_in, client_out) = tokio::io::duplex(16 * 1024);
            let session = self.session;
            let answer = self.answer;
            let release = Arc::clone(&self.release);
            let headers = self.headers.clone();
            let puts = Arc::clone(&self.puts);
            let cancel_on_give_up = self.cancel_on_give_up.lock().unwrap().clone();
            tokio::spawn(async move {
                let greeting = json!({ "protocol": 1 });
                let _ = server_out
                    .write_all(format!("{greeting}\n").as_bytes())
                    .await;
                let mut reader = BufReader::new(server_in);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let header: Value = serde_json::from_str(&line).unwrap();
                if header["op"] == "put" {
                    puts.fetch_add(1, Ordering::SeqCst);
                    let _keep = (reader, server_out);
                    std::future::pending::<()>().await;
                    return;
                }
                assert_eq!(header["op"], "get");
                let _ = headers.send(session);
                match answer {
                    Answer::Now => {}
                    Answer::OnRelease => release.notified().await,
                    Answer::Never => {
                        // Hold the pipes open without a word, like a dropped connection.
                        let _keep = (reader, server_out);
                        std::future::pending::<()>().await;
                        return;
                    }
                }
                let ready = json!({
                    "size": SIZE,
                    "offset": 0,
                    "length": 0,
                    "mtime": { "secs": 1_700_000_000i64, "nanos": 0u32 },
                });
                let _ = server_out.write_all(format!("{ready}\n").as_bytes()).await;
                let _ = server_out.shutdown().await;
            });
            let mut raw = raw_stream(client_in, client_out);
            if let Some(token) = cancel_on_give_up {
                raw.guard = Some(Box::new(token.drop_guard()));
            }
            Ok(raw)
        })
    }
}

/// Starts the zero-byte probe a viewer makes before showing a file.
fn probe(link: &Link) -> tokio::task::JoinHandle<Result<u64, ErrorBody>> {
    let link = link.clone();
    tokio::spawn(async move {
        link.open_content("tower", PATH, 0, Some(0))
            .await
            .map(|stream| stream.size())
    })
}

/// Freezes the app for `secs` seconds: the clock runs on while nothing else does.
async fn suspend_for(secs: u64) {
    tokio::time::advance(Duration::from_secs(secs)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// Lets other tasks run, without moving the clock, until `done` holds.
async fn until(mut done: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("gave up waiting");
}

/// Whether `key` appears anywhere in `details`, however deeply nested.
fn mentions(details: Option<&Value>, key: &str) -> bool {
    fn walk(value: &Value, key: &str) -> bool {
        match value {
            Value::Object(map) => map.contains_key(key) || map.values().any(|v| walk(v, key)),
            Value::Array(items) => items.iter().any(|v| walk(v, key)),
            _ => false,
        }
    }
    details.is_some_and(|d| walk(d, key))
}

#[tokio::test(start_paused = true)]
async fn get_waiting_when_the_app_is_suspended_takes_the_reply_read_in_on_resume() {
    let (machine, mut headers) = Machine::new(vec![Answer::OnRelease]);
    let link = machine.link();

    let open = probe(&link);
    assert_eq!(headers.recv().await, Some(0));

    // The node answers while the app is frozen for 76 s; its reply is read in only after the
    // overdue 10 s deadline has already fired.
    suspend_for(76).await;
    assert!(
        !open.is_finished(),
        "the get must not time out the moment the app resumes"
    );
    machine.release.notify_one();

    assert_eq!(open.await.unwrap().unwrap(), SIZE);
    assert_eq!(machine.opens(), 1, "a live session needs no reconnect");
}

#[tokio::test(start_paused = true)]
async fn get_on_a_session_dropped_while_suspended_retries_on_a_fresh_session() {
    let (machine, mut headers) = Machine::new(vec![Answer::Never, Answer::Now]);
    let link = machine.link();

    let open = probe(&link);
    assert_eq!(headers.recv().await, Some(0));

    suspend_for(76).await;
    let resumed = Instant::now();
    assert_eq!(open.await.unwrap().unwrap(), SIZE);

    assert_eq!(
        headers.recv().await,
        Some(1),
        "asked again on a fresh session"
    );
    assert_eq!(machine.opens(), 2);
    assert!(
        resumed.elapsed() <= Duration::from_secs(2),
        "a dead session must cost a short grace, not another full timeout: {:?}",
        resumed.elapsed()
    );
}

#[tokio::test(start_paused = true)]
async fn get_that_simply_times_out_is_not_retried() {
    let (machine, mut headers) = Machine::new(vec![Answer::Never]);
    let link = machine.link();

    let started = Instant::now();
    let err = probe(&link).await.unwrap().unwrap_err();
    assert_eq!(headers.recv().await, Some(0));

    assert_eq!(err.code, ErrorCode::Timeout);
    assert_eq!(err.message, GET_TIMED_OUT);
    assert!(
        !mentions(err.details.as_ref(), "slept"),
        "{:?}",
        err.details
    );
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    assert_eq!(
        machine.opens(),
        1,
        "a timeout without a suspend is not retried"
    );
    assert!(headers.try_recv().is_err(), "the get was sent once");
}

#[tokio::test(start_paused = true)]
async fn get_slept_through_twice_is_asked_again_once_and_fails_plainly() {
    let (machine, mut headers) = Machine::new(vec![Answer::Never]);
    let link = machine.link();

    let open = probe(&link);
    assert_eq!(headers.recv().await, Some(0));
    suspend_for(76).await;
    // The retry is under way on a fresh session, and the app is frozen again.
    assert_eq!(headers.recv().await, Some(1));
    suspend_for(76).await;

    let err = open.await.unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::Timeout);
    assert_eq!(err.message, GET_TIMED_OUT);
    assert!(
        !mentions(err.details.as_ref(), "slept"),
        "nothing about the sleep reaches the caller: {:?}",
        err.details
    );
    assert_eq!(machine.opens(), 2, "asked again once, not twice");
    assert!(headers.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn get_cancelled_during_its_grace_is_not_asked_again() {
    let (machine, mut headers) = Machine::new(vec![Answer::Never, Answer::Now]);
    let link = machine.link();

    let cancel = CancellationToken::new();
    let open = {
        let link = link.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            link.open_content_with_cancel("tower", PATH, 0, Some(0), cancel)
                .await
                .map(|stream| stream.size())
        })
    };
    assert_eq!(headers.recv().await, Some(0));
    suspend_for(76).await;
    cancel.cancel();

    let err = open.await.unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert_eq!(machine.opens(), 1);
    assert!(headers.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn get_cancelled_as_it_gives_up_after_a_sleep_is_not_asked_again() {
    let (machine, mut headers) = Machine::new(vec![Answer::Never, Answer::Now]);
    let link = machine.link();

    // The caller cancels the moment the read gives up: after the read found it slept through its
    // deadline, before the link decides whether to ask again.
    let cancel = CancellationToken::new();
    *machine.cancel_on_give_up.lock().unwrap() = Some(cancel.clone());
    let open = {
        let link = link.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            link.open_content_with_cancel("tower", PATH, 0, Some(0), cancel)
                .await
                .map(|stream| stream.size())
        })
    };
    assert_eq!(headers.recv().await, Some(0));
    suspend_for(76).await;

    let err = open.await.unwrap().unwrap_err();
    assert!(cancel.is_cancelled());
    assert_eq!(
        err.message, GET_TIMED_OUT,
        "the read's own failure: {err:?}"
    );
    assert_eq!(machine.opens(), 1);
    assert!(headers.try_recv().is_err());
    link.close_idle().await;
    assert_eq!(
        machine.closes(),
        0,
        "a read nobody waits for any more sets no session aside"
    );
}

#[tokio::test(start_paused = true)]
async fn calls_and_uploads_are_never_sent_again_after_a_sleep() {
    let (machine, mut headers) = Machine::with(vec![Answer::Never, Answer::Now], true, false);
    let link = machine.link();

    let call = {
        let link = link.clone();
        tokio::spawn(async move {
            link.call("tower", "sys.info", json!({}), None, |_| {})
                .await
        })
    };
    until(|| machine.calls.load(Ordering::SeqCst) == 1).await;
    let put = {
        let link = link.clone();
        tokio::spawn(async move {
            link.open_put(
                "tower",
                PutRequest {
                    path: "/home/me/upload.bin".to_owned(),
                    size: 4,
                    hash: format!("blake3:{}", "0".repeat(64)),
                    mode: None,
                    mtime: None,
                    if_exists: PutIfExists::Replace,
                },
            )
            .await
            .map(|_| ())
        })
    };
    until(|| machine.puts.load(Ordering::SeqCst) == 1).await;
    let get = probe(&link);
    assert_eq!(headers.recv().await, Some(0));

    // All three were waiting when the app froze. The get, which changes nothing, is asked again
    // on a fresh session; the upload and the call are not, although their session is set aside.
    suspend_for(76).await;
    assert_eq!(get.await.unwrap().unwrap(), SIZE);
    assert_eq!(headers.recv().await, Some(1));
    let put_err = put.await.unwrap().unwrap_err();
    assert_eq!(put_err.code, ErrorCode::Timeout, "{put_err:?}");
    machine.calls_release.notify_one();
    assert_eq!(call.await.unwrap().unwrap(), json!({ "ok": true }));

    assert_eq!(
        machine.calls.load(Ordering::SeqCst),
        1,
        "the call went once"
    );
    assert_eq!(
        machine.puts.load(Ordering::SeqCst),
        1,
        "the upload went once"
    );
    assert_eq!(machine.opens(), 2);
}

#[tokio::test(start_paused = true)]
async fn note_resumed_opens_a_fresh_session_and_the_old_one_is_closed_once_idle() {
    let (machine, _headers) = Machine::new(vec![Answer::Now]);
    let link = machine.link();

    probe(&link).await.unwrap().unwrap();
    probe(&link).await.unwrap().unwrap();
    assert_eq!(machine.opens(), 1, "sessions are reused while the app runs");

    link.note_resumed();
    probe(&link).await.unwrap().unwrap();
    assert_eq!(
        machine.opens(),
        2,
        "a session from before the suspend is not reused"
    );
    probe(&link).await.unwrap().unwrap();
    assert_eq!(machine.opens(), 2, "the fresh session is reused in turn");

    assert_eq!(machine.closes(), 0);
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(
        machine.closes(),
        1,
        "the idle reaper closes the set-aside session"
    );

    link.close().await;
    assert_eq!(machine.closes(), 2);
}

#[tokio::test(start_paused = true)]
async fn note_resumed_lets_a_running_read_finish_on_its_session() {
    let (machine, mut headers) = Machine::new(vec![Answer::OnRelease, Answer::Now]);
    let link = machine.link();

    let open = probe(&link);
    assert_eq!(headers.recv().await, Some(0));

    // The app comes back within the deadline: the read in flight keeps its session, which is
    // only set aside, while a new read goes to a fresh one.
    link.note_resumed();
    assert_eq!(probe(&link).await.unwrap().unwrap(), SIZE);
    assert_eq!(headers.recv().await, Some(1));
    machine.release.notify_one();
    assert_eq!(open.await.unwrap().unwrap(), SIZE);

    assert_eq!(machine.opens(), 2);
    assert_eq!(
        machine.closes(),
        0,
        "nothing is closed under a running read"
    );
}

#[tokio::test(start_paused = true)]
async fn closing_idle_sessions_after_a_resume_spares_a_read_in_its_grace() {
    let (machine, mut headers) = Machine::new(vec![Answer::OnRelease]);
    let link = machine.link();

    let open = probe(&link);
    assert_eq!(headers.recv().await, Some(0));
    suspend_for(76).await;

    // What the app does as it comes back: set sessions aside, then close the idle ones.
    link.note_resumed();
    link.close_idle().await;
    assert_eq!(machine.closes(), 0, "the session still carries the read");

    machine.release.notify_one();
    assert_eq!(open.await.unwrap().unwrap(), SIZE);
    assert_eq!(machine.opens(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_open_straddling_a_resume_is_not_kept_for_later_requests() {
    let (machine, _headers) = Machine::with(vec![Answer::Now], false, true);
    let link = machine.link();

    let first = probe(&link);
    machine.opening.notified().await;
    // The app was suspended and comes back while that session was still being opened.
    link.note_resumed();
    machine.open_release.notify_one();
    assert_eq!(
        first.await.unwrap().unwrap(),
        SIZE,
        "its request still runs"
    );

    assert_eq!(probe(&link).await.unwrap().unwrap(), SIZE);
    assert_eq!(
        machine.opens(),
        2,
        "a request after the resume opens a fresh session"
    );
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert_eq!(
        machine.closes(),
        1,
        "the straddling session is closed once idle"
    );
}

#[tokio::test(start_paused = true)]
async fn requests_queued_behind_an_open_straddling_a_resume_share_one_fresh_session() {
    let (machine, mut headers) = Machine::with(vec![Answer::Now], false, true);
    let link = machine.link();

    let first = probe(&link);
    machine.opening.notified().await;
    // Three more requests made before the suspend wait for that open to finish.
    let queued: Vec<_> = (0..3).map(|_| probe(&link)).collect();
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    link.note_resumed();
    machine.open_release.notify_one();

    assert_eq!(first.await.unwrap().unwrap(), SIZE);
    for read in queued {
        assert_eq!(read.await.unwrap().unwrap(), SIZE);
    }
    assert_eq!(probe(&link).await.unwrap().unwrap(), SIZE);

    let mut sessions = Vec::new();
    while let Ok(session) = headers.try_recv() {
        sessions.push(session);
    }
    sessions.sort_unstable();
    assert_eq!(
        sessions,
        [0, 1, 1, 1, 1],
        "the straddling open serves only its own request; the rest share one fresh session"
    );
    assert_eq!(machine.opens(), 2);
}

/// Runs on several threads, as the app does, so the steps of the open and of the requests after
/// the resume can interleave in any order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_after_a_resume_never_get_a_session_opened_before_it() {
    for round in 0..400 {
        let (machine, mut headers) = Machine::with(vec![Answer::Now], false, true);
        let link = machine.link();

        let first = probe(&link);
        machine.opening.notified().await;
        link.note_resumed();
        // Some requests after the resume wait for the open, others arrive as it finishes.
        let mut later: Vec<_> = (0..2).map(|_| probe(&link)).collect();
        machine.open_release.notify_one();
        later.extend((0..2).map(|_| probe(&link)));

        assert_eq!(first.await.unwrap().unwrap(), SIZE);
        for read in later {
            assert_eq!(read.await.unwrap().unwrap(), SIZE);
        }
        let mut on_first = 0;
        while let Ok(session) = headers.try_recv() {
            on_first += usize::from(session == 0);
        }
        assert_eq!(
            on_first, 1,
            "round {round}: a request after the resume got the session opened before it"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_read_is_not_asked_again_because_another_one_slept() {
    let (machine, mut headers) = Machine::new(vec![Answer::Never]);
    let link = machine.link();
    let start_second = Arc::new(Notify::new());

    // Both reads run on one task, as two files shown side by side may be.
    let reads = {
        let link = link.clone();
        let start_second = Arc::clone(&start_second);
        tokio::spawn(async move {
            let first = async {
                let result = link.open_content("tower", PATH, 0, Some(0)).await;
                result.map(|stream| stream.size())
            };
            let second = async {
                start_second.notified().await;
                let started = Instant::now();
                let result = link.open_content("tower", PATH, 0, Some(0)).await;
                (result.map(|stream| stream.size()), started.elapsed())
            };
            tokio::join!(first, second)
        })
    };
    assert_eq!(headers.recv().await, Some(0));
    suspend_for(76).await;
    // The first read slept, so it is asked again on a fresh session, and the app freezes again.
    assert_eq!(headers.recv().await, Some(1));
    suspend_for(76).await;
    // A second read starts as the app comes back, before the first gives up for good.
    start_second.notify_one();
    assert_eq!(headers.recv().await, Some(1));

    let (first, (second, waited)) = reads.await.unwrap();
    assert_eq!(first.unwrap_err().message, GET_TIMED_OUT);
    assert_eq!(second.unwrap_err().message, GET_TIMED_OUT);
    assert_eq!(
        waited,
        Duration::from_secs(10),
        "the second read did not sleep, so it had one try"
    );
    assert_eq!(machine.opens(), 2);
    assert!(headers.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn sessions_set_aside_on_resume_are_closed_side_by_side() {
    let (machine, _headers) = Machine::new(vec![Answer::Now]);
    *machine.close_takes.lock().unwrap() = Duration::from_millis(500);
    let link = machine.link();
    for _ in 0..3 {
        probe(&link).await.unwrap().unwrap();
        link.note_resumed();
    }

    let started = Instant::now();
    link.close_idle().await;
    assert_eq!(machine.closes(), 3);
    assert_eq!(
        started.elapsed(),
        Duration::from_millis(500),
        "the app waits for the slowest close, not for each in turn"
    );
}

/// Plays a node that refuses `hello` as `unsupported`, with details only this device may set.
async fn refuse_hello(server_in: DuplexStream, mut server_out: DuplexStream) {
    let mut lines = BufReader::new(server_in).lines();
    if let Ok(Some(line)) = lines.next_line().await {
        let req: Request = serde_json::from_str(&line).unwrap();
        let reply = json!({
            "jsonrpc": "2.0",
            "id": req.id,
            "error": {
                "code": -32000,
                "message": "unsupported",
                "data": {
                    "code": "unsupported",
                    "message": "unsupported",
                    "details": { "slept": true, "sent": false, "supported": [1] }
                }
            }
        });
        let _ = server_out.write_all(format!("{reply}\n").as_bytes()).await;
        let _ = server_out.flush().await;
        let _keep = server_out;
        std::future::pending::<()>().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_peer_refusing_hello_cannot_claim_what_only_this_device_may_say() {
    let (client_in, server_out) = tokio::io::duplex(16 * 1024);
    let (server_in, client_out) = tokio::io::duplex(16 * 1024);
    tokio::spawn(refuse_hello(server_in, server_out));
    let err = match Session::open_transport(
        client_in,
        client_out,
        Box::new(FakeTransport {
            streams: None,
            closes: Arc::new(AtomicUsize::new(0)),
            close_takes: Duration::ZERO,
        }),
        "pi",
        None,
        Duration::from_secs(5),
        CancellationToken::new(),
    )
    .await
    {
        Err(OpenError::Unsupported(err)) => err,
        other => panic!("expected unsupported, got {:?}", other.map(|_| ())),
    };
    // Only this device may say whether a request left it. (A `slept` key from a peer means
    // nothing: this device learns it slept from its own clock, never from an error.)
    assert!(!mentions(err.details.as_ref(), "sent"), "{:?}", err.details);
}

#[tokio::test(start_paused = true)]
async fn a_peer_cannot_make_a_read_look_slept_and_set_other_sessions_aside() {
    let pi_opens = Arc::new(AtomicUsize::new(0));
    let tower_opens = Arc::new(AtomicUsize::new(0));
    let opener: SessionOpener = {
        let pi_opens = Arc::clone(&pi_opens);
        let tower_opens = Arc::clone(&tower_opens);
        Arc::new(move |entry, _, cancel| {
            let pi_opens = Arc::clone(&pi_opens);
            let tower_opens = Arc::clone(&tower_opens);
            Box::pin(async move {
                let (client_in, server_out) = tokio::io::duplex(16 * 1024);
                let (server_in, client_out) = tokio::io::duplex(16 * 1024);
                if entry.node == "pi" {
                    pi_opens.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(refuse_hello(server_in, server_out));
                } else {
                    tower_opens.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(serve_rpc(
                        entry.node.clone(),
                        server_in,
                        server_out,
                        Arc::new(AtomicUsize::new(0)),
                        None,
                    ));
                }
                Session::open_transport(
                    client_in,
                    client_out,
                    Box::new(FakeTransport {
                        streams: None,
                        closes: Arc::new(AtomicUsize::new(0)),
                        close_takes: Duration::ZERO,
                    }),
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
                .map_err(|err| err.into_error())
            })
        })
    };
    let link = Link::with_opener(
        LinkConfig {
            nodes: vec![
                NodeLink::local("tower", "legion"),
                NodeLink::local("pi", "legion"),
            ],
            ..LinkConfig::default()
        },
        LinkOptions::default(),
        opener,
    );

    link.call("tower", "sys.info", json!({}), None, |_| {})
        .await
        .unwrap();
    let err = link
        .open_content("pi", PATH, 0, Some(0))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code, ErrorCode::Unsupported);
    assert_eq!(
        pi_opens.load(Ordering::SeqCst),
        1,
        "the read was not asked again"
    );

    link.call("tower", "sys.info", json!({}), None, |_| {})
        .await
        .unwrap();
    assert_eq!(
        tower_opens.load(Ordering::SeqCst),
        1,
        "the session to another machine was not set aside"
    );
}

fn ssh_node(name: &str, host: &str) -> NodeLink {
    NodeLink::ssh(
        name,
        SshTarget {
            hosts: vec![host.to_owned()],
            port: 22,
            user: "me".to_owned(),
            host_keys: vec!["ssh-ed25519 AAAA".to_owned()],
        },
        None,
    )
}

/// A relay that greets without `stream.relay`.
struct OldRelayStreams;

impl StreamOpener for OldRelayStreams {
    fn open_stream(
        &self,
        _: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>> {
        Box::pin(async move {
            let (client_in, mut server_out) = tokio::io::duplex(4096);
            let (_server_in, client_out) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                let _ = server_out
                    .write_all(b"{\"protocol\":1,\"capabilities\":[]}\n")
                    .await;
            });
            Ok(raw_stream(client_in, client_out))
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_slept_get_leaves_no_trace_in_a_relay_error() {
    let direct_attempts = Arc::new(AtomicUsize::new(0));
    let (headers_tx, mut headers) = mpsc::unbounded_channel();
    let opener: SessionOpener = {
        let direct_attempts = Arc::clone(&direct_attempts);
        Arc::new(move |entry, _, cancel| {
            let direct_attempts = Arc::clone(&direct_attempts);
            let headers_tx = headers_tx.clone();
            Box::pin(async move {
                if entry.node == "pi" && direct_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    // `pi` no longer knows this device: it is skipped for a while in favour of
                    // the machine that introduced it.
                    return Err(ErrorBody::new(ErrorCode::Denied, "auth failed")
                        .with_machine("pi")
                        .with_details(json!({ "reason": legion_link::REASON_AUTH_FAILED })));
                }
                let (client_in, server_out) = tokio::io::duplex(16 * 1024);
                let (server_in, client_out) = tokio::io::duplex(16 * 1024);
                tokio::spawn(serve_rpc(
                    entry.node.clone(),
                    server_in,
                    server_out,
                    Arc::new(AtomicUsize::new(0)),
                    None,
                ));
                let streams: Arc<dyn StreamOpener> = if entry.node == "tower" {
                    Arc::new(OldRelayStreams)
                } else {
                    Arc::new(FakeStreams {
                        session: 0,
                        answer: Answer::Never,
                        release: Arc::new(Notify::new()),
                        headers: headers_tx,
                        puts: Arc::new(AtomicUsize::new(0)),
                        cancel_on_give_up: Arc::default(),
                    })
                };
                Session::open_transport(
                    client_in,
                    client_out,
                    Box::new(FakeTransport {
                        streams: Some(streams),
                        closes: Arc::new(AtomicUsize::new(0)),
                        close_takes: Duration::ZERO,
                    }),
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
                .map_err(|err| err.into_error())
            })
        })
    };
    let mut pi = ssh_node("pi", "192.0.2.2");
    pi.origin = NodeOrigin::Learned;
    pi.learned_from = Some("tower".to_owned());
    let link = Link::with_opener(
        LinkConfig {
            nodes: vec![ssh_node("tower", "192.0.2.1"), pi],
            ..LinkConfig::default()
        },
        LinkOptions::default(),
        opener,
    );

    let _ = link.open_content("pi", PATH, 0, Some(0)).await;
    // `tower` cannot pass files along, so `pi` is tried directly after all, and that `get` is
    // left waiting across a 76 s suspend.
    let open = {
        let link = link.clone();
        tokio::spawn(async move { link.open_content("pi", PATH, 0, Some(0)).await })
    };
    headers.recv().await.unwrap();
    suspend_for(76).await;

    let err = open.await.unwrap().err().unwrap();
    assert_eq!(err.code, ErrorCode::Unsupported, "{err:?}");
    assert!(
        err.details
            .as_ref()
            .is_some_and(|d| d.get("direct_error").is_some()),
        "{:?}",
        err.details
    );
    assert!(
        !mentions(err.details.as_ref(), "slept"),
        "nothing about the sleep reaches the caller: {:?}",
        err.details
    );
}

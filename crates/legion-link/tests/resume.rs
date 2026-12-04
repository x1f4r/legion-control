//! Content reads around a suspended app, with paused time.
//!
//! A phone app is frozen in the background while the clock keeps running. A `get` that was waiting
//! for its reply when that happened must not fail the moment the app comes back, and a session
//! opened before the app was frozen must not be trusted afterwards.

#![allow(clippy::unwrap_used)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use legion_link::proto::{ErrorCode, HelloResult, PROTOCOL, Request, Response, VERSION};
use legion_link::{
    CancellationToken, Link, LinkConfig, LinkOptions, NodeLink, RawStream, Session, SessionOpener,
    StreamOpenError, StreamOpener, TransportHandle,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

const PATH: &str = "/home/me/Pictures/cat.png";
const SIZE: u64 = 1234;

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

/// A fake machine counting the sessions opened to it and closed, answering each session's stream
/// channels as `answers` says for that session (by opening order, the last entry repeating).
struct Machine {
    answers: Vec<Answer>,
    opens: AtomicUsize,
    closes: Arc<AtomicUsize>,
    release: Arc<Notify>,
    /// Session index each received `get` header arrived on.
    headers: mpsc::UnboundedSender<usize>,
}

impl Machine {
    fn new(answers: Vec<Answer>) -> (Arc<Self>, mpsc::UnboundedReceiver<usize>) {
        let (headers, seen) = mpsc::unbounded_channel();
        let machine = Arc::new(Machine {
            answers,
            opens: AtomicUsize::new(0),
            closes: Arc::new(AtomicUsize::new(0)),
            release: Arc::new(Notify::new()),
            headers,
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
                tokio::spawn(answer_hello(entry.node.clone(), server_in, server_out));
                let transport = FakeTransport {
                    streams: Arc::new(FakeStreams {
                        session: index,
                        answer,
                        release: Arc::clone(&machine.release),
                        headers: machine.headers.clone(),
                    }),
                    closes: Arc::clone(&machine.closes),
                };
                Session::open_transport(
                    client_in,
                    client_out,
                    Box::new(transport),
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
                .map_err(|err| err.into_error())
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

/// Answers every `hello` on the session's RPC pipe.
async fn answer_hello(
    node: String,
    server_in: tokio::io::DuplexStream,
    mut server_out: tokio::io::DuplexStream,
) {
    let mut lines = BufReader::new(server_in).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let req: Request = serde_json::from_str(&line).unwrap();
        let reply = Response::ok(
            req.id,
            serde_json::to_value(HelloResult {
                node: node.clone(),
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
            .unwrap(),
        );
        let text = format!("{}\n", serde_json::to_string(&reply).unwrap());
        if server_out.write_all(text.as_bytes()).await.is_err() {
            return;
        }
    }
}

struct FakeTransport {
    streams: Arc<FakeStreams>,
    closes: Arc<AtomicUsize>,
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
        Box::pin(async {})
    }

    fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
        Some(Arc::clone(&self.streams) as Arc<dyn StreamOpener>)
    }
}

/// `legion stream` channels of one session.
struct FakeStreams {
    session: usize,
    answer: Answer,
    release: Arc<Notify>,
    headers: mpsc::UnboundedSender<usize>,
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
            Ok(RawStream {
                reader: Box::new(client_in),
                writer: Box::new(client_out),
                stderr: None,
                cancel: CancellationToken::new(),
                park: None,
                guard: None,
            })
        })
    }
}

/// Starts the zero-byte probe a viewer makes before showing a file.
fn probe(link: &Link) -> tokio::task::JoinHandle<Result<u64, legion_link::proto::ErrorBody>> {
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
    assert_eq!(
        err.message,
        "Timed out waiting for tower to answer stream get after 10s."
    );
    assert!(
        err.details.as_ref().and_then(|d| d.get("slept")).is_none(),
        "the internal marker never reaches callers: {:?}",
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

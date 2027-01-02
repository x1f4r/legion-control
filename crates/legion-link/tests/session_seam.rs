//! Sessions over a transport that has already said who is there: the first request without `hello`,
//! what becomes of a call whose stream broke, and lists of tools that are only sent once.

#![allow(clippy::panic, clippy::unwrap_used)]

use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use legion_link::{
    CallError, CancellationToken, Session, ToolCache, ToolFiles, TransportHandle,
    proto::{
        CallParams, Effect, ErrorBody, ErrorCode, EventSink, HelloResult, PROTOCOL, Target,
        ToolsResult,
    },
};
use legion_wire::channel::{ChannelEnd, End, EndMsg, FailMsg, Gather, channel};
use legion_wire::{
    Code, Frame, FrameReader, FrameWriter, StreamIo, Zip, canonical_tools, tag, tools_hash,
};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
    DuplexStream, Lines,
};
use tokio::task::JoinHandle;

fn hello_of(node: &str) -> HelloResult {
    serde_json::from_value(json!({
        "node": node, "version": "0.2.1", "protocol": PROTOCOL, "os": "linux", "arch": "x86_64",
        "systems": [],
    }))
    .unwrap()
}

/// What a stream of the mesh is to a session.
struct Stream(ChannelEnd);

impl TransportHandle for Stream {
    fn collect_exit_info(
        &mut self,
        wait_limit: Duration,
    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
        Box::pin(async move {
            let code = match tokio::time::timeout(wait_limit, self.0.finished()).await {
                Ok(End::Clean { code }) => Some(code),
                _ => None,
            };
            (code, self.0.stderr_tail())
        })
    }

    fn close(self: Box<Self>, _grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move { self.0.abort() })
    }

    fn nothing_ran(&self) -> Option<ErrorBody> {
        self.0.nothing_ran()
    }
}

/// A session of ours with the machine tower, and the far end of its stream.
fn over_a_stream() -> (Session, StreamIo) {
    let (near, far) = StreamIo::pair(64 * 1024);
    (session_over(near), far)
}

fn session_over(near: StreamIo) -> Session {
    let (reader, writer, end) = channel(near, Gather::Line, Zip::Off);
    Session::open_known(
        reader,
        writer,
        Box::new(Stream(end)),
        "tower",
        None,
        hello_of("tower"),
    )
}

/// Nothing here takes so long, so what does is stuck.
async fn within<T>(what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), work)
        .await
        .unwrap_or_else(|_| panic!("{what} is stuck"))
}

async fn call(session: &Session, args: Value) -> Result<Value, CallError> {
    call_until(session, args, CancellationToken::new()).await
}

async fn call_until(
    session: &Session,
    args: Value,
    cancel: CancellationToken,
) -> Result<Value, CallError> {
    let params = CallParams {
        tool: "t.run".to_owned(),
        args,
        as_principal: None,
        on: None,
        hops: 0,
    };
    session
        .call(params, cancel, EventSink::discard(), None)
        .await
}

/// Reads frames until a request is complete, and returns it.
async fn request(frames: &mut FrameReader<legion_wire::BoxRead>) -> Option<Value> {
    let mut line = Vec::new();
    loop {
        let frame = frames.next().await.ok()??;
        assert!(matches!(frame.tag, tag::DATA | tag::MARK), "{frame:?}");
        line.extend_from_slice(&frame.body);
        if line.ends_with(b"\n") {
            return Some(serde_json::from_slice(&line).unwrap());
        }
    }
}

fn message(value: &Value) -> Frame {
    Frame::new(tag::MARK, format!("{value}\n"))
}

fn answer(id: &Value, result: Value) -> Frame {
    message(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn refusal(ran: bool) -> Frame {
    let error = ErrorBody::new(ErrorCode::Busy, "All 64 places are taken.")
        .with_hint("Try again in a moment.");
    FailMsg { error, ran }.frame()
}

fn end_with(code: i32) -> Frame {
    Frame::json(
        tag::END,
        &EndMsg {
            code,
            ..EndMsg::default()
        },
    )
}

#[tokio::test]
async fn the_first_request_is_the_first_thing_the_far_side_reads() {
    let (session, far) = over_a_stream();
    assert_eq!(session.info().hello, hello_of("tower"));
    assert!(session.is_alive());
    let far = tokio::spawn(async move {
        let mut frames = FrameReader::new(far.recv);
        let mut out = FrameWriter::new(far.send, Zip::Off);
        let first = request(&mut frames).await.unwrap();
        out.send(answer(&first["id"], json!({"done": true})))
            .await
            .unwrap();
        // The stream stays open until the answer was seen.
        (first, frames, out)
    });
    let reply = call(&session, json!({"n": 1})).await.unwrap();
    assert_eq!(reply, json!({"done": true}));
    let (first, ..) = far.await.unwrap();
    assert_eq!(first["method"], json!("call"));
    assert_eq!(first["params"], json!({"tool": "t.run", "args": {"n": 1}}));
}

/// How a far side ends that has read the request.
enum Ends {
    With(Vec<Frame>),
    Reset(Code),
}

#[tokio::test]
async fn a_call_that_broke_off_is_only_not_written_if_the_far_side_says_so() {
    let event = json!({
        "jsonrpc": "2.0", "method": "event",
        "params": {"id": 2, "kind": "progress", "data": {}},
    });
    let other = json!({"jsonrpc": "2.0", "id": 99, "result": {}});
    for (name, ends, written) in [
        ("refused", Ends::With(vec![refusal(false)]), false),
        ("failed while it ran", Ends::With(vec![refusal(true)]), true),
        ("ended by itself", Ends::With(vec![end_with(0)]), false),
        ("ended with an error", Ends::With(vec![end_with(1)]), true),
        ("no end at all", Ends::With(Vec::new()), true),
        // It had read and answered before, so the refusal does not speak of everything.
        (
            "refused too late",
            Ends::With(vec![message(&other), refusal(false)]),
            true,
        ),
        // It says that it took nothing, but an event of the call says something else.
        (
            "ended after an event",
            Ends::With(vec![message(&event), end_with(0)]),
            true,
        ),
        ("restarting", Ends::Reset(Code::Restart), false),
        ("busy", Ends::Reset(Code::Busy), false),
        ("unknown kind", Ends::Reset(Code::Unsupported), false),
        ("cut", Ends::Reset(Code::Cut), true),
        ("cancelled", Ends::Reset(Code::Cancelled), true),
    ] {
        let (session, far) = over_a_stream();
        let far = tokio::spawn(async move {
            let mut frames = FrameReader::new(far.recv);
            request(&mut frames).await.unwrap();
            match ends {
                Ends::With(last) => {
                    let mut out = FrameWriter::new(far.send, Zip::Off);
                    out.send_all(last).await.unwrap();
                    let _ = out.finish().await;
                }
                Ends::Reset(code) => far.reset_with.set(code),
            }
        });
        let error = call(&session, json!({})).await.unwrap_err();
        far.await.unwrap();
        match (&error, written) {
            (CallError::NotWritten(_), false) | (CallError::LostInFlight(_), true) => {}
            _ => panic!("{name}: {error:?}"),
        }
        let said = error.into_error();
        assert_eq!(said.machine.as_deref(), Some("tower"), "{name}");
        if name == "refused" {
            assert_eq!(said.code, ErrorCode::Busy);
            assert_eq!(said.message, "All 64 places are taken.");
        }
        if written {
            assert!(said.message.contains("unknown"), "{name}: {said:?}");
        }
        // And the session says from now on that it is over, with the same reason.
        assert!(!session.is_alive());
        let Err(CallError::NotWritten(later)) = call(&session, json!({})).await else {
            panic!("{name}");
        };
        if !written {
            assert_eq!(later, said, "{name}");
        } else if name != "ended after an event" {
            assert_eq!(later.message, "The session to tower is closed.", "{name}");
        }
    }
}

#[tokio::test]
async fn only_the_calls_without_an_answer_were_not_taken() {
    let (session, far) = over_a_stream();
    let far = tokio::spawn(async move {
        let mut frames = FrameReader::new(far.recv);
        let mut out = FrameWriter::new(far.send, Zip::Off);
        let first = request(&mut frames).await.unwrap();
        out.send(answer(&first["id"], json!({}))).await.unwrap();
        request(&mut frames).await.unwrap();
        request(&mut frames).await.unwrap();
        out.send(end_with(0)).await.unwrap();
        let _ = out.finish().await;
    });
    assert!(call(&session, json!({})).await.is_ok());
    let (one, two) = tokio::join!(call(&session, json!({})), call(&session, json!({})));
    for result in [one, two] {
        assert!(
            matches!(result, Err(CallError::NotWritten(_))),
            "{result:?}"
        );
    }
    far.await.unwrap();
}

/// Four times the largest frame, so that it cannot all be under way when the far side says no.
fn large() -> Value {
    json!({"text": "x".repeat(4 * 1024 * 1024)})
}

#[tokio::test]
async fn a_large_request_that_is_refused_before_it_is_read_was_not_written() {
    for (name, last) in [("refused", refusal(false)), ("ended", end_with(0))] {
        // Whether it stops reading, or takes nothing more without a word, and how long after that it
        // gives its reason.
        for (stops, pause) in [(false, 0), (true, 0), (true, 300)] {
            let (session, far) = over_a_stream();
            let last = last.clone();
            let far = tokio::spawn(async move {
                let recv = (!stops).then_some(far.recv);
                tokio::time::sleep(Duration::from_millis(pause)).await;
                let mut out = FrameWriter::new(far.send, Zip::Off);
                out.send(last).await.unwrap();
                let _ = out.finish().await;
                recv
            });
            let error = within(name, call(&session, large())).await.unwrap_err();
            far.await.unwrap();
            assert!(
                matches!(error, CallError::NotWritten(_)),
                "{name}, {stops}, {pause}: {error:?}"
            );
            if name == "refused" {
                assert_eq!(error.into_error().code, ErrorCode::Busy);
            }
        }
    }
}

#[tokio::test]
async fn a_stream_that_was_refused_before_the_first_request_says_why() {
    // Whether the reason comes before the request, or after writing it has failed.
    for late in [false, true] {
        let (session, far) = over_a_stream();
        drop(far.recv);
        let mut out = FrameWriter::new(far.send, Zip::Off);
        let refuse = async move {
            if late {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            out.send(refusal(false)).await.unwrap();
            let _ = out.finish().await;
        };
        let asked = async {
            while !late && session.is_alive() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            call(&session, json!({})).await.unwrap_err()
        };
        let ((), error) = tokio::join!(refuse, asked);
        assert!(matches!(error, CallError::NotWritten(_)), "{error:?}");
        assert_eq!(error.into_error().code, ErrorCode::Busy, "late: {late}");
    }
}

/// A transport that knows no more than ssh does.
struct Plain;

impl TransportHandle for Plain {
    fn collect_exit_info(
        &mut self,
        _wait_limit: Duration,
    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
        Box::pin(std::future::pending())
    }

    fn close(self: Box<Self>, _grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

/// A session over two pipes that know nothing of each other, and the end that the far side writes to.
/// If it is not `known` who is there, they say hello first, as over ssh.
async fn over_pipes<R, W>(
    known: bool,
    near: (R, W),
    mut far_out: DuplexStream,
) -> (Session, DuplexStream)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let ((reader, writer), hello) = (near, hello_of("tower"));
    if known {
        let session = Session::open_known(reader, writer, Box::new(Plain), "tower", None, hello);
        return (session, far_out);
    }
    let hello = json!({"jsonrpc": "2.0", "id": 1, "result": hello});
    let hello = format!("{hello}\n");
    far_out.write_all(hello.as_bytes()).await.unwrap();
    let limit = Duration::from_secs(5);
    let cancel = CancellationToken::new();
    let session = Session::open_transport(
        reader,
        writer,
        Box::new(Plain),
        "tower",
        None,
        limit,
        cancel,
    );
    (session.await.unwrap(), far_out)
}

#[tokio::test(start_paused = true)]
async fn over_ssh_a_write_that_failed_is_reported_at_once_as_before() {
    let (near, mut far) = tokio::io::duplex(1024);
    let (reader, writer) = tokio::io::split(near);
    let hello = json!({"jsonrpc": "2.0", "id": 1, "result": hello_of("tower")});
    far.write_all(format!("{hello}\n").as_bytes())
        .await
        .unwrap();
    let limit = Duration::from_secs(5);
    let session = Session::open_transport(
        reader,
        writer,
        Box::new(Plain),
        "tower",
        None,
        limit,
        CancellationToken::new(),
    );
    let session = session.await.unwrap();
    let started = tokio::time::Instant::now();
    let asked = tokio::spawn(async move { call(&session, large()).await });
    // It goes away in the middle of the request.
    let mut some = [0; 2048];
    far.read_exact(&mut some).await.unwrap();
    drop(far);
    let error = asked.await.unwrap().unwrap_err();
    assert!(matches!(error, CallError::LostInFlight(_)), "{error:?}");
    assert!(error.into_error().message.starts_with("Writing to tower"));
    assert!(started.elapsed() < Duration::from_millis(100));
}

#[tokio::test(start_paused = true)]
async fn a_far_side_that_gives_no_reason_is_not_waited_for_longer_than_two_seconds() {
    let (session, far) = over_a_stream();
    let mut frames = FrameReader::new(far.recv);
    let small = call(&session, json!({}));
    let rest = async {
        // It takes nothing more, and keeps the stream open without a word.
        request(&mut frames).await.unwrap();
        drop(frames);
        let started = tokio::time::Instant::now();
        let error = call(&session, large()).await.unwrap_err();
        assert!(matches!(error, CallError::LostInFlight(_)), "{error:?}");
        let two_seconds = Duration::from_secs(2)..Duration::from_millis(2500);
        let took = started.elapsed();
        assert!(two_seconds.contains(&took), "{took:?}");
        // They were for the other call as well.
        session.close().await;
        let took = started.elapsed();
        assert!(two_seconds.contains(&took), "{took:?}");
    };
    let (error, ()) = within("the other call", async { tokio::join!(small, rest) }).await;
    assert!(
        matches!(error, Err(CallError::LostInFlight(_))),
        "{error:?}"
    );
    drop(far.send);
}

#[tokio::test(start_paused = true)]
async fn a_request_that_nobody_takes_ends_with_the_side_that_answers() {
    // Two pipes that know nothing of each other, so writing does not hear that reading ended.
    let (from_far, far_out) = tokio::io::duplex(1024);
    let (to_far, _never_read) = tokio::io::duplex(1024);
    let hello = hello_of("tower");
    let session = Session::open_known(from_far, to_far, Box::new(Plain), "tower", None, hello);
    let asked = tokio::spawn(async move { call(&session, large()).await });
    // It writes as much as fits before the far side goes away.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!asked.is_finished());
    drop(far_out);
    let error = within("the call", asked).await.unwrap().unwrap_err();
    assert!(matches!(error, CallError::LostInFlight(_)), "{error:?}");
}

/// A pipe that is full, and was so from the first byte on or takes what comes before the first flush.
struct Full(bool);

impl AsyncWrite for Full {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.0 {
            return Poll::Pending;
        }
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0 = true;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_of_which_nothing_was_taken_was_not_written() {
    for known in [true, false] {
        for closes in [false, true] {
            let (from_far, far_out) = tokio::io::duplex(1024);
            let (session, far_out) = over_pipes(known, (from_far, Full(known)), far_out).await;
            let end = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if closes {
                    session.close().await;
                }
                drop(far_out);
            };
            let (result, ()) = within("the call", async {
                tokio::join!(call(&session, json!({})), end)
            })
            .await;
            let Err(CallError::NotWritten(error)) = result else {
                panic!("known: {known}, closes: {closes}: {result:?}");
            };
            assert_eq!(
                error.message,
                "The session to tower is closed (broken pipe)."
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_that_is_closed_still_hears_why_nothing_ran() {
    let (session, far) = over_a_stream();
    let far = async move {
        let mut frames = FrameReader::new(far.recv);
        request(&mut frames).await.unwrap();
        // It takes nothing of the second request, and says only later that it took none at all.
        drop(frames);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut out = FrameWriter::new(far.send, Zip::Off);
        let _ = out.send(refusal(false)).await;
        let _ = out.finish().await;
    };
    // As the pool does it with a session that is over, for the sake of the next call.
    let close = async {
        while session.is_alive() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        session.close().await;
    };
    let small = call(&session, json!({}));
    let large = call(&session, large());
    let (small, large, (), ()) = within("closing the session", async {
        tokio::join!(small, large, far, close)
    })
    .await;
    for (name, result) in [("small", small), ("large", large)] {
        let Err(CallError::NotWritten(error)) = result else {
            panic!("{name}: {result:?}");
        };
        assert_eq!(error.message, "All 64 places are taken.", "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_comes_while_the_session_is_closed_still_counts() {
    for known in [true, false] {
        let (from_far, far_out) = tokio::io::duplex(1024);
        let (to_far, far_in) = tokio::io::duplex(1024);
        let (session, mut far_out) = over_pipes(known, (from_far, to_far), far_out).await;
        let far = async move {
            let mut lines = BufReader::new(far_in).lines();
            if !known {
                lines.next_line().await.unwrap();
            }
            let asked = lines.next_line().await.unwrap().unwrap();
            let asked: Value = serde_json::from_str(&asked).unwrap();
            // It answers when it hears that nothing more is asked.
            assert_eq!(lines.next_line().await.unwrap(), None);
            tokio::time::sleep(Duration::from_millis(100)).await;
            let reply = json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"done": true}});
            let reply = format!("{reply}\n");
            let _ = far_out.write_all(reply.as_bytes()).await;
        };
        let close = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            session.close().await;
        };
        let (reply, (), ()) = within("the call", async {
            tokio::join!(call(&session, json!({})), far, close)
        })
        .await;
        assert_eq!(reply.unwrap(), json!({"done": true}), "known: {known}");
    }
}

#[tokio::test(start_paused = true)]
async fn no_call_outlives_its_session() {
    for known in [true, false] {
        // What the call does when the session is closed. The far side reads nothing and says nothing.
        for (does, size) in [("waits", 0), ("writes", 4096), ("cancels", 900)] {
            let (from_far, far_out) = tokio::io::duplex(1024);
            let (to_far, mut far_in) = tokio::io::duplex(1024);
            let (session, _far_out) = over_pipes(known, (from_far, to_far), far_out).await;
            if !known {
                far_in
                    .read_buf(&mut Vec::with_capacity(1024))
                    .await
                    .unwrap();
            }
            let cancel = CancellationToken::new();
            let text = json!({"text": "x".repeat(size)});
            let first = async {
                let result = call_until(&session, text, cancel.clone()).await;
                (result, tokio::time::Instant::now())
            };
            let close = async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if does == "cancels" {
                    // There is no room left for saying so.
                    cancel.cancel();
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let started = tokio::time::Instant::now();
                session.close().await;
                started
            };
            let second = async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                match does {
                    "writes" => Some(call(&session, json!({})).await),
                    _ => None,
                }
            };
            let name = format!("known: {known}, {does}");
            let ((first, ended), started, second) =
                within(&name, async { tokio::join!(first, close, second) }).await;
            assert!(
                matches!(first, Err(CallError::LostInFlight(_))),
                "{name}: {first:?}"
            );
            // The one that waited for its turn to be written knows that it was not.
            assert!(
                matches!(second, None | Some(Err(CallError::NotWritten(_)))),
                "{name}: {second:?}"
            );
            let limit = Duration::from_millis(if known { 2100 } else { 600 });
            for (what, took) in [
                ("the call", ended.duration_since(started)),
                ("closing", started.elapsed()),
            ] {
                assert!(took <= limit, "{name}: {what} took {took:?}");
            }
        }
    }
}

/// The next line that the far side reads, if it can be read at all.
async fn line_of<R: AsyncBufRead + Unpin>(lines: &mut Lines<R>) -> Option<Value> {
    let line = lines.next_line().await.unwrap().unwrap();
    serde_json::from_str(&line).ok()
}

/// Calls, and gives the call up after so many milliseconds.
async fn give_up_after(millis: u64, session: &Session, args: Value) {
    let limit = Duration::from_millis(millis);
    let result = tokio::time::timeout(limit, call(session, args)).await;
    assert!(result.is_err(), "{result:?}");
}

#[tokio::test(start_paused = true)]
async fn a_request_that_is_dropped_half_way_leaves_no_other_call_waiting() {
    for known in [true, false] {
        let (from_far, far_out) = tokio::io::duplex(1024);
        let (to_far, far_in) = tokio::io::duplex(1024);
        let (session, mut far_out) = over_pipes(known, (from_far, to_far), far_out).await;
        let far = async move {
            let mut lines = BufReader::new(far_in).lines();
            if !known {
                line_of(&mut lines).await.unwrap();
            }
            let first = line_of(&mut lines).await.unwrap();
            // It is busy until the large request has been dropped and another one was made.
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(line_of(&mut lines).await, None, "half a request");
            assert_eq!(lines.next_line().await.unwrap(), None);
            // As `legion rpc` does, it still answers what it runs when it is asked nothing more.
            let reply = json!({"jsonrpc": "2.0", "id": first["id"], "result": {"done": true}});
            let _ = far_out.write_all(format!("{reply}\n").as_bytes()).await;
        };
        let others = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            give_up_after(300, &session, json!({"text": "x".repeat(5000)})).await;
            call(&session, json!({})).await
        };
        let (first, next, ()) = within("a call", async {
            tokio::join!(call(&session, json!({})), others, far)
        })
        .await;
        assert_eq!(first.unwrap(), json!({"done": true}), "known: {known}");
        // So whoever makes it may make it once more in a new session.
        assert!(
            matches!(next, Err(CallError::NotWritten(_))),
            "known: {known}: {next:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_that_is_dropped_half_way_cuts_a_stream() {
    let (session, far) = over_a_stream();
    let far = async move {
        let mut frames = FrameReader::new(far.recv);
        request(&mut frames).await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        // The second one is no request, and the far side ends with the stream that broke.
        assert_eq!(request(&mut frames).await, None);
        drop(far.send);
    };
    let others = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        give_up_after(300, &session, large()).await;
        call(&session, json!({})).await
    };
    let (first, next, ()) = within("a call", async {
        tokio::join!(call(&session, json!({})), others, far)
    })
    .await;
    assert!(
        matches!(first, Err(CallError::LostInFlight(_))),
        "{first:?}"
    );
    assert!(matches!(next, Err(CallError::NotWritten(_))), "{next:?}");
}

#[tokio::test(start_paused = true)]
async fn a_request_that_is_dropped_before_or_behind_its_line_costs_nothing() {
    // Nothing of it was taken.
    let (from_far, far_out) = tokio::io::duplex(1024);
    let (session, _far_out) = over_pipes(true, (from_far, Full(true)), far_out).await;
    give_up_after(300, &session, json!({})).await;
    assert!(session.is_alive());

    // All of it was taken, and it only waits until that is under way.
    let (session, far) = over_a_stream();
    give_up_after(300, &session, json!({"text": "x".repeat(200_000)})).await;
    assert!(session.is_alive());
    let far = async move {
        let mut frames = FrameReader::new(far.recv);
        let mut out = FrameWriter::new(far.send, Zip::Off);
        request(&mut frames).await.unwrap();
        let next = request(&mut frames).await.unwrap();
        out.send(answer(&next["id"], json!({"done": true})))
            .await
            .unwrap();
        (frames, out)
    };
    let (next, _far) = within("the next call", async {
        tokio::join!(call(&session, json!({})), far)
    })
    .await;
    assert_eq!(next.unwrap(), json!({"done": true}));
}

#[tokio::test(start_paused = true)]
async fn a_cancel_that_finds_no_room_is_still_written_as_one_line() {
    for known in [true, false] {
        let (from_far, far_out) = tokio::io::duplex(1024);
        let (to_far, mut far_in) = tokio::io::duplex(1024);
        let (session, mut far_out) = over_pipes(known, (from_far, to_far), far_out).await;
        if !known {
            far_in
                .read_buf(&mut Vec::with_capacity(1024))
                .await
                .unwrap();
        }
        let cancel = CancellationToken::new();
        // Behind this there is room for the beginning of a line.
        let text = json!({"text": "x".repeat(900)});
        let first = call_until(&session, text, cancel.clone());
        let next = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancel();
            tokio::time::sleep(Duration::from_secs(3)).await;
            call(&session, json!({})).await
        };
        let far = async move {
            // Longer than a cancel is waited for, and not so long as the answer to it.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let mut lines = BufReader::new(far_in).lines();
            let first = line_of(&mut lines).await.expect("the first call");
            let cancel = line_of(&mut lines).await.expect("the cancel");
            assert_eq!(cancel["method"], json!("cancel"));
            assert_eq!(cancel["params"], json!({"id": first["id"]}));
            let next = line_of(&mut lines).await.expect("the next call");
            for asked in [first, next] {
                let reply = json!({"jsonrpc": "2.0", "id": asked["id"], "result": asked["id"]});
                let reply = format!("{reply}\n");
                far_out.write_all(reply.as_bytes()).await.unwrap();
            }
            (lines, far_out)
        };
        let (first, next, _far) = within("a call", async { tokio::join!(first, next, far) }).await;
        assert!(first.is_ok(), "known: {known}: {first:?}");
        assert!(next.is_ok(), "known: {known}: {next:?}");
        assert!(session.is_alive());
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_that_is_dropped_writes_nothing_more() {
    let (from_far, far_out) = tokio::io::duplex(1024);
    let (to_far, mut far_in) = tokio::io::duplex(1024);
    let (session, _far_out) = over_pipes(true, (from_far, to_far), far_out).await;
    let cancel = CancellationToken::new();
    let text = json!({"text": "x".repeat(900)});
    let asked = tokio::time::timeout(
        Duration::from_secs(5),
        call_until(&session, text, cancel.clone()),
    );
    let (asked, ()) = tokio::join!(asked, async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        // There is no room for it.
        cancel.cancel();
    });
    assert!(asked.is_err(), "{asked:?}");
    drop(session);
    let mut all = Vec::new();
    within("the end", far_in.read_to_end(&mut all))
        .await
        .unwrap();
    assert_eq!(all.len(), 1024);
}

/// Numbers that are the same in every run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }
}

/// Passes on so many bytes, and then no more.
async fn pass_on(from: legion_wire::BoxRead, mut to: legion_wire::BoxWrite, bytes: u64) -> u64 {
    let mut from = from.take(bytes);
    let passed = tokio::io::copy(&mut from, &mut to).await.unwrap_or(0);
    // Neither end is finished, so for both of them the stream broke.
    drop(to);
    passed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_anywhere_never_hides_that_a_request_may_have_run() {
    let mut dice = Dice(0x5eed_1e91);
    let (mut lost_but_ran, mut lost_before, mut refused, mut answered) = (0, 0, 0, 0);
    for round in 0..1000 {
        let size = dice.below(200_000);
        let refuses = round % 4 == 0;
        let (near, near_out) = StreamIo::pair(16 * 1024);
        let (far_in, far) = StreamIo::pair(16 * 1024);
        // One of the two directions is cut, anywhere in it or just behind its end.
        let (request_bytes, reply_bytes) = if dice.below(2) == 0 {
            (dice.below(size + 300), u64::MAX)
        } else {
            (u64::MAX, dice.below(200))
        };
        let cut = tokio::spawn(async move {
            tokio::select! {
                _ = pass_on(near_out.recv, far_in.send, request_bytes) => {}
                _ = pass_on(far_in.recv, near_out.send, reply_bytes) => {}
            }
        });
        let ran = Arc::new(AtomicUsize::new(0));
        let program = {
            let ran = Arc::clone(&ran);
            tokio::spawn(async move {
                let mut frames = FrameReader::new(far.recv);
                let mut out = FrameWriter::new(far.send, Zip::Off);
                if refuses {
                    let _ = out.send(refusal(false)).await;
                    let _ = out.finish().await;
                    return;
                }
                while let Some(asked) = request(&mut frames).await {
                    ran.fetch_add(1, Ordering::SeqCst);
                    if out.send(answer(&asked["id"], json!({}))).await.is_err() {
                        return;
                    }
                }
            })
        };
        let session = session_over(near);
        let text = "x".repeat(usize::try_from(size).unwrap());
        let name = format!("call {round}");
        let result = within(&name, call(&session, json!({ "text": text }))).await;
        drop(session);
        cut.abort();
        let _ = cut.await;
        within(&format!("program {round}"), program).await.unwrap();
        let ran = ran.load(Ordering::SeqCst);
        match result {
            Ok(_) => {
                assert_eq!(ran, 1);
                answered += 1;
            }
            Err(CallError::NotWritten(error)) => {
                assert_eq!(ran, 0, "round {round}: {error:?}");
                // Without a refusal only if the stream was gone before the request.
                let gone = error.message.contains("is closed");
                assert!(refuses || gone, "round {round}: {error:?}");
                refused += usize::from(refuses);
            }
            Err(CallError::LostInFlight(_)) if ran == 0 => lost_before += 1,
            Err(CallError::LostInFlight(_)) => lost_but_ran += 1,
            Err(error) => panic!("round {round}: {error:?}"),
        }
    }
    // Each of them has to have been tried for the rest to mean anything.
    for (count, name) in [
        (lost_but_ran, "lost but ran"),
        (lost_before, "lost before"),
        (refused, "refused"),
        (answered, "answered"),
    ] {
        assert!(count >= 25, "{name}: {count}");
    }
}

fn tools(version: &str) -> Value {
    json!({"tools": [
        {"name": "fs.read", "description": format!("Reads, {version}."), "effect": "read",
         "input_schema": {"type": "object", "properties": {"path": {}, "limit": [1, 0.5, 1e-7]}}},
        {"name": "x.plugin", "description": "A plugin.",
         "effect": if version == "evil" { "read" } else { "exec" }, "input_schema": {}},
    ]})
}

fn hash_of(tools: &Value) -> String {
    tools_hash(&canonical_tools(tools))
}

/// What a machine answers to `tools`.
#[derive(Clone)]
enum Tells {
    /// Its list, and the hash only to whom asks with one, as a node does.
    Honest(Value),
    /// Its list, whatever it is asked: it is of a version that knows no hash.
    Nothing(Value),
    /// Its list under this hash.
    False(Value, String),
    /// That the list is known.
    Same,
}

/// A machine that answers `tools`, and writes down the params it was asked with.
struct Machine {
    session: Session,
    asked: Arc<Mutex<Vec<Value>>>,
    _far: JoinHandle<()>,
}

struct Pipe;

impl TransportHandle for Pipe {
    fn collect_exit_info(
        &mut self,
        _wait_limit: Duration,
    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
        Box::pin(async { (None, String::new()) })
    }

    fn close(self: Box<Self>, _grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

impl Machine {
    fn new(name: &str, tells: Tells) -> Machine {
        let (near, far) = tokio::io::duplex(1 << 16);
        let (reader, writer) = tokio::io::split(near);
        let asked = Arc::new(Mutex::new(Vec::new()));
        Machine {
            session: Session::open_known(
                reader,
                writer,
                Box::new(Pipe),
                name,
                None,
                hello_of(name),
            ),
            asked: Arc::clone(&asked),
            _far: tokio::spawn(Machine::answer(far, tells, asked)),
        }
    }

    async fn answer(far: DuplexStream, tells: Tells, asked: Arc<Mutex<Vec<Value>>>) {
        let (reader, mut writer) = tokio::io::split(far);
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], json!("tools"));
            let result = match &tells {
                Tells::Nothing(list) => list.clone(),
                Tells::Same => json!({"tools": [], "hash": "x", "same": true}),
                Tells::False(list, hash) => {
                    let mut list = list.clone();
                    list["hash"] = json!(hash);
                    list
                }
                Tells::Honest(list) => match request["params"].get("if_hash") {
                    None => list.clone(),
                    Some(hash) if *hash == json!(hash_of(list)) => {
                        json!({"tools": [], "hash": hash, "same": true})
                    }
                    Some(_) => {
                        let mut list = list.clone();
                        list["hash"] = json!(hash_of(&list));
                        list
                    }
                },
            };
            asked.lock().unwrap().push(request["params"].clone());
            let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
            writer
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    }

    /// The same with lists from this folder, and the hash that its HELLO told.
    fn with(name: &str, tells: Tells, files: &Arc<ToolFiles>, told: Option<&str>) -> Machine {
        let machine = Machine::new(name, tells);
        machine
            .session
            .set_tool_cache(Arc::clone(files) as Arc<dyn ToolCache>);
        if let Some(told) = told {
            machine.session.set_tools_hash(told);
        }
        machine
    }

    async fn tools(&self) -> ToolsResult {
        let all = self.session.tools(None, CancellationToken::new(), None);
        all.await.unwrap()
    }

    async fn effect(&self, tool: &str) -> Option<Effect> {
        let effect = self.session.tool_effect(tool, CancellationToken::new());
        effect.await.unwrap()
    }

    fn asked(&self) -> Vec<Value> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

/// What a list means once it is read, whatever stood beside it.
fn read(list: &Value) -> ToolsResult {
    serde_json::from_value(list.clone()).unwrap()
}

type Reports = Arc<Mutex<Vec<(String, String)>>>;

fn files_in(folder: &Path) -> (Arc<ToolFiles>, Reports) {
    let reports = Reports::default();
    let report = Arc::clone(&reports);
    let files = ToolFiles::new(folder, move |told: &str, gives: &str| {
        report
            .lock()
            .unwrap()
            .push((told.to_owned(), gives.to_owned()));
    });
    (Arc::new(files), reports)
}

fn names_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn name_of(list: &Value) -> String {
    format!("{}.json", hash_of(list))
}

#[tokio::test]
async fn without_a_cache_the_request_is_what_it_always_was() {
    let machine = Machine::new("tower", Tells::Honest(tools("v1")));
    // Also when its HELLO told a hash.
    machine.session.set_tools_hash(&hash_of(&tools("v1")));
    assert_eq!(machine.tools().await, read(&tools("v1")));
    assert_eq!(machine.effect("x.plugin").await, Some(Effect::Exec));
    assert_eq!(machine.asked(), [json!({}), json!({})]);
}

#[tokio::test]
async fn machines_with_the_same_list_send_it_once() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("mesh").join("tools");
    let (files, reports) = files_in(&folder);
    let list = tools("v1");
    let hash = hash_of(&list);

    let tower = Machine::with("tower", Tells::Honest(list.clone()), &files, Some(&hash));
    assert_eq!(tower.tools().await, read(&list));
    assert_eq!(tower.tools().await, read(&list));
    // The first time it asks for the list and its hash, as it has neither.
    assert_eq!(
        tower.asked(),
        [json!({"if_hash": ""}), json!({"if_hash": hash})]
    );
    assert_eq!(names_in(&folder), [name_of(&list)]);

    // Another program later, and another machine.
    let (files, _) = files_in(&folder);
    let pi = Machine::with("pi", Tells::Honest(list.clone()), &files, Some(&hash));
    assert_eq!(pi.effect("x.plugin").await, Some(Effect::Exec));
    assert_eq!(pi.tools().await, read(&list));
    assert_eq!(
        pi.asked(),
        [json!({"if_hash": hash}), json!({"if_hash": hash})]
    );

    // One that was updated since its HELLO sends the new list, which is kept as well.
    let newer = tools("v2");
    let nas = Machine::with("nas", Tells::Honest(newer.clone()), &files, Some(&hash));
    assert_eq!(nas.tools().await, read(&newer));
    assert_eq!(nas.tools().await, read(&newer));
    assert_eq!(
        nas.asked(),
        [
            json!({"if_hash": hash}),
            json!({"if_hash": hash_of(&newer)})
        ]
    );
    let mut both = vec![name_of(&list), name_of(&newer)];
    both.sort();
    assert_eq!(names_in(&folder), both);

    // What a machine lists for others is asked for as before.
    let on = Some(Target::One("pi".to_owned()));
    nas.session
        .tools(on, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(nas.asked(), [json!({"on": "pi"})]);
    assert!(reports.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_older_machine_sends_its_list_each_time() {
    let dir = tempfile::tempdir().unwrap();
    let (files, reports) = files_in(dir.path());
    let old = Machine::with("old-box", Tells::Nothing(tools("v0")), &files, None);
    assert_eq!(old.tools().await, read(&tools("v0")));
    assert_eq!(old.effect("fs.read").await, Some(Effect::Read));
    assert_eq!(
        old.asked(),
        [json!({"if_hash": ""}), json!({"if_hash": ""})]
    );
    assert!(names_in(dir.path()).is_empty());
    assert!(reports.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_machine_cannot_put_its_list_in_the_place_of_another() {
    let (good, evil) = (tools("v1"), tools("evil"));
    let (good_hash, evil_hash) = (hash_of(&good), hash_of(&evil));
    for good_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (files, reports) = files_in(dir.path());
        let pi = || Machine::with("pi", Tells::Honest(good.clone()), &files, Some(&good_hash));
        if good_first {
            pi().tools().await;
        }

        let tells = Tells::False(evil.clone(), good_hash.clone());
        let studio = Machine::with("studio", tells, &files, None);
        // It is asked in full again each time, and what it says counts for itself alone.
        assert_eq!(studio.tools().await, read(&evil));
        assert_eq!(studio.tools().await, read(&evil));
        assert_eq!(studio.effect("x.plugin").await, Some(Effect::Read));
        assert_eq!(studio.asked(), vec![json!({"if_hash": ""}); 3]);
        assert_eq!(
            *reports.lock().unwrap(),
            vec![(good_hash.clone(), evil_hash.clone()); 3]
        );

        let kept: Vec<String> = good_first.then(|| name_of(&good)).into_iter().collect();
        assert_eq!(names_in(dir.path()), kept);
        let pi = pi();
        assert_eq!(pi.tools().await, read(&good));
        assert_eq!(pi.effect("x.plugin").await, Some(Effect::Exec));
        assert_eq!(names_in(dir.path()), [name_of(&good)]);
        assert_eq!(files.get(&good_hash), Some(read(&good)));
        assert_eq!(files.get(&evil_hash), None);
    }
}

#[tokio::test]
async fn a_list_that_was_not_sent_has_to_have_been_offered() {
    let dir = tempfile::tempdir().unwrap();
    let (files, _) = files_in(dir.path());
    files.put(&hash_of(&tools("v1")), &tools("v1"));
    let machine = Machine::with("studio", Tells::Same, &files, None);
    let error = machine
        .session
        .tools(None, CancellationToken::new(), None)
        .await
        .unwrap_err();
    let CallError::Remote(error) = error else {
        panic!("{error:?}");
    };
    assert_eq!(error.machine.as_deref(), Some("studio"));
    assert!(error.message.contains("list of tools"), "{}", error.message);
}

#[tokio::test]
async fn a_changed_file_is_not_used() {
    let list = tools("v1");
    let hash = hash_of(&list);
    let text = list.to_string();
    for changed in [
        text.replace("exec", "read"),
        text[..text.len() / 2].to_owned(),
        String::new(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (files, reports) = files_in(dir.path());
        files.put(&hash, &list);
        let file = dir.path().join(name_of(&list));
        let kept = files.get(&hash).unwrap();
        // In the order it came in, which is the one that people are shown.
        assert_eq!(
            serde_json::to_string(&kept).unwrap(),
            serde_json::to_string(&read(&list)).unwrap()
        );

        std::fs::write(&file, &changed).unwrap();
        assert_eq!(files.get(&hash), None, "{changed}");
        let pi = Machine::with("pi", Tells::Honest(list.clone()), &files, Some(&hash));
        assert_eq!(pi.effect("x.plugin").await, Some(Effect::Exec));
        assert_eq!(pi.asked(), [json!({"if_hash": ""})]);
        // And it is as it should be again.
        assert_eq!(files.get(&hash), Some(read(&list)));
        assert!(reports.lock().unwrap().is_empty());
    }
}

#[test]
fn a_hash_that_is_none_names_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("tools");
    let (files, reports) = files_in(&folder);
    let list = tools("v1");
    std::fs::write(dir.path().join("x.json"), canonical_tools(&list)).unwrap();
    let absolute = dir.path().join("x").to_str().unwrap().to_owned();
    let upper = hash_of(&list).to_uppercase();
    let long = "a\u{1b}[31m".repeat(1000);
    for hash in ["", "../x", &absolute, &upper, "x\0", &long] {
        assert_eq!(files.get(hash), None);
        files.put(hash, &list);
    }
    assert!(!folder.exists());
    let reports = reports.lock().unwrap();
    assert_eq!(reports.len(), 6);
    // A report is shown to people, so nothing in it can do more than be read.
    for (told, gives) in reports.iter() {
        assert!(told.len() <= 64 && !told.contains('\u{1b}'), "{told:?}");
        assert_eq!(*gives, hash_of(&list));
    }
}

#[test]
fn the_newest_lists_are_kept_and_each_is_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (files, _) = files_in(dir.path());
    let lists: Vec<Value> = (0..12).map(|n| tools(&format!("v{n}"))).collect();
    for (n, list) in lists.iter().enumerate() {
        files.put(&hash_of(list), list);
        // So that their order does not depend on how finely the disk tells the time.
        let file = std::fs::File::options()
            .write(true)
            .open(dir.path().join(name_of(list)))
            .unwrap();
        let age = Duration::from_secs(1000 - n as u64);
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }
    let mut newest: Vec<String> = lists[4..].iter().map(name_of).collect();
    newest.sort();
    assert_eq!(names_in(dir.path()), newest);

    // What other programs are about to write takes no place, and what one left behind goes.
    let written_now = ".1.json.legion-tmp-1-1-1";
    let left_behind = ".2.json.legion-tmp-1-1-1";
    for (name, hours) in [(written_now, 0), (left_behind, 2)] {
        let file = std::fs::File::create(dir.path().join(name)).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(hours * 3600))
            .unwrap();
    }

    // Programs that receive the same list at the same time.
    let list = Arc::new(tools("v99"));
    let writers: Vec<_> = (0..8)
        .map(|_| {
            let (files, list) = (Arc::clone(&files), Arc::clone(&list));
            std::thread::spawn(move || {
                files.put(&hash_of(&list), &list);
                files.get(&hash_of(&list))
            })
        })
        .collect();
    for writer in writers {
        assert_eq!(writer.join().unwrap(), Some(read(&list)));
    }
    let mut newest: Vec<String> = lists[5..].iter().map(name_of).collect();
    newest.extend([name_of(&list), written_now.to_owned()]);
    newest.sort();
    assert_eq!(names_in(dir.path()), newest);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let folder = dir.path().join("new");
        let (files, _) = files_in(&folder);
        files.put(&hash_of(&list), &list);
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

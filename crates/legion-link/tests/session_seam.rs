//! Sessions over a transport that has already said who is there: the first request without `hello`,
//! and what becomes of a call whose stream broke.

#![allow(clippy::unwrap_used)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use legion_link::{
    CallError, CancellationToken, Session, TransportHandle,
    proto::{CallParams, ErrorBody, ErrorCode, EventSink, HelloResult, PROTOCOL},
};
use legion_wire::channel::{ChannelEnd, End, EndMsg, FailMsg, Gather, channel};
use legion_wire::{Code, Frame, FrameReader, FrameWriter, StreamIo, Zip, tag};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

async fn call(session: &Session, args: Value) -> Result<Value, CallError> {
    let params = CallParams {
        tool: "t.run".to_owned(),
        args,
        as_principal: None,
        on: None,
        hops: 0,
    };
    session
        .call(params, CancellationToken::new(), EventSink::discard(), None)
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
        // Whether it stops reading, and how long after that it gives its reason.
        for (stops, pause) in [(false, 0), (true, 0), (true, 300)] {
            let (session, far) = over_a_stream();
            let last = last.clone();
            let far = tokio::spawn(async move {
                let recv = (!stops).then_some(far.recv);
                tokio::time::sleep(Duration::from_millis(pause)).await;
                let mut out = FrameWriter::new(far.send, Zip::Off);
                out.send(last).await.unwrap();
                let _ = out.finish().await;
                drop(recv);
            });
            let error = call(&session, large()).await.unwrap_err();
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
    // It takes nothing more, and keeps the stream open without a word.
    drop(far.recv);
    let started = tokio::time::Instant::now();
    let error = call(&session, large()).await.unwrap_err();
    assert!(matches!(error, CallError::LostInFlight(_)), "{error:?}");
    let took = started.elapsed();
    assert!(
        (Duration::from_secs(2)..Duration::from_millis(2500)).contains(&took),
        "{took:?}"
    );
    drop(far.send);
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
        let result = call(&session, json!({ "text": text })).await;
        drop(session);
        cut.abort();
        let _ = cut.await;
        program.await.unwrap();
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

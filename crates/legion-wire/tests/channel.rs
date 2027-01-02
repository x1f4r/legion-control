//! The bytes of a program on another machine over a stream that may break at any moment.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::channel::{
    ChannelEnd, ChannelReader, ChannelWriter, ChildIo, End, EndMsg, FailMsg, Gather, Progress,
    channel, has_id, serve_child,
};
use legion_wire::{
    Code, Ended, Frame, FrameReader, FrameWriter, MAX_DATA, StreamIo, Zip, ended, tag,
};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream, ReadBuf, duplex};
use tokio::sync::oneshot;
use tokio::time::{Instant, Sleep, sleep, timeout};
use tokio_util::sync::CancellationToken;

const BUFFER: usize = 64 * 1024;

fn busy(ran: bool) -> Frame {
    FailMsg {
        error: ErrorBody::new(ErrorCode::Busy, "No room."),
        ran,
    }
    .frame()
}

/// Bytes that do not pack.
fn noise(size: usize) -> Vec<u8> {
    let mut state = 88_172_645_463_325_252u64;
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 32) as u8
    })
    .take(size)
    .collect()
}

fn end(code: i32) -> Frame {
    Frame::json(
        tag::END,
        &EndMsg {
            code,
            ..EndMsg::default()
        },
    )
}

/// The far end of a stream, as frames.
struct Far {
    frames: FrameReader<legion_wire::BoxRead>,
    out: FrameWriter<legion_wire::BoxWrite>,
}

fn pair(gather: Gather) -> ((ChannelReader, ChannelWriter, ChannelEnd), Far) {
    pair_with(gather, Zip::Auto)
}

fn pair_with(gather: Gather, zip: Zip) -> ((ChannelReader, ChannelWriter, ChannelEnd), Far) {
    let (near, far) = StreamIo::pair(BUFFER);
    (
        channel(near, gather, zip),
        Far {
            frames: FrameReader::new(far.recv),
            out: FrameWriter::new(far.send, Zip::Auto),
        },
    )
}

#[tokio::test]
async fn a_program_gets_its_input_and_ends_cleanly() {
    let ((mut reader, mut writer, end_of), mut far) = pair(Gather::Line);
    writer.write_all(b"{\"id\":1}\n").await.unwrap();
    writer.flush().await.unwrap();
    writer.shutdown().await.unwrap();
    let request = far.frames.next().await.unwrap().unwrap();
    assert_eq!(
        (request.tag, &request.body[..]),
        (tag::MARK, &b"{\"id\":1}\n"[..])
    );
    assert_eq!(far.frames.next().await.unwrap().unwrap().tag, tag::EOF);
    far.out
        .send_all(vec![
            Frame::new(tag::ERR, vec![b'e'; 9000]),
            Frame::new(tag::ERR, &b"last words"[..]),
            Frame::new(tag::DATA, &b"out"[..]),
            end(3),
        ])
        .await
        .unwrap();
    far.out.finish().await.unwrap();
    let mut all = String::new();
    reader.read_to_string(&mut all).await.unwrap();
    assert_eq!(all, "out");
    assert_eq!(end_of.finished().await, End::Clean { code: 3 });
    assert_eq!(end_of.nothing_ran(), None);
    let tail = end_of.stderr_tail();
    assert_eq!(tail.len(), 8 * 1024);
    assert!(tail.starts_with('e') && tail.ends_with("last words"));
    // Our direction ends cleanly as well, and not before the far one.
    assert!(far.frames.next().await.unwrap().is_none());
}

#[tokio::test]
async fn a_refusal_says_that_nothing_ran() {
    let ((mut reader, mut writer, end_of), mut far) = pair(Gather::Line);
    writer.write_all(b"{\"id\":1}\n").await.unwrap();
    writer.flush().await.unwrap();
    far.out.send(busy(false)).await.unwrap();
    assert!(reader.read_u8().await.is_err());
    assert_eq!(end_of.nothing_ran().unwrap().code, ErrorCode::Busy);
    assert!(matches!(end_of.finished().await, End::Failed(error) if error.message == "No room."));

    // Not if it is not the first thing that came, and not if it says that something did.
    for frames in [
        vec![Frame::new(tag::DATA, &b"x"[..]), busy(false)],
        vec![busy(true)],
        vec![Frame::new(
            tag::FAIL,
            &br#"{"error":{"code":"busy","message":"m"}}"#[..],
        )],
    ] {
        let ((_reader, _writer, end_of), mut far) = pair(Gather::Line);
        far.out.send_all(frames).await.unwrap();
        assert!(matches!(end_of.finished().await, End::Failed(_)));
        assert_eq!(end_of.nothing_ran(), None);
    }
}

#[tokio::test]
async fn a_clean_end_in_place_of_an_answer_says_that_nothing_ran() {
    // A program that ends by itself has answered everything it took, so the rest it never saw.
    for before in [vec![], vec![Frame::new(tag::DATA, &b"{}\n"[..])]] {
        for (gather, code, nothing) in [
            (Gather::Line, 0, true),
            (Gather::Line, 1, false),
            (Gather::Line, -1, false),
            (Gather::Block, 0, false),
            (Gather::Block, 1, false),
        ] {
            let ((mut reader, mut writer, end_of), mut far) = pair(gather);
            writer.write_all(b"{\"id\":1}\n").await.unwrap();
            writer.flush().await.unwrap();
            let mut frames = before.clone();
            frames.push(end(code));
            far.out.send_all(frames).await.unwrap();
            far.out.finish().await.unwrap();
            let mut all = Vec::new();
            reader.read_to_end(&mut all).await.unwrap();
            // Whoever sees the end of the data knows it already.
            let said = end_of.nothing_ran();
            assert_eq!(said.is_some(), nothing, "{gather:?} {code}");
            assert_eq!(end_of.finished().await, End::Clean { code });
            if let Some(error) = said {
                assert_eq!(error.code, ErrorCode::Unreachable);
                assert!(error.hint.is_some());
            }
        }
    }
    // An end that only broke off is none, whatever came before it.
    let ((_reader, _writer, end_of), far) = pair(Gather::Line);
    drop(far);
    assert!(matches!(end_of.finished().await, End::Cut(_)));
    assert_eq!(end_of.nothing_ran(), None);
}

#[tokio::test]
async fn a_reason_keeps_no_control_character() {
    let (text, clean) = ("a\u{1b}[2J\u{9b}b\r\n", "a[2Jb");
    let ((mut reader, _writer, end_of), mut far) = pair(Gather::Line);
    let fail = json!({
        "error": {
            "code": text,
            "message": text,
            "hint": text,
            "machine": text,
            "details": {text: [1, text, {"in": text}]},
        },
        "ran": false,
    });
    far.out.send(Frame::json(tag::FAIL, &fail)).await.unwrap();
    // All three ways to learn of it.
    let said = reader.read_u8().await.unwrap_err();
    assert_eq!(said.to_string(), format!("failed: {clean} ({clean})"));
    let error = end_of.nothing_ran().unwrap();
    assert_eq!(
        serde_json::to_value(&error).unwrap(),
        json!({
            "code": "failed",
            "message": clean,
            "hint": clean,
            "machine": clean,
            "details": {clean: [1, clean, {"in": clean}], "unknown_code": clean},
        })
    );
    assert_eq!(end_of.finished().await, End::Failed(error));

    assert!(FailMsg::read(&Frame::json(tag::OK, &fail)).is_err());
    assert!(FailMsg::read(&Frame::json(tag::FAIL, &json!({"ran": false}))).is_err());
}

#[tokio::test]
async fn complaints_keep_their_lines_and_no_other_control_character() {
    let ((_reader, _writer, end_of), mut far) = pair(Gather::Line);
    far.out
        .send_all(vec![
            Frame::new(tag::ERR, &b"\x1b]0;x\x07one\r\n\ttwo\xc2"[..]),
            Frame::new(tag::ERR, &b"\x9b2J\x7f\n"[..]),
            end(1),
        ])
        .await
        .unwrap();
    end_of.finished().await;
    assert_eq!(end_of.stderr_tail(), "]0;xone\n\ttwo2J\n");
}

#[tokio::test]
async fn a_refusal_is_heard_while_a_long_request_is_still_written() {
    let ((mut reader, mut writer, end_of), far) = pair_with(Gather::Line, Zip::Off);
    let writing = tokio::spawn(async move {
        let mut line = vec![b'x'; 4 * MAX_DATA];
        line.extend_from_slice(b"\n");
        writer.write_all(&line).await?;
        writer.flush().await
    });
    sleep(Duration::from_millis(20)).await;
    assert!(!writing.is_finished(), "the request did not fill the way");
    let Far { frames, mut out } = far;
    // The far side stops listening before its reason is out.
    drop(frames);
    let error = writing.await.unwrap().unwrap_err();
    assert!(ended(&error).is_some(), "{error}");
    assert_eq!(end_of.nothing_ran(), None);
    out.send(busy(false)).await.unwrap();
    assert!(reader.read_u8().await.is_err());
    assert_eq!(end_of.nothing_ran().unwrap().code, ErrorCode::Busy);
}

#[tokio::test]
async fn a_reset_that_means_nothing_ran_is_taken_for_it() {
    for code in Code::ALL {
        let (near, far) = StreamIo::pair(BUFFER);
        let (mut reader, _writer, end_of) = channel(near, Gather::Line, Zip::Auto);
        far.reset_with.set(code);
        drop(far);
        let error = reader.read_u8().await.unwrap_err();
        let nothing = Ended::stream(code).nothing_ran();
        assert_eq!(end_of.nothing_ran().is_some(), nothing, "{code}");
        if !nothing {
            assert!(matches!(end_of.finished().await, End::Cut(_)));
            assert_eq!(ended(&error), Some(&Ended::stream(code)));
        }
    }
}

#[tokio::test]
async fn a_cut_is_never_a_clean_end() {
    let mut whole = Vec::new();
    {
        let mut out = FrameWriter::new(&mut whole, Zip::Off);
        let frames = vec![Frame::new(tag::DATA, &b"some output\n"[..]), end(0)];
        out.send_all(frames).await.unwrap();
    }
    for cut in 0..=whole.len() {
        for finish in [true, false] {
            let (near, mut far) = StreamIo::pair(BUFFER);
            let (mut reader, _writer, end_of) = channel(near, Gather::Block, Zip::Off);
            far.send.write_all(&whole[..cut]).await.unwrap();
            if finish || cut == whole.len() {
                // Even a stream that is finished has not ended without an END.
                far.send.shutdown().await.unwrap();
            } else {
                // Let the reader take what came before the reset takes it away.
                tokio::task::yield_now().await;
                drop(far.send);
            }
            let read = reader.read_to_end(&mut Vec::new()).await;
            let end = end_of.finished().await;
            if cut == whole.len() {
                read.unwrap();
                assert_eq!(end, End::Clean { code: 0 });
            } else {
                read.unwrap_err();
                assert!(matches!(end, End::Cut(_)), "{cut}: {end:?}");
                assert_eq!(end_of.nothing_ran(), None);
            }
        }
    }
}

#[tokio::test]
async fn a_dropped_writer_is_a_cut_and_a_cancelled_one_is_cancelled() {
    let ((_reader, writer, _end), mut far) = pair(Gather::Line);
    drop(writer);
    let error = far.frames.next().await.unwrap_err();
    assert!(
        matches!(error, legion_wire::WireError::End(ended) if ended == Ended::stream(Code::Cut)),
        "{error}"
    );

    let ((mut reader, mut writer, end_of), mut far) = pair(Gather::Line);
    writer.shutdown().await.unwrap();
    assert_eq!(far.frames.next().await.unwrap().unwrap().tag, tag::EOF);
    end_of.abort();
    let error = far.frames.next().await.unwrap_err();
    assert!(
        matches!(error, legion_wire::WireError::End(ended) if ended == Ended::stream(Code::Cancelled)),
        "{error}"
    );
    assert!(reader.read_u8().await.is_err());
    assert!(matches!(end_of.finished().await, End::Cut(_)));
    // What the far side still wants to say is stopped as well.
    let error = far.out.send(end(0)).await.unwrap_err();
    assert_eq!(error.code(), Code::Cancelled);
}

#[tokio::test]
async fn a_stream_that_nobody_holds_is_given_up() {
    let ((reader, mut writer, end_of), mut far) = pair(Gather::Block);
    writer.shutdown().await.unwrap();
    drop(writer);
    drop(end_of);
    assert_eq!(far.frames.next().await.unwrap().unwrap().tag, tag::EOF);
    // The reader alone keeps it.
    assert!(
        timeout(Duration::from_millis(20), far.frames.next())
            .await
            .is_err()
    );
    drop(reader);
    far.frames.next().await.unwrap_err();
}

#[tokio::test]
async fn a_reader_that_is_gone_does_not_stop_the_rest() {
    let ((reader, mut writer, end_of), mut far) = pair(Gather::Block);
    drop(reader);
    writer.write_all(b"content").await.unwrap();
    writer.shutdown().await.unwrap();
    drop(writer);
    for _ in 0..20 {
        let output = Frame::new(tag::DATA, vec![0; MAX_DATA]);
        far.out.send(output).await.unwrap();
    }
    far.out.send(end(0)).await.unwrap();
    assert_eq!(end_of.finished().await, End::Clean { code: 0 });
}

#[tokio::test]
async fn data_ends_where_the_far_side_says_so_and_the_stream_later() {
    let ((mut reader, _writer, end_of), mut far) = pair(Gather::Block);
    let data = Frame::new(tag::DATA, &b"all"[..]);
    let eof = Frame::new(tag::EOF, Bytes::new());
    far.out.send_all(vec![data, eof.clone()]).await.unwrap();
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert_eq!(all, b"all");
    far.out.send(end(7)).await.unwrap();
    assert_eq!(end_of.finished().await, End::Clean { code: 7 });

    let ((_reader, _writer, end_of), mut far) = pair(Gather::Block);
    let more = Frame::new(tag::DATA, &b"more"[..]);
    far.out.send_all(vec![eof, more]).await.unwrap();
    assert!(matches!(end_of.finished().await, End::Cut(_)));
    let error = far.frames.next().await.unwrap_err();
    assert_eq!(error.code(), Code::Protocol);
}

#[tokio::test(start_paused = true)]
async fn blocks_are_sent_when_the_source_pauses() {
    let ((_reader, mut writer, _end), mut far) = pair(Gather::Block);
    writer.write_all(b"one ").await.unwrap();
    writer.write_all(b"two").await.unwrap();
    let started = Instant::now();
    let block = far.frames.next().await.unwrap().unwrap();
    assert_eq!((block.tag, &block.body[..]), (tag::DATA, &b"one two"[..]));
    assert!(started.elapsed() < Duration::from_millis(5));
    // A flush does not wait for the pause, and half a line goes as data.
    writer.write_all(b"three").await.unwrap();
    writer.flush().await.unwrap();
    assert_eq!(far.frames.next().await.unwrap().unwrap().body, b"three"[..]);

    let ((_reader, mut writer, _end), mut far) = pair(Gather::Line);
    writer.write_all(b"{\"id\":").await.unwrap();
    assert!(
        timeout(Duration::from_secs(60), far.frames.next())
            .await
            .is_err()
    );
    writer.flush().await.unwrap();
    writer.write_all(b"5}\n").await.unwrap();
    let front = far.frames.next().await.unwrap().unwrap();
    let back = far.frames.next().await.unwrap().unwrap();
    assert_eq!((front.tag, back.tag), (tag::DATA, tag::MARK));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_flush_is_not_taken_for_the_next_one() {
    let ((_reader, mut writer, _end), mut far) = pair_with(Gather::Block, Zip::Off);
    // More than the way holds, so the flush has to wait.
    writer.write_all(&[1; BUFFER * 2]).await.unwrap();
    assert!(
        timeout(Duration::from_millis(50), writer.flush())
            .await
            .is_err()
    );
    let more = tokio::spawn(async move {
        writer.write_all(&[2; BUFFER * 2]).await.unwrap();
        writer.flush().await.unwrap();
        writer
    });
    let first = far.frames.next().await.unwrap().unwrap();
    assert!(first.body.iter().all(|byte| *byte == 1));
    sleep(Duration::from_millis(50)).await;
    assert!(!more.is_finished(), "the second flush did not wait");
    far.frames.next().await.unwrap().unwrap();
    more.await.unwrap();
}

#[tokio::test]
async fn a_line_with_a_secret_goes_as_it_is() {
    for (line, packed) in [("x", true), ("ghp_x", false)] {
        let (near, mut far) = StreamIo::pair(BUFFER);
        let (_reader, mut writer, _end) = channel(near, Gather::Line, Zip::Auto);
        let line = format!("{{\"id\":1,\"a\":\"{}{line}\"}}\n", " ".repeat(5000));
        writer.write_all(line.as_bytes()).await.unwrap();
        let head = far.recv.read_u8().await.unwrap();
        assert_eq!(head, tag::MARK | if packed { 0x80 } else { 0 });
    }
}

// ---------------------------------------------------------------------------------------------
// The far side.

/// A program in this process.
struct Fake {
    stopped: Arc<AtomicUsize>,
    io: ChildIo,
}

/// `body` gets the program's input, output and error output, and gives its exit code. It is aborted
/// when it is stopped.
fn fake<F>(body: impl FnOnce(DuplexStream, DuplexStream, DuplexStream) -> F) -> Fake
where
    F: Future<Output = i32> + Send + 'static,
{
    let (stdin, input) = duplex(BUFFER);
    let (output, stdout) = duplex(BUFFER);
    let (errors, stderr) = duplex(BUFFER);
    let (exited, exit) = oneshot::channel();
    let running = body(input, output, errors);
    let program = tokio::spawn(async move {
        let _ = exited.send(running.await);
    });
    let stopped = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&stopped);
    Fake {
        stopped,
        io: ChildIo {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr: Box::new(stderr),
            exit: Box::pin(async move { exit.await.unwrap_or(-1) }),
            stop: Box::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
                program.abort();
            }),
        },
    }
}

fn serve(
    io: StreamIo,
    child: ChildIo,
    gather: Gather,
) -> (tokio::task::JoinHandle<End>, Progress, CancellationToken) {
    let (progress, gone) = (Progress::new(), CancellationToken::new());
    let task = tokio::spawn(serve_child(
        io,
        child,
        Zip::Auto,
        gather,
        progress.clone(),
        gone.clone(),
    ));
    (task, progress, gone)
}

#[tokio::test]
async fn both_halves_together_carry_everything() {
    const SIZE: usize = 20 * MAX_DATA + 12_345;
    let input: Vec<u8> = (0..SIZE).map(|at| (at / 3 % 251) as u8).collect();
    for gather in [Gather::Line, Gather::Block] {
        let (near, far) = StreamIo::pair(BUFFER);
        let child = fake(|mut input, mut output, mut errors| async move {
            tokio::io::copy(&mut input, &mut output).await.unwrap();
            errors.write_all(b"copied").await.unwrap();
            4
        });
        let (served, progress, _gone) = serve(far, child.io, gather);
        let (mut reader, mut writer, end_of) = channel(near, gather, Zip::Auto);
        let sent = input.clone();
        let writing = tokio::spawn(async move {
            for piece in sent.chunks(300_001) {
                writer.write_all(piece).await.unwrap();
            }
            writer.shutdown().await.unwrap();
        });
        let mut all = Vec::new();
        reader.read_to_end(&mut all).await.unwrap();
        assert!(all == input, "something else came back");
        writing.await.unwrap();
        assert_eq!(end_of.finished().await, End::Clean { code: 4 });
        assert_eq!(served.await.unwrap(), End::Clean { code: 4 });
        assert_eq!(end_of.stderr_tail(), "copied");
        assert_eq!(child.stopped.load(Ordering::Relaxed), 0);
        assert!(progress.moved() <= Instant::now());
    }
}

#[tokio::test]
async fn calls_are_counted_on_the_far_side_too() {
    let (near, far) = StreamIo::pair(BUFFER);
    let (answer, mut asked) = duplex(64);
    let child = fake(|mut input, mut output, _errors| async move {
        let mut line = [0; 9];
        input.read_exact(&mut line).await.unwrap();
        asked.read_u8().await.unwrap();
        output
            .write_all(b"{\"method\":\"event\"}\n{\"id\":1,\"result\":0}\n")
            .await
            .unwrap();
        input.read_u8().await.unwrap_err();
        0
    });
    let (served, progress, _gone) = serve(far, child.io, Gather::Line);
    let (mut reader, mut writer, _end) = channel(near, Gather::Line, Zip::Auto);
    writer.write_all(b"{\"id\":1}\n").await.unwrap();
    while progress.calls() == 0 {
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(progress.calls(), 1);
    { answer }.write_u8(1).await.unwrap();
    let mut lines = [0; 39];
    reader.read_exact(&mut lines).await.unwrap();
    assert_eq!(progress.calls(), 0);
    writer.shutdown().await.unwrap();
    assert_eq!(served.await.unwrap(), End::Clean { code: 0 });
}

/// A program that waits for ever, whatever happens to its input.
async fn stubborn(_input: DuplexStream, _output: DuplexStream, _errors: DuplexStream) -> i32 {
    std::future::pending().await
}

#[tokio::test]
async fn a_cut_stops_the_program_at_once() {
    for abort in [false, true] {
        let (near, far) = StreamIo::pair(BUFFER);
        let child = fake(stubborn);
        let (served, _progress, _gone) = serve(far, child.io, Gather::Line);
        let (_reader, mut writer, end_of) = channel(near, Gather::Line, Zip::Auto);
        writer.write_all(b"{\"id\":1}\n").await.unwrap();
        writer.flush().await.unwrap();
        if abort {
            end_of.abort();
        } else {
            drop(writer);
        }
        let end = timeout(Duration::from_secs(2), served).await.unwrap();
        assert!(matches!(end.unwrap(), End::Cut(_)));
        assert_eq!(child.stopped.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_cut_stops_a_program_that_takes_no_input_as_well() {
    let mut runs_on = Vec::new();
    // What the near side can still send, and what fills every place on the way.
    for size in [200_000, 4 * MAX_DATA] {
        for abort in [false, true] {
            let (near, far) = StreamIo::pair(BUFFER);
            let child = fake(stubborn);
            let (served, _progress, _gone) = serve(far, child.io, Gather::Block);
            let (_reader, mut writer, end_of) = channel(near, Gather::Block, Zip::Off);
            let input = vec![0; size];
            let sent = timeout(Duration::from_secs(1), async {
                writer.write_all(&input).await.unwrap();
                writer.flush().await.unwrap();
                sleep(Duration::from_millis(20)).await;
            });
            assert_eq!(sent.await.is_ok(), size == 200_000);
            assert!(!served.is_finished());
            if abort {
                end_of.abort();
            } else {
                drop(writer);
            }
            match timeout(Duration::from_secs(2), served).await {
                Ok(end) => {
                    assert!(matches!(end.unwrap(), End::Cut(_)));
                    assert_eq!(child.stopped.load(Ordering::Relaxed), 1);
                }
                Err(_) => runs_on.push((size, abort)),
            }
        }
    }
    assert!(runs_on.is_empty(), "not stopped: {runs_on:?}");
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_that_was_dropped_half_way_is_still_one() {
    let ((_reader, mut writer, _end), mut far) = pair_with(Gather::Block, Zip::Off);
    writer.write_all(&[0; BUFFER * 2]).await.unwrap();
    assert!(
        timeout(Duration::from_millis(50), writer.shutdown())
            .await
            .is_err()
    );
    drop(writer);
    let input = far.frames.next().await.unwrap().unwrap();
    assert_eq!((input.tag, input.body.len()), (tag::DATA, BUFFER * 2));
    assert_eq!(far.frames.next().await.unwrap().unwrap().tag, tag::EOF);
}

#[tokio::test]
async fn a_cut_is_noticed_while_output_waits_for_a_reader() {
    let (near, far) = StreamIo::pair(1024);
    let child = fake(|_input, mut output, _errors| async move {
        while output.write_all(&[0; 4096]).await.is_ok() {}
        0
    });
    let (served, _progress, _gone) = serve(far, child.io, Gather::Block);
    sleep(Duration::from_millis(20)).await;
    drop(near);
    let end = timeout(Duration::from_secs(2), served).await.unwrap();
    assert!(matches!(end.unwrap(), End::Cut(_)));
}

#[tokio::test]
async fn a_right_that_ends_stops_the_program_and_is_told() {
    let (near, far) = StreamIo::pair(BUFFER);
    let child = fake(stubborn);
    let (served, _progress, gone) = serve(far, child.io, Gather::Line);
    let (_reader, mut writer, end_of) = channel(near, Gather::Line, Zip::Auto);
    writer.write_all(b"{\"id\":1}\n").await.unwrap();
    writer.flush().await.unwrap();
    gone.cancel();
    let End::Failed(error) = end_of.finished().await else {
        panic!("not told");
    };
    assert_eq!(error.code, ErrorCode::Denied);
    assert_eq!(end_of.nothing_ran(), None, "it may have run");
    assert!(matches!(served.await.unwrap(), End::Failed(_)));
    assert_eq!(child.stopped.load(Ordering::Relaxed), 1);
}

#[tokio::test(start_paused = true)]
async fn output_that_a_grandchild_holds_open_is_not_waited_for_long() {
    let (near, far) = StreamIo::pair(BUFFER);
    let child = fake(|_input, mut output, errors| async move {
        output.write_all(b"done").await.unwrap();
        tokio::spawn(async move {
            // Still says something now and then, and then only keeps it open.
            for _ in 0..3 {
                sleep(Duration::from_secs(4)).await;
                output.write_all(b".").await.unwrap();
            }
            let _keep = (output, errors);
            std::future::pending::<()>().await;
        });
        0
    });
    let (served, _progress, _gone) = serve(far, child.io, Gather::Block);
    let (mut reader, _writer, _end) = channel(near, Gather::Block, Zip::Auto);
    let started = Instant::now();
    let mut all = Vec::new();
    reader.read_to_end(&mut all).await.unwrap();
    assert_eq!(all, b"done...");
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(17) && took < Duration::from_secs(18),
        "{took:?}"
    );
    assert_eq!(served.await.unwrap(), End::Clean { code: 0 });
}

#[tokio::test(start_paused = true)]
async fn leftover_output_waits_for_a_reader_that_pauses() {
    // Once in one go, and once in two that are each sent after a pause.
    for (size, pieces) in [(4_000_000, 1), (300_000, 2)] {
        let output = noise(size);
        for _ in 0..20 {
            let (near, far) = StreamIo::pair(BUFFER);
            let written = output.clone();
            let child = fake(move |_input, mut output, errors| async move {
                tokio::spawn(async move {
                    let _errors = errors;
                    for piece in written.chunks(size / pieces) {
                        output.write_all(piece).await.unwrap();
                        sleep(Duration::from_millis(10)).await;
                    }
                });
                0
            });
            let (served, _progress, _gone) = serve(far, child.io, Gather::Block);
            let (mut reader, _writer, end_of) = channel(near, Gather::Block, Zip::Auto);
            sleep(Duration::from_secs(6)).await;
            let mut all = Vec::new();
            reader.read_to_end(&mut all).await.unwrap();
            assert_eq!(all.len(), size, "{:?}", end_of.finished().await);
            assert!(all == output, "something else came");
            assert_eq!(served.await.unwrap(), End::Clean { code: 0 });
        }
    }
}

/// Output that comes at one moment, and its end right after it.
struct Late {
    at: Pin<Box<Sleep>>,
    left: &'static [u8],
}

impl AsyncRead for Late {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        ready!(self.at.as_mut().poll(cx));
        into.put_slice(std::mem::take(&mut self.left));
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn output_that_is_there_is_read_before_it_is_given_up() {
    for _ in 0..40 {
        let (near, far) = StreamIo::pair(BUFFER);
        let mut child = fake(|_input, _output, _errors| async { 0 });
        // In the same moment in which the time for leftovers has passed.
        child.io.stdout = Box::new(Late {
            at: Box::pin(sleep(Duration::from_secs(5))),
            left: b"just in time",
        });
        let (served, _progress, _gone) = serve(far, child.io, Gather::Block);
        let (mut reader, _writer, _end) = channel(near, Gather::Block, Zip::Auto);
        let mut all = String::new();
        reader.read_to_string(&mut all).await.unwrap();
        assert_eq!(all, "just in time");
        assert_eq!(served.await.unwrap(), End::Clean { code: 0 });
    }
}

#[tokio::test]
async fn a_program_that_ends_early_ends_the_stream_cleanly() {
    let (near, far) = StreamIo::pair(BUFFER);
    let child = fake(|input, mut output, _errors| async move {
        drop(input);
        output.write_all(b"no thanks").await.unwrap();
        1
    });
    let (served, _progress, _gone) = serve(far, child.io, Gather::Block);
    let (mut reader, mut writer, end_of) = channel(near, Gather::Block, Zip::Auto);
    // It never reads, so at some point nobody takes more.
    while writer.write_all(&[0; BUFFER]).await.is_ok() {}
    let mut all = String::new();
    reader.read_to_string(&mut all).await.unwrap();
    assert_eq!(all, "no thanks");
    assert_eq!(end_of.finished().await, End::Clean { code: 1 });
    assert_eq!(served.await.unwrap(), End::Clean { code: 1 });
}

#[tokio::test]
async fn frames_that_do_not_belong_here_end_the_stream() {
    for frames in [
        vec![Frame::new(tag::OUTPUT, &b"\0\0x"[..])],
        vec![
            Frame::new(tag::EOF, Bytes::new()),
            Frame::new(tag::DATA, &b"more"[..]),
        ],
    ] {
        let (near, far) = StreamIo::pair(BUFFER);
        let child = fake(stubborn);
        let (served, _progress, _gone) = serve(far, child.io, Gather::Line);
        let mut out = FrameWriter::new(near.send, Zip::Off);
        out.send_all(frames).await.unwrap();
        assert!(matches!(served.await.unwrap(), End::Cut(_)));
        assert_eq!(child.stopped.load(Ordering::Relaxed), 1);
        let error = FrameReader::new(near.recv).next().await.unwrap_err();
        assert_eq!(error.code(), Code::Protocol);
    }
}

// ---------------------------------------------------------------------------------------------
// Counting calls from outside.

/// One message, which direction it goes in, and how many calls are in progress after it.
fn mixed(count: usize) -> Vec<(bool, String, u64)> {
    let mut open = Vec::new();
    let mut state = 88_172_645_463_325_252u64;
    let mut messages = Vec::new();
    for number in 0..count {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        // Some are long enough to be packed, and a few need several frames.
        let text = match state >> 8 & 63 {
            0 => "long words ".repeat(120_000),
            1..20 => "words ".repeat(700),
            _ => "word".to_owned(),
        };
        let (to_far, line) = match state & 3 {
            0 | 1 => {
                open.push(number);
                let line = format!(
                    r#"{{"jsonrpc":"2.0","id":{number},"method":"call","params":"{text}"}}"#
                );
                (true, line)
            }
            2 if !open.is_empty() => {
                let id = open.swap_remove((state >> 32) as usize % open.len());
                let line = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":"{text}"}}"#);
                (false, line)
            }
            _ if state & 4 == 0 => {
                let line = format!(r#"{{"jsonrpc":"2.0","method":"cancel","params":"{text}"}}"#);
                (true, line)
            }
            _ => {
                let line = format!(r#"{{"jsonrpc":"2.0","method":"event","params":"{text}"}}"#);
                (false, line)
            }
        };
        messages.push((to_far, line + "\n", open.len() as u64));
    }
    messages
}

/// The bytes one line takes, as a [`channel`] writes it.
async fn on_the_wire(line: &str, zip: Zip) -> Vec<u8> {
    let mut frames = Vec::new();
    let mut rest = line.as_bytes();
    while rest.len() > MAX_DATA {
        let (front, back) = rest.split_at(MAX_DATA);
        frames.push(Frame::new(tag::DATA, front.to_vec()));
        rest = back;
    }
    let tag = if has_id(line.as_bytes()) {
        tag::MARK
    } else {
        tag::DATA
    };
    frames.push(Frame::new(tag, rest.to_vec()));
    let mut out = FrameWriter::new(Vec::new(), zip);
    out.send_all(frames).await.unwrap();
    out.into_inner()
}

#[tokio::test]
async fn calls_in_progress_are_known_after_each_line() {
    for zip in [Zip::Off, Zip::Auto] {
        for step in [1, 7, 1000, usize::MAX] {
            let progress = Progress::new();
            let mut before = 0;
            for (to_far, line, after) in mixed(1000) {
                let bytes = on_the_wire(&line, zip).await;
                // Byte by byte only where it is not for millions of them.
                let step = if bytes.len() > 20_000 {
                    step.max(997)
                } else {
                    step
                };
                let pieces = bytes.chunks(step.min(bytes.len())).collect::<Vec<_>>();
                let (last, front) = pieces.split_last().unwrap();
                for piece in front {
                    progress.feed(to_far, piece);
                    // A request counts from its first byte, a reply when it is through.
                    let now = progress.calls();
                    assert!(now == before || (to_far && now == after), "{now}");
                    if !to_far {
                        assert_eq!(now, before);
                    }
                }
                progress.feed(to_far, last);
                assert_eq!(progress.calls(), after);
                before = after;
            }
        }
    }
}

#[tokio::test]
async fn a_channel_writes_what_progress_counts() {
    let messages = mixed(1000);
    let (near, mut far) = StreamIo::pair(1 << 30);
    let (_reader, mut writer, _end) = channel(near, Gather::Line, Zip::Auto);
    let mut requests = 0;
    for (to_far, line, _) in &messages {
        if *to_far {
            requests += u64::from(has_id(line.as_bytes()));
            writer.write_all(line.as_bytes()).await.unwrap();
        }
    }
    writer.shutdown().await.unwrap();
    let progress = Progress::new();
    let mut buffer = vec![0; 777];
    while progress.calls() < requests {
        let count = far.recv.read(&mut buffer).await.unwrap();
        progress.feed(true, &buffer[..count]);
    }
    assert_eq!(progress.calls(), requests);
}

#[tokio::test(start_paused = true)]
async fn progress_knows_when_something_moved() {
    let progress = Progress::new();
    let started = Instant::now();
    sleep(Duration::from_secs(5)).await;
    progress.feed(true, &[]);
    assert_eq!(progress.moved(), started);
    progress.feed(false, &[tag::DATA]);
    assert_eq!(progress.moved() - started, Duration::from_secs(5));
    // What is not in the form of frames is not counted, and does no harm.
    progress.feed(true, &[tag::MARK, 0x40, 1, tag::MARK, 0]);
    assert_eq!(progress.calls(), 0);
}

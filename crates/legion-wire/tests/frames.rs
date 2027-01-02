//! What stands on the wire, byte for byte, and what a reader makes of it.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use legion_wire::frame::{get_varint, put_varint};
use legion_wire::{Frame, FrameReader, FrameWriter, Kind, MAX_DATA, MAX_OPEN, WireError, Zip, tag};
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// Every type with a body it really has.
fn every_type() -> Vec<Frame> {
    let data = Bytes::from_static(b"bytes \0\xff");
    let long = Bytes::from("the same words again and again ".repeat(100));
    let mut frames = vec![
        Frame::new(tag::DATA, data.clone()),
        Frame::new(tag::DATA, long.clone()),
        Frame::new(tag::EOF, Bytes::new()),
        Frame::new(tag::ERR, data.clone()),
        Frame::json(tag::END, &json!({"code": 0, "signal": null})),
        Frame::json(
            tag::FAIL,
            &json!({"error": {"code": "busy", "message": "no"}, "ran": false}),
        ),
        Frame::json(tag::OPEN, &json!({"v": 1})),
        Frame::json(tag::OK, &json!({})),
        Frame::json(tag::READY, &json!({"v": 1})),
        Frame::new(tag::MARK, long.clone()),
        Frame::new(tag::INPUT, data.clone()),
        Frame::new(tag::OUTPUT, long.clone()),
        Frame::new(tag::SNAPSHOT, long.clone()),
        Frame::new(tag::REPLY, long),
        Frame::new(tag::SIGNAL, &b"\x01INT"[..]),
        Frame::new(tag::RESIZE, &[0x40, 80, 24][..]),
    ];
    for number in [
        tag::HOLD_ACK,
        tag::INEOF,
        tag::HOLD_CLOSE,
        tag::PIPE_ACK,
        tag::INPUT_ACK,
    ] {
        frames.push(Frame::number(number, 70_000));
    }
    for empty in [tag::DETACH, tag::STOP, tag::STAY] {
        frames.push(Frame::new(empty, Bytes::new()));
    }
    for json in [
        tag::START,
        tag::ATTACH,
        tag::SHARE,
        tag::READ,
        tag::WAIT,
        tag::HOLD_HELLO,
        tag::STATE,
        tag::EXIT,
        tag::REFUSED,
        tag::PIPE_CLOSE,
        tag::ACCEPTED,
        tag::NOTICE,
        tag::HELLO,
        tag::BYE,
        tag::BYE_OK,
        tag::NOTE,
    ] {
        frames.push(Frame::json(json, &json!({"tag": json})));
    }
    frames
}

async fn written(frames: &[Frame], zip: Zip) -> Vec<u8> {
    let mut writer = FrameWriter::new(Vec::new(), zip);
    writer.send_all(frames.to_vec()).await.unwrap();
    writer.into_inner()
}

async fn read(bytes: impl AsyncRead + Unpin) -> Result<Vec<Frame>, WireError> {
    let mut reader = FrameReader::new(bytes);
    let mut frames = Vec::new();
    while let Some(frame) = reader.next().await? {
        frames.push(frame);
    }
    Ok(frames)
}

/// Gives `bytes` up to `cut` in one read, and the rest in later ones.
fn split(bytes: &[u8], cut: usize) -> impl AsyncRead + Unpin {
    let (front, back) = bytes.split_at(cut);
    io::Cursor::new(front.to_vec()).chain(io::Cursor::new(back.to_vec()))
}

#[tokio::test]
async fn every_type_arrives_however_the_stream_is_cut() {
    let frames = every_type();
    // No type is missing above: the numbers are the ones of the design, without the ones it leaves
    // free and the two that only a datagram has.
    let mut types: Vec<u8> = frames.iter().map(|frame| frame.tag).collect();
    types.sort_unstable();
    types.dedup();
    let expected: Vec<u8> = (0x01..=0x09)
        .chain(0x10..=0x1C)
        .chain(0x20..=0x26)
        .chain([0x28])
        .chain(0x30..=0x33)
        .chain(0x38..=0x3B)
        .chain([0x3E])
        .collect();
    assert_eq!(types, expected);
    for datagram in [tag::PING, tag::PONG] {
        let error = read(&[datagram, 0][..]).await.unwrap_err();
        assert!(matches!(error, WireError::Unknown { tag } if tag == datagram));
    }

    for zip in [Zip::Off, Zip::Auto] {
        let bytes = written(&frames, zip).await;
        for cut in 0..=bytes.len() {
            assert_eq!(read(split(&bytes, cut)).await.unwrap(), frames, "{cut}");
        }
        // One byte at a time.
        let (mut slow, fast) = tokio::io::duplex(1);
        let feed = bytes.clone();
        tokio::spawn(async move { slow.write_all(&feed).await });
        assert_eq!(read(fast).await.unwrap(), frames);
    }
    let plain = written(&frames, Zip::Off).await.len();
    assert!(written(&frames, Zip::Auto).await.len() < plain / 2);
}

#[tokio::test]
async fn an_end_in_the_middle_of_a_frame_is_no_end() {
    let frames = every_type();
    let bytes = written(&frames, Zip::Auto).await;
    let mut ends = vec![0];
    for count in 1..=frames.len() {
        ends.push(written(&frames[..count], Zip::Auto).await.len());
    }
    for cut in 0..bytes.len() {
        match read(&bytes[..cut]).await {
            Ok(read) => assert_eq!(ends[read.len()], cut),
            Err(WireError::Io(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
                assert!(!ends.contains(&cut), "{cut}");
            }
            Err(error) => panic!("{error}"),
        }
    }
}

#[tokio::test]
async fn a_small_request_grows_by_four_bytes_and_a_key_costs_four() {
    let request = [b'r'; 100];
    let mut stream = vec![Kind::Rpc as u8];
    stream.extend_from_slice(&written(&[Frame::new(tag::DATA, request.to_vec())], Zip::Auto).await);
    assert_eq!(stream.len(), request.len() + 4);
    assert_eq!(stream[..4], [0x01, 0x01, 0x40, 0x64]);
    assert_eq!(stream[4..], request);

    let key = legion_wire::hold::Input {
        at: 5,
        bytes: Bytes::from_static(b"a"),
    };
    assert_eq!(written(&[key.frame()], Zip::Auto).await, [0x12, 2, 5, b'a']);
}

#[tokio::test]
async fn flags_stand_beside_the_type() {
    let state = Frame::new(tag::STATE, &b"{}"[..]);
    assert!(state.skip);
    assert_eq!(written(&[state], Zip::Off).await, [0x64, 2, b'{', b'}']);
    let bytes = written(&[Frame::new(tag::DATA, vec![b'a'; 2000])], Zip::Auto).await;
    assert_eq!(bytes[0], 0x81);
    // The unpacked length stands in front of the packed bytes.
    let mut body = &bytes[2..];
    assert_eq!(get_varint(&mut body), Some(2000));
    assert_eq!(body[..4], [0x28, 0xB5, 0x2F, 0xFD], "no zstd frame");
}

fn head(tag: u8, len: u64) -> Vec<u8> {
    let mut bytes = vec![tag];
    put_varint(&mut bytes, len);
    bytes
}

#[tokio::test]
async fn unknown_types_are_skipped_only_if_they_may_be() {
    let known = Frame::new(tag::DATA, &b"after"[..]);
    let after = written(std::slice::from_ref(&known), Zip::Off).await;
    let mut skippable = head(0x40 | 0x2F, 100_000);
    skippable.extend_from_slice(&vec![7; 100_000]);
    skippable.extend_from_slice(&after);
    for cut in [0, 1, 2, 5, 6, 70_000, 100_004, 100_005, 100_006] {
        let read = read(split(&skippable, cut)).await.unwrap();
        assert_eq!(read, std::slice::from_ref(&known));
    }
    // A packed one is not even unpacked.
    let mut packed = head(0xC0 | 0x2F, 3);
    packed.extend_from_slice(b"???");
    packed.extend_from_slice(&after);
    assert_eq!(read(&packed[..]).await.unwrap(), [known]);

    let mut unknown = head(0x2F, 1);
    unknown.extend_from_slice(&after);
    assert!(matches!(
        read(&unknown[..]).await,
        Err(WireError::Unknown { tag: 0x2F })
    ));
    // The end inside one is a cut like any other.
    assert!(matches!(
        read(&skippable[..50]).await,
        Err(WireError::Io(_))
    ));
    assert!(matches!(
        read(&head(0x40 | 0x2F, 1 << 40)[..]).await,
        Err(WireError::TooBig { .. })
    ));
}

fn packed(tag: u8, raw: u64, zipped: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    put_varint(&mut body, raw);
    body.extend_from_slice(zipped);
    let mut bytes = head(tag | 0x80, body.len() as u64);
    bytes.extend_from_slice(&body);
    bytes
}

#[tokio::test]
async fn a_packed_frame_holds_exactly_what_it_says() {
    let zipped = |bytes: &[u8]| zstd::bulk::compress(bytes, 1).unwrap();
    let text = [b'x'; 5000];
    let good = packed(tag::DATA, 5000, &zipped(&text));
    assert_eq!(read(&good[..]).await.unwrap()[0].body, text[..]);

    let two = [zipped(&text[..2500]), zipped(&text[2500..])].concat();
    let mut more = zipped(&text);
    more.push(0);
    let mut less = zipped(&text);
    less.pop();
    for (why, wrong) in [
        ("said too little", packed(tag::DATA, 4999, &zipped(&text))),
        ("said too much", packed(tag::DATA, 5001, &zipped(&text))),
        ("two in one", packed(tag::DATA, 5000, &two)),
        ("something behind it", packed(tag::DATA, 5000, &more)),
        ("not all of it", packed(tag::DATA, 5000, &less)),
        ("nothing", packed(tag::DATA, 0, &[])),
        ("no zstd", packed(tag::DATA, 5000, &text)),
        ("no length", head(tag::DATA | 0x80, 0)),
        (
            "half a length",
            [&head(tag::DATA | 0x80, 1)[..], &[0x80]].concat(),
        ),
        (
            "a long length",
            [&head(tag::DATA | 0x80, 2)[..], &[0x40, 1]].concat(),
        ),
    ] {
        assert!(
            matches!(read(&wrong[..]).await, Err(WireError::Bad(_))),
            "{why}"
        );
    }
    // A bomb says what it is, or is found out.
    let bomb = zipped(&vec![0; 64 * MAX_DATA]);
    assert!(matches!(
        read(&packed(tag::DATA, 64 * MAX_DATA as u64, &bomb)[..]).await,
        Err(WireError::TooBig { .. })
    ));
    assert!(matches!(
        read(&packed(tag::DATA, MAX_DATA as u64, &bomb)[..]).await,
        Err(WireError::Bad(_))
    ));
}

#[tokio::test]
async fn one_limit_for_all_allows_nothing_packed() {
    let open = Frame::new(tag::OPEN, vec![b'o'; 4096]);
    let bytes = written(std::slice::from_ref(&open), Zip::Off).await;
    let mut reader = FrameReader::with_limit(&bytes[..], 4096);
    assert_eq!(reader.next().await.unwrap(), Some(open));
    let mut reader = FrameReader::with_limit(&bytes[..], 4095);
    assert!(matches!(
        reader.next().await,
        Err(WireError::TooBig { len: 4096, .. })
    ));
    let small = packed(
        tag::DATA,
        2000,
        &zstd::bulk::compress(&[0; 2000], 1).unwrap(),
    );
    let mut reader = FrameReader::with_limit(&small[..], 4096);
    assert!(matches!(reader.next().await, Err(WireError::Bad(_))));
    // The long answers on the local socket: over the limit of an OK elsewhere.
    let long = Frame::new(tag::OK, vec![b' '; MAX_DATA]);
    let bytes = written(std::slice::from_ref(&long), Zip::Auto).await;
    assert!(read(&bytes[..]).await.is_err());
    let mut reader = FrameReader::with_limit(&bytes[..], MAX_DATA);
    assert_eq!(reader.next().await.unwrap(), Some(long));
}

#[tokio::test]
async fn a_writer_keeps_the_limits_as_well() {
    let mut writer = FrameWriter::new(Vec::new(), Zip::Auto);
    for (tag, most) in [
        (tag::DATA, MAX_DATA),
        (tag::OPEN, MAX_OPEN),
        (tag::HELLO, 64 * 1024),
        (tag::OK, MAX_DATA),
    ] {
        writer.send(Frame::new(tag, vec![0; most])).await.unwrap();
        assert!(matches!(
            writer.send(Frame::new(tag, vec![0; most + 1])).await,
            Err(WireError::TooBig { .. })
        ));
    }
    let odd = Frame {
        tag: 0x41,
        skip: false,
        body: Bytes::new(),
    };
    assert!(writer.send(odd).await.is_err());
}

#[tokio::test]
async fn what_was_read_beyond_a_frame_is_handed_over() {
    let mut bytes = written(&[Frame::json(tag::READY, &json!({"v": 1}))], Zip::Off).await;
    bytes.extend_from_slice(b"raw bytes");
    let mut reader = FrameReader::new(&bytes[..]);
    reader.next().await.unwrap().unwrap();
    let (mut rest, mut all) = (Vec::new(), Vec::new());
    let (mut inner, read) = reader.into_parts();
    inner.read_to_end(&mut rest).await.unwrap();
    all.extend_from_slice(&read);
    all.extend_from_slice(&rest);
    assert_eq!(all, b"raw bytes");
}

#[tokio::test(start_paused = true)]
async fn a_dropped_read_loses_nothing() {
    let frames = every_type();
    let bytes = written(&frames, Zip::Auto).await;
    let (mut far, near) = tokio::io::duplex(64);
    tokio::spawn(async move {
        for piece in bytes.chunks(37) {
            far.write_all(piece).await.unwrap();
            tokio::time::sleep(Duration::from_millis(7)).await;
        }
    });
    let mut reader = FrameReader::new(near);
    let (mut read, mut dropped) = (Vec::new(), 0);
    loop {
        match tokio::time::timeout(Duration::from_millis(3), reader.next()).await {
            Ok(Ok(Some(frame))) => read.push(frame),
            Ok(Ok(None)) => break,
            Ok(Err(error)) => panic!("{error}"),
            Err(_) => dropped += 1,
        }
    }
    assert_eq!(read, frames);
    assert!(dropped > 20);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_send_still_sends_a_whole_frame() {
    let (near, far) = tokio::io::duplex(100);
    let first = Frame::new(tag::DATA, vec![b'1'; 5000]);
    let second = Frame::new(tag::DATA, &b"2"[..]);
    let mut writer = FrameWriter::new(near, Zip::Off);
    let gave_up = tokio::time::timeout(Duration::from_millis(5), writer.send(first.clone())).await;
    assert!(gave_up.is_err());
    let expected = [first, second.clone()];
    let sent = async move {
        writer.send(second).await.unwrap();
        writer.finish().await.unwrap();
    };
    let ((), read) = tokio::join!(sent, read(far));
    assert_eq!(read.unwrap(), expected);
}

/// Counts how often it is written to.
#[derive(Clone, Default)]
struct Counting(Arc<Mutex<Vec<usize>>>);

impl AsyncWrite for Counting {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.0.lock().unwrap().push(bytes.len());
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn a_frame_is_one_write_and_several_are_one_too() {
    let counting = Counting::default();
    let mut writer = FrameWriter::new(counting.clone(), Zip::Off);
    writer
        .send(Frame::new(tag::DATA, vec![0; 50]))
        .await
        .unwrap();
    writer
        .send_all(vec![Frame::new(tag::DATA, vec![0; 50]); 3])
        .await
        .unwrap();
    assert_eq!(*counting.0.lock().unwrap(), [52, 156]);
}

/// Bytes that do not shrink.
fn noise(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

#[tokio::test]
async fn packing_stops_where_it_does_not_help_and_starts_again() {
    let text = vec![b'a'; 64 * 1024];
    let is_packed = |bytes: &[u8]| bytes[0] & 0x80 != 0;
    let mut writer = FrameWriter::new(Counting::default(), Zip::Auto);
    let counting = writer_probe(&mut writer);
    let mut send = async |body: Vec<u8>| {
        let whole = body.len();
        counting.lock().unwrap().clear();
        writer.send(Frame::new(tag::DATA, body)).await.unwrap();
        counting.lock().unwrap()[0] < whole
    };
    assert!(send(text.clone()).await);
    // Three misses and a hit: it goes on trying.
    for seed in 0..3 {
        assert!(!send(noise(4096, seed)).await);
    }
    assert!(send(text.clone()).await);
    // Four in a row: it stops, also for what would have shrunk.
    for seed in 0..4 {
        assert!(!send(noise(4096, seed)).await);
    }
    assert!(!send(text.clone()).await);
    for seed in 0..15 {
        assert!(!send(noise(MAX_DATA, seed)).await);
    }
    assert!(!send(noise(MAX_DATA - 2 * text.len(), 15)).await);
    // 16 MiB later one frame is tried, and it shrinks.
    assert!(send(text.clone()).await);
    assert!(send(text.clone()).await);

    // Small frames, and types that hold typing, always go as they are.
    assert!(!is_packed(
        &written(&[Frame::new(tag::DATA, vec![b'a'; 1024])], Zip::Auto).await
    ));
    for tag in [tag::INPUT, tag::OPEN, tag::OK] {
        assert!(!is_packed(
            &written(&[Frame::new(tag, vec![b'a'; 9000])], Zip::Auto).await
        ));
    }
}

fn writer_probe(writer: &mut FrameWriter<Counting>) -> Arc<Mutex<Vec<usize>>> {
    let counting = Counting::default();
    let sizes = Arc::clone(&counting.0);
    *writer = FrameWriter::new(counting, Zip::Auto);
    sizes
}

#[tokio::test]
async fn a_secret_is_never_packed() {
    let text = "the same words again and again ".repeat(100);
    let secret = format!("{text} {{\"line\":\"legion-join-1.abc\"}}");
    let plain = Frame::new(tag::DATA, secret.into_bytes());
    let bytes = written(std::slice::from_ref(&plain), Zip::Auto).await;
    assert_eq!(bytes[0], tag::DATA);
    assert_eq!(bytes[3..], plain.body);
    let bytes = written(&[Frame::new(tag::DATA, text.into_bytes())], Zip::Auto).await;
    assert_eq!(bytes[0], tag::DATA | 0x80);
}

#[test]
fn varints_are_the_ones_of_quic() {
    // The examples of RFC 9000, appendix A.1.
    for (value, bytes) in [
        (37, &[0x25][..]),
        (15_293, &[0x7b, 0xbd]),
        (494_878_333, &[0x9d, 0x7f, 0x3e, 0x7d]),
        (
            151_288_809_941_952_652,
            &[0xc2, 0x19, 0x7c, 0x5e, 0xff, 0x14, 0xe8, 0x8c],
        ),
    ] {
        let mut out = Vec::new();
        put_varint(&mut out, value);
        assert_eq!(out, bytes);
        assert_eq!(get_varint(&mut &bytes[..]), Some(value));
    }
    // The same 37 in two bytes.
    let mut long = &[0x40, 0x25][..];
    assert_eq!(get_varint(&mut long), None);
    assert_eq!(long.len(), 2, "a refused one is not taken");
}

#[test]
fn a_body_of_the_wrong_form_is_an_error() {
    let frame = Frame::new(tag::END, &b"{\"code\":"[..]);
    assert!(matches!(frame.parse::<Value>(), Err(WireError::Bad(_))));
    assert_eq!(Frame::number(tag::PIPE_ACK, 300).as_number().unwrap(), 300);
    assert!(Frame::new(tag::PIPE_ACK, Bytes::new()).as_number().is_err());
}

/// Gives one byte more with each read than with the one before.
struct Uneven(Vec<u8>, usize, usize);

impl AsyncRead for Uneven {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        into: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let from = self.1;
        let count = (self.0.len() - from).min(into.remaining()).min(self.2);
        into.put_slice(&self.0[from..from + count]);
        self.1 += count;
        self.2 += 1;
        Poll::Ready(Ok(()))
    }
}

proptest! {
    #[test]
    fn varints_survive(value in 0u64..1 << 62, rest in prop::collection::vec(any::<u8>(), 0..3)) {
        let mut bytes = Vec::new();
        put_varint(&mut bytes, value);
        let size = bytes.len();
        for cut in 0..size {
            prop_assert_eq!(get_varint(&mut &bytes[..cut]), None);
        }
        bytes.extend_from_slice(&rest);
        let mut from = &bytes[..];
        prop_assert_eq!(get_varint(&mut from), Some(value));
        prop_assert_eq!(from, &rest[..]);
    }

    /// Whatever a peer sends, a reader comes to an end and never panics.
    #[test]
    fn noise_is_read_or_refused(
        bytes in prop::collection::vec(prop_oneof![any::<u8>(), 0u8..8, Just(0x81)], 0..200),
        limit in prop::option::of(0usize..100),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(async {
            let uneven = Uneven(bytes, 0, 1);
            let mut reader = match limit {
                Some(limit) => FrameReader::with_limit(uneven, limit),
                None => FrameReader::new(uneven),
            };
            while let Ok(Some(_)) = reader.next().await {}
        });
    }
}

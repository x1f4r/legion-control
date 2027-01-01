//! A length a peer claims is refused before memory is taken for it.
//!
//! Each test runs in a process of its own, because the counting allocator counts for all of it.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::process::ExitCode;

use legion_os::capped_alloc::{CappedAlloc, peak_bytes, set_memory_cap};
use legion_wire::frame::put_varint;
use legion_wire::{FrameReader, MAX_CONTROL, MAX_DATA, MAX_JOIN, MAX_OPEN, WireError, tag};
use tokio::io::AsyncReadExt;

#[global_allocator]
static COUNTING: CappedAlloc = CappedAlloc::new();

/// The one buffer a reader starts with, and little more.
const LITTLE: usize = 40 * 1024;

fn head(tag: u8, len: u64) -> Vec<u8> {
    let mut bytes = vec![tag];
    put_varint(&mut bytes, len);
    bytes
}

/// Reads `bytes`, after which the stream stays open, and gives the error and the most memory that was
/// used for it. Zeros follow them, as many as the reader wants, if `more` is set.
fn refused(bytes: &[u8], limit: Option<usize>, more: bool) -> (WireError, usize) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let rest = if more { u64::MAX } else { 0 };
    let stream = bytes.chain(tokio::io::repeat(0).take(rest));
    let mut reader = match limit {
        Some(limit) => FrameReader::with_limit(stream, limit),
        None => FrameReader::new(stream),
    };
    set_memory_cap(1 << 30);
    let error = runtime.block_on(async {
        loop {
            match reader.next().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("it was read"),
                Err(error) => return error,
            }
        }
    });
    let peak = peak_bytes();
    set_memory_cap(0);
    (error, peak)
}

/// Every row of the table of limits, each with one byte too many.
fn a_body_over_its_limit() {
    let data = MAX_DATA + 4096;
    let rows: &[(&[u8], usize, usize)] = &[
        (&[tag::OPEN, tag::START], MAX_OPEN, MAX_OPEN),
        (
            &[
                tag::END,
                tag::FAIL,
                tag::OK,
                tag::READY,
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
            ],
            MAX_CONTROL,
            MAX_CONTROL,
        ),
        (
            &[
                tag::DATA,
                tag::MARK,
                tag::ERR,
                tag::INPUT,
                tag::OUTPUT,
                tag::SNAPSHOT,
                tag::REPLY,
            ],
            data,
            MAX_DATA,
        ),
        (
            &[
                tag::EOF,
                tag::HOLD_ACK,
                tag::RESIZE,
                tag::SIGNAL,
                tag::INEOF,
                tag::DETACH,
                tag::HOLD_CLOSE,
                tag::STOP,
                tag::INPUT_ACK,
                tag::PIPE_ACK,
                tag::STAY,
                tag::PING,
                tag::PONG,
            ],
            1024,
            1024,
        ),
    ];
    for (tags, wire, raw) in rows {
        for tag in *tags {
            for len in [*wire as u64 + 1, 1 << 31, (1 << 62) - 1] {
                let (error, peak) = refused(&head(*tag, len), None, true);
                assert!(
                    matches!(error, WireError::TooBig { tag: of, len: said } if of == *tag && said == len),
                    "{tag:#x}: {error}"
                );
                assert!(peak < LITTLE, "{tag:#x} took {peak} bytes");
            }
            // The same once it is unpacked: what it says of itself is enough.
            for len in [*raw as u64 + 1, (1 << 62) - 1] {
                let mut bytes = head(*tag | 0x80, 20);
                put_varint(&mut bytes, len);
                let (error, peak) = refused(&bytes, None, false);
                assert!(
                    matches!(error, WireError::TooBig { len: said, .. } if said == len),
                    "{tag:#x}: {error}"
                );
                assert!(peak < LITTLE, "{tag:#x} took {peak} bytes");
            }
        }
    }
    // Invited machines, guests and the long answers to them: one limit for all types.
    for limit in [MAX_JOIN, MAX_DATA] {
        let (error, peak) = refused(&head(tag::OPEN, limit as u64 + 1), Some(limit), true);
        assert!(matches!(error, WireError::TooBig { .. }), "{error}");
        assert!(peak < LITTLE, "took {peak} bytes");
    }
}

/// A length that is longer than it needs to be, with room for a large number in it.
fn an_overlong_length() {
    for bytes in [
        &[tag::DATA, 0x40, 5][..],
        &[tag::DATA, 0x80, 0, 0x3F, 0xFF],
        &[tag::DATA, 0xC0, 0, 0, 0, 0x3F, 0xFF, 0xFF, 0xFF],
    ] {
        let (error, peak) = refused(bytes, None, true);
        assert!(matches!(error, WireError::Bad(_)), "{error}");
        assert!(peak < LITTLE, "took {peak} bytes");
    }
}

/// A length within its limit costs memory only as its bytes arrive.
fn a_length_that_nothing_follows() {
    let (error, peak) = refused(&head(tag::DATA, MAX_DATA as u64), None, false);
    assert!(matches!(error, WireError::Io(_)), "{error}");
    assert!(peak < LITTLE, "took {peak} bytes");
}

/// A frame that is skipped is not kept.
fn a_frame_that_is_skipped() {
    let mut bytes = head(0x40 | 0x2F, 1_000_000);
    bytes.extend_from_slice(&vec![0; 1_000_000]);
    bytes.extend_from_slice(&[0x2F, 0]);
    let (error, peak) = refused(&bytes, None, false);
    assert!(matches!(error, WireError::Unknown { tag: 0x2F }), "{error}");
    assert!(peak < LITTLE, "took {peak} bytes");
}

fn main() -> ExitCode {
    legion_testkit::main(
        &[
            ("a_body_over_its_limit", a_body_over_its_limit as fn()),
            ("an_overlong_length", an_overlong_length),
            (
                "a_length_that_nothing_follows",
                a_length_that_nothing_follows,
            ),
            ("a_frame_that_is_skipped", a_frame_that_is_skipped),
        ],
        |test| test(),
    )
}

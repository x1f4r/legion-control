//! Frames: what a stream is made of after its kind byte.
//!
//! ```text
//! frame:  tag:u8    len:varint    body[len]
//! tag:    bit 7      the body is  raw_len:varint  and one zstd frame
//!         bit 6      may be skipped by a reader that does not know the type
//!         bits 5..0  the type, see [`tag`]
//! ```
//!
//! A varint is the one of QUIC (RFC 9000, section 16): the two top bits say whether it has 1, 2, 4
//! or 8 bytes, big endian. One that is longer than its value needs is refused.

use std::cell::RefCell;
use std::io;

use bytes::{Buf, Bytes, BytesMut};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::code::{Code, Ended, ended};
use crate::{MAX_CONTROL, MAX_DATA, MAX_OPEN, secret};

/// The type of each frame. They are numbered across all kinds of stream, so that a dump can be read
/// without knowing what it came from.
pub mod tag {
    /// Bytes.
    pub const DATA: u8 = 0x01;
    /// This direction has no more data; the other goes on.
    pub const EOF: u8 = 0x02;
    /// Bytes the far program wrote to its standard error.
    pub const ERR: u8 = 0x03;
    /// The clean end of the whole stream, with the exit code.
    pub const END: u8 = 0x04;
    /// The end of a stream that failed, and whether anything ran before it did.
    pub const FAIL: u8 = 0x05;
    /// The first frame of the kinds that need one.
    pub const OPEN: u8 = 0x06;
    /// The answer to OPEN.
    pub const OK: u8 = 0x07;
    /// The node has opened the stream. Only on the local socket.
    pub const READY: u8 = 0x08;
    /// Like DATA, on a stream of calls: the frame in which a line with an `id` ends.
    pub const MARK: u8 = 0x09;

    /// To a holder: what to run. Never comes from the network.
    pub const START: u8 = 0x10;
    /// To a holder: who looks at it, and from where on.
    pub const ATTACH: u8 = 0x11;
    /// To a holder: typed bytes at their offset.
    pub const INPUT: u8 = 0x12;
    /// To a holder: how much of the output was shown.
    pub const HOLD_ACK: u8 = 0x13;
    /// To a holder: the size of the viewer's terminal.
    pub const RESIZE: u8 = 0x14;
    /// To a holder: a numbered signal.
    pub const SIGNAL: u8 = 0x15;
    /// To a holder: the input ends at this offset.
    pub const INEOF: u8 = 0x16;
    /// To a holder: the viewer leaves and the program goes on.
    pub const DETACH: u8 = 0x17;
    /// To a holder: end the program.
    pub const HOLD_CLOSE: u8 = 0x18;
    /// To a holder: who else may look. Never comes from the network.
    pub const SHARE: u8 = 0x19;
    /// To a holder: a piece of the output, for a tool. Never comes from the network.
    pub const READ: u8 = 0x1A;
    /// To a holder: answer when something has happened. Never comes from the network.
    pub const WAIT: u8 = 0x1B;
    /// To a holder that never got a START: it is not needed. Never comes from the network.
    pub const STOP: u8 = 0x1C;

    /// From a holder: what it is and where its offsets stand.
    pub const HOLD_HELLO: u8 = 0x20;
    /// From a holder: bytes that paint the whole screen.
    pub const SNAPSHOT: u8 = 0x21;
    /// From a holder: output at its offset.
    pub const OUTPUT: u8 = 0x22;
    /// From a holder: how much input the program has taken, and the last signal that was done.
    pub const INPUT_ACK: u8 = 0x23;
    /// From a holder: title, size and who looks. May be skipped.
    pub const STATE: u8 = 0x24;
    /// From a holder: how the program ended.
    pub const EXIT: u8 = 0x25;
    /// From a holder: why not.
    pub const REFUSED: u8 = 0x26;
    /// From a holder: the answer to READ or WAIT.
    pub const REPLY: u8 = 0x28;

    /// On a pipe: how many bytes reached the local program.
    pub const PIPE_ACK: u8 = 0x30;
    /// On a pipe: it ends, and how.
    pub const PIPE_CLOSE: u8 = 0x31;
    /// On a LISTEN stream: somebody connected.
    pub const ACCEPTED: u8 = 0x32;
    /// On a DGRAM stream: packets that could not be carried. May be skipped.
    pub const NOTICE: u8 = 0x33;

    /// On the control stream: who we are. Its first frame.
    pub const HELLO: u8 = 0x38;
    /// On the control stream: we want to end this connection.
    pub const BYE: u8 = 0x39;
    /// On the control stream: then do.
    pub const BYE_OK: u8 = 0x3A;
    /// On the control stream: not yet, a stream is open here.
    pub const STAY: u8 = 0x3B;
    /// Are you there? Only in a datagram of association 0, see [`control`](crate::control). As a
    /// frame it has no meaning, and the number stays taken.
    pub const PING: u8 = 0x3C;
    /// The answer to PING, in the same way.
    pub const PONG: u8 = 0x3D;
    /// On the control stream: something about us changed. May be skipped.
    pub const NOTE: u8 = 0x3E;
}

/// The body is one zstd frame behind its unpacked length.
const ZIPPED: u8 = 0x80;
/// A reader that does not know the type goes on with the next frame.
const SKIPPABLE: u8 = 0x40;
/// The six bits of the type.
const TYPE: u8 = 0x3F;

/// What the packing of a frame that hardly shrinks may add on the wire.
const PACKING: usize = 4 * 1024;
/// The most a frame that holds only numbers may have: a signal with its name is the longest.
const MAX_NUMBERS: usize = 1024;

/// How large a frame of one type may be.
#[derive(Clone, Copy)]
struct Limit {
    /// The body as it stands on the wire.
    wire: usize,
    /// The body once it is unpacked.
    raw: usize,
}

impl Limit {
    const fn both(size: usize) -> Limit {
        Limit {
            wire: size,
            raw: size,
        }
    }
}

/// The limits of a type, or `None` for one that this version does not know.
fn limit(tag: u8) -> Option<Limit> {
    Some(match tag {
        tag::DATA
        | tag::MARK
        | tag::ERR
        | tag::INPUT
        | tag::OUTPUT
        | tag::SNAPSHOT
        | tag::REPLY => Limit {
            wire: MAX_DATA + PACKING,
            raw: MAX_DATA,
        },
        tag::OPEN | tag::START => Limit::both(MAX_OPEN),
        tag::EOF
        | tag::HOLD_ACK
        | tag::RESIZE
        | tag::SIGNAL
        | tag::INEOF
        | tag::DETACH
        | tag::HOLD_CLOSE
        | tag::STOP
        | tag::INPUT_ACK
        | tag::PIPE_ACK
        | tag::STAY => Limit::both(MAX_NUMBERS),
        tag::END
        | tag::FAIL
        | tag::OK
        | tag::READY
        | tag::ATTACH
        | tag::SHARE
        | tag::READ
        | tag::WAIT
        | tag::HOLD_HELLO
        | tag::STATE
        | tag::EXIT
        | tag::REFUSED
        | tag::PIPE_CLOSE
        | tag::ACCEPTED
        | tag::NOTICE
        | tag::HELLO
        | tag::BYE
        | tag::BYE_OK
        | tag::NOTE => Limit::both(MAX_CONTROL),
        _ => return None,
    })
}

/// The types whose body a writer may pack. Typed input never is, and neither is an OPEN, which may
/// hold an invite.
fn packs(tag: u8) -> bool {
    matches!(
        tag,
        tag::DATA | tag::MARK | tag::ERR | tag::OUTPUT | tag::SNAPSHOT | tag::REPLY
    )
}

/// One frame, unpacked.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// The type, without the flags beside it on the wire.
    pub tag: u8,
    /// Whether a reader that does not know the type may go on without it.
    pub skip: bool,
    /// The body, already unpacked.
    pub body: Bytes,
}

impl Frame {
    /// A frame of this type. The types that may be skipped are marked so.
    pub fn new(tag: u8, body: impl Into<Bytes>) -> Frame {
        Frame {
            tag,
            skip: matches!(tag, tag::STATE | tag::NOTICE | tag::NOTE),
            body: body.into(),
        }
    }

    /// A frame with a JSON body.
    pub fn json<T: Serialize>(tag: u8, value: &T) -> Frame {
        // The messages of this crate are plain structs, which always have a JSON form. A value of
        // a caller that has none gives an empty body, which no reader takes for a message.
        Frame::new(tag, serde_json::to_vec(value).unwrap_or_default())
    }

    /// A frame whose body is one varint: an acknowledgement, an offset or a number.
    pub fn number(tag: u8, value: u64) -> Frame {
        let mut body = Vec::with_capacity(8);
        put_varint(&mut body, value);
        Frame::new(tag, body)
    }

    /// The body as JSON.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T, WireError> {
        serde_json::from_slice(&self.body)
            .map_err(|_| WireError::Bad("a message does not have the form it should have"))
    }

    /// The body as the one varint of [`number`](Frame::number). What a newer version may put behind
    /// it is ignored.
    pub fn as_number(&self) -> Result<u64, WireError> {
        get_varint(&mut &self.body[..]).ok_or(WireError::Bad("a number is missing or not minimal"))
    }
}

/// Whether a writer packs what it sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zip {
    /// Never.
    Off,
    /// Where it helps: bodies over 1 KiB that hold no secret, as long as they shrink.
    Auto,
}

/// What is wrong with a stream.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// Reading or writing failed. A stream that stops in the middle of a frame gives
    /// [`io::ErrorKind::UnexpectedEof`].
    #[error("the stream broke: {0}")]
    Io(io::Error),
    /// A frame is larger than its type may be.
    #[error("a frame of type {tag:#04x} with {len} bytes is over the limit")]
    TooBig {
        /// Its type.
        tag: u8,
        /// What it says it holds, on the wire or unpacked.
        len: u64,
    },
    /// A frame of a type that this version does not know and may not skip.
    #[error("a frame of the unknown type {tag:#04x}")]
    Unknown {
        /// Its type.
        tag: u8,
    },
    /// Something is not in the form it should have.
    #[error("{0}")]
    Bad(&'static str),
    /// The other side ended the stream or the connection with a code.
    #[error("{0}")]
    End(Ended),
}

impl WireError {
    /// The code to reset the stream with after this.
    pub fn code(&self) -> Code {
        match self {
            WireError::TooBig { .. } | WireError::Unknown { .. } | WireError::Bad(_) => {
                Code::Protocol
            }
            WireError::End(ended) => ended.code,
            WireError::Io(_) => Code::Cut,
        }
    }
}

impl From<io::Error> for WireError {
    fn from(error: io::Error) -> WireError {
        match ended(&error) {
            Some(ended) => WireError::End(*ended),
            None => WireError::Io(error),
        }
    }
}

impl From<WireError> for io::Error {
    fn from(error: WireError) -> io::Error {
        match error {
            WireError::Io(error) => error,
            WireError::End(ended) => ended.into(),
            other => io::Error::new(io::ErrorKind::InvalidData, other),
        }
    }
}

/// The largest number a varint holds.
const MAX_VARINT: u64 = (1 << 62) - 1;

/// Appends `value` in as few bytes as it needs. Numbers from 2^62 on have no such form; none of
/// ours, which count bytes and streams, can get there, and one that did is written as the largest.
pub fn put_varint(out: &mut Vec<u8>, value: u64) {
    let value = value.min(MAX_VARINT);
    match value {
        0..0x40 => out.push(value as u8),
        0x40..0x4000 => out.extend_from_slice(&(value as u16 | 0x4000).to_be_bytes()),
        0x4000..0x4000_0000 => {
            out.extend_from_slice(&(value as u32 | 0x8000_0000).to_be_bytes());
        }
        _ => out.extend_from_slice(&(value | 0xC000_0000_0000_0000).to_be_bytes()),
    }
}

/// Takes a varint from the front of `from`. `None`, and nothing taken, if it is not all there or
/// longer than its value needs.
pub fn get_varint(from: &mut &[u8]) -> Option<u64> {
    match varint(from) {
        Varint::Whole { value, size } => {
            *from = &from[size..];
            Some(value)
        }
        Varint::Short | Varint::Overlong => None,
    }
}

/// What stands at the front of some bytes.
enum Varint {
    /// More bytes are needed to tell.
    Short,
    /// It uses more bytes than its value needs.
    Overlong,
    Whole {
        value: u64,
        size: usize,
    },
}

fn varint(bytes: &[u8]) -> Varint {
    let Some(first) = bytes.first() else {
        return Varint::Short;
    };
    let size = 1usize << (first >> 6);
    let Some(bytes) = bytes.get(..size) else {
        return Varint::Short;
    };
    let value = bytes[1..]
        .iter()
        .fold(u64::from(first & 0x3F), |value, byte| {
            value << 8 | u64::from(*byte)
        });
    let least = match size {
        1 => 0,
        2 => 0x40,
        4 => 0x4000,
        _ => 0x4000_0000,
    };
    if value < least {
        Varint::Overlong
    } else {
        Varint::Whole { value, size }
    }
}

/// The head of a frame.
pub(crate) struct Head {
    /// The type, without flags.
    pub(crate) tag: u8,
    skip: bool,
    zipped: bool,
    /// How long the body is on the wire.
    pub(crate) len: u64,
    /// How long the head itself is.
    pub(crate) size: usize,
}

/// The head at the front of `bytes`, or `None` if it is not all there yet.
pub(crate) fn head(bytes: &[u8]) -> Result<Option<Head>, WireError> {
    let Some((first, rest)) = bytes.split_first() else {
        return Ok(None);
    };
    match varint(rest) {
        Varint::Short => Ok(None),
        Varint::Overlong => Err(WireError::Bad("a length is longer than it needs to be")),
        Varint::Whole { value, size } => Ok(Some(Head {
            tag: first & TYPE,
            skip: first & SKIPPABLE != 0,
            zipped: first & ZIPPED != 0,
            len: value,
            size: 1 + size,
        })),
    }
}

/// How much is asked of the stream at once. Memory for a frame is taken as its bytes arrive and not
/// for the length it claims.
const READ: usize = 16 * 1024;

/// Reads frames.
///
/// [`next`](FrameReader::next) may be dropped at any time, as in a `select!`, and loses nothing.
#[derive(Debug)]
pub struct FrameReader<R> {
    inner: R,
    buffer: BytesMut,
    /// What is left of the body of a frame that is being skipped.
    skipping: u64,
    /// One limit for every frame, and none of them packed.
    every: Option<usize>,
}

impl<R> FrameReader<R> {
    /// Reads frames with the limits of their types.
    pub fn new(inner: R) -> Self {
        FrameReader {
            inner,
            buffer: BytesMut::new(),
            skipping: 0,
            every: None,
        }
    }

    /// Reads frames that may all have `every_frame` bytes, and none of which may be packed: the
    /// opening frame of somebody who is not known yet ([`MAX_JOIN`](crate::MAX_JOIN)), and the long
    /// answers on the local socket and to an invited machine ([`MAX_DATA`]).
    pub fn with_limit(inner: R, every_frame: usize) -> Self {
        FrameReader {
            every: Some(every_frame),
            ..FrameReader::new(inner)
        }
    }

    /// The stream, and what was read from it beyond the last frame.
    pub fn into_parts(self) -> (R, Bytes) {
        (self.inner, self.buffer.freeze())
    }

    /// The next frame that is all in the buffer.
    fn buffered(&mut self) -> Result<Option<Frame>, WireError> {
        loop {
            if self.skipping > 0 {
                let here = self.skipping.min(self.buffer.len() as u64);
                self.buffer.advance(here as usize);
                self.skipping -= here;
                if self.skipping > 0 {
                    return Ok(None);
                }
            }
            let Some(head) = head(&self.buffer)? else {
                return Ok(None);
            };
            let Some(mut limit) = limit(head.tag) else {
                if !head.skip {
                    return Err(WireError::Unknown { tag: head.tag });
                }
                // It is read past without being kept, but a length without end would make this
                // stream one that never says anything again.
                if head.len > (MAX_DATA + PACKING) as u64 {
                    return Err(too_big(&head, head.len));
                }
                self.buffer.advance(head.size);
                self.skipping = head.len;
                continue;
            };
            if let Some(every) = self.every {
                limit = Limit::both(every);
                if head.zipped {
                    return Err(WireError::Bad("a frame is packed where none may be"));
                }
            }
            if head.len > limit.wire as u64 {
                return Err(too_big(&head, head.len));
            }
            let size = head.len as usize;
            if head.zipped {
                // The unpacked length stands first, so it is refused before the rest is waited for.
                let inside = &self.buffer[head.size..];
                let inside = &inside[..inside.len().min(size)];
                let raw = match varint(inside) {
                    Varint::Short if inside.len() < size => return Ok(None),
                    Varint::Short | Varint::Overlong => {
                        return Err(WireError::Bad("an unpacked length is missing or too long"));
                    }
                    Varint::Whole { value, .. } => value,
                };
                if raw > limit.raw as u64 {
                    return Err(too_big(&head, raw));
                }
            }
            if self.buffer.len() < head.size + size {
                return Ok(None);
            }
            self.buffer.advance(head.size);
            let body = self.buffer.split_to(size).freeze();
            return Ok(Some(Frame {
                tag: head.tag,
                skip: head.skip,
                body: if head.zipped { unpack(&body)? } else { body },
            }));
        }
    }
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    /// The next frame, or `None` if the stream ended between two frames. Whether that was a clean
    /// end is for the frames themselves to say.
    pub async fn next(&mut self) -> Result<Option<Frame>, WireError> {
        loop {
            if let Some(frame) = self.buffered()? {
                return Ok(Some(frame));
            }
            // Doubles for a long frame, so gathering one costs about one more copy of it.
            self.buffer.reserve(READ.max(self.buffer.len()));
            if self.inner.read_buf(&mut self.buffer).await? == 0 {
                return if self.buffer.is_empty() && self.skipping == 0 {
                    Ok(None)
                } else {
                    Err(WireError::Io(io::ErrorKind::UnexpectedEof.into()))
                };
            }
        }
    }
}

fn too_big(head: &Head, len: u64) -> WireError {
    WireError::TooBig { tag: head.tag, len }
}

/// A body smaller than this goes as it is.
const WORTH_PACKING: usize = 1024;
/// After so many frames in a row that did not shrink, a writer stops trying.
const MISSES: u32 = 4;
/// It tries one frame again each time so many bytes went out.
const TRY_AGAIN: u64 = 16 * 1024 * 1024;
/// The fastest level. A frame of 1 MiB takes it about 2 ms.
const LEVEL: i32 = 1;

thread_local! {
    // One of each for every thread and not for every stream: a context is half a megabyte, and a
    // node has hundreds of streams. Each frame starts afresh in it, so that no message can be
    // guessed from how another one packs.
    static PACKER: RefCell<Option<zstd::bulk::Compressor<'static>>> = const { RefCell::new(None) };
    static UNPACKER: RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { RefCell::new(None) };
}

/// The body with its length in front and packed, or `None` if it does not shrink by a twentieth.
fn pack(body: &[u8]) -> Option<Vec<u8>> {
    let packed = PACKER.with(|packer| {
        let mut packer = packer.borrow_mut();
        if packer.is_none() {
            *packer = zstd::bulk::Compressor::new(LEVEL).ok();
        }
        packer.as_mut()?.compress(body).ok()
    })?;
    let mut out = Vec::with_capacity(packed.len() + 4);
    put_varint(&mut out, body.len() as u64);
    out.extend_from_slice(&packed);
    (out.len() <= body.len() - body.len() / 20).then_some(out)
}

/// The body of a packed frame, whose unpacked length was checked already.
fn unpack(body: &[u8]) -> Result<Bytes, WireError> {
    const WRONG: WireError = WireError::Bad("a packed frame does not hold what it says");
    let mut rest = body;
    let raw = get_varint(&mut rest).ok_or(WRONG)?;
    let raw = usize::try_from(raw).map_err(|_| WRONG)?;
    // The library would unpack several frames one after the other.
    if zstd::zstd_safe::find_frame_compressed_size(rest) != Ok(rest.len()) {
        return Err(WRONG);
    }
    let unpacked = UNPACKER.with(|unpacker| {
        let mut unpacker = unpacker.borrow_mut();
        if unpacker.is_none() {
            *unpacker = zstd::bulk::Decompressor::new().ok();
        }
        // Takes memory for `raw` bytes and fails if the frame holds more.
        unpacker.as_mut()?.decompress(rest, raw).ok()
    });
    match unpacked {
        Some(unpacked) if unpacked.len() == raw => Ok(unpacked.into()),
        _ => Err(WRONG),
    }
}

/// Writes frames.
///
/// A call that is dropped half way, as in a `select!`, has still taken its frames: the next call
/// sends what is left of them first. So a stream never holds a broken frame, but a caller must not
/// send the same frame again.
#[derive(Debug)]
pub struct FrameWriter<W> {
    inner: W,
    zip: Zip,
    waiting: BytesMut,
    misses: u32,
    /// Bytes that went out since packing was last tried.
    since_try: u64,
}

impl<W> FrameWriter<W> {
    /// Writes frames to `inner`.
    pub fn new(inner: W, zip: Zip) -> Self {
        FrameWriter {
            inner,
            zip,
            waiting: BytesMut::new(),
            misses: 0,
            since_try: 0,
        }
    }

    /// The stream. Frames of a call that was dropped are lost.
    pub fn into_inner(self) -> W {
        self.inner
    }

    fn add(&mut self, frame: &Frame) -> Result<(), WireError> {
        if frame.tag & TYPE != frame.tag {
            return Err(WireError::Unknown { tag: frame.tag });
        }
        // An answer may be long where its reader expects it; see `FrameReader::with_limit`.
        let most = match frame.tag {
            tag::OK => MAX_DATA,
            other => limit(other).map_or(MAX_DATA, |limit| limit.raw),
        };
        if frame.body.len() > most {
            return Err(WireError::TooBig {
                tag: frame.tag,
                len: frame.body.len() as u64,
            });
        }
        let packed = self.packed(frame);
        let mut head = Vec::with_capacity(9);
        head.push(
            frame.tag
                | if frame.skip { SKIPPABLE } else { 0 }
                | if packed.is_some() { ZIPPED } else { 0 },
        );
        let body = packed.as_deref().unwrap_or(&frame.body);
        put_varint(&mut head, body.len() as u64);
        self.waiting.reserve(head.len() + body.len());
        self.waiting.extend_from_slice(&head);
        self.waiting.extend_from_slice(body);
        Ok(())
    }

    fn packed(&mut self, frame: &Frame) -> Option<Vec<u8>> {
        if self.zip == Zip::Off || !packs(frame.tag) {
            return None;
        }
        self.since_try += frame.body.len() as u64;
        if frame.body.len() <= WORTH_PACKING
            || (self.misses >= MISSES && self.since_try < TRY_AGAIN)
            || secret::contains_secret(&frame.body)
        {
            return None;
        }
        self.since_try = 0;
        let packed = pack(&frame.body);
        self.misses = if packed.is_some() { 0 } else { self.misses + 1 };
        packed
    }
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    /// Sends one frame, head and body in one write, and flushes.
    pub async fn send(&mut self, frame: Frame) -> Result<(), WireError> {
        self.add(&frame)?;
        self.push_out().await
    }

    /// Sends several frames in one write.
    pub async fn send_all(&mut self, frames: Vec<Frame>) -> Result<(), WireError> {
        for frame in &frames {
            self.add(frame)?;
        }
        self.push_out().await
    }

    /// Shuts the writer down, which ends this direction of the stream. On a
    /// [`StreamIo`](crate::StreamIo) this comes back when the other side has everything.
    pub async fn finish(&mut self) -> Result<(), WireError> {
        self.push_out().await?;
        Ok(self.inner.shutdown().await?)
    }

    async fn push_out(&mut self) -> Result<(), WireError> {
        while !self.waiting.is_empty() {
            if self.inner.write_buf(&mut self.waiting).await? == 0 {
                return Err(WireError::Io(io::ErrorKind::WriteZero.into()));
            }
        }
        // One large frame must not hold its memory for the rest of a quiet stream.
        if self.waiting.capacity() > 4 * READ {
            self.waiting = BytesMut::new();
        }
        Ok(self.inner.flush().await?)
    }
}

//! The messages of a terminal or a command that outlives its viewer: what opens one, and the frames
//! between a holder and whoever looks at it.
//!
//! Offsets count the bytes of the output, or of the input, since the program started, so a viewer
//! that comes back says where it was and nothing is lost or doubled.

use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::{BufMut, Bytes, BytesMut};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

use crate::frame::{Frame, WireError, get_varint, put_varint, tag};
use crate::pipe::only_true;
use crate::{PeerKey, hex};

/// What a program is started on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    /// A terminal. Whoever looks at it later sees its screen, and old output may be skipped.
    Tty,
    /// Plain input, output and error output. Every byte arrives, at one viewer.
    Pipes,
}

/// What a viewer may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Look.
    Watch,
    /// Look and type.
    Control,
}

/// What is started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Run {
    /// The login shell of the account.
    #[serde(with = "only_true")]
    Shell,
    /// That shell with this line, as `ssh host 'line'` does.
    Line(String),
    /// The same with a line that is no UTF-8. Every byte arrives as it is.
    #[serde(rename = "line_b64", with = "in_base64")]
    LineBytes(Vec<u8>),
    /// A program with its arguments and no shell in between.
    Argv(Vec<String>),
    /// Legion's own file server for sftp. The node fills in the program.
    #[serde(with = "only_true")]
    Sftp,
}

mod in_base64 {
    use super::*;

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(from)?)
            .map_err(|_| de::Error::custom("these bytes are not in base64"))
    }
}

/// A terminal or command that an ssh program asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshEnv {
    /// The id of the listener that leads back to the ssh agent of the caller.
    #[serde(default)]
    pub agent: Option<String>,
}

/// The colours of the viewer's terminal, with which a holder answers a program that asks.
///
/// Read only from two texts of the form `#rrggbb`. The answer goes into the input of the program,
/// so any other text here would be typing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Colors {
    /// Of text.
    #[serde(with = "rrggbb")]
    pub fg: [u8; 3],
    /// Behind it.
    #[serde(with = "rrggbb")]
    pub bg: [u8; 3],
}

mod rrggbb {
    use super::*;

    pub(super) fn serialize<S: Serializer>(color: &[u8; 3], to: S) -> Result<S::Ok, S::Error> {
        to.collect_str(&format_args!("#{}", hex::encode(color)))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<[u8; 3], D::Error> {
        let text = String::deserialize(from)?;
        text.strip_prefix('#')
            .and_then(|digits| hex::decode(&digits.to_ascii_lowercase()))
            .ok_or_else(|| de::Error::custom("a colour is `#` and six hex digits"))
    }
}

/// What to start and on what.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldStart {
    /// A terminal or pipes.
    pub kind: HoldKind,
    /// What.
    pub run: Run,
    /// Where. Without it, in the home folder of the account.
    #[serde(default)]
    pub cwd: Option<String>,
    /// What the viewer wants in the environment. Only a few names are taken.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// The width of the viewer's terminal.
    #[serde(default = "eighty")]
    pub cols: u16,
    /// Its height.
    #[serde(default = "twenty_four")]
    pub rows: u16,
    /// Its width in pixels, if the viewer knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xpixel: Option<u16>,
    /// Its height in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ypixel: Option<u16>,
    /// The modes of the terminal, as numbers and values of RFC 4254, section 8. They are set before
    /// the program starts.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "few_modes"
    )]
    pub modes: Vec<(u8, u32)>,
    /// A name to find it by.
    #[serde(default)]
    pub name: Option<String>,
    /// Set if an ssh program asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshEnv>,
}

/// More modes than any system has.
const MAX_MODES: usize = 64;

fn few_modes<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<(u8, u32)>, D::Error> {
    let modes = Vec::deserialize(from)?;
    if modes.len() > MAX_MODES {
        return Err(de::Error::custom("a terminal has at most 64 modes"));
    }
    Ok(modes)
}

fn eighty() -> u16 {
    80
}

fn twenty_four() -> u16 {
    24
}

/// The OPEN of a HOLD stream. Exactly one of `start` and `attach` is given.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldOpen {
    /// The version of this message.
    pub v: u32,
    /// Start this. The same `viewer` never starts twice: a repeat attaches to what it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<HoldStart>,
    /// Or look at the one with this id or name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach: Option<String>,
    /// 16 hex digits, chosen once by the near program.
    pub viewer: String,
    /// Grows by one with each stream of this viewer.
    pub epoch: u64,
    /// The width of its terminal now, for the first picture of one that was there before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    /// Its height.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    /// What it wants to do.
    pub mode: Mode,
    /// The offset of the output it wants next, or the whole screen.
    #[serde(default)]
    pub have: Option<u64>,
    /// How many lines above the screen it wants to see.
    #[serde(default)]
    pub history: u32,
    /// The colours of its terminal.
    #[serde(default)]
    pub colors: Option<Colors>,
    /// What it can do beyond version 1.
    #[serde(default)]
    pub caps: Vec<String>,
    /// The principal it acts as.
    #[serde(rename = "as")]
    pub as_principal: String,
}

/// The answer to [`HoldOpen`], followed by the frames of the holder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldOk {
    /// Its id.
    pub id: String,
    /// Its name, if it has one.
    #[serde(default)]
    pub name: Option<String>,
    /// What this viewer may do.
    pub mode: Mode,
    /// A terminal or pipes.
    pub kind: HoldKind,
}

/// START: what the starter hands to an empty holder, over its socket and never on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldStartFrame {
    /// What to start.
    #[serde(flatten)]
    pub start: HoldStart,
    /// The principal it belongs to.
    pub owner: String,
    /// Its id.
    pub id: String,
    /// The viewer that started it.
    pub viewer: String,
    /// On whose behalf: the machines and devices the start came from, none for this machine.
    #[serde(default)]
    pub by: Vec<PeerKey>,
}

/// ATTACH: who looks at a holder from now on. Written by the node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attach {
    /// The version of this message.
    pub v: u32,
    /// The viewer.
    pub viewer: String,
    /// The highest one of a viewer counts.
    pub epoch: u64,
    /// What it may do.
    pub mode: Mode,
    /// The width of its terminal.
    pub cols: u16,
    /// Its height.
    pub rows: u16,
    /// The offset of the output it wants next, or the whole screen.
    #[serde(default)]
    pub have: Option<u64>,
    /// How many lines above the screen it wants to see.
    #[serde(default)]
    pub history: u32,
    /// The colours of its terminal. Never there for one that only watches.
    #[serde(default)]
    pub colors: Option<Colors>,
    /// What both the viewer and the node can do beyond version 1.
    #[serde(default)]
    pub caps: Vec<String>,
    /// Nothing from before this offset may be shown to it ([`Share::from`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<u64>,
}

/// Somebody else who may look. SHARE carries the whole list of them. He never gets what was there
/// before.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    /// Who.
    pub principal: String,
    /// What he may do.
    pub mode: Mode,
    /// Until when (RFC 3339).
    pub until: String,
    /// The offset of the output at which the sharing began. The holder fills it in.
    #[serde(default)]
    pub from: Option<u64>,
}

/// HELLO of a holder, its first frame to a viewer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldHello {
    /// The version of this message.
    pub v: u32,
    /// What the holder can do beyond version 1.
    #[serde(default)]
    pub caps: Vec<String>,
    /// Its id.
    pub id: String,
    /// A terminal or pipes.
    pub kind: HoldKind,
    /// The width of the terminal.
    pub cols: u16,
    /// Its height.
    pub rows: u16,
    /// The oldest offset of the output it still has.
    pub oldest: u64,
    /// The offset the next output gets.
    pub newest: u64,
    /// How much input of this viewer it has received.
    pub input_at: u64,
    /// The number of the last signal of this viewer that was done.
    pub signal_at: u64,
}

/// STATE: what changed around the output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldState {
    /// The title the program gave its window.
    #[serde(default)]
    pub title: Option<String>,
    /// The width of the terminal.
    pub cols: u16,
    /// Its height.
    pub rows: u16,
    /// How many look.
    pub viewers: u32,
    /// The program shows its second screen, as editors do.
    #[serde(default)]
    pub alt: bool,
}

/// EXIT, and the record that stays: how the program ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldExit {
    /// The version of this message.
    pub v: u32,
    /// Its exit code.
    pub code: i32,
    /// The name of the signal that ended it.
    #[serde(default)]
    pub signal: Option<String>,
    /// The code as the system gave it: on Windows it has 32 bits.
    #[serde(default)]
    pub native: i64,
    /// When (RFC 3339).
    pub ended: String,
    /// Output is missing that the viewer should have had.
    #[serde(default)]
    pub lost: bool,
}

/// In which form output is read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadAs {
    /// Without the sequences that only paint.
    #[default]
    Text,
    /// The screen as it is now.
    Screen,
    /// Every byte, in base64.
    Raw,
}

/// READ: a piece of the output, which acknowledges nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadReq {
    /// From this offset on, or the newest.
    #[serde(default)]
    pub from: Option<u64>,
    /// At most so many bytes.
    pub max: u32,
    /// In which form.
    #[serde(default, rename = "as")]
    pub form: ReadAs,
}

/// The REPLY to [`ReadReq`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadReply {
    /// The output, in the form that was asked for.
    pub text: String,
    /// The offset to go on from.
    pub next: u64,
    /// The oldest offset there is.
    pub oldest: u64,
    /// How many bytes were asked for that are gone.
    #[serde(default)]
    pub skipped: u64,
    /// How the program ended, if it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<HoldExit>,
}

/// WAIT: answer as soon as one of these happened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitReq {
    /// Output before this offset does not count. Without it, only new output does.
    #[serde(default)]
    pub from: Option<u64>,
    /// This text was written.
    #[serde(default)]
    pub text: Option<String>,
    /// Nothing was written for so long.
    #[serde(default)]
    pub quiet_ms: Option<u64>,
    /// The program ended.
    #[serde(default)]
    pub exit: bool,
    /// Answer after this time in any case.
    pub timeout_ms: u64,
}

/// The REPLY to [`WaitReq`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitReply {
    /// Whether it happened, and not only the time passed.
    pub matched: bool,
    /// The offset to go on from.
    pub next: u64,
    /// What was written meanwhile, at most the last 16 KiB.
    pub text: String,
    /// How the program ended, if it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<HoldExit>,
}

/// A signal that a viewer may send.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignalName {
    /// Interrupt, as Ctrl-C.
    Int,
    /// End.
    Term,
    /// The terminal is gone.
    Hup,
    /// End and leave a core file.
    Quit,
    /// End at once.
    Kill,
    /// Whatever the program makes of it.
    Usr1,
    /// Whatever the program makes of it.
    Usr2,
    /// The size changed.
    Winch,
}

impl SignalName {
    /// All of them.
    pub const ALL: [SignalName; 8] = [
        SignalName::Int,
        SignalName::Term,
        SignalName::Hup,
        SignalName::Quit,
        SignalName::Kill,
        SignalName::Usr1,
        SignalName::Usr2,
        SignalName::Winch,
    ];

    /// The name without `SIG`, as it travels.
    pub fn as_str(self) -> &'static str {
        match self {
            SignalName::Int => "INT",
            SignalName::Term => "TERM",
            SignalName::Hup => "HUP",
            SignalName::Quit => "QUIT",
            SignalName::Kill => "KILL",
            SignalName::Usr1 => "USR1",
            SignalName::Usr2 => "USR2",
            SignalName::Winch => "WINCH",
        }
    }
}

impl fmt::Display for SignalName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SignalName {
    type Err = WireError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        SignalName::ALL
            .into_iter()
            .find(|name| name.as_str() == text)
            .ok_or(WireError::Bad("a signal has an unknown name"))
    }
}

const SHORT: WireError = WireError::Bad("a frame of a terminal ends too early");

/// The numbers at the front of a body, and what follows them.
fn numbers<const N: usize>(frame: &Frame) -> Result<([u64; N], Bytes), WireError> {
    let mut rest = &frame.body[..];
    let mut numbers = [0; N];
    for number in &mut numbers {
        *number = get_varint(&mut rest).ok_or(SHORT)?;
    }
    let used = frame.body.len() - rest.len();
    Ok((numbers, frame.body.slice(used..)))
}

fn with_numbers(tag: u8, numbers: &[u64], rest: &[u8]) -> Frame {
    let mut head = Vec::with_capacity(numbers.len() * 8);
    for number in numbers {
        put_varint(&mut head, *number);
    }
    let mut body = BytesMut::with_capacity(head.len() + rest.len());
    body.put_slice(&head);
    body.put_slice(rest);
    Frame::new(tag, body)
}

fn cells(number: u64) -> Result<u16, WireError> {
    u16::try_from(number).map_err(|_| WireError::Bad("a terminal is too large"))
}

/// INPUT: typed bytes at their offset. Seven bytes at most for one key that is pressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    /// The offset of the first one.
    pub at: u64,
    /// The bytes.
    pub bytes: Bytes,
}

impl Input {
    /// As a frame.
    pub fn frame(&self) -> Frame {
        with_numbers(tag::INPUT, &[self.at], &self.bytes)
    }

    /// From a frame.
    pub fn read(frame: &Frame) -> Result<Input, WireError> {
        let ([at], bytes) = numbers(frame)?;
        Ok(Input { at, bytes })
    }
}

/// From which output of the program bytes came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OutputFrom {
    /// The terminal, where both are one.
    Terminal = 0,
    /// Standard output.
    Stdout = 1,
    /// Standard error.
    Stderr = 2,
}

/// OUTPUT: what the program wrote, at its offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    /// The offset of the first byte.
    pub at: u64,
    /// Where it was written.
    pub from: OutputFrom,
    /// The bytes.
    pub bytes: Bytes,
}

impl Output {
    /// As a frame.
    pub fn frame(&self) -> Frame {
        // One byte below 64 is its own varint.
        with_numbers(tag::OUTPUT, &[self.at, self.from as u64], &self.bytes)
    }

    /// From a frame.
    pub fn read(frame: &Frame) -> Result<Output, WireError> {
        let ([at, from], bytes) = numbers(frame)?;
        let from = match from {
            0 => OutputFrom::Terminal,
            1 => OutputFrom::Stdout,
            2 => OutputFrom::Stderr,
            _ => return Err(WireError::Bad("output comes from nowhere")),
        };
        Ok(Output { at, from, bytes })
    }
}

/// SNAPSHOT: bytes that paint the whole screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// The offset the next output has.
    pub at: u64,
    /// The width of the screen.
    pub cols: u16,
    /// Its height.
    pub rows: u16,
    /// How many bytes of output the viewer never got because of it.
    pub skipped: u64,
    /// The bytes.
    pub bytes: Bytes,
}

impl Snapshot {
    /// As a frame.
    pub fn frame(&self) -> Frame {
        let numbers = [
            self.at,
            u64::from(self.cols),
            u64::from(self.rows),
            self.skipped,
        ];
        with_numbers(tag::SNAPSHOT, &numbers, &self.bytes)
    }

    /// From a frame.
    pub fn read(frame: &Frame) -> Result<Snapshot, WireError> {
        let ([at, cols, rows, skipped], bytes) = numbers(frame)?;
        Ok(Snapshot {
            at,
            cols: cells(cols)?,
            rows: cells(rows)?,
            skipped,
            bytes,
        })
    }
}

/// RESIZE: the viewer's terminal has this size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resize {
    /// Its width.
    pub cols: u16,
    /// Its height.
    pub rows: u16,
    /// Width and height in pixels, if the viewer knows them.
    pub pixels: Option<(u16, u16)>,
}

impl Resize {
    /// As a frame.
    pub fn frame(&self) -> Frame {
        let (cols, rows) = (u64::from(self.cols), u64::from(self.rows));
        match self.pixels {
            None => with_numbers(tag::RESIZE, &[cols, rows], &[]),
            Some((x, y)) => {
                with_numbers(tag::RESIZE, &[cols, rows, u64::from(x), u64::from(y)], &[])
            }
        }
    }

    /// From a frame.
    pub fn read(frame: &Frame) -> Result<Resize, WireError> {
        let ([cols, rows], rest) = numbers(frame)?;
        let pixels = if rest.is_empty() {
            None
        } else {
            let ([_, _, x, y], _) = numbers(frame)?;
            Some((cells(x)?, cells(y)?))
        };
        Ok(Resize {
            cols: cells(cols)?,
            rows: cells(rows)?,
            pixels,
        })
    }
}

/// CLOSE: end the program. Done once, however often it arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Close {
    /// Grows by one for each signal and CLOSE of a viewer. 0 is the node's own.
    pub number: u64,
    /// Whatever the program started ends too, at once. Only a node may say so, when a right is gone.
    pub everything: bool,
}

impl Close {
    /// As a frame.
    pub fn frame(&self) -> Frame {
        let numbers = [self.number, 1];
        let count = if self.everything { 2 } else { 1 };
        with_numbers(tag::HOLD_CLOSE, &numbers[..count], &[])
    }

    /// From a frame.
    pub fn read(frame: &Frame) -> Result<Close, WireError> {
        let ([number], rest) = numbers(frame)?;
        Ok(Close {
            number,
            everything: get_varint(&mut &rest[..]) == Some(1),
        })
    }
}

/// SIGNAL: done once, however often it arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signal {
    /// Grows by one for each signal and CLOSE of a viewer.
    pub number: u64,
    /// Which.
    pub name: SignalName,
}

impl Signal {
    /// As a frame.
    pub fn frame(&self) -> Frame {
        with_numbers(tag::SIGNAL, &[self.number], self.name.as_str().as_bytes())
    }

    /// From a frame.
    pub fn read(frame: &Frame) -> Result<Signal, WireError> {
        let ([number], name) = numbers(frame)?;
        let name = std::str::from_utf8(&name).unwrap_or_default().parse()?;
        Ok(Signal { number, name })
    }
}

/// INPUT_ACK: what the program has taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputAck {
    /// The offset of the input up to which it has.
    pub at: u64,
    /// The number of the last signal that was done.
    pub signal: u64,
}

impl InputAck {
    /// As a frame.
    pub fn frame(&self) -> Frame {
        with_numbers(tag::INPUT_ACK, &[self.at, self.signal], &[])
    }

    /// From a frame.
    pub fn read(frame: &Frame) -> Result<InputAck, WireError> {
        let ([at, signal], _) = numbers(frame)?;
        Ok(InputAck { at, signal })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn open() -> Value {
        json!({
            "v": 1,
            "start": {
                "kind": "tty",
                "run": {"shell": true},
                "cwd": null,
                "env": [["TERM", "xterm-256color"]],
                "cols": 120,
                "rows": 40,
                "name": "build"
            },
            "viewer": "0011223344556677",
            "epoch": 1,
            "mode": "control",
            "have": null,
            "history": 2000,
            "colors": {"fg": "#d0d0d0", "bg": "#101010"},
            "caps": [],
            "as": "owner"
        })
    }

    #[test]
    fn an_open_has_the_form_of_the_design() {
        let read: HoldOpen = serde_json::from_value(open()).unwrap();
        let start = read.start.clone().unwrap();
        assert_eq!((start.kind, &start.run), (HoldKind::Tty, &Run::Shell));
        assert_eq!((start.cols, start.rows), (120, 40));
        assert_eq!(read.colors.unwrap().bg, [0x10; 3]);
        assert_eq!(serde_json::to_value(&read).unwrap(), open());

        let mut without = open();
        without.as_object_mut().unwrap().remove("as");
        assert!(serde_json::from_value::<HoldOpen>(without).is_err());
    }

    #[test]
    fn colours_are_two_hex_numbers_and_nothing_else() {
        for wrong in [
            json!({"fg": "#d0d0d0", "bg": "#10101"}),
            json!({"fg": "#d0d0d0", "bg": "#1010100"}),
            json!({"fg": "#d0d0d0", "bg": "101010"}),
            json!({"fg": "#d0d0d0", "bg": "#10101g"}),
            json!({"fg": "#d0d0d0", "bg": "#101010\n"}),
            json!({"fg": "#d0d0d0", "bg": "\u{1b}]11;?\u{7}"}),
            json!({"fg": "#d0d0d0", "bg": "#\u{e9}\u{e9}\u{e9}"}),
            json!({"fg": "#d0d0d0", "bg": null}),
            json!({"fg": "#d0d0d0"}),
            json!("#d0d0d0"),
        ] {
            let mut open = open();
            open["colors"] = wrong.clone();
            assert!(serde_json::from_value::<HoldOpen>(open).is_err(), "{wrong}");
        }
        let colors: Colors =
            serde_json::from_value(json!({"fg": "#Ab0000", "bg": "#000000"})).unwrap();
        assert_eq!(colors.fg, [0xab, 0, 0]);
    }

    #[test]
    fn everything_that_can_be_started_has_one_form() {
        for (run, text) in [
            (Run::Shell, r#"{"shell":true}"#),
            (
                Run::Line("ls | wc -l".to_owned()),
                r#"{"line":"ls | wc -l"}"#,
            ),
            (
                Run::Argv(vec!["tar".to_owned(), "c".to_owned()]),
                r#"{"argv":["tar","c"]}"#,
            ),
            (Run::Sftp, r#"{"sftp":true}"#),
        ] {
            assert_eq!(serde_json::to_string(&run).unwrap(), text);
            assert_eq!(serde_json::from_str::<Run>(text).unwrap(), run);
        }
        assert!(serde_json::from_str::<Run>(r#"{"shell":false}"#).is_err());
    }

    #[test]
    fn a_line_that_is_no_utf8_arrives_byte_for_byte() {
        let every: Vec<u8> = (0..=255).collect();
        for bytes in [&b"ls caf\xe9 \xff\xfe\n"[..], b"", &every] {
            let run = Run::LineBytes(bytes.to_vec());
            let start = HoldStart {
                run: run.clone(),
                ..serde_json::from_value(open()["start"].clone()).unwrap()
            };
            let text = serde_json::to_string(&start).unwrap();
            assert!(text.contains(r#""run":{"line_b64":""#), "{text}");
            let read: HoldStart = serde_json::from_str(&text).unwrap();
            assert_eq!(read.run, run);
        }
        assert_eq!(
            serde_json::to_string(&Run::LineBytes(b"\xff".to_vec())).unwrap(),
            r#"{"line_b64":"/w=="}"#
        );
        for wrong in [r#"{"line_b64":"/w"}"#, r#"{"line_b64":"ls -l"}"#] {
            assert!(serde_json::from_str::<Run>(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_start_from_before_it_had_modes_and_pixels_is_read() {
        // As the first version writes it, which is what `open` gives.
        let old = open()["start"].clone();
        for new in ["modes", "xpixel", "ypixel", "ssh"] {
            assert!(old.get(new).is_none());
        }
        let read: HoldStart = serde_json::from_value(old.clone()).unwrap();
        assert_eq!((read.xpixel, read.ypixel), (None, None));
        assert!(read.modes.is_empty() && read.ssh.is_none());
        // And one that has nothing to say of them writes none, for a reader of that version.
        assert_eq!(serde_json::to_value(&read).unwrap(), old);

        let new = HoldStart {
            xpixel: Some(1600),
            ypixel: Some(900),
            modes: vec![(3, 127), (53, 1)],
            ssh: Some(SshEnv::default()),
            ..read
        };
        let value = serde_json::to_value(&new).unwrap();
        assert_eq!(value["modes"], json!([[3, 127], [53, 1]]));
        assert_eq!(serde_json::from_value::<HoldStart>(value).unwrap(), new);

        let mut many = old;
        many["modes"] = json!(vec![(1, 1); MAX_MODES]);
        assert!(serde_json::from_value::<HoldStart>(many.clone()).is_ok());
        many["modes"] = json!(vec![(1, 1); MAX_MODES + 1]);
        assert!(serde_json::from_value::<HoldStart>(many).is_err());

        // An attach that says nothing of its window is one from before as well.
        let read: HoldOpen = serde_json::from_value(open()).unwrap();
        assert_eq!((read.cols, read.rows), (None, None));
    }

    #[test]
    fn a_start_frame_is_the_start_with_its_owner() {
        let frame = HoldStartFrame {
            start: serde_json::from_value(open()["start"].clone()).unwrap(),
            owner: "owner".to_owned(),
            id: "k3f9q2ab".to_owned(),
            viewer: "0011223344556677".to_owned(),
            by: vec![PeerKey::from_seed(&[7; 32])],
        };
        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(value["run"], json!({"shell": true}));
        assert_eq!(value["owner"], "owner");
        assert_eq!(
            serde_json::from_value::<HoldStartFrame>(value).unwrap(),
            frame
        );
    }

    #[test]
    fn one_key_is_four_to_seven_bytes_on_the_wire() {
        // Two more for the tag and the length.
        for (at, size) in [(0, 2), (100, 3), (100_000, 5)] {
            let input = Input {
                at,
                bytes: Bytes::from_static(b"a"),
            };
            let frame = input.frame();
            assert_eq!(frame.body.len(), size);
            assert_eq!(Input::read(&frame).unwrap(), input);
        }
    }

    #[test]
    fn frames_of_numbers_survive_and_short_ones_are_refused() {
        let bytes = Bytes::from_static(b"\x1b[2Jtext");
        let output = Output {
            at: 70_000,
            from: OutputFrom::Stderr,
            bytes: bytes.clone(),
        };
        // The channel is one byte right behind the offset.
        assert_eq!(output.frame().body[4], 2);
        assert_eq!(Output::read(&output.frame()).unwrap(), output);
        let snapshot = Snapshot {
            at: 1 << 40,
            cols: 300,
            rows: 50,
            skipped: 7,
            bytes,
        };
        assert_eq!(Snapshot::read(&snapshot.frame()).unwrap(), snapshot);
        for (pixels, length) in [(None, 3), (Some((1600, 480)), 7)] {
            let resize = Resize {
                cols: 80,
                rows: 24,
                pixels,
            };
            assert_eq!(resize.frame().body.len(), length);
            assert_eq!(Resize::read(&resize.frame()).unwrap(), resize);
        }
        for (everything, body) in [(false, &[9][..]), (true, &[9, 1])] {
            let close = Close {
                number: 9,
                everything,
            };
            assert_eq!(close.frame().body, body);
            assert_eq!(Close::read(&close.frame()).unwrap(), close);
        }
        let ack = InputAck { at: 64, signal: 2 };
        assert_eq!(InputAck::read(&ack.frame()).unwrap(), ack);
        for name in SignalName::ALL {
            let signal = Signal { number: 9, name };
            assert_eq!(Signal::read(&signal.frame()).unwrap(), signal);
        }

        assert!(Input::read(&Frame::new(tag::INPUT, Bytes::new())).is_err());
        assert!(Resize::read(&Frame::new(tag::RESIZE, &[80][..])).is_err());
        assert!(Resize::read(&with_numbers(tag::RESIZE, &[1 << 16, 24], &[])).is_err());
        assert!(Output::read(&with_numbers(tag::OUTPUT, &[0, 3], b"x")).is_err());
        assert!(Signal::read(&with_numbers(tag::SIGNAL, &[1], b"SEGV")).is_err());
        assert!(Signal::read(&with_numbers(tag::SIGNAL, &[1], b"\xff")).is_err());
    }
}

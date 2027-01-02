//! Opening streams to other machines. The node, the near programs and the phone app each have their
//! own way to reach a peer, and everything above them uses only [`Dialer`].

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use bytes::Bytes;
use legion_proto::{ErrorBody, ErrorCode, HelloResult};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::code::{Code, Ended};
use crate::mem::{self, Delay, MemRead, MemWrite};
use crate::{BoxFuture, BoxRead, BoxWrite, PeerKey, clean};

/// What a stream is for: its first byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Kind {
    /// The bytes of `legion rpc`.
    Rpc = 1,
    /// The bytes of `legion stream`.
    Xfer,
    /// A terminal or a program that outlives the stream.
    Hold,
    /// One connection to something on the other machine, which outlives the stream.
    Pipe,
    /// Connections that somebody makes to the other machine.
    Listen,
    /// One UDP forward. Only on the connection for datagrams.
    Dgram,
    /// The list of machines.
    Peers,
    /// Whether a new version of legion can talk to this machine.
    Probe,
    /// The first stream of a guest.
    Claim,
}

impl Kind {
    /// Every kind, in the order of their bytes.
    pub const ALL: [Kind; 9] = [
        Kind::Rpc,
        Kind::Xfer,
        Kind::Hold,
        Kind::Pipe,
        Kind::Listen,
        Kind::Dgram,
        Kind::Peers,
        Kind::Probe,
        Kind::Claim,
    ];

    /// The kind with this byte. A newer version may have more of them.
    pub fn from_u8(v: u8) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| *kind as u8 == v)
    }

    /// The word in HELLO with which a machine says that it serves this kind.
    pub fn cap(self) -> &'static str {
        match self {
            Kind::Rpc => "rpc",
            Kind::Xfer => "xfer",
            Kind::Hold => "hold",
            Kind::Pipe => "pipe",
            Kind::Listen => "listen",
            Kind::Dgram => "dgram",
            Kind::Peers => "peers",
            Kind::Probe => "probe",
            Kind::Claim => "claim",
        }
    }

    /// Which streams of a connection send first; the higher number wins. A stream that sends a lot
    /// falls back to the one of [`Kind::Xfer`] whatever its kind.
    pub fn priority(self) -> i32 {
        match self {
            Kind::Xfer => -10,
            Kind::Pipe | Kind::Listen | Kind::Dgram => 5,
            Kind::Rpc => 10,
            Kind::Hold => 20,
            Kind::Peers | Kind::Probe | Kind::Claim => 30,
        }
    }
}

/// The code a stream is reset with when one of its halves is dropped early. [`Code::Cut`] until
/// somebody knows better.
#[derive(Clone)]
pub struct ResetCode(Arc<AtomicU32>);

impl ResetCode {
    /// Chooses the code. It counts for what is dropped from now on.
    pub fn set(&self, code: Code) {
        self.0.store(code.number(), Ordering::Relaxed);
    }

    /// The code that would be used now.
    pub fn get(&self) -> Code {
        Code::from_number(u64::from(self.0.load(Ordering::Relaxed))).unwrap_or(Code::Cut)
    }
}

impl Default for ResetCode {
    fn default() -> ResetCode {
        ResetCode(Arc::new(AtomicU32::new(Code::Cut.number())))
    }
}

impl fmt::Debug for ResetCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ResetCode({})", self.get())
    }
}

/// Both directions of an open stream.
///
/// The sender's `shutdown` finishes its direction and comes back when the other side has
/// everything, or after 3 s. A half that is dropped without that is reset with the code of
/// `reset_with`, so a cut never looks like an end. An error of either half tells through
/// [`ended`](crate::ended) how the stream or its connection ended.
pub struct StreamIo {
    /// What the other side sends.
    pub recv: BoxRead,
    /// What goes to the other side.
    pub send: BoxWrite,
    /// The code for a half that is dropped early.
    pub reset_with: ResetCode,
    /// Comes back once the stream broke: the other side reset what it sends or stopped what it gets,
    /// or the connection is gone. It tells so however much is still unread, and stays silent after a
    /// clean end. Only the task that reads may wait for it, since a QUIC stream wakes no other.
    ///
    /// One exception: the socket of this machine's node closes in the same way after a clean end and
    /// after a break. So once the sender of such a stream was shut down, this tells of a break only
    /// when all that came before it was read.
    pub broken: BoxFuture<'static, Ended>,
}

impl StreamIo {
    /// The two ends of a stream inside this process, with `buffer` bytes in each direction.
    pub fn pair(buffer: usize) -> (StreamIo, StreamIo) {
        let (ours, theirs) = (ResetCode::default(), ResetCode::default());
        let delay = Delay::default();
        let (here, there) = mem::pipe(buffer, delay.clone(), ours.clone(), theirs.clone());
        let (back, back_here) = mem::pipe(buffer, delay, theirs.clone(), ours.clone());
        (
            StreamIo::in_memory(back_here, here, ours),
            StreamIo::in_memory(there, back, theirs),
        )
    }

    pub(crate) fn in_memory(recv: MemRead, send: MemWrite, reset_with: ResetCode) -> StreamIo {
        StreamIo {
            broken: mem::broken(&recv, &send),
            recv: Box::new(recv),
            send: Box::new(send),
            reset_with,
        }
    }
}

impl fmt::Debug for StreamIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamIo")
            .field("reset_with", &self.reset_with)
            .finish_non_exhaustive()
    }
}

/// A machine of the fleet, and which of its systems if it has several.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PeerRef {
    /// Its name.
    pub machine: String,
    /// The system that must answer. Without it, the one that runs does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
}

/// The way the bytes take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    /// From machine to machine.
    Direct,
    /// Through one of our relays.
    Relay,
    /// From machine to machine, over a network that is to be avoided, such as another VPN.
    Avoided,
    /// The other machine is this one.
    Local,
}

/// How a peer is reached right now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PathInfo {
    /// The way the bytes take.
    pub via: Via,
    /// The address at its end, or the URL of the relay.
    #[serde(default)]
    pub remote: String,
    /// The network interface of this machine it leaves through, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    /// The round trip in microseconds.
    #[serde(default)]
    pub rtt_us: u64,
    /// Whether any open path, also one that is not used, runs over a network that is to be avoided.
    #[serde(default)]
    pub avoided_open: bool,
}

/// What is known of a peer once its HELLO has come.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeerFacts {
    /// Its key. Absent only for this machine itself, before it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<PeerKey>,
    /// Its name in our list.
    pub machine: String,
    /// Which of its systems answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// What `hello` would answer. A relay host and a guest door keep that to themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hello: Option<HelloResult>,
    /// The account legion runs as there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The hash of its tool list, or nothing if it did not say.
    #[serde(default)]
    pub tools: String,
    /// What it can do: [`Kind::cap`] and a few more words.
    #[serde(default)]
    pub caps: Vec<String>,
    /// What a guest sees in place of a name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// How it is reached.
    pub path: PathInfo,
    /// Whether packing is worth it on this way, and wanted by both sides.
    #[serde(default)]
    pub compress: bool,
}

impl PeerFacts {
    /// Whether the peer serves streams of this kind.
    pub fn can(&self, kind: Kind) -> bool {
        self.caps.iter().any(|cap| cap == kind.cap())
    }
}

/// A stream that is open, its kind byte already sent.
pub struct Opened {
    /// The stream.
    pub io: StreamIo,
    /// What is known of the machine at its other end.
    pub facts: Arc<PeerFacts>,
    /// A value only the two ends of this connection know, which a signature can be bound to. Zero
    /// where there is no QUIC connection.
    pub binding: [u8; 32],
    /// Exactly for [`Kind::Dgram`].
    pub datagrams: Option<Arc<dyn PeerDatagrams>>,
}

impl fmt::Debug for Opened {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Opened")
            .field("io", &self.io)
            .field("facts", &self.facts)
            .field("datagrams", &self.datagrams.is_some())
            .finish_non_exhaustive()
    }
}

/// What became of the pieces of a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// All of them are on their way, as far as this side knows.
    Ok {
        /// There was no room left, and older ones were dropped for them.
        full: bool,
    },
    /// The way carries only smaller pieces by now. None was sent: ask for
    /// [`max`](PeerDatagrams::max) and split the packet again.
    TooLarge,
    /// The connection has ended.
    Gone,
}

/// The datagrams of the connection on which a [`Kind::Dgram`] stream stands. All such streams of
/// one connection share them, so one reader has to hand them out.
pub trait PeerDatagrams: Send + Sync + 'static {
    /// Tells connections apart: there is one reader for each number.
    fn conn(&self) -> u64;

    /// Whether this side dialled. Then its associations have even numbers, from 2 on, and the ones
    /// of the other side odd ones.
    fn dialled(&self) -> bool;

    /// The largest packet that fits right now. It changes with the path, so ask for each packet.
    fn max(&self) -> Option<usize>;

    /// Sends the pieces of one packet, all of them or none, and never waits.
    fn send(&self, pieces: &[Bytes]) -> Sent;

    /// Waits for packets and appends them to `out`. `false` if the connection is gone.
    fn recv<'a>(&'a self, out: &'a mut Vec<Bytes>) -> BoxFuture<'a, bool>;
}

/// Why a stream could not be opened. Whatever it says, not one byte of the caller went out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum DialError {
    /// The node of this machine does not run.
    #[error("the node of this machine does not run")]
    NoNode,
    /// The machine is known, and no key of it is.
    #[error("the machine has no mesh key here")]
    NoKey,
    /// Nothing answered.
    #[error("nothing answered within {waited_ms} ms")]
    Unreachable {
        /// The addresses and relays that were tried.
        tried: Vec<String>,
        /// How long.
        waited_ms: u64,
    },
    /// The machine answered and does not let this one in.
    #[error("refused: {reason}")]
    Refused {
        /// What it gave as a reason.
        reason: String,
    },
    /// The machine has no room for one more stream.
    #[error("the machine is busy")]
    Busy,
    /// Its version of legion cannot do this.
    #[error("the machine lacks `{needs}`")]
    Unsupported {
        /// The capability it lacks.
        needs: String,
    },
    /// The caller did not want it any more.
    #[error("cancelled")]
    Cancelled,
    /// Something on this machine failed.
    #[error("{message}")]
    Io {
        /// What.
        message: String,
    },
}

impl DialError {
    /// The error for whoever asked for `machine`. The dial error itself is under `details.dial`.
    pub fn into_error(self, machine: &str) -> ErrorBody {
        let details = json!({ "dial": &self });
        let error = match self {
            DialError::NoNode => ErrorBody::new(
                ErrorCode::Unreachable,
                format!("{machine} cannot be reached because the legion node of this machine is not running."),
            )
            .with_hint("`legion node status` says why, and `legion node install` sets it up."),
            DialError::NoKey => ErrorBody::new(
                ErrorCode::Unreachable,
                format!("This machine has no mesh key of {machine}."),
            )
            .with_hint(format!(
                "Run `legion fleet.join machine={machine}` while ssh still reaches it, or invite it with `legion fleet.invite`."
            )),
            DialError::Unreachable { tried, waited_ms } => {
                let error = ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!(
                        "{machine} did not answer within {}.{} s.",
                        waited_ms / 1000,
                        waited_ms % 1000 / 100
                    ),
                );
                let tried: Vec<String> = tried.iter().map(|address| clean(address)).collect();
                if tried.is_empty() {
                    error.with_hint(format!(
                        "No address of {machine} is known yet. It tells its addresses once it is connected to a relay or to another machine of the fleet."
                    ))
                } else {
                    error.with_hint(format!(
                        "Check that it is on and has a network. Tried: {}.",
                        tried.join(", ")
                    ))
                }
            }
            DialError::Refused { reason } => {
                let reason = clean(&reason);
                let message = if reason.is_empty() {
                    format!("{machine} does not let this machine in.")
                } else {
                    format!("{machine} does not let this machine in: {reason}")
                };
                ErrorBody::new(ErrorCode::Denied, message).with_hint(format!(
                    "On {machine}, `legion fleet.peers` lists the machines it knows."
                ))
            }
            DialError::Busy => ErrorBody::new(
                ErrorCode::Busy,
                format!("{machine} has no room for another stream right now."),
            )
            .with_hint("Try again in a moment."),
            DialError::Unsupported { needs } => ErrorBody::new(
                ErrorCode::Unsupported,
                format!(
                    "The legion on {machine} is too old for this: it lacks `{}`.",
                    clean(&needs)
                ),
            )
            .with_hint(format!("Update it with `legion --on {machine} meta.update`.")),
            DialError::Cancelled => ErrorBody::new(
                ErrorCode::Cancelled,
                format!("The connection to {machine} was given up before it was made."),
            ),
            DialError::Io { message } => ErrorBody::new(
                ErrorCode::Failed,
                format!("No stream to {machine} could be opened: {}", clean(&message)),
            ),
        };
        error.with_machine(machine).with_details(details)
    }
}

/// Opens streams to peers.
pub trait Dialer: Send + Sync + 'static {
    /// Opens a stream of this kind, within `wait`.
    fn open<'a>(
        &'a self,
        to: &'a PeerRef,
        kind: Kind,
        wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>>;

    /// How the peer is reached right now, or `None` if it is not connected.
    fn path<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>>;

    /// Comes back when dialling the peer again is worth it: the network changed, or it is there.
    fn hint<'a>(&'a self, to: &'a PeerRef) -> BoxFuture<'a, ()> {
        let _ = to;
        Box::pin(std::future::pending())
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::Instant;

    use super::*;
    use crate::{Ended, ended};

    #[test]
    fn kinds_have_their_bytes_caps_and_priorities() {
        let table = [
            (Kind::Rpc, 1, "rpc", 10),
            (Kind::Xfer, 2, "xfer", -10),
            (Kind::Hold, 3, "hold", 20),
            (Kind::Pipe, 4, "pipe", 5),
            (Kind::Listen, 5, "listen", 5),
            (Kind::Dgram, 6, "dgram", 5),
            (Kind::Peers, 7, "peers", 30),
            (Kind::Probe, 8, "probe", 30),
            (Kind::Claim, 9, "claim", 30),
        ];
        assert_eq!(table.map(|row| row.0), Kind::ALL);
        for (kind, byte, cap, priority) in table {
            assert_eq!(Kind::from_u8(byte), Some(kind));
            assert_eq!((kind.cap(), kind.priority()), (cap, priority));
        }
        for byte in [0, 10, crate::CONTROL_STREAM, 255] {
            assert_eq!(Kind::from_u8(byte), None);
        }
    }

    #[tokio::test]
    async fn a_dropped_half_is_reset_and_never_ends_cleanly() {
        let (near, mut far) = StreamIo::pair(64);
        let StreamIo {
            recv,
            mut send,
            reset_with,
            ..
        } = near;
        send.write_all(b"half a message").await.unwrap();
        reset_with.set(Code::Cancelled);
        drop(send);
        let error = far.recv.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert_eq!(ended(&error), Some(&Ended::stream(Code::Cancelled)));

        // The other direction goes on until its reader is dropped as well.
        far.send.write_all(b"x").await.unwrap();
        drop(recv);
        let error = far.send.write_all(b"y").await.unwrap_err();
        assert_eq!(ended(&error), Some(&Ended::stream(Code::Cancelled)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_break_is_told_although_nobody_reads() {
        async fn told(io: &mut StreamIo) -> Option<Ended> {
            let second = Duration::from_secs(1);
            tokio::time::timeout(second, &mut io.broken).await.ok()
        }
        let cancelled = Some(Ended::stream(Code::Cancelled));

        // Its writer goes, with everything still unread, while somebody waits for it.
        let (mut near, mut far) = StreamIo::pair(64);
        near.send.write_all(&[1; 64]).await.unwrap();
        assert_eq!(told(&mut far).await, None);
        near.reset_with.set(Code::Cancelled);
        let (ended, ()) = tokio::join!(told(&mut far), async { drop(near.send) });
        assert_eq!(ended, cancelled);

        // Its reader goes.
        let (near, mut far) = StreamIo::pair(64);
        near.reset_with.set(Code::Cancelled);
        drop(near.recv);
        assert_eq!(told(&mut far).await, cancelled);

        // A clean end is none, also once both ends are gone.
        let (mut near, mut far) = StreamIo::pair(64);
        near.send.write_all(b"all of it").await.unwrap();
        far.send.shutdown().await.unwrap();
        near.recv.read_to_end(&mut Vec::new()).await.unwrap();
        let mut all = Vec::new();
        let (ended, read) = tokio::join!(near.send.shutdown(), far.recv.read_to_end(&mut all));
        ended.unwrap();
        read.unwrap();
        drop(near);
        assert_eq!(told(&mut far).await, None);
    }

    #[tokio::test]
    async fn a_write_of_nothing_is_no_end() {
        let (mut near, mut far) = StreamIo::pair(64);
        near.send.write_all(b"a").await.unwrap();
        assert_eq!(near.send.write(&[]).await.unwrap(), 0);
        near.send.write_all(b"b").await.unwrap();
        near.send.shutdown().await.unwrap();
        let mut all = Vec::new();
        far.recv.read_to_end(&mut all).await.unwrap();
        assert_eq!(all, b"ab");
        near.send.write(&[]).await.unwrap_err();

        let (mut near, far) = StreamIo::pair(64);
        drop(far);
        near.send.write(&[]).await.unwrap_err();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_the_reader_but_not_for_ever() {
        let (mut near, mut far) = StreamIo::pair(64);
        near.send.write_all(b"all of it").await.unwrap();
        let started = Instant::now();
        let reader = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut all = Vec::new();
            far.recv.read_to_end(&mut all).await.unwrap();
            all
        });
        near.send.shutdown().await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(2));
        // Dropping it now changes nothing: it has ended.
        drop(near);
        assert_eq!(reader.await.unwrap(), b"all of it");

        let (mut near, mut far) = StreamIo::pair(64);
        near.send.write_all(b"nobody reads this").await.unwrap();
        let started = Instant::now();
        near.send.shutdown().await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(3));
        drop(near);
        let mut late = Vec::new();
        far.recv.read_to_end(&mut late).await.unwrap();
        assert_eq!(late, b"nobody reads this");
    }

    #[test]
    fn a_dial_error_says_what_to_do_and_survives_the_local_socket() {
        let errors = [
            DialError::NoNode,
            DialError::NoKey,
            DialError::Unreachable {
                tried: vec!["192.0.2.10:41414".to_owned(), "relay.example".to_owned()],
                waited_ms: 2500,
            },
            DialError::Refused {
                reason: "not\u{1b}[2J known".to_owned(),
            },
            DialError::Busy,
            DialError::Unsupported {
                needs: "hold".to_owned(),
            },
            DialError::Cancelled,
            DialError::Io {
                message: "the socket is closed".to_owned(),
            },
        ];
        for error in errors {
            let wire = serde_json::to_value(&error).unwrap();
            assert!(wire["why"].is_string());
            assert_eq!(serde_json::from_value::<DialError>(wire).unwrap(), error);
            let body = error.clone().into_error("tower");
            assert!(body.message.contains("tower"), "{}", body.message);
            assert!(!body.message.contains('\u{1b}'));
            assert_eq!(body.machine.as_deref(), Some("tower"));
            let details = body.details.unwrap();
            assert_eq!(
                serde_json::from_value::<DialError>(details["dial"].clone()).unwrap(),
                error
            );
        }
        let body = DialError::Unreachable {
            tried: vec!["192.0.2.10:41414".to_owned()],
            waited_ms: 2500,
        }
        .into_error("tower");
        assert_eq!(body.message, "tower did not answer within 2.5 s.");
        assert!(body.hint.unwrap().contains("192.0.2.10:41414"));
    }
}

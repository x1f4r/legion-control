//! What the programs of this machine and its node say to each other over the local socket.
//!
//! A program sends one OPEN: for a stream to a peer, answered by READY or FAIL and then the bytes of
//! that stream untouched, or a question to the node itself, answered by OK or FAIL. Programs of the
//! same account trust each other, so nothing here is a wall.

use std::time::Duration;

use legion_proto::ErrorBody;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::dial::{DialError, Kind, PeerFacts, PeerRef};
use crate::frame::{Frame, WireError, tag};
use crate::pipe::Target;
use crate::{PeerKey, VERSION};

/// Opens a stream to a peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenReq {
    /// The version of this message.
    pub v: u32,
    /// To whom.
    pub to: PeerRef,
    /// The byte of the [`Kind`]. [`Kind::Dgram`] is not offered here: its packets do not fit into a
    /// stream of bytes.
    pub kind: u8,
    /// How long the node may try, in milliseconds.
    pub wait_ms: u64,
}

impl OpenReq {
    /// A request of this version.
    pub fn new(to: PeerRef, kind: Kind, wait: Duration) -> OpenReq {
        OpenReq {
            v: VERSION,
            to,
            kind: kind as u8,
            wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        }
    }
}

/// The first frame on the local socket.
#[derive(Clone, Debug, PartialEq)]
pub enum LocalOpen {
    /// A stream to a peer.
    Stream(OpenReq),
    /// Something for the node itself. Boxed, since a forward is much longer than the rest.
    Node(Box<SelfOp>),
}

impl LocalOpen {
    /// Reads the OPEN of a program.
    pub fn read(frame: &Frame) -> Result<LocalOpen, WireError> {
        #[derive(Deserialize)]
        struct ToNode {
            #[serde(rename = "self")]
            op: SelfOp,
        }
        if frame.tag != tag::OPEN {
            return Err(WireError::Bad("the local socket takes an OPEN first"));
        }
        let value: Value = frame.parse()?;
        let wrong = |_| WireError::Bad("an OPEN does not have the form it should have");
        if value.get("self").is_some() {
            let to_node: ToNode = serde_json::from_value(value).map_err(wrong)?;
            Ok(LocalOpen::Node(Box::new(to_node.op)))
        } else {
            serde_json::from_value(value)
                .map(LocalOpen::Stream)
                .map_err(wrong)
        }
    }

    /// The frame that carries it.
    pub fn frame(&self) -> Frame {
        match self {
            LocalOpen::Stream(open) => Frame::json(tag::OPEN, open),
            LocalOpen::Node(op) => Frame::json(tag::OPEN, &json!({"v": VERSION, "self": op})),
        }
    }
}

/// The body of READY: the stream is open, and everything from here on belongs to it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ready {
    /// The version of this message.
    pub v: u32,
    /// Who is at the other end.
    pub facts: PeerFacts,
}

/// The body of FAIL on the local socket: the stream could not be opened, so nothing ran.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DialFail {
    /// What a person is told.
    pub error: ErrorBody,
    /// Always `false`.
    #[serde(default)]
    pub ran: bool,
    /// Why, if it was the dialling that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dial: Option<DialError>,
}

impl DialFail {
    /// The answer to an OPEN whose peer could not be reached.
    pub fn of(error: DialError, machine: &str) -> DialFail {
        DialFail {
            error: error.clone().into_error(machine),
            ran: false,
            dial: Some(error),
        }
    }
}

/// What a program may ask the node itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SelfOp {
    /// How the node is: sockets, relay, links, children, holders, pipes, forwards and update.
    Status,
    /// The path to one peer, or to all that are connected.
    Link {
        /// Only this one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        /// And only this system of it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system: Option<String>,
        /// Connect first if there is no connection.
        #[serde(default)]
        dial: bool,
    },
    /// A file of the configuration changed: read them again now.
    Reload,
    /// Keep an invitation open. The answer is [`Invited`], and comes once a relay lets the key
    /// through, or after 3 seconds.
    Invite {
        /// The public half of its temporary key. The secret half stands only in the line.
        key: PeerKey,
        /// What whoever comes with it asks for.
        ask: InviteAsk,
        /// Until when, in unix seconds.
        exp: u64,
    },
    /// End an invitation.
    Uninvite {
        /// The one with this key, or every one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<PeerKey>,
    },
    /// Serve a forward from now on.
    FwdAdd(Forward),
    /// The forwards there are.
    FwdList,
    /// End a forward.
    FwdRemove {
        /// Which.
        id: String,
    },
    /// Keep the socket open and send [`NodeEvent`]s as NOTE frames.
    Watch,
    /// Let running work end and then the node itself.
    Drain {
        /// Why.
        why: DrainWhy,
        /// The id of the update.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        update: Option<String>,
        /// The child that carries the call which asked for this, and which nobody waits for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish: Option<u64>,
    },
    /// What macOS lets the node do; with `ask`, touch what it asks a person about.
    Permissions {
        /// Whether a question may appear on the screen.
        #[serde(default)]
        ask: bool,
    },
    /// Look at the network again, as after a wake.
    NetworkChanged,
}

/// What an invitation is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InviteAsk {
    /// New machines. Each of them asks to come into the list, and a person decides.
    Machine {
        /// The name it gets, in place of the one it gives itself.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// The same for its system.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system: Option<String>,
        /// What it may do once it is in.
        principal: String,
        /// On whose behalf the invitation was made.
        #[serde(default)]
        by: Vec<PeerKey>,
    },
    /// One phone, which then pairs.
    Device {
        /// The id of its pairing invite.
        id: String,
    },
    /// One guest.
    Guest {
        /// The id of his entry in guests.toml.
        id: String,
    },
}

/// The answer to [`SelfOp::Invite`]: where the node can be reached, for the line.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invited {
    /// The relays, the nearest first.
    #[serde(default)]
    pub relays: Vec<String>,
    /// Its own addresses.
    #[serde(default)]
    pub addrs: Vec<String>,
}

/// Why a node drains.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainWhy {
    /// A new version takes over.
    Update,
    /// It starts again.
    Restart,
    /// It stays down.
    Stop,
}

/// What a forward listens on, on this machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FwdAt {
    /// A port on 127.0.0.1 and ::1. 0 lets the node choose, which then keeps what it chose.
    Tcp {
        /// The port.
        port: u16,
    },
    /// The same for UDP.
    Udp {
        /// The port.
        port: u16,
    },
    /// A unix socket.
    Unix(String),
    /// A named pipe on Windows.
    Pipe(String),
}

/// A forward: whoever connects here reaches something on another machine, or the other way round.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forward {
    /// Its name for `fwd_remove`. The node gives one if there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Where it listens.
    pub at: FwdAt,
    /// The machine it leads to.
    pub to: PeerRef,
    /// What it reaches there.
    pub target: Target,
    /// The other way round: it listens at `at` on the machine `to` and reaches `target` from this
    /// one. Only a port can be opened there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub there: bool,
    /// Let requests of web pages through unchecked.
    #[serde(default)]
    pub raw: bool,
    /// The principal each of its connections is opened as. Required, because the node would
    /// otherwise lend its own rights to whoever asked.
    #[serde(rename = "as")]
    pub as_principal: String,
    /// On whose behalf it was made.
    #[serde(default)]
    pub by: Vec<PeerKey>,
    /// Until when, if the credential of the one who asked ends (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
}

/// The body of a NOTE on a socket that watches. Only what happened is there.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeEvent {
    /// The network changed, or the machine woke up.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network: bool,
    /// Something changed for this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    /// What: `up` or `down`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// How far an update is: the object `update` of `meta.version`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    /// Its id, unless the guard had to notice the new program by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The SHA-256 of the program file, as 64 hex digits.
    pub sha256: String,
    /// How far it is.
    pub state: UpdatePhase,
    /// The version it brought.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why it was rolled back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// What [`UpdateState::state`] says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    /// The new program runs and has to prove itself.
    Trial,
    /// A peer has reached it.
    Confirmed,
    /// It works, and no peer was there to say so.
    Unconfirmed,
    /// The old program is back.
    RolledBack,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dial::{PathInfo, Via};

    #[test]
    fn a_stream_and_a_question_to_the_node_are_told_apart() {
        let open = br#"{"v":1,"to":{"machine":"tower","system":"linux"},"kind":1,"wait_ms":2500}"#;
        let frame = Frame::new(tag::OPEN, &open[..]);
        let read = LocalOpen::read(&frame).unwrap();
        let request = OpenReq::new(
            PeerRef {
                machine: "tower".to_owned(),
                system: Some("linux".to_owned()),
            },
            Kind::Rpc,
            Duration::from_millis(2500),
        );
        assert_eq!(read, LocalOpen::Stream(request));
        assert_eq!(read.frame(), frame);

        let ops = [
            (SelfOp::Status, r#"{"op":"status"}"#),
            (
                SelfOp::Link {
                    machine: Some("tower".to_owned()),
                    system: None,
                    dial: true,
                },
                r#"{"op":"link","machine":"tower","dial":true}"#,
            ),
            (
                SelfOp::Drain {
                    why: DrainWhy::Restart,
                    update: None,
                    finish: Some(3),
                },
                r#"{"op":"drain","why":"restart","finish":3}"#,
            ),
            (SelfOp::NetworkChanged, r#"{"op":"network_changed"}"#),
            (SelfOp::Uninvite { key: None }, r#"{"op":"uninvite"}"#),
        ];
        for (op, text) in ops {
            let open = LocalOpen::Node(Box::new(op));
            let frame = open.frame();
            assert_eq!(
                String::from_utf8_lossy(&frame.body),
                format!(r#"{{"v":1,"self":{text}}}"#)
            );
            assert_eq!(LocalOpen::read(&frame).unwrap(), open);
        }
        for wrong in [
            r#"{"v":1}"#,
            r#"{"v":1,"self":{"op":"explode"}}"#,
            r#"{"v":1,"self":null}"#,
        ] {
            let frame = Frame::new(tag::OPEN, wrong.as_bytes().to_vec());
            assert!(LocalOpen::read(&frame).is_err(), "{wrong}");
        }
        assert!(LocalOpen::read(&Frame::new(tag::DATA, &open[..])).is_err());
    }

    #[test]
    fn a_forward_without_its_principal_is_refused() {
        let text = |as_principal: &str| {
            format!(
                r#"{{"v":1,"self":{{"op":"fwd_add","at":{{"tcp":{{"port":8080}}}},"to":{{"machine":"tower"}},"target":{{"service":"notes"}}{as_principal}}}}}"#
            )
        };
        let without = Frame::new(tag::OPEN, text(""));
        assert!(LocalOpen::read(&without).is_err());
        let with = Frame::new(tag::OPEN, text(r#","as":"agent:claude""#));
        let LocalOpen::Node(op) = LocalOpen::read(&with).unwrap() else {
            panic!("not for the node");
        };
        let SelfOp::FwdAdd(forward) = *op else {
            panic!("not a forward");
        };
        assert_eq!(forward.as_principal, "agent:claude");
        assert_eq!(forward.at, FwdAt::Tcp { port: 8080 });
    }

    #[test]
    fn an_invitation_names_its_key_and_what_it_is_for() {
        let key = PeerKey::from_seed(&[7; 32]);
        let machine = InviteAsk::Machine {
            name: Some("laptop".to_owned()),
            system: None,
            principal: "owner".to_owned(),
            by: Vec::new(),
        };
        for (ask, text) in [
            (
                machine,
                r#"{"machine":{"name":"laptop","principal":"owner","by":[]}}"#,
            ),
            (
                InviteAsk::Device {
                    id: "0011".to_owned(),
                },
                r#"{"device":{"id":"0011"}}"#,
            ),
            (
                InviteAsk::Guest {
                    id: "anna".to_owned(),
                },
                r#"{"guest":{"id":"anna"}}"#,
            ),
        ] {
            let op = SelfOp::Invite {
                key,
                ask,
                exp: 1_800_000_000,
            };
            let text = format!(r#"{{"op":"invite","key":"{key}","ask":{text},"exp":1800000000}}"#);
            assert_eq!(serde_json::to_string(&op).unwrap(), text);
            assert_eq!(serde_json::from_str::<SelfOp>(&text).unwrap(), op);
        }
        let without = r#"{"op":"invite","key":"00","ask":{"device":{"id":"0011"}},"exp":1}"#;
        assert!(serde_json::from_str::<SelfOp>(without).is_err());
    }

    #[test]
    fn answers_survive_the_socket() {
        let ready = Ready {
            v: 1,
            facts: PeerFacts {
                key: Some(PeerKey::from_seed(&[7; 32])),
                machine: "tower".to_owned(),
                system: None,
                hello: None,
                account: Some("me".to_owned()),
                tools: String::new(),
                caps: vec!["rpc".to_owned()],
                label: None,
                path: PathInfo {
                    via: Via::Direct,
                    remote: "192.0.2.10:41414".to_owned(),
                    interface: None,
                    rtt_us: 800,
                    avoided_open: false,
                },
                compress: true,
            },
        };
        let frame = Frame::json(tag::READY, &ready);
        assert_eq!(frame.parse::<Ready>().unwrap(), ready);

        let fail = DialFail::of(DialError::NoKey, "tower");
        let frame = Frame::json(tag::FAIL, &fail);
        assert_eq!(frame.parse::<DialFail>().unwrap(), fail);
        // Whoever reads only what every FAIL has learns that nothing ran.
        let plain: crate::channel::FailMsg = frame.parse().unwrap();
        assert!(!plain.ran);
    }

    #[test]
    fn an_event_says_only_what_happened() {
        let event = NodeEvent {
            network: true,
            ..NodeEvent::default()
        };
        assert_eq!(
            serde_json::to_string(&event).unwrap(),
            r#"{"network":true}"#
        );
        let up: NodeEvent = serde_json::from_str(r#"{"peer":"tower","state":"up"}"#).unwrap();
        assert!(!up.network && up.peer.as_deref() == Some("tower"));
    }
}

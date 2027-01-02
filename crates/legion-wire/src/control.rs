//! The one-way stream each side opens first on a connection, and the datagrams beside it: who is
//! there, and how a connection ends without losing anything.

use bytes::Bytes;
use legion_proto::HelloResult;
use legion_proto::account::valid_account;
use serde::{Deserialize, Serialize};

use crate::clean;
use crate::frame::{Frame, WireError, tag};

/// The body of HELLO, the first frame each side sends. What is in it depends on who is asked: a
/// relay host learns no name and no version, a guest only a label.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HelloMsg {
    /// The version of this message.
    pub v: u32,
    /// What `hello` would answer to this peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hello: Option<HelloResult>,
    /// The account legion runs as, for ssh configurations. Checked by [`HelloMsg::read`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The first 32 hex digits of the hash of the whole tool list in canonical JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<String>,
    /// What this side serves: the words of [`Kind::cap`](crate::Kind::cap) and a few more.
    #[serde(default)]
    pub caps: Vec<String>,
    /// 16 hex digits, new at each start of the node. Another one means that the older connections
    /// of this key lead to a process that is gone.
    #[serde(default)]
    pub instance: String,
    /// Where this side may be reached directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addrs: Vec<String>,
    /// The relay it is connected to. A suggestion: only one of our own list is ever used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// The revision of its list of machines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers_rev: Option<String>,
    /// Whether it runs with the rights of an administrator (Windows).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub elevated: bool,
    /// The dialler opened this connection for one stream of its own. The other side opens none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub single: bool,
    /// What a guest is shown instead of a name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Said to a guest whose service is a web page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<GuestHttp>,
    /// Set by [`HelloMsg::read`] if the peer sent an account that is no account name.
    #[serde(skip)]
    pub account_refused: bool,
}

/// How a guest asks for the web page that is his service.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestHttp {
    /// The host name the service wants in its requests, if it insists on one.
    #[serde(default)]
    pub host: Option<String>,
}

impl HelloMsg {
    /// Reads the HELLO of a peer. Its account goes into ssh configurations and command lines, so
    /// one that is not a plain name becomes `None`. Control characters are taken out of every other
    /// text. Whether an address or the relay is one is for those to check who use it.
    pub fn read(frame: &Frame) -> Result<HelloMsg, WireError> {
        if frame.tag != tag::HELLO {
            return Err(WireError::Bad("a connection did not begin with a HELLO"));
        }
        let mut hello: HelloMsg = frame.parse()?;
        let sent = hello.account.is_some();
        hello.account = hello.account.filter(|account| valid_account(account));
        hello.account_refused = sent && hello.account.is_none();
        clean_all(
            [&mut hello.instance]
                .into_iter()
                .chain(&mut hello.tools)
                .chain(&mut hello.caps)
                .chain(&mut hello.addrs)
                .chain(&mut hello.relay)
                .chain(&mut hello.peers_rev)
                .chain(&mut hello.label)
                .chain(hello.http.iter_mut().filter_map(|http| http.host.as_mut())),
        );
        if let Some(result) = &mut hello.hello {
            clean_all(
                [
                    &mut result.node,
                    &mut result.version,
                    &mut result.os,
                    &mut result.arch,
                ]
                .into_iter()
                .chain(&mut result.node_id)
                .chain(&mut result.build)
                .chain(&mut result.systems)
                .chain(&mut result.system)
                .chain(&mut result.boot_id),
            );
        }
        Ok(hello)
    }

    /// The frame that carries it.
    pub fn frame(&self) -> Frame {
        Frame::json(tag::HELLO, self)
    }
}

fn clean_all<'a>(texts: impl Iterator<Item = &'a mut String>) {
    for text in texts {
        *text = clean(text);
    }
}

/// Why a side wants to end a connection that works.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByeWhy {
    /// Nobody has used it for a while.
    Idle,
    /// There is another one that does the same.
    Surplus,
    /// The node ends for an update or a restart and comes back.
    Update,
    /// The node ends.
    Shutdown,
    /// A reason of a newer version.
    #[serde(other)]
    Other,
}

/// The body of BYE.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bye {
    /// Why.
    pub why: ByeWhy,
    /// When dialling again is worth it, in milliseconds.
    #[serde(default)]
    pub back_ms: u64,
}

/// The body of BYE_OK.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByeOk {
    /// How many streams in both directions this side ever opened on the connection, so the other
    /// one knows when it has seen them all.
    pub opened: u64,
}

/// The body of NOTE: what changed since HELLO. That of a peer is read with [`Note::read`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// Where this side may be reached directly now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addrs: Option<Vec<String>>,
    /// The relay it is connected to now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// The revision of its list of machines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers_rev: Option<String>,
    /// The hash of its tool list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<String>,
}

impl Note {
    /// Reads the NOTE of a peer, and takes control characters out of its texts as
    /// [`HelloMsg::read`] does.
    pub fn read(frame: &Frame) -> Result<Note, WireError> {
        if frame.tag != tag::NOTE {
            return Err(WireError::Bad("this frame is no NOTE"));
        }
        let mut note: Note = frame.parse()?;
        clean_all(
            note.addrs
                .iter_mut()
                .flatten()
                .chain(&mut note.relay)
                .chain(&mut note.peers_rev)
                .chain(&mut note.tools),
        );
        Ok(note)
    }
}

/// A question whether the other side is there, or the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ping {
    /// Are you there?
    Ping(u32),
    /// Yes, with the number of the question.
    Pong(u32),
}

/// The head of association 0, which no UDP forward ever gets. So no packet of one can be taken for
/// a ping, nor a ping for a packet.
const NO_FORWARD: u8 = 0;

fn datagram(tag: u8, number: u32) -> Bytes {
    let [a, b, c, d] = number.to_be_bytes();
    Bytes::copy_from_slice(&[NO_FORWARD, tag, a, b, c, d])
}

/// The datagram that asks. Datagrams do not wait behind streams whose reader has stopped.
pub fn put_ping(number: u32) -> Bytes {
    datagram(tag::PING, number)
}

/// The datagram that answers.
pub fn put_pong(number: u32) -> Bytes {
    datagram(tag::PONG, number)
}

/// Reads a datagram, or gives `None` for one that is a packet of a forward or nothing at all.
pub fn take(datagram: &[u8]) -> Option<Ping> {
    let [NO_FORWARD, tag, a, b, c, d] = *datagram else {
        return None;
    };
    let number = u32::from_be_bytes([a, b, c, d]);
    match tag {
        tag::PING => Some(Ping::Ping(number)),
        tag::PONG => Some(Ping::Pong(number)),
        _ => None,
    }
}

/// The value a HELLO names as `instance`: 16 hex digits nobody has used before.
pub fn new_instance() -> Result<String, getrandom::Error> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes)?;
    Ok(crate::hex::encode(&bytes))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::frame::put_varint;

    #[test]
    fn an_account_that_is_no_name_is_dropped() {
        for account in [
            "me\nProxyCommand x",
            "me\"",
            "me you",
            "me\u{b}",
            "-oProxyCommand=x",
            "",
            "a\u{7f}",
        ] {
            let frame = Frame::json(tag::HELLO, &json!({"v": 1, "account": account}));
            let hello = HelloMsg::read(&frame).unwrap();
            assert_eq!(hello.account, None, "{account:?}");
            assert!(hello.account_refused);
        }
        for account in ["me", "First.Last", "TOWER\\me", "m\u{e9}"] {
            let frame = Frame::json(tag::HELLO, &json!({"v": 1, "account": account}));
            let hello = HelloMsg::read(&frame).unwrap();
            assert_eq!(hello.account.as_deref(), Some(account));
            assert!(!hello.account_refused);
        }
    }

    #[test]
    fn no_text_of_a_hello_or_a_note_keeps_a_control_character() {
        let text = || "a\u{1b}[2J\u{9b}b\n".to_owned();
        // Every field by its name, so that one that is added has to be thought of here as well.
        let hello = HelloMsg {
            v: 1,
            hello: Some(HelloResult {
                node: text(),
                node_explicit: Some(true),
                node_id: Some(text()),
                version: text(),
                build: Some(text()),
                protocol: 1,
                os: text(),
                arch: text(),
                systems: vec![text(), text()],
                system: Some(text()),
                boot_id: Some(text()),
            }),
            account: Some(text()),
            tools: Some(text()),
            caps: vec![text()],
            instance: text(),
            addrs: vec![text(), text()],
            relay: Some(text()),
            peers_rev: Some(text()),
            elevated: false,
            single: false,
            label: Some(text()),
            http: Some(GuestHttp { host: Some(text()) }),
            account_refused: false,
        };
        let read = HelloMsg::read(&hello.frame()).unwrap();
        assert!(read.account_refused);
        // All are still there but the account, which is refused and not repaired.
        let sent = serde_json::to_string(&hello).unwrap();
        let kept = serde_json::to_string(&read).unwrap();
        assert_eq!(
            kept.matches("\"a[2Jb\"").count(),
            sent.matches("\"a\\u001b[2J\u{9b}b\\n\"").count() - 1,
            "{kept}"
        );

        let note = Note {
            addrs: Some(vec![text(), text()]),
            relay: Some(text()),
            peers_rev: Some(text()),
            tools: Some(text()),
        };
        let read = Note::read(&Frame::json(tag::NOTE, &note)).unwrap();
        let clean = || "a[2Jb".to_owned();
        let expected = Note {
            addrs: Some(vec![clean(), clean()]),
            relay: Some(clean()),
            peers_rev: Some(clean()),
            tools: Some(clean()),
        };
        assert_eq!(read, expected);
        assert!(Note::read(&hello.frame()).is_err());
    }

    #[test]
    fn a_short_hello_and_one_of_a_newer_version_can_be_read() {
        let relay = Frame::new(
            tag::HELLO,
            &br#"{"v":1,"caps":["peers"],"instance":"00ff00ff00ff00ff"}"#[..],
        );
        let hello = HelloMsg::read(&relay).unwrap();
        assert_eq!(hello.caps, ["peers"]);
        assert!(hello.hello.is_none() && !hello.single && !hello.account_refused);
        let newer = Frame::new(
            tag::HELLO,
            &br#"{"v":2,"label":"no\u001bte","new":{"a":1}}"#[..],
        );
        let hello = HelloMsg::read(&newer).unwrap();
        assert_eq!(hello.label.as_deref(), Some("note"));
        assert!(HelloMsg::read(&Frame::new(tag::NOTE, &b"{\"v\":1}"[..])).is_err());
        let web: HelloMsg =
            serde_json::from_str(r#"{"v":1,"label":"notes","http":{"host":null}}"#).unwrap();
        assert_eq!(web.http, Some(GuestHttp { host: None }));
        // Nothing that this side does not say is written.
        let text = serde_json::to_string(&HelloMsg {
            v: 1,
            caps: vec!["peers".to_owned()],
            instance: "00ff00ff00ff00ff".to_owned(),
            ..HelloMsg::default()
        })
        .unwrap();
        assert_eq!(
            text,
            r#"{"v":1,"caps":["peers"],"instance":"00ff00ff00ff00ff"}"#
        );
    }

    #[test]
    fn an_unknown_reason_to_end_is_still_one() {
        let frame = Frame::new(tag::BYE, &br#"{"why":"moon"}"#[..]);
        let bye: Bye = frame.parse().unwrap();
        assert_eq!((bye.why, bye.back_ms), (ByeWhy::Other, 0));
        let frame = Frame::json(
            tag::BYE,
            &Bye {
                why: ByeWhy::Update,
                back_ms: 300,
            },
        );
        assert_eq!(&frame.body[..], br#"{"why":"update","back_ms":300}"#);
    }

    #[test]
    fn a_ping_is_never_a_packet_of_a_forward() {
        assert_eq!(put_ping(7).len(), 6);
        assert_eq!(take(&put_ping(7)), Some(Ping::Ping(7)));
        assert_eq!(take(&put_pong(u32::MAX)), Some(Ping::Pong(u32::MAX)));
        // Forwards begin with `association << 1 | pieces`, and associations with 1.
        for association in (1..200u64).chain([1 << 20, u64::from(u32::MAX)]) {
            for pieces in 0..2 {
                let mut packet = Vec::new();
                put_varint(&mut packet, association << 1 | pieces);
                let head = packet.len();
                for rest in 0..8 {
                    packet.resize(head + rest, tag::PING);
                    assert_eq!(take(&packet), None);
                }
            }
        }
        for wrong in [&[][..], &[0], &[0, tag::PING, 0, 0, 0], &[0, 1, 0, 0, 0, 0]] {
            assert_eq!(take(wrong), None);
        }
        assert_eq!(take(&[0, tag::PING, 0, 0, 0, 1, 0]), None);
    }

    #[test]
    fn instances_differ() {
        let (one, other) = (new_instance().unwrap(), new_instance().unwrap());
        assert_eq!(one.len(), 16);
        assert_ne!(one, other);
    }
}

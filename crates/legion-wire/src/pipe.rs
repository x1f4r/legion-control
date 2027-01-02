//! The messages of PIPE, LISTEN and DGRAM streams.
//!
//! Each opening one names the principal it is made as, and one without it cannot be read: a far
//! side that had to guess would take the rights of the machine, which are more than those of the
//! agent that asked.

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

/// What a pipe leads to on the far machine.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// A service that machine has published, by its name.
    Service(String),
    /// A TCP port as seen from that machine.
    Tcp {
        /// A name or an address.
        host: String,
        /// The port.
        port: u16,
    },
    /// A UDP port as seen from that machine.
    Udp {
        /// A name or an address.
        host: String,
        /// The port.
        port: u16,
    },
    /// A unix socket.
    Unix(String),
    /// A named pipe on Windows, without `\\.\pipe\`.
    Pipe(String),
    /// The ssh server of that machine.
    #[serde(with = "only_true")]
    Sshd,
    /// A connection that a [`ListenOpen`] has reported.
    Accepted {
        /// The id of the listener.
        listen: String,
        /// The number of the connection.
        conn: u64,
    },
}

/// Writes a choice that holds nothing as `true`, and reads nothing else.
pub(crate) mod only_true {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
        if bool::deserialize(deserializer)? {
            Ok(())
        } else {
            Err(de::Error::custom("only `true` has a meaning here"))
        }
    }
}

/// The OPEN of a PIPE stream: a new pipe, or one that goes on after a cut.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipeOpen {
    /// The version of this message.
    pub v: u32,
    /// 32 hex digits, chosen once by the near side.
    pub id: String,
    /// Grows by one with each stream of the same pipe. The highest counts.
    pub epoch: u64,
    /// The near side has not seen an OK yet, so the pipe may be new.
    #[serde(default)]
    pub fresh: bool,
    /// Where it leads.
    pub to: Target,
    /// How many bytes the near side has received.
    #[serde(default)]
    pub recv: u64,
    /// How many of them its program has.
    #[serde(default)]
    pub ack: u64,
    /// How much the far side may have under way without an acknowledgement.
    pub win: u64,
    /// The principal it is opened as.
    #[serde(rename = "as")]
    pub as_principal: String,
    /// It belongs to an ssh program. Other rights are asked for then, never more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssh: bool,
}

/// The answer to [`PipeOpen`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipeOk {
    /// How many bytes the far side has received.
    pub recv: u64,
    /// How many of them its program has.
    pub ack: u64,
    /// How much the near side may have under way without an acknowledgement.
    pub win: u64,
    /// The address that was dialled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialled: Option<String>,
}

/// How a pipe ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipeWhy {
    /// The program at one end broke its connection.
    Reset,
    /// Both directions are done.
    Done,
    /// The right to use it ended.
    Denied,
    /// It was cut for too long.
    Timeout,
    /// A reason of a newer version.
    #[serde(other)]
    Other,
}

/// The body of CLOSE on a pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipeClose {
    /// How it ended.
    pub why: PipeWhy,
}

/// Where the far machine listens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenAt {
    /// A port on loopback; 0 lets that machine choose. Its answer names the one it got.
    Tcp {
        /// The port.
        port: u16,
    },
    /// A unix socket. `auto` in the question, its path in the answer.
    Unix(String),
    /// The socket of an ssh agent.
    #[serde(with = "only_true")]
    Agent,
}

/// The OPEN of a LISTEN stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenOpen {
    /// The version of this message.
    pub v: u32,
    /// 32 hex digits, chosen once by the near side.
    pub listen: String,
    /// Grows by one with each stream of the same listener.
    pub epoch: u64,
    /// Where.
    pub at: ListenAt,
    /// What people are shown for it.
    #[serde(default)]
    pub label: String,
    /// The principal it is opened as.
    #[serde(rename = "as")]
    pub as_principal: String,
    /// As in [`PipeOpen`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssh: bool,
}

/// The answer to [`ListenOpen`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenOk {
    /// Where that machine listens now.
    pub at: ListenAt,
}

/// The body of ACCEPTED: somebody connected, and [`Target::Accepted`] fetches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accepted {
    /// The number of the connection.
    pub conn: u64,
}

/// The OPEN of a DGRAM stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DgramOpen {
    /// The version of this message.
    pub v: u32,
    /// The number its packets carry. 0 is never one.
    pub assoc: u32,
    /// Where they go.
    pub to: Target,
    /// The principal it is opened as.
    #[serde(rename = "as")]
    pub as_principal: String,
}

/// The answer to [`DgramOpen`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DgramOk {
    /// The largest packet that is carried.
    pub limit: u32,
}

/// The body of NOTICE: what could not be carried since the last one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// Packets that were too large.
    #[serde(default)]
    pub oversize: u64,
    /// The largest packet that is carried.
    #[serde(default)]
    pub limit: u32,
    /// Packets that were dropped because the way was full.
    #[serde(default)]
    pub dropped: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_have_one_form_each() {
        let table = [
            (
                Target::Service("notes".to_owned()),
                r#"{"service":"notes"}"#,
            ),
            (
                Target::Tcp {
                    host: "127.0.0.1".to_owned(),
                    port: 5432,
                },
                r#"{"tcp":{"host":"127.0.0.1","port":5432}}"#,
            ),
            (
                Target::Udp {
                    host: "::1".to_owned(),
                    port: 53,
                },
                r#"{"udp":{"host":"::1","port":53}}"#,
            ),
            (
                Target::Unix("/run/x.sock".to_owned()),
                r#"{"unix":"/run/x.sock"}"#,
            ),
            (
                Target::Pipe("docker_engine".to_owned()),
                r#"{"pipe":"docker_engine"}"#,
            ),
            (Target::Sshd, r#"{"sshd":true}"#),
            (
                Target::Accepted {
                    listen: "ab".repeat(16),
                    conn: 3,
                },
                r#"{"accepted":{"listen":"abababababababababababababababab","conn":3}}"#,
            ),
        ];
        for (target, text) in table {
            assert_eq!(serde_json::to_string(&target).unwrap(), text);
            assert_eq!(serde_json::from_str::<Target>(text).unwrap(), target);
        }
        for wrong in [
            r#"{"sshd":false}"#,
            r#""sshd""#,
            "{}",
            r#"{"moon":true}"#,
            r#"{"tcp":{"host":"a","port":70000}}"#,
            r#"{"sshd":true,"service":"notes"}"#,
        ] {
            assert!(serde_json::from_str::<Target>(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn listeners_have_one_form_each() {
        for (at, text) in [
            (ListenAt::Tcp { port: 8080 }, r#"{"tcp":{"port":8080}}"#),
            (ListenAt::Unix("auto".to_owned()), r#"{"unix":"auto"}"#),
            (ListenAt::Agent, r#"{"agent":true}"#),
        ] {
            assert_eq!(serde_json::to_string(&at).unwrap(), text);
            assert_eq!(serde_json::from_str::<ListenAt>(text).unwrap(), at);
        }
    }

    #[test]
    fn an_opening_message_without_its_principal_cannot_be_read() {
        let pipe = r#"{"v":1,"id":"00","epoch":1,"fresh":true,"to":{"sshd":true},"recv":0,"ack":0,"win":4194304,"as":"owner"}"#;
        let listen =
            r#"{"v":1,"listen":"00","epoch":1,"at":{"agent":true},"label":"","as":"owner"}"#;
        let dgram = r#"{"v":1,"assoc":2,"to":{"udp":{"host":"127.0.0.1","port":53}},"as":"owner"}"#;
        let without = |text: &str| text.replace(r#","as":"owner""#, "");
        let read: PipeOpen = serde_json::from_str(pipe).unwrap();
        assert_eq!(read.as_principal, "owner");
        assert_eq!(serde_json::to_string(&read).unwrap(), pipe);
        assert!(serde_json::from_str::<PipeOpen>(&without(pipe)).is_err());
        let read: ListenOpen = serde_json::from_str(listen).unwrap();
        assert_eq!(serde_json::to_string(&read).unwrap(), listen);
        assert!(serde_json::from_str::<ListenOpen>(&without(listen)).is_err());
        let read: DgramOpen = serde_json::from_str(dgram).unwrap();
        assert_eq!(serde_json::to_string(&read).unwrap(), dgram);
        assert!(serde_json::from_str::<DgramOpen>(&without(dgram)).is_err());
    }

    #[test]
    fn only_who_says_so_opens_for_an_ssh_program() {
        let pipe = r#"{"v":1,"id":"00","epoch":1,"to":{"sshd":true},"win":1,"as":"owner"}"#;
        let listen = r#"{"v":1,"listen":"00","epoch":1,"at":{"agent":true},"as":"owner"}"#;
        let with = |text: &str| text.replace(r#""as""#, r#""ssh":true,"as""#);
        for (text, ssh) in [(pipe.to_owned(), false), (with(pipe), true)] {
            let read: PipeOpen = serde_json::from_str(&text).unwrap();
            assert_eq!(read.ssh, ssh, "{text}");
            let back = serde_json::to_string(&read).unwrap();
            assert_eq!(back.contains("ssh\":"), ssh, "{back}");
        }
        for (text, ssh) in [(listen.to_owned(), false), (with(listen), true)] {
            let read: ListenOpen = serde_json::from_str(&text).unwrap();
            assert_eq!(read.ssh, ssh, "{text}");
            let back = serde_json::to_string(&read).unwrap();
            assert_eq!(back.contains("ssh\":"), ssh, "{back}");
        }
    }
}

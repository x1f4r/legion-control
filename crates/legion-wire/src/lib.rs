//! What Legion machines say to each other over the mesh.
//!
//! A connection between two machines carries streams. Each stream is a kind byte and then frames in
//! both directions ([`frame`]); the kinds and the seam they are opened through are in [`dial`].
//! Everything above the network (the node, the near programs, the phone app) speaks through the
//! types here, so this crate has no opinion on how the bytes travel: it opens no socket, reads no
//! file, and builds for phones as well.
//!
//! What a peer sends is data and never believed. Lengths are checked before memory is taken for
//! them, unknown fields in JSON are ignored, and unknown frames end a stream unless their sender
//! marked them as ones that may be skipped.
//!
//! Frames and JSON fields are only ever added. A breaking change gets another ALPN.

#![forbid(unsafe_code)]

use std::future::Future;
use std::pin::Pin;

use legion_proto::{ErrorBody, ErrorCode};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};

pub mod channel;
pub mod code;
pub mod codes;
pub mod control;
pub mod datagram;
pub mod dial;
pub mod fleet_code;
pub mod frame;
pub mod guest_code;
mod hex;
pub mod hold;
pub mod inbox;
pub mod key;
pub mod line;
mod lines;
pub mod local;
mod mem;
pub mod near_pipe;
mod parts;
pub mod peers;
pub mod pipe;
mod progress;
pub mod range;
pub mod secret;
pub mod tape;
#[cfg(feature = "testing")]
pub mod testing;

pub use code::{Code, Ended, ended};
pub use dial::{
    DialError, Dialer, Kind, Opened, PathInfo, PeerDatagrams, PeerFacts, PeerRef, ResetCode, Sent,
    StreamIo, Via,
};
pub use frame::{Frame, FrameReader, FrameWriter, WireError, Zip, tag};
pub use key::{PeerKey, derive, sign, verify};
pub use range::Range;

/// Everything between two machines, and from a phone, but datagrams.
pub const ALPN: &[u8] = b"legion/1";
/// UDP forwards between the same two keys, on a connection of their own.
pub const ALPN_UDP: &[u8] = b"legion-udp/1";
/// The guest door, an endpoint of its own.
pub const ALPN_GUEST: &[u8] = b"legion-guest/1";
/// UDP forwards of a guest.
pub const ALPN_GUEST_UDP: &[u8] = b"legion-guest-udp/1";

/// The UDP port a node listens on unless `mesh.toml` names another.
pub const DEFAULT_PORT: u16 = 41414;
/// The most an OPEN or START may hold: a long command line with its environment fits.
pub const MAX_OPEN: usize = 256 * 1024;
/// The most the claim of a stranger may hold, who has nothing but the line of an invitation.
pub const MAX_JOIN: usize = 4 * 1024;
/// The most any other JSON frame may hold.
pub const MAX_CONTROL: usize = 64 * 1024;
/// The most a frame of data may hold once it is unpacked.
pub const MAX_DATA: usize = 1024 * 1024;
/// The first byte of the one-way control stream each side opens first. It is no [`Kind`].
pub const CONTROL_STREAM: u8 = 0x10;
/// The version written into every opening message.
pub const VERSION: u32 = 1;

/// A future that can be stored and sent between threads, for the traits of this crate.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// The reading half of any byte stream.
pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
/// The writing half of any byte stream.
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// Canonical JSON: keys sorted by their bytes, no whitespace, arrays in their order. The one form
/// that is hashed or signed, so two machines that hold the same value always agree on its bytes.
pub fn canonical(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            out.push(b'{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(Value::from(key.as_str()).to_string().as_bytes());
                out.push(b':');
                if let Some(inner) = map.get(key) {
                    write_canonical(inner, out);
                }
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        plain => out.extend_from_slice(plain.to_string().as_bytes()),
    }
}

/// The canonical form of a result of `tools`, without the two fields that speak of the list and are
/// no part of it, `hash` and `same`. Fields that only a later version knows are in it.
pub fn canonical_tools(result: &Value) -> Vec<u8> {
    let mut result = result.clone();
    if let Value::Object(fields) = &mut result {
        fields.remove("hash");
        fields.remove("same");
    }
    canonical(&result)
}

/// The hash that a list of tools goes by: the first 32 hex digits of BLAKE3 over the bytes of
/// [`canonical_tools`]. Whoever is told one works it out again from the list before he relies on it.
pub fn tools_hash(canonical: &[u8]) -> String {
    hex::encode(&blake3::hash(canonical).as_bytes()[..16])
}

/// Text from a peer without anything that could move a cursor, start an escape sequence or break a
/// line: control characters are left out. For names, titles, labels and reasons before they reach a
/// terminal, a file or a command line.
pub fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// The same for text of several lines: newlines and tabs stay.
pub(crate) fn clean_lines(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// [`clean`] for every text in a JSON value, the names of fields among them.
pub(crate) fn clean_json(value: &mut Value) {
    match value {
        Value::String(text) => *text = clean(text),
        Value::Array(items) => items.iter_mut().for_each(clean_json),
        Value::Object(fields) => {
            for (name, mut value) in std::mem::take(fields) {
                clean_json(&mut value);
                fields.insert(clean(&name), value);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The answer of a part that this version has the seam for and not yet the work behind it.
pub fn not_yet(what: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Unsupported,
        format!("This version of legion cannot {what} yet."),
    )
    .with_hint("Update legion on this machine with `legion meta.update`.")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn canonical_json_ignores_the_order_of_keys_and_nothing_else() {
        let one: Value = serde_json::from_str(
            r#"{ "b": [3, {"z": null, "a": "é\n"}], "a": 1, "B": true, "ä": 1.5 }"#,
        )
        .unwrap();
        let other: Value =
            serde_json::from_str(r#"{"ä":1.5,"B":true,"a":1,"b":[3,{"a":"é\n","z":null}]}"#)
                .unwrap();
        let golden = r#"{"B":true,"a":1,"b":[3,{"a":"é\n","z":null}],"ä":1.5}"#;
        assert_eq!(String::from_utf8(canonical(&one)).unwrap(), golden);
        assert_eq!(canonical(&one), canonical(&other));
        assert_ne!(canonical(&json!([1, 2])), canonical(&json!([2, 1])));
        // The hash a tool list is known by must not change between versions of legion.
        assert_eq!(
            &blake3::hash(&canonical(&one)).to_hex()[..32],
            "3a396a4a5a89118c2bfb89e33053babf"
        );
    }

    #[test]
    fn the_hash_of_a_list_of_tools_covers_all_but_what_is_said_about_the_list() {
        let list = json!({"tools": [{"name": "fs.read"}], "later": 1});
        let hash = |result: &Value| tools_hash(&canonical_tools(result));
        // Machines of different versions compare it, so it must never change for the same list.
        assert_eq!(hash(&list), "c268a220ed3b45413ffd118efde19476");
        let mut told = list.clone();
        told["hash"] = json!("anything");
        told["same"] = json!(false);
        assert_eq!(hash(&told), hash(&list));
        for (field, value) in [("later", json!(2)), ("tools", json!([])), ("new", json!(1))] {
            let mut other = list.clone();
            other[field] = value;
            assert_ne!(hash(&other), hash(&list), "{field}");
        }
        // Inside the list the two are names like any other.
        let inner = json!({"tools": [{"name": "fs.read", "hash": "x"}], "later": 1});
        assert_ne!(hash(&inner), hash(&list));
    }

    #[test]
    fn clean_text_has_no_control_characters() {
        assert_eq!(clean("to\u{1b}[31mwer\r\n\u{9b}x\u{7f}"), "to[31mwerx");
        assert_eq!(clean("Büro 1"), "Büro 1");
    }
}

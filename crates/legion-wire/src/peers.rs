//! Lists of keys: the id of a paired device, and the list a relay host gets.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::PeerKey;

/// The type of key whose 32 bytes are the id themselves.
const ED25519: &str = "ssh-ed25519";

/// The id of a paired device, from the OpenSSH line of its public key: the key itself if it is an
/// Ed25519 one, and otherwise the BLAKE3 hash of what the line holds in base64. So machines and
/// devices are named alike. `None` if the line holds no key.
pub fn device_id(public_key: &str) -> Option<PeerKey> {
    let mut words = public_key.split_whitespace();
    let (kind, blob) = (words.next()?, words.next()?);
    let blob = STANDARD.decode(blob).ok()?;
    let mut rest = &blob[..];
    // The key names its own type once more, and that has to be the same one.
    if string(&mut rest)? != kind.as_bytes() || rest.is_empty() {
        return None;
    }
    if kind == ED25519 {
        let key = string(&mut rest)?.try_into().ok()?;
        return rest.is_empty().then_some(PeerKey(key));
    }
    Some(PeerKey(*blake3::hash(&blob).as_bytes()))
}

/// Takes a text with its length in front (RFC 4251).
fn string<'a>(from: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = from.split_first_chunk::<4>()?;
    let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
    let (text, rest) = rest.split_at_checked(length)?;
    *from = rest;
    Some(text)
}

/// A machine as a relay host knows it: by its keys, with no name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayPeer {
    /// Its key.
    pub key: PeerKey,
    /// The key of its guest door, if it may have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub door: Option<PeerKey>,
    /// Whether the relay takes join tokens that this machine made.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub issue: bool,
}

/// A key and a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUntil {
    /// The key.
    pub key: PeerKey,
    /// Until when, in unix seconds.
    pub until: u64,
}

/// What a machine without any right, such as a relay host, gets in place of the list of machines,
/// and answers with only `removed`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayList {
    /// The version of this message.
    pub version: u32,
    /// Everybody it lets through.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<RelayPeer>,
    /// Keys that must never get through again.
    #[serde(default)]
    pub removed: Vec<PeerKey>,
    /// Guests of the sender, who get through until their time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guests: Vec<KeyUntil>,
    /// Guests of the sender whose access has ended, for as long as a token of theirs could live.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub void: Vec<KeyUntil>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(kind: &str, parts: &[&[u8]]) -> String {
        let mut blob = Vec::new();
        for part in [kind.as_bytes()].iter().chain(parts) {
            blob.extend_from_slice(&u32::try_from(part.len()).unwrap().to_be_bytes());
            blob.extend_from_slice(part);
        }
        format!("{kind} {} me@phone", STANDARD.encode(blob))
    }

    #[test]
    fn an_ed25519_line_gives_its_key() {
        let key = PeerKey::from_seed(&[9; 32]);
        let text = line(ED25519, &[&key.0]);
        assert_eq!(device_id(&text), Some(key));
        // Without a comment, and with more room between the words.
        let words: Vec<&str> = text.split(' ').take(2).collect();
        assert_eq!(device_id(&words.join("  \t")), Some(key));
    }

    #[test]
    fn another_key_gives_a_hash_that_stays_the_same() {
        let text = line("ssh-rsa", &[&[1, 0, 1], &[0xC3; 257]]);
        let id = device_id(&text).unwrap();
        assert_eq!(
            id.to_string(),
            "ae80d990025749529b01763ec85263d502f65b1d7acd380cbe57c1deaa82ea6f"
        );
        assert_eq!(device_id(text.strip_suffix(" me@phone").unwrap()), Some(id));
        assert_ne!(
            device_id(&line("ssh-rsa", &[&[1, 0, 1], &[0xC4; 257]])),
            Some(id)
        );
    }

    #[test]
    fn what_is_no_key_has_no_id() {
        let key = PeerKey::from_seed(&[9; 32]);
        let good = line(ED25519, &[&key.0]);
        let blob = good.split(' ').nth(1).unwrap();
        for wrong in [
            String::new(),
            ED25519.to_owned(),
            format!("{ED25519} not-base64!"),
            format!("ssh-rsa {blob}"),
            line(ED25519, &[&key.0[..31]]),
            line(ED25519, &[&key.0, b"more"]),
            line("ssh-rsa", &[]),
            format!("{ED25519} {}", STANDARD.encode([0xFF; 8])),
        ] {
            assert_eq!(device_id(&wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_relay_list_says_only_what_there_is() {
        let key = PeerKey::from_seed(&[9; 32]);
        let list = RelayList {
            version: 1,
            peers: vec![RelayPeer {
                key,
                door: None,
                issue: false,
            }],
            ..RelayList::default()
        };
        let text = serde_json::to_string(&list).unwrap();
        assert_eq!(
            text,
            format!(r#"{{"version":1,"peers":[{{"key":"{key}"}}],"removed":[]}}"#)
        );
        assert_eq!(serde_json::from_str::<RelayList>(&text).unwrap(), list);
    }
}

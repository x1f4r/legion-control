//! Keys of machines and devices, and what is signed or derived with them.

use std::fmt;
use std::str::FromStr;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::json;
use zeroize::Zeroizing;

use crate::{canonical, hex};

/// The label under which a machine proves that a key is its own; see [`identity_sign`].
const IDENTITY: &str = "legion identity v1";

/// The public half of an Ed25519 key. It names a machine on the mesh, or a paired device.
///
/// Written as 64 lower case hex digits everywhere: in JSON, in TOML and on a command line.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerKey(pub [u8; 32]);

impl PeerKey {
    /// The first ten digits, for logs and lists that people read. Never enough to decide by.
    pub fn short(&self) -> String {
        hex::encode(&self.0[..5])
    }

    /// The public key that belongs to this secret one.
    pub fn from_seed(seed: &[u8; 32]) -> PeerKey {
        PeerKey(SigningKey::from_bytes(seed).verifying_key().to_bytes())
    }
}

impl fmt::Display for PeerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(&self.0))
    }
}

impl fmt::Debug for PeerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerKey({})", self.short())
    }
}

impl FromStr for PeerKey {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        hex::decode(text)
            .map(PeerKey)
            .ok_or_else(|| "A key is 64 lower case hex digits.".to_owned())
    }
}

impl Serialize for PeerKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PeerKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// A secret that follows from a machine's own one, for one purpose named by `context`. Nothing more
/// has to be stored, and no purpose can learn the secret of another.
pub fn derive(context: &str, secret: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key(context, secret)
}

/// What is really signed: the label, a zero byte, the message. So a signature made for one purpose
/// never serves another.
fn labelled(label: &str, message: &[u8]) -> Vec<u8> {
    let mut whole = Vec::with_capacity(label.len() + 1 + message.len());
    whole.extend_from_slice(label.as_bytes());
    whole.push(0);
    whole.extend_from_slice(message);
    whole
}

/// Signs `message` for the purpose named by `label`.
pub fn sign(seed: &[u8; 32], label: &str, message: &[u8]) -> [u8; 64] {
    SigningKey::from_bytes(seed)
        .sign(&labelled(label, message))
        .to_bytes()
}

/// Whether `signature` is one of `key` over `message` for the purpose named by `label`.
///
/// Strict: a weak key, with which a signature could fit many messages, is refused.
pub fn verify(key: &PeerKey, label: &str, message: &[u8], signature: &[u8; 64]) -> bool {
    VerifyingKey::from_bytes(&key.0).is_ok_and(|known| {
        known
            .verify_strict(&labelled(label, message), &Signature::from_bytes(signature))
            .is_ok()
    })
}

fn identity_message(key: &PeerKey, nonce: &str, door: &PeerKey) -> Vec<u8> {
    canonical(&json!({"door": door, "key": key, "nonce": nonce}))
}

/// Proves to somebody who chose `nonce` that the key of `seed` is ours, and which guest door key
/// belongs to it: the signature as 128 hex digits. Without it a machine that is asked for its key
/// over ssh could name the one of another machine.
pub fn identity_sign(seed: &[u8; 32], nonce: &str, door: &PeerKey) -> String {
    let message = identity_message(&PeerKey::from_seed(seed), nonce, door);
    hex::encode(&sign(seed, IDENTITY, &message))
}

/// Whether `sig` is the proof of [`identity_sign`] for this key, nonce and door.
pub fn identity_ok(key: &PeerKey, nonce: &str, door: &PeerKey, sig: &str) -> bool {
    hex::decode(sig).is_some_and(|signature| {
        verify(
            key,
            IDENTITY,
            &identity_message(key, nonce, door),
            &signature,
        )
    })
}

/// A new secret key from the system's randomness.
pub fn new_seed() -> Result<Zeroizing<[u8; 32]>, getrandom::Error> {
    let mut seed = Zeroizing::new([0; 32]);
    getrandom::fill(seed.as_mut_slice())?;
    Ok(seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: [u8; 32] = [7; 32];

    #[test]
    fn a_key_has_one_spelling() {
        let key = PeerKey::from_seed(&SEED);
        let text = key.to_string();
        assert_eq!(text.len(), 64);
        assert_eq!(text.parse::<PeerKey>().unwrap(), key);
        assert_eq!(key.short(), text[..10]);
        assert_eq!(serde_json::to_string(&key).unwrap(), format!("{text:?}"));
        assert_eq!(
            serde_json::from_str::<PeerKey>(&format!("{text:?}")).unwrap(),
            key
        );
        for wrong in [
            text.to_uppercase(),
            text[1..].to_owned(),
            format!("{text}0"),
            format!(" {}", &text[1..]),
            text.replace(&text[..1], "g"),
        ] {
            assert!(wrong.parse::<PeerKey>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_signature_under_one_label_fails_under_every_other() {
        let labels = [
            "legion peer grant v1",
            "legion peer removed v1",
            "legion relay entry v1",
            "legion relay token v1",
            "legion identity v1",
            "legion-claim-1",
        ];
        let key = PeerKey::from_seed(&SEED);
        for made_for in labels {
            let signature = sign(&SEED, made_for, b"message");
            for asked_for in labels {
                assert_eq!(
                    verify(&key, asked_for, b"message", &signature),
                    made_for == asked_for
                );
            }
            assert!(!verify(&key, made_for, b"messagf", &signature));
            assert!(!verify(
                &PeerKey::from_seed(&[8; 32]),
                made_for,
                b"message",
                &signature
            ));
        }
        // The zero byte keeps label and message apart.
        let signature = sign(&SEED, "ab", b"c");
        assert!(!verify(&key, "a", b"bc", &signature));
    }

    #[test]
    fn a_weak_key_proves_nothing() {
        // The neutral element: without the strict check, one signature would fit every message.
        let mut weak = [0; 32];
        weak[0] = 1;
        let mut signature = [0; 64];
        signature[0] = 1;
        assert!(!verify(&PeerKey(weak), "label", b"anything", &signature));
    }

    #[test]
    fn an_identity_holds_for_its_key_its_nonce_and_its_door() {
        let key = PeerKey::from_seed(&SEED);
        let door = PeerKey::from_seed(&derive("legion guest door v1", &SEED));
        let other = PeerKey::from_seed(&[9; 32]);
        let nonce = "00112233445566778899aabbccddeeff";
        let sig = identity_sign(&SEED, nonce, &door);
        assert_eq!(sig.len(), 128);
        assert!(identity_ok(&key, nonce, &door, &sig));
        assert!(!identity_ok(&other, nonce, &door, &sig));
        assert!(!identity_ok(&key, nonce, &other, &sig));
        assert!(!identity_ok(
            &key,
            "00112233445566778899aabbccddeefe",
            &door,
            &sig
        ));
        assert!(!identity_ok(&key, nonce, &door, &sig[..126]));
        assert!(!identity_ok(&key, nonce, &door, ""));
    }

    #[test]
    fn derived_secrets_differ_by_purpose() {
        assert_ne!(derive("one", &SEED), derive("two", &SEED));
        assert_ne!(derive("one", &SEED), SEED);
        assert_ne!(*new_seed().unwrap(), *new_seed().unwrap());
    }
}

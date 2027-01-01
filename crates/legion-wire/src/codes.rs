//! The line with which a new machine joins the fleet, and the proof that it was read.
//!
//! The line holds a secret of 16 bytes. The joiner shows that it knows it without sending it, bound
//! to this one connection and to its own key, so that nobody in between can use the proof.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{PeerKey, VERSION, hex, line};

const PREFIX: &str = "legion-join-1.";

/// A relay that the joiner goes through.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinRelay {
    /// Its URL.
    pub url: String,
    /// The token that lets one unknown key in, for as long as the invite is open.
    pub rt: String,
}

/// An invite for one new machine.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinCode {
    /// The version of the line.
    pub v: u32,
    /// The key of the machine that invites.
    pub by: PeerKey,
    #[serde(rename = "s")]
    secret: String,
    /// Until when it is good, in unix seconds.
    pub exp: u64,
    /// The relays at which the inviting machine can be found, its own first.
    #[serde(default)]
    pub relays: Vec<JoinRelay>,
    /// Where it may be reached directly.
    #[serde(default)]
    pub addrs: Vec<String>,
    /// The name the new machine gets.
    pub name: String,
}

impl fmt::Debug for JoinCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinCode")
            .field("by", &self.by)
            .field("name", &self.name)
            .field("exp", &self.exp)
            .finish_non_exhaustive()
    }
}

impl JoinCode {
    /// An invite by `by` with this secret.
    pub fn new(
        by: PeerKey,
        secret: &[u8; 16],
        exp: u64,
        relays: Vec<JoinRelay>,
        addrs: Vec<String>,
        name: String,
    ) -> JoinCode {
        JoinCode {
            v: VERSION,
            by,
            secret: hex::encode(secret),
            exp,
            relays,
            addrs,
            name,
        }
    }

    /// The line to paste on the new machine.
    pub fn to_line(&self) -> String {
        line::write(PREFIX, self)
    }

    /// Reads a pasted line. Whether it has expired is for the one who knows the time.
    pub fn parse(text: &str) -> Option<JoinCode> {
        line::read::<JoinCode>(PREFIX, text)
            .filter(|code| code.v == VERSION && code.secret().is_some())
    }

    /// The secret.
    pub fn secret(&self) -> Option<[u8; 16]> {
        hex::decode(&self.secret)
    }
}

/// What the inviting machine keeps in place of the secret, as 64 hex digits.
pub fn secret_hash(secret: &[u8; 16]) -> String {
    blake3::hash(secret).to_hex().to_string()
}

/// How the joiner names the invite without giving the secret away: the first 16 digits of
/// [`secret_hash`].
pub fn invite_id(secret: &[u8; 16]) -> String {
    let mut hash = secret_hash(secret);
    hash.truncate(16);
    hash
}

/// The proof that `key` has the line, for the connection that `binding` belongs to.
pub fn join_proof(secret: &[u8; 16], binding: &[u8; 32], key: &PeerKey) -> [u8; 32] {
    proof(secret, binding, key).into()
}

/// Whether `given` is the proof of [`join_proof`]. Takes the same time for any wrong one.
pub fn proof_ok(secret: &[u8; 16], binding: &[u8; 32], key: &PeerKey, given: &[u8; 32]) -> bool {
    proof(secret, binding, key) == *given
}

fn proof(secret: &[u8; 16], binding: &[u8; 32], key: &PeerKey) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new_keyed(&blake3::derive_key("legion join v1", secret));
    hasher.update(binding);
    hasher.update(&key.0);
    // Two hashes, and a hash and bytes, are compared in constant time.
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::contains_secret;

    fn code() -> JoinCode {
        JoinCode::new(
            PeerKey::from_seed(&[1; 32]),
            &[0xAB; 16],
            1_800_000_000,
            vec![JoinRelay {
                url: "https://relay.example".to_owned(),
                rt: "lr1.token".to_owned(),
            }],
            vec!["192.0.2.10:41414".to_owned()],
            "laptop".to_owned(),
        )
    }

    #[test]
    fn a_line_survives_being_pasted() {
        let code = code();
        let line = code.to_line();
        assert!(line.starts_with("legion-join-1."));
        assert!(contains_secret(line.as_bytes()));
        assert_eq!(JoinCode::parse(&line), Some(code.clone()));
        let (front, back) = line.split_at(40);
        assert_eq!(
            JoinCode::parse(&format!(" {front}\r\n{back}\n")),
            Some(code.clone())
        );
        assert_eq!(code.secret(), Some([0xAB; 16]));
        assert!(!format!("{code:?}").contains("abab"));
    }

    #[test]
    fn other_lines_are_refused() {
        let line = code().to_line();
        let newer = JoinCode { v: 2, ..code() }.to_line();
        let short = JoinCode {
            secret: "ab".to_owned(),
            ..code()
        }
        .to_line();
        for wrong in [
            "",
            "legion-join-1.",
            "legion-join-1.!!",
            &line[..line.len() - 5],
            &line.replace("legion-join-1.", "legion-guest-1."),
            &newer,
            &short,
            &format!("legion-join-1.{}", "A".repeat(20_000)),
        ] {
            assert_eq!(JoinCode::parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_proof_belongs_to_one_secret_one_connection_and_one_key() {
        let key = PeerKey::from_seed(&[2; 32]);
        let proof = join_proof(&[3; 16], &[4; 32], &key);
        assert!(proof_ok(&[3; 16], &[4; 32], &key, &proof));
        assert!(!proof_ok(&[5; 16], &[4; 32], &key, &proof));
        assert!(!proof_ok(&[3; 16], &[5; 32], &key, &proof));
        let other = PeerKey::from_seed(&[6; 32]);
        assert!(!proof_ok(&[3; 16], &[4; 32], &other, &proof));
        let mut changed = proof;
        changed[31] ^= 1;
        assert!(!proof_ok(&[3; 16], &[4; 32], &key, &changed));
    }

    #[test]
    fn an_invite_is_named_by_its_hash() {
        assert_eq!(invite_id(&[3; 16]), secret_hash(&[3; 16])[..16]);
        assert_ne!(invite_id(&[3; 16]), invite_id(&[4; 16]));
    }
}

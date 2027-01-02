//! The line with which a new machine asks to come in, and what whoever holds a line says first.
//!
//! The line lets nobody in. It holds the seed of a temporary key, and a connection with that key may
//! open one stream, in which its holder asks with his own key. A person then decides.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::{PeerKey, VERSION, hex, line, sign, verify};

const PREFIX: &str = "legion-join-1.";
/// The label of the signature in a [`Claim`], and of the secret of the connection it is bound to.
const CLAIM: &str = "legion-claim-1";

/// The seed of a temporary key, written in hex. Wiped when it is dropped.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Seed(Zeroizing<[u8; 32]>);

impl Seed {
    pub(crate) fn new(seed: &[u8; 32]) -> Seed {
        Seed(Zeroizing::new(*seed))
    }

    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Serialize for Seed {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&Zeroizing::new(hex::encode(self.0.as_slice())))
    }
}

impl<'de> Deserialize<'de> for Seed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Zeroizing::new(String::deserialize(deserializer)?);
        hex::decode(&text)
            .map(|seed| Seed(Zeroizing::new(seed)))
            .ok_or_else(|| de::Error::custom("a seed is 64 lower case hex digits"))
    }
}

/// An invitation to ask. Several machines may use one while it is open.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinCode {
    /// The version of the line.
    pub v: u32,
    /// The fleet key. Whoever joins trusts this one and no other.
    pub fleet: PeerKey,
    /// The key of the machine that invites.
    pub by: PeerKey,
    seed: Seed,
    /// Until when it is good, in unix seconds.
    pub exp: u64,
    /// The relays at which the inviting machine can be found, its own first.
    #[serde(default)]
    pub relays: Vec<String>,
    /// Where it may be reached directly.
    #[serde(default)]
    pub addrs: Vec<String>,
}

impl fmt::Debug for JoinCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinCode")
            .field("fleet", &self.fleet)
            .field("by", &self.by)
            .field("exp", &self.exp)
            .finish_non_exhaustive()
    }
}

impl JoinCode {
    /// An invitation by the machine `by`, with the temporary key of `seed`.
    pub fn new(
        fleet: PeerKey,
        by: PeerKey,
        seed: &[u8; 32],
        exp: u64,
        relays: Vec<String>,
        addrs: Vec<String>,
    ) -> JoinCode {
        JoinCode {
            v: VERSION,
            fleet,
            by,
            seed: Seed::new(seed),
            exp,
            relays,
            addrs,
        }
    }

    /// The line to paste on the new machine.
    pub fn to_line(&self) -> String {
        line::write(PREFIX, self)
    }

    /// Reads a pasted line. Whether it has expired is for the one who knows the time.
    pub fn parse(text: &str) -> Option<JoinCode> {
        line::read::<JoinCode>(PREFIX, text).filter(|code| code.v == VERSION)
    }

    /// The seed of the temporary key.
    pub fn seed(&self) -> &[u8; 32] {
        self.seed.bytes()
    }
}

/// What the new machine says of itself. The name is used only if the invitation has none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimMachine {
    /// Its name.
    pub name: String,
    /// Which of its systems this is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The key of its guest door.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub door: Option<PeerKey>,
    /// Where it can be reached.
    #[serde(default)]
    pub addrs: Vec<String>,
}

/// The first message of whoever holds a line: the OPEN of a stream of the kind
/// [`Claim`](crate::Kind::Claim). A machine sends `machine`, a phone `enrol`, a guest neither.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    /// The version of this message.
    pub v: u32,
    /// The own key of whoever asks.
    pub key: PeerKey,
    /// The signature of that key, see [`claim_sign`], in hex.
    pub sig: String,
    /// What a machine says of itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<ClaimMachine>,
    /// What a phone sends to `legion gate --enrol`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrol: Option<Value>,
}

impl Claim {
    /// The claim of the key of `seed` on the connection that `binding` belongs to, as of a guest.
    /// Machines and phones add what they are.
    pub fn new(seed: &[u8; 32], binding: &[u8; 32]) -> Claim {
        Claim {
            v: VERSION,
            key: PeerKey::from_seed(seed),
            sig: hex::encode(&claim_sign(seed, binding)),
            machine: None,
            enrol: None,
        }
    }

    /// Whether whoever sent it has the key that stands in it.
    pub fn holds(&self, binding: &[u8; 32]) -> bool {
        claim_ok(&self.key, binding, &self.sig)
    }
}

fn message(binding: &[u8; 32], key: &PeerKey) -> [u8; 64] {
    let mut message = [0; 64];
    message[..32].copy_from_slice(binding);
    message[32..].copy_from_slice(&key.0);
    message
}

/// Says with one's own key, whose seed this is, that it is the one that asks on the connection that
/// `binding` belongs to. So nobody can ask with the key of another, or with a claim he has seen.
pub fn claim_sign(seed: &[u8; 32], binding: &[u8; 32]) -> [u8; 64] {
    sign(seed, CLAIM, &message(binding, &PeerKey::from_seed(seed)))
}

/// Whether the holder of `key` said so.
pub fn claim_ok(key: &PeerKey, binding: &[u8; 32], sig: &str) -> bool {
    hex::decode(sig).is_some_and(|sig| verify(key, CLAIM, &message(binding, key), &sig))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::secret::contains_secret;

    fn code() -> JoinCode {
        JoinCode::new(
            PeerKey::from_seed(&[1; 32]),
            PeerKey::from_seed(&[2; 32]),
            &[0xAB; 32],
            1_800_000_000,
            vec!["https://relay.example".to_owned()],
            vec!["192.0.2.10:41414".to_owned()],
        )
    }

    #[test]
    fn a_line_survives_being_pasted_and_hides_its_seed() {
        let code = code();
        let line = code.to_line();
        assert!(line.starts_with("legion-join-1."));
        assert!(contains_secret(line.as_bytes()));
        assert_eq!(JoinCode::parse(&line), Some(code.clone()));
        let (front, back) = line.split_at(40);
        assert_eq!(
            JoinCode::parse(&format!(" {front}\r\n  {back}\n")),
            Some(code.clone())
        );
        assert_eq!(*code.seed(), [0xAB; 32]);
        assert!(!format!("{code:?}").contains("abab"));
    }

    #[test]
    fn other_lines_are_refused() {
        let line = code().to_line();
        let with = |name: &str, value: Value| {
            let mut json = serde_json::to_value(code()).unwrap();
            json[name] = value;
            line::write(PREFIX, &json)
        };
        assert_eq!(JoinCode::parse(&with("more", json!(1))), Some(code()));
        for wrong in [
            "",
            "legion-join-1.",
            "legion-join-1.!!",
            &line[..line.len() - 5],
            &line.replace("legion-join-1.", "legion-guest-1."),
            &with("v", json!(2)),
            &with("seed", json!("ab")),
            &with("seed", json!("AB".repeat(32))),
            &with("seed", json!(null)),
            &with("fleet", json!("tower")),
            &with("exp", json!(-1)),
            &format!("legion-join-1.{}", "A".repeat(20_000)),
        ] {
            assert_eq!(JoinCode::parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_claim_belongs_to_one_key_and_one_connection() {
        let (seed, binding) = ([7; 32], [4; 32]);
        let claim = Claim::new(&seed, &binding);
        assert_eq!(claim.key, PeerKey::from_seed(&seed));
        assert!(claim.holds(&binding));
        assert!(!claim.holds(&[5; 32]), "another connection");

        let other = PeerKey::from_seed(&[8; 32]);
        let of_other = Claim {
            sig: Claim::new(&[8; 32], &binding).sig,
            ..claim.clone()
        };
        assert!(!of_other.holds(&binding), "signed by another key");
        let for_other = Claim {
            key: other,
            ..claim.clone()
        };
        assert!(!for_other.holds(&binding), "the key of somebody else");

        // The same words signed for something else.
        let words = message(&binding, &claim.key);
        for (label, passes) in [(CLAIM, true), ("legion fleet list v1", false), ("", false)] {
            let sig = hex::encode(&sign(&seed, label, &words));
            assert_eq!(claim_ok(&claim.key, &binding, &sig), passes, "{label}");
        }
        for wrong in ["", "00", &claim.sig[1..], &claim.sig.to_uppercase()] {
            assert!(!claim_ok(&claim.key, &binding, wrong), "{wrong}");
        }
    }

    #[test]
    fn a_claim_says_what_it_comes_from() {
        let guest = Claim::new(&[7; 32], &[4; 32]);
        let form = json!({"v": 1, "key": guest.key, "sig": guest.sig});
        assert_eq!(serde_json::to_value(&guest).unwrap(), form);
        let machine = Claim {
            machine: Some(ClaimMachine {
                name: "laptop".to_owned(),
                system: Some("linux".to_owned()),
                door: Some(PeerKey::from_seed(&[9; 32])),
                addrs: vec!["192.0.2.11:41414".to_owned()],
            }),
            ..guest.clone()
        };
        let phone = Claim {
            enrol: Some(json!({"name": "phone"})),
            ..guest.clone()
        };
        for claim in [guest, machine, phone] {
            let text = serde_json::to_string(&claim).unwrap();
            assert!(text.len() < crate::MAX_JOIN);
            let read: Claim = serde_json::from_str(&text).unwrap();
            assert_eq!(read, claim);
            assert!(read.holds(&[4; 32]));
        }
    }
}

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

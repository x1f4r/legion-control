//! The line with which a guest comes in, and how he puts his own key in the place of the one in it.

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{PeerKey, VERSION, hex, line, sign, verify};

const PREFIX: &str = "legion-guest-1.";
/// The label of the signature that hands an invitation over to a guest's own key.
const CLAIM: &str = "legion-claim-1";

/// An invitation for one guest to one service or one terminal. It never names the machine itself,
/// only its guest door.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestCode {
    /// The version of the line.
    pub v: u32,
    /// The key of the guest door.
    pub to: PeerKey,
    /// The one relay at which it is found.
    pub relay: String,
    seed: String,
    /// The token with which the key of the seed gets through the relay.
    pub rt: String,
    /// What the guest is shown, such as the name of the service.
    pub label: String,
    /// Until when the access lasts, in unix seconds.
    pub until: u64,
}

impl fmt::Debug for GuestCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuestCode")
            .field("to", &self.to)
            .field("label", &self.label)
            .field("until", &self.until)
            .finish_non_exhaustive()
    }
}

impl GuestCode {
    /// An invitation whose key is the one of `seed`.
    pub fn new(
        to: PeerKey,
        relay: String,
        seed: &[u8; 32],
        rt: String,
        label: String,
        until: u64,
    ) -> GuestCode {
        GuestCode {
            v: VERSION,
            to,
            relay,
            seed: hex::encode(seed),
            rt,
            label,
            until,
        }
    }

    /// The line to send to the guest.
    pub fn to_line(&self) -> String {
        line::write(PREFIX, self)
    }

    /// Reads a pasted line. Whether it has expired is for the one who knows the time.
    pub fn parse(text: &str) -> Option<GuestCode> {
        line::read::<GuestCode>(PREFIX, text)
            .filter(|code| code.v == VERSION && code.seed().is_some())
    }

    /// The secret key that was made for this invitation.
    pub fn seed(&self) -> Option<Zeroizing<[u8; 32]>> {
        hex::decode(&self.seed).map(Zeroizing::new)
    }
}

fn message(binding: &[u8; 32], key: &PeerKey) -> [u8; 64] {
    let mut message = [0; 64];
    message[..32].copy_from_slice(binding);
    message[32..].copy_from_slice(&key.0);
    message
}

/// Says with the key of the invitation that the access belongs to `key` from now on, on the
/// connection that `binding` belongs to.
pub fn claim_sign(seed: &[u8; 32], binding: &[u8; 32], key: &PeerKey) -> [u8; 64] {
    sign(seed, CLAIM, &message(binding, key))
}

/// Whether the holder of `invited` said so.
pub fn claim_ok(
    invited: &PeerKey,
    binding: &[u8; 32],
    key: &PeerKey,
    signature: &[u8; 64],
) -> bool {
    verify(invited, CLAIM, &message(binding, key), signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::contains_secret;

    fn code() -> GuestCode {
        GuestCode::new(
            PeerKey::from_seed(&[1; 32]),
            "https://relay.example".to_owned(),
            &[0xCD; 32],
            "lr1.token".to_owned(),
            "notes".to_owned(),
            1_800_000_000,
        )
    }

    #[test]
    fn a_line_survives_being_pasted_and_hides_its_seed() {
        let code = code();
        let line = code.to_line();
        assert!(line.starts_with("legion-guest-1.") && contains_secret(line.as_bytes()));
        assert_eq!(GuestCode::parse(&line), Some(code.clone()));
        assert_eq!(*code.seed().unwrap(), [0xCD; 32]);
        assert!(!format!("{code:?}").contains("cdcd"));
        assert_eq!(
            GuestCode::parse(&GuestCode { v: 2, ..code }.to_line()),
            None
        );
        assert_eq!(GuestCode::parse(&line[..line.len() - 4]), None);
    }

    #[test]
    fn a_claim_belongs_to_one_invitation_one_connection_and_one_key() {
        let seed = [1; 32];
        let (invited, own) = (PeerKey::from_seed(&seed), PeerKey::from_seed(&[2; 32]));
        let signature = claim_sign(&seed, &[3; 32], &own);
        assert!(claim_ok(&invited, &[3; 32], &own, &signature));
        assert!(!claim_ok(&own, &[3; 32], &own, &signature));
        assert!(!claim_ok(&invited, &[4; 32], &own, &signature));
        assert!(!claim_ok(&invited, &[3; 32], &invited, &signature));
    }
}

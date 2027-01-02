//! The line with which a guest comes in. He then puts his own key in the place of the one in it, with
//! a [`Claim`](crate::codes::Claim).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::codes::Seed;
use crate::{PeerKey, VERSION, line};

const PREFIX: &str = "legion-guest-1.";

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
    seed: Seed,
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
    /// An invitation whose temporary key is the one of `seed`.
    pub fn new(
        to: PeerKey,
        relay: String,
        seed: &[u8; 32],
        label: String,
        until: u64,
    ) -> GuestCode {
        GuestCode {
            v: VERSION,
            to,
            relay,
            seed: Seed::new(seed),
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
        line::read::<GuestCode>(PREFIX, text).filter(|code| code.v == VERSION)
    }

    /// The seed of the temporary key that was made for this invitation.
    pub fn seed(&self) -> &[u8; 32] {
        self.seed.bytes()
    }
}

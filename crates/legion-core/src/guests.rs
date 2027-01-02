//! `guests.toml`: who was invited to one service or one terminal of this machine.
//!
//! Only the seam: this version neither reads nor writes the file, and no guest is let in.

use jiff::Timestamp;
use legion_proto::ErrorBody;
use legion_wire::hold::Mode;
use legion_wire::peers::KeyUntil;
use legion_wire::{PeerKey, not_yet};

use crate::config::ConfigStore;
use crate::pinned::Pinned;
use crate::reach::Reach;

/// One guest and his one right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guest {
    /// His name here.
    pub name: String,
    /// His own key, once he has used the invitation.
    pub key: Option<PeerKey>,
    /// The public key of the invitation.
    pub seed_key: PeerKey,
    /// Until when the invitation can be used.
    pub invite_until: Timestamp,
    /// What he may reach.
    pub right: GuestRight,
    /// The one relay he comes through.
    pub relay: String,
    /// When his access ends.
    pub until: Timestamp,
    /// The machines or devices the invitation was asked from, none for this machine itself.
    pub by: Vec<PeerKey>,
}

/// What a guest may reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestRight {
    /// A service of this machine, by its name.
    Service(String),
    /// A terminal.
    Term {
        /// Its id.
        id: String,
        /// Whether he only watches. What was there before the invitation he never sees.
        mode: Mode,
    },
}

impl Guest {
    /// The principal his actions are recorded as. Policies know none that begins like this.
    pub fn principal(&self) -> String {
        format!("guest:{}", self.name)
    }

    #[cfg(test)]
    pub(crate) fn test() -> Guest {
        Guest {
            name: "anna".to_owned(),
            key: None,
            seed_key: PeerKey([0; 32]),
            invite_until: Timestamp::UNIX_EPOCH,
            right: GuestRight::Service("notes".to_owned()),
            relay: "https://relay.example".to_owned(),
            until: Timestamp::UNIX_EPOCH,
            by: Vec::new(),
        }
    }
}

/// Everybody in the file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Guests {
    guests: Vec<Guest>,
}

impl Guests {
    /// Reads the file.
    pub fn load(store: &ConfigStore) -> Result<Guests, ErrorBody> {
        let _ = store;
        Err(not_yet("invite guests"))
    }

    /// Changes the file under its lock, from what is on disk then.
    pub fn edit<T>(
        store: &ConfigStore,
        change: impl FnOnce(&mut Guests) -> Result<T, ErrorBody>,
    ) -> Result<T, ErrorBody> {
        let _ = (store, change);
        Err(not_yet("invite guests"))
    }

    /// Everybody, whether his time has passed or not.
    pub fn all(&self) -> &[Guest] {
        &self.guests
    }

    /// The guest who comes with this key of his own, if his access lasts.
    pub fn by_key(&self, key: &PeerKey, now: Timestamp) -> Option<Guest> {
        let _ = (key, now);
        None
    }

    /// The guest whose invitation has this key, if it can still be used.
    pub fn by_seed(&self, key: &PeerKey, now: Timestamp) -> Option<Guest> {
        let _ = (key, now);
        None
    }

    /// Whether anybody may come now, so that the door has to be open.
    pub fn live(&self, now: Timestamp) -> bool {
        let _ = now;
        false
    }

    /// The keys a relay has to let through for this machine, and until when: of every guest whose
    /// access lasts, and of every invitation that can still be used.
    pub fn until(&self, now: Timestamp) -> Vec<KeyUntil> {
        let _ = now;
        Vec::new()
    }

    /// Whether this guest still has the right he came with. It ends with his time, and also when the
    /// service he may reach is gone or leads somewhere else.
    pub fn still(&self, who: &Pinned, reach: &Reach, now: Timestamp) -> bool {
        let _ = (who, reach, now);
        false
    }

    /// The one relay the door is at, if anybody was invited.
    pub fn door_relay(&self) -> Option<String> {
        None
    }
}

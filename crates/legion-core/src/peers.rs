//! The key of this machine, and the book of those that it lets in.

use std::fmt;
use std::sync::Arc;

use legion_proto::ErrorBody;
use legion_wire::peers::{
    Block, Change, FleetList, KeyUntil, Phone, RelayList, Request, SignedList,
};
use legion_wire::{PeerKey, PeerRef, derive, not_yet};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::ctx::Door;
use crate::node::Call;
use crate::paths::Paths;
use crate::pinned::Pinned;

/// What the key of a machine's guest door is derived for.
const DOOR: &str = "legion guest door v1";

/// Where this machine stands in its fleet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// It has no fleet, so nobody is let in.
    NoFleet,
    /// It knows a list that does not name it: it still waits for a signature, or it was removed.
    Outside,
    /// Its key stands in its list.
    Inside,
}

/// What a list that was handed over has changed here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Took {
    /// It is the one in force now. Without this only its removals counted.
    pub new: bool,
    /// Keys that were not in the list before.
    pub added: Vec<PeerKey>,
    /// Keys whose entry is another one now.
    pub changed: Vec<PeerKey>,
    /// Keys that are out now.
    pub removed: Vec<PeerKey>,
    /// Whether there are other relays now.
    pub relays: bool,
}

/// That this machine went over to another fleet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Moved {
    /// The fleet it was in.
    pub from: PeerKey,
    /// When (RFC 3339).
    pub at: String,
    /// The machines and devices that wanted it, none for this machine itself.
    #[serde(default)]
    pub by: Vec<PeerKey>,
    /// How they came.
    pub door: Door,
}

/// Everything this machine knows about trust, from `state/mesh/fleet.json`: the signed list of its
/// fleet, whom it blocks by itself, and what was asked here and waits for a signature. Whoever needs
/// to know what a key may do asks here and reads no list himself, so there is one place that
/// decides it.
///
/// Only the seam: this version keeps no list. There is no fleet, nobody is let in, and every change
/// says that it is not supported yet.
#[derive(Clone)]
pub struct PeerBook {
    changes: Arc<watch::Sender<u64>>,
    #[cfg(any(test, feature = "testing"))]
    memory: Option<Arc<testing::MemoryTrust>>,
}

impl PeerBook {
    /// Reads what there is. It never fails: a file that cannot be read means no fleet, and
    /// [`problems`](PeerBook::problems) says so.
    pub fn open(paths: &Paths) -> PeerBook {
        let _ = paths;
        PeerBook {
            changes: Arc::new(watch::Sender::new(0)),
            #[cfg(any(test, feature = "testing"))]
            memory: None,
        }
    }

    /// A book that takes its answers from memory, for a test that needs no list on disk.
    #[cfg(any(test, feature = "testing"))]
    pub fn in_memory(trust: Arc<testing::MemoryTrust>) -> PeerBook {
        PeerBook {
            changes: Arc::new(watch::Sender::new(0)),
            memory: Some(trust),
        }
    }

    /// Where this machine stands.
    pub fn place(&self) -> Place {
        Place::NoFleet
    }

    /// The key of its fleet.
    pub fn fleet(&self) -> Option<PeerKey> {
        None
    }

    /// The list in force.
    pub fn list(&self) -> Option<Arc<FleetList>> {
        None
    }

    /// The same as it was signed, to be handed on.
    pub fn signed(&self) -> Option<Arc<SignedList>> {
        None
    }

    /// The short name of the list in force, and nothing without one.
    pub fn rev(&self) -> String {
        String::new()
    }

    /// Who the machine or relay with this key is, or `None` if it may not even connect. Asked in the
    /// handshake and for every stream, so it neither reads the disk nor waits.
    pub fn pin(&self, key: &PeerKey) -> Option<Pinned> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(memory) = &self.memory {
            return memory.pin(key);
        }
        let _ = key;
        None
    }

    /// The phone with this key, if the list has one that is not blocked here. What it may do stands
    /// in devices.json.
    pub fn phone(&self, key: &PeerKey) -> Option<Phone> {
        let _ = key;
        None
    }

    /// Whether a machine still has the right it was given when it was pinned.
    pub fn still(&self, who: &Pinned) -> bool {
        self.pin(who.key())
            .is_some_and(|now| now.principal() == who.principal())
    }

    /// The keys of a machine: several if it has several systems and none was named.
    pub fn find(&self, to: &PeerRef) -> Vec<PeerKey> {
        let _ = to;
        Vec::new()
    }

    /// Whether this key may hand us a list although it has no right here: it is blocked, and still
    /// stands in our list.
    pub fn may_offer(&self, key: &PeerKey) -> bool {
        let _ = key;
        false
    }

    /// Takes a list of our fleet, whoever brings it. Its removals count in any case, and the rest if
    /// it is newer than ours.
    pub fn take(&self, list: &SignedList) -> Result<Took, ErrorBody> {
        let _ = list;
        Err(not_yet("take a list of machines"))
    }

    /// Trusts a fleet for the first time, or goes over to another one with `replace`. The caller has
    /// checked that whoever asks may do so; `by` and `door` are written down.
    ///
    /// The removals of the old list end, and so do requests that were answered. Blocks that nobody
    /// signed and open requests stay.
    pub fn adopt(
        &self,
        fleet: &PeerKey,
        list: &SignedList,
        replace: bool,
        by: &[PeerKey],
        door: Door,
    ) -> Result<Took, ErrorBody> {
        let _ = (fleet, list, replace, by, door);
        Err(not_yet("join a fleet"))
    }

    /// The last move to another fleet.
    pub fn moved(&self) -> Option<Moved> {
        None
    }

    /// Lets a key in no longer, at once and on this machine only.
    pub fn block(&self, block: Block) -> Result<(), ErrorBody> {
        let _ = block;
        Err(not_yet("block a key"))
    }

    /// Ends a block that nobody signed.
    pub fn unblock(&self, key: &PeerKey) -> Result<(), ErrorBody> {
        let _ = key;
        Err(not_yet("block a key"))
    }

    /// Every key that is blocked here.
    pub fn blocked(&self) -> Vec<Block> {
        Vec::new()
    }

    /// Writes down what `call` asks for, until a person signs it or throws it away.
    pub fn ask(&self, change: Change, call: &Call) -> Result<Request, ErrorBody> {
        let _ = (change, call);
        Err(not_yet("ask for a change of the fleet"))
    }

    /// The requests that are open.
    pub fn asked(&self) -> Vec<Request> {
        Vec::new()
    }

    /// Whether one of these keys is blocked or was removed as stolen. What such a key has made ends:
    /// guests, grants, forwards, sessions and jobs.
    pub fn stolen(&self, by: &[PeerKey]) -> bool {
        let _ = by;
        false
    }

    /// What a relay gets: the text about the list in force, and the temporary keys of this machine.
    pub fn relay_list(&self, until: Vec<KeyUntil>) -> Option<RelayList> {
        let _ = until;
        None
    }

    /// Reads the file again if it has changed, and says whether anything is different.
    pub fn reload(&self) -> bool {
        false
    }

    /// Changes its number with every change, whoever made it.
    pub fn changed(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// What is wrong, in sentences for `meta.doctor`.
    pub fn problems(&self) -> Vec<String> {
        Vec::new()
    }
}

impl fmt::Debug for PeerBook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerBook")
            .field("place", &self.place())
            .field("rev", &self.rev())
            .finish_non_exhaustive()
    }
}

/// The secret key of this machine on the mesh: 32 bytes, in `state/mesh/key` and never anywhere
/// else. Each installed system has its own.
pub struct MachineKey(Zeroizing<[u8; 32]>);

impl MachineKey {
    /// The key of this machine, or `None` if it has none yet.
    pub fn load(paths: &Paths) -> Result<Option<MachineKey>, ErrorBody> {
        let _ = paths;
        Err(not_yet("keep a mesh key for this machine"))
    }

    /// The key of this machine, made now if it has none yet.
    pub fn load_or_create(paths: &Paths) -> Result<MachineKey, ErrorBody> {
        let _ = paths;
        Err(not_yet("keep a mesh key for this machine"))
    }

    /// The machine key with these secret bytes.
    pub fn from_seed(seed: Zeroizing<[u8; 32]>) -> MachineKey {
        MachineKey(seed)
    }

    /// The secret bytes.
    pub fn seed(&self) -> &Zeroizing<[u8; 32]> {
        &self.0
    }

    /// The public half, by which the other machines know this one.
    pub fn public(&self) -> PeerKey {
        PeerKey::from_seed(&self.0)
    }

    /// The secret key of the guest door. It follows from the machine's own, so there is nothing
    /// more to store, and a guest learns nothing about that one.
    pub fn door(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(derive(DOOR, &self.0))
    }
}

impl fmt::Debug for MachineKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MachineKey({})", self.public().short())
    }
}

/// Answers for tests that need no list on disk.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use std::collections::HashMap;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use legion_wire::PeerKey;

    use crate::pinned::Pinned;
    use crate::policy::Principal;

    /// A list of machines in memory. Empty, it lets nobody in.
    #[derive(Debug, Default)]
    pub struct MemoryTrust(Mutex<HashMap<PeerKey, Pinned>>);

    impl MemoryTrust {
        /// Nobody yet.
        pub fn new() -> MemoryTrust {
            MemoryTrust::default()
        }

        /// Lets a machine in, or gives one that is in another name or principal.
        pub fn set(&self, key: PeerKey, name: &str, principal: Principal) {
            self.peers()
                .insert(key, Pinned::from_machine(key, name, principal));
        }

        /// Takes a machine out again.
        pub fn remove(&self, key: &PeerKey) {
            self.peers().remove(key);
        }

        pub(super) fn pin(&self, key: &PeerKey) -> Option<Pinned> {
            self.peers().get(key).cloned()
        }

        fn peers(&self) -> MutexGuard<'_, HashMap<PeerKey, Pinned>> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::MemoryTrust;
    use super::*;
    use crate::policy::Principal;

    #[test]
    fn a_key_has_the_principal_it_was_given_and_loses_it_again() {
        let trust = Arc::new(MemoryTrust::new());
        let book = PeerBook::in_memory(Arc::clone(&trust));
        let key = PeerKey([1; 32]);
        assert!(book.pin(&key).is_none());

        trust.set(key, "pi", Principal::parse("operator").unwrap());
        let pinned = book.pin(&key).unwrap();
        assert_eq!((pinned.name(), pinned.principal()), ("pi", "operator"));
        assert!(book.still(&pinned));
        assert!(book.pin(&PeerKey([2; 32])).is_none());

        // Another right is as good a reason to end what runs as none.
        trust.set(key, "pi", Principal::parse("observer").unwrap());
        assert!(!book.still(&pinned));
        trust.remove(&key);
        assert!(book.pin(&key).is_none() && !book.still(&pinned));
    }

    #[test]
    fn the_guest_door_has_a_key_of_its_own() {
        let key = MachineKey::from_seed(Zeroizing::new([7; 32]));
        let door = PeerKey::from_seed(&key.door());
        assert_ne!(door, key.public());
        assert_eq!(door, PeerKey::from_seed(&key.door()));
        // Nobody reads the secret from a log.
        assert_eq!(
            format!("{key:?}"),
            format!("MachineKey({})", key.public().short())
        );
    }
}

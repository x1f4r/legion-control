//! The key of this machine, and the seam behind which the list of machines is kept.

use legion_proto::ErrorBody;
use legion_wire::{PeerKey, derive, not_yet};
use zeroize::Zeroizing;

use crate::paths::Paths;
use crate::pinned::Pinned;

/// What the key of a machine's guest door is derived for.
const DOOR: &str = "legion guest door v1";

/// Answers which principal a key from the network has here. Whatever needs to know it asks through
/// this and reads no list itself, so there is one place that decides who may do what.
pub trait PeerTrust: Send + Sync + 'static {
    /// Who the machine with this key is, or `None` if it may not even connect. Asked in the
    /// handshake and for every stream, so it neither reads the disk nor waits.
    fn pin(&self, key: &PeerKey) -> Option<Pinned>;

    /// Whether the machine still has the right it was given when it was pinned.
    fn still(&self, who: &Pinned) -> bool {
        self.pin(who.key())
            .is_some_and(|now| now.principal() == who.principal())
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

impl std::fmt::Debug for MachineKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MachineKey({})", self.public().short())
    }
}

/// An answer for tests that need no list on disk.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use std::collections::HashMap;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use legion_wire::PeerKey;

    use super::PeerTrust;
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

        fn peers(&self) -> MutexGuard<'_, HashMap<PeerKey, Pinned>> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl PeerTrust for MemoryTrust {
        fn pin(&self, key: &PeerKey) -> Option<Pinned> {
            self.peers().get(key).cloned()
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
        let trust = MemoryTrust::new();
        let key = PeerKey([1; 32]);
        assert!(trust.pin(&key).is_none());

        trust.set(key, "pi", Principal::parse("operator").unwrap());
        let pinned = trust.pin(&key).unwrap();
        assert_eq!((pinned.name(), pinned.principal()), ("pi", "operator"));
        assert!(trust.still(&pinned));
        assert!(trust.pin(&PeerKey([2; 32])).is_none());

        // Another right is as good a reason to end what runs as none.
        trust.set(key, "pi", Principal::parse("observer").unwrap());
        assert!(!trust.still(&pinned));
        trust.remove(&key);
        assert!(trust.pin(&key).is_none() && !trust.still(&pinned));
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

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

//! What a key may do here. The list says who somebody is, this machine may give him less, and
//! policy.toml says what each principal may do.
//!
//! The order, which nothing else may shorten:
//!
//! 1. Blocked here: no.
//! 2. A machine of the list has its principal, a relay is `nobody`, anything else: no.
//! 3. `[principals]` in mesh.toml may give a machine less.
//! 4. A principal that policy.toml does not know, and an entry that requires what this version does
//!    not know, are `nobody`.
//!
//! While this machine stands in no list itself, all machines are `nobody`, who may hand over a list
//! and nothing else. If its own key or mesh.toml cannot be read, nobody is let in at all.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use legion_proto::ErrorBody;
use legion_wire::PeerKey;
use legion_wire::peers::{Block, Machine, Phone};

use super::book::{Book, hits};
use super::{MachineKey, Place};
use crate::mesh_config::LowerPrincipals;
use crate::pinned::Pinned;
use crate::policy::{NOBODY, OWNER, Policy, Principal};

/// What an entry of the list can require and this version knows: nothing yet.
const KNOWN: [&str; 0] = [];

/// Everything beside the book that decides what a key may do here.
#[derive(Clone)]
pub(super) struct Here {
    /// The keys of this machine, or what is wrong with them. `None` if it has none yet.
    pub own: Result<Option<Own>, ErrorBody>,
    /// `[principals]` of mesh.toml, or what is wrong with that file.
    pub lower: Result<LowerPrincipals, ErrorBody>,
    /// policy.toml, or the one that stands in for it while it cannot be read.
    pub policy: Arc<Policy>,
    /// What is wrong with policy.toml.
    pub policy_problem: Option<ErrorBody>,
}

/// The public keys of this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Own {
    pub key: PeerKey,
    pub door: PeerKey,
}

impl From<&MachineKey> for Own {
    fn from(key: &MachineKey) -> Own {
        Own {
            key: key.public(),
            door: PeerKey::from_seed(&key.door()),
        }
    }
}

/// The rights that follow from a book here and now. Worked out once, so that asking for one neither
/// waits nor reads.
pub(super) struct Rights {
    pub place: Place,
    /// Machines and relays that are let in.
    pinned: HashMap<PeerKey, Pinned>,
    phones: HashMap<PeerKey, Phone>,
    /// Keys that may hand over a list and nothing else.
    offer: HashSet<PeerKey>,
    /// Keys that are out, by whatever this machine or a list says.
    blocks: Vec<Block>,
    /// Keys that somebody else had.
    pub stolen: HashSet<PeerKey>,
    /// What is wrong with the entries, in sentences.
    pub problems: Vec<String>,
}

impl Rights {
    /// Without a book nobody is let in. What is known to be stolen stays so.
    pub(super) fn none(stolen: HashSet<PeerKey>) -> Rights {
        Rights {
            place: Place::NoFleet,
            pinned: HashMap::new(),
            phones: HashMap::new(),
            offer: HashSet::new(),
            blocks: Vec::new(),
            stolen,
            problems: Vec::new(),
        }
    }

    pub(super) fn of(book: &Book, here: &Here) -> Rights {
        let list = &book.list.list;
        let own = here.own.as_ref().ok().and_then(Option::as_ref);
        let inside = own.is_some_and(|own| list.machines.iter().any(|one| one.key == own.key));
        let mut rights = Rights {
            place: if inside {
                Place::Inside
            } else {
                Place::Outside
            },
            blocks: book.blocks(),
            ..Rights::none(book.stolen())
        };
        rights.look_at_lines(book, here);
        let (Some(own), Ok(lower)) = (own, &here.lower) else {
            return rights;
        };

        for machine in &list.machines {
            if rights.is_out(&machine.key, None) {
                rights.offer.insert(machine.key);
                continue;
            }
            let principal = inside
                .then(|| effective(machine, lower, &here.policy))
                .flatten();
            let pinned = Pinned::from_machine(machine.key, &machine.name, principal);
            rights.pinned.insert(machine.key, pinned);
        }
        for relay in &list.relays {
            if rights.is_out(&relay.key, None) {
                rights.offer.insert(relay.key);
            } else {
                let pinned = Pinned::from_machine(relay.key, &relay.url, None);
                rights.pinned.insert(relay.key, pinned);
            }
        }
        // No connection leads from this machine to itself.
        rights.pinned.remove(&own.key);
        if inside {
            for phone in &list.phones {
                if !rights.is_out(&phone.key, Some(&phone.pairing)) && knows(&phone.requires) {
                    rights.phones.insert(phone.key, phone.clone());
                }
            }
        }
        rights
    }

    pub(super) fn pin(&self, key: &PeerKey) -> Option<&Pinned> {
        self.pinned.get(key)
    }

    pub(super) fn phone(&self, key: &PeerKey) -> Option<&Phone> {
        self.phones.get(key)
    }

    pub(super) fn may_offer(&self, key: &PeerKey) -> bool {
        self.offer.contains(key)
    }

    /// Whether this key is out, with this pairing if it is a phone's.
    pub(super) fn is_out(&self, key: &PeerKey, pairing: Option<&str>) -> bool {
        self.blocks.iter().any(|block| hits(block, key, pairing))
    }

    pub(super) fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Names every entry and every line that gives less than it seems to.
    fn look_at_lines(&mut self, book: &Book, here: &Here) {
        let list = &book.list.list;
        let mut say = |problem: String| self.problems.push(problem);

        let mut unknown = BTreeSet::new();
        for machine in &list.machines {
            if here.policy_problem.is_none() && !is_known(&here.policy, &machine.principal) {
                unknown.insert(machine.principal.as_str());
            }
            for what in machine.requires.iter().filter(|what| !is_word(what)) {
                say(format!(
                    "{} has no right here: its entry in the list requires {what:?}, which this version of legion does not know. Update legion on this machine with `legion meta.update`.",
                    called(machine)
                ));
            }
        }
        for phone in &list.phones {
            for what in phone.requires.iter().filter(|what| !is_word(what)) {
                say(format!(
                    "The phone {} is not let in: its entry in the list requires {what:?}, which this version of legion does not know. Update legion on this machine with `legion meta.update`.",
                    phone.name
                ));
            }
        }
        if let Ok(lower) = &here.lower {
            for (name, line) in &lower.machines {
                let machines: Vec<&Machine> = list
                    .machines
                    .iter()
                    .filter(|one| one.name == *name)
                    .collect();
                if machines.is_empty() {
                    say(format!(
                        "mesh.toml has a line for {name} under [principals], and no machine of the fleet is called that."
                    ));
                }
                for machine in machines {
                    let given = &machine.principal;
                    if !counts(line, given, &here.policy) {
                        say(format!(
                            "mesh.toml gives {} the principal {line}, which does not count: the list gives it {given}, and a machine without the owner role can only get that or nobody here. Until the line is changed it is nobody.",
                            called(machine)
                        ));
                    }
                }
                if here.policy_problem.is_none() && !is_known(&here.policy, line.as_str()) {
                    unknown.insert(line.as_str());
                }
            }
            if let Some(default) = &lower.default
                && here.policy_problem.is_none()
                && !is_known(&here.policy, default.as_str())
            {
                unknown.insert(default.as_str());
            }
        }
        for principal in unknown {
            say(format!(
                "policy.toml knows no principal {principal}, so a machine that has it is nobody here. Add it there with the role it is to have."
            ));
        }

        // Somebody blocked it here, and no person has signed that yet.
        let mut waiting = BTreeSet::new();
        for block in self.blocks.iter().filter(|block| !block.signed) {
            let machine = list.machines.iter().find(|one| one.key == block.key);
            let phone = list.phones.iter().find(|one| one.key == block.key);
            if let Some(name) = machine
                .map(called)
                .or_else(|| phone.map(|phone| phone.name.clone()))
            {
                waiting.insert(name);
            }
        }
        for name in waiting {
            self.problems.push(format!(
                "{name} is blocked here, but not signed out yet: machines that are off still let it in. Remove it with `legion fleet.remove` and sign that with `legion sign`, or end the block with `legion fleet.block` and `off=true`."
            ));
        }
    }
}

/// A machine as people call it.
fn called(machine: &Machine) -> String {
    match &machine.system {
        Some(system) => format!("{} ({system})", machine.name),
        None => machine.name.clone(),
    }
}

/// The principal that a machine has here while this one stands in the list, `None` for `nobody`.
fn effective(machine: &Machine, lower: &LowerPrincipals, policy: &Policy) -> Option<Principal> {
    if !knows(&machine.requires) {
        return None;
    }
    let listed = Principal::parse(&machine.principal).ok()?;
    let chosen = match (lower.machines.get(&machine.name), &lower.default) {
        (Some(line), _) if counts(line, &machine.principal, policy) => line.clone(),
        (Some(_), _) => return None,
        (None, Some(default)) if is_owner(policy, &machine.principal) => default.clone(),
        (None, _) => listed,
    };
    is_known(policy, chosen.as_str()).then_some(chosen)
}

/// Whether a line of `[principals]` counts: it must surely give no more than the list. Which of two
/// small roles is the smaller one cannot be seen from their names.
fn counts(line: &Principal, given: &str, policy: &Policy) -> bool {
    line.as_str() == given || line.as_str() == NOBODY || is_owner(policy, given)
}

/// The role in policy.toml says who is an owner, whatever he is called, but `nobody` never is one.
fn is_owner(policy: &Policy, principal: &str) -> bool {
    principal != NOBODY && policy.role_of(principal).0 == OWNER
}

/// Whether policy.toml gives this principal a role. One whose role is `nobody` is nobody.
fn is_known(policy: &Policy, principal: &str) -> bool {
    principal == NOBODY || policy.role_of(principal).0 != NOBODY
}

fn is_word(what: &str) -> bool {
    KNOWN.contains(&what)
}

/// Whether this version knows everything that an entry requires.
fn knows(requires: &[String]) -> bool {
    requires.iter().all(|what| is_word(what))
}

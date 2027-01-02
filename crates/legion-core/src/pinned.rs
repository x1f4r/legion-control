//! Who is at the other end of a stream, once its key has been looked up.

use std::sync::Arc;

use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::PeerKey;

use crate::guests::Guest;
use crate::policy::{NOBODY, OWNER, Policy, Principal};

/// A machine, a device, a guest or a program of this account, with the principal it has here.
///
/// It always has one, and only the constructors here make it, so a caller from the network without
/// a principal cannot be expressed.
#[derive(Clone, Debug)]
pub struct Pinned {
    key: PeerKey,
    name: String,
    principal: String,
    who: Who,
}

#[derive(Clone, Debug)]
enum Who {
    Machine,
    Device { pairing_id: String },
    Guest(Arc<Guest>),
    Local { elevated: bool },
}

impl Pinned {
    /// A machine or a relay of the fleet, without a principal one that is `nobody` here. Only what
    /// answers for the list of machines makes one.
    pub(crate) fn from_machine(key: PeerKey, name: &str, principal: Option<Principal>) -> Pinned {
        Pinned {
            key,
            name: name.to_owned(),
            principal: principal.map_or(NOBODY.to_owned(), |one| one.as_str().to_owned()),
            who: Who::Machine,
        }
    }

    /// A paired device, with the principal of its pairing.
    pub fn from_device(name: &str, pairing_id: &str, principal: Principal, key: PeerKey) -> Pinned {
        Pinned {
            key,
            name: name.to_owned(),
            principal: principal.as_str().to_owned(),
            who: Who::Device {
                pairing_id: pairing_id.to_owned(),
            },
        }
    }

    /// A guest. His principal has no role, so no tool takes him for somebody.
    pub fn from_guest(guest: &Guest) -> Pinned {
        Pinned {
            key: guest.key.unwrap_or(guest.seed_key),
            name: guest.name.clone(),
            principal: guest.principal(),
            who: Who::Guest(Arc::new(guest.clone())),
        }
    }

    /// A program of this account that opens a stream to its own machine through the node, which
    /// makes it the owner here. `elevated` says whether it has an administrator's rights on Windows.
    pub fn from_local(machine: PeerKey, name: &str, elevated: bool) -> Pinned {
        Pinned {
            key: machine,
            name: name.to_owned(),
            principal: OWNER.to_owned(),
            who: Who::Local { elevated },
        }
    }

    /// The principal it has here. What it does may still run as another one: see
    /// [`Pinned::act_as`].
    pub fn principal(&self) -> &str {
        &self.principal
    }

    /// Its key.
    pub fn key(&self) -> &PeerKey {
        &self.key
    }

    /// Its name here.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The name and the pairing id, if it is a paired device.
    pub fn device(&self) -> Option<(&str, &str)> {
        match &self.who {
            Who::Device { pairing_id } => Some((&self.name, pairing_id)),
            _ => None,
        }
    }

    /// The guest it is, if it is one.
    pub fn guest(&self) -> Option<&Guest> {
        match &self.who {
            Who::Guest(guest) => Some(guest),
            _ => None,
        }
    }

    /// Whether it is a machine or a relay of the list.
    pub(crate) fn is_machine(&self) -> bool {
        matches!(self.who, Who::Machine)
    }

    /// For a program of this account, whether it has an administrator's rights on Windows.
    pub fn local(&self) -> Option<bool> {
        match self.who {
            Who::Local { elevated } => Some(elevated),
            _ => None,
        }
    }

    /// The principal that something this peer asks for runs as, when it names `requested` as the
    /// one it asks for. The one rule for calls, transfers, terminals, pipes and forwards.
    ///
    /// A machine whose principal may not act for others is refused when it asks for somebody else,
    /// and never served as itself: the caller behind it may have fewer rights than the machine.
    pub fn act_as(&self, policy: &Policy, requested: &str) -> Result<String, ErrorBody> {
        match &self.who {
            // His one right stands in guests.toml, whatever he says.
            Who::Guest(_) => Ok(self.principal.clone()),
            Who::Device { .. } => policy.resolve(Some(requested), Some(&self.principal)),
            Who::Machine | Who::Local { .. } => self.act_for(policy, requested),
        }
    }

    fn act_for(&self, policy: &Policy, requested: &str) -> Result<String, ErrorBody> {
        let requested = Principal::parse(requested)?;
        if requested.as_str() == self.principal {
            return Ok(self.principal.clone());
        }
        // Whatever role policy.toml gives to that name, `nobody` acts for nobody.
        if self.principal != NOBODY && policy.role_of(&self.principal).1.delegate {
            let known = [OWNER, NOBODY].contains(&requested.as_str())
                || policy.principals.contains_key(&requested);
            return if known {
                Ok(requested.as_str().to_owned())
            } else {
                Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!("This machine knows no principal {requested}."),
                )
                .with_hint(format!(
                    "Name {requested} in its policy.toml, with the role it is to have."
                )))
            };
        }
        // A person at that machine is its owner, and here whoever the machine is.
        if requested.as_str() == OWNER {
            return Ok(self.principal.clone());
        }
        Err(ErrorBody::new(
            ErrorCode::Denied,
            format!(
                "{} is {} here and may not act as {requested}.",
                self.name, self.principal
            ),
        )
        .with_hint(format!(
            "{} may act only as its own principal here, because the role of {} does not delegate.",
            self.name, self.principal
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        toml::from_str(
            r#"
            [principals."agent:claude"]
            role = "agent"
            [principals.operator]
            role = "agent"
            [principals.boss]
            role = "owner"
            [principals."device:phone"]
            role = "agent"
            [roles.agent]
            allow = ["effect:read"]
            "#,
        )
        .unwrap()
    }

    fn named(name: &str) -> Principal {
        Principal::parse(name).unwrap()
    }

    /// Who asks, for whom, and as whom it runs; `None` for a refusal.
    #[test]
    fn what_a_peer_asks_for_runs_as_the_table_says() {
        let policy = policy();
        let key = PeerKey([7; 32]);
        let machine = |principal: &str| Pinned::from_machine(key, "pi", Some(named(principal)));
        let device =
            |principal: &str| Pinned::from_device("phone", &"a".repeat(32), named(principal), key);
        let local = Pinned::from_local(key, "tower", false);
        let guest = Pinned::from_guest(&Guest {
            name: "anna".to_owned(),
            key: Some(key),
            ..Guest::test()
        });
        let table = [
            (&machine("owner"), "owner", Some("owner")),
            (&machine("owner"), "agent:claude", Some("agent:claude")),
            (&machine("owner"), "nobody", Some("nobody")),
            (&machine("owner"), "stranger", None),
            // The role counts, never the name.
            (&machine("boss"), "agent:claude", Some("agent:claude")),
            (&machine("operator"), "operator", Some("operator")),
            (&machine("operator"), "owner", Some("operator")),
            (&machine("operator"), "agent:claude", None),
            (&machine("operator"), "stranger", None),
            (&machine("nobody"), "owner", Some("nobody")),
            (&machine("nobody"), "operator", None),
            (&device("device:phone"), "owner", Some("device:phone")),
            (&device("device:phone"), "operator", Some("device:phone")),
            (&device("owner"), "operator", Some("operator")),
            (&local, "agent:claude", Some("agent:claude")),
            (&local, "owner", Some("owner")),
            (&local, "stranger", None),
            (&guest, "owner", Some("guest:anna")),
            (&guest, "anything at all", Some("guest:anna")),
        ];
        for (who, requested, expected) in table {
            let answer = who.act_as(&policy, requested);
            match expected {
                Some(principal) => assert_eq!(answer.unwrap(), principal, "{who:?} {requested}"),
                None => assert_eq!(
                    answer.unwrap_err().code,
                    ErrorCode::Denied,
                    "{who:?} {requested}"
                ),
            }
        }
        // No name at all is a mistake of the caller, and nothing to guess at.
        assert!(machine("owner").act_as(&policy, "").is_err());
    }

    #[test]
    fn a_pinned_peer_says_what_it_is() {
        let key = PeerKey([7; 32]);
        let device = Pinned::from_device("phone", "0f", named("device:phone"), key);
        assert_eq!(device.device(), Some(("phone", "0f")));
        assert_eq!((device.key(), device.name()), (&key, "phone"));
        assert!(device.guest().is_none() && device.local().is_none());
        assert_eq!(Pinned::from_local(key, "tower", true).local(), Some(true));
        // Before he has a key of his own, a guest comes with that of his invitation.
        let invited = Guest {
            key: None,
            seed_key: PeerKey([8; 32]),
            ..Guest::test()
        };
        assert_eq!(Pinned::from_guest(&invited).key(), &PeerKey([8; 32]));
    }
}

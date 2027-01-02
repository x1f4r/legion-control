//! A fleet for tests: the folders of its machines as they are on a disk, each with its key, its
//! policy and a signed list, so that what reads them is tested with what it will read.
//!
//! What fails here fails the test that asked for it, at once.
#![allow(clippy::expect_used, clippy::panic)]

use std::path::Path;

use legion_wire::PeerKey;
use legion_wire::fleet_code::FleetCode;
use legion_wire::peers::{Change, FleetList, Machine, SignedList};
use serde_json::{Value, json};
use tempfile::TempDir;
use zeroize::Zeroizing;

use crate::config::write_atomically;
use crate::policy::Policy;
use crate::{MachineKey, Paths};

/// The policy of every machine: the owner, two principals for machines that may do less, and one for
/// an agent. `boss` has the role of the owner under another name.
pub const POLICY: &str = r#"default = "owner"

[roles.observer]
allow = ["effect:read"]
deny = ["audit.*"]

[roles.operator]
allow = ["effect:read", "effect:write", "effect:exec", "effect:destroy"]
deny = ["effect:power", "effect:admin"]

[principals]
boss = { role = "owner" }
operator = { role = "operator" }
observer = { role = "observer" }
"agent:claude" = { role = "operator" }
"#;

/// A fleet in a folder of its own, which goes when this does.
///
/// A machine is called by its name, or by `name:system` if it was made with a system. What a list
/// says reaches the folders of the machines only by [`give`](TestFleet::give), so a test decides who
/// has which.
pub struct TestFleet {
    home: TempDir,
    code: FleetCode,
    machines: Vec<(String, MachineKey)>,
    list: FleetList,
    signed: SignedList,
}

impl TestFleet {
    /// A fleet of these machines, all with the principal `owner`. Each has the first list.
    pub fn new(names: &[&str]) -> TestFleet {
        let code = FleetCode::new().expect("random bytes");
        let none = FleetList {
            v: 1,
            n: 0,
            fleet: code.key().public(),
            at: String::new(),
            on: String::new(),
            machines: Vec::new(),
            phones: Vec::new(),
            relays: Vec::new(),
            removed: Vec::new(),
            answered: Vec::new(),
        };
        let mut fleet = TestFleet {
            home: tempfile::tempdir().expect("a folder"),
            signed: SignedList {
                v: 1,
                list: String::new(),
                sig: String::new(),
                relay: String::new(),
                relay_sig: String::new(),
            },
            code,
            machines: Vec::new(),
            list: none,
        };
        let changes: Vec<Change> = names
            .iter()
            .map(|name| Change::Add {
                machine: fleet.outsider(name),
                replaces: None,
            })
            .collect();
        fleet.change(&changes);
        for name in names {
            fleet.give(name);
        }
        fleet
    }

    /// Makes one more machine, with a key and a policy and without a list, and gives the entry it
    /// would get. It is in the fleet once that was signed with [`change`](TestFleet::change).
    pub fn outsider(&mut self, name: &str) -> Machine {
        assert!(
            !self.machines.iter().any(|(known, _)| known == name),
            "{name} is there already"
        );
        let mut seed = Zeroizing::new([0; 32]);
        getrandom::fill(seed.as_mut_slice()).expect("random bytes");
        let key = MachineKey::from_seed(seed);
        let (machine, system) = match name.split_once(':') {
            Some((machine, system)) => (machine, Some(system)),
            None => (name, None),
        };

        let paths = self.paths(name);
        let mesh = paths.state_dir().join("mesh");
        for folder in [paths.config_dir(), &mesh] {
            std::fs::create_dir_all(folder).expect("a folder");
        }
        write(&mesh.join("key"), key.seed().as_slice());
        write(&paths.config_file("policy.toml"), POLICY.as_bytes());
        let mut node = format!("name = \"{machine}\"\n");
        if let Some(system) = system {
            node += &format!("system = \"{system}\"\n");
        }
        write(&paths.config_file("node.toml"), node.as_bytes());

        let entry = Machine {
            key: key.public(),
            name: machine.to_owned(),
            system: system.map(str::to_owned),
            principal: "owner".to_owned(),
            door: Some(PeerKey::from_seed(&key.door())),
            addrs: Vec::new(),
            requires: Vec::new(),
        };
        self.machines.push((name.to_owned(), key));
        entry
    }

    /// Signs the next list with these changes, which is the one in force from then on. No machine
    /// has it yet.
    pub fn change(&mut self, changes: &[Change]) -> SignedList {
        self.answer(changes, &[])
    }

    /// The same, for changes that were asked for: `ids` are those of the requests.
    pub fn answer(&mut self, changes: &[Change], ids: &[String]) -> SignedList {
        let now = jiff::Timestamp::now().to_string();
        let on = self.list.machines.first();
        let on = on.map_or("tower", |machine| &machine.name).to_owned();
        let next = self.list.next(changes, ids, &now, &on);
        self.list = next.expect("a change that the list takes");
        let policy: Policy = toml::from_str(POLICY).expect("a policy");
        let owner = |principal: &str| policy.role_of(principal).0 == "owner";
        let signed = self.code.key().sign(&self.list, &owner);
        self.signed = signed.expect("a list that can be signed");
        self.signed.clone()
    }

    /// Writes the list in force into the folder of a machine, as if it had been told. What the
    /// machine blocks by itself and what was asked there stays.
    pub fn give(&self, name: &str) {
        self.give_list(name, &self.signed);
    }

    /// The same with another list, such as an older one, or one of another fleet.
    pub fn give_list(&self, name: &str, signed: &SignedList) {
        let file = self.paths(name).state_dir().join("mesh/fleet.json");
        let mut book: Value = match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text).expect("a fleet.json"),
            Err(_) => json!({"v": 1, "moved": null, "blocked": [], "asked": []}),
        };
        book["signed"] = json!(signed);
        // The sum is one of the old text. Without it the file is read by its fields alone.
        if let Some(fields) = book.as_object_mut() {
            fields.shift_remove("sum");
        }
        write(&file, book.to_string().as_bytes());
        // Whoever has a fleet.json has taken this lock once, by which a lost one is noticed.
        let lock = file.with_file_name("fleet.lock");
        if !lock.exists() {
            write(&lock, b"");
        }
    }

    /// Where the files of a machine are.
    pub fn paths(&self, name: &str) -> Paths {
        // A colon stands in no file name on Windows.
        Paths::under(self.home.path().join(name.replace(':', "-")))
    }

    /// The secret key of a machine.
    pub fn machine_key(&self, name: &str) -> &MachineKey {
        let found = self.machines.iter().find(|(known, _)| known == name);
        &found.unwrap_or_else(|| panic!("no machine {name}")).1
    }

    /// The key of a machine.
    pub fn key(&self, name: &str) -> PeerKey {
        self.machine_key(name).public()
    }

    /// The code with which the lists are signed.
    pub fn code(&self) -> &FleetCode {
        &self.code
    }

    /// The key of the fleet.
    pub fn fleet(&self) -> PeerKey {
        self.list.fleet
    }

    /// The list in force.
    pub fn list(&self) -> &FleetList {
        &self.list
    }

    /// The same as it was signed.
    pub fn signed(&self) -> &SignedList {
        &self.signed
    }
}

/// Writes a file that only this account reads, as all files of a machine are.
fn write(path: &Path, bytes: &[u8]) {
    write_atomically(path, bytes).expect("a file");
}

#[cfg(test)]
mod tests {
    use legion_wire::peers::ListError;

    use super::*;

    /// What a machine finds in its fleet.json.
    fn on_disk(fleet: &TestFleet, name: &str) -> SignedList {
        let file = fleet.paths(name).state_dir().join("mesh/fleet.json");
        let book: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        serde_json::from_value(book["signed"].clone()).unwrap()
    }

    #[test]
    fn every_machine_has_a_key_a_policy_and_a_list_that_opens() {
        let fleet = TestFleet::new(&["tower:linux", "tower:windows", "pi"]);
        for name in ["tower:linux", "tower:windows", "pi"] {
            let (list, rank) = on_disk(&fleet, name).open(&fleet.fleet()).unwrap();
            assert_eq!((list.n, rank.n, &list), (1, 1, fleet.list()));
            assert_eq!(list.machines.len(), 3);

            let paths = fleet.paths(name);
            let seed = std::fs::read(paths.state_dir().join("mesh/key")).unwrap();
            let key = PeerKey::from_seed(&seed.try_into().unwrap());
            assert_eq!(key, fleet.key(name));
            let entry = list.machines.iter().find(|entry| entry.key == key).unwrap();
            let called = match &entry.system {
                Some(system) => format!("{}:{system}", entry.name),
                None => entry.name.clone(),
            };
            assert_eq!(called, name);

            let node = crate::Node::new(paths.clone(), crate::Registry::new());
            assert_eq!(node.name(), entry.name);
            let (policy, problem) = Policy::load_or_owner_only(node.config());
            assert!(problem.is_none(), "{problem:?}");
            for (principal, role) in [
                ("owner", "owner"),
                ("boss", "owner"),
                ("operator", "operator"),
                ("observer", "observer"),
                ("agent:claude", "operator"),
                ("tv", "nobody"),
            ] {
                assert_eq!(policy.role_of(principal).0, role, "{principal}");
            }
        }
    }

    #[test]
    fn a_change_signs_the_next_list_and_reaches_whoever_is_given_it() {
        let mut fleet = TestFleet::new(&["tower", "pi"]);
        let nas = fleet.outsider("nas");
        assert!(
            !fleet
                .paths("nas")
                .state_dir()
                .join("mesh/fleet.json")
                .exists()
        );
        let signed = fleet.change(&[
            Change::Add {
                machine: nas.clone(),
                replaces: None,
            },
            Change::Set {
                key: fleet.key("pi"),
                principal: Some("observer".to_owned()),
                name: None,
                addrs: None,
            },
        ]);
        let (list, rank) = signed.open(&fleet.fleet()).unwrap();
        assert_eq!((list.n, rank.n, list.machines.len()), (2, 2, 3));
        // The relay learns the guest door of an owner's machine and of no other.
        assert!(signed.relay.contains(&nas.door.unwrap().to_string()));
        let pi = list
            .machines
            .iter()
            .find(|entry| entry.name == "pi")
            .unwrap();
        assert!(!signed.relay.contains(&pi.door.unwrap().to_string()));

        assert_eq!(
            on_disk(&fleet, "tower").open(&fleet.fleet()).unwrap().1.n,
            1
        );
        fleet.give("tower");
        assert_eq!(on_disk(&fleet, "tower"), signed);
        let other = TestFleet::new(&["tower"]);
        fleet.give_list("nas", other.signed());
        let refused = on_disk(&fleet, "nas").open(&fleet.fleet()).unwrap_err();
        assert!(matches!(refused, ListError::OtherFleet), "{refused:?}");
    }

    #[test]
    fn what_a_machine_keeps_for_itself_stays_when_it_gets_a_list() {
        let fleet = TestFleet::new(&["tower"]);
        let file = fleet.paths("tower").state_dir().join("mesh/fleet.json");
        let mut book: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        book["blocked"] = json!([{"key": PeerKey([7; 32])}]);
        std::fs::write(&file, book.to_string()).unwrap();
        fleet.give("tower");
        let after: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(after, book);
    }

    #[cfg(unix)]
    #[test]
    fn nobody_else_reads_a_key() {
        use std::os::unix::fs::PermissionsExt;
        let fleet = TestFleet::new(&["tower"]);
        let key = fleet.paths("tower").state_dir().join("mesh/key");
        let mode = std::fs::metadata(key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

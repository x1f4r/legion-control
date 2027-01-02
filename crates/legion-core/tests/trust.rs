//! Who may come in, as other crates see it: the files of real machines, and the answers that the
//! public types give about them. One case after the other; all of them at once are played by the
//! game in `src/peers/game.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use legion_core::guests::{Guest, GuestRight, Guests};
use legion_core::mesh_config::MeshFile;
use legion_core::peers::Place;
use legion_core::policy::Principal;
use legion_core::reach::{Reach, Service, ServiceGrant, ServiceKind};
use legion_core::testing::{POLICY, TestFleet};
use legion_core::{Call, CallPeer, ConfigStore, Door, MachineKey, Paths, PeerBook, Pinned, Policy};
use legion_proto::ErrorCode;
use legion_wire::hold::Mode;
use legion_wire::peers::{
    Block, Change, FleetList, KeyUntil, Machine, Phone, Rank, Relay, SignedList,
};
use legion_wire::pipe::Target;
use legion_wire::{PeerKey, PeerRef};
use serde_json::json;

const RELAY: &str = "https://relay.example";

// ---- Short ways to say things ----

fn book(fleet: &TestFleet, name: &str) -> PeerBook {
    PeerBook::open(&fleet.paths(name))
}

fn store(fleet: &TestFleet, name: &str) -> ConfigStore {
    ConfigStore::new(fleet.paths(name).config_dir())
}

fn fleet_json(fleet: &TestFleet, name: &str) -> PathBuf {
    fleet.paths(name).state_dir().join("mesh/fleet.json")
}

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
}

/// What a key is here, or `None` if it may not even connect.
fn principal(book: &PeerBook, key: &PeerKey) -> Option<String> {
    book.pin(key).map(|one| one.principal().to_owned())
}

/// The keys of the machine with this name that may be dialled.
fn find(book: &PeerBook, name: &str) -> Vec<PeerKey> {
    let (machine, system) = match name.split_once(':') {
        Some((machine, system)) => (machine, Some(system.to_owned())),
        None => (name, None),
    };
    book.find(&PeerRef {
        machine: machine.to_owned(),
        system,
    })
}

/// Whether `problems` names all of these words in one sentence.
fn says(problems: &[String], words: &[&str]) -> bool {
    problems
        .iter()
        .any(|problem| words.iter().all(|word| problem.contains(word)))
}

fn remove(key: PeerKey, stolen: bool) -> Change {
    Change::Remove {
        key,
        pairing: None,
        stolen,
        ssh: Vec::new(),
    }
}

fn add(machine: Machine) -> Change {
    Change::Add {
        machine,
        replaces: None,
    }
}

fn set(key: PeerKey, principal: &str) -> Change {
    Change::Set {
        key,
        principal: Some(principal.to_owned()),
        name: None,
        addrs: None,
    }
}

/// The entry of a machine, as the list in force has it.
fn entry(fleet: &TestFleet, name: &str) -> Machine {
    let key = fleet.key(name);
    let machines = &fleet.list().machines;
    machines.iter().find(|one| one.key == key).unwrap().clone()
}

const PHONE: PeerKey = PeerKey([0x50; 32]);

fn phone(pairing: &str) -> Change {
    Change::AddPhone {
        phone: Phone {
            key: PHONE,
            name: "phone".to_owned(),
            pairing: pairing.to_owned(),
            requires: Vec::new(),
        },
    }
}

fn block(key: PeerKey, by: &[PeerKey], stolen: bool) -> Block {
    Block {
        key,
        pairing: None,
        name: "somebody".to_owned(),
        at: Timestamp::now().to_string(),
        by: by.to_vec(),
        stolen,
        signed: false,
        ssh: Vec::new(),
    }
}

/// A call that came over the mesh on behalf of these, and one from a terminal here without any.
fn call(by: &[PeerKey]) -> Call {
    let mut call = Call::new(Door::Cli, "fleet.remove", json!({}));
    if let Some((first, carried)) = by.split_first() {
        call.door = Door::Mesh;
        call.pinned = Some("operator".to_owned());
        call.peer = Some(CallPeer {
            name: "far".to_owned(),
            key: *first,
            conn: 1,
        });
        call.carried = carried.to_vec();
    }
    call
}

/// Signs what somebody would who knows no newer list than `base`.
fn sign(
    fleet: &TestFleet,
    base: &FleetList,
    changes: &[Change],
    answered: &[String],
    at: &str,
) -> SignedList {
    let policy: Policy = toml::from_str(POLICY).unwrap();
    let owner = |principal: &str| policy.role_of(principal).0 == "owner";
    let next = base.next(changes, answered, at, "pi").unwrap();
    fleet.code().key().sign(&next, &owner).unwrap()
}

fn rank(fleet: &TestFleet, list: &SignedList) -> Rank {
    list.open(&fleet.fleet()).unwrap().1
}

/// Two lists that two people sign at the same moment on top of the same one. The first one wins.
fn fork(
    fleet: &TestFleet,
    base: &FleetList,
    winner: (&[Change], &[String]),
    loser: (&[Change], &[String]),
) -> (SignedList, SignedList) {
    let low = sign(fleet, base, loser.0, loser.1, "now");
    let below = rank(fleet, &low);
    let high = (0..)
        .map(|at: u32| sign(fleet, base, winner.0, winner.1, &at.to_string()))
        .find(|high| rank(fleet, high) > below)
        .unwrap();
    assert_eq!(rank(fleet, &high).n, below.n);
    (high, low)
}

// ---- Lists ----

#[test]
fn a_machine_finds_who_is_in_and_as_what() {
    let mut fleet = TestFleet::new(&["tower:linux", "tower:windows", "pi", "nas"]);
    let relay = PeerKey([0x77; 32]);
    fleet.change(&[
        set(fleet.key("pi"), "observer"),
        phone("one"),
        Change::Relay {
            relay: Relay {
                url: RELAY.to_owned(),
                key: relay,
                quic_port: 7842,
            },
        },
    ]);
    fleet.give("nas");
    let nas = book(&fleet, "nas");
    let (linux, windows) = (fleet.key("tower:linux"), fleet.key("tower:windows"));

    assert_eq!(nas.place(), Place::Inside);
    assert_eq!(nas.fleet(), Some(fleet.fleet()));
    assert_eq!(*nas.signed().unwrap(), *fleet.signed());
    assert_eq!(*nas.list().unwrap(), *fleet.list());
    assert_eq!(nas.rev(), fleet.signed().rev());
    for (key, expected) in [
        (linux, Some("owner")),
        (windows, Some("owner")),
        (fleet.key("pi"), Some("observer")),
        // Nobody, who may still hand over a list.
        (relay, Some("nobody")),
        // No connection leads from a machine to itself, and a phone is no machine.
        (fleet.key("nas"), None),
        (PHONE, None),
        (PeerKey([9; 32]), None),
    ] {
        assert_eq!(principal(&nas, &key).as_deref(), expected, "{key:?}");
        assert!(!nas.may_offer(&key));
    }
    assert_eq!(nas.phone(&PHONE).unwrap().pairing, "one");
    assert!(nas.phone(&linux).is_none());

    assert_eq!(find(&nas, "tower"), [linux, windows]);
    assert_eq!(find(&nas, "tower:windows"), [windows]);
    assert_eq!(find(&nas, "pi"), [fleet.key("pi")]);
    assert!(find(&nas, "pi:windows").is_empty() && find(&nas, "studio").is_empty());

    // Every key that is somebody's already can be no guest's.
    for (key, what) in [
        (fleet.key("nas"), "this machine"),
        (entry(&fleet, "nas").door.unwrap(), "the guest door of this"),
        (linux, "the machine tower"),
        (entry(&fleet, "pi").door.unwrap(), "the guest door of pi"),
        (PHONE, "the phone phone"),
        (relay, RELAY),
    ] {
        let stands = nas.stands_for(&key).unwrap();
        assert!(stands.contains(what), "{stands}");
    }
    assert_eq!(nas.stands_for(&PeerKey([9; 32])), None);

    let until = vec![KeyUntil {
        key: PeerKey([9; 32]),
        until: 5,
    }];
    let for_relay = nas.relay_list(until.clone()).unwrap();
    assert_eq!(for_relay.relay, fleet.signed().relay);
    assert_eq!(for_relay.until, until);
    assert!(nas.problems().is_empty(), "{:?}", nas.problems());
}

#[test]
fn of_two_lists_with_one_number_the_same_one_wins_everywhere() {
    let fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let nas = fleet.key("nas");
    let (high, low) = fork(
        &fleet,
        fleet.list(),
        (&[set(nas, "observer")], &[]),
        (&[set(nas, "operator")], &[]),
    );
    let (tower, pi) = (book(&fleet, "tower"), book(&fleet, "pi"));
    assert!(tower.take(&high).unwrap().new && !tower.take(&low).unwrap().new);
    let first = pi.take(&low).unwrap();
    assert!(first.new && first.changed == [nas], "{first:?}");
    assert_eq!(principal(&pi, &nas).as_deref(), Some("operator"));
    assert!(pi.take(&high).unwrap().new);
    for book in [&tower, &pi] {
        assert_eq!(*book.signed().unwrap(), high);
        assert_eq!(principal(book, &nas).as_deref(), Some("observer"));
    }
    // An old one changes nothing at all.
    assert_eq!(tower.take(fleet.signed()).unwrap(), Default::default());
    assert_eq!(*tower.signed().unwrap(), high);
}

#[test]
fn a_removal_in_the_list_that_lost_holds_all_the_same() {
    let fleet = TestFleet::new(&["tower", "pi", "nas", "laptop"]);
    let (nas, laptop) = (fleet.key("nas"), fleet.key("laptop"));
    // Each of the two people removes another machine, and the loser says that his was stolen.
    let (high, low) = fork(
        &fleet,
        fleet.list(),
        (&[remove(laptop, false)], &[]),
        (&[remove(nas, true)], &[]),
    );
    let (tower, pi) = (book(&fleet, "tower"), book(&fleet, "pi"));
    tower.take(&high).unwrap();
    assert!(principal(&tower, &nas).is_some());
    let took = tower.take(&low).unwrap();
    assert!(!took.new && took.removed == [nas], "{took:?}");
    pi.take(&low).unwrap();
    pi.take(&high).unwrap();
    for book in [&tower, &pi, &self::book(&fleet, "pi")] {
        assert_eq!(*book.signed().unwrap(), high);
        for key in [nas, laptop] {
            assert!(book.pin(&key).is_none());
        }
        assert!(book.stolen(&[nas]) && !book.stolen(&[laptop]));
        // The winning list still names nas, so it may hand over another one.
        assert!(book.may_offer(&nas) && !book.may_offer(&laptop));
        assert!(find(book, "nas").is_empty());
        assert_eq!(book.unblock(&nas).unwrap_err().code, ErrorCode::Denied);
    }

    // Both remove the same one, and only the list that loses says that it was stolen.
    let fleet = TestFleet::new(&["tower", "nas"]);
    let nas = fleet.key("nas");
    let (high, low) = fork(
        &fleet,
        fleet.list(),
        (&[remove(nas, false)], &[]),
        (&[remove(nas, true)], &[]),
    );
    let tower = self::book(&fleet, "tower");
    tower.take(&high).unwrap();
    assert!(!tower.stolen(&[nas]));
    let took = tower.take(&low).unwrap();
    assert!(!took.new && took.removed == [nas], "{took:?}");
    assert!(tower.stolen(&[nas]));
    assert!(self::book(&fleet, "tower").stolen(&[nas]));
}

#[test]
fn a_removal_that_is_marked_as_stolen_later_ends_what_the_key_has_made() {
    let mut fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
    let tower = book(&fleet, "tower");
    tower.block(block(pi, &[nas], false)).unwrap();
    tower.ask(remove(pi, false), &call(&[nas])).unwrap();
    // A plain removal says nothing about what it did before.
    tower.take(&fleet.change(&[remove(nas, false)])).unwrap();
    assert!(!tower.stolen(&[nas]));
    assert!(tower.pin(&pi).is_none() && tower.asked().len() == 1);

    // Here alone somebody says that it was stolen. That ends its guests and sessions, and not what
    // it has blocked, or a thief could lift a block by blocking whoever made it.
    tower.block(block(nas, &[], true)).unwrap();
    assert!(tower.stolen(&[pi, nas]));
    assert!(tower.pin(&pi).is_none() && tower.asked().len() == 1);

    let took = tower.take(&fleet.change(&[remove(nas, true)])).unwrap();
    assert!(took.new);
    assert!(tower.stolen(&[nas]));
    assert_eq!(principal(&tower, &pi).as_deref(), Some("owner"));
    assert!(tower.asked().is_empty());
    // And nothing more comes from there.
    let more = tower.block(block(pi, &[pi, nas], false)).unwrap_err();
    assert_eq!(more.code, ErrorCode::Denied);
    let more = tower.ask(remove(pi, false), &call(&[nas])).unwrap_err();
    assert_eq!(more.code, ErrorCode::Denied);
}

#[test]
fn the_list_that_removes_a_thief_arrives_through_a_machine_he_has_blocked() {
    let mut fleet = TestFleet::new(&["tower", "pi", "laptop", "nas"]);
    let (pi, laptop, nas) = (fleet.key("pi"), fleet.key("laptop"), fleet.key("nas"));
    let tower = book(&fleet, "tower");
    for honest in [pi, laptop] {
        tower.block(block(honest, &[nas], true)).unwrap();
    }
    // Whoever is blocked may hand over a list and open nothing else.
    for honest in [pi, laptop] {
        assert!(tower.pin(&honest).is_none() && tower.may_offer(&honest));
    }
    assert!(find(&tower, "pi").is_empty());
    assert!(says(&tower.problems(), &["pi", "blocked"]));
    assert!(tower.pin(&nas).is_some() && !tower.may_offer(&nas));

    let took = tower.take(&fleet.change(&[remove(nas, true)])).unwrap();
    assert!(took.new && took.removed == [nas]);
    for honest in [pi, laptop] {
        assert_eq!(principal(&tower, &honest).as_deref(), Some("owner"));
        assert!(!tower.may_offer(&honest) && !tower.stolen(&[honest]));
    }
    assert!(tower.pin(&nas).is_none() && !tower.may_offer(&nas));
}

#[test]
fn a_removed_machine_comes_back_with_a_new_key_only() {
    let mut fleet = TestFleet::new(&["tower", "nas"]);
    let old = fleet.key("nas");
    let was = entry(&fleet, "nas");
    fleet.change(&[remove(old, false)]);
    for name in ["tower", "nas"] {
        fleet.give(name);
    }
    let (tower, nas) = (book(&fleet, "tower"), book(&fleet, "nas"));
    assert_eq!(nas.place(), Place::Outside);
    assert!(says(
        &nas.problems(),
        &["was removed", "--new-key", "replace=true"]
    ));
    assert!(fleet.list().next(&[add(was)], &[], "", "tower").is_err());
    let again = nas.ask(add(entry(&fleet, "tower")), &call(&[]));
    again.expect("anybody else can be asked for");

    // What `legion node restart --new-key` does.
    let waiting = nas.ask(remove(fleet.key("tower"), false), &call(&[]));
    let waiting = waiting.unwrap();
    assert_eq!(waiting.id, waiting.id_on(&old));
    let paths = fleet.paths("nas");
    std::fs::remove_file(paths.state_dir().join("mesh/key")).unwrap();
    let key = MachineKey::load_or_create(&paths).unwrap();
    assert!(nas.reload());
    let machine = Machine {
        key: key.public(),
        name: "nas".to_owned(),
        system: None,
        principal: "owner".to_owned(),
        door: Some(PeerKey::from_seed(&key.door())),
        addrs: Vec::new(),
        requires: Vec::new(),
    };
    // What was asked for before waits under the ids of the new key, or nobody could sign it.
    let asked = nas.asked();
    assert_eq!(asked.len(), 2);
    for request in &asked {
        assert_eq!(request.id, request.id_on(&key.public()));
    }

    tower.take(&fleet.change(&[add(machine)])).unwrap();
    nas.take(fleet.signed()).unwrap();
    assert_eq!(nas.place(), Place::Inside);
    assert_eq!(find(&tower, "nas"), [key.public()]);
    assert_eq!(principal(&tower, &key.public()).as_deref(), Some("owner"));
    assert!(tower.pin(&old).is_none() && !tower.may_offer(&old));
}

#[test]
fn a_phone_is_paired_again_unless_it_was_stolen() {
    let removed = |pairing: Option<&str>, stolen| Change::Remove {
        key: PHONE,
        pairing: pairing.map(str::to_owned),
        stolen,
        ssh: Vec::new(),
    };
    let mut fleet = TestFleet::new(&["tower"]);
    let tower = book(&fleet, "tower");
    tower.take(&fleet.change(&[phone("one")])).unwrap();
    assert_eq!(tower.phone(&PHONE).unwrap().pairing, "one");
    tower
        .take(&fleet.change(&[removed(Some("one"), false)]))
        .unwrap();
    assert!(tower.phone(&PHONE).is_none());
    assert!(
        fleet
            .list()
            .next(&[phone("one")], &[], "", "tower")
            .is_err()
    );
    // With a new pairing it is a new phone.
    tower.take(&fleet.change(&[phone("two")])).unwrap();
    assert_eq!(tower.phone(&PHONE).unwrap().pairing, "two");

    // Somebody else had the key, whatever it was paired as. Another person has paired it once more
    // at the same moment, and his list wins.
    let (high, low) = fork(
        &fleet,
        fleet.list(),
        (&[phone("three")], &[]),
        (&[removed(Some("one"), true)], &[]),
    );
    tower.take(&high).unwrap();
    assert_eq!(tower.phone(&PHONE).unwrap().pairing, "three");
    let took = tower.take(&low).unwrap();
    assert!(!took.new && took.removed == [PHONE]);
    assert!(tower.phone(&PHONE).is_none() && tower.stolen(&[PHONE]));
    assert!(tower.phone(&PHONE).is_none());
    let next = low.open(&fleet.fleet()).unwrap().0;
    assert!(next.next(&[phone("four")], &[], "", "tower").is_err());

    // The same by a block of this machine alone, until it ends.
    let mut fleet = TestFleet::new(&["tower"]);
    let tower = book(&fleet, "tower");
    tower.take(&fleet.change(&[phone("two")])).unwrap();
    let of = |pairing: &str, stolen| Block {
        pairing: Some(pairing.to_owned()),
        ..block(PHONE, &[], stolen)
    };
    tower.block(of("one", false)).unwrap();
    assert!(tower.phone(&PHONE).is_some());
    tower.block(of("one", true)).unwrap();
    assert!(tower.phone(&PHONE).is_none() && tower.stolen(&[PHONE]));
    tower.unblock(&PHONE).unwrap();
    assert!(tower.phone(&PHONE).is_some() && !tower.stolen(&[PHONE]));
}

#[test]
fn a_machine_that_its_list_does_not_name_gives_nobody_a_right() {
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let nas = fleet.outsider("nas");
    fleet.change(&[phone("one")]);
    let book = book(&fleet, "nas");
    assert_eq!(book.place(), Place::NoFleet);
    assert!(book.fleet().is_none() && book.list().is_none() && book.signed().is_none());
    assert!(book.rev().is_empty() && book.relay_list(Vec::new()).is_none());
    assert!(book.take(fleet.signed()).is_err());
    assert!(book.problems().is_empty(), "{:?}", book.problems());

    // It was told of the fleet and waits for the signature.
    let took = book.adopt(&fleet.fleet(), fleet.signed(), false, &[], Door::Ssh);
    let took = took.unwrap();
    assert!(took.new && took.added.len() == 3 && took.removed.is_empty());
    assert_eq!(book.place(), Place::Outside);
    for name in ["tower", "pi"] {
        assert_eq!(
            principal(&book, &fleet.key(name)).as_deref(),
            Some("nobody")
        );
    }
    assert!(book.phone(&PHONE).is_none());
    assert!(says(
        &book.problems(),
        &[
            "does not stand in the list",
            "legion sign",
            &nas.key.short()
        ]
    ));

    // The first list that names it opens the door, and the one that does not any more closes it.
    book.take(&fleet.change(&[add(nas.clone())])).unwrap();
    assert_eq!(book.place(), Place::Inside);
    let tower = book.pin(&fleet.key("tower")).unwrap();
    assert_eq!(tower.principal(), "owner");
    assert!(book.phone(&PHONE).is_some() && book.still(&tower));
    book.take(&fleet.change(&[remove(nas.key, false)])).unwrap();
    assert_eq!(book.place(), Place::Outside);
    assert!(book.phone(&PHONE).is_none() && !book.still(&tower));
    assert_eq!(
        principal(&book, &fleet.key("tower")).as_deref(),
        Some("nobody")
    );
}

#[test]
fn a_machine_goes_over_to_another_fleet_only_when_it_is_said() {
    let mut fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
    let tower = book(&fleet, "tower");
    let signed_one = tower.ask(remove(pi, false), &call(&[])).unwrap();
    let thrown_away = tower.ask(phone("one"), &call(&[])).unwrap();
    let old = fleet.answer(
        &[remove(pi, false)],
        &[signed_one.id.clone(), thrown_away.id.clone()],
    );
    tower.take(&old).unwrap();
    tower.block(block(nas, &[], false)).unwrap();
    let open = tower.ask(phone("two"), &call(&[])).unwrap();
    assert_eq!(tower.asked(), std::slice::from_ref(&open));

    // The new fleet has the three machines with the keys they have.
    let mut other = TestFleet::new(&["studio"]);
    let mut machines: Vec<Change> = ["tower", "nas"].map(|name| add(entry(&fleet, name))).into();
    let mut back = entry(&fleet, "tower");
    (back.key, back.name, back.door) = (pi, "pi".to_owned(), None);
    machines.push(add(back));
    let new = other.change(&machines);

    assert_eq!(tower.take(&new).unwrap_err().code, ErrorCode::Denied);
    let refused = tower.adopt(&other.fleet(), &new, false, &[], Door::Cli);
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(refused.hint.unwrap().contains("replace=true"));
    assert_eq!(tower.fleet(), Some(fleet.fleet()));
    assert_eq!(tower.moved(), None);
    // Under the key of another fleet no list opens.
    assert!(
        tower
            .adopt(&fleet.fleet(), &new, true, &[], Door::Cli)
            .is_err()
    );

    let took = tower.adopt(&other.fleet(), &new, true, &[nas], Door::Mesh);
    assert!(took.unwrap().new);
    for book in [&tower, &self::book(&fleet, "tower")] {
        assert_eq!(book.fleet(), Some(other.fleet()));
        let moved = book.moved().unwrap();
        assert_eq!(
            (moved.from, &*moved.by, moved.door),
            (fleet.fleet(), &[nas][..], Door::Mesh)
        );
        let age = Timestamp::now().duration_since(moved.at.parse().unwrap());
        assert!(age < SignedDuration::from_mins(5));
        assert!(says(
            &book.problems(),
            &["went over", &fleet.fleet().short()]
        ));
        // The removals of the old fleet end with it, and its answered requests do not come back.
        assert_eq!(principal(book, &pi).as_deref(), Some("owner"));
        // What this machine says itself stays, and so does what nobody has answered.
        assert!(book.pin(&nas).is_none() && book.may_offer(&nas));
        let blocked = book.blocked();
        assert!(blocked.len() == 1 && blocked[0].key == nas && !blocked[0].signed);
        assert_eq!(book.asked(), std::slice::from_ref(&open));
    }
    assert_eq!(tower.take(&old).unwrap_err().code, ErrorCode::Denied);
}

// ---- Blocks and requests ----

#[test]
fn a_block_ends_when_it_is_ended_and_a_signed_one_never_does() {
    let mut fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
    let tower = book(&fleet, "tower");
    let mut changes = tower.changed();
    changes.mark_unchanged();
    let of = Block {
        // Only a list can sign, whatever the caller says.
        signed: true,
        ssh: vec!["ssh-ed25519 AAAA".to_owned()],
        ..block(pi, &[nas], false)
    };
    tower.block(of).unwrap();
    assert!(changes.has_changed().unwrap());
    assert!(tower.pin(&pi).is_none());
    let blocked = tower.blocked();
    assert_eq!((blocked.len(), blocked[0].signed), (1, false));
    assert_eq!(blocked[0].ssh, ["ssh-ed25519 AAAA"]);

    // Another program sees it at once, and this one what that does when it looks.
    let other = book(&fleet, "tower");
    assert!(other.pin(&pi).is_none());
    other.unblock(&pi).unwrap();
    assert!(tower.pin(&pi).is_none());
    changes.mark_unchanged();
    assert!(tower.reload() && !tower.reload());
    assert!(changes.has_changed().unwrap());
    assert!(tower.pin(&pi).is_some());
    assert_eq!(tower.unblock(&pi).unwrap_err().code, ErrorCode::NotFound);

    let own = tower.block(block(fleet.key("tower"), &[], false));
    assert_eq!(own.unwrap_err().code, ErrorCode::InvalidArgs);

    // A block that a list says as well is the list's, and outlives the wish to end it.
    tower.block(block(pi, &[], false)).unwrap();
    tower.take(&fleet.change(&[remove(pi, false)])).unwrap();
    let blocked = tower.blocked();
    assert_eq!((blocked.len(), blocked[0].signed), (1, true));
    let refused = tower.unblock(&pi).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Denied);
    assert!(refused.hint.unwrap().contains("--new-key"));
}

#[test]
fn a_block_keeps_its_ssh_keys_until_a_list_names_them_too() {
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let pi = fleet.key("pi");
    let line = "ssh-ed25519 AAAA pi";
    let removal = |ssh: &[&str]| Change::Remove {
        key: pi,
        pairing: None,
        stolen: false,
        ssh: ssh.iter().map(|line| (*line).to_owned()).collect(),
    };
    let (tower, paths) = (book(&fleet, "tower"), fleet.paths("tower"));
    tower.take(&fleet.change(&[removal(&[])])).unwrap();
    // The key is out already, and nobody has said yet which lines go with it.
    tower
        .block(Block {
            ssh: vec![line.to_owned()],
            ..block(pi, &[], false)
        })
        .unwrap();
    let lines = |signed: bool| {
        // Those of this program, and those that the next one finds on the disk.
        let found = [&tower, &PeerBook::open(&paths)].map(|book| {
            let blocked = book.blocked().into_iter();
            let kept = blocked.filter(|one| one.key == pi && one.signed == signed);
            kept.map(|one| one.ssh).collect::<Vec<_>>()
        });
        assert_eq!(found[0], found[1]);
        found[0].clone()
    };
    assert_eq!(lines(false), [[line]]);
    assert_eq!(lines(true), [[""; 0]]);
    let next = fleet.change(&[]);
    tower.take(&next).unwrap();
    assert_eq!(tower.rev(), next.rev());
    assert_eq!(lines(false), [[line]]);

    // Now a list says all of it.
    tower.take(&fleet.change(&[removal(&[line])])).unwrap();
    assert_eq!(lines(true), [[line]]);
    assert!(lines(false).is_empty());
}

#[test]
fn a_request_is_open_as_long_as_the_list_in_force_does_not_answer_it() {
    let fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
    let tower = book(&fleet, "tower");
    let request = tower.ask(remove(nas, false), &call(&[pi])).unwrap();
    assert_eq!(request.id, request.id_on(&fleet.key("tower")));
    assert_eq!(
        (&*request.on, &*request.door, &*request.who, &*request.by),
        ("tower", "mesh", "operator", &[pi][..])
    );
    // Who asks for the same again gets the same one.
    assert_eq!(
        tower.ask(remove(nas, false), &call(&[pi])).unwrap(),
        request
    );
    // Somebody else is told apart.
    let own = tower.ask(remove(nas, false), &call(&[])).unwrap();
    assert_eq!((&*own.door, &*own.who), ("cli", "owner"));
    assert_ne!(own.id, request.id);
    assert_eq!(tower.asked().len(), 2);

    // One person signs it, and another one something else at the same moment.
    let (high, low) = fork(
        &fleet,
        fleet.list(),
        (&[set(pi, "observer")], &[]),
        (&[set(pi, "operator")], std::slice::from_ref(&request.id)),
    );
    let open = |book: &PeerBook| -> Vec<String> {
        let asked = book.asked().into_iter();
        asked.map(|request| request.id).collect()
    };
    tower.take(&low).unwrap();
    assert_eq!(open(&tower), std::slice::from_ref(&own.id));
    tower.take(&high).unwrap();
    for book in [&tower, &book(&fleet, "tower")] {
        assert_eq!(open(book), [request.id.clone(), own.id.clone()]);
    }
    let next = high.open(&fleet.fleet()).unwrap().0;
    let both = [request.id, own.id];
    tower.take(&sign(&fleet, &next, &[], &both, "")).unwrap();
    assert!(open(&tower).is_empty());
}

#[test]
fn a_request_says_who_asked_and_has_to_be_possible() {
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let pi = fleet.key("pi");
    let studio = fleet.outsider("studio");
    let tower = book(&fleet, "tower");
    // Somebody with the line of an invitation has no key that the fleet knows.
    let mut line = Call::new(Door::Mesh, "fleet.join", json!({}));
    line.pinned = Some("nobody".to_owned());
    let asked = tower.ask(add(studio.clone()), &line).unwrap();
    assert_eq!((&*asked.door, &*asked.who), ("line", "nobody"));
    assert!(asked.by.is_empty());

    let code = |change: Change| tower.ask(change, &call(&[])).unwrap_err().code;
    for change in [
        set(PeerKey([9; 32]), "owner"),
        set(pi, ""),
        add(Machine {
            name: "no name".to_owned(),
            ..studio
        }),
        Change::RemoveRelay {
            url: RELAY.to_owned(),
        },
    ] {
        assert_eq!(code(change), ErrorCode::InvalidArgs);
    }
    // A key that a signature took out is refused by name, and not only when it is signed.
    let was = entry(&fleet, "pi");
    tower.take(&fleet.change(&[remove(pi, false)])).unwrap();
    assert_eq!(code(add(was)), ErrorCode::Denied);
}

// ---- What this machine gives less ----

#[test]
fn a_machine_gets_what_the_list_gives_it_or_less() {
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let pi = fleet.key("pi");
    let tower = book(&fleet, "tower");
    let mesh = fleet.paths("tower").config_file("mesh.toml");
    let none: &[&str] = &[];
    // The entry in the list, [principals], what it is here, and what problems() says.
    let table = [
        ("owner", "", "owner", none),
        ("owner", "pi = \"observer\"", "observer", none),
        ("owner", "pi = \"nobody\"", "nobody", none),
        ("owner", "pi = \"agent:claude\"", "agent:claude", none),
        ("owner", "default = \"observer\"", "observer", none),
        // A line for the machine goes before the one for all.
        (
            "owner",
            "default = \"observer\"\npi = \"owner\"",
            "owner",
            none,
        ),
        // The role counts and not the name.
        ("boss", "default = \"observer\"", "observer", none),
        ("boss", "pi = \"operator\"", "operator", none),
        // The one for all is for whoever could do everything.
        ("operator", "default = \"observer\"", "operator", none),
        ("operator", "pi = \"operator\"", "operator", none),
        ("operator", "pi = \"nobody\"", "nobody", none),
        // Which of two small roles is the smaller one, nobody can see.
        (
            "operator",
            "pi = \"observer\"",
            "nobody",
            &["pi", "observer", "does not count"],
        ),
        (
            "observer",
            "pi = \"owner\"",
            "nobody",
            &["pi", "owner", "does not count"],
        ),
        (
            "owner",
            "studio = \"observer\"",
            "owner",
            &["studio", "no machine"],
        ),
        (
            "stranger",
            "",
            "nobody",
            &["policy.toml", "no principal stranger"],
        ),
        (
            "owner",
            "pi = \"stranger\"",
            "nobody",
            &["policy.toml", "no principal stranger"],
        ),
        (
            "owner",
            "default = \"stranger\"",
            "nobody",
            &["policy.toml", "no principal stranger"],
        ),
        ("nobody", "", "nobody", none),
    ];
    for (given, lines, expected, problem) in table {
        write(&mesh, &format!("[principals]\n{lines}\n"));
        tower.take(&fleet.change(&[set(pi, given)])).unwrap();
        tower.reload();
        let case = format!("{given} with {lines}");
        assert_eq!(principal(&tower, &pi).as_deref(), Some(expected), "{case}");
        let problems = tower.problems();
        assert_eq!(problems.len(), usize::from(!problem.is_empty()), "{case}");
        assert!(
            problem.is_empty() || says(&problems, problem),
            "{problems:?}"
        );
    }

    // A machine with a new key is the same machine for a line that names it.
    write(&mesh, "[principals]\npi = \"observer\"\n");
    tower.take(&fleet.change(&[set(pi, "owner")])).unwrap();
    let mut new = fleet.outsider("pi:new");
    new.system = None;
    let key = new.key;
    tower
        .take(&fleet.change(&[Change::Add {
            machine: new,
            replaces: Some(pi),
        }]))
        .unwrap();
    assert!(tower.pin(&pi).is_none());
    assert_eq!(principal(&tower, &key).as_deref(), Some("observer"));
}

#[test]
fn an_entry_that_requires_what_is_not_known_gives_no_right() {
    let mut fleet = TestFleet::new(&["tower"]);
    let mut pi = fleet.outsider("pi");
    pi.requires = vec!["two-people".to_owned()];
    let mut odd = phone("one");
    if let Change::AddPhone { phone } = &mut odd {
        phone.requires = vec!["a-pin".to_owned()];
    }
    let tower = book(&fleet, "tower");
    tower.take(&fleet.change(&[add(pi.clone()), odd])).unwrap();
    // Somebody it is, so it may still hand over a list.
    assert_eq!(principal(&tower, &pi.key).as_deref(), Some("nobody"));
    assert!(tower.phone(&PHONE).is_none());
    let problems = tower.problems();
    assert!(says(&problems, &["pi", "two-people", "meta.update"]));
    assert!(says(&problems, &["phone", "a-pin", "meta.update"]));
}

#[test]
fn a_policy_that_cannot_be_read_leaves_only_the_owner() {
    let mut fleet = TestFleet::new(&["tower", "pi", "nas", "laptop"]);
    let (pi, nas, laptop) = (fleet.key("pi"), fleet.key("nas"), fleet.key("laptop"));
    fleet.change(&[set(pi, "observer"), set(nas, "boss")]);
    fleet.give("tower");
    write(
        &fleet.paths("tower").config_file("policy.toml"),
        "[roles.observer\n",
    );
    let tower = book(&fleet, "tower");
    // `boss` is an owner only by what stands in the file.
    for key in [pi, nas] {
        assert_eq!(principal(&tower, &key).as_deref(), Some("nobody"));
    }
    assert_eq!(principal(&tower, &laptop).as_deref(), Some("owner"));
    assert!(says(&tower.problems(), &["policy.toml", "refused"]));
}

// ---- Files ----

#[test]
fn a_lost_or_damaged_fleet_json_lets_nobody_in_and_is_repaired_by_joining() {
    type Damage = fn(&Path);
    let damage: [(&str, Damage); 5] = [
        ("deleted", |file| std::fs::remove_file(file).unwrap()),
        ("cut off", |file| {
            let bytes = std::fs::read(file).unwrap();
            std::fs::write(file, &bytes[..bytes.len() - 20]).unwrap();
        }),
        ("empty", |file| write(file, "")),
        ("with another byte", |file| {
            let text = std::fs::read_to_string(file).unwrap();
            let other = text.replacen("\"blocked\":[", "\"blockad\":[", 1);
            assert_ne!(text, other);
            write(file, &other);
        }),
        ("a folder", |file| {
            std::fs::remove_file(file).unwrap();
            std::fs::create_dir(file).unwrap();
        }),
    ];
    for (how, damage) in damage {
        let fleet = TestFleet::new(&["tower", "pi", "nas"]);
        let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
        let running = book(&fleet, "tower");
        running.block(block(nas, &[], true)).unwrap();
        let file = fleet_json(&fleet, "tower");
        damage(&file);
        assert!(running.reload(), "{how}");
        for book in [&running, &book(&fleet, "tower")] {
            assert_eq!(book.place(), Place::NoFleet, "{how}");
            for key in [pi, nas] {
                assert!(book.pin(&key).is_none() && !book.may_offer(&key), "{how}");
            }
            assert!(find(book, "pi").is_empty() && book.list().is_none());
            let problems = book.problems();
            assert!(
                says(&problems, &["fleet.json", "nobody in", "legion fleet.join"]),
                "{how}: {problems:?}"
            );
            // Nothing is written over what may still be of use.
            for error in [
                book.take(fleet.signed()).unwrap_err(),
                book.block(block(pi, &[], false)).unwrap_err(),
                book.unblock(&nas).unwrap_err(),
                book.ask(remove(pi, false), &call(&[])).unwrap_err(),
            ] {
                assert_eq!(error.code, ErrorCode::Failed, "{how}: {error:?}");
                assert!(error.hint.unwrap().contains("legion fleet.join"), "{how}");
            }
        }
        // What was known to be stolen stays so while this program runs.
        assert!(running.stolen(&[nas]), "{how}");

        let repaired = running.adopt(&fleet.fleet(), fleet.signed(), false, &[], Door::Ssh);
        if how == "a folder" {
            assert!(repaired.is_err());
            continue;
        }
        repaired.unwrap();
        for book in [&running, &book(&fleet, "tower")] {
            assert_eq!(book.place(), Place::Inside, "{how}");
            assert_eq!(principal(book, &pi).as_deref(), Some("owner"), "{how}");
        }
    }
}

#[test]
fn a_damaged_book_still_says_which_fleet_it_was() {
    let fleet = TestFleet::new(&["tower"]);
    let other = TestFleet::new(&["studio"]);
    let file = fleet_json(&fleet, "tower");
    let text = std::fs::read_to_string(&file).unwrap();
    write(&file, &text.replacen("\"asked\":[", "\"asked\" :[", 1));
    // A space more is another text than the one that was written.
    let tower = book(&fleet, "tower");
    tower.block(block(other.fleet(), &[], false)).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    write(&file, &text.replacen("\"asked\":[", "\"asked\" :[", 1));
    assert!(tower.reload());
    assert_eq!(tower.place(), Place::NoFleet);
    let to = |replace| tower.adopt(&other.fleet(), other.signed(), replace, &[], Door::Ssh);
    assert_eq!(to(false).unwrap_err().code, ErrorCode::Conflict);
    to(true).unwrap();
    assert_eq!(tower.moved().unwrap().from, fleet.fleet());
}

/// Nobody can read a file until this is dropped, and nothing in it is another one.
struct Unreadable {
    #[cfg(unix)]
    file: PathBuf,
    /// On Windows somebody has locked what is in it. To open it and share it with nobody is not
    /// enough, since a program with the right to make backups may read it all the same.
    #[cfg(windows)]
    _locked: std::fs::File,
}

impl Unreadable {
    /// `None` for root, who can read every file.
    #[cfg(unix)]
    fn make(file: &Path) -> Option<Unreadable> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let made = Unreadable {
            file: file.to_owned(),
        };
        std::fs::read(file).is_err().then_some(made)
    }

    #[cfg(windows)]
    fn make(file: &Path) -> Option<Unreadable> {
        let locked = std::fs::File::open(file).unwrap();
        locked.lock().unwrap();
        assert!(std::fs::read(file).is_err());
        Some(Unreadable { _locked: locked })
    }
}

#[cfg(unix)]
impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&self.file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn a_fleet_json_that_cannot_be_read_for_now_is_replaced_by_nobody() {
    let fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let other = TestFleet::new(&["studio"]);
    let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
    let file = fleet_json(&fleet, "tower");
    let running = book(&fleet, "tower");
    running.block(block(nas, &[], true)).unwrap();
    let asked = running.ask(remove(pi, false), &call(&[])).unwrap();
    let bytes = std::fs::read(&file).unwrap();

    let Some(closed) = Unreadable::make(&file) else {
        return;
    };
    // Whether a program knows the good book from before or has started only now.
    for book in [&running, &book(&fleet, "tower")] {
        let (ours, theirs) = (fleet.fleet(), other.fleet());
        for error in [
            book.adopt(&ours, fleet.signed(), false, &[], Door::Ssh),
            book.adopt(&theirs, other.signed(), false, &[], Door::Ssh),
            book.adopt(&theirs, other.signed(), true, &[], Door::Ssh),
        ] {
            let error = error.unwrap_err();
            assert_eq!(error.code, ErrorCode::Failed);
            assert!(error.message.contains("cannot be read"), "{error:?}");
            assert!(error.hint.unwrap().contains("move it away"));
        }
        book.reload();
        assert_eq!(book.place(), Place::NoFleet);
        assert!(says(&book.problems(), &["cannot be read", "move it away"]));
    }
    drop(closed);

    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    assert!(running.reload());
    for book in [&running, &book(&fleet, "tower")] {
        assert_eq!(book.fleet(), Some(fleet.fleet()));
        assert!(book.pin(&nas).is_none() && book.stolen(&[nas]));
        assert_eq!(principal(book, &pi).as_deref(), Some("owner"));
        assert_eq!(book.asked(), std::slice::from_ref(&asked));
        assert_eq!(book.moved(), None);
        // And now it is the daily thing again.
        let took = book.adopt(&fleet.fleet(), fleet.signed(), false, &[], Door::Ssh);
        assert!(!took.unwrap().new);
        assert!(book.pin(&nas).is_none());
    }
}

#[test]
fn a_fleet_json_of_another_legion_is_replaced_by_nobody() {
    for (how, known, newer) in [
        ("a field more", "\"v\":1,", "\"v\":1,\"more\":[],"),
        ("another version", "\"v\":1,", "\"v\":2,"),
        ("a new request", "\"do\":\"remove\"", "\"do\":\"rest\""),
    ] {
        let fleet = TestFleet::new(&["tower", "pi", "nas"]);
        let other = TestFleet::new(&["studio"]);
        let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
        let file = fleet_json(&fleet, "tower");
        let running = book(&fleet, "tower");
        running.block(block(nas, &[], true)).unwrap();
        let asked = running.ask(remove(pi, false), &call(&[])).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();

        // Whoever writes the file puts the sum of all that follows at its head.
        let (_, rest) = text.split_once("\",").unwrap();
        let other_rest = rest.replacen(known, newer, 1);
        assert_ne!(rest, other_rest, "{how}");
        let sum = |rest: &str| {
            let sum = blake3::hash(rest.as_bytes()).to_hex();
            format!("{{\"sum\":\"{sum}\",{rest}")
        };
        assert_eq!(sum(rest), text);
        let newer = sum(&other_rest);
        write(&file, &newer);

        for book in [&running, &book(&fleet, "tower")] {
            let (ours, theirs) = (fleet.fleet(), other.fleet());
            for error in [
                book.adopt(&ours, fleet.signed(), false, &[], Door::Ssh),
                book.adopt(&theirs, other.signed(), false, &[], Door::Ssh),
                book.adopt(&theirs, other.signed(), true, &[], Door::Ssh),
            ] {
                let error = error.unwrap_err();
                assert_eq!(error.code, ErrorCode::Failed, "{how}");
                let hint = error.hint.unwrap();
                assert!(hint.contains("legion meta.update"), "{how}: {hint}");
                assert!(hint.contains("move it away"), "{how}: {hint}");
            }
            book.reload();
            assert_eq!(book.place(), Place::NoFleet, "{how}");
            assert!(book.pin(&pi).is_none() && book.pin(&nas).is_none());
            let problems = book.problems();
            assert!(
                says(&problems, &["nobody in", "legion meta.update"]),
                "{how}: {problems:?}"
            );
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), newer, "{how}");

        // A legion that knows it finds everything again.
        write(&file, &text);
        let updated = book(&fleet, "tower");
        assert!(updated.pin(&nas).is_none() && updated.stolen(&[nas]));
        assert_eq!(updated.asked(), [asked], "{how}");

        // With one byte changed it is damaged like any other, and joining repairs it.
        write(&file, &newer.replacen("\"moved\"", "\"mowed\"", 1));
        let tower = book(&fleet, "tower");
        let took = tower.adopt(&fleet.fleet(), fleet.signed(), false, &[], Door::Ssh);
        took.unwrap();
        assert_eq!(tower.place(), Place::Inside, "{how}");
    }
}

#[test]
fn a_lost_key_is_nobody_and_says_what_to_do() {
    let fleet = TestFleet::new(&["tower", "pi"]);
    let key = fleet.paths("tower").state_dir().join("mesh/key");
    let tower = book(&fleet, "tower");
    for damage in ["short", ""] {
        write(&key, damage);
        tower.reload();
        assert!(tower.pin(&fleet.key("pi")).is_none());
        assert!(!tower.problems().is_empty());
    }
    std::fs::remove_file(&key).unwrap();
    tower.reload();
    assert!(tower.pin(&fleet.key("pi")).is_none());
    assert_eq!(tower.place(), Place::Outside);
    assert!(says(&tower.problems(), &["lost its key", "--new-key"]));
    let error = tower.block(block(fleet.key("pi"), &[], false)).unwrap_err();
    assert!(error.hint.unwrap().contains("--new-key"));
}

/// The environment of the process that [`two_processes_change_one_file_and_nothing_is_lost`] starts.
const HOME: &str = "LEGION_TRUST_TEST_HOME";

#[test]
fn two_processes_change_one_file_and_nothing_is_lost() {
    const LISTS: usize = 1000;
    let _quick = legion_core::config::testing::skip_disk_flushes();
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let paths = fleet.paths("tower");
    let pi = fleet.key("pi");
    let lists: Vec<SignedList> = (0..LISTS)
        .map(|n| {
            let addrs = Some(vec![format!("192.0.2.{}:41414", n % 250 + 1)]);
            fleet.change(&[Change::Set {
                key: pi,
                principal: None,
                name: None,
                addrs,
            }])
        })
        .collect();
    let home = paths.explicit_home().unwrap();
    write(
        &home.join("lists.json"),
        &serde_json::to_string(&lists).unwrap(),
    );
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "the_process_that_takes_the_lists", "--nocapture"])
        .env(HOME, home)
        .spawn()
        .unwrap();

    let tower = book(&fleet, "tower");
    let key = |n: u8| PeerKey([n; 32]);
    for n in 1..=100 {
        tower.block(block(key(n), &[], false)).unwrap();
        if n <= 60 {
            tower.ask(remove(key(n), false), &call(&[pi])).unwrap();
        }
    }
    assert!(child.wait().unwrap().success());

    assert!(home.join("taken").exists(), "the other process did nothing");
    let tower = book(&fleet, "tower");
    assert_eq!(*tower.signed().unwrap(), lists[LISTS - 1]);
    let blocked = tower.blocked();
    assert!((1..=100).all(|n| blocked.iter().any(|block| block.key == key(n))));
    assert_eq!((blocked.len(), tower.asked().len()), (100, 60));
}

/// Does nothing by itself: it is the other process of the test above.
#[test]
fn the_process_that_takes_the_lists() {
    let Some(home) = std::env::var_os(HOME) else {
        return;
    };
    let _quick = legion_core::config::testing::skip_disk_flushes();
    let home = PathBuf::from(home);
    let lists = std::fs::read(home.join("lists.json")).unwrap();
    let lists: Vec<SignedList> = serde_json::from_slice(&lists).unwrap();
    let book = PeerBook::open(&Paths::under(&home));
    for list in &lists {
        assert!(book.take(list).unwrap().new);
    }
    write(&home.join("taken"), "");
}

#[test]
fn mesh_toml_is_never_replaced_by_a_default_once_it_was_there() {
    let fleet = TestFleet::new(&["tower", "pi"]);
    let (paths, store) = (fleet.paths("tower"), store(&fleet, "tower"));
    let file = paths.config_file("mesh.toml");
    let load = || MeshFile::load(&paths, &store);
    // A machine that never had one.
    assert_eq!(load().unwrap(), MeshFile::default());
    assert!(!file.exists());
    assert!(MeshFile::write_default_if_new(&paths, &store).unwrap());
    assert!(!MeshFile::write_default_if_new(&paths, &store).unwrap());
    assert_eq!(load().unwrap(), MeshFile::default());

    MeshFile::edit(&paths, &store, |mesh| {
        mesh.enabled = false;
        mesh.principals.default = Some(Principal::parse("observer").unwrap());
        Ok(())
    })
    .unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("# The UDP port.\nport = 41414"), "{text}");
    assert!(!load().unwrap().enabled);

    std::fs::remove_file(&file).unwrap();
    let tower = book(&fleet, "tower");
    let error = load().unwrap_err();
    assert!(error.message.contains("is missing"), "{error:?}");
    assert!(error.hint.unwrap().contains("mesh.good.toml"));
    assert!(!MeshFile::write_default_if_new(&paths, &store).unwrap());
    assert!(MeshFile::edit(&paths, &store, |_| Ok(())).is_err());
    assert!(tower.pin(&fleet.key("pi")).is_none());
    assert!(says(
        &tower.problems(),
        &["nobody in", "mesh.toml", "missing"]
    ));

    // It comes back, and everything is as it was.
    write(&file, &text);
    assert!(tower.reload());
    assert!(!load().unwrap().enabled);
    let pi = principal(&tower, &fleet.key("pi"));
    assert_eq!(pi.as_deref(), Some("observer"));
    // Only a person who asks for the defaults gets them, and never over a file that is there.
    assert!(!MeshFile::restore_default(&paths, &store).unwrap());
    std::fs::remove_file(&file).unwrap();
    assert!(MeshFile::restore_default(&paths, &store).unwrap());
    assert!(load().unwrap().enabled);
}

#[test]
fn a_mistake_in_mesh_toml_is_an_error_and_never_a_default() {
    let fleet = TestFleet::new(&["tower", "pi"]);
    let (paths, store) = (fleet.paths("tower"), store(&fleet, "tower"));
    let file = paths.config_file("mesh.toml");
    let tower = book(&fleet, "tower");
    let pi = fleet.key("pi");
    // The text, and the word that the error has to name.
    for (text, word) in [
        ("", "mesh.toml"),
        ("enabled = false\n[principals\n", "line 2"),
        ("enabeld = false\n", "enabeld"),
        ("enabled = \"no\"\n", "line 1"),
        ("[principal]\ndefault = \"observer\"\n", "principal"),
        ("[principals]\ndefault = \"\"\n", "line 2"),
        ("[principals]\npi = true\n", "line 2"),
        ("[principals]\n\"old box\" = \"observer\"\n", "old box"),
        ("avoid_mode = \"nevr\"\n", "nevr"),
        ("avoid = [\"100.64.0.0/33\"]\n", "line 1"),
        ("port = 70000\n", "line 1"),
        ("web_port = 8080\nproxy_port = 8080\n", "8080"),
        ("ignore_interfaces = [\"do*er\"]\n", "do*er"),
        ("version = 2\n", "version"),
    ] {
        write(&file, "enabled = false\n");
        tower.reload();
        assert!(tower.pin(&pi).is_some());
        write(&file, text);
        let error = MeshFile::load(&paths, &store).unwrap_err();
        assert!(error.message.contains(word), "{text:?}: {error:?}");
        assert!(MeshFile::edit(&paths, &store, |_| Ok(())).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        assert!(tower.reload());
        assert!(tower.pin(&pi).is_none(), "{text:?} lets somebody in");
        assert!(says(&tower.problems(), &["nobody in", word]), "{text:?}");
    }
    // The last version that could be read is still there.
    let good = paths.state_dir().join("mesh/mesh.good.toml");
    assert_eq!(std::fs::read_to_string(good).unwrap(), "enabled = false\n");
}

#[test]
fn every_change_of_mesh_toml_can_be_read_again() {
    let fleet = TestFleet::new(&["tower"]);
    let (paths, store) = (fleet.paths("tower"), store(&fleet, "tower"));
    let named = |name: &str| Principal::parse(name).unwrap();
    let mut other = MeshFile {
        enabled: false,
        port: 41500,
        avoid: vec!["198.51.100.0/24".parse().unwrap()],
        avoid_never: true,
        ignore_interfaces: vec!["docker*".to_owned(), "tun0".to_owned()],
        relay_roots: vec!["/etc/legion/relay.pem".to_owned()],
        web_port: 8080,
        proxy_port: 1080,
        proxy_login: false,
        compress: false,
        ..MeshFile::default()
    };
    other.principals.default = Some(named("observer"));
    for (machine, line) in [("pi", "owner"), ("old-box", "nobody")] {
        let machines = &mut other.principals.machines;
        machines.insert(machine.to_owned(), named(line));
    }
    for wanted in [other.clone(), MeshFile::default(), other] {
        MeshFile::edit(&paths, &store, |mesh| {
            *mesh = wanted.clone();
            Ok(())
        })
        .unwrap();
        assert_eq!(MeshFile::load(&paths, &store).unwrap(), wanted);
    }
    // What the file cannot say is not written.
    let text = std::fs::read(paths.config_file("mesh.toml")).unwrap();
    let refused = MeshFile::edit(&paths, &store, |mesh| {
        mesh.proxy_port = mesh.web_port;
        Ok(())
    });
    assert!(refused.is_err());
    let after = std::fs::read(paths.config_file("mesh.toml")).unwrap();
    assert_eq!(after, text);
}

// ---- Services ----

fn time(text: &str) -> Timestamp {
    text.parse().unwrap()
}

fn tcp(host: &str, port: u16) -> Target {
    Target::Tcp {
        host: host.to_owned(),
        port,
    }
}

const NOW: &str = "2027-01-01T12:00:00Z";

/// Two services, one of them granted for an hour and one for good.
const REACH: &str = r#"version = 1
# What the kitchen sees.
[[service]]
name = "notes" # by anna
target = "192.0.2.7:3000"
kind = "http"
host = "notes.example"

[[service]]
name = "mirror"
target = "[2001:db8::7]:873"
kind = "tcp"

[[grant]]
principal = "observer"
service = "notes"
until = "2027-01-01T13:00:00Z"

# For good.
[[grant]]
principal = "observer"
service = "mirror"
"#;

fn reach_file(fleet: &TestFleet, text: &str) -> ConfigStore {
    write(&fleet.paths("tower").config_file("reach.toml"), text);
    store(fleet, "tower")
}

#[test]
fn whoever_is_no_owner_reaches_what_he_was_granted_and_nothing_else() {
    let fleet = TestFleet::new(&["tower"]);
    let store = reach_file(&fleet, REACH);
    assert!(Reach::problems(&store).is_empty());
    let reach = Reach::load(&store).unwrap();
    let now = time(NOW);
    let notes = Target::Service("notes".to_owned());
    let may = |principal: &str, target: &Target, now| {
        let owner = principal == "owner";
        let answer = reach.allows(principal, owner, target, now);
        answer.map_err(|error| error.code)
    };

    let by_name = may("observer", &notes, now).unwrap();
    assert_eq!(by_name.dial, tcp("192.0.2.7", 3000));
    assert_eq!(by_name.service.as_deref(), Some("notes"));
    assert_eq!(by_name.host.as_deref(), Some("notes.example"));
    // By exactly its address, also written in another way.
    for host in ["192.0.2.7", "::ffff:192.0.2.7"] {
        let by_address = may("observer", &tcp(host, 3000), now).unwrap();
        assert_eq!(by_address.dial, tcp(host, 3000));
        assert_eq!(by_address.service.as_deref(), Some("notes"));
    }
    assert!(may("observer", &tcp("2001:db8:0::7", 873), now).is_ok());

    let udp = Target::Udp {
        host: "192.0.2.7".to_owned(),
        port: 3000,
    };
    for target in [
        tcp("192.0.2.7", 3001),
        // Where a name has led to, which was the service once or is called like it.
        tcp("192.0.2.8", 3000),
        tcp("notes.example", 3000),
        udp,
        tcp("127.0.0.1", 22),
        Target::Service("mirrors".to_owned()),
        Target::Unix("/run/notes.sock".to_owned()),
        Target::Pipe("notes".to_owned()),
        Target::Sshd,
        Target::Accepted {
            listen: "a".to_owned(),
            conn: 1,
        },
    ] {
        let code = may("observer", &target, now).unwrap_err();
        assert_eq!(code, ErrorCode::Denied, "{target:?}");
    }
    // The time that was written is the first one at which it is over.
    assert!(may("observer", &notes, time("2027-01-01T12:59:59Z")).is_ok());
    for late in ["2027-01-01T13:00:00Z", "2028-01-01T00:00:00Z"] {
        assert!(may("observer", &notes, time(late)).is_err());
        assert!(may("observer", &tcp("192.0.2.7", 3000), time(late)).is_err());
        assert!(may("observer", &tcp("2001:db8::7", 873), time(late)).is_ok());
    }
    for other in ["operator", "nobody", "guest:anna", "observer2", ""] {
        assert!(may(other, &notes, now).is_err(), "{other}");
    }

    // The owner needs no grant.
    assert!(may("owner", &notes, now).unwrap().service.is_some());
    let free = may("owner", &tcp("192.0.2.9", 22), now).unwrap();
    assert!(free.dial == tcp("192.0.2.9", 22) && free.service.is_none());
    assert!(may("owner", &Target::Sshd, now).is_ok());
    let unknown = Target::Service("other".to_owned());
    assert_eq!(
        may("owner", &unknown, now).unwrap_err(),
        ErrorCode::NotFound
    );
}

#[test]
fn what_only_neighbours_reach_is_dialled_for_nobody() {
    let reach = Reach::default();
    let now = time(NOW);
    for host in [
        "169.254.169.254",
        "::ffff:169.254.169.254",
        "::169.254.169.254",
        "fe80::1",
        "fd00:ec2::254",
        "0.0.0.0",
        "::",
        "0.1.2.3",
        "224.0.0.251",
        "ff02::fb",
        "255.255.255.255",
    ] {
        for target in [
            tcp(host, 80),
            Target::Udp {
                host: host.to_owned(),
                port: 80,
            },
        ] {
            let refused = reach.allows("owner", true, &target, now).unwrap_err();
            assert_eq!(refused.code, ErrorCode::Denied, "{host}");
        }
        // Nor can it be a service.
        let fleet = TestFleet::new(&["tower"]);
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        let text = format!("[[service]]\nname = \"a\"\nkind = \"tcp\"\ntarget = \"{host}:80\"\n");
        let store = reach_file(&fleet, &text);
        assert!(Reach::load(&store).unwrap().services.is_empty(), "{host}");
        assert!(says(&Reach::problems(&store), &["nobody may reach"]));
    }
    for host in ["127.0.0.1", "::1", "10.0.0.5", "192.0.2.1", "2001:db8::1"] {
        assert!(reach.allows("owner", true, &tcp(host, 80), now).is_ok());
    }
}

#[test]
fn a_mistake_in_reach_toml_gives_less_and_is_named() {
    let fleet = TestFleet::new(&["tower"]);
    let now = time(NOW);
    let may = |store: &ConfigStore, service: &str| {
        let reach = Reach::load(store).unwrap_or_default();
        let target = Target::Service(service.to_owned());
        reach.allows("observer", false, &target, now).is_ok()
    };
    let store = reach_file(&fleet, REACH);
    assert!(may(&store, "notes") && may(&store, "mirror"));
    let until = "until = \"2027-01-01T13:00:00Z\"";
    // What stands there, what somebody writes in its place, and the word that is named. Only the
    // entry itself is lost.
    for (right, wrong, word) in [
        (until, "untill = \"2027-01-01T13:00:00Z\"", "untill"),
        (until, "until = \"tomorrow\"", "tomorrow"),
        (until, "until = \"2027-01-01T13:00:00\"", "zone"),
        (until, "until = true", "until"),
        (until, "by = [\"anna\"]", "[[grant]] number 1"),
        (
            "principal = \"observer\"\nservice = \"notes\"",
            "service = \"notes\"",
            "principal",
        ),
        (
            "principal = \"observer\"\nservice = \"notes\"",
            "principal = \"\"\nservice = \"notes\"",
            "[[grant]] number 1",
        ),
        ("service = \"notes\"", "service = \"note\"", "\"note\""),
        (
            "host = \"notes.example\"",
            "hots = \"notes.example\"",
            "hots",
        ),
        ("kind = \"http\"", "kind = \"htpp\"", "htpp"),
        ("kind = \"http\"", "kind = \"udp\"", "host"),
        ("name = \"notes\" ", "name = \"My Notes\" ", "My Notes"),
        ("192.0.2.7:3000", "192.0.2.7", "192.0.2.7"),
        ("192.0.2.7:3000", "192.0.2.7:0", "192.0.2.7:0"),
        ("192.0.2.7:3000", "unix:notes.sock", "unix:notes.sock"),
        ("name = \"notes\" ", "", "name"),
    ] {
        let text = REACH.replacen(right, wrong, 1);
        assert_ne!(text, REACH, "{right}");
        let store = reach_file(&fleet, &text);
        assert!(!may(&store, "notes"), "{wrong:?} still grants it");
        assert!(may(&store, "mirror"), "{wrong:?} takes the other one too");
        let problems = Reach::problems(&store);
        assert!(says(&problems, &["reach.toml", word]), "{problems:?}");
    }
    // Outside the entries nobody knows what was meant, and nothing is granted.
    for (right, wrong, word) in [
        ("version = 1", "version = 2", "version"),
        ("version = 1", "versoin = 1", "versoin"),
        ("version = 1", "[principal]\na = 1", "principal"),
        ("[[grant]]\nprincipal", "[[grants]]\nprincipal", "grants"),
        ("[[service]]", "[[service]", "line 3"),
    ] {
        let store = reach_file(&fleet, &REACH.replacen(right, wrong, 1));
        assert!(!may(&store, "notes") && !may(&store, "mirror"), "{wrong}");
        assert!(Reach::load(&store).is_err());
        let problems = Reach::problems(&store);
        assert!(says(&problems, &["reach.toml", word]), "{problems:?}");
    }
    // Two of one name: which one was granted, nobody knows.
    let twice = REACH.replacen("name = \"mirror\"", "name = \"notes\"", 1);
    let store = reach_file(&fleet, &twice);
    assert!(!may(&store, "notes"));
    assert!(says(&Reach::problems(&store), &["notes", "several"]));
}

#[test]
fn a_change_of_reach_toml_leaves_everything_else_as_it_was() {
    let fleet = TestFleet::new(&["tower", "pi"]);
    let broken = "\n# Not finished.\n[[grant]]\nprincipal = \"observer\"\n";
    let store = reach_file(&fleet, &format!("{REACH}{broken}"));
    let file = fleet.paths("tower").config_file("reach.toml");
    let text = || std::fs::read_to_string(&file).unwrap();
    let before = text();
    // Nothing is written if nothing is different, and nothing if the change fails.
    Reach::edit(&store, |_| Ok(())).unwrap();
    let failed: Result<(), _> = Reach::edit(&store, |reach| {
        reach.services.clear();
        Err(legion_proto::ErrorBody::new(ErrorCode::Failed, "No."))
    });
    assert!(failed.is_err() && text() == before);

    let pi = fleet.key("pi");
    Reach::edit(&store, |reach| {
        reach.services.push(Service {
            name: "socket".to_owned(),
            target: Target::Unix("/run/notes.sock".to_owned()),
            kind: ServiceKind::Http,
            host: None,
        });
        reach.grants.push(ServiceGrant {
            principal: "operator".to_owned(),
            service: "socket".to_owned(),
            until: Some(time("2027-02-01T00:00:00Z")),
            by: vec![pi],
        });
        reach.grants[0].until = Some(time("2027-01-02T00:00:00Z"));
        Ok(())
    })
    .unwrap();
    let after = text();
    for kept in [
        "# What the kitchen sees.\n",
        "name = \"notes\" # by anna\n",
        "# For good.\n",
        broken,
    ] {
        assert!(after.contains(kept), "{kept:?} is gone:\n{after}");
    }
    let reach = Reach::load(&store).unwrap();
    assert_eq!((reach.services.len(), reach.grants.len()), (3, 3));
    assert_eq!(reach.grants[2].by, [pi]);
    assert_eq!(reach.grants[0].until, Some(time("2027-01-02T00:00:00Z")));
    assert!(after.contains(&format!("\"{pi}\"")), "{after}");

    // What no reader would understand is not written.
    for change in [
        |reach: &mut Reach| reach.services[0].name = "My notes".to_owned(),
        |reach: &mut Reach| reach.services[0].target = Target::Sshd,
        |reach: &mut Reach| reach.services[1].name = "notes".to_owned(),
        |reach: &mut Reach| reach.grants[0].by = vec![PeerKey([1; 32]); 9],
    ] {
        let refused = Reach::edit(&store, |reach| {
            change(reach);
            Ok(())
        });
        assert_eq!(refused.unwrap_err().code, ErrorCode::InvalidArgs);
        assert_eq!(text(), after);
    }
}

#[test]
fn a_grant_goes_out_of_the_file_when_it_is_over_or_its_maker_was_stolen() {
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let pi = fleet.key("pi");
    let store = reach_file(&fleet, REACH);
    Reach::edit(&store, |reach| {
        reach.grants[1].by = vec![pi];
        Ok(())
    })
    .unwrap();
    let tower = book(&fleet, "tower");
    let left = || Reach::load(&store).unwrap().grants.len();
    let end = |now: &str| Reach::drop_ended(&store, &tower, time(now)).unwrap();
    assert!(end(NOW).is_empty() && left() == 2);
    let gone = end("2027-01-01T13:00:00Z");
    assert!(gone.len() == 1 && gone[0].service == "notes" && left() == 1);
    // A clock that goes back does not bring it back.
    assert!(end(NOW).is_empty());
    assert!(
        Reach::load(&store)
            .unwrap()
            .granted("observer", time(NOW))
            .all(|service| service.name == "mirror")
    );
    tower.take(&fleet.change(&[remove(pi, false)])).unwrap();
    assert!(end(NOW).is_empty() && left() == 1);
    tower.take(&fleet.change(&[remove(pi, true)])).unwrap();
    assert_eq!(end(NOW).len(), 1);
    assert_eq!(left(), 0);
}

// ---- Guests ----

fn invited(name: &str, seed: u8, right: GuestRight) -> Guest {
    Guest {
        name: name.to_owned(),
        key: None,
        seed_key: PeerKey([seed; 32]),
        invite_until: time("2027-01-01T13:00:00Z"),
        right,
        relay: RELAY.to_owned(),
        until: time("2027-01-02T12:00:00Z"),
        by: Vec::new(),
        offered: None,
    }
}

fn to_notes() -> GuestRight {
    GuestRight::Service("notes".to_owned())
}

fn to_term(mode: Mode) -> GuestRight {
    GuestRight::Term {
        id: "t1".to_owned(),
        mode,
    }
}

/// Anna may see the notes and has used her line, bert has not used his for a terminal.
fn with_guests(fleet: &TestFleet) -> (ConfigStore, PeerBook) {
    let (store, book) = (reach_file(fleet, REACH), book(fleet, "tower"));
    let now = time(NOW);
    Guests::edit(&store, &book, |guests| {
        guests.invite(invited("anna", 0xa0, to_notes()), now)?;
        guests.invite(invited("bert", 0xb0, to_term(Mode::Control)), now)?;
        guests.claim(&PeerKey([0xa0; 32]), &PeerKey([0xa1; 32]), now)
    })
    .unwrap();
    (store, book)
}

#[test]
fn a_guest_comes_with_his_line_and_then_with_his_key() {
    let fleet = TestFleet::new(&["tower"]);
    let (store, book) = with_guests(&fleet);
    let now = time(NOW);
    assert!(Guests::problems(&store).is_empty());
    let guests = Guests::load(&store).unwrap();
    let [line, anna, bert] = [0xa0, 0xa1, 0xb0].map(|n| PeerKey([n; 32]));

    assert_eq!(guests.by_key(&anna, now).unwrap().name, "anna");
    assert_eq!(guests.by_key(&anna, now).unwrap().principal(), "guest:anna");
    // The key of an invitation opens no more than the invitation.
    assert!(guests.by_key(&line, now).is_none());
    assert_eq!(guests.by_seed(&line, now).unwrap().name, "anna");
    assert!(guests.by_seed(&anna, now).is_none());
    assert!(guests.by_seed(&bert, now).is_some());
    // An hour later the lines are over, and a day later the guest is.
    let (hour, day) = (time("2027-01-01T13:00:00Z"), time("2027-01-02T12:00:00Z"));
    assert!(guests.by_seed(&line, hour).is_none() && guests.by_seed(&bert, hour).is_none());
    assert!(guests.by_key(&anna, hour).is_some() && guests.by_key(&anna, day).is_none());
    assert!(guests.live(now) && guests.live(hour) && !guests.live(day));
    assert_eq!(guests.door_relay().as_deref(), Some(RELAY));

    // The relay lets through each key as long as it can be of use, and no longer.
    let seconds = |at: Timestamp| u64::try_from(at.as_second()).unwrap();
    let keys = |now| -> Vec<(PeerKey, u64)> {
        let keys = guests.until(now).into_iter();
        keys.map(|one| (one.key, one.until)).collect()
    };
    assert_eq!(
        keys(now),
        [
            (anna, seconds(day)),
            (line, seconds(hour)),
            (bert, seconds(hour))
        ]
    );
    assert_eq!(keys(hour), [(anna, seconds(day))]);
    assert!(keys(day).is_empty());

    let claim = |seed: PeerKey, key: PeerKey, now| {
        Guests::edit(&store, &book, |guests| guests.claim(&seed, &key, now))
    };
    // The same key gets the same answer once more, and nobody else one.
    assert_eq!(claim(line, anna, now).unwrap().name, "anna");
    let second = claim(line, PeerKey([0xa2; 32]), now).unwrap_err();
    assert_eq!(second.code, ErrorCode::Denied);
    assert!(claim(line, anna, hour).is_err());
    assert!(claim(PeerKey([0xcc; 32]), anna, now).is_err());

    let invite = |guest: Guest| {
        Guests::edit(&store, &book, |guests| guests.invite(guest, now)).map_err(|error| error.code)
    };
    assert_eq!(
        invite(invited("anna", 0xc0, to_notes())),
        Err(ErrorCode::Exists)
    );
    let late = Guest {
        invite_until: now,
        ..invited("carla", 0xc0, to_notes())
    };
    assert_eq!(invite(late), Err(ErrorCode::InvalidArgs));
    let elsewhere = Guest {
        relay: "https://other.example".to_owned(),
        ..invited("carla", 0xc0, to_notes())
    };
    assert_eq!(invite(elsewhere), Err(ErrorCode::Conflict));
    // There is an end, which leaves the relay room for other keys.
    let mut made = 2;
    let full = loop {
        let n = made;
        match invite(invited(&format!("guest-{n}"), n, to_notes())) {
            Ok(()) => made += 1,
            Err(code) => break code,
        }
    };
    assert_eq!((full, made), (ErrorCode::Busy, 28));

    let gone = Guests::edit(&store, &book, |guests| Ok(guests.remove("anna")));
    assert_eq!(gone.unwrap().unwrap().key, Some(anna));
    assert!(Guests::load(&store).unwrap().by_key(&anna, now).is_none());
}

#[test]
fn a_guest_has_his_right_as_long_as_it_is_the_one_he_came_with() {
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let (store, book) = with_guests(&fleet);
    let pi = fleet.key("pi");
    let now = time(NOW);
    Guests::edit(&store, &book, |guests| {
        guests.invite(
            Guest {
                by: vec![pi],
                ..invited("carla", 0xc0, to_notes())
            },
            now,
        )
    })
    .unwrap();
    let load = || Guests::load(&store).unwrap();
    let anna = Pinned::from_guest(&load().by_key(&PeerKey([0xa1; 32]), now).unwrap());
    let bert = Pinned::from_guest(&load().by_seed(&PeerKey([0xb0; 32]), now).unwrap());
    let carla = Pinned::from_guest(&load().by_seed(&PeerKey([0xc0; 32]), now).unwrap());
    let still = |who: &Pinned, now| load().still(who, &Reach::load(&store).unwrap(), now);
    assert!(still(&anna, now) && still(&bert, now) && still(&carla, now));

    // A change of his entry.
    let file = fleet.paths("tower").config_file("guests.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    for (from, to, who, expected) in [
        ("2027-01-02T12", "2027-03-02T12", &anna, true),
        ("2027-01-02T12", "2027-01-01T11", &anna, false),
        ("\"notes\"", "\"mirror\"", &anna, false),
        ("name = \"anna\"", "name = \"anne\"", &anna, false),
        ("name = \"bert\"", "name = \"bart\"", &anna, true),
        ("\"control\"", "\"watch\"", &anna, true),
        ("\"control\"", "\"watch\"", &bert, false),
        ("\"t1\"", "\"t2\"", &bert, false),
        ("a1a1a1", "a2a2a2", &anna, false),
        // Another invitation under the same name, which nobody has used.
        ("b0b0b0", "b2b2b2", &bert, false),
    ] {
        let other = text.replacen(from, to, 1);
        assert_ne!(other, text, "{from}");
        write(&file, &other);
        assert_eq!(still(who, now), expected, "{from} to {to}");
    }
    write(&file, &text);

    // The time passes.
    let (hour, day) = (time("2027-01-01T13:00:00Z"), time("2027-01-02T12:00:00Z"));
    assert!(still(&anna, hour) && !still(&anna, day));
    // He came with his line, and that is over before he has used it.
    assert!(!still(&bert, hour));

    // A change of the service.
    for (from, to, expected) in [
        ("192.0.2.7:3000", "192.0.2.7:3001", false),
        ("192.0.2.7:3000", "192.0.2.8:3000", false),
        (
            "kind = \"http\"\nhost = \"notes.example\"",
            "kind = \"tcp\"",
            false,
        ),
        ("name = \"notes\"", "name = \"other\"", false),
        ("[2001:db8::7]:873", "[2001:db8::8]:873", true),
        ("notes.example", "pad.example", true),
    ] {
        let other = REACH.replacen(from, to, 1);
        assert_ne!(other, REACH, "{from}");
        reach_file(&fleet, &other);
        assert_eq!(still(&anna, now), expected, "{from} to {to}");
        assert!(still(&bert, now), "a terminal has nothing to do with it");
    }
    reach_file(&fleet, REACH);

    // Who made the entry was stolen: the book knows, and the entry goes.
    let stolen = |who: &Pinned| book.stolen(&who.guest().unwrap().by);
    assert!(!stolen(&carla));
    book.take(&fleet.change(&[remove(pi, true)])).unwrap();
    assert!(stolen(&carla) && !stolen(&anna));
    let gone = Guests::drop_ended(&store, &book, now).unwrap();
    assert!(gone.len() == 1 && gone[0].name == "carla");
    assert!(!still(&carla, now) && still(&anna, now));
    // An hour later the line of bert is over as well.
    let gone = Guests::drop_ended(&store, &book, hour).unwrap();
    assert!(gone.len() == 1 && gone[0].name == "bert");
    assert!(Guests::drop_ended(&store, &book, hour).unwrap().is_empty());
    // No machine is a guest.
    let machine = Pinned::from_local(fleet.key("tower"), "tower", false);
    assert!(!still(&machine, now));
}

#[test]
fn a_key_that_stands_for_anything_else_can_be_no_guests() {
    let mut fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let relay = PeerKey([0x77; 32]);
    let nas = fleet.key("nas");
    fleet.change(&[
        phone("one"),
        remove(nas, false),
        Change::Relay {
            relay: Relay {
                url: RELAY.to_owned(),
                key: relay,
                quic_port: 7842,
            },
        },
    ]);
    fleet.give("tower");
    let (store, book) = with_guests(&fleet);
    let file = fleet.paths("tower").config_file("guests.toml");
    let text = std::fs::read(&file).unwrap();
    let now = time(NOW);
    let door = |name: &str| entry(&fleet, name).door.unwrap();
    for (key, whose) in [
        (fleet.key("tower"), "this machine"),
        (door("tower"), "the guest door of this machine"),
        (fleet.key("pi"), "the machine pi"),
        (door("pi"), "the guest door of pi"),
        (PHONE, "the phone"),
        (relay, "the relay"),
        (nas, "removed"),
        // Another guest, and the line that somebody else still holds.
        (PeerKey([0xa1; 32]), "the guest anna"),
        (PeerKey([0xa0; 32]), "the guest anna"),
    ] {
        let as_line = Guests::edit(&store, &book, |guests| {
            let guest = Guest {
                seed_key: key,
                ..invited("carla", 0xc0, to_notes())
            };
            guests.invite(guest, now)
        });
        let as_his_own = Guests::edit(&store, &book, |guests| {
            guests.claim(&PeerKey([0xb0; 32]), &key, now).map(|_| ())
        });
        for refused in [as_line, as_his_own] {
            let error = refused.unwrap_err();
            assert_eq!(error.code, ErrorCode::Denied, "{whose}");
            assert!(error.message.contains(whose), "{whose}: {error:?}");
        }
        assert_eq!(std::fs::read(&file).unwrap(), text, "{whose}");
    }
    // His own line is no key of his either.
    let own = Guests::edit(&store, &book, |guests| {
        let line = PeerKey([0xb0; 32]);
        guests.claim(&line, &line, now)
    });
    assert!(own.unwrap_err().message.contains("the invitation of bert"));
    assert_eq!(std::fs::read(&file).unwrap(), text);
}

#[test]
fn a_mistake_in_guests_toml_lets_nobody_in_by_it_and_is_named() {
    let fleet = TestFleet::new(&["tower"]);
    let (store, _) = with_guests(&fleet);
    let file = fleet.paths("tower").config_file("guests.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    let now = time(NOW);
    let (anna, bert) = (PeerKey([0xa1; 32]), PeerKey([0xb0; 32]));
    let may = || {
        let guests = Guests::load(&store).unwrap_or_default();
        (
            guests.by_key(&anna, now).is_some(),
            guests.by_seed(&bert, now).is_some(),
        )
    };
    assert_eq!(may(), (true, true));
    let until = "until = \"2027-01-02T12:00:00Z\"";
    for (right, wrong, word, left) in [
        // Only the entry itself.
        (until, "untill = \"2027-01-02T12:00:00Z\"", "untill", true),
        (until, "until = \"soon\"", "soon", true),
        ("service = \"notes\"\n", "", "neither a service", true),
        ("service = \"notes\"", "service = \"\"", "no name", true),
        ("service = ", "servcie = ", "servcie", true),
        ("name = \"anna\"", "name = \"Anna B\"", "Anna B", true),
        ("key = \"a1a1", "key = \"a1", "key", true),
        ("relay = \"https://relay.example\"\n", "", "relay", true),
        // Both, since nobody knows which one is meant.
        ("name = \"anna\"", "name = \"bert\"", "several", false),
        // All, because the file says something that nobody knows.
        ("version = 1", "version = 2", "version", false),
        ("version = 1", "[guests]\na = 1", "guests", false),
        ("[[guest]]", "[[guest]", "line 3", false),
        ("[[guest]]", "[guest]", "guest", false),
    ] {
        let other = text.replacen(right, wrong, 1);
        assert_ne!(other, text, "{right}");
        write(&file, &other);
        assert_eq!(may(), (false, left), "{wrong:?}");
        let problems = Guests::problems(&store);
        assert!(says(&problems, &["guests.toml", word]), "{problems:?}");
    }
    for (right, wrong, word) in [
        ("mode = \"control\"\n", "", "mode"),
        ("mode = \"control\"", "mode = \"steer\"", "steer"),
        (
            "term = \"t1\"",
            "term = \"t1\"\nservice = \"notes\"",
            "alone",
        ),
    ] {
        let other = text.replacen(right, wrong, 1);
        assert_ne!(other, text, "{right}");
        write(&file, &other);
        assert_eq!(may(), (true, false), "{wrong:?}");
        let problems = Guests::problems(&store);
        assert!(says(&problems, &["guests.toml", word]), "{problems:?}");
    }
    // One key in two entries: whose right it has, nobody knows.
    write(&file, &text.replace(&"b0".repeat(32), &"a1".repeat(32)));
    assert!(!may().0);
    assert!(says(&Guests::problems(&store), &["anna", "twice"]));
    // Two relays: the door can be at one.
    write(&file, &text.replacen(RELAY, "https://other.example", 1));
    assert_eq!(Guests::load(&store).unwrap().door_relay(), None);
    assert!(says(&Guests::problems(&store), &["several relays"]));
}

#[test]
fn guests_of_several_relays_can_be_taken_out_one_by_one() {
    let fleet = TestFleet::new(&["tower"]);
    let (store, book) = with_guests(&fleet);
    let now = time(NOW);
    let invite = |name: &str, seed: u8, relay: &str| {
        let guest = Guest {
            relay: relay.to_owned(),
            ..invited(name, seed, to_notes())
        };
        Guests::edit(&store, &book, |guests| guests.invite(guest, now))
    };
    let take_out = |name: &str| {
        let gone = Guests::edit(&store, &book, |guests| Ok(guests.remove(name)));
        assert_eq!(gone.unwrap().unwrap().name, name);
    };
    let door = || Guests::load(&store).unwrap().door_relay();
    let (first, second) = ("https://one.example", "https://two.example");
    invite("carla", 0xc0, RELAY).unwrap();
    // No change of ours names a second relay.
    let error = invite("dora", 0xd0, first).unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(door().as_deref(), Some(RELAY));

    // A person does, and now nobody is let in.
    let file = fleet.paths("tower").config_file("guests.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    let three = text.replacen(RELAY, first, 1).replacen(RELAY, second, 1);
    assert_eq!(three.matches(RELAY).count(), 1, "{three}");
    write(&file, &three);
    assert_eq!(door(), None);
    // Whoever is invited now would get a line that leads nowhere, whichever relay it names.
    for relay in [RELAY, first, "https://three.example"] {
        let error = invite("dora", 0xd0, relay).unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict, "{relay}");
        assert!(error.hint.unwrap().contains("remove"), "{relay}");
    }
    // One who is there may get the relay of another, but not one more.
    let moved = |name: &str, relay: &str| {
        Guests::edit(&store, &book, |guests| {
            let mut guest = guests.remove(name).unwrap();
            guest.relay = relay.to_owned();
            guests.invite(guest, now)
        })
    };
    let error = moved("anna", "https://three.example").unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), three);
    moved("anna", second).unwrap();
    assert_eq!(door(), None);

    write(&file, &three);
    take_out("anna");
    assert_eq!(door(), None);
    take_out("bert");
    assert_eq!(door().as_deref(), Some(RELAY));
    assert!(Guests::problems(&store).is_empty());
    take_out("carla");
    assert!(Guests::load(&store).unwrap().all().is_empty());

    // So can those whose time is over, or a clock that goes back would bring them back.
    let over = "until = \"2026-12-31T12:00:00Z\"";
    let ended = three.replacen("until = \"2027-01-02T12:00:00Z\"", over, 1);
    assert_ne!(ended, three);
    write(&file, &ended);
    let dropped = Guests::drop_ended(&store, &book, now).unwrap();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].name, "anna");
    assert_eq!(Guests::load(&store).unwrap().all().len(), 2);
}

// ---- Who can read the files ----

/// Lets every account read a folder, and on Windows and macOS all that is made in it too.
fn hand_on(folder: &Path) {
    #[cfg(windows)]
    let done = std::process::Command::new("icacls")
        .arg(folder)
        .args(["/grant", "*S-1-1-0:(OI)(CI)(M)"])
        .output();
    #[cfg(target_os = "macos")]
    let done = std::process::Command::new("/bin/chmod")
        .arg("+a")
        .arg("everyone allow read,execute,list,search,file_inherit,directory_inherit")
        .arg(folder)
        .output();
    #[cfg(not(any(windows, target_os = "macos")))]
    let done = std::process::Command::new("chmod")
        .arg("755")
        .arg(folder)
        .output();
    let done = done.unwrap();
    assert!(done.status.success(), "{done:?}");
}

fn open_folder(folder: &Path) -> std::fs::File {
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // `FILE_FLAG_BACKUP_SEMANTICS`, without which no folder can be opened.
        open.custom_flags(0x0200_0000);
    }
    open.open(folder).unwrap()
}

#[test]
fn every_file_about_trust_is_for_this_account_alone() {
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let paths = fleet.paths("tower");
    // A machine as it is after the first start, where legion itself has made every file.
    // It lies where everybody may read, and the folder there hands that on to all that is made in it.
    let wide = paths.explicit_home().unwrap().join("wide");
    std::fs::create_dir(&wide).unwrap();
    hand_on(&wide);
    let home = wide.join("fresh");
    let fresh = Paths::under(&home);
    let store = ConfigStore::new(fresh.config_dir());
    let key = MachineKey::load_or_create(&fresh).unwrap();
    let machine = Machine {
        key: key.public(),
        name: "fresh".to_owned(),
        door: Some(PeerKey::from_seed(&key.door())),
        ..entry(&fleet, "pi")
    };
    fleet.change(&[add(machine)]);
    let book = PeerBook::open(&fresh);
    book.adopt(&fleet.fleet(), fleet.signed(), false, &[], Door::Ssh)
        .unwrap();
    MeshFile::write_default_if_new(&fresh, &store).unwrap();
    Reach::edit(&store, |reach| {
        reach.services.push(Service {
            name: "notes".to_owned(),
            target: tcp("127.0.0.1", 3000),
            kind: ServiceKind::Http,
            host: None,
        });
        Ok(())
    })
    .unwrap();
    Guests::edit(&store, &book, |guests| {
        guests.invite(invited("anna", 0xa0, to_notes()), time(NOW))
    })
    .unwrap();
    assert!(book.problems().is_empty(), "{:?}", book.problems());

    let files = [
        fresh.state_dir().join("mesh/key"),
        fresh.state_dir().join("mesh/fleet.json"),
        fresh.state_dir().join("mesh/fleet.lock"),
        fresh.state_dir().join("mesh/mesh.good.toml"),
        fresh.config_file("mesh.toml"),
        fresh.config_file("reach.toml"),
        fresh.config_file("guests.toml"),
    ];
    for file in &files {
        let open = std::fs::File::open(file).unwrap();
        let others = legion_os::private::open_to_others(&open).unwrap();
        assert_eq!(others, None, "{}", file.display());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = open.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
    }
    let folders = [
        home,
        fresh.state_dir().to_owned(),
        fresh.state_dir().join("mesh"),
        fresh.config_dir().to_owned(),
    ];
    for folder in &folders {
        let open = open_folder(folder);
        let others = legion_os::private::open_to_others(&open).unwrap();
        assert_eq!(others, None, "{}", folder.display());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = open.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", folder.display());
        }
    }

    // One that somebody has opened to others is for this account alone again once it is written.
    let guests = fresh.config_file("guests.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wide = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(&guests, wide).unwrap();
    }
    #[cfg(windows)]
    {
        let text = std::fs::read(&guests).unwrap();
        std::fs::remove_file(&guests).unwrap();
        std::fs::write(&guests, text).unwrap();
    }
    Guests::edit(&store, &book, |guests| Ok(guests.remove("anna"))).unwrap();
    let open = std::fs::File::open(&guests).unwrap();
    assert_eq!(legion_os::private::open_to_others(&open).unwrap(), None);
}

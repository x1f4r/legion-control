//! The signed list of a fleet: what passes, which of two counts, and how the next one comes about.

#![allow(clippy::unwrap_used, clippy::panic)]

use legion_wire::fleet_code::FleetCode;
use legion_wire::peers::{
    Change, FleetList, KeyUntil, ListError, MAX_ANSWERED, MAX_LIST, MAX_MACHINES, MAX_PHONES,
    MAX_RELAYS, MAX_REMOVED, MAX_SSH, Machine, Phone, Rank, Relay, RelayList, RelayText, Removed,
    Request, SignedList,
};
use legion_wire::{PeerKey, canonical, sign};
use serde_json::{Value, json};

/// A fixed code, and the secret half of the key that follows from it. Both were worked out by
/// another program, as was everything in [`golden`].
const CODE: &str = "1110-03RY-5MY4-PPK9-F23S-D9DM-RF93-Z7XZ";
const SEED: &str = "a9312d87beead7f5e34b1f7552a88e407c0cc65b4c8f3a4877ecc3bf5a59b10e";
const LIST: &str = "legion fleet list v1";
const RELAY: &str = "legion fleet relay v1";

fn code() -> FleetCode {
    FleetCode::parse(CODE).unwrap()
}

fn fleet() -> PeerKey {
    code().key().public()
}

fn seed() -> [u8; 32] {
    SEED.parse::<PeerKey>().unwrap().0
}

fn key(number: u8) -> PeerKey {
    PeerKey::from_seed(&[number; 32])
}

/// Any key that no other number gives. Nobody has its secret half.
fn plain_key(number: usize) -> PeerKey {
    PeerKey(*blake3_of(&number.to_le_bytes()).as_bytes())
}

fn blake3_of(bytes: &[u8]) -> blake3::Hash {
    blake3::hash(bytes)
}

fn machine(key: PeerKey, name: &str) -> Machine {
    Machine {
        key,
        name: name.to_owned(),
        system: None,
        principal: "owner".to_owned(),
        door: None,
        addrs: Vec::new(),
        requires: Vec::new(),
    }
}

fn phone(key: PeerKey, name: &str, pairing: &str) -> Phone {
    Phone {
        key,
        name: name.to_owned(),
        pairing: pairing.to_owned(),
        requires: Vec::new(),
    }
}

fn relay(key: PeerKey, url: &str) -> Relay {
    Relay {
        url: url.to_owned(),
        key,
        quic_port: 7842,
    }
}

fn removed(key: PeerKey, name: &str) -> Removed {
    Removed {
        key,
        pairing: None,
        name: name.to_owned(),
        at: "2027-01-01T12:06:00Z".to_owned(),
        stolen: false,
        ssh: Vec::new(),
    }
}

fn empty(n: u64) -> FleetList {
    FleetList {
        v: 1,
        n,
        fleet: fleet(),
        at: String::new(),
        on: String::new(),
        machines: Vec::new(),
        phones: Vec::new(),
        relays: Vec::new(),
        removed: Vec::new(),
        answered: Vec::new(),
    }
}

/// The list of the golden file.
fn list() -> FleetList {
    FleetList {
        at: "2027-01-01T12:06:00Z".to_owned(),
        on: "tower".to_owned(),
        machines: vec![
            Machine {
                system: Some("linux".to_owned()),
                door: Some(key(2)),
                addrs: vec!["tower.example:41414".to_owned()],
                ..machine(key(1), "tower")
            },
            Machine {
                principal: "helper".to_owned(),
                door: Some(key(4)),
                ..machine(key(3), "pi")
            },
        ],
        phones: vec![phone(key(5), "phone", "4f2a")],
        relays: vec![relay(key(6), "https://relay.example")],
        removed: vec![Removed {
            stolen: true,
            ssh: vec!["ssh-ed25519 AAAA me@laptop".to_owned()],
            ..removed(key(7), "laptop")
        }],
        answered: vec!["00112233445566ff".to_owned()],
        ..empty(18)
    }
}

fn owner(principal: &str) -> bool {
    principal == "owner"
}

fn signed(list: &FleetList) -> SignedList {
    code().key().sign(list, &owner).unwrap()
}

/// Signs any texts with the key of the fleet, also such as no legion would sign.
fn by_hand(list: &str, relay: &str) -> SignedList {
    let sign = |label: &str, text: &str| {
        let signature = sign(&seed(), label, text.as_bytes());
        signature.map(|byte| format!("{byte:02x}")).concat()
    };
    SignedList {
        v: 1,
        sig: sign(LIST, list),
        relay_sig: sign(RELAY, relay),
        list: list.to_owned(),
        relay: relay.to_owned(),
    }
}

/// The text for the relays that belongs to this text of a list, with the number `n`.
fn relay_text(list: &str, n: u64) -> String {
    let hash = blake3_of(list.as_bytes()).to_hex().to_string();
    json!({"v": 1, "n": n, "fleet": fleet(), "list": hash, "keys": []}).to_string()
}

/// A [`SignedList`] as it lies in a file, made by a program that shares nothing with this crate.
fn golden() -> &'static str {
    include_str!("golden/fleet-list.json").trim_end()
}

#[test]
fn a_list_is_signed_as_another_program_signs_it() {
    assert_eq!(PeerKey::from_seed(&seed()), fleet());
    assert_eq!(
        fleet().to_string(),
        "7e6805e979d59c3a10372c57789c910f40a8a12e1b717cbca8f3f7e276299901"
    );
    let signed = signed(&list());
    assert_eq!(serde_json::to_string(&signed).unwrap(), golden());
    let read: SignedList = serde_json::from_str(golden()).unwrap();
    let (open, rank) = read.open(&fleet()).unwrap();
    assert_eq!(open, list());
    assert_eq!(rank.n, 18);
    assert_eq!(rank.hash, *blake3_of(read.list.as_bytes()).as_bytes());
    assert_eq!(read.rev(), "b2acee8c3aef6d18");
}

/// Changes every byte of a text to another one that JSON can hold there.
fn each_byte_changed(text: &str) -> impl Iterator<Item = String> {
    (0..text.len()).map(move |at| {
        let mut bytes = text.as_bytes().to_vec();
        bytes[at] = if bytes[at] == b'1' { b'2' } else { b'1' };
        String::from_utf8(bytes).unwrap()
    })
}

#[test]
fn one_changed_byte_fails() {
    let good = signed(&list());
    let fleet = fleet();
    for list in each_byte_changed(&good.list) {
        let changed = SignedList {
            list,
            ..good.clone()
        };
        // Also if the changed byte is one of the key of the fleet in it.
        assert_eq!(changed.open(&fleet), Err(ListError::Signature));
    }
    for relay in each_byte_changed(&good.relay) {
        let changed = SignedList {
            relay,
            ..good.clone()
        };
        assert_eq!(changed.open(&fleet), Err(ListError::Signature));
    }
    for sig in each_byte_changed(&good.sig) {
        let changed = SignedList {
            sig,
            ..good.clone()
        };
        assert_eq!(changed.open(&fleet), Err(ListError::Signature));
    }
    for relay_sig in each_byte_changed(&good.relay_sig) {
        let changed = SignedList {
            relay_sig,
            ..good.clone()
        };
        assert_eq!(changed.open(&fleet), Err(ListError::Signature));
    }
    for v in [0, 2, 3, u32::MAX] {
        assert!(SignedList { v, ..good.clone() }.open(&fleet).is_err());
    }
}

#[test]
fn a_signature_of_one_text_is_none_of_the_other() {
    let good = signed(&list());
    let as_list = SignedList {
        list: good.relay.clone(),
        sig: good.relay_sig.clone(),
        ..good.clone()
    };
    assert_eq!(as_list.open(&fleet()), Err(ListError::Signature));
    let as_relay = SignedList {
        relay: good.list.clone(),
        relay_sig: good.sig.clone(),
        ..good.clone()
    };
    assert_eq!(as_relay.open(&fleet()), Err(ListError::Signature));
    let at_relay = RelayList {
        v: 1,
        relay: good.list,
        relay_sig: good.sig,
        until: Vec::new(),
    };
    assert_eq!(at_relay.open(&fleet()), Err(ListError::Signature));
}

#[test]
fn another_fleet_a_big_text_and_a_newer_one_are_told_apart() {
    let good = signed(&list());
    let other = FleetCode::new().unwrap().key();
    assert_eq!(good.open(&other.public()), Err(ListError::OtherFleet));
    // A text that only says that it is of another fleet was changed on its way.
    let claims = SignedList {
        list: good.list.replace(&fleet().to_string(), &key(9).to_string()),
        ..good.clone()
    };
    assert_eq!(claims.open(&fleet()), Err(ListError::Signature));
    // Signed by this fleet, and about another one.
    let about = by_hand(
        &good.list.replace(&fleet().to_string(), &key(9).to_string()),
        &good.relay,
    );
    assert_eq!(about.open(&fleet()), Err(ListError::OtherFleet));

    let big = format!("{}{}", good.list, " ".repeat(MAX_LIST));
    let relay = relay_text(&big, 18);
    assert_eq!(
        by_hand(&big, &relay).open(&fleet()),
        Err(ListError::TooBig),
        "although its signature is good"
    );
    let just = format!("{}{}", good.list, " ".repeat(MAX_LIST - good.list.len()));
    assert!(
        by_hand(&just, &relay_text(&just, 18))
            .open(&fleet())
            .is_ok()
    );
    let big = format!("{}{}", good.relay, " ".repeat(MAX_LIST));
    assert_eq!(
        by_hand(&good.list, &big).open(&fleet()),
        Err(ListError::TooBig)
    );

    let newer = SignedList {
        v: 2,
        ..good.clone()
    };
    assert_eq!(newer.open(&fleet()), Err(ListError::Newer));
    let newer = RelayList {
        v: 2,
        relay: good.relay,
        relay_sig: good.relay_sig,
        until: Vec::new(),
    };
    assert_eq!(newer.open(&fleet()), Err(ListError::Newer));
}

/// Whoever has the code may have signed it with a program of his own, so what it says is checked where
/// it is taken, and not only where it is made.
#[test]
fn a_signature_makes_no_bad_list_good() {
    let as_signed = |list: &FleetList| {
        let text = serde_json::to_string(list).unwrap();
        by_hand(&text, &relay_text(&text, list.n)).open(&fleet())
    };
    assert_eq!(as_signed(&list()).unwrap().0, list());
    for bad in [
        FleetList {
            machines: vec![machine(key(7), "laptop")],
            ..list()
        },
        FleetList {
            machines: vec![machine(key(1), "tower"), machine(key(1), "pi")],
            ..list()
        },
        FleetList {
            machines: vec![machine(key(1), "tower\u{1b}[2K")],
            ..list()
        },
        FleetList {
            phones: (0..=MAX_PHONES)
                .map(|number| phone(plain_key(number), "phone", "4f2a"))
                .collect(),
            ..list()
        },
    ] {
        let why = bad.check().unwrap_err();
        assert!(matches!(why, ListError::Bad(_)), "{why:?}");
        assert_eq!(as_signed(&bad), Err(why));
    }
}

#[test]
fn a_text_for_relays_belongs_to_one_list() {
    let eighteen = signed(&list());
    let other = FleetList {
        on: "pi".to_owned(),
        ..list()
    };
    let same_number = signed(&other);
    let next = signed(&FleetList { n: 19, ..list() });
    for stranger in [&same_number, &next] {
        let mixed = SignedList {
            relay: stranger.relay.clone(),
            relay_sig: stranger.relay_sig.clone(),
            ..eighteen.clone()
        };
        assert!(
            matches!(mixed.open(&fleet()), Err(ListError::Bad(_))),
            "both texts are signed, and still no list"
        );
    }
    // Only the number differs.
    let mixed = by_hand(&eighteen.list, &relay_text(&eighteen.list, 19));
    assert!(matches!(mixed.open(&fleet()), Err(ListError::Bad(_))));
    let right = by_hand(&eighteen.list, &relay_text(&eighteen.list, 18));
    assert!(right.open(&fleet()).is_ok());
}

/// Numbers that look random and are the same in each run.
struct Random(u64);

impl Random {
    fn below(&mut self, most: u64) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ mixed >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
        (mixed ^ mixed >> 31) % most
    }
}

#[test]
fn of_two_lists_exactly_one_wins_whoever_asks() {
    let mut random = Random(7);
    let fleet_key = code().key();
    let ranks: Vec<(Rank, Rank)> = (0..1000)
        .map(|index| {
            let list = FleetList {
                // Often the same number, as after two signatures at once.
                n: 1 + random.below(20),
                on: format!("m{index}"),
                machines: vec![machine(plain_key(index), "tower")],
                ..empty(0)
            };
            let signed = fleet_key.sign(&list, &owner).unwrap();
            let for_relay = RelayList {
                v: 1,
                relay: signed.relay.clone(),
                relay_sig: signed.relay_sig.clone(),
                until: Vec::new(),
            };
            let at_machine = signed.open(&fleet_key.public()).unwrap().1;
            let at_relay = for_relay.open(&fleet_key.public()).unwrap().1;
            (at_machine, at_relay)
        })
        .collect();
    let mut same_number = 0;
    for (index, (one, one_at_relay)) in ranks.iter().enumerate() {
        for (two, two_at_relay) in &ranks[index + 1..] {
            assert!((one > two) != (two > one), "{one:?} {two:?}");
            assert_eq!(one > two, one_at_relay > two_at_relay);
            if one.n == two.n {
                same_number += 1;
                assert_eq!(one > two, one.hash > two.hash);
            } else {
                assert_eq!(one > two, one.n > two.n);
            }
        }
    }
    assert!(same_number > 10_000, "{same_number}");
    // Whatever the order in which they arrive, one is left.
    let last = ranks.iter().map(|ranks| ranks.0).reduce(Rank::max);
    let back = ranks.iter().rev().map(|ranks| ranks.0).reduce(Rank::max);
    assert_eq!(last, back);
}

fn refused(list: &FleetList) -> String {
    match list.check() {
        Err(ListError::Bad(why)) => why,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_key_stands_in_a_list_once() {
    assert_eq!(list().check(), Ok(()));
    let taken = key(1);
    let twice = [
        FleetList {
            machines: vec![machine(taken, "tower"), machine(taken, "pi")],
            ..list()
        },
        FleetList {
            machines: vec![
                machine(taken, "tower"),
                Machine {
                    door: Some(taken),
                    ..machine(key(3), "pi")
                },
            ],
            ..list()
        },
        FleetList {
            machines: vec![Machine {
                door: Some(taken),
                ..machine(taken, "tower")
            }],
            ..list()
        },
        FleetList {
            phones: vec![phone(taken, "phone", "4f2a")],
            ..list()
        },
        FleetList {
            relays: vec![relay(taken, "https://relay.example")],
            ..list()
        },
    ];
    for list in twice {
        let why = refused(&list);
        assert!(why.contains("there twice"), "{why}");
    }
    let door = FleetList {
        removed: vec![removed(key(2), "tower")],
        ..list()
    };
    for list in [
        FleetList {
            removed: vec![removed(taken, "laptop")],
            ..list()
        },
        door,
        FleetList {
            removed: vec![removed(key(5), "phone")],
            ..list()
        },
        FleetList {
            removed: vec![Removed {
                pairing: Some("4f2a".to_owned()),
                ..removed(key(5), "phone")
            }],
            ..list()
        },
        FleetList {
            removed: vec![Removed {
                pairing: Some("0000".to_owned()),
                stolen: true,
                ..removed(key(5), "phone")
            }],
            ..list()
        },
        FleetList {
            removed: vec![removed(key(6), "relay")],
            ..list()
        },
    ] {
        let why = refused(&list);
        assert!(why.contains("was removed from this fleet"), "{why}");
    }
    // The same phone with another pairing is a new one.
    let again = FleetList {
        removed: vec![Removed {
            pairing: Some("0000".to_owned()),
            ..removed(key(5), "phone")
        }],
        ..list()
    };
    assert_eq!(again.check(), Ok(()));
    let twice = FleetList {
        removed: vec![removed(key(7), "laptop"), removed(key(7), "laptop")],
        ..list()
    };
    assert!(refused(&twice).contains("removed twice"));
}

#[test]
fn a_name_stands_for_one_system() {
    let with = |one: Option<&str>, two: Option<&str>| FleetList {
        machines: [(1, one), (3, two)]
            .map(|(number, system)| Machine {
                system: system.map(str::to_owned),
                ..machine(key(number), "tower")
            })
            .to_vec(),
        ..list()
    };
    assert_eq!(with(Some("linux"), Some("windows")).check(), Ok(()));
    for same in [with(None, None), with(Some("linux"), Some("linux"))] {
        assert!(refused(&same).contains("two machines tower"));
    }

    let long = "a".repeat(64);
    for name in ["tower", "0", "a-b_c", &long[1..]] {
        let named = FleetList {
            machines: vec![machine(key(1), name)],
            phones: vec![phone(key(5), name, "4f2a")],
            ..list()
        };
        assert_eq!(named.check(), Ok(()), "{name}");
    }
    for name in [
        "",
        "-a",
        "_a",
        "Tower",
        "a b",
        "a.b",
        "a\n",
        "caf\u{e9}",
        "a/b",
        "../a",
        &long,
    ] {
        for list in [
            FleetList {
                machines: vec![machine(key(1), name)],
                ..list()
            },
            FleetList {
                machines: vec![Machine {
                    system: Some(name.to_owned()),
                    ..machine(key(1), "tower")
                }],
                ..list()
            },
            FleetList {
                phones: vec![phone(key(5), name, "4f2a")],
                ..list()
            },
            FleetList {
                removed: vec![removed(key(7), name)],
                ..list()
            },
        ] {
            let why = refused(&list);
            // What a stranger wrote is shown without what it does to a terminal.
            assert!(!why.contains('\n'), "{why:?}");
        }
    }
    // `all` is every machine, wherever a name is asked for.
    refused(&FleetList {
        machines: vec![machine(key(1), "all")],
        ..list()
    });
}

#[test]
fn a_list_holds_nothing_that_is_not_what_it_says() {
    let good = machine(key(1), "tower");
    for (field, value) in [
        ("principal", json!("")),
        ("principal", json!("a b")),
        ("addrs", json!(["tower.example"])),
        ("addrs", json!(["tower.example:0"])),
        ("addrs", json!([":41414"])),
        ("addrs", json!(["tower example:41414"])),
        ("addrs", json!(["192.0.2.10:41414", "192.0.2.10:\u{1b}"])),
        ("requires", json!([""])),
        ("requires", json!(["a\u{7}"])),
    ] {
        let mut machine = serde_json::to_value(&good).unwrap();
        machine[field] = value.clone();
        let list = FleetList {
            machines: vec![serde_json::from_value(machine).unwrap()],
            ..list()
        };
        assert!(list.check().is_err(), "{field} {value}");
    }
    for url in [
        "",
        "relay.example",
        "ftp://relay.example",
        "https://",
        "https:///a",
        "https://relay.example/ a",
    ] {
        let list = FleetList {
            relays: vec![relay(key(6), url)],
            ..list()
        };
        assert!(list.check().is_err(), "{url}");
    }
    for list in [
        FleetList {
            relays: vec![Relay {
                quic_port: 0,
                ..relay(key(6), "https://relay.example")
            }],
            ..list()
        },
        FleetList {
            relays: vec![
                relay(key(6), "https://relay.example"),
                relay(key(8), "https://relay.example"),
            ],
            ..list()
        },
        FleetList {
            phones: vec![phone(key(5), "phone", "")],
            ..list()
        },
        FleetList {
            phones: vec![phone(key(5), "phone", "a b")],
            ..list()
        },
        FleetList {
            answered: vec!["0011".to_owned()],
            ..list()
        },
        FleetList {
            at: "a\nb".to_owned(),
            ..list()
        },
        FleetList {
            on: "\u{1b}[2J".to_owned(),
            ..list()
        },
        FleetList {
            removed: vec![Removed {
                ssh: vec!["ssh-ed25519 AAAA\nssh-ed25519 BBBB".to_owned()],
                ..removed(key(7), "laptop")
            }],
            ..list()
        },
        FleetList { n: 0, ..list() },
        FleetList { v: 0, ..list() },
    ] {
        assert!(list.check().is_err(), "{list:?}");
    }
}

#[test]
fn every_limit_holds_and_one_more_does_not() {
    let list_with = |count: usize, put: &dyn Fn(&mut FleetList, usize)| {
        let mut list = empty(1);
        for index in 0..count {
            put(&mut list, index);
        }
        list
    };
    type Put = fn(&mut FleetList, usize);
    let limits: [(usize, Put); 6] = [
        (MAX_MACHINES, |list, index| {
            list.machines
                .push(machine(plain_key(index), &format!("m{index}")));
        }),
        (MAX_PHONES, |list, index| {
            list.phones
                .push(phone(plain_key(index), &format!("m{index}"), "4f2a"));
        }),
        (MAX_RELAYS, |list, index| {
            list.relays.push(relay(
                plain_key(index),
                &format!("https://relay{index}.example"),
            ));
        }),
        (MAX_REMOVED, |list, index| {
            list.removed.push(removed(plain_key(index), "laptop"));
        }),
        (MAX_ANSWERED, |list, index| {
            list.answered.push(format!("{index:016x}"));
        }),
        (MAX_SSH, |list, index| {
            if index == 0 {
                list.removed.push(removed(key(7), "laptop"));
            }
            list.removed[0].ssh.push(format!("ssh-ed25519 {index}"));
        }),
    ];
    for (most, put) in limits {
        assert_eq!(list_with(most, &put).check(), Ok(()), "{most}");
        let why = refused(&list_with(most + 1, &put));
        assert!(why.contains(&most.to_string()), "{why}");
    }
    // Within every count, and still too much in all.
    let big = list_with(MAX_MACHINES, &|list, index| {
        list.machines.push(Machine {
            addrs: vec![format!("{}.example:41414", "a".repeat(280)); 2],
            ..machine(plain_key(index), &format!("m{index}"))
        });
    });
    assert_eq!(big.check(), Err(ListError::TooBig));
    assert!(matches!(
        code().key().sign(&big, &owner),
        Err(ListError::TooBig)
    ));
}

const AT: &str = "2027-01-02T08:00:00Z";

fn next(list: &FleetList, changes: &[Change]) -> Result<FleetList, ListError> {
    let next = list.next(changes, &[], AT, "pi")?;
    assert_eq!((next.n, next.fleet), (list.n + 1, list.fleet));
    assert_eq!((&*next.at, &*next.on), (AT, "pi"));
    Ok(next)
}

fn remove(key: PeerKey) -> Change {
    Change::Remove {
        key,
        pairing: None,
        stolen: false,
        ssh: Vec::new(),
    }
}

fn add(machine: Machine) -> Change {
    Change::Add {
        machine,
        replaces: None,
    }
}

#[test]
fn every_change_makes_the_next_list() {
    let old = list();
    let new = next(&old, &[add(machine(key(10), "studio"))]).unwrap();
    assert_eq!(new.machines.len(), 3);
    assert_eq!(new.machines[2], machine(key(10), "studio"));
    assert_eq!((&new.phones, &new.removed), (&old.phones, &old.removed));
    // Asked for once more, the newer entry counts.
    let helper = Machine {
        principal: "helper".to_owned(),
        ..machine(key(10), "studio")
    };
    let again = next(&new, &[add(helper.clone())]).unwrap();
    assert_eq!(again.machines[2..], [helper]);

    let new = next(
        &old,
        &[Change::AddPhone {
            phone: phone(key(5), "phone", "9999"),
        }],
    )
    .unwrap();
    assert_eq!(new.phones, [phone(key(5), "phone", "9999")]);

    let set = |principal: Option<&str>, name: Option<&str>, addrs: Option<&str>| Change::Set {
        key: key(1),
        principal: principal.map(str::to_owned),
        name: name.map(str::to_owned),
        addrs: addrs.map(|addr| vec![addr.to_owned()]),
    };
    let new = next(&old, &[set(Some("helper"), None, None)]).unwrap();
    let mut wanted = old.machines.clone();
    wanted[0].principal = "helper".to_owned();
    assert_eq!(new.machines, wanted);
    let new = next(&old, &[set(None, Some("shed"), Some("192.0.2.7:1"))]).unwrap();
    wanted.clone_from(&old.machines);
    wanted[0].name = "shed".to_owned();
    wanted[0].addrs = vec!["192.0.2.7:1".to_owned()];
    assert_eq!(new.machines, wanted);
    let stranger = Change::Set {
        key: key(9),
        principal: None,
        name: None,
        addrs: None,
    };
    assert!(next(&old, &[stranger]).is_err());

    let new = next(&old, &[remove(key(1)), remove(key(5)), remove(key(6))]).unwrap();
    assert_eq!(new.machines, old.machines[1..]);
    assert!(new.phones.is_empty() && new.relays.is_empty());
    let names: Vec<&str> = new.removed.iter().map(|gone| &*gone.name).collect();
    assert_eq!(names[..3], ["laptop", "tower", "phone"]);
    assert_eq!(new.removed[1].at, AT);
    assert_eq!(new.removed[2].pairing.as_deref(), Some("4f2a"));

    let moved = Relay {
        quic_port: 1,
        ..relay(key(8), "https://relay.example")
    };
    let new = next(
        &old,
        &[
            Change::Relay {
                relay: moved.clone(),
            },
            Change::Relay {
                relay: relay(key(9), "https://relay2.example"),
            },
        ],
    )
    .unwrap();
    assert_eq!(new.relays[0], moved, "the one at this address changed");
    assert_eq!(new.relays.len(), 2);
    let out = Change::RemoveRelay {
        url: "https://relay2.example".to_owned(),
    };
    let new = next(&new, std::slice::from_ref(&out)).unwrap();
    assert_eq!(new.relays, [moved]);
    assert!(next(&new, &[out]).is_err(), "it is gone already");

    // All of them or none: the second is wrong, and the list stays.
    assert!(next(&old, &[remove(key(1)), add(machine(key(1), "tower"))]).is_err());
    assert_eq!(old, list());
}

#[test]
fn a_change_has_one_form() {
    let changes = [
        (
            add(machine(key(1), "pi")),
            json!({"do": "add", "machine": {"key": key(1), "name": "pi", "principal": "owner", "addrs": []}}),
        ),
        (
            Change::AddPhone {
                phone: phone(key(5), "phone", "4f2a"),
            },
            json!({"do": "add_phone", "phone": {"key": key(5), "name": "phone", "pairing": "4f2a"}}),
        ),
        (
            Change::Set {
                key: key(1),
                principal: Some("helper".to_owned()),
                name: None,
                addrs: None,
            },
            json!({"do": "set", "key": key(1), "principal": "helper"}),
        ),
        (
            remove(key(1)),
            json!({"do": "remove", "key": key(1), "stolen": false, "ssh": []}),
        ),
        (
            Change::Relay {
                relay: relay(key(6), "https://relay.example"),
            },
            json!({"do": "relay", "relay": {"url": "https://relay.example", "key": key(6), "quic_port": 7842}}),
        ),
        (
            Change::RemoveRelay {
                url: "https://relay.example".to_owned(),
            },
            json!({"do": "remove_relay", "url": "https://relay.example"}),
        ),
    ];
    for (change, form) in changes {
        assert_eq!(serde_json::to_value(&change).unwrap(), form);
        assert_eq!(serde_json::from_value::<Change>(form).unwrap(), change);
    }
}

#[test]
fn a_removed_key_cannot_come_back() {
    let gone = key(7);
    for list in [
        list(),
        next(&empty(1), &[remove(gone)]).unwrap(),
        next(&list(), &[remove(key(9))]).unwrap(),
    ] {
        for change in [
            add(machine(gone, "laptop")),
            add(Machine {
                door: Some(gone),
                ..machine(key(10), "studio")
            }),
            Change::Relay {
                relay: relay(gone, "https://relay3.example"),
            },
        ] {
            let why = next(&list, &[change]).unwrap_err().to_string();
            assert!(why.contains("was removed"), "{why}");
        }
    }
    // A key that the list never knew can be kept out as well.
    let unknown = next(&list(), &[remove(key(9))]).unwrap();
    assert_eq!(unknown.removed[1].key, key(9));
    assert!(next(&unknown, &[add(machine(key(9), "shed"))]).is_err());

    // That of a phone may, with another pairing, if nobody else had it.
    let back = |pairing: &str| Change::AddPhone {
        phone: phone(key(5), "phone", pairing),
    };
    let lost = next(&list(), &[remove(key(5))]).unwrap();
    assert!(next(&lost, &[back("4f2a")]).is_err());
    let again = next(&lost, &[back("5555")]).unwrap();
    assert_eq!(again.phones, [phone(key(5), "phone", "5555")]);
    // The old pairing once more leaves the new one alone.
    let old_pairing = Change::Remove {
        key: key(5),
        pairing: Some("4f2a".to_owned()),
        stolen: false,
        ssh: Vec::new(),
    };
    let still = next(&again, &[old_pairing]).unwrap();
    assert_eq!(still.phones, again.phones);
    assert_eq!(still.removed.len(), 2);

    let stolen = Change::Remove {
        key: key(5),
        pairing: Some("4f2a".to_owned()),
        stolen: true,
        ssh: Vec::new(),
    };
    let stolen = next(&again, &[stolen]).unwrap();
    assert!(stolen.phones.is_empty(), "whatever its pairing");
    for pairing in ["4f2a", "5555", "6666"] {
        assert!(next(&stolen, &[back(pairing)]).is_err());
    }
}

#[test]
fn a_new_fleet_starts_without_what_was_removed() {
    let start = FleetList {
        removed: vec![removed(key(7), "laptop")],
        ..empty(0)
    };
    assert!(start.check().is_err(), "it is no list yet");
    let first = next(&start, &[add(machine(key(1), "tower"))]).unwrap();
    assert_eq!((first.n, first.removed.len()), (1, 1));
    assert!(signed(&first).open(&fleet()).is_ok());
    assert!(next(&start, &[add(machine(key(7), "laptop"))]).is_err());
    for wrong in [
        FleetList { n: 0, ..list() },
        FleetList {
            machines: vec![machine(key(1), "tower")],
            ..empty(0)
        },
        FleetList {
            answered: vec!["00112233445566ff".to_owned()],
            ..empty(0)
        },
    ] {
        assert!(wrong.next(&[], &[], AT, "pi").is_err());
    }
    // There is no number after the last one, and it does not begin again.
    assert!(empty(u64::MAX).next(&[], &[], AT, "pi").is_err());
}

#[test]
fn a_replaced_key_goes_out() {
    let replaces = |machine: Machine, old: PeerKey| Change::Add {
        machine,
        replaces: Some(old),
    };
    let new = Machine {
        system: Some("linux".to_owned()),
        ..machine(key(10), "tower")
    };
    let after = next(&list(), &[replaces(new.clone(), key(1))]).unwrap();
    assert_eq!(after.machines.last(), Some(&new));
    assert!(after.machines.iter().all(|known| known.key != key(1)));
    let gone = after.removed.last().unwrap();
    assert_eq!(
        (gone.key, &*gone.name, gone.stolen),
        (key(1), "tower", false)
    );
    // Without the word, the name is taken.
    assert!(next(&list(), &[add(new.clone())]).is_err());
    for old in [key(10), key(5), key(6)] {
        assert!(next(&list(), &[replaces(new.clone(), old)]).is_err());
    }
}

#[test]
fn what_is_known_of_a_removal_only_grows() {
    let ssh = |name: &str| format!("ssh-ed25519 {name}");
    let with = |stolen: bool, keys: &[&str]| Change::Remove {
        key: key(1),
        pairing: None,
        stolen,
        ssh: keys.iter().map(|name| ssh(name)).collect(),
    };
    let first = next(&list(), &[with(false, &[])]).unwrap();
    let entry = |list: &FleetList| {
        let all: Vec<Removed> = list
            .removed
            .iter()
            .filter(|gone| gone.key == key(1))
            .cloned()
            .collect();
        assert_eq!(all.len(), 1, "{all:?}");
        all[0].clone()
    };
    assert!(!entry(&first).stolen && entry(&first).ssh.is_empty());
    let second = next(&first, &[with(true, &["A"])]).unwrap();
    let wanted = Removed {
        stolen: true,
        ssh: vec![ssh("A")],
        ..entry(&first)
    };
    assert_eq!(entry(&second), wanted, "its name and its time stay");
    let third = next(&second, &[with(false, &["A", "B"])]).unwrap();
    assert_eq!(entry(&third).ssh, [ssh("A"), ssh("B")]);
    assert!(entry(&third).stolen, "a theft stays one");
    let keys: Vec<String> = (0..7).map(|number| number.to_string()).collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    assert!(next(&third, &[with(false, &keys)]).is_err(), "nine in all");
}

#[test]
fn answers_are_kept_and_the_oldest_go_first() {
    let id = |number: usize| format!("{number:016x}");
    let ids: Vec<String> = (0..MAX_ANSWERED).map(id).collect();
    let all = empty(1).next(&[], &ids, AT, "pi").unwrap();
    assert_eq!(all.answered, ids);
    let more = all.next(&[], &[id(5), id(1000)], AT, "pi").unwrap();
    assert_eq!(more.answered.len(), MAX_ANSWERED);
    assert_eq!(more.answered[0], id(1));
    assert_eq!(more.answered.last(), Some(&id(1000)));
    assert_eq!(
        more.answered
            .iter()
            .filter(|known| **known == id(5))
            .count(),
        1
    );
    assert!(empty(1).next(&[], &["no id".to_owned()], AT, "pi").is_err());

    let full = FleetList {
        removed: (0..MAX_REMOVED)
            .map(|index| removed(plain_key(index), "laptop"))
            .collect(),
        ..empty(1)
    };
    let more = next(&full, &[remove(key(1))]).unwrap();
    assert_eq!(more.removed.len(), MAX_REMOVED);
    assert_eq!(more.removed[0].key, plain_key(1));
    assert_eq!(more.removed.last().unwrap().key, key(1));
}

#[test]
fn what_this_version_does_not_know_is_passed_on_and_never_signed_away() {
    let mut newer = serde_json::to_value(list()).unwrap();
    newer["v"] = json!(2);
    newer["colour"] = json!("green");
    newer["machines"][0]["colour"] = json!("red");
    newer["machines"][0]["requires"] = json!(["colour"]);
    let text = newer.to_string();
    let mut relay: Value = serde_json::from_str(&relay_text(&text, 18)).unwrap();
    relay["v"] = json!(2);
    relay["colour"] = json!("green");
    let travels = serde_json::to_string(&by_hand(&text, &relay.to_string())).unwrap();

    // A node reads it, keeps it and sends it on.
    let here: SignedList = serde_json::from_str(&travels).unwrap();
    let (read, rank) = here.open(&fleet()).unwrap();
    assert_eq!((read.v, rank.n), (2, 18));
    assert_eq!(read.machines[0].requires, ["colour"]);
    let passed_on = serde_json::to_string(&here).unwrap();
    assert_eq!(passed_on, travels);
    assert_eq!(passed_on.matches("colour").count(), 4);

    // And makes no next one from it, in which all of that would be missing.
    assert_eq!(read.next(&[], &[], AT, "pi"), Err(ListError::Newer));
    assert_eq!(code().key().sign(&read, &owner), Err(ListError::Newer));
}

#[test]
fn only_the_key_of_a_fleet_signs_its_list() {
    let other = FleetCode::new().unwrap().key();
    assert_eq!(other.sign(&list(), &owner), Err(ListError::OtherFleet));
    let bad = FleetList {
        machines: vec![machine(key(1), "all")],
        ..list()
    };
    assert!(matches!(
        code().key().sign(&bad, &owner),
        Err(ListError::Bad(_))
    ));
}

#[test]
fn a_relay_learns_keys_and_nothing_else() {
    let list = FleetList {
        machines: vec![
            Machine {
                system: Some("linux".to_owned()),
                principal: "me-owner".to_owned(),
                door: Some(key(2)),
                addrs: vec!["desk-tower.local:41414".to_owned()],
                requires: vec!["colour".to_owned()],
                ..machine(key(1), "tower")
            },
            Machine {
                principal: "me-helper".to_owned(),
                door: Some(key(4)),
                addrs: vec!["192.0.2.10:41414".to_owned()],
                ..machine(key(3), "studio")
            },
        ],
        on: "shed".to_owned(),
        ..list()
    };
    let signed = code()
        .key()
        .sign(&list, &|principal| principal == "me-owner")
        .unwrap();
    for word in [
        "tower",
        "linux",
        "studio",
        "shed",
        "phone",
        "laptop",
        "4f2a",
        "me-",
        "owner",
        "helper",
        "example",
        "local",
        "41414",
        "192.0",
        "ssh",
        "AAAA",
        "2027",
        "colour",
        "answered",
        "00112233445566ff",
    ] {
        assert!(!signed.relay.contains(word), "{word}: {}", signed.relay);
        assert!(signed.list.contains(word), "{word} is in the list itself");
    }
    for hidden in [key(4), key(7)] {
        assert!(!signed.relay.contains(&hidden.to_string()));
    }
    let for_relay = RelayList {
        v: 1,
        relay: signed.relay.clone(),
        relay_sig: signed.relay_sig.clone(),
        until: vec![KeyUntil {
            key: key(11),
            until: 1_767_350_000,
        }],
    };
    let (text, rank): (RelayText, Rank) = for_relay.open(&fleet()).unwrap();
    let keys: Vec<(PeerKey, Option<PeerKey>)> =
        text.keys.iter().map(|peer| (peer.key, peer.door)).collect();
    assert_eq!(
        keys,
        [
            (key(1), Some(key(2))),
            (key(3), None),
            (key(6), None),
            (key(5), None)
        ]
    );
    assert_eq!(rank, signed.open(&fleet()).unwrap().1);
}

#[test]
fn the_same_request_has_another_id_on_each_machine() {
    let request = Request {
        id: String::new(),
        at: AT.to_owned(),
        on: "studio".to_owned(),
        door: "mcp".to_owned(),
        by: vec![key(3)],
        who: "agent".to_owned(),
        change: remove(key(1)),
    };
    let id = request.id_on(&key(1));
    assert_ne!(id, request.id_on(&key(3)));
    // As the design says: the machine's key, then the canonical JSON without the id.
    let mut rest = serde_json::to_value(&request).unwrap();
    rest.as_object_mut().unwrap().remove("id");
    let whole = [&key(1).0[..], &canonical(&rest)].concat();
    assert_eq!(id, blake3_of(&whole).to_hex()[..16]);
    // The id that stands in it does not count, and everything else does.
    let named = Request {
        id: id.clone(),
        ..request.clone()
    };
    assert_eq!(named.id_on(&key(1)), id);
    for other in [
        Request {
            who: "owner".to_owned(),
            ..request.clone()
        },
        Request {
            at: String::new(),
            ..request.clone()
        },
        Request {
            by: Vec::new(),
            ..request.clone()
        },
        Request {
            change: remove(key(3)),
            ..request.clone()
        },
    ] {
        assert_ne!(other.id_on(&key(1)), id);
    }
    assert!(empty(1).next(&[], &[id], AT, "pi").is_ok());
}

use legion_wire::peers::{MAX_BLOCKS, MAX_REQUESTS, MAX_SSH};

use super::testing::MemoryTrust;
use super::*;
use crate::policy::Principal;
use crate::testing::TestFleet;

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

fn remove(key: PeerKey, stolen: bool) -> Change {
    Change::Remove {
        key,
        pairing: None,
        stolen,
        ssh: Vec::new(),
    }
}

fn block(key: PeerKey, by: &[PeerKey]) -> Block {
    Block {
        key,
        pairing: None,
        name: "somebody".to_owned(),
        at: "2027-01-01T12:00:00.000Z".to_owned(),
        by: by.to_vec(),
        stolen: false,
        signed: false,
        ssh: Vec::new(),
    }
}

/// Lets nobody change the files of a machine, and lets him again when it is dropped.
struct Closed(PathBuf);

impl Closed {
    /// Nobody can take the lock any more: a folder lies in its place. That does it on every system.
    fn lock(fleet: &TestFleet, name: &str) -> Closed {
        let lock = fleet.paths(name).state_dir().join("mesh/fleet.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        Closed(lock)
    }
}

impl Drop for Closed {
    fn drop(&mut self) {
        std::fs::remove_dir(&self.0).unwrap();
    }
}

/// Waits until a program that starts now finds this list in force.
fn on_disk(paths: &Paths, rev: &str) {
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while PeerBook::open(paths).rev() != rev {
        assert!(
            std::time::Instant::now() < end,
            "the list was never written"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What has to be true while `fleet` is told of a list and the files of tower cannot be written.
fn a_list_counts_before_it_is_written<Closed>(
    mut fleet: TestFleet,
    closed: impl FnOnce(&TestFleet) -> Closed,
) {
    let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
    let paths = fleet.paths("tower");
    let tower = PeerBook::open_with(&paths, Duration::from_millis(50));
    let first = fleet.signed().clone();
    tower.take(&fleet.change(&[])).unwrap();
    let old = tower.rev();
    let closed = closed(&fleet);

    // A list that says nothing new leaves nothing to write.
    assert_eq!(tower.take(&first).unwrap(), Took::default());
    assert_eq!(tower.rev(), old);
    assert!(tower.problems().is_empty(), "{:?}", tower.problems());
    assert!(!tower.inner.kept().trying);

    let took = tower.take(&fleet.change(&[remove(nas, true)])).unwrap();
    assert!(took.new && took.removed == [nas]);
    assert!(tower.pin(&nas).is_none() && tower.stolen(&[nas]));
    assert_eq!(tower.rev(), fleet.signed().rev());
    assert_eq!(PeerBook::open(&paths).rev(), old, "nothing can be written");
    let problems = tower.problems();
    assert!(
        problems.len() == 1 && problems[0].contains("not on the disk"),
        "{problems:?}"
    );
    // A person who changes something is told that it did not work, and then it does not count.
    let call = Call::new(Door::Cli, "fleet.remove", serde_json::json!({}));
    for error in [
        tower.block(block(pi, &[])).unwrap_err(),
        tower.ask(remove(pi, false), &call).unwrap_err(),
        tower
            .adopt(&fleet.fleet(), fleet.signed(), false, &[], Door::Ssh)
            .unwrap_err(),
    ] {
        assert!(error.message.contains("cannot be written"), "{error:?}");
    }
    assert!(tower.pin(&pi).is_some() && tower.asked().is_empty());

    // The old list is no news now either, and the other one still waits.
    assert_eq!(tower.take(&first).unwrap(), Took::default());
    assert_eq!(tower.problems(), problems);
    // It is tried again meanwhile, and a further list comes.
    std::thread::sleep(Duration::from_millis(200));
    assert!(!tower.reload());
    assert!(tower.pin(&nas).is_none());
    tower.take(&fleet.change(&[remove(pi, false)])).unwrap();
    assert!(tower.pin(&pi).is_none());
    assert_eq!(PeerBook::open(&paths).rev(), old);

    drop(closed);
    on_disk(&paths, &fleet.signed().rev());
    let again = PeerBook::open(&paths);
    assert!(again.pin(&pi).is_none() && again.stolen(&[nas]));
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while !tower.problems().is_empty() {
        assert!(std::time::Instant::now() < end, "{:?}", tower.problems());
        std::thread::sleep(Duration::from_millis(20));
    }
    tower.block(block(PeerKey([9; 32]), &[])).unwrap();
}

#[test]
fn a_list_counts_at_once_also_if_the_lock_cannot_be_taken() {
    a_list_counts_before_it_is_written(TestFleet::new(&["tower", "pi", "nas"]), |fleet| {
        Closed::lock(fleet, "tower")
    });
}

#[cfg(unix)]
#[test]
fn a_list_counts_at_once_also_if_the_folder_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;

    struct Folder(PathBuf);
    impl Folder {
        fn mode(&self, mode: u32) {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&self.0, mode).unwrap();
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            self.mode(0o700);
        }
    }

    let fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let folder = Folder(fleet.paths("tower").state_dir().join("mesh"));
    folder.mode(0o500);
    if std::fs::write(folder.0.join("probe"), "").is_ok() {
        // For root every folder can be written, so there is nothing to see.
        return;
    }
    drop(folder);
    a_list_counts_before_it_is_written(fleet, |fleet| {
        let folder = Folder(fleet.paths("tower").state_dir().join("mesh"));
        folder.mode(0o500);
        folder
    });
}

#[test]
fn a_list_that_was_not_written_joins_what_others_wrote_meanwhile() {
    let never = Duration::from_secs(3600);
    let mut fleet = TestFleet::new(&["tower", "pi", "nas"]);
    let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
    let paths = fleet.paths("tower");
    let waiting = |fleet: &mut TestFleet, change: Change| {
        let tower = PeerBook::open_with(&paths, never);
        let closed = Closed::lock(fleet, "tower");
        tower.take(&fleet.change(&[change])).unwrap();
        drop(closed);
        tower
    };
    let tower = waiting(&mut fleet, remove(nas, true));
    // Another program knows the old list only, and blocks somebody.
    let other = PeerBook::open(&paths);
    assert!(other.pin(&nas).is_some());
    other.block(block(pi, &[])).unwrap();
    assert!(tower.reload());
    assert!(tower.pin(&pi).is_none() && tower.pin(&nas).is_none());
    // The next change writes both.
    tower.block(block(PeerKey([9; 32]), &[])).unwrap();
    let again = PeerBook::open(&paths);
    assert_eq!(again.rev(), fleet.signed().rev());
    assert!(again.stolen(&[nas]) && again.pin(&pi).is_none());
    assert_eq!(again.blocked().len(), 3);

    // If another one writes the same list, nothing waits here any more.
    let tower = waiting(
        &mut fleet,
        Change::Set {
            key: pi,
            principal: None,
            name: Some("shed".to_owned()),
            addrs: None,
        },
    );
    let waits = |problem: &String| problem.contains("not on the disk");
    assert!(tower.problems().iter().any(waits));
    again.take(fleet.signed()).unwrap();
    assert!(tower.reload());
    assert!(!tower.problems().iter().any(waits));

    // If another one goes over to another fleet, the lists of the old one are nothing to it.
    let tower = waiting(&mut fleet, remove(pi, false));
    let elsewhere = TestFleet::new(&["studio"]);
    again
        .adopt(&elsewhere.fleet(), elsewhere.signed(), true, &[], Door::Ssh)
        .unwrap();
    tower.reload();
    assert_eq!(tower.fleet(), Some(elsewhere.fleet()));
    assert_eq!(*tower.signed().unwrap(), *elsewhere.signed());

    // And whoever deletes the file gets nothing back out of memory.
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let paths = fleet.paths("tower");
    let tower = PeerBook::open_with(&paths, never);
    let closed = Closed::lock(&fleet, "tower");
    tower.take(&fleet.change(&[])).unwrap();
    drop(closed);
    std::fs::remove_file(paths.state_dir().join("mesh/fleet.json")).unwrap();
    std::fs::write(paths.state_dir().join("mesh/fleet.lock"), "").unwrap();
    tower.reload();
    assert_eq!(tower.place(), Place::NoFleet);
    assert!(tower.pin(&fleet.key("pi")).is_none());
}

#[test]
fn a_list_that_was_not_written_outlives_a_damaged_file() {
    type Damage = fn(&str) -> String;
    let damage: [(&str, Damage); 2] = [
        ("its list is whole", |text| {
            text.replacen("\"asked\":[", "\"asked\" :[", 1)
        }),
        ("cut off", |text| text[..text.len() - 20].to_owned()),
    ];
    for (how, damage) in damage {
        let mut fleet = TestFleet::new(&["tower", "pi", "nas"]);
        let (pi, nas) = (fleet.key("pi"), fleet.key("nas"));
        let paths = fleet.paths("tower");
        let tower = PeerBook::open_with(&paths, Duration::from_secs(3600));
        tower.block(block(pi, &[])).unwrap();
        let old = fleet.signed().clone();
        let closed = Closed::lock(&fleet, "tower");
        tower.take(&fleet.change(&[remove(nas, true)])).unwrap();
        drop(closed);
        let file = paths.state_dir().join("mesh/fleet.json");
        let text = std::fs::read_to_string(&file).unwrap();
        let damaged = damage(&text);
        assert_ne!(text, damaged);
        std::fs::write(&file, damaged).unwrap();
        assert!(tower.reload());
        assert_eq!(tower.place(), Place::NoFleet, "{how}");

        // It still knows which fleet it is in.
        let other = TestFleet::new(&["studio"]);
        let error = tower
            .adopt(&other.fleet(), other.signed(), false, &[], Door::Ssh)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict, "{how}");
        // Somebody hands it the list from before the theft, which changes nothing any more.
        let took = tower.adopt(&fleet.fleet(), &old, false, &[], Door::Ssh);
        assert!(!took.unwrap().new, "{how}");
        for book in [&tower, &PeerBook::open(&paths)] {
            assert_eq!(book.rev(), fleet.signed().rev(), "{how}");
            assert!(book.pin(&nas).is_none() && book.stolen(&[nas]), "{how}");
            // This machine has said so itself, and remembers it as well.
            assert!(book.pin(&pi).is_none(), "{how}");
        }
        let waits = |problem: &String| problem.contains("not on the disk");
        assert!(!tower.problems().iter().any(waits), "{how}");
    }
}

#[test]
fn a_flood_from_one_machine_fills_no_file_and_keeps_nobody_from_removing() {
    let fleet = TestFleet::new(&["tower", "pi", "nas", "laptop"]);
    let (own, pi, nas) = (fleet.key("tower"), fleet.key("pi"), fleet.key("nas"));
    let now = Timestamp::from_second(1_767_000_000).unwrap();
    let ssh: Vec<String> = (0..MAX_SSH)
        .map(|n| format!("ssh-rsa {n}{}", "A".repeat(4000)))
        .collect();
    let key = |n: usize| PeerKey(*blake3::hash(&n.to_le_bytes()).as_bytes());
    let request = |change: Change, by: &[PeerKey]| Request {
        id: String::new(),
        at: String::new(),
        on: "tower".to_owned(),
        door: "mesh".to_owned(),
        by: by.to_vec(),
        who: "owner".to_owned(),
        change,
    };
    // Small ones of all kinds, and ones as large as they can be.
    for large in [false, true] {
        let mut book = Book::new(Opened::check(&fleet.fleet(), fleet.signed()).unwrap());
        // What was there before: by this machine itself, and by another one.
        let before = [(key(1), Vec::new()), (key(2), vec![nas])];
        for (key, by) in &before {
            book.block(block(*key, by), &own).unwrap();
            book.ask(request(remove(*key, false), by), &own, now)
                .unwrap();
        }
        for n in 0..if large { 400 } else { 10_000 } {
            let (n, lines) = (n + 10, if large { ssh.clone() } else { Vec::new() });
            // Whether it is refused does not matter to whoever floods.
            let _ = match n % 4 {
                0 | 1 => book.block(
                    Block {
                        ssh: lines,
                        ..block(key(n), &[pi, key(n + 1)])
                    },
                    &own,
                ),
                2 => {
                    let change = Change::Set {
                        key: nas,
                        principal: None,
                        name: Some(format!("n{n}")),
                        addrs: None,
                    };
                    book.ask(request(change, &[pi]), &own, now).map(drop)
                }
                _ => {
                    let change = Change::Remove {
                        key: key(n),
                        pairing: None,
                        stolen: false,
                        ssh: lines,
                    };
                    book.ask(request(change, &[pi]), &own, now).map(drop)
                }
            };
        }
        assert!(book.blocked.len() <= MAX_BLOCKS && book.asked.len() <= MAX_REQUESTS);
        let bytes = file::write(&book).unwrap();
        assert!(
            bytes.len() as u64 <= file::MOST / 4,
            "{} bytes",
            bytes.len()
        );

        // Everybody else can still remove whom he wants, also the one who floods.
        for by in [Vec::new(), vec![nas]] {
            let n = 20_000 + by.len();
            for out in [key(n), pi] {
                book.block(block(out, &by), &own).unwrap();
                book.ask(request(remove(out, true), &by), &own, now)
                    .unwrap();
            }
        }
        let has = |key: &PeerKey, by: &[PeerKey]| {
            book.blocked
                .iter()
                .any(|one| one.key == *key && one.by == by)
                && book.asked.iter().any(|one| {
                    one.by == by
                        && matches!(&one.change, Change::Remove { key: out, .. } if out == key)
                })
        };
        for (key, by) in &before {
            assert!(has(key, by), "the flood has pushed out what was there");
        }
        assert!(has(&pi, &[]) && has(&pi, &[nas]) && has(&key(20_000), &[]));
        let bytes = file::write(&book).unwrap();
        assert!(book.same(&file::read(&bytes).unwrap()));

        // And once a person has signed that it was stolen, nothing of all that is left.
        let changes = [remove(pi, true)];
        let next = fleet.list().next(&changes, &[], "", "tower").unwrap();
        let signed = fleet.code().key().sign(&next, &|_| true).unwrap();
        book.take(&Opened::check(&fleet.fleet(), &signed).unwrap());
        assert!(book.blocked.iter().all(|one| !one.by.contains(&pi)));
        assert!(book.asked.iter().all(|one| !one.by.contains(&pi)));
        assert!(has_removed(&book, &pi));
    }
}

#[test]
fn a_full_book_keeps_what_the_list_says_only_in_part() {
    let mut fleet = TestFleet::new(&["tower"]);
    let own = fleet.key("tower");
    let key = |n: usize| PeerKey(*blake3::hash(&n.to_le_bytes()).as_bytes());
    let paired = |pairing: &str| Some(pairing.to_owned());
    let phone = Change::Remove {
        key: key(3),
        pairing: paired("one"),
        stolen: false,
        ssh: Vec::new(),
    };
    fleet.change(&[
        remove(key(1), false),
        remove(key(2), false),
        phone,
        remove(key(4), false),
    ]);
    let mut book = Book::new(Opened::check(&fleet.fleet(), fleet.signed()).unwrap());
    let signed = |n: usize| Block {
        signed: true,
        ..block(key(n), &[])
    };
    // Lists that are not in force have said more about three of these keys, and before that
    // something about three others.
    let more = [
        Block {
            ssh: vec!["ssh-ed25519 AAAA one".to_owned()],
            ..signed(1)
        },
        Block {
            stolen: true,
            ..signed(2)
        },
        Block {
            pairing: paired("two"),
            ..signed(3)
        },
    ];
    book.blocked = [signed(5), signed(6), signed(7)].to_vec();
    book.blocked.extend(more.clone());
    book.blocked.push(signed(4));

    // Four more than there is room for, one by one, or there already when a list comes.
    let fill = (book.blocked.len()..MAX_BLOCKS + 4).map(|n| block(key(100 + n), &[]));
    let mut at_once = book.clone();
    at_once.blocked.extend(fill.clone());
    at_once.settle();
    for block in fill {
        book.block(block, &own).unwrap();
    }
    for book in [book, at_once] {
        let left = book.blocked.iter().filter(|one| one.signed);
        let left: Vec<Block> = left.cloned().collect();
        // What the list says itself goes first, and then the oldest.
        assert_eq!(left, more);
        assert_eq!(book.blocked.len(), MAX_BLOCKS);
        let whole = book.blocks();
        assert!(whole.iter().any(|one| one.signed && one.key == key(4)));
    }
}

#[test]
fn a_removed_key_is_refused_also_if_only_the_list_still_says_it() {
    let mut fleet = TestFleet::new(&["tower", "pi"]);
    let (own, pi) = (fleet.key("tower"), fleet.key("pi"));
    let entry = fleet.list().machines.iter().find(|one| one.key == pi);
    let machine = entry.unwrap().clone();
    fleet.change(&[remove(pi, false)]);
    let mut book = Book::new(Opened::check(&fleet.fleet(), fleet.signed()).unwrap());
    // As it is when there was no room left to keep it twice.
    book.blocked.clear();
    let request = Request {
        id: String::new(),
        at: String::new(),
        on: "tower".to_owned(),
        door: "mcp".to_owned(),
        by: Vec::new(),
        who: "owner".to_owned(),
        change: Change::Add {
            machine,
            replaces: None,
        },
    };
    let now = Timestamp::from_second(1_767_000_000).unwrap();
    let error = book.ask(request, &own, now).unwrap_err();
    assert_eq!(error.code, ErrorCode::Denied);
    assert!(error.hint.unwrap().contains("--new-key"));
    assert!(book.asked.is_empty());
}

/// Whether a signature took this key out.
fn has_removed(book: &Book, key: &PeerKey) -> bool {
    let blocks = book.blocks();
    blocks
        .iter()
        .any(|one| one.signed && one.stolen && one.key == *key)
}

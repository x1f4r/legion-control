//! Trust as a game. Four to six machines and two phones, one of the machines stolen from some moment
//! on, each of them on or off as it comes, and every list that was ever made handed over again by
//! anybody in any order. After every step each machine has to say what the rules of the design say.
//!
//! The rules are written down a second time here, in [`Shadow`], and as short as they can be: every
//! list that was offered counts for its removals, the highest one for the rest, a block ends when
//! somebody ends it or its maker was signed out as stolen, and a request when the list in force names
//! it. Nothing in the shadow is taken from the code it checks.
//!
//! The same game is played against the rules alone, and against the files of real folders with two
//! programs that change them in turn. A failure names its seed:
//! `LEGION_GAME_SEED=<seed> cargo test -p legion-core game`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::PeerKey;
use legion_wire::fleet_code::{FleetCode, FleetKey};
use legion_wire::peers::{
    Block, Change, FleetList, Machine, Phone, Rank, Relay, Removed, Request, SignedList,
};
use tempfile::TempDir;
use zeroize::Zeroizing;

use super::book::{Book, Opened};
use super::rights::{Here, Own, Rights};
use super::*;
use crate::ctx::CallPeer;
use crate::mesh_config::LowerPrincipals;
use crate::testing::POLICY;

// ---- Chance ----

/// The same numbers for the same seed on every system.
struct Chance(u64);

impl Chance {
    fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `end`.
    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }

    /// Yes in `percent` of a hundred cases.
    fn yes(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn one<'a, T>(&mut self, of: &'a [T]) -> Option<&'a T> {
        (!of.is_empty()).then(|| &of[self.below(of.len())])
    }

    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        std::array::from_fn(|_| self.next() as u8)
    }
}

// ---- What is played against ----

/// One machine, by what it does and not by how.
trait Station {
    /// A machine with this secret key and no fleet.
    fn new(seed: [u8; 32]) -> Self;
    /// The same machine with another key.
    fn rekey(&mut self, seed: [u8; 32]);
    /// Takes up what another program has written, or starts again.
    fn again(&mut self, chance: &mut Chance);
    /// A list from anybody, as it came.
    fn take(&mut self, list: &SignedList, opened: Option<&Opened>) -> Result<Took, ErrorBody>;
    fn adopt(&mut self, list: &Opened, replace: bool, by: &[PeerKey]) -> Result<Took, ErrorBody>;
    fn block(&mut self, block: Block) -> Result<(), ErrorBody>;
    fn unblock(&mut self, key: &PeerKey) -> Result<(), ErrorBody>;
    fn ask(&mut self, change: Change, by: &[PeerKey], n: u64) -> Result<Request, ErrorBody>;
    fn place(&self) -> Place;
    fn signed(&self) -> Option<Arc<SignedList>>;
    fn pin(&self, key: &PeerKey) -> Option<Pinned>;
    fn phone(&self, key: &PeerKey) -> Option<Phone>;
    fn may_offer(&self, key: &PeerKey) -> bool;
    fn find(&self, name: &str) -> Vec<PeerKey>;
    fn blocked(&self) -> Vec<Block>;
    fn asked(&self) -> Vec<Request>;
    fn stolen(&self, by: &[PeerKey]) -> bool;
    fn moved(&self) -> Option<Moved>;
}

fn policy() -> Arc<Policy> {
    Arc::new(toml::from_str(POLICY).unwrap())
}

/// The rules alone, without a file or a clock.
struct Rules {
    book: Option<Book>,
    here: Here,
    rights: Rights,
}

impl Rules {
    fn own(&self) -> Own {
        self.here.own.as_ref().unwrap().unwrap()
    }

    /// Does a change as [`PeerBook`] does: all or nothing.
    fn change<T>(
        &mut self,
        change: impl FnOnce(&mut Book, &Own) -> Result<T, ErrorBody>,
    ) -> Result<T, ErrorBody> {
        let mut book = self.book.clone().ok_or_else(no_fleet)?;
        let done = change(&mut book, &self.own())?;
        self.set(book);
        Ok(done)
    }

    fn set(&mut self, book: Book) {
        let book = book.with_ids_of(&self.own().key).unwrap_or(book);
        self.rights = Rights::of(&book, &self.here);
        self.book = Some(book);
    }
}

fn own(seed: [u8; 32]) -> Own {
    Own::from(&MachineKey::from_seed(Zeroizing::new(seed)))
}

impl Station for Rules {
    fn new(seed: [u8; 32]) -> Rules {
        thread_local!(static POLICY: Arc<Policy> = policy());
        Rules {
            book: None,
            here: Here {
                own: Ok(Some(own(seed))),
                lower: Ok(LowerPrincipals::default()),
                policy: POLICY.with(Arc::clone),
                policy_problem: None,
            },
            rights: Rights::none(Default::default()),
        }
    }

    fn rekey(&mut self, seed: [u8; 32]) {
        self.here.own = Ok(Some(own(seed)));
        if let Some(book) = self.book.take() {
            self.set(book);
        }
    }

    fn again(&mut self, chance: &mut Chance) {
        // Opening a list takes as long as everything else in a history.
        if chance.yes(10)
            && let Some(book) = self.book.take()
        {
            let read = file::read(&file::write(&book).unwrap()).unwrap();
            assert!(book.same(&read), "a book came back from its file changed");
            self.set(read);
        }
    }

    fn take(&mut self, list: &SignedList, opened: Option<&Opened>) -> Result<Took, ErrorBody> {
        let mut book = self.book.clone().ok_or_else(no_fleet)?;
        let opened = match opened {
            Some(opened) if opened.list.fleet == book.fleet() => opened.clone(),
            Some(_) => return Err(ListError::OtherFleet.into()),
            None => Opened::check(&book.fleet(), list)?,
        };
        let took = book.take(&opened);
        self.set(book);
        Ok(took)
    }

    fn adopt(&mut self, list: &Opened, replace: bool, by: &[PeerKey]) -> Result<Took, ErrorBody> {
        let moved = |from| Moved {
            from,
            at: String::new(),
            by: by.to_vec(),
            door: Door::Ssh,
        };
        let (book, took) = Book::adopt(self.book.as_ref(), list.clone(), replace, moved)?;
        self.set(book);
        Ok(took)
    }

    fn block(&mut self, block: Block) -> Result<(), ErrorBody> {
        self.change(|book, own| book.block(block, &own.key))
    }

    fn unblock(&mut self, key: &PeerKey) -> Result<(), ErrorBody> {
        self.change(|book, _| book.unblock(key))
    }

    fn ask(&mut self, change: Change, by: &[PeerKey], n: u64) -> Result<Request, ErrorBody> {
        let request = Request {
            id: String::new(),
            at: String::new(),
            on: "here".to_owned(),
            door: "mesh".to_owned(),
            by: by.to_vec(),
            who: "owner".to_owned(),
            change,
        };
        let now = Timestamp::from_second(1_767_000_000 + n as i64).unwrap();
        self.change(|book, own| book.ask(request, &own.key, now))
    }

    fn place(&self) -> Place {
        self.rights.place
    }

    fn signed(&self) -> Option<Arc<SignedList>> {
        Some(Arc::clone(&self.book.as_ref()?.list.signed))
    }

    fn pin(&self, key: &PeerKey) -> Option<Pinned> {
        self.rights.pin(key).cloned()
    }

    fn phone(&self, key: &PeerKey) -> Option<Phone> {
        self.rights.phone(key).cloned()
    }

    fn may_offer(&self, key: &PeerKey) -> bool {
        self.rights.may_offer(key)
    }

    fn find(&self, name: &str) -> Vec<PeerKey> {
        let Some(book) = &self.book else {
            return Vec::new();
        };
        let machines = book.list.list.machines.iter();
        machines
            .filter(|one| one.name == name && !self.rights.is_out(&one.key, None))
            .map(|one| one.key)
            .collect()
    }

    fn blocked(&self) -> Vec<Block> {
        self.rights.blocks().to_vec()
    }

    fn asked(&self) -> Vec<Request> {
        let open = self.book.as_ref().map(Book::open_requests);
        open.into_iter().flatten().cloned().collect()
    }

    fn stolen(&self, by: &[PeerKey]) -> bool {
        by.iter().any(|key| self.rights.stolen.contains(key))
    }

    fn moved(&self) -> Option<Moved> {
        self.book.as_ref()?.moved.clone()
    }
}

/// A folder as on a real machine, and two programs that use it: the node, which answers and hears of
/// what the other one does by reading the files again, and a command that is run beside it.
struct Disk {
    home: TempDir,
    books: [PeerBook; 2],
    /// Which of them does the next change.
    turn: usize,
}

impl Disk {
    fn book(&mut self) -> PeerBook {
        self.turn ^= 1;
        self.books[self.turn].clone()
    }

    /// The node looks at its files, as it does each second and when it is told.
    fn heard<T>(&mut self, done: Result<T, ErrorBody>) -> Result<T, ErrorBody> {
        self.books[0].reload();
        done
    }

    fn write_key(paths: &Paths, seed: [u8; 32]) {
        let key = paths.state_dir().join("mesh/key");
        files::private_folder(key.parent().unwrap()).unwrap();
        files::write(&key, &seed).unwrap();
    }
}

impl Station for Disk {
    fn new(seed: [u8; 32]) -> Disk {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path());
        Disk::write_key(&paths, seed);
        files::private_folder(paths.config_dir()).unwrap();
        files::write(&paths.config_file("policy.toml"), POLICY.as_bytes()).unwrap();
        Disk {
            books: [PeerBook::open(&paths), PeerBook::open(&paths)],
            home,
            turn: 0,
        }
    }

    fn rekey(&mut self, seed: [u8; 32]) {
        Disk::write_key(&Paths::under(self.home.path()), seed);
        for book in &self.books {
            book.reload();
        }
    }

    fn again(&mut self, chance: &mut Chance) {
        let which = chance.below(2);
        self.books[which] = PeerBook::open(&Paths::under(self.home.path()));
    }

    fn take(&mut self, list: &SignedList, _opened: Option<&Opened>) -> Result<Took, ErrorBody> {
        let book = self.book();
        // A list it has is not looked at, also if another program has just gone over to another
        // fleet. That changes nothing, and here the answer should say so.
        if book.signed().is_some_and(|known| *known == *list) {
            book.reload();
        }
        let took = book.take(list);
        self.heard(took)
    }

    fn adopt(&mut self, list: &Opened, replace: bool, by: &[PeerKey]) -> Result<Took, ErrorBody> {
        let (fleet, signed) = (list.list.fleet, &list.signed);
        let took = self.book().adopt(&fleet, signed, replace, by, Door::Ssh);
        self.heard(took)
    }

    fn block(&mut self, block: Block) -> Result<(), ErrorBody> {
        let done = self.book().block(block);
        self.heard(done)
    }

    fn unblock(&mut self, key: &PeerKey) -> Result<(), ErrorBody> {
        let done = self.book().unblock(key);
        self.heard(done)
    }

    fn ask(&mut self, change: Change, by: &[PeerKey], n: u64) -> Result<Request, ErrorBody> {
        let mut call = Call::new(Door::Mesh, "fleet.set", serde_json::json!({}));
        if let Some((first, carried)) = by.split_first() {
            call.peer = Some(CallPeer {
                name: "far".to_owned(),
                key: *first,
                conn: n,
            });
            call.carried = carried.to_vec();
        } else {
            call.door = Door::Cli;
        }
        let asked = self.book().ask(change, &call);
        self.heard(asked)
    }

    fn place(&self) -> Place {
        self.books[0].place()
    }

    fn signed(&self) -> Option<Arc<SignedList>> {
        self.books[0].signed()
    }

    fn pin(&self, key: &PeerKey) -> Option<Pinned> {
        self.books[0].pin(key)
    }

    fn phone(&self, key: &PeerKey) -> Option<Phone> {
        self.books[0].phone(key)
    }

    fn may_offer(&self, key: &PeerKey) -> bool {
        self.books[0].may_offer(key)
    }

    fn find(&self, name: &str) -> Vec<PeerKey> {
        self.books[0].find(&PeerRef {
            machine: name.to_owned(),
            system: None,
        })
    }

    fn blocked(&self) -> Vec<Block> {
        self.books[0].blocked()
    }

    fn asked(&self) -> Vec<Request> {
        self.books[0].asked()
    }

    fn stolen(&self, by: &[PeerKey]) -> bool {
        self.books[0].stolen(by)
    }

    fn moved(&self) -> Option<Moved> {
        self.books[0].moved()
    }
}

// ---- What the rules say ----

/// A key that is out: with this pairing if it is a phone's, and whether as stolen.
type Gone = (PeerKey, Option<String>, bool);

fn is_gone(gone: &[Gone], key: &PeerKey, pairing: Option<&str>) -> bool {
    gone.iter().any(|(out, with, stolen)| {
        out == key && (*stolen || pairing.is_none() || with.is_none() || with.as_deref() == pairing)
    })
}

/// A block that nobody signed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Said {
    key: PeerKey,
    pairing: Option<String>,
    by: Vec<PeerKey>,
    stolen: bool,
}

/// What a machine should know and answer.
#[derive(Clone)]
struct Shadow {
    /// The key of the machine.
    own: PeerKey,
    /// The highest list of the fleet it is in.
    force: Opened,
    /// What the lists of this fleet that were offered here said about keys that are out.
    gone: Vec<Gone>,
    said: Vec<Said>,
    /// Everything that was asked here, answered or not.
    asked: Vec<Request>,
}

impl Shadow {
    fn new(own: PeerKey, list: &Opened) -> Shadow {
        let mut shadow = Shadow {
            own,
            force: list.clone(),
            gone: Vec::new(),
            said: Vec::new(),
            asked: Vec::new(),
        };
        shadow.offered(list);
        shadow
    }

    fn offered(&mut self, list: &Opened) {
        for gone in &list.list.removed {
            let known = self
                .gone
                .iter_mut()
                .find(|(key, pairing, _)| *key == gone.key && *pairing == gone.pairing);
            match known {
                Some((_, _, stolen)) => *stolen |= gone.stolen,
                None => self
                    .gone
                    .push((gone.key, gone.pairing.clone(), gone.stolen)),
            }
        }
        if (list.rank.n, list.rank.hash) > (self.force.rank.n, self.force.rank.hash) {
            self.force = list.clone();
        }
        self.tidy();
    }

    fn moved(&mut self, list: &Opened) {
        let answered = Arc::clone(&self.force.list);
        self.asked
            .retain(|request| !answered.answered.contains(&request.id));
        self.gone.clear();
        self.force = list.clone();
        self.offered(list);
    }

    fn is_thief(&self, key: &PeerKey) -> bool {
        self.gone
            .iter()
            .any(|(out, _, stolen)| out == key && *stolen)
    }

    /// Ends what a thief has caused, once he is signed out as one, and what a signature says now.
    fn tidy(&mut self) {
        let shadow = self.clone();
        let honest = |by: &[PeerKey]| !by.iter().any(|key| shadow.is_thief(key));
        self.said.retain(|block| {
            let signed = shadow.gone.iter().any(|(key, pairing, stolen)| {
                *key == block.key
                    && (pairing.is_none() || *pairing == block.pairing || *stolen)
                    && (*stolen || !block.stolen)
            });
            honest(&block.by) && !signed
        });
        self.asked.retain(|request| honest(&request.by));
        // An open request can be signed, so its id is the one it has on this machine today.
        for request in &mut self.asked {
            if !self.force.list.answered.contains(&request.id) {
                request.id = request.id_on(&self.own);
            }
        }
    }

    fn is_out(&self, key: &PeerKey, pairing: Option<&str>) -> bool {
        let said: Vec<Gone> = self
            .said
            .iter()
            .map(|block| (block.key, block.pairing.clone(), block.stolen))
            .collect();
        is_gone(&self.gone, key, pairing) || is_gone(&said, key, pairing)
    }

    fn open(&self) -> BTreeSet<&str> {
        let answered = &self.force.list.answered;
        self.asked
            .iter()
            .map(|request| request.id.as_str())
            .filter(|id| !answered.iter().any(|known| known == id))
            .collect()
    }
}

// ---- The world ----

const NAMES: [&str; 6] = ["tower", "pi", "nas", "laptop", "studio", "shed"];

/// A fleet key with everything that was ever signed by it.
struct Signer {
    key: FleetKey,
    fleet: PeerKey,
    lists: Vec<Opened>,
}

impl Signer {
    fn new(chance: &mut Chance) -> Signer {
        // A code is random bytes and the first bytes of their hash, as letters and digits.
        let random: [u8; 17] = chance.bytes();
        let mut bytes = random.to_vec();
        bytes.extend(&blake3::hash(&random).as_bytes()[..3]);
        let alphabet = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        let code: String = (0..32)
            .map(|index| {
                let value = (0..5).fold(0, |value, bit| {
                    let at = index * 5 + bit;
                    value << 1 | usize::from(bytes[at / 8] >> (7 - at % 8) & 1)
                });
                char::from(alphabet[value])
            })
            .collect();
        let key = FleetCode::parse(&code).unwrap().key();
        Signer {
            fleet: key.public(),
            key,
            lists: Vec::new(),
        }
    }

    fn sign(&mut self, list: &FleetList) -> Opened {
        let owner = |principal: &str| ["owner", "boss"].contains(&principal);
        let signed = self.key.sign(list, &owner).unwrap();
        // To check a list takes longer than anything a machine does with it, so some are enough.
        let opened = if self.lists.len().is_multiple_of(5) {
            Opened::check(&self.fleet, &signed).unwrap()
        } else {
            Opened {
                rank: Rank {
                    n: list.n,
                    hash: *blake3::hash(signed.list.as_bytes()).as_bytes(),
                },
                signed: Arc::new(signed),
                list: Arc::new(list.clone()),
            }
        };
        self.lists.push(opened.clone());
        opened
    }

    fn empty(&self, removed: Vec<Removed>) -> FleetList {
        FleetList {
            v: 1,
            n: 0,
            fleet: self.fleet,
            at: String::new(),
            on: String::new(),
            machines: Vec::new(),
            phones: Vec::new(),
            relays: Vec::new(),
            removed,
            answered: Vec::new(),
        }
    }
}

struct Player<S> {
    name: &'static str,
    key: PeerKey,
    door: PeerKey,
    on: bool,
    station: S,
    /// Something was done to it since it was looked at.
    touched: bool,
    /// `None` without a fleet.
    shadow: Option<Shadow>,
    /// Where it stood after the last step, to see that the order never goes back.
    before: Option<(PeerKey, Rank)>,
}

/// What happened in all histories, so that the game cannot become one in which nothing does.
#[derive(Default)]
struct Tally(std::sync::Mutex<BTreeMap<&'static str, u64>>);

impl Tally {
    fn add(&self, more: &BTreeMap<&'static str, u64>) {
        let mut all = self.0.lock().unwrap();
        for (what, count) in more {
            *all.entry(what).or_default() += count;
        }
    }
}

struct World<S> {
    chance: Chance,
    players: Vec<Player<S>>,
    /// Which one was stolen, and the fleet of the thief.
    thief: Option<usize>,
    signers: Vec<Signer>,
    /// The fleet of the two people. All before it are ones whose code was given up.
    current: usize,
    /// The fleet that the thief has made, if he has.
    his: Option<usize>,
    phones: [PeerKey; 2],
    relay: PeerKey,
    step: u64,
    happened: BTreeMap<&'static str, u64>,
    log: Vec<String>,
}

impl<S: Station> World<S> {
    fn new(seed: u64) -> World<S> {
        let mut chance = Chance(seed);
        let count = 4 + chance.below(3);
        let mut signer = Signer::new(&mut chance);
        let players: Vec<Player<S>> = NAMES[..count]
            .iter()
            .map(|name| {
                let seed = chance.bytes();
                let Own { key, door } = own(seed);
                Player {
                    name,
                    key,
                    door,
                    on: true,
                    station: S::new(seed),
                    touched: true,
                    shadow: None,
                    before: None,
                }
            })
            .collect();
        let adds: Vec<Change> = players
            .iter()
            .map(|player| add(player, "owner", None))
            .collect();
        let first = signer.empty(Vec::new()).next(&adds, &[], "", "tower");
        let first = signer.sign(&first.unwrap());
        let mut world = World {
            phones: [PeerKey(chance.bytes()), PeerKey(chance.bytes())],
            relay: PeerKey(chance.bytes()),
            chance,
            players,
            thief: None,
            signers: vec![signer],
            current: 0,
            his: None,
            step: 0,
            happened: BTreeMap::new(),
            log: Vec::new(),
        };
        for at in 0..count {
            world.adopt(at, &first, false, &[]);
        }
        world
    }

    fn note(&mut self, what: &'static str) {
        *self.happened.entry(what).or_default() += 1;
    }

    fn say(&mut self, text: String) {
        self.log.push(format!("{}: {text}", self.step));
    }

    fn name(&self, key: &PeerKey) -> String {
        let player = self.players.iter().find(|player| player.key == *key);
        player.map_or_else(|| key.short(), |player| player.name.to_owned())
    }

    fn is_honest(&self, at: usize) -> bool {
        self.thief != Some(at)
    }

    /// The machines that are on and do what they should.
    fn awake(&self) -> Vec<usize> {
        (0..self.players.len())
            .filter(|at| self.players[*at].on && self.is_honest(*at))
            .collect()
    }

    fn fleet(&self) -> PeerKey {
        self.signers[self.current].fleet
    }

    // -- What one machine does --

    fn offer(&mut self, at: usize, list: &Opened) {
        let player = &mut self.players[at];
        player.touched = true;
        let Some(shadow) = &mut player.shadow else {
            return;
        };
        let took = player.station.take(&list.signed, Some(list));
        if shadow.force.list.fleet != list.list.fleet {
            assert_eq!(took.unwrap_err().code, ErrorCode::Denied, "another fleet");
            return;
        }
        let higher = list.rank > shadow.force.rank;
        let had = shadow.said.len();
        shadow.offered(list);
        let fewer = shadow.said.len() < had;
        assert_eq!(took.unwrap().new, higher, "whether the list is the newer");
        if !higher && !list.list.removed.is_empty() {
            self.note("removals of a list that is not the newer");
        }
        if fewer {
            self.note("blocks that ended with a signature");
        }
    }

    fn adopt(&mut self, at: usize, list: &Opened, replace: bool, by: &[PeerKey]) {
        let player = &mut self.players[at];
        player.touched = true;
        let took = player.station.adopt(list, replace, by);
        match &mut player.shadow {
            None => player.shadow = Some(Shadow::new(player.key, list)),
            Some(shadow) if shadow.force.list.fleet == list.list.fleet => shadow.offered(list),
            Some(_) if !replace => {
                assert_eq!(took.unwrap_err().code, ErrorCode::Conflict);
                return;
            }
            Some(shadow) => {
                let from = shadow.force.list.fleet;
                shadow.moved(list);
                let moved = player.station.moved().unwrap();
                assert_eq!((moved.from, moved.by.as_slice()), (from, by));
            }
        }
        took.unwrap();
    }

    fn block(&mut self, at: usize, key: PeerKey, pairing: Option<String>, by: &[PeerKey]) {
        let stolen = self.chance.yes(50);
        let text = format!(
            "{} blocks {} for {:?}, stolen {stolen}",
            self.players[at].name,
            self.name(&key),
            by.iter().map(|key| self.name(key)).collect::<Vec<_>>()
        );
        self.say(text);
        let player = &mut self.players[at];
        player.touched = true;
        let done = player.station.block(Block {
            key,
            pairing: pairing.clone(),
            name: "somebody".to_owned(),
            at: "2027-01-01T12:00:00.000Z".to_owned(),
            by: by.to_vec(),
            stolen,
            // Whatever the caller says: only a list can sign.
            signed: true,
            ssh: Vec::new(),
        });
        let Some(shadow) = &mut player.shadow else {
            return assert!(done.is_err());
        };
        if key == player.key || by.iter().any(|key| shadow.is_thief(key)) {
            return assert!(done.is_err(), "a block that nobody may make");
        }
        done.unwrap();
        let same = shadow
            .said
            .iter_mut()
            .find(|said| said.key == key && said.pairing == pairing && said.by == by);
        match same {
            Some(said) => said.stolen |= stolen,
            None => shadow.said.push(Said {
                key,
                pairing,
                by: by.to_vec(),
                stolen,
            }),
        }
        shadow.tidy();
    }

    fn unblock(&mut self, at: usize, key: PeerKey) {
        let text = format!("{} unblocks {}", self.players[at].name, self.name(&key));
        self.say(text);
        let player = &mut self.players[at];
        player.touched = true;
        let done = player.station.unblock(&key);
        let Some(shadow) = &mut player.shadow else {
            return assert!(done.is_err());
        };
        let had = shadow.said.len();
        shadow.said.retain(|said| said.key != key);
        assert_eq!(done.is_ok(), shadow.said.len() < had, "{done:?}");
    }

    fn ask(&mut self, at: usize, change: Change, by: &[PeerKey]) {
        let text = format!(
            "{} is asked {change:?} by {:?}",
            self.players[at].name,
            by.iter().map(|key| self.name(key)).collect::<Vec<_>>()
        );
        self.say(text);
        let player = &mut self.players[at];
        player.touched = true;
        // One game is too short to fill the room, which is another test.
        if player
            .shadow
            .as_ref()
            .is_some_and(|shadow| shadow.asked.len() > 50)
        {
            return;
        }
        let asked = player.station.ask(change.clone(), by, self.step);
        let Some(shadow) = &mut player.shadow else {
            return assert!(asked.is_err());
        };
        if by.iter().any(|key| shadow.is_thief(key)) {
            return assert!(asked.is_err(), "a request of somebody who is out");
        }
        match asked {
            Ok(request) => {
                assert_eq!(request.id, request.id_on(&player.key));
                assert_eq!((&request.change, &*request.by), (&change, by));
                let known = shadow.asked.iter().any(|known| known.id == request.id);
                if !known {
                    shadow.asked.push(request);
                }
            }
            // A removal can always be asked for. Everything else has to be possible.
            Err(error) => assert!(
                !matches!(change, Change::Remove { .. }),
                "a removal was refused: {error:?}"
            ),
        }
    }

    // -- What goes on between them --

    /// Whether the machine `to` lets this key in, for anything or only to hand over a list.
    fn admits(&self, to: usize, key: &PeerKey) -> Option<bool> {
        let station = &self.players[to].station;
        if let Some(pinned) = station.pin(key) {
            assert!(!station.may_offer(key));
            return Some(pinned.principal() == "owner");
        }
        station.may_offer(key).then_some(false)
    }

    /// One PEERS stream from `from` to `to`, if the one finds the other and the other lets it in.
    /// Says whether a list went over.
    fn exchange(&mut self, from: usize, to: usize) -> bool {
        let (key, name) = (self.players[from].key, self.players[to].name);
        let found = self.players[from].station.find(name);
        if !found.contains(&self.players[to].key) || self.admits(to, &key).is_none() {
            return false;
        }
        let force = |at: usize| {
            self.players[at]
                .shadow
                .as_ref()
                .map(|one| one.force.clone())
        };
        let (Some(here), Some(there)) = (force(from), force(to)) else {
            return false;
        };
        let only_offers = self.players[to].station.may_offer(&key);
        if here.list.fleet != there.list.fleet {
            self.offer(to, &here);
            return false;
        }
        let mut news = here.rank > there.rank;
        if news && only_offers {
            self.note("a list that came through a blocked machine");
        }
        self.offer(to, &here);
        // Whoever only offers learns nothing.
        if !only_offers && there.rank > here.rank {
            self.offer(from, &there);
            news = true;
        }
        news
    }

    /// The highest list that one of these has, of the fleet of the two people.
    fn highest(&self, of: &[usize]) -> Option<Opened> {
        let fleet = self.fleet();
        of.iter()
            .filter_map(|at| self.players[*at].shadow.as_ref())
            .map(|shadow| &shadow.force)
            .filter(|force| force.list.fleet == fleet)
            .max_by_key(|force| force.rank)
            .cloned()
    }

    /// A person signs at `at` with what `answered` says, and hands the list to some. Gives the list.
    fn sign(
        &mut self,
        at: usize,
        answered: &[usize],
        with: &[Change],
        all: bool,
    ) -> Option<Opened> {
        let base = self.highest(answered)?;
        let mut changes: Vec<Change> = Vec::new();
        let mut ids: Vec<String> = Vec::new();
        let mut wanted: Vec<(Change, Option<String>)> =
            with.iter().map(|change| (change.clone(), None)).collect();
        for from in answered {
            let player = &self.players[*from];
            let counts = *from == at
                || base
                    .list
                    .machines
                    .iter()
                    .any(|one| one.key == player.key && one.principal == "owner");
            if !counts {
                continue;
            }
            for request in player.station.asked() {
                assert_eq!(request.id, request.id_on(&player.key));
                match self.chance.below(10) {
                    0..5 => wanted.push((request.change, Some(request.id))),
                    5 => ids.push(request.id),
                    _ => {}
                }
            }
        }
        // What a signature took out here and still stands in the list is a line too.
        for block in self.players[at].station.blocked() {
            if block.signed && self.chance.yes(70) {
                wanted.push((
                    Change::Remove {
                        key: block.key,
                        pairing: block.pairing,
                        stolen: block.stolen,
                        ssh: Vec::new(),
                    },
                    None,
                ));
            }
        }
        for (change, id) in wanted {
            changes.push(change);
            // Nobody is asked to sign what cannot be signed.
            if base.list.next(&changes, &[], "", "").is_err() {
                changes.pop();
            } else if let Some(id) = id {
                ids.push(id);
            }
        }
        ids.truncate(64);
        let on = self.players[at].name;
        let next = base
            .list
            .next(&changes, &ids, &self.step.to_string(), on)
            .unwrap();
        let two = self.signers[self.current]
            .lists
            .iter()
            .any(|known| known.rank.n == next.n);
        if two {
            self.note("two lists with one number");
        }
        let signed = self.signers[self.current].sign(&next);
        self.say(format!("{on} signs list {} with {changes:?}", next.n));
        self.offer(at, &signed);
        for to in answered {
            if *to != at && (all || self.chance.yes(70)) {
                self.offer(*to, &signed);
            }
        }
        Some(signed)
    }

    // -- What may happen --

    fn random_key(&mut self) -> PeerKey {
        let at = self.chance.below(self.players.len());
        self.players[at].key
    }

    fn random_change(&mut self) -> Change {
        let phone = self.phones[self.chance.below(2)];
        let pairing = ["one", "two", "three"][self.chance.below(3)].to_owned();
        match self.chance.below(10) {
            0..3 => Change::Remove {
                key: self.random_key(),
                pairing: None,
                stolen: self.chance.yes(40),
                ssh: Vec::new(),
            },
            3..5 => Change::Remove {
                key: phone,
                pairing: self.chance.yes(70).then_some(pairing),
                stolen: self.chance.yes(30),
                ssh: Vec::new(),
            },
            5..8 => Change::AddPhone {
                phone: Phone {
                    key: phone,
                    name: format!(
                        "phone-{}",
                        self.phones.iter().position(|one| *one == phone).unwrap()
                    ),
                    pairing,
                    requires: Vec::new(),
                },
            },
            8 => Change::Set {
                key: self.random_key(),
                principal: Some(
                    if self.chance.yes(60) {
                        "owner"
                    } else {
                        "observer"
                    }
                    .to_owned(),
                ),
                name: None,
                addrs: None,
            },
            _ if self.chance.yes(70) => Change::Relay {
                relay: Relay {
                    url: "https://relay.example".to_owned(),
                    key: self.relay,
                    quic_port: 7842,
                },
            },
            _ => Change::RemoveRelay {
                url: "https://relay.example".to_owned(),
            },
        }
    }

    /// Somebody with the right to do so uses it on a machine: the person at it, or another machine.
    fn act(&mut self) {
        let awake = self.awake();
        let Some(&at) = self.chance.one(&awake) else {
            return;
        };
        let mut by = Vec::new();
        if self.chance.yes(50) {
            let Some(&from) = self.chance.one(&awake) else {
                return;
            };
            let key = self.players[from].key;
            if from == at || self.admits(at, &key) != Some(true) {
                return;
            }
            by.push(key);
            // Somebody else may stand behind that one, also the thief.
            if self.chance.yes(20) {
                let behind = self.random_key();
                if behind != key {
                    by.push(behind);
                }
            }
        }
        match self.chance.below(10) {
            0..3 => {
                let (key, pairing) = match self.chance.below(10) {
                    0..7 => (self.random_key(), None),
                    7 => (self.relay, None),
                    _ => (self.phones[self.chance.below(2)], Some("one".to_owned())),
                };
                self.block(at, key, pairing, &by);
            }
            3 => {
                let key = self.random_key();
                self.unblock(at, key);
            }
            _ => {
                let change = self.random_change();
                self.ask(at, change, &by);
            }
        }
    }

    fn act_of_the_thief(&mut self) {
        let Some(thief) = self.thief else {
            return;
        };
        let awake = self.awake();
        let Some(&at) = self.chance.one(&awake) else {
            return;
        };
        let key = self.players[thief].key;
        let Some(owner) = self.admits(at, &key) else {
            return;
        };
        if !owner || self.chance.yes(30) {
            // He keeps every list he has ever seen, and shows whichever he likes.
            let signer = self.chance.below(self.signers.len());
            let lists = &self.signers[signer].lists;
            if let Some(list) = self.chance.one(lists).cloned() {
                self.offer(at, &list);
            }
            return;
        }
        match self.chance.below(10) {
            0..5 => {
                self.note("blocks by the thief");
                // Whoever has blocked him somewhere comes first, and then all others.
                let mut honest: Vec<PeerKey> = self
                    .players
                    .iter()
                    .filter_map(|player| player.shadow.as_ref())
                    .flat_map(|shadow| &shadow.said)
                    .filter(|said| said.key == key)
                    .filter_map(|said| said.by.first().copied())
                    .collect();
                honest.extend(self.players.iter().map(|player| player.key));
                let here = self.players[at].key;
                honest.retain(|other| *other != key && *other != here);
                let mut done = BTreeSet::new();
                for other in honest {
                    if done.insert(other) {
                        self.block(at, other, None, &[key]);
                    }
                }
            }
            5 => {
                let other = self.random_key();
                self.unblock(at, other);
            }
            6 => {
                // To a fleet of his own, in which he says who is in.
                self.note("a machine that the thief has moved");
                let his = match self.his {
                    Some(his) => his,
                    None => {
                        self.signers.push(Signer::new(&mut self.chance));
                        self.signers.len() - 1
                    }
                };
                self.his = Some(his);
                let adds = [
                    add(&self.players[thief], "owner", None),
                    add(&self.players[at], "owner", None),
                ];
                let signer = &mut self.signers[his];
                let next = signer.empty(Vec::new()).next(&adds, &[], "", "laptop");
                let list = signer.sign(&next.unwrap());
                self.say(format!("the thief moves {}", self.players[at].name));
                self.adopt(at, &list, true, &[key]);
            }
            _ => {
                let change = self.random_change();
                self.ask(at, change, &[key]);
            }
        }
    }

    fn signing(&mut self) {
        let fleet = self.fleet();
        let ready: Vec<usize> = self
            .awake()
            .into_iter()
            .filter(|at| {
                let shadow = self.players[*at].shadow.as_ref();
                shadow.is_some_and(|shadow| shadow.force.list.fleet == fleet)
            })
            .collect();
        let Some(&at) = self.chance.one(&ready) else {
            return;
        };
        let mut with = Vec::new();
        if let Some(thief) = self.thief
            && self.chance.yes(35)
        {
            with.push(Change::Remove {
                key: self.players[thief].key,
                pairing: None,
                stolen: self.chance.yes(80),
                ssh: Vec::new(),
            });
        }
        let some = |world: &mut World<S>, at: usize| -> Vec<usize> {
            let mut some = ready.clone();
            some.retain(|one| *one == at || world.chance.yes(70));
            some
        };
        let answered = some(self, at);
        if self.chance.yes(30)
            && let Some(&other) = self.chance.one(&ready)
            && other != at
        {
            // The other person begins before the first one is done, so from the same lists.
            let held: Vec<(usize, Opened)> = ready
                .iter()
                .filter_map(|at| Some((*at, self.players[*at].shadow.as_ref()?.force.clone())))
                .collect();
            let first = self.sign(at, &[at], &with, false);
            let heard = held
                .iter()
                .find(|(at, _)| *at == other)
                .map(|(_, held)| held.clone());
            let now = self.players[other]
                .shadow
                .as_ref()
                .map(|one| one.force.rank);
            assert_eq!(heard.map(|held| held.rank), now);
            let second = self.sign(other, &[other], &[], false);
            for list in [first, second].into_iter().flatten() {
                for to in &answered {
                    if self.chance.yes(60) {
                        self.offer(*to, &list);
                    }
                }
            }
        } else {
            self.sign(at, &answered, &with, false);
        }
    }

    /// `legion sign --new-code`: nothing of the old list is believed but that somebody is out.
    fn new_code(&mut self) {
        let awake = self.awake();
        if awake.len() < 2 {
            return;
        }
        self.note("a new code");
        let mut chosen = awake.clone();
        chosen.retain(|_| self.chance.yes(85));
        if chosen.is_empty() {
            chosen.push(awake[0]);
        }
        let mut signer = Signer::new(&mut self.chance);
        let back: Vec<PeerKey> = chosen.iter().map(|at| self.players[*at].key).collect();
        // Everybody whom a list or a block of whoever answers calls removed, the thief above all.
        let mut out: BTreeMap<(PeerKey, Option<String>), bool> = BTreeMap::new();
        for at in &awake {
            for block in self.players[*at].station.blocked() {
                *out.entry((block.key, block.pairing)).or_default() |= block.stolen;
            }
        }
        if let Some(thief) = self.thief {
            out.insert((self.players[thief].key, None), true);
        }
        let removed = out
            .into_iter()
            .filter(|((key, _), _)| !back.contains(key))
            .map(|((key, pairing), stolen)| Removed {
                key,
                pairing,
                name: "somebody".to_owned(),
                at: String::new(),
                stolen,
                ssh: Vec::new(),
            });
        let adds: Vec<Change> = chosen
            .iter()
            .map(|at| add(&self.players[*at], "owner", None))
            .collect();
        let list = signer.empty(removed.collect());
        let list = signer.sign(&list.next(&adds, &[], "", "tower").unwrap());
        self.signers.push(signer);
        self.current = self.signers.len() - 1;
        let names: Vec<&str> = chosen.iter().map(|at| self.players[*at].name).collect();
        self.say(format!("a new code, with {names:?}"));
        for at in chosen {
            self.adopt(at, &list, true, &[]);
        }
    }

    /// `legion fleet.join machine=… replace=true` for a machine that is outside, and the signature.
    fn join(&mut self, at: usize) {
        let awake = self.awake();
        let Some(list) = self.highest(&awake) else {
            return;
        };
        let (key, name) = (self.players[at].key, self.players[at].name);
        let stands = list.list.machines.iter().any(|one| one.key == key);
        let out = is_gone(
            &list
                .list
                .removed
                .iter()
                .map(|gone| (gone.key, gone.pairing.clone(), gone.stolen))
                .collect::<Vec<Gone>>(),
            &key,
            None,
        );
        self.adopt(at, &list, true, &[]);
        let gone_here = is_gone(&self.players[at].shadow.as_ref().unwrap().gone, &key, None);
        if stands && !gone_here {
            return;
        }
        if out || gone_here {
            self.note("a removed machine with a new key");
            let seed = self.chance.bytes();
            let Own { key, door } = own(seed);
            let player = &mut self.players[at];
            (player.key, player.door) = (key, door);
            player.station.rekey(seed);
            player.touched = true;
            if let Some(shadow) = &mut player.shadow {
                shadow.own = key;
                shadow.tidy();
            }
        }
        let old = list.list.machines.iter().find(|one| one.name == name);
        let change = add(&self.players[at], "owner", old.map(|old| old.key));
        self.say(format!("{name} joins"));
        self.sign(at, &awake, &[change], false);
    }

    /// A list that nobody signed as it is.
    fn forged(&mut self) {
        let awake = self.awake();
        let Some(&at) = self.chance.one(&awake) else {
            return;
        };
        let Some(shadow) = &self.players[at].shadow else {
            return;
        };
        let mut list = SignedList::clone(&shadow.force.signed);
        let signer = self.chance.below(self.signers.len());
        let other = self.chance.one(&self.signers[signer].lists).cloned();
        let Some(other) = other.filter(|other| *other.signed != list) else {
            return;
        };
        match self.chance.below(5) {
            // The signature of another list.
            0 => list.sig.clone_from(&other.signed.sig),
            1 => list.list.clone_from(&other.signed.list),
            // The text for the relays of another one.
            2 => {
                list.relay.clone_from(&other.signed.relay);
                list.relay_sig.clone_from(&other.signed.relay_sig);
            }
            // A higher number.
            3 => list.list = list.list.replacen("\"n\":", "\"n\":9", 1),
            _ => {
                // One bit.
                let mut text = std::mem::take(&mut list.list).into_bytes();
                let place = self.chance.below(text.len());
                text[place] ^= 1;
                list.list = String::from_utf8(text).unwrap_or_default();
            }
        }
        let player = &mut self.players[at];
        player.touched = true;
        let refused = player.station.take(&list, None);
        assert!(refused.is_err(), "a list that nobody signed was taken");
        self.note("lists that nobody signed");
    }

    fn play(&mut self) {
        self.step += 1;
        if self.thief.is_none() && self.chance.yes(6) {
            let at = self.chance.below(self.players.len());
            self.thief = Some(at);
            self.note("a stolen machine");
            self.say(format!("{} is stolen", self.players[at].name));
        }
        match self.chance.below(100) {
            0..8 => {
                let at = self.chance.below(self.players.len());
                self.players[at].on ^= true;
            }
            8..28 => {
                let awake = self.awake();
                if let (Some(&from), Some(&to)) = (self.chance.one(&awake), self.chance.one(&awake))
                    && from != to
                {
                    self.exchange(from, to);
                }
            }
            28..38 => {
                // Anybody hands over any list that was ever made.
                let awake = self.awake();
                let signer = self.chance.below(self.signers.len());
                let list = self.chance.one(&self.signers[signer].lists).cloned();
                if let (Some(&at), Some(list)) = (self.chance.one(&awake), list) {
                    if self.chance.yes(90) {
                        self.offer(at, &list);
                    } else {
                        // By hand, and without saying that it may be another fleet.
                        self.adopt(at, &list, false, &[]);
                    }
                }
            }
            38..56 => self.act(),
            56..74 => self.act_of_the_thief(),
            74..88 => self.signing(),
            88..90 => self.new_code(),
            90..94 => {
                let awake = self.awake();
                if let Some(&at) = self.chance.one(&awake) {
                    self.join(at);
                }
            }
            94..96 => self.forged(),
            _ => {
                let at = self.chance.below(self.players.len());
                if self.is_honest(at) {
                    self.players[at].station.again(&mut self.chance);
                    self.players[at].touched = true;
                }
            }
        }
    }

    // -- What has to be true --

    fn check(&mut self) {
        for at in 0..self.players.len() {
            // What one machine does is not seen by another that it did not talk to.
            if std::mem::take(&mut self.players[at].touched) && self.is_honest(at) {
                self.check_one(at);
            }
        }
    }

    fn check_one(&mut self, at: usize) {
        let player = &self.players[at];
        let (name, station) = (player.name, &player.station);
        let Some(shadow) = &player.shadow else {
            assert_eq!(station.place(), Place::NoFleet);
            return;
        };
        let list = &shadow.force.list;

        // No message changes a list: the one in force was signed, by whoever this fleet belongs to.
        let signed = station.signed().unwrap();
        assert_eq!(signed, shadow.force.signed, "{name} has another list");
        let signer = self.signers.iter().find(|one| one.fleet == list.fleet);
        let known = &signer.unwrap().lists;
        assert!(known.iter().any(|one| one.signed == signed));
        // And the order never goes back.
        if let Some((fleet, rank)) = player.before
            && fleet == list.fleet
        {
            assert!(shadow.force.rank >= rank, "{name} went back");
        }

        let inside = list.machines.iter().any(|one| one.key == player.key);
        let place = if inside {
            Place::Inside
        } else {
            Place::Outside
        };
        assert_eq!(station.place(), place, "{name}");

        // Who is let in, and as what.
        let machines = self.players.iter().map(|one| one.key);
        for key in machines.chain(self.phones).chain([self.relay]) {
            let entry = list.machines.iter().find(|one| one.key == key);
            let relay = list.relays.iter().any(|one| one.key == key);
            let out = shadow.is_out(&key, None);
            let expected = if out || key == player.key {
                None
            } else if let Some(entry) = entry {
                Some(if inside {
                    entry.principal.as_str()
                } else {
                    "nobody"
                })
            } else {
                relay.then_some("nobody")
            };
            let pinned = station.pin(&key);
            let principal = pinned.as_ref().map(Pinned::principal);
            assert_eq!(principal, expected, "{name} and {}", self.name(&key));
            // Who is out and stands in the list may hand over another one, and nothing else.
            let offers = out && (entry.is_some() || relay);
            assert_eq!(
                station.may_offer(&key),
                offers,
                "{name} and {}",
                self.name(&key)
            );

            let phone = list.phones.iter().find(|one| one.key == key);
            let phone = phone.filter(|one| inside && !shadow.is_out(&key, Some(&one.pairing)));
            assert_eq!(station.phone(&key).as_ref(), phone, "{name} and a phone");

            let stolen = shadow.is_thief(&key)
                || shadow
                    .said
                    .iter()
                    .any(|said| said.key == key && said.stolen);
            assert_eq!(station.stolen(&[key]), stolen, "{name}: stolen");
        }

        // What keeps whom out, by whom, and whether it can end again.
        let blocked = station.blocked();
        let mut said: Vec<Said> = blocked
            .iter()
            .filter(|block| !block.signed)
            .map(|block| Said {
                key: block.key,
                pairing: block.pairing.clone(),
                by: block.by.clone(),
                stolen: block.stolen,
            })
            .collect();
        let mut expected = shadow.said.clone();
        said.sort();
        expected.sort();
        assert_eq!(said, expected, "{name}: blocks that nobody signed");
        let mut signed: Vec<Gone> = blocked
            .iter()
            .filter(|block| block.signed)
            .map(|block| (block.key, block.pairing.clone(), block.stolen))
            .collect();
        let mut expected = shadow.gone.clone();
        signed.sort();
        expected.sort();
        assert_eq!(signed, expected, "{name}: blocks that are signed");

        let asked = station.asked();
        let open: BTreeSet<&str> = asked.iter().map(|one| one.id.as_str()).collect();
        assert_eq!(open, shadow.open(), "{name}: open requests");

        let after = (list.fleet, shadow.force.rank);
        self.players[at].before = Some(after);
    }

    /// Everybody is on and meets everybody, until nobody has news. Then the person hands the list to
    /// whoever still cannot have it, and all have to agree.
    fn end(&mut self) {
        self.step += 1;
        self.say("all meet".to_owned());
        for player in &mut self.players {
            player.on = true;
        }
        let awake = self.awake();
        // Somebody signs once more, and takes out the thief.
        if self.highest(&awake).is_none() {
            self.new_code();
            self.check();
        }
        let fleet = self.fleet();
        let inside = |world: &World<S>, at: &usize| {
            let shadow = world.players[*at].shadow.as_ref();
            shadow.is_some_and(|shadow| shadow.force.list.fleet == fleet)
        };
        let here: Vec<usize> = awake
            .iter()
            .copied()
            .filter(|at| inside(self, at))
            .collect();
        let with = self.thief.map(|thief| Change::Remove {
            key: self.players[thief].key,
            pairing: None,
            stolen: true,
            ssh: Vec::new(),
        });
        let with: Vec<Change> = with.into_iter().collect();
        // One that did not hear of the others does it, so that there is something to pass on.
        let at = here[self.chance.below(here.len())];
        self.sign(at, &[at], &with, false);
        self.check();
        // Two that do not know of each other may have made two lists with one number, so once more
        // from the highest one.
        let highest = self.highest(&here).unwrap();
        let holder = *here
            .iter()
            .find(|at| self.players[**at].shadow.as_ref().unwrap().force.rank == highest.rank)
            .unwrap();
        self.sign(holder, &[holder], &with, false);
        let highest = self.highest(&here).unwrap();

        loop {
            let mut news = false;
            for from in &awake {
                for to in &awake {
                    news |= from != to && self.exchange(*from, *to);
                }
            }
            self.check();
            if !news {
                break;
            }
        }
        // Nobody can keep a list out: whoever finds or lets in one machine that has it has it too.
        for to in &awake {
            if !inside(self, to) {
                continue;
            }
            let force = self.players[*to].shadow.as_ref().unwrap().force.clone();
            if force.rank == highest.rank {
                self.note("the last list, by way of the others");
                continue;
            }
            for from in &awake {
                let other = self.players[*from].shadow.as_ref().unwrap();
                let (theirs, key) = (other.force.rank, self.players[*from].key);
                let has = inside(self, from) && theirs == highest.rank;
                let named = |list: &FleetList, key: &PeerKey| {
                    list.machines.iter().any(|one| one.key == *key)
                };
                let own = self.players[*to].key;
                // He dials it and is let in, whoever is blocked there, unless a signature or a block
                // of its own keeps him from dialling.
                let dials = named(&other.force.list, &own) && !other.is_out(&own, None);
                assert!(
                    !(has && dials && named(&force.list, &key)),
                    "{} has an old list, and {} could have brought the last one",
                    self.players[*to].name,
                    self.players[*from].name
                );
            }
            self.note("the last list, by the hand of a person");
        }

        // A person gives it to the rest by ssh, also to those that a thief took away.
        for to in &awake {
            let key = self.players[*to].key;
            if highest.list.machines.iter().any(|one| one.key == key) {
                self.adopt(*to, &highest, true, &[]);
            }
        }
        self.check();

        let members: Vec<usize> = awake
            .iter()
            .copied()
            .filter(|at| {
                let key = self.players[*at].key;
                highest.list.machines.iter().any(|one| one.key == key)
            })
            .collect();
        let thief = self.thief.map(|thief| self.players[thief].key);
        for at in &members {
            let player = &self.players[*at];
            assert_eq!(
                player.station.signed().unwrap(),
                highest.signed,
                "{} did not get the last list",
                player.name
            );
            let Some(thief) = thief else {
                continue;
            };
            // Of the thief nothing is left that he could come back by, or that he has caused.
            assert!(player.station.pin(&thief).is_none() && !player.station.may_offer(&thief));
            assert!(player.station.stolen(&[thief]));
            let blocked = player.station.blocked();
            assert!(blocked.iter().all(|block| !block.by.contains(&thief)));
            let asked = player.station.asked();
            assert!(asked.iter().all(|request| !request.by.contains(&thief)));
        }
    }
}

fn add<S>(player: &Player<S>, principal: &str, replaces: Option<PeerKey>) -> Change {
    Change::Add {
        machine: Machine {
            key: player.key,
            name: player.name.to_owned(),
            system: None,
            principal: principal.to_owned(),
            door: Some(player.door),
            addrs: Vec::new(),
            requires: Vec::new(),
        },
        replaces,
    }
}

/// Plays `count` histories, and says what to run again if one goes wrong.
fn play<S: Station>(count: u64, must_happen: &[&'static str]) {
    let given = std::env::var("LEGION_GAME_SEED").ok();
    let given = given.map(|seed| seed.parse::<u64>().expect("LEGION_GAME_SEED is a number"));
    let base = given.unwrap_or_else(|| {
        let mut seed = [0; 8];
        getrandom::fill(&mut seed).unwrap();
        // Short enough to copy.
        u64::from_le_bytes(seed) >> 24
    });
    let count = if given.is_some() { 1 } else { count };
    println!("{count} histories from the seed {base}");
    let (next, tally) = (AtomicU64::new(0), Tally::default());
    let threads = std::thread::available_parallelism().map_or(1, |count| count.get().min(8));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let number = next.fetch_add(1, Ordering::Relaxed);
                    if number >= count {
                        return;
                    }
                    history::<S>(base.wrapping_add(number), &tally);
                }
            });
        }
    });
    let happened = tally.0.into_inner().unwrap();
    println!("{happened:#?}");
    if given.is_none() {
        for what in must_happen {
            assert!(happened.contains_key(what), "never happened: {what}");
        }
    }
}

fn history<S: Station>(seed: u64, tally: &Tally) {
    let world = std::cell::RefCell::new(None);
    let played = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut world = world.borrow_mut();
        let world = world.insert(World::<S>::new(seed));
        world.check();
        for _ in 0..15 + world.chance.below(50) {
            world.play();
            world.check();
        }
        world.end();
    }));
    let world = match world.try_borrow() {
        Ok(world) => world,
        Err(_) => panic!("the history of the seed {seed} went wrong"),
    };
    if let Err(panic) = played {
        let log = world.as_ref().map(|world| world.log.join("\n"));
        eprintln!("{}", log.unwrap_or_default());
        eprintln!("The history of LEGION_GAME_SEED={seed} went wrong.");
        std::panic::resume_unwind(panic);
    }
    if let Some(world) = &*world {
        tally.add(&world.happened);
    }
}

/// What a game has to have in it to mean something.
const SOMETIMES: [&str; 11] = [
    "a stolen machine",
    "blocks by the thief",
    "blocks that ended with a signature",
    "removals of a list that is not the newer",
    "two lists with one number",
    "a list that came through a blocked machine",
    "a new code",
    "a removed machine with a new key",
    "a machine that the thief has moved",
    "lists that nobody signed",
    "the last list, by way of the others",
];

#[test]
fn ten_thousand_histories_keep_the_rules() {
    play::<Rules>(10_000, &SOMETIMES);
}

#[test]
fn a_hundred_histories_keep_the_rules_on_the_disk() {
    let _quick = crate::config::testing::skip_disk_flushes();
    play::<Disk>(100, &SOMETIMES[..5]);
}

/// Without this the seed of a failure would be worth nothing.
#[test]
fn the_same_seed_is_the_same_history() {
    let [one, two] = [7, 7].map(|seed| {
        let tally = Tally::default();
        history::<Rules>(seed, &tally);
        tally.0.into_inner().unwrap()
    });
    assert!(!one.is_empty());
    assert_eq!(one, two);
}

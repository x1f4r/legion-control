//! The key of this machine, and the book of those that it lets in.
//!
//! - `key.rs`: the machine's own key.
//! - `book.rs`: what `fleet.json` holds and the rules by which it changes, without files or clock.
//! - `file.rs`: the same as bytes, which are read as a whole or not at all.
//! - `rights.rs`: what a key may do here, worked out from the book, mesh.toml and policy.toml.
//! - `files.rs`: locks and writing, also for the other files that decide about trust.
//!
//! Here they come together: [`PeerBook`] reads, changes under the lock, and answers.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::peers::{
    Block, Change, FleetList, KeyUntil, ListError, Phone, RelayList, Request, SignedList,
};
use legion_wire::{PeerKey, PeerRef, VERSION};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::config::{ConfigStore, NodeFile, NodeName};
use crate::ctx::Door;
use crate::mesh_config::MeshFile;
use crate::node::Call;
use crate::paths::Paths;
use crate::pinned::Pinned;
use crate::policy::Policy;

mod book;
pub(crate) mod edit;
mod file;
pub(crate) mod files;
mod key;
mod rights;

use book::{Book, Opened, at_text};
pub use key::MachineKey;
use rights::{Here, Own, Rights};

/// The system of a machine that has only one and names none, as `hello` reports it.
const ONLY_SYSTEM: &str = "default";
/// How often a list that could not be written is tried again.
const WRITE_AGAIN: Duration = Duration::from_secs(10);
/// How long `meta.doctor` tells of a move to another fleet.
const TELL_OF_MOVE: SignedDuration = SignedDuration::from_hours(30 * 24);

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
    /// Keys that are out now, or are known to be stolen only now.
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
/// Its answers come from memory. They follow what this process changes at once, and what another
/// one changes, also in mesh.toml and policy.toml, with the next [`reload`](PeerBook::reload).
#[derive(Clone)]
pub struct PeerBook {
    inner: Arc<Inner>,
    #[cfg(any(test, feature = "testing"))]
    memory: Option<Arc<testing::MemoryTrust>>,
}

struct Inner {
    paths: Paths,
    config: ConfigStore,
    /// What is known now. Replaced as a whole.
    state: RwLock<Arc<State>>,
    /// Held by whoever reads the file again or changes it, one at a time in this process.
    kept: Mutex<Kept>,
    changes: watch::Sender<u64>,
    write_again: Duration,
}

/// What the answers are made of.
struct State {
    book: Option<Arc<Book>>,
    here: Here,
    rights: Rights,
    /// What is wrong with fleet.json.
    file: Option<Unusable>,
    /// Why a list that counts is not on the disk yet.
    unwritten: Option<String>,
}

/// The book in a file, or why it is none.
type Read = Result<Arc<Book>, Unusable>;

/// What is remembered from one reading of the file to the next.
#[derive(Default)]
struct Kept {
    /// The bytes that were there last, and what was in them.
    seen: Option<(Vec<u8>, Read)>,
    /// What could not be written, and why.
    unwritten: Option<(Arc<Book>, String)>,
    /// Whether a thread is there that tries again.
    trying: bool,
}

/// What lies on the disk.
enum Found {
    Nothing,
    Unusable(Unusable),
    Book(Arc<Book>),
}

/// Why fleet.json gives no book on a machine that had one.
///
/// Only one that is lost gets another in its place, by [`PeerBook::adopt`]. In the others a good
/// book may stand, with blocks that nobody else knows of.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Unusable {
    /// It is gone, or damaged.
    Lost(String),
    /// It is there and cannot be read for now.
    Closed(String),
    /// It is whole, and this version does not know what it says, as after an update that was undone.
    Unknown(String),
}

impl Unusable {
    fn why(&self) -> &str {
        match self {
            Unusable::Lost(why) | Unusable::Closed(why) | Unusable::Unknown(why) => why,
        }
    }

    fn hint(&self) -> String {
        let first = match self {
            Unusable::Lost(_) => return REPAIR.to_owned(),
            Unusable::Closed(_) => "Make it a file that the account legion runs as can read",
            Unusable::Unknown(_) => {
                "It is not damaged, and another version of legion wrote it: update this one with `legion meta.update`"
            }
        };
        format!(
            "{first}, and everything is as it was. If that cannot be done, move it away, which ends the blocks that nobody signed. After that: {REPAIR}"
        )
    }
}

impl PeerBook {
    /// Reads what there is. It never fails: a file that cannot be read means no fleet, and
    /// [`problems`](PeerBook::problems) says so.
    pub fn open(paths: &Paths) -> PeerBook {
        PeerBook::open_with(paths, WRITE_AGAIN)
    }

    fn open_with(paths: &Paths, write_again: Duration) -> PeerBook {
        let config = ConfigStore::new(paths.config_dir());
        let here = Here::read(paths, &config);
        let inner = Inner {
            paths: paths.clone(),
            config,
            state: RwLock::new(Arc::new(State {
                book: None,
                rights: Rights::none(Default::default()),
                here,
                file: None,
                unwritten: None,
            })),
            kept: Mutex::new(Kept::default()),
            changes: watch::Sender::new(0),
            write_again,
        };
        let found = inner.look(&mut inner.kept());
        inner.publish(&inner.kept(), &found);
        // Whoever asks for changes waits for the next one and not for this.
        inner.changes.send_replace(0);
        PeerBook {
            inner: Arc::new(inner),
            #[cfg(any(test, feature = "testing"))]
            memory: None,
        }
    }

    /// A book that takes its answers from memory, for a test that needs no list on disk.
    #[cfg(any(test, feature = "testing"))]
    pub fn in_memory(trust: Arc<testing::MemoryTrust>) -> PeerBook {
        let nowhere = std::env::temp_dir().join("legion-trust-in-memory-has-no-folder");
        PeerBook {
            memory: Some(trust),
            ..PeerBook::open(&Paths::under(nowhere))
        }
    }

    fn state(&self) -> Arc<State> {
        self.inner.state()
    }

    /// Where this machine stands.
    pub fn place(&self) -> Place {
        self.state().rights.place
    }

    /// The key of its fleet.
    pub fn fleet(&self) -> Option<PeerKey> {
        Some(self.state().book.as_ref()?.fleet())
    }

    /// The list in force.
    pub fn list(&self) -> Option<Arc<FleetList>> {
        Some(Arc::clone(&self.state().book.as_ref()?.list.list))
    }

    /// The same as it was signed, to be handed on.
    pub fn signed(&self) -> Option<Arc<SignedList>> {
        Some(Arc::clone(&self.state().book.as_ref()?.list.signed))
    }

    /// The short name of the list in force, and nothing without one.
    pub fn rev(&self) -> String {
        self.signed().map(|signed| signed.rev()).unwrap_or_default()
    }

    /// Who the machine or relay with this key is, or `None` if it may not even connect. Asked in the
    /// handshake and for every stream, so it neither reads the disk nor waits.
    pub fn pin(&self, key: &PeerKey) -> Option<Pinned> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(memory) = &self.memory {
            return memory.pin(key);
        }
        self.state().rights.pin(key).cloned()
    }

    /// The phone with this key, if the list has one that is not blocked here. What it may do stands
    /// in devices.json.
    pub fn phone(&self, key: &PeerKey) -> Option<Phone> {
        self.state().rights.phone(key).cloned()
    }

    /// Whether a machine still has the right it was given when it was pinned. Asked for a machine or
    /// a relay only: a device or a guest has his right elsewhere, and none here.
    pub fn still(&self, who: &Pinned) -> bool {
        who.is_machine()
            && self
                .pin(who.key())
                .is_some_and(|now| now.principal() == who.principal())
    }

    /// The keys of a machine: several if it has several systems and none was named. Never one that
    /// is blocked here.
    pub fn find(&self, to: &PeerRef) -> Vec<PeerKey> {
        let state = self.state();
        let Some(book) = &state.book else {
            return Vec::new();
        };
        let machines = book.list.list.machines.iter();
        machines
            .filter(|one| {
                one.name == to.machine
                    && to
                        .system
                        .as_deref()
                        .is_none_or(|asked| one.system.as_deref().unwrap_or(ONLY_SYSTEM) == asked)
                    && !state.rights.is_out(&one.key, None)
            })
            .map(|one| one.key)
            .collect()
    }

    /// Whether this key may hand us a list although it has no right here: it is blocked, and still
    /// stands in our list.
    pub fn may_offer(&self, key: &PeerKey) -> bool {
        self.state().rights.may_offer(key)
    }

    /// What a key stands for already, in words such as "the machine tower": this machine or its
    /// guest door, any entry of the list, or a key that is out. `None` if it is free to be the key of
    /// somebody new.
    pub fn stands_for(&self, key: &PeerKey) -> Option<String> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(known) = self.memory.as_ref().and_then(|memory| memory.pin(key)) {
            return Some(format!("the machine {}", known.name()));
        }
        let state = self.state();
        if let Ok(Some(own)) = &state.here.own {
            if own.key == *key {
                return Some("this machine".to_owned());
            }
            if own.door == *key {
                return Some("the guest door of this machine".to_owned());
            }
        }
        let list = &state.book.as_ref()?.list.list;
        for machine in &list.machines {
            if machine.key == *key {
                return Some(format!("the machine {}", machine.name));
            }
            if machine.door == Some(*key) {
                return Some(format!("the guest door of {}", machine.name));
            }
        }
        if let Some(phone) = list.phones.iter().find(|phone| phone.key == *key) {
            return Some(format!("the phone {}", phone.name));
        }
        if let Some(relay) = list.relays.iter().find(|relay| relay.key == *key) {
            return Some(format!("the relay {}", relay.url));
        }
        let gone = state.rights.blocks().iter().find(|block| block.key == *key);
        gone.map(|block| format!("{}, which was blocked or removed", block.name))
    }

    /// Takes a list of our fleet, whoever brings it. Its removals count in any case, and the rest if
    /// it is newer than ours.
    ///
    /// If it cannot be written it counts from memory all the same, and is tried again every ten
    /// seconds. [`problems`](PeerBook::problems) says so.
    pub fn take(&self, list: &SignedList) -> Result<Took, ErrorBody> {
        // Another program may have brought this machine into a fleet since we looked last.
        let fleet = self.fleet().or_else(|| {
            self.reload();
            self.fleet()
        });
        let state = self.state();
        let Some(fleet) = fleet else {
            return Err(match &state.file {
                Some(why) => self.inner.unusable(why),
                None => no_fleet(),
            });
        };
        // The one we have, as most of them are.
        if state
            .book
            .as_ref()
            .is_some_and(|book| *book.list.signed == *list)
        {
            return Ok(Took::default());
        }
        // Checked before anybody has to wait for it.
        let opened = match Opened::check(&fleet, list) {
            Err(ListError::OtherFleet) => {
                self.reload();
                Opened::check(&self.fleet().unwrap_or(fleet), list)
            }
            opened => opened,
        }?;
        self.inner.take(&opened)
    }

    /// Trusts a fleet for the first time, or goes over to another one with `replace`. The caller has
    /// checked that whoever asks may do so; `by` and `door` are written down.
    ///
    /// The removals of the old list end, and so do requests that were answered. Blocks that nobody
    /// signed and open requests stay. With the fleet this machine is in already it is the same as
    /// [`take`](PeerBook::take), but for an error if the list cannot be written, and it repairs a
    /// file that is lost or damaged. One that only cannot be read for now, or that another version of
    /// legion wrote, stays as it is, with an error.
    pub fn adopt(
        &self,
        fleet: &PeerKey,
        list: &SignedList,
        replace: bool,
        by: &[PeerKey],
        door: Door,
    ) -> Result<Took, ErrorBody> {
        let opened = Opened::check(fleet, list)?;
        let inner = &self.inner;
        let mut kept = inner.kept();
        let lock = files::hold(&inner.lock())?;
        let found = inner.look(&mut kept);
        let old = match &found {
            Found::Book(book) => Some(Arc::clone(book)),
            Found::Nothing => None,
            // What is left of it still says which fleet this machine is in.
            Found::Unusable(Unusable::Lost(_)) => inner.salvage(&kept).map(Arc::new),
            Found::Unusable(why) => return Err(inner.unusable(why)),
        };
        let moved = |from| Moved {
            from,
            at: at_text(Timestamp::now()),
            by: by.to_vec(),
            door,
        };
        let (book, took) = Book::adopt(old.as_deref(), opened, replace, moved)?;
        inner.write(&mut kept, &book)?;
        drop(lock);
        inner.publish(&kept, &Found::Book(Arc::new(book)));
        Ok(took)
    }

    /// The last move to another fleet.
    pub fn moved(&self) -> Option<Moved> {
        self.state().book.as_ref()?.moved.clone()
    }

    /// Lets a key in no longer, at once and on this machine only.
    pub fn block(&self, block: Block) -> Result<(), ErrorBody> {
        self.inner.change(|book, own| book.block(block, &own.key))
    }

    /// Ends a block that nobody signed.
    pub fn unblock(&self, key: &PeerKey) -> Result<(), ErrorBody> {
        self.inner.change(|book, _| book.unblock(key))
    }

    /// Every key that is out here: blocked by this machine, or removed by a list, which
    /// [`Block::signed`] tells. A key can be there as both.
    pub fn blocked(&self) -> Vec<Block> {
        self.state().rights.blocks().to_vec()
    }

    /// Writes down what `call` asks for, until a person signs it or throws it away. Somebody who asks
    /// for the same again gets the request that is open already.
    ///
    /// A call through the door [`Door::Mesh`] that names no peer is one of somebody who holds the
    /// line of an invitation, and is written down as `line`.
    pub fn ask(&self, change: Change, call: &Call) -> Result<Request, ErrorBody> {
        let inner = &self.inner;
        let state = self.state();
        let pinned = call.pinned.as_deref();
        let asked_as = call.as_principal.as_deref();
        let who = state.here.policy.resolve(asked_as, pinned);
        let request = Request {
            id: String::new(),
            at: String::new(),
            on: inner.name(&state),
            door: if call.door == Door::Mesh && call.peer.is_none() {
                "line".to_owned()
            } else {
                call.door.as_str().to_owned()
            },
            by: call.behalf(),
            who: who.unwrap_or_else(|_| pinned.or(asked_as).unwrap_or_default().to_owned()),
            change,
        };
        inner.change(|book, own| book.ask(request, &own.key, Timestamp::now()))
    }

    /// The requests that are open.
    pub fn asked(&self) -> Vec<Request> {
        let state = self.state();
        let book = state.book.as_ref();
        book.map(|book| book.open_requests().cloned().collect())
            .unwrap_or_default()
    }

    /// Whether one of these keys was stolen, as a list says or this machine by itself. What such a
    /// key has made ends: guests, grants, forwards, sessions and jobs.
    pub fn stolen(&self, by: &[PeerKey]) -> bool {
        !by.is_empty() && {
            let state = self.state();
            by.iter().any(|key| state.rights.stolen.contains(key))
        }
    }

    /// What a relay gets: the text about the list in force, and the temporary keys of this machine.
    pub fn relay_list(&self, until: Vec<KeyUntil>) -> Option<RelayList> {
        let signed = self.signed()?;
        Some(RelayList {
            v: VERSION,
            relay: signed.relay.clone(),
            relay_sig: signed.relay_sig.clone(),
            until,
        })
    }

    /// Reads fleet.json, the key of this machine, mesh.toml and policy.toml again, and says whether
    /// anything is different.
    pub fn reload(&self) -> bool {
        let mut kept = self.inner.kept();
        let found = self.inner.look(&mut kept);
        self.inner.publish(&kept, &found)
    }

    /// Changes its number with every change, whoever made it.
    pub fn changed(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    /// What is wrong, in sentences for `meta.doctor`.
    pub fn problems(&self) -> Vec<String> {
        self.state().problems(Timestamp::now())
    }
}

impl Inner {
    fn state(&self) -> Arc<State> {
        Arc::clone(&self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn file(&self) -> PathBuf {
        self.paths.state_dir().join("mesh").join("fleet.json")
    }

    /// The lock that everybody takes who changes the file.
    fn lock(&self) -> PathBuf {
        self.file().with_file_name("fleet.lock")
    }

    /// Reads the file, or remembers it if its bytes are the same as last time, and adds what could
    /// not be written yet.
    fn look(&self, kept: &mut Kept) -> Found {
        let bytes = match files::read(&self.file(), file::MOST) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                // Whoever deletes the file means it, so nothing comes back from memory.
                kept.seen = None;
                kept.unwritten = None;
                return if self.lock().exists() {
                    Found::Unusable(Unusable::Lost("it is missing".to_owned()))
                } else {
                    Found::Nothing
                };
            }
            Err(why) => {
                kept.seen = None;
                return Found::Unusable(Unusable::Closed(why));
            }
        };
        if kept.seen.as_ref().is_none_or(|(seen, _)| *seen != bytes) {
            let book = file::read(&bytes).map(Arc::new);
            kept.seen = Some((bytes, book));
        }
        let Some((_, book)) = &kept.seen else {
            return Found::Nothing;
        };
        let book = match book {
            Ok(book) => Arc::clone(book),
            Err(why) => return Found::Unusable(why.clone()),
        };
        let book = match &kept.unwritten {
            Some((more, _)) if more.fleet() == book.fleet() => {
                let mut whole = Book::clone(&book);
                whole.merge(more);
                if whole.same(&book) {
                    // Another program has written it meanwhile.
                    kept.unwritten = None;
                }
                Arc::new(whole)
            }
            // It went over to another fleet meanwhile, whose lists know nothing of ours.
            Some(_) => {
                kept.unwritten = None;
                book
            }
            None => book,
        };
        // The next change writes them down.
        let own = MachineKey::load(&self.paths).ok().flatten();
        let other = own.and_then(|own| book.with_ids_of(&Own::from(&own).key));
        Found::Book(other.map_or(book, Arc::new))
    }

    /// What is left when the file is no book any more: the list in it, and what has counted from
    /// memory because it could not be written yet. That one is never forgotten for an older list, or
    /// somebody whom only it has removed would come in again.
    fn salvage(&self, kept: &Kept) -> Option<Book> {
        let bytes = kept.seen.as_ref().map(|(bytes, _)| bytes);
        let list = bytes.and_then(|bytes| file::salvage(bytes)).map(Book::new);
        let unwritten = kept.unwritten.as_ref().map(|(more, _)| Book::clone(more));
        match (list, unwritten) {
            (Some(list), Some(mut more)) if list.fleet() == more.fleet() => {
                more.merge(&list);
                Some(more)
            }
            // Another program has gone over to another fleet before the file was damaged.
            (Some(list), _) => Some(list),
            (None, more) => more,
        }
    }

    /// Writes the book, if anything in it is not on the disk yet.
    fn write(&self, kept: &mut Kept, book: &Book) -> Result<(), ErrorBody> {
        let path = self.file();
        let bytes = file::write(book).map_err(|why| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be written: {why}.", path.display()),
            )
        })?;
        if kept.seen.as_ref().is_none_or(|(seen, _)| *seen != bytes) {
            files::write(&path, &bytes)?;
            kept.seen = Some((bytes, Ok(Arc::new(book.clone()))));
        }
        kept.unwritten = None;
        Ok(())
    }

    /// Changes the book under the lock, from what is on the disk then. If it cannot be written,
    /// nothing has changed.
    fn change<T>(
        &self,
        change: impl FnOnce(&mut Book, &Own) -> Result<T, ErrorBody>,
    ) -> Result<T, ErrorBody> {
        let mut kept = self.kept();
        // Without a fleet there is nothing to lock, and no folder is made.
        if let Found::Nothing = self.look(&mut kept) {
            return Err(no_fleet());
        }
        let own = Own::from(&MachineKey::load(&self.paths)?.ok_or_else(no_key)?);
        let lock = files::hold(&self.lock())?;
        let mut book = match self.look(&mut kept) {
            Found::Book(book) => Book::clone(&book),
            Found::Nothing => return Err(no_fleet()),
            Found::Unusable(why) => return Err(self.unusable(&why)),
        };
        let done = change(&mut book, &own)?;
        self.write(&mut kept, &book)?;
        drop(lock);
        self.publish(&kept, &Found::Book(Arc::new(book)));
        Ok(done)
    }

    /// Takes a list that was checked. It counts also if it cannot be written.
    fn take(self: &Arc<Self>, list: &Opened) -> Result<Took, ErrorBody> {
        let mut kept = self.kept();
        let lock = files::hold(&self.lock());
        let before = match self.look(&mut kept) {
            Found::Book(book) => book,
            Found::Nothing => return Err(no_fleet()),
            Found::Unusable(why) => return Err(self.unusable(&why)),
        };
        if before.fleet() != list.list.fleet {
            return Err(ListError::OtherFleet.into());
        }
        let mut book = Book::clone(&before);
        let took = book.take(list);
        let written = lock.and_then(|lock| {
            self.write(&mut kept, &book)?;
            drop(lock);
            Ok(())
        });
        let book = Arc::new(book);
        // If the list has changed nothing, no more waits to be written than before.
        if let Err(error) = written
            && !book.same(&before)
        {
            kept.unwritten = Some((Arc::clone(&book), error.message));
            self.try_again(&mut kept);
        }
        self.publish(&kept, &Found::Book(book));
        Ok(took)
    }

    /// Starts a thread that writes what could not be written, as soon as it can. It ends when that
    /// is done, or when nobody has the book any more.
    fn try_again(self: &Arc<Self>, kept: &mut Kept) {
        if kept.trying {
            return;
        }
        let (pause, inner) = (self.write_again, Arc::downgrade(self));
        let again = move || {
            loop {
                std::thread::sleep(pause);
                if Weak::upgrade(&inner).is_none_or(|inner| inner.write_late()) {
                    return;
                }
            }
        };
        let thread = std::thread::Builder::new().name("legion-fleet-json".to_owned());
        // Without a thread the next list or change writes it.
        kept.trying = thread.spawn(again).is_ok();
    }

    /// Writes what could not be written before, and says whether nothing is left to do.
    fn write_late(&self) -> bool {
        let mut kept = self.kept();
        let lock = files::hold(&self.lock());
        let found = self.look(&mut kept);
        if let (Ok(_lock), Found::Book(book), Some(_)) = (&lock, &found, &kept.unwritten) {
            let book = Arc::clone(book);
            if let Err(error) = self.write(&mut kept, &book)
                && let Some((_, why)) = &mut kept.unwritten
            {
                *why = error.message;
            }
        }
        drop(lock);
        self.publish(&kept, &found);
        kept.trying = kept.unwritten.is_some();
        !kept.trying
    }

    /// Works out the rights from what was found, and says whether anything is different. Whoever
    /// calls this holds `kept`, so nobody else does it at the same time.
    fn publish(&self, kept: &Kept, found: &Found) -> bool {
        let old = self.state();
        let here = Here::read(&self.paths, &self.config);
        let (book, file) = match found {
            Found::Book(book) => (Some(Arc::clone(book)), None),
            Found::Unusable(why) => (None, Some(why.clone())),
            Found::Nothing => (None, None),
        };
        let unwritten = kept.unwritten.as_ref().map(|(_, why)| why.clone());
        let same_book = match (&old.book, &book) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new) || old.same(new),
            (None, None) => true,
            _ => false,
        };
        if same_book && old.file == file && old.unwritten == unwritten && old.here.same(&here) {
            return false;
        }
        let rights = match &book {
            Some(book) => Rights::of(book, &here),
            // What was stolen does not come back because a file is lost.
            None => Rights::none(old.rights.stolen.clone()),
        };
        let state = State {
            book,
            here,
            rights,
            file,
            unwritten,
        };
        *self.state.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(state);
        let number = self.changes.borrow().wrapping_add(1);
        self.changes.send_replace(number);
        true
    }

    /// What this machine is called: as the list says, or else as it calls itself.
    fn name(&self, state: &State) -> String {
        let listed = state.book.as_ref().and_then(|book| {
            let own = state.here.own.as_ref().ok()?.as_ref()?.key;
            let machines = &book.list.list.machines;
            machines.iter().find(|one| one.key == own)
        });
        if let Some(machine) = listed {
            return machine.name.clone();
        }
        let file = self.config.get::<NodeFile>().ok();
        file.and_then(|file| file.name.as_ref().map(NodeName::to_string))
            .unwrap_or_else(|| NodeName::from_host().to_string())
    }

    fn unusable(&self, file: &Unusable) -> ErrorBody {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} cannot be used: {}.", self.file().display(), file.why()),
        )
        .with_hint(file.hint())
    }
}

/// What brings a fleet.json back. The key of this machine still stands in the list, so nobody has to
/// sign anything.
const REPAIR: &str = "Run `legion fleet.join machine=<this machine>` on another machine of the fleet, or `legion join` here with a line from `legion fleet.invite`.";

fn no_fleet() -> ErrorBody {
    ErrorBody::new(ErrorCode::NotFound, "This machine is in no fleet.").with_hint(
        "Run `legion sign` to make one, or `legion join` with a line from `legion fleet.invite` of a machine that is in one.",
    )
}

fn no_key() -> ErrorBody {
    ErrorBody::new(
        ErrorCode::NotFound,
        "This machine has lost its key, so it is nobody in its fleet.",
    )
    .with_hint("Make a new one with `legion node restart --new-key`, and join the fleet again.")
}

impl Here {
    fn read(paths: &Paths, config: &ConfigStore) -> Here {
        let (policy, policy_problem) = Policy::load_or_owner_only(config);
        Here {
            own: MachineKey::load(paths).map(|key| key.as_ref().map(Own::from)),
            lower: MeshFile::load(paths, config).map(|file| file.principals),
            policy,
            policy_problem,
        }
    }

    fn same(&self, other: &Here) -> bool {
        let text = |error: &Option<ErrorBody>| error.as_ref().map(|error| error.message.clone());
        let own = match (&self.own, &other.own) {
            (Ok(one), Ok(other)) => one == other,
            (Err(one), Err(other)) => one.message == other.message,
            _ => false,
        };
        let lower = match (&self.lower, &other.lower) {
            (Ok(one), Ok(other)) => one == other,
            (Err(one), Err(other)) => one.message == other.message,
            _ => false,
        };
        // The store gives the same one as long as the file is the same. While it cannot be read, each
        // look makes a new one that says the same.
        let policy = match (&self.policy_problem, &other.policy_problem) {
            (None, None) => Arc::ptr_eq(&self.policy, &other.policy),
            _ => text(&self.policy_problem) == text(&other.policy_problem),
        };
        own && lower && policy
    }
}

impl State {
    fn problems(&self, now: Timestamp) -> Vec<String> {
        let mut problems = Vec::new();
        if let Some(file) = &self.file {
            problems.push(format!(
                "This machine lets nobody in, because state/mesh/fleet.json cannot be used: {}. {}",
                file.why(),
                file.hint()
            ));
        }
        if let Err(error) = &self.here.own {
            problems.push(in_one(error));
        }
        if let Some(why) = &self.unwritten {
            problems.push(format!(
                "A newer list of the fleet counts here, but is not on the disk yet and would be lost with a restart: {why} It is tried again every {} seconds.",
                WRITE_AGAIN.as_secs()
            ));
        }
        let Some(book) = &self.book else {
            return problems;
        };
        // What is wrong with these two files matters only where somebody could come in.
        if let Err(error) = &self.here.lower {
            problems.push(format!(
                "This machine lets nobody in, because of mesh.toml: {}",
                in_one(error)
            ));
        }
        if let Some(error) = &self.here.policy_problem {
            problems.push(format!(
                "Every machine but one that is the owner here is refused, because of policy.toml: {}",
                in_one(error)
            ));
        }
        match &self.here.own {
            Ok(None) => problems.push(in_one(&no_key())),
            Ok(Some(own)) if self.rights.place == Place::Outside => {
                let blocks = self.rights.blocks().iter();
                let mut gone = blocks.filter(|block| block.signed && block.key == own.key);
                problems.push(if gone.next().is_some() {
                    "This machine was removed from its fleet, and its key cannot come back. To join again, make a new one with `legion node restart --new-key`, and run `legion fleet.join` with `replace=true` on another machine.".to_owned()
                } else {
                    format!(
                        "This machine does not stand in the list of its fleet, so the others do not let it in yet. Its request waits for `legion sign` at another machine, which must show the key {}. If there is none, run `legion fleet.join` for this machine there.",
                        own.key.short()
                    )
                });
            }
            _ => {}
        }
        problems.extend(self.rights.problems.iter().cloned());
        if let Some(moved) = &book.moved
            && moved
                .at
                .parse::<Timestamp>()
                .is_ok_and(|at| now.duration_since(at) < TELL_OF_MOVE)
        {
            let by: Vec<String> = moved.by.iter().map(PeerKey::short).collect();
            let by = if by.is_empty() {
                "somebody at this machine".to_owned()
            } else {
                by.join(", ")
            };
            problems.push(format!(
                "This machine went over from the fleet {} to {} at {}, by {by} ({}). If you did not want that, take it back with `legion fleet.join` and `replace=true` on a machine of the old fleet.",
                moved.from.short(),
                book.fleet().short(),
                moved.at,
                moved.door
            ));
        }
        problems
    }
}

/// An error with its hint, as one text.
fn in_one(error: &ErrorBody) -> String {
    match &error.hint {
        Some(hint) => format!("{} {hint}", error.message),
        None => error.message.clone(),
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
                .insert(key, Pinned::from_machine(key, name, Some(principal)));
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
mod game;
#[cfg(test)]
mod tests;

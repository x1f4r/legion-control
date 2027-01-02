//! What `fleet.json` holds, and every rule by which it changes.
//!
//! Nothing here reads a file, a clock or a policy, so the rules can be tried out by themselves. The
//! signature of a list, and whether it is one at all, is checked by [`Opened::check`] before
//! anything in it counts.
//!
//! Two things say that a key is out: a list, under `removed`, and a block of this machine. What a
//! list says holds for good in its fleet, also if that list is not the one in force. What this
//! machine says by itself ends again. So the two are kept apart even for the same key, and nobody
//! can turn his own block into a signed one.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::peers::{
    Block, Change, FleetList, ListError, MAX_BLOCKS, MAX_REQUESTS, MAX_SSH, Rank, Removed, Request,
    SignedList,
};
use legion_wire::{PeerKey, VERSION};

use super::{Moved, Took};

/// What a block counts for at least. One with ssh keys counts for its size, up to 33 KiB.
const BLOCK: usize = 1024;
/// The most that all blocks together count for, so that there are never more than [`MAX_BLOCKS`].
const ALL_BLOCKS: usize = MAX_BLOCKS * BLOCK;
/// The most one request may hold: a removal with every ssh key it may name.
const MAX_REQUEST: usize = 40 * 1024;
/// The most keys a block or a request names as those it was made for, as `Call::behalf` gives.
const MAX_BY: usize = 8;
/// How long an answered request is kept. Until then it can become open again.
const ANSWERED: SignedDuration = SignedDuration::from_hours(30 * 24);

/// A list whose signature, form and place in the order were checked.
#[derive(Clone, Debug)]
pub(super) struct Opened {
    pub signed: Arc<SignedList>,
    pub list: Arc<FleetList>,
    pub rank: Rank,
}

impl Opened {
    pub(super) fn check(fleet: &PeerKey, signed: &SignedList) -> Result<Opened, ListError> {
        let (list, rank) = signed.open(fleet)?;
        Ok(Opened {
            signed: Arc::new(signed.clone()),
            list: Arc::new(list),
            rank,
        })
    }
}

/// Everything in `fleet.json`.
#[derive(Clone, Debug)]
pub(super) struct Book {
    pub list: Opened,
    pub moved: Option<Moved>,
    /// What a list said and what this machine said, apart by [`Block::signed`].
    pub blocked: Vec<Block>,
    /// Open ones and answered ones; see [`Book::open_requests`].
    pub asked: Vec<Request>,
}

impl Book {
    /// The book of a machine that has just been given its first list.
    pub(super) fn new(list: Opened) -> Book {
        let mut book = Book {
            list,
            moved: None,
            blocked: Vec::new(),
            asked: Vec::new(),
        };
        book.settle();
        book
    }

    /// The book of a machine that has no list yet and is about to get this one: nothing stands in it
    /// but the fleet.
    fn before(list: &Opened) -> Book {
        Book::new(Opened {
            signed: Arc::new(SignedList {
                v: 0,
                list: String::new(),
                sig: String::new(),
                relay: String::new(),
                relay_sig: String::new(),
            }),
            list: Arc::new(scratch(list.list.fleet)),
            rank: Rank {
                n: 0,
                hash: [0; 32],
            },
        })
    }

    /// Whether it says the same as another one.
    pub(super) fn same(&self, other: &Book) -> bool {
        self.list.signed == other.list.signed
            && self.moved == other.moved
            && self.blocked == other.blocked
            && self.asked == other.asked
    }

    /// Adds what lists of the same fleet said to another book of this machine: the higher list, and
    /// everybody they took out.
    pub(super) fn merge(&mut self, other: &Book) {
        let removed: Vec<Removed> = other
            .blocked
            .iter()
            .filter(|block| block.signed)
            .map(|block| Removed {
                key: block.key,
                pairing: block.pairing.clone(),
                name: block.name.clone(),
                at: block.at.clone(),
                stolen: block.stolen,
                ssh: block.ssh.clone(),
            })
            .collect();
        self.absorb(&removed);
        self.take(&other.list);
    }

    /// The fleet this machine is in.
    pub(super) fn fleet(&self) -> PeerKey {
        self.list.list.fleet
    }

    /// Takes a rightly signed list of our fleet: its removals in any case, and the rest if it is
    /// higher in the order.
    pub(super) fn take(&mut self, incoming: &Opened) -> Took {
        self.watched(|book| {
            book.absorb(&incoming.list.removed);
            if incoming.rank <= book.list.rank {
                return Took::default();
            }
            let took = compare(&book.list.list, &incoming.list);
            book.list = incoming.clone();
            took
        })
    }

    /// The book of a machine that is to trust the fleet of this list: for the first time, once more,
    /// or in place of another fleet, which only `replace` allows. `moved` is what is written down then.
    pub(super) fn adopt(
        old: Option<&Book>,
        list: Opened,
        replace: bool,
        moved: impl FnOnce(PeerKey) -> Moved,
    ) -> Result<(Book, Took), ErrorBody> {
        let mut book = old.map_or_else(|| Book::before(&list), Book::clone);
        let from = book.fleet();
        let took = if from == list.list.fleet {
            book.take(&list)
        } else if replace {
            book.move_to(list, moved(from))
        } else {
            return Err(ErrorBody::new(
                ErrorCode::Conflict,
                format!("This machine belongs to another fleet, {}.", from.short()),
            )
            .with_hint("If it is to leave that one, say `replace=true`. `legion fleet.peers` shows the fleet it is in."));
        };
        Ok((book, took))
    }

    /// Goes over to another fleet. What its lists do not know ends: the removals of the old fleet
    /// and the requests it has answered. What this machine said itself stays.
    fn move_to(&mut self, list: Opened, moved: Moved) -> Took {
        self.watched(|book| {
            book.asked = book.open_requests().cloned().collect();
            book.blocked.retain(|block| !block.signed);
            book.moved = Some(moved);
            let took = compare(&book.list.list, &list.list);
            book.list = list;
            took
        })
    }

    /// Does a change that a signature stands behind, and adds to what it reports the keys that are
    /// out now and were not before, or not as stolen.
    fn watched(&mut self, change: impl FnOnce(&mut Book) -> Took) -> Took {
        let before = self.out();
        let mut took = change(self);
        self.settle();
        for (key, stolen) in self.out() {
            if before.get(&key).is_none_or(|was| stolen && !was) && !took.removed.contains(&key) {
                took.removed.push(key);
            }
        }
        took.removed.sort_unstable();
        took
    }

    /// Keeps what a list says about keys that are out, whether it is the list in force or not.
    fn absorb(&mut self, removed: &[Removed]) {
        for gone in removed {
            let known = self.blocked.iter_mut().find(|block| {
                block.signed && block.key == gone.key && block.pairing == gone.pairing
            });
            let block = match known {
                Some(block) => block,
                None => {
                    self.blocked.push(Block {
                        key: gone.key,
                        pairing: gone.pairing.clone(),
                        name: gone.name.clone(),
                        at: gone.at.clone(),
                        by: Vec::new(),
                        stolen: false,
                        signed: true,
                        ssh: Vec::new(),
                    });
                    let Some(block) = self.blocked.last_mut() else {
                        continue;
                    };
                    block
                }
            };
            // It only grows, in whatever order two lists arrive.
            block.stolen |= gone.stolen;
            for line in &gone.ssh {
                if !block.ssh.contains(line) {
                    block.ssh.push(line.clone());
                }
            }
        }
    }

    /// Brings everything in line with the list in force and with what was signed.
    pub(super) fn settle(&mut self) {
        let list = Arc::clone(&self.list.list);
        self.absorb(&list.removed);

        // A signed theft ends what the thief asked for, and nothing else does: otherwise he could
        // lift a block by blocking whoever made it.
        let thieves: HashSet<PeerKey> = self
            .blocked
            .iter()
            .filter(|block| block.signed && block.stolen)
            .map(|block| block.key)
            .collect();
        let honest = |by: &[PeerKey]| !by.iter().any(|key| thieves.contains(key));
        self.blocked
            .retain(|block| block.signed || honest(&block.by));
        self.asked.retain(|request| honest(&request.by));

        // What a list says as well need not be said twice.
        let signed: Vec<Block> = self
            .blocked
            .iter()
            .filter(|block| block.signed)
            .cloned()
            .collect();
        self.blocked
            .retain(|block| block.signed || !signed.iter().any(|by_list| covers(by_list, block)));
        self.trim_signed();
    }

    /// Takes out the oldest signed blocks over the limit.
    fn trim_signed(&mut self) {
        while self.over() {
            let Some(index) = self.repeated().or_else(|| self.spare()) else {
                break;
            };
            self.blocked.remove(index);
        }
    }

    /// The oldest signed block that the list in force makes needless, because it says the same.
    fn repeated(&self) -> Option<usize> {
        let list = &self.list.list;
        self.blocked
            .iter()
            .position(|block| block.signed && says(list, block))
    }

    /// The oldest signed block that keeps nobody out today, since our list does not name its key.
    fn spare(&self) -> Option<usize> {
        let list = &self.list.list;
        self.blocked
            .iter()
            .position(|block| block.signed && !stands(list, &block.key))
    }

    fn over(&self) -> bool {
        self.blocked.iter().map(weight).sum::<usize>() > ALL_BLOCKS
    }

    /// Every key that is out, and whether as stolen.
    fn out(&self) -> HashMap<PeerKey, bool> {
        let mut out = HashMap::new();
        for (key, stolen) in self.signed_out() {
            *out.entry(key).or_insert(false) |= stolen;
        }
        for block in &self.blocked {
            *out.entry(block.key).or_insert(false) |= block.stolen;
        }
        out
    }

    /// The keys that a signature took out, and whether as stolen.
    fn signed_out(&self) -> impl Iterator<Item = (PeerKey, bool)> {
        let by_list = self.list.list.removed.iter();
        let kept = self.blocked.iter().filter(|block| block.signed);
        by_list
            .map(|gone| (gone.key, gone.stolen))
            .chain(kept.map(|block| (block.key, block.stolen)))
    }

    /// Everything that keeps somebody out: what is blocked here, and what the list in force says,
    /// which may have gone out of `blocked` for want of room.
    pub(super) fn blocks(&self) -> Vec<Block> {
        let mut whole = self.clone();
        whole.absorb(&self.list.list.removed);
        whole.blocked
    }

    /// Every key that was stolen: a list says so, or this machine does.
    pub(super) fn stolen(&self) -> HashSet<PeerKey> {
        self.out()
            .into_iter()
            .filter_map(|(key, stolen)| stolen.then_some(key))
            .collect()
    }

    /// Whether somebody in `by` was removed as stolen by a signature.
    fn by_a_thief(&self, by: &[PeerKey]) -> bool {
        self.signed_out()
            .any(|(key, stolen)| stolen && by.contains(&key))
    }

    /// Adds a block of this machine's own. `own` is its key.
    pub(super) fn block(&mut self, mut block: Block, own: &PeerKey) -> Result<(), ErrorBody> {
        block.signed = false;
        shape_of_block(&block)?;
        if block.key == *own {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                "This is the key of this machine, which cannot block itself.",
            )
            .with_hint(
                "Block it on the other machines, or remove it with `legion fleet.remove`.",
            ));
        }
        if self.by_a_thief(&block.by) {
            return Err(from_a_thief());
        }
        let known = self.blocks();
        if known
            .iter()
            .any(|known| known.signed && covers(known, &block))
        {
            return Ok(());
        }
        let mut next = self.clone();
        let asker = asker(&block.by);
        let same = next.blocked.iter_mut().find(|known| {
            !known.signed
                && known.key == block.key
                && known.pairing == block.pairing
                && known.by == block.by
        });
        match same {
            Some(known) => {
                known.stolen |= block.stolen;
                for line in block.ssh {
                    if !known.ssh.contains(&line) {
                        known.ssh.push(line);
                    }
                }
            }
            None => next.blocked.push(block),
        }
        next.make_room_for(asker)?;
        *self = next;
        Ok(())
    }

    /// Takes out what is over the limit after a block that `asker` has made: first what the list says
    /// as well, then the oldest signed ones, but before those the blocks of a machine that fills more
    /// than half of the room by itself. So one that floods this machine loses only its own, and can
    /// neither make it forget who was removed nor keep others from blocking it.
    fn make_room_for(&mut self, asker: Option<PeerKey>) -> Result<(), ErrorBody> {
        while self.over() {
            if let Some(index) = self.repeated() {
                self.blocked.remove(index);
                continue;
            }
            let most = self.most_blocks();
            if !most.is_some_and(|(_, weight)| weight > ALL_BLOCKS / 2)
                && let Some(index) = self.spare()
            {
                self.blocked.remove(index);
                continue;
            }
            // Whoever has the most gets no more. What this machine said itself never gives way.
            let newest = most
                .filter(|(who, _)| asker != Some(*who))
                .and_then(|(who, _)| {
                    self.blocked
                        .iter()
                        .rposition(|block| !block.signed && self::asker(&block.by) == Some(who))
                });
            let Some(index) = newest else {
                return Err(ErrorBody::new(
                    ErrorCode::Busy,
                    "This machine blocks as many keys as it can keep.",
                )
                .with_hint("Sign the removals that wait with `legion sign`, or end blocks with `legion fleet.block key=… off=true`."));
            };
            self.blocked.remove(index);
        }
        Ok(())
    }

    /// The other machine with the most blocks here, and how much they count for.
    fn most_blocks(&self) -> Option<(PeerKey, usize)> {
        let mut weights: HashMap<PeerKey, usize> = HashMap::new();
        for block in self.blocked.iter().filter(|block| !block.signed) {
            if let Some(who) = asker(&block.by) {
                *weights.entry(who).or_default() += weight(block);
            }
        }
        weights
            .into_iter()
            .max_by_key(|(who, weight)| (*weight, *who))
    }

    /// Ends what this machine said about a key by itself.
    pub(super) fn unblock(&mut self, key: &PeerKey) -> Result<(), ErrorBody> {
        let before = self.blocked.len();
        self.blocked
            .retain(|block| block.signed || block.key != *key);
        if self.blocked.len() < before {
            return Ok(());
        }
        if self.signed_out().any(|(out, _)| out == *key) {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "The key {} was removed by a signature, and that never ends in this fleet.",
                    key.short()
                ),
            )
            .with_hint("Give the machine a new key with `legion node restart --new-key` there, and join it again."));
        }
        Err(ErrorBody::new(
            ErrorCode::NotFound,
            format!("The key {} is not blocked here.", key.short()),
        )
        .with_hint("`legion fleet.peers` shows who is blocked here."))
    }

    /// Writes down what somebody asks for, and gives the request: the one that is open already if he
    /// asks for the same again.
    pub(super) fn ask(
        &mut self,
        mut request: Request,
        own: &PeerKey,
        now: Timestamp,
    ) -> Result<Request, ErrorBody> {
        self.may_come_in(&request.change)?;
        shape_of_change(&self.list.list, &request.change)?;
        if request.by.len() > MAX_BY {
            return Err(too_much("names too many machines it was made for"));
        }
        if self.by_a_thief(&request.by) {
            return Err(from_a_thief());
        }
        if request_bytes(&request) > MAX_REQUEST {
            return Err(too_much("holds too much"));
        }
        let same = self.open_requests().find(|open| {
            open.change == request.change
                && open.by == request.by
                && open.who == request.who
                && open.door == request.door
        });
        if let Some(open) = same {
            return Ok(open.clone());
        }
        // The id says everything about a request, so the same one a second time within a millisecond
        // would count as answered already.
        let mut at = now;
        loop {
            request.at = at_text(at);
            request.id = request.id_on(own);
            let known = self.list.list.answered.contains(&request.id)
                || self.asked.iter().any(|other| other.id == request.id);
            if !known {
                break;
            }
            at = at
                .checked_add(SignedDuration::from_millis(1))
                .map_err(|error| ErrorBody::new(ErrorCode::Failed, format!("{error}.")))?;
        }
        self.forget_answered(now);
        self.make_room_to_ask(&request)?;
        self.asked.push(request.clone());
        Ok(request)
    }

    /// Whether a change brings in nobody whom a signature took out, also one that the list in force
    /// does not know of.
    fn may_come_in(&self, change: &Change) -> Result<(), ErrorBody> {
        let (key, pairing, name) = match change {
            Change::Add { machine, .. } => (&machine.key, None, &machine.name),
            Change::AddPhone { phone } => (&phone.key, Some(&*phone.pairing), &phone.name),
            Change::Relay { relay } => (&relay.key, None, &relay.url),
            _ => return Ok(()),
        };
        let out = |block: &Block| block.signed && hits(block, key, pairing);
        if !self.blocks().iter().any(out) {
            return Ok(());
        }
        Err(ErrorBody::new(
            ErrorCode::Denied,
            format!(
                "The key {} of {name} was removed from this fleet and cannot come back.",
                key.short()
            ),
        )
        .with_hint("Make a new key there with `legion node restart --new-key`, and ask again."))
    }

    /// Requests are answered by the list in force alone. So one is open again if the list that
    /// answered it has lost against another.
    pub(super) fn open_requests(&self) -> impl Iterator<Item = &Request> {
        let answered = &self.list.list.answered;
        self.asked
            .iter()
            .filter(move |request| !answered.contains(&request.id))
    }

    /// Gives the open requests the ids that they have on the machine with this key, which a new key
    /// changes. Whoever collects requests works the ids out again and passes over one that is not
    /// right, so without this a removal that was asked for before would be lost with the old key.
    ///
    /// Gives `None` if all of them are right, as they nearly always are.
    pub(super) fn with_ids_of(&self, own: &PeerKey) -> Option<Book> {
        let wrong = |request: &&Request| request.id != request.id_on(own);
        self.open_requests().find(wrong)?;
        let answered = &self.list.list.answered;
        let mut book = self.clone();
        for request in &mut book.asked {
            if !answered.contains(&request.id) {
                request.id = request.id_on(own);
            }
        }
        Some(book)
    }

    /// Lets go of requests that were answered and are old.
    fn forget_answered(&mut self, now: Timestamp) {
        let answered = &self.list.list.answered;
        self.asked.retain(|request| {
            !answered.contains(&request.id)
                || request
                    .at
                    .parse::<Timestamp>()
                    .is_ok_and(|at| now.duration_since(at) < ANSWERED)
        });
    }

    /// At most [`MAX_REQUESTS`]: answered ones go first, and then the one that
    /// [`gives_way_to`](Book::gives_way_to) names.
    fn make_room_to_ask(&mut self, new: &Request) -> Result<(), ErrorBody> {
        while self.asked.len() >= MAX_REQUESTS {
            let answered = &self.list.list.answered;
            let index = self
                .asked
                .iter()
                .position(|request| answered.contains(&request.id))
                .or_else(|| self.gives_way_to(new));
            let Some(index) = index else {
                return Err(ErrorBody::new(
                    ErrorCode::Busy,
                    format!(
                        "{MAX_REQUESTS} changes wait for a signature here, and there is no room for this one."
                    ),
                )
                .with_hint("Run `legion sign` at a terminal, which shows them all: sign them or throw them away."));
            };
            self.asked.remove(index);
        }
        Ok(())
    }

    /// Which open request makes room for a new one, if any does.
    ///
    /// A removal pushes out others, never the other way round. Among those that may go, it is the
    /// newest of whoever has asked for the most, so that no machine can fill the room alone. What
    /// this machine asked for itself gives way to nothing but a removal, and it can always ask for
    /// one.
    fn gives_way_to(&self, new: &Request) -> Option<usize> {
        let (me, removal) = (asker(&new.by), removes(&new.change));
        let mut counts: HashMap<Option<PeerKey>, usize> = HashMap::from([(me, 1)]);
        for request in &self.asked {
            if removal || !removes(&request.change) {
                *counts.entry(asker(&request.by)).or_default() += 1;
            }
        }
        let mine = counts.remove(&me).unwrap_or_default();
        let mut others: Vec<(Option<PeerKey>, usize)> = counts.into_iter().collect();
        others.sort_unstable_by_key(|(who, count)| std::cmp::Reverse((*count, *who)));
        let newest = |who: Option<PeerKey>, removals: bool| {
            self.asked.iter().rposition(|request| {
                asker(&request.by) == who && removes(&request.change) == removals
            })
        };
        let any = |who: Option<PeerKey>| {
            newest(who, false).or_else(|| removal.then(|| newest(who, true)).flatten())
        };

        // A machine that fills more than half of the room goes before all others.
        let flood = others
            .iter()
            .find(|(who, count)| who.is_some() && *count > MAX_REQUESTS / 2);
        if let Some(index) = flood.and_then(|(who, _)| any(*who)) {
            return Some(index);
        }
        // Another one that has more than whoever asks. This machine goes before every other.
        let larger = |(who, count): &&(Option<PeerKey>, usize)| {
            who.is_some() && (me.is_none() || *count > mine)
        };
        if !removal {
            let mut larger = others.iter().filter(larger);
            return larger.find_map(|(who, _)| newest(*who, false));
        }
        if me.is_some() && others.iter().all(|(_, count)| *count < mine) {
            return newest(me, false);
        }
        others
            .iter()
            .find_map(|(who, _)| newest(*who, false))
            .or_else(|| newest(me, false))
            .or_else(|| {
                let (who, _) = others.iter().find(larger)?;
                newest(*who, true)
            })
    }
}

/// The machine or phone that something was made for, as far as it is proven: the first in `by` is the
/// one at the other end of the connection, whatever it says about the rest. `None` is this machine.
fn asker(by: &[PeerKey]) -> Option<PeerKey> {
    by.first().copied()
}

/// Whether a block keeps out whoever comes with this key, and with this pairing if it is a phone. A
/// phone that was removed may be paired again, unless it was stolen.
pub(super) fn hits(block: &Block, key: &PeerKey, pairing: Option<&str>) -> bool {
    block.key == *key
        && (block.stolen
            || pairing.is_none()
            || block.pairing.is_none()
            || block.pairing.as_deref() == pairing)
}

/// Whether what `signed` says leaves nothing for `block` to say.
fn covers(signed: &Block, block: &Block) -> bool {
    signed.key == block.key
        && (signed.pairing.is_none() || signed.pairing == block.pairing || signed.stolen)
        && (signed.stolen || !block.stolen)
        && block.ssh.iter().all(|line| signed.ssh.contains(line))
}

/// Whether the list says by itself what this signed block says.
fn says(list: &FleetList, block: &Block) -> bool {
    list.removed.iter().any(|gone| {
        gone.key == block.key
            && gone.pairing == block.pairing
            && (gone.stolen || !block.stolen)
            && block.ssh.iter().all(|line| gone.ssh.contains(line))
    })
}

/// Whether the list lets this key in.
fn stands(list: &FleetList, key: &PeerKey) -> bool {
    list.machines.iter().any(|machine| machine.key == *key)
        || list.phones.iter().any(|phone| phone.key == *key)
        || list.relays.iter().any(|relay| relay.key == *key)
}

/// What is different in `new`.
fn compare(old: &FleetList, new: &FleetList) -> Took {
    /// An entry by what it says, whatever kind it is.
    fn entries(list: &FleetList) -> HashMap<PeerKey, String> {
        let text = |entry: serde_json::Result<String>| entry.unwrap_or_default();
        let machines = list.machines.iter();
        let machines = machines.map(|one| (one.key, text(serde_json::to_string(one))));
        let phones = list.phones.iter();
        let phones = phones.map(|one| (one.key, text(serde_json::to_string(one))));
        let relays = list.relays.iter();
        let relays = relays.map(|one| (one.key, text(serde_json::to_string(one))));
        machines.chain(phones).chain(relays).collect()
    }
    let (before, after) = (entries(old), entries(new));
    let mut took = Took {
        new: true,
        relays: old.relays != new.relays,
        ..Took::default()
    };
    for (key, entry) in &after {
        match before.get(key) {
            None => took.added.push(*key),
            Some(was) if was != entry => took.changed.push(*key),
            Some(_) => {}
        }
    }
    took.removed = before
        .into_keys()
        .filter(|key| !after.contains_key(key))
        .collect();
    for keys in [&mut took.added, &mut took.changed, &mut took.removed] {
        keys.sort_unstable();
    }
    took
}

fn removes(change: &Change) -> bool {
    matches!(change, Change::Remove { .. } | Change::RemoveRelay { .. })
}

/// How a time is written here: to the millisecond, in UTC.
pub(super) fn at_text(at: Timestamp) -> String {
    at.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// What a block counts for.
fn weight(block: &Block) -> usize {
    let ssh: usize = block.ssh.iter().map(|line| line.len() + 4).sum();
    // The names of the fields, two keys, a time, the name, and everybody in `by`.
    let bytes = 256 + block.name.len() + block.by.len() * 68 + ssh;
    bytes.max(BLOCK)
}

fn request_bytes(request: &Request) -> usize {
    serde_json::to_string(request).map_or(usize::MAX, |text| text.len())
}

fn from_a_thief() -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Denied,
        "A machine or phone this comes from was removed from the fleet as stolen.",
    )
}

fn too_much(what: &str) -> ErrorBody {
    ErrorBody::new(ErrorCode::InvalidArgs, format!("The request {what}."))
}

/// An empty list, to check by its rules what does not stand in one yet.
fn scratch(fleet: PeerKey) -> FleetList {
    FleetList {
        v: VERSION,
        n: 0,
        fleet,
        at: String::new(),
        on: String::new(),
        machines: Vec::new(),
        phones: Vec::new(),
        relays: Vec::new(),
        removed: Vec::new(),
        answered: Vec::new(),
    }
}

/// Whether the list could take this change, so that nobody is asked to sign what cannot be signed.
fn shape_of_change(list: &FleetList, change: &Change) -> Result<(), ErrorBody> {
    let on = match change {
        // A removal is never kept back by what else stands in the list.
        Change::Remove { .. } => scratch(list.fleet),
        // A list of a newer version can be asked about here, and is signed elsewhere.
        _ => FleetList {
            v: VERSION,
            ..list.clone()
        },
    };
    on.next(std::slice::from_ref(change), &[], "", "")?;
    Ok(())
}

/// A block has to be something that a list could say too.
fn shape_of_block(block: &Block) -> Result<(), ErrorBody> {
    let mut list = scratch(block.key);
    list.n = 1;
    list.removed.push(Removed {
        key: block.key,
        pairing: block.pairing.clone(),
        name: block.name.clone(),
        at: block.at.clone(),
        stolen: block.stolen,
        ssh: block.ssh.clone(),
    });
    list.check()?;
    if block.by.len() > MAX_BY || block.ssh.len() > MAX_SSH {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "The block names too many keys.",
        ));
    }
    Ok(())
}

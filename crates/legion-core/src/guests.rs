//! `guests.toml`: who was invited to one service or one terminal of this machine.
//!
//! A guest is somebody outside the fleet who has one right on one machine, until a time. An entry
//! that says something wrong gives him none, and so does one that contradicts another: two guests
//! with one name or one key. A file that cannot be read as a whole lets no guest in.

use std::path::PathBuf;

use jiff::Timestamp;
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::PeerKey;
use legion_wire::hold::Mode;
use legion_wire::peers::KeyUntil;
use serde::Deserialize;
use toml_edit::{TableLike, Value};

use crate::config::{ConfigStore, Document, parse};
use crate::peers::edit::{self, Entries};
use crate::peers::{PeerBook, files};
use crate::pinned::Pinned;
use crate::reach::{Reach, Service, version_ok};

/// The most the file may hold.
const MOST: u64 = 4 * 1024 * 1024;
/// The most guests and open invitations at a time. Each can have two keys that the relay has to let
/// through, his own and that of his line, and a relay takes 64 from one machine. Some are left for
/// the lines of `legion fleet.invite`.
const MAX_LIVE: usize = 28;

/// One guest and his one right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guest {
    /// His name here.
    pub name: String,
    /// His own key, once he has used the invitation.
    pub key: Option<PeerKey>,
    /// The public key of the invitation.
    pub seed_key: PeerKey,
    /// Until when the invitation can be used.
    pub invite_until: Timestamp,
    /// What he may reach.
    pub right: GuestRight,
    /// The one relay he comes through.
    pub relay: String,
    /// When his access ends.
    pub until: Timestamp,
    /// The machines or devices the invitation was asked from, none for this machine itself.
    pub by: Vec<PeerKey>,
    /// His service as this machine offered it when the file was read, so that [`Guests::still`] can
    /// tell whether it is another one by now. It stands in reach.toml and not here, and whoever
    /// makes an entry leaves it empty.
    pub offered: Option<Service>,
}

/// What a guest may reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestRight {
    /// A service of this machine, by its name.
    Service(String),
    /// A terminal.
    Term {
        /// Its id.
        id: String,
        /// Whether he only watches. What was there before the invitation he never sees.
        mode: Mode,
    },
}

impl Guest {
    /// The principal his actions are recorded as. Policies know none that begins like this.
    pub fn principal(&self) -> String {
        format!("guest:{}", self.name)
    }

    /// Whether his access has not ended.
    pub fn lasts(&self, now: Timestamp) -> bool {
        now < self.until
    }

    /// Whether his line can still be used: by anybody until somebody has, and by that one to get the
    /// same answer again.
    pub fn is_invited(&self, now: Timestamp) -> bool {
        self.lasts(now) && now < self.invite_until
    }

    /// Whether he, or whoever has his line, may come now.
    fn is_live(&self, now: Timestamp) -> bool {
        self.is_invited(now) || (self.key.is_some() && self.lasts(now))
    }

    #[cfg(test)]
    pub(crate) fn test() -> Guest {
        Guest {
            name: "anna".to_owned(),
            key: None,
            seed_key: PeerKey([0; 32]),
            invite_until: Timestamp::UNIX_EPOCH,
            right: GuestRight::Service("notes".to_owned()),
            relay: "https://relay.example".to_owned(),
            until: Timestamp::UNIX_EPOCH,
            by: Vec::new(),
            offered: None,
        }
    }
}

/// Everybody in the file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Guests {
    guests: Vec<Guest>,
}

/// The file as it is written.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    version: Option<u32>,
    #[serde(default)]
    guest: Vec<toml::Table>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenGuest {
    name: String,
    /// Empty while the invitation is open.
    #[serde(default)]
    key: String,
    seed_key: PeerKey,
    invite_until: toml::Value,
    service: Option<String>,
    term: Option<String>,
    mode: Option<Mode>,
    relay: String,
    until: toml::Value,
    #[serde(default)]
    by: Vec<PeerKey>,
}

/// What the file says, entry by entry.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "Written")]
struct File {
    guests: Entries<Guest>,
}

impl TryFrom<Written> for File {
    type Error = String;

    fn try_from(written: Written) -> Result<File, String> {
        version_ok(written.version)?;
        let file = <File as Document>::FILE;
        let mut guests =
            Entries::read(file, "guest", "a guest is not let in", written.guest, guest);
        guests.only_once(
            |guest| guest.name.clone(),
            |guest| {
                format!(
                    "{file}: no guest {} is let in, because several have this name.",
                    guest.name
                )
            },
        );
        // One key has one right. Which of two is meant, nobody knows.
        let keys: Vec<PeerKey> = guests
            .good
            .iter()
            .flat_map(|(_, guest)| [Some(guest.seed_key), guest.key])
            .flatten()
            .collect();
        let twice = |key: &PeerKey| keys.iter().filter(|other| *other == key).count() > 1;
        let mut bad = Vec::new();
        guests.good.retain(|(_, guest)| {
            let clash = twice(&guest.seed_key) || guest.key.as_ref().is_some_and(twice);
            if clash {
                bad.push(format!(
                    "{file}: the guest {} is not let in, because one of his keys stands there twice.",
                    guest.name
                ));
            }
            !clash
        });
        guests.bad.append(&mut bad);
        Ok(File { guests })
    }
}

impl Document for File {
    const FILE: &'static str = "guests.toml";
    // It lets nobody in.
    const EMPTY_IS_DEFAULT: bool = true;
}

fn guest(written: WrittenGuest) -> Result<Guest, String> {
    if !edit::name_ok(&written.name) {
        return Err(format!("{:?} cannot be the name of a guest", written.name));
    }
    let right = match (written.service, written.term, written.mode) {
        (Some(service), None, None) => GuestRight::Service(service),
        (None, Some(id), Some(mode)) => GuestRight::Term { id, mode },
        (None, Some(_), None) => {
            return Err("term needs mode = \"watch\" or \"control\" beside it".to_owned());
        }
        (None, None, _) => return Err("it names neither a service nor a term".to_owned()),
        (Some(_), _, _) => {
            return Err("a service stands alone, without term and mode".to_owned());
        }
    };
    let named = match &right {
        GuestRight::Service(name) => name,
        GuestRight::Term { id, .. } => id,
    };
    if named.is_empty() || !named.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("what he may reach has no name".to_owned());
    }
    if written.relay.is_empty() || !written.relay.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("relay is no address of a relay".to_owned());
    }
    let key = match &*written.key {
        "" => None,
        key => Some(key.parse().map_err(|why| format!("key: {why}"))?),
    };
    Ok(Guest {
        name: written.name,
        key,
        seed_key: written.seed_key,
        invite_until: edit::time("invite_until", &written.invite_until)?,
        right,
        relay: written.relay,
        until: edit::time("until", &written.until)?,
        by: edit::by(written.by)?,
        offered: None,
    })
}

impl Guests {
    /// Reads the file, and from reach.toml what the services in it are now. Entries that say
    /// something wrong are left out; see [`problems`](Guests::problems).
    pub fn load(store: &ConfigStore) -> Result<Guests, ErrorBody> {
        files::small_enough(&place(store), MOST)?;
        let file = store.get::<File>()?;
        let mut guests = Guests {
            guests: file.guests.all(),
        };
        let serves = |guest: &Guest| matches!(guest.right, GuestRight::Service(_));
        if guests.guests.iter().any(serves) {
            // Without that file there is no service, and no guest may reach any.
            let reach = Reach::load(store).unwrap_or_default();
            for guest in &mut guests.guests {
                if let GuestRight::Service(name) = &guest.right {
                    guest.offered = reach.service(name).cloned();
                }
            }
        }
        Ok(guests)
    }

    /// What is wrong with the file, in sentences for `meta.doctor`. Whoever it names is not let in.
    pub fn problems(store: &ConfigStore) -> Vec<String> {
        let read = files::small_enough(&place(store), MOST).and_then(|()| store.get::<File>());
        let file = match read {
            Ok(file) => file,
            Err(error) => return vec![format!("No guest is let in: {}", error.message)],
        };
        let mut problems = file.guests.bad.clone();
        if !all_the_same(file.guests.good.iter().map(|(_, guest)| &guest.relay)) {
            problems.push(
                "guests.toml: no guest is let in, because its entries name several relays and there is one door."
                    .to_owned(),
            );
        }
        problems
    }

    /// Changes the file under its lock, from what is on disk then, and keeps its comments. Entries
    /// that could not be read stay as they are.
    ///
    /// One key has one right. So a new key of a guest or an invitation is refused if it stands for
    /// anything else: this machine or its door, anything `book` knows, or another guest. Whoever
    /// keeps further keys, such as those of open lines of `legion fleet.invite`, asks for them
    /// inside `change`.
    pub fn edit<T>(
        store: &ConfigStore,
        book: &PeerBook,
        change: impl FnOnce(&mut Guests) -> Result<T, ErrorBody>,
    ) -> Result<T, ErrorBody> {
        let path = place(store);
        files::locked(&files::lock_beside(&path), || {
            let (text, old) = files::read_text::<File>(&path, MOST, "version = 1\n")?;
            let before = old.guests.all();
            let mut new = Guests {
                guests: before.clone(),
            };
            let done = change(&mut new)?;
            for guest in &mut new.guests {
                guest.offered = None;
            }
            if new.guests == before {
                return Ok(done);
            }
            new.keys_are_free(&before, book)?;
            // Only a person can have written several, and then nobody is let in. Whatever leads out of
            // that has to work, such as taking out one after the other.
            let was_there = |guest: &Guest| {
                before.iter().any(|was| was.seed_key == guest.seed_key)
                    && before.iter().any(|was| was.relay == guest.relay)
            };
            if !all_the_same(new.guests.iter().map(|guest| &guest.relay))
                && !new.guests.iter().all(was_there)
            {
                return Err(ErrorBody::new(
                    ErrorCode::Conflict,
                    "All guests of this machine come through one relay, and with this there would be several.",
                )
                .with_hint("Use the relay that the others have, or remove guests until one relay is left: `legion guest.list` shows them."));
            }

            let mut doc = edit::document(&text)?;
            edit::bring_in(
                &mut doc,
                "guest",
                &old.guests.good,
                &new.guests,
                |one, other| one.seed_key == other.seed_key,
                write_guest,
            );
            let text = doc.to_string();
            let again = parse::<File>(&path, text.as_bytes())?;
            if !edit::alike(&again.guests.all(), &new.guests) {
                return Err(files::not_sayable(
                    &path,
                    again.guests.bad.iter(),
                    old.guests.bad.iter(),
                ));
            }
            files::write(&path, text.as_bytes())?;
            Ok(done)
        })
    }

    /// Whether every key that is new here stands for nothing else.
    fn keys_are_free(&self, before: &[Guest], book: &PeerBook) -> Result<(), ErrorBody> {
        let keys = |guests: &[Guest]| -> Vec<(PeerKey, String)> {
            let pairs = guests.iter().flat_map(|guest| {
                [Some(guest.seed_key), guest.key]
                    .into_iter()
                    .flatten()
                    .map(|key| (key, guest.name.clone()))
            });
            pairs.collect()
        };
        let (old, all) = (keys(before), keys(&self.guests));
        for (key, name) in &all {
            let count = all.iter().filter(|(other, _)| other == key).count();
            let holder = if count > 1 {
                let other = all.iter().find(|(other, who)| other == key && who != name);
                Some(other.map_or_else(
                    || format!("the invitation of {name}"),
                    |(_, who)| format!("the guest {who}"),
                ))
            } else if old.contains(&(*key, name.clone())) {
                None
            } else {
                book.stands_for(key)
            };
            if let Some(holder) = holder {
                return Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "The key {} cannot be one of the guest {name}: it is that of {holder}, and a key has one right.",
                        key.short()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Takes everybody out of the file whose time is over, every invitation that nobody has used in
    /// time, and those that a key has made which was stolen, and gives them back. So a clock that
    /// goes back does not revive one.
    pub fn drop_ended(
        store: &ConfigStore,
        book: &PeerBook,
        now: Timestamp,
    ) -> Result<Vec<Guest>, ErrorBody> {
        let ended = |guest: &Guest| !guest.is_live(now) || book.stolen(&guest.by);
        // Asked often, and hardly ever is there anything to do.
        if !Guests::load(store)?.guests.iter().any(ended) {
            return Ok(Vec::new());
        }
        Guests::edit(store, book, |guests| {
            Ok(guests.guests.extract_if(.., |guest| ended(guest)).collect())
        })
    }

    /// Everybody, whether his time has passed or not.
    pub fn all(&self) -> &[Guest] {
        &self.guests
    }

    /// Adds an invitation, in place of one with the same name that has ended. Inside
    /// [`edit`](Guests::edit).
    pub fn invite(&mut self, guest: Guest, now: Timestamp) -> Result<(), ErrorBody> {
        self.guests.retain(|known| known.is_live(now));
        if self.guests.iter().any(|known| known.name == guest.name) {
            return Err(ErrorBody::new(
                ErrorCode::Exists,
                format!("There is a guest {} already.", guest.name),
            )
            .with_hint("Take another name, or remove him first with `legion guest.remove`."));
        }
        if !guest.is_invited(now) {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                "The invitation would have ended before it is made.",
            ));
        }
        if self.guests.len() >= MAX_LIVE {
            return Err(ErrorBody::new(
                ErrorCode::Busy,
                format!("This machine has {MAX_LIVE} guests, and that is the most."),
            )
            .with_hint("Remove one with `legion guest.remove`."));
        }
        self.guests.push(guest);
        Ok(())
    }

    /// Gives an invitation to the key that uses it, and says whose it is. The same key gets the same
    /// answer as long as the invitation lasts, and another one is refused. Inside
    /// [`edit`](Guests::edit).
    pub fn claim(
        &mut self,
        seed: &PeerKey,
        key: &PeerKey,
        now: Timestamp,
    ) -> Result<Guest, ErrorBody> {
        let guest = self
            .guests
            .iter_mut()
            .find(|guest| guest.seed_key == *seed && guest.is_invited(now));
        let Some(guest) = guest else {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                "This invitation does not exist any more.",
            ));
        };
        match &guest.key {
            Some(known) if known != key => Err(ErrorBody::new(
                ErrorCode::Denied,
                "This invitation was used by somebody else.",
            )),
            _ => {
                guest.key = Some(*key);
                Ok(guest.clone())
            }
        }
    }

    /// Takes a guest out. Inside [`edit`](Guests::edit).
    pub fn remove(&mut self, name: &str) -> Option<Guest> {
        let index = self.guests.iter().position(|guest| guest.name == name)?;
        Some(self.guests.remove(index))
    }

    /// The guest who comes with this key of his own, if his access lasts.
    pub fn by_key(&self, key: &PeerKey, now: Timestamp) -> Option<Guest> {
        let his = |guest: &&Guest| guest.key == Some(*key) && guest.lasts(now);
        self.guests.iter().find(his).cloned()
    }

    /// The guest whose invitation has this key, if it can still be used.
    pub fn by_seed(&self, key: &PeerKey, now: Timestamp) -> Option<Guest> {
        let his = |guest: &&Guest| guest.seed_key == *key && guest.is_invited(now);
        self.guests.iter().find(his).cloned()
    }

    /// Whether anybody may come now, so that the door has to be open.
    pub fn live(&self, now: Timestamp) -> bool {
        self.guests.iter().any(|guest| guest.is_live(now))
    }

    /// The keys a relay has to let through for this machine, and until when: of every guest whose
    /// access lasts, and of every invitation that can still be used.
    pub fn until(&self, now: Timestamp) -> Vec<KeyUntil> {
        let mut keys = Vec::new();
        for guest in &self.guests {
            let own = guest.key.filter(|_| guest.lasts(now));
            let seed = guest.is_invited(now).then_some(guest.seed_key);
            let times = [
                (own, guest.until),
                (seed, guest.invite_until.min(guest.until)),
            ];
            for (key, until) in times {
                if let Some(key) = key {
                    let until = u64::try_from(until.as_second()).unwrap_or_default();
                    keys.push(KeyUntil { key, until });
                }
            }
        }
        keys
    }

    /// Whether this guest still has the right he came with. It ends with his time, and also when the
    /// service he may reach is gone or leads somewhere else.
    ///
    /// Who made the entry is not looked at: that is for [`PeerBook::stolen`].
    pub fn still(&self, who: &Pinned, reach: &Reach, now: Timestamp) -> bool {
        let Some(then) = who.guest() else {
            return false;
        };
        let today = self
            .by_key(who.key(), now)
            .or_else(|| self.by_seed(who.key(), now));
        let Some(today) = today else {
            return false;
        };
        let same =
            today.name == then.name && today.seed_key == then.seed_key && today.right == then.right;
        same && match &today.right {
            GuestRight::Term { .. } => true,
            // The right is the service as it was, and not whatever has its name by now.
            GuestRight::Service(name) => match (&then.offered, reach.service(name)) {
                (Some(then), Some(now)) => then.target == now.target && then.kind == now.kind,
                _ => false,
            },
        }
    }

    /// The one relay the door is at, if anybody was invited. `None` also if the entries name
    /// several, since then nobody knows which is meant.
    pub fn door_relay(&self) -> Option<String> {
        let mut relays = self.guests.iter().map(|guest| &guest.relay);
        all_the_same(relays.clone())
            .then(|| relays.next().cloned())
            .flatten()
    }
}

fn all_the_same<'a>(mut all: impl Iterator<Item = &'a String>) -> bool {
    all.next()
        .is_none_or(|first| all.all(|other| other == first))
}

fn place(store: &ConfigStore) -> PathBuf {
    store.path_of::<File>()
}

fn write_guest(guest: &Guest, table: &mut dyn TableLike) {
    let text = |text: &str| Some(Value::from(text));
    let (service, term, mode) = match &guest.right {
        GuestRight::Service(name) => (text(name), None, None),
        GuestRight::Term { id, mode } => {
            let mode = match mode {
                Mode::Watch => "watch",
                Mode::Control => "control",
            };
            (None, text(id), text(mode))
        }
    };
    let key = guest.key.map(|key| key.to_string()).unwrap_or_default();
    edit::set(table, "name", text(&guest.name));
    edit::set(table, "key", text(&key));
    edit::set(table, "seed_key", text(&guest.seed_key.to_string()));
    edit::set(table, "invite_until", text(&guest.invite_until.to_string()));
    edit::set(table, "service", service);
    edit::set(table, "term", term);
    edit::set(table, "mode", mode);
    edit::set(table, "relay", text(&guest.relay));
    edit::set(table, "until", text(&guest.until.to_string()));
    let by = (!guest.by.is_empty()).then(|| edit::texts(&guest.by));
    edit::set(table, "by", by);
}

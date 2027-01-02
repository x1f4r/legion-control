//! The one list of a fleet: who is in it, who was removed, and how it changes.
//!
//! The list is a text, numbered and signed as a whole by the fleet key. Whoever passes it on passes
//! the text on, so a field that this version does not know survives on its way. A second text, signed
//! beside it, tells a relay which keys it lets through and nothing else.
//!
//! Everything here works on values alone. What the time is, where the list lies and who may do what
//! is for those who call it.

use std::collections::HashSet;
use std::hash::Hash;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use legion_proto::{ErrorBody, ErrorCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{PeerKey, VERSION, canonical, hex, sign, verify};

/// The most the text of a list may hold, and that for a relay.
pub const MAX_LIST: usize = 256 * 1024;
/// The most machines of a fleet.
pub const MAX_MACHINES: usize = 512;
/// The most phones of a fleet.
pub const MAX_PHONES: usize = 512;
/// The most relays of a fleet.
pub const MAX_RELAYS: usize = 16;
/// How many removed keys a list names, the newest ones.
pub const MAX_REMOVED: usize = 256;
/// The most ssh keys that one removal takes out.
pub const MAX_SSH: usize = 8;
/// How many answered requests a list names, the newest ones.
pub const MAX_ANSWERED: usize = 256;
/// The most requests a machine keeps.
pub const MAX_REQUESTS: usize = 64;
/// The most blocks a machine keeps.
pub const MAX_BLOCKS: usize = 1024;

/// The label of the signature over a list.
const LIST: &str = "legion fleet list v1";
/// The label of the signature over the text for a relay.
const RELAY: &str = "legion fleet relay v1";

/// The UDP port of a relay that names none.
const QUIC_PORT: u16 = 7842;

fn quic_port() -> u16 {
    QUIC_PORT
}

/// A list as it travels and as it is kept: two texts, each with its signature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedList {
    /// The version of this envelope.
    pub v: u32,
    /// The text of a [`FleetList`].
    pub list: String,
    /// The signature over the bytes of `list`, in hex.
    pub sig: String,
    /// The text of a [`RelayText`].
    pub relay: String,
    /// The signature over the bytes of `relay`, in hex.
    pub relay_sig: String,
}

/// The list: all machines, phones and relays of a fleet, and who was removed from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetList {
    /// The version of the text. A higher one only has more fields.
    pub v: u32,
    /// Its number. Each signature makes the next one.
    pub n: u64,
    /// The fleet key.
    pub fleet: PeerKey,
    /// When it was signed, for reading only.
    #[serde(default)]
    pub at: String,
    /// On which machine it was signed, for reading only.
    #[serde(default)]
    pub on: String,
    /// The machines.
    #[serde(default)]
    pub machines: Vec<Machine>,
    /// The phones.
    #[serde(default)]
    pub phones: Vec<Phone>,
    /// The relays.
    #[serde(default)]
    pub relays: Vec<Relay>,
    /// The keys that were removed, the newest last.
    #[serde(default)]
    pub removed: Vec<Removed>,
    /// The ids of the requests that were signed or thrown away, the newest last.
    #[serde(default)]
    pub answered: Vec<String>,
}

/// One machine with one of its systems.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    /// Its key.
    pub key: PeerKey,
    /// Its name, as in fleet.toml.
    pub name: String,
    /// Which of its systems this is, if it has more than one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The principal it acts as on the others.
    pub principal: String,
    /// The key of its guest door.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub door: Option<PeerKey>,
    /// Fixed addresses, each with a port.
    #[serde(default)]
    pub addrs: Vec<String>,
    /// What a reader must know to give this entry any right. One that does not takes its principal
    /// for `nobody`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

/// One paired phone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phone {
    /// Its key.
    pub key: PeerKey,
    /// Its name.
    pub name: String,
    /// The id of its pairing. A phone that is paired again is a new one.
    pub pairing: String,
    /// As for a [`Machine`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

/// One relay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relay {
    /// Where it is.
    pub url: String,
    /// The key of its host.
    pub key: PeerKey,
    /// The UDP port on which it tells others their address.
    #[serde(default = "quic_port")]
    pub quic_port: u16,
}

/// A key that never gets in again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removed {
    /// The key.
    pub key: PeerKey,
    /// The pairing that was removed, if it was a phone's. With another one the same key may come
    /// back, unless it was stolen.
    #[serde(default)]
    pub pairing: Option<String>,
    /// What it was called.
    pub name: String,
    /// When it was removed, for reading only.
    #[serde(default)]
    pub at: String,
    /// Whether somebody else had the key.
    #[serde(default)]
    pub stolen: bool,
    /// The public ssh keys that go out with it.
    #[serde(default)]
    pub ssh: Vec<String>,
}

/// The order of two lists: the higher number, and with equal numbers the larger hash of the text.
/// So all machines end with the same one, whatever reaches them first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rank {
    /// The number of the list.
    pub n: u64,
    /// The BLAKE3 hash of its text.
    pub hash: [u8; 32],
}

/// Why a list is not taken.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ListError {
    /// A text is over [`MAX_LIST`].
    #[error("The list is larger than {} KiB.", MAX_LIST / 1024)]
    TooBig,
    /// A signature does not fit its text.
    #[error("The list is not signed by the key of this fleet, or it was changed on its way.")]
    Signature,
    /// It is a good list, of another fleet.
    #[error("The list belongs to another fleet.")]
    OtherFleet,
    /// A newer version of legion made it, and this one cannot do with it what was asked.
    #[error("The list was made by a newer version of legion.")]
    Newer,
    /// It is not what a list has to be.
    #[error("{0}")]
    Bad(String),
}

impl From<ListError> for ErrorBody {
    fn from(error: ListError) -> ErrorBody {
        let message = error.to_string();
        match error {
            ListError::Newer => ErrorBody::new(ErrorCode::Unsupported, message)
                .with_hint("Update legion on this machine with `legion meta.update`."),
            ListError::OtherFleet => ErrorBody::new(ErrorCode::Denied, message)
                .with_hint("`legion fleet.peers` shows the fleet of a machine."),
            ListError::Signature => ErrorBody::new(ErrorCode::Denied, message),
            ListError::TooBig | ListError::Bad(_) => {
                ErrorBody::new(ErrorCode::InvalidArgs, message)
            }
        }
    }
}

fn bad(text: impl Into<String>) -> ListError {
    ListError::Bad(text.into())
}

/// The bytes of a signature, which is always written as 128 digits.
fn signature_ok(key: &PeerKey, label: &str, text: &str, sig: &str) -> bool {
    hex::decode(sig).is_some_and(|sig| verify(key, label, text.as_bytes(), &sig))
}

/// Whose signature a text claims to have. Looked at only to tell a list of another fleet from a
/// damaged one.
#[derive(Deserialize)]
struct Claimed {
    fleet: PeerKey,
}

/// Checks size and signature of a text of `fleet`, and reads it only then.
fn open_text<T: DeserializeOwned>(
    fleet: &PeerKey,
    label: &str,
    text: &str,
    sig: &str,
) -> Result<T, ListError> {
    if text.len() > MAX_LIST {
        return Err(ListError::TooBig);
    }
    if !signature_ok(fleet, label, text, sig) {
        return Err(match serde_json::from_str::<Claimed>(text) {
            Ok(Claimed { fleet: other })
                if other != *fleet && signature_ok(&other, label, text, sig) =>
            {
                ListError::OtherFleet
            }
            _ => ListError::Signature,
        });
    }
    serde_json::from_str(text)
        .map_err(|error| bad(format!("The text of the list cannot be read: {error}.")))
}

/// Whether this version can read an envelope of version `v`. Fields are only added to the texts in
/// it, so only the envelope itself can become unreadable.
fn readable(v: u32) -> Result<(), ListError> {
    match v {
        VERSION => Ok(()),
        0 => Err(bad("The list names no version.")),
        _ => Err(ListError::Newer),
    }
}

fn hash_of(text: &str) -> [u8; 32] {
    *blake3::hash(text.as_bytes()).as_bytes()
}

impl SignedList {
    /// The list, and where it stands in the order, if `fleet` signed both texts, they belong
    /// together and the list passes [`FleetList::check`]. Nothing that a text says counts before its
    /// signature was checked.
    pub fn open(&self, fleet: &PeerKey) -> Result<(FleetList, Rank), ListError> {
        readable(self.v)?;
        let list: FleetList = open_text(fleet, LIST, &self.list, &self.sig)?;
        let relay: RelayText = open_text(fleet, RELAY, &self.relay, &self.relay_sig)?;
        if list.fleet != *fleet || relay.fleet != *fleet {
            return Err(ListError::OtherFleet);
        }
        list.check()?;
        let rank = Rank {
            n: list.n,
            hash: hash_of(&self.list),
        };
        if relay.rank()? != rank {
            return Err(bad("The text for the relays belongs to another list."));
        }
        Ok((list, rank))
    }

    /// The short name of this list, for `peers_rev`: the first 16 digits of the hash of its text.
    pub fn rev(&self) -> String {
        hex::encode(&hash_of(&self.list)[..8])
    }
}

/// A name of a machine, a system or a phone: `[a-z0-9][a-z0-9_-]{0,62}`.
fn name_ok(name: &str) -> bool {
    let plain = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let bytes = name.as_bytes();
    bytes.len() <= 63
        && bytes.first().is_some_and(plain)
        && bytes.iter().all(|byte| plain(byte) || b"_-".contains(byte))
}

/// Text that a terminal may show: no control characters, and no longer than it may be.
fn text_ok(text: &str, longest: usize) -> bool {
    text.len() <= longest && !text.chars().any(char::is_control)
}

/// One word of such text.
fn word_ok(text: &str, longest: usize) -> bool {
    !text.is_empty() && text_ok(text, longest) && !text.contains(char::is_whitespace)
}

/// A name or an address with a port behind it.
fn addr_ok(addr: &str) -> bool {
    word_ok(addr, 300)
        && addr.rsplit_once(':').is_some_and(|(host, port)| {
            !host.is_empty() && port.parse::<u16>().is_ok_and(|port| port != 0)
        })
}

fn url_ok(url: &str) -> bool {
    let host = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    word_ok(url, 300) && host.is_some_and(|host| !host.is_empty() && !host.starts_with('/'))
}

/// The rule of policy.toml for a principal's name.
fn principal_ok(name: &str) -> bool {
    let fits = |byte: u8| byte.is_ascii_alphanumeric() || b":._@-".contains(&byte);
    !name.is_empty() && name.len() <= 128 && name.bytes().all(fits)
}

/// The id of a pairing.
fn pairing_ok(id: &str) -> bool {
    let fits = |byte: u8| byte.is_ascii_alphanumeric() || b"_-".contains(&byte);
    !id.is_empty() && id.len() <= 64 && id.bytes().all(fits)
}

/// The id of a request: 16 digits.
fn id_ok(id: &str) -> bool {
    hex::decode::<8>(id).is_some()
}

fn limit(what: &str, count: usize, most: usize) -> Result<(), ListError> {
    if count > most {
        return Err(bad(format!(
            "The list has {count} {what}, and {most} is the most."
        )));
    }
    Ok(())
}

/// Puts `value` into `seen`; an error if it was there.
fn once<T: Eq + Hash>(
    seen: &mut HashSet<T>,
    value: T,
    error: impl FnOnce() -> String,
) -> Result<(), ListError> {
    if seen.insert(value) {
        Ok(())
    } else {
        Err(bad(error()))
    }
}

impl FleetList {
    /// Whether everything in the list is what it has to be: names that fit, no machine twice, no key
    /// twice and none that was removed, and every limit.
    pub fn check(&self) -> Result<(), ListError> {
        if self.v == 0 || self.n == 0 {
            return Err(bad("The list has no number, or names no version."));
        }
        limit("machines", self.machines.len(), MAX_MACHINES)?;
        limit("phones", self.phones.len(), MAX_PHONES)?;
        limit("relays", self.relays.len(), MAX_RELAYS)?;
        limit("removed keys", self.removed.len(), MAX_REMOVED)?;
        limit("answered requests", self.answered.len(), MAX_ANSWERED)?;
        if !text_ok(&self.at, 64) || !text_ok(&self.on, 128) {
            return Err(bad("The list does not say when and where it was signed."));
        }
        self.check_entries()?;
        self.check_keys()?;
        self.check_removed()?;
        if let Some(id) = self.answered.iter().find(|id| !id_ok(id)) {
            return Err(bad(format!("{id:?} is not the id of a request.")));
        }
        let text = serde_json::to_string(self).map_err(|error| bad(error.to_string()))?;
        if text.len() > MAX_LIST {
            return Err(ListError::TooBig);
        }
        Ok(())
    }

    fn check_entries(&self) -> Result<(), ListError> {
        let mut names = HashSet::new();
        for machine in &self.machines {
            let (name, system) = (&machine.name, &machine.system);
            // `all` means every machine wherever a name is asked for.
            if !name_ok(name) || name == "all" {
                return Err(bad(format!("{name:?} cannot be the name of a machine.")));
            }
            if let Some(system) = system
                && (!name_ok(system) || system == "all")
            {
                return Err(bad(format!("{system:?} cannot be the name of a system.")));
            }
            once(&mut names, (name, system), || match system {
                Some(system) => format!("There are two machines {name} with the system {system}."),
                None => format!("There are two machines {name}."),
            })?;
            if !principal_ok(&machine.principal) {
                return Err(bad(format!("{name} has a principal that cannot be one.")));
            }
            if let Some(addr) = machine.addrs.iter().find(|addr| !addr_ok(addr)) {
                return Err(bad(format!(
                    "{addr:?}, an address of {name}, is not a host and a port."
                )));
            }
            if !machine.requires.iter().all(|what| word_ok(what, 64)) {
                return Err(bad(format!("{name} requires something without a name.")));
            }
        }
        for phone in &self.phones {
            let name = &phone.name;
            if !name_ok(name) {
                return Err(bad(format!("{name:?} cannot be the name of a phone.")));
            }
            if !pairing_ok(&phone.pairing) {
                return Err(bad(format!("The phone {name} has no id of a pairing.")));
            }
            if !phone.requires.iter().all(|what| word_ok(what, 64)) {
                return Err(bad(format!("{name} requires something without a name.")));
            }
        }
        let mut urls = HashSet::new();
        for relay in &self.relays {
            let url = &relay.url;
            if !url_ok(url) || relay.quic_port == 0 {
                return Err(bad(format!("{url:?} cannot be the address of a relay.")));
            }
            once(&mut urls, url, || {
                format!("The relay {url} is there twice.")
            })?;
        }
        Ok(())
    }

    /// No key twice, whoever has it: a key decides who somebody is.
    fn check_keys(&self) -> Result<(), ListError> {
        let mut keys = HashSet::new();
        let machines = self.machines.iter().flat_map(|machine| {
            [Some(machine.key), machine.door]
                .into_iter()
                .flatten()
                .map(|key| (key, &machine.name))
        });
        let phones = self.phones.iter().map(|phone| (phone.key, &phone.name));
        let relays = self.relays.iter().map(|relay| (relay.key, &relay.url));
        for (key, name) in machines.chain(phones).chain(relays) {
            once(&mut keys, key, || {
                format!("The key {} of {name} is there twice.", key.short())
            })?;
        }
        Ok(())
    }

    fn check_removed(&self) -> Result<(), ListError> {
        let mut seen = HashSet::new();
        for gone in &self.removed {
            let name = &gone.name;
            if !name_ok(name) {
                return Err(bad(format!("{name:?}, which was removed, is no name.")));
            }
            if !text_ok(&gone.at, 64) {
                return Err(bad(format!("It does not say when {name} was removed.")));
            }
            if !gone.pairing.as_deref().is_none_or(pairing_ok) {
                return Err(bad(format!("{name} was removed without its pairing.")));
            }
            limit("ssh keys for one removal", gone.ssh.len(), MAX_SSH)?;
            if !gone
                .ssh
                .iter()
                .all(|key| !key.is_empty() && text_ok(key, 4096))
            {
                return Err(bad(format!("An ssh key of {name} is not one line.")));
            }
            once(&mut seen, (gone.key, &gone.pairing), || {
                format!("{name} was removed twice.")
            })?;
        }
        let machines = self.machines.iter().flat_map(|machine| {
            [Some(machine.key), machine.door]
                .into_iter()
                .flatten()
                .map(|key| (key, None, &machine.name))
        });
        let relays = self.relays.iter();
        let relays = relays.map(|relay| (relay.key, None, &relay.url));
        let phones = self.phones.iter();
        let phones = phones.map(|phone| (phone.key, Some(&*phone.pairing), &phone.name));
        for (key, pairing, name) in machines.chain(relays).chain(phones) {
            if self.is_out(&key, pairing) {
                return Err(removed_key(&key, name));
            }
        }
        Ok(())
    }

    /// Whether a removal names this key. A phone may come back with another pairing, unless its key
    /// was stolen.
    fn is_out(&self, key: &PeerKey, pairing: Option<&str>) -> bool {
        self.removed.iter().any(|gone| {
            gone.key == *key
                && (gone.stolen
                    || pairing.is_none()
                    || gone.pairing.is_none()
                    || gone.pairing.as_deref() == pairing)
        })
    }

    /// The next list: this one with `changes`, and the requests with the ids `answered` signed or
    /// thrown away. `at` and `on` are for people.
    ///
    /// The changes are made in their order. A list that a newer version made is refused, since what
    /// this version does not know would be lost. So is a key that was removed, and everything that
    /// [`check`](FleetList::check) refuses. A new fleet starts from a list with the number 0, in which
    /// nothing but `removed` may stand.
    pub fn next(
        &self,
        changes: &[Change],
        answered: &[String],
        at: &str,
        on: &str,
    ) -> Result<FleetList, ListError> {
        if self.v > VERSION {
            return Err(ListError::Newer);
        }
        let empty = self.machines.is_empty()
            && self.phones.is_empty()
            && self.relays.is_empty()
            && self.answered.is_empty();
        if self.n == 0 && !empty {
            return Err(bad("A list without a number can only name removed keys."));
        }
        let mut next = FleetList {
            v: VERSION,
            n: self
                .n
                .checked_add(1)
                .ok_or_else(|| bad("The list has the last number there is."))?,
            at: at.to_owned(),
            on: on.to_owned(),
            ..self.clone()
        };
        for change in changes {
            next.apply(change, at)?;
        }
        for id in answered {
            if !next.answered.contains(id) {
                next.answered.push(id.clone());
            }
        }
        newest(&mut next.answered, MAX_ANSWERED);
        newest(&mut next.removed, MAX_REMOVED);
        next.check()?;
        Ok(next)
    }

    fn apply(&mut self, change: &Change, at: &str) -> Result<(), ListError> {
        match change {
            Change::Add { machine, replaces } => self.add(machine, replaces.as_ref(), at),
            Change::AddPhone { phone } => {
                if self.is_out(&phone.key, Some(&phone.pairing)) {
                    return Err(removed_key(&phone.key, &phone.name));
                }
                self.phones.retain(|known| known.key != phone.key);
                self.phones.push(phone.clone());
                Ok(())
            }
            Change::Set {
                key,
                principal,
                name,
                addrs,
            } => {
                let machine = self
                    .machines
                    .iter_mut()
                    .find(|machine| machine.key == *key)
                    .ok_or_else(|| {
                        bad(format!(
                            "The list has no machine with the key {}.",
                            key.short()
                        ))
                    })?;
                if let Some(principal) = principal {
                    machine.principal.clone_from(principal);
                }
                if let Some(name) = name {
                    machine.name.clone_from(name);
                }
                if let Some(addrs) = addrs {
                    machine.addrs.clone_from(addrs);
                }
                Ok(())
            }
            Change::Remove {
                key,
                pairing,
                stolen,
                ssh,
            } => {
                self.remove(key, pairing.as_deref(), *stolen, ssh, at);
                Ok(())
            }
            Change::Relay { relay } => {
                if self.is_out(&relay.key, None) {
                    return Err(removed_key(&relay.key, &relay.url));
                }
                self.relays.retain(|known| known.url != relay.url);
                self.relays.push(relay.clone());
                Ok(())
            }
            Change::RemoveRelay { url } => {
                let before = self.relays.len();
                self.relays.retain(|relay| relay.url != *url);
                if self.relays.len() == before {
                    return Err(bad(format!("The list has no relay {url:?}.")));
                }
                Ok(())
            }
        }
    }

    fn add(
        &mut self,
        machine: &Machine,
        replaces: Option<&PeerKey>,
        at: &str,
    ) -> Result<(), ListError> {
        let name = &machine.name;
        if let Some(old) = replaces {
            if *old == machine.key {
                return Err(bad(format!(
                    "{name} cannot replace its key by the same one."
                )));
            }
            if self.phones.iter().any(|phone| phone.key == *old)
                || self.relays.iter().any(|relay| relay.key == *old)
            {
                return Err(bad(format!(
                    "{name} cannot replace {}, which is no machine.",
                    old.short()
                )));
            }
            self.remove(old, None, false, &[], at);
        }
        for key in [Some(&machine.key), machine.door.as_ref()]
            .into_iter()
            .flatten()
        {
            if self.is_out(key, None) {
                return Err(removed_key(key, name));
            }
        }
        // Asked for once more: the newer entry counts. Under another name it would be a second
        // machine with the same key, which the check refuses.
        self.machines
            .retain(|known| known.key != machine.key || known.name != *name);
        self.machines.push(machine.clone());
        Ok(())
    }

    /// Takes a key out for good, also one that the list does not know. What is known of a removal
    /// only grows: it can become a theft and get ssh keys, and never the other way round.
    fn remove(
        &mut self,
        key: &PeerKey,
        pairing: Option<&str>,
        stolen: bool,
        ssh: &[String],
        at: &str,
    ) {
        let mut name = None;
        let mut pairing = pairing.map(str::to_owned);
        let gone = self.machines.iter().position(|known| known.key == *key);
        if let Some(index) = gone {
            name = Some(self.machines.remove(index).name);
        }
        self.relays.retain(|relay| relay.key != *key);
        if let Some(index) = self.phones.iter().position(|known| known.key == *key) {
            let phone = &self.phones[index];
            name.get_or_insert_with(|| phone.name.clone());
            // One that was paired again since stays, unless nobody may have this key any more.
            if stolen || pairing.as_ref().is_none_or(|id| *id == phone.pairing) {
                let phone = self.phones.remove(index);
                pairing.get_or_insert(phone.pairing);
            }
        }
        // Without a pairing, everything that is known of the key is meant.
        let (mut known, rest): (Vec<Removed>, Vec<Removed>) = std::mem::take(&mut self.removed)
            .into_iter()
            .partition(|gone| gone.key == *key && (pairing.is_none() || gone.pairing == pairing));
        self.removed = rest;
        if known.is_empty() {
            known.push(Removed {
                key: *key,
                pairing,
                name: name.unwrap_or_else(|| key.short()),
                at: at.to_owned(),
                stolen: false,
                ssh: Vec::new(),
            });
        }
        for gone in &mut known {
            gone.stolen |= stolen;
            for line in ssh {
                if !gone.ssh.contains(line) {
                    gone.ssh.push(line.clone());
                }
            }
        }
        self.removed.append(&mut known);
    }
}

fn removed_key(key: &PeerKey, name: &str) -> ListError {
    bad(format!(
        "The key {} of {name} was removed from this fleet and cannot come back.",
        key.short()
    ))
}

/// Keeps the last `most`.
fn newest<T>(all: &mut Vec<T>, most: usize) {
    all.drain(..all.len().saturating_sub(most));
}

/// One thing that somebody asks for and a person signs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Change {
    /// A machine comes in, or one that is there gets a new entry.
    Add {
        /// Its entry.
        machine: Machine,
        /// The key it had before, which goes out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<PeerKey>,
    },
    /// A phone comes in.
    AddPhone {
        /// Its entry.
        phone: Phone,
    },
    /// Something about a machine changes. What is not named stays.
    Set {
        /// Its key.
        key: PeerKey,
        /// Its new principal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        principal: Option<String>,
        /// Its new name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Its fixed addresses, in place of those it had.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        addrs: Option<Vec<String>>,
    },
    /// A key goes out for good.
    Remove {
        /// The key.
        key: PeerKey,
        /// The pairing that is meant, if it is a phone's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pairing: Option<String>,
        /// Whether somebody else had it.
        #[serde(default)]
        stolen: bool,
        /// The public ssh keys that go out with it.
        #[serde(default)]
        ssh: Vec<String>,
    },
    /// A relay comes in, or the one at the same address changes.
    Relay {
        /// Its entry.
        relay: Relay,
    },
    /// A relay goes out. Its key may come back.
    RemoveRelay {
        /// Where it is.
        url: String,
    },
}

/// A change that waits for a signature, on the machine where it was asked for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// What [`id_on`](Request::id_on) gives for that machine.
    pub id: String,
    /// When.
    pub at: String,
    /// On which machine.
    pub on: String,
    /// Through which door the call came, or `line` for somebody with an invitation.
    pub door: String,
    /// The keys on whose behalf it was asked.
    #[serde(default)]
    pub by: Vec<PeerKey>,
    /// The principal that asked.
    pub who: String,
    /// What was asked for.
    pub change: Change,
}

impl Request {
    /// The id this request has on `machine`: the first 16 digits of the hash over the machine's key
    /// and everything else in the request. Whoever collects requests works it out again, so that no
    /// machine can answer the request of another.
    pub fn id_on(&self, machine: &PeerKey) -> String {
        let mut rest = serde_json::to_value(self).unwrap_or_default();
        if let Some(fields) = rest.as_object_mut() {
            fields.remove("id");
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(&machine.0);
        hasher.update(&canonical(&rest));
        hex::encode(&hasher.finalize().as_bytes()[..8])
    }
}

/// A key that one machine does not let in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    /// The key.
    pub key: PeerKey,
    /// The pairing that is meant, if it is a phone's.
    #[serde(default)]
    pub pairing: Option<String>,
    /// What it is called.
    pub name: String,
    /// Since when.
    pub at: String,
    /// The keys on whose behalf it was blocked.
    #[serde(default)]
    pub by: Vec<PeerKey>,
    /// Whether somebody else had the key.
    #[serde(default)]
    pub stolen: bool,
    /// Whether a signed list says so too. Then it never ends in this fleet.
    #[serde(default)]
    pub signed: bool,
    /// The public ssh keys that were taken out with it.
    #[serde(default)]
    pub ssh: Vec<String>,
}

/// A temporary key, and until when it is good.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUntil {
    /// The key.
    pub key: PeerKey,
    /// Until when, in unix seconds.
    pub until: u64,
}

/// Somebody whom a relay lets through: a key, with no name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayPeer {
    /// The key.
    pub key: PeerKey,
    /// The key of its guest door. Only who has one may name temporary keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub door: Option<PeerKey>,
}

/// What a relay learns of a list: the keys in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayText {
    /// The version of the text.
    pub v: u32,
    /// The number of the list.
    pub n: u64,
    /// The fleet key.
    pub fleet: PeerKey,
    /// The BLAKE3 hash of the text of the list, in hex.
    pub list: String,
    /// Everybody it lets through.
    pub keys: Vec<RelayPeer>,
}

impl RelayText {
    /// Where the list it was made for stands in the order.
    fn rank(&self) -> Result<Rank, ListError> {
        match hex::decode(&self.list) {
            Some(hash) if self.n > 0 => Ok(Rank { n: self.n, hash }),
            _ => Err(bad("The text for the relays does not name its list.")),
        }
    }
}

/// What a relay gets in place of the list, from each machine that reaches it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayList {
    /// The version of this message.
    pub v: u32,
    /// The text of a [`RelayText`].
    pub relay: String,
    /// The signature over its bytes, in hex.
    pub relay_sig: String,
    /// The temporary keys of the sender: its guests and open invitations.
    #[serde(default)]
    pub until: Vec<KeyUntil>,
}

impl RelayList {
    /// The text, if `fleet` signed it, and where its list stands in the order. That is the same place
    /// as [`SignedList::open`] gives, so that a relay and a machine always agree which is the newer.
    pub fn open(&self, fleet: &PeerKey) -> Result<(RelayText, Rank), ListError> {
        readable(self.v)?;
        let text: RelayText = open_text(fleet, RELAY, &self.relay, &self.relay_sig)?;
        if text.fleet != *fleet {
            return Err(ListError::OtherFleet);
        }
        let rank = text.rank()?;
        Ok((text, rank))
    }
}

/// Makes both texts of a checked list and signs them, for [`FleetKey::sign`](crate::fleet_code::FleetKey::sign).
pub(crate) fn sign_list(
    seed: &[u8; 32],
    list: &FleetList,
    owner: &dyn Fn(&str) -> bool,
) -> Result<SignedList, ListError> {
    let machines = list.machines.iter().map(|machine| RelayPeer {
        key: machine.key,
        door: machine.door.filter(|_| owner(&machine.principal)),
    });
    let others = list.relays.iter().map(|relay| relay.key);
    let others = others.chain(list.phones.iter().map(|phone| phone.key));
    let text = |error: serde_json::Error| bad(error.to_string());
    let signed = serde_json::to_string(list).map_err(text)?;
    let relay = serde_json::to_string(&RelayText {
        v: VERSION,
        n: list.n,
        fleet: list.fleet,
        list: hex::encode(&hash_of(&signed)),
        keys: machines
            .chain(others.map(|key| RelayPeer { key, door: None }))
            .collect(),
    })
    .map_err(text)?;
    if signed.len() > MAX_LIST || relay.len() > MAX_LIST {
        return Err(ListError::TooBig);
    }
    Ok(SignedList {
        v: VERSION,
        sig: hex::encode(&sign(seed, LIST, signed.as_bytes())),
        relay_sig: hex::encode(&sign(seed, RELAY, relay.as_bytes())),
        list: signed,
        relay,
    })
}

/// The type of key whose 32 bytes are the id themselves.
const ED25519: &str = "ssh-ed25519";

/// The id of a paired device, from the OpenSSH line of its public key: the key itself if it is an
/// Ed25519 one, and otherwise the BLAKE3 hash of what the line holds in base64. So machines and
/// devices are named alike. `None` if the line holds no key.
pub fn device_id(public_key: &str) -> Option<PeerKey> {
    let mut words = public_key.split_whitespace();
    let (kind, blob) = (words.next()?, words.next()?);
    let blob = STANDARD.decode(blob).ok()?;
    let mut rest = &blob[..];
    // The key names its own type once more, and that has to be the same one.
    if string(&mut rest)? != kind.as_bytes() || rest.is_empty() {
        return None;
    }
    if kind == ED25519 {
        let key = string(&mut rest)?.try_into().ok()?;
        return rest.is_empty().then_some(PeerKey(key));
    }
    Some(PeerKey(*blake3::hash(&blob).as_bytes()))
}

/// Takes a text with its length in front (RFC 4251).
fn string<'a>(from: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = from.split_first_chunk::<4>()?;
    let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
    let (text, rest) = rest.split_at_checked(length)?;
    *from = rest;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(kind: &str, parts: &[&[u8]]) -> String {
        let mut blob = Vec::new();
        for part in [kind.as_bytes()].iter().chain(parts) {
            blob.extend_from_slice(&u32::try_from(part.len()).unwrap().to_be_bytes());
            blob.extend_from_slice(part);
        }
        format!("{kind} {} me@phone", STANDARD.encode(blob))
    }

    #[test]
    fn an_ed25519_line_gives_its_key() {
        let key = PeerKey::from_seed(&[9; 32]);
        let text = line(ED25519, &[&key.0]);
        assert_eq!(device_id(&text), Some(key));
        // Without a comment, and with more room between the words.
        let words: Vec<&str> = text.split(' ').take(2).collect();
        assert_eq!(device_id(&words.join("  \t")), Some(key));
    }

    #[test]
    fn another_key_gives_a_hash_that_stays_the_same() {
        let text = line("ssh-rsa", &[&[1, 0, 1], &[0xC3; 257]]);
        let id = device_id(&text).unwrap();
        assert_eq!(
            id.to_string(),
            "ae80d990025749529b01763ec85263d502f65b1d7acd380cbe57c1deaa82ea6f"
        );
        assert_eq!(device_id(text.strip_suffix(" me@phone").unwrap()), Some(id));
        assert_ne!(
            device_id(&line("ssh-rsa", &[&[1, 0, 1], &[0xC4; 257]])),
            Some(id)
        );
    }

    #[test]
    fn what_is_no_key_has_no_id() {
        let key = PeerKey::from_seed(&[9; 32]);
        let good = line(ED25519, &[&key.0]);
        let blob = good.split(' ').nth(1).unwrap();
        for wrong in [
            String::new(),
            ED25519.to_owned(),
            format!("{ED25519} not-base64!"),
            format!("ssh-rsa {blob}"),
            line(ED25519, &[&key.0[..31]]),
            line(ED25519, &[&key.0, b"more"]),
            line("ssh-rsa", &[]),
            format!("{ED25519} {}", STANDARD.encode([0xFF; 8])),
        ] {
            assert_eq!(device_id(&wrong), None, "{wrong}");
        }
    }
}

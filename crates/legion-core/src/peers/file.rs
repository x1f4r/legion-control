//! `state/mesh/fleet.json`: a [`Book`] as it lies on the disk.
//!
//! The file is read as a whole or not at all. Its list is signed, and the rest is guarded by a sum
//! at its head: if one byte of a blocked key were another one, a thief would be let in again and
//! nothing would look wrong. So whatever does not fit means that this machine has no fleet.
//!
//! ```json
//! {"sum":"<64 hex>","v":1,"signed":{…},"moved":null,"blocked":[…],"asked":[…]}
//! ```
//!
//! `sum` is the BLAKE3 hash of every byte behind the comma that follows it. Programs write this file
//! and never a person. One without a sum is taken if it has exactly the fields above.
//!
//! A version that adds a field takes this machine out of its fleet if it is undone and an older one
//! runs again. So it has to go on writing the old form until it has shown that it works. Whatever
//! form it writes, the sum stays as it is above: by it an older version sees that a file it does not
//! know is whole, and leaves it to the version that knows it.

use legion_wire::peers::{Block, Request, SignedList};
use legion_wire::{PeerKey, VERSION};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::book::{Book, Opened};
use super::{Moved, Unusable};

/// The most the file may hold: the list, every block and every request at their limits, twice.
pub(super) const MOST: u64 = 16 * 1024 * 1024;

const HEAD: &str = "{\"sum\":\"";
const BEHIND: &str = "\",";
/// The digits of a BLAKE3 hash.
const SUM: usize = 64;

#[derive(Serialize)]
struct Writing<'a> {
    v: u32,
    signed: &'a SignedList,
    moved: &'a Option<Moved>,
    blocked: &'a [Block],
    asked: &'a [Request],
}

/// No field has a default: one that is missing is as wrong as one too many.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reading {
    v: u32,
    signed: SignedList,
    #[serde(deserialize_with = "Option::deserialize")]
    moved: Option<Moved>,
    blocked: Vec<Block>,
    asked: Vec<Value>,
}

/// The text of a claim: whose list this is, before its signature was checked.
#[derive(Deserialize)]
struct Claim {
    fleet: PeerKey,
}

/// The bytes of a book.
pub(super) fn write(book: &Book) -> Result<Vec<u8>, String> {
    let rest = serde_json::to_string(&Writing {
        v: VERSION,
        signed: &book.list.signed,
        moved: &book.moved,
        blocked: &book.blocked,
        asked: &book.asked,
    })
    .map_err(|error| error.to_string())?;
    let rest = &rest[1..];
    let text = format!(
        "{HEAD}{}{BEHIND}{rest}",
        blake3::hash(rest.as_bytes()).to_hex()
    );
    if text.len() as u64 > MOST {
        return Err(format!("it would hold more than {} MiB", MOST >> 20));
    }
    Ok(text.into_bytes())
}

/// The book in these bytes, or why they are none: [`Unusable::Lost`] if they are damaged, and
/// [`Unusable::Unknown`] if their sum says that they are as legion wrote them.
pub(super) fn read(bytes: &[u8]) -> Result<Book, Unusable> {
    let lost = |why: &str| Unusable::Lost(why.to_owned());
    let text = std::str::from_utf8(bytes).map_err(|_| lost("it is no text"))?;
    match summed(text) {
        Some((sum, rest)) if blake3::hash(rest.as_bytes()).to_hex().as_str() == sum => {
            understand(&format!("{{{rest}")).map_err(Unusable::Unknown)
        }
        Some(_) => Err(lost("it was changed or damaged after it was written")),
        None => understand(text).map_err(Unusable::Lost),
    }
}

/// The book that the text says, without its sum.
fn understand(text: &str) -> Result<Book, String> {
    let mut unknown = None;
    let mut reader = serde_json::Deserializer::from_str(text);
    let read: Reading = serde_ignored::deserialize(&mut reader, |path| {
        unknown.get_or_insert_with(|| path.to_string());
    })
    .and_then(|read| reader.end().map(|()| read))
    .map_err(|error| format!("it does not parse: {error}"))?;
    if let Some(field) = unknown {
        return Err(format!(
            "it has a field that this version does not know, {field}"
        ));
    }
    if read.v != VERSION {
        return Err(format!(
            "it has the version {}, which this legion does not know",
            read.v
        ));
    }
    let asked = read.asked.into_iter().map(request);
    let asked = asked.collect::<Result<Vec<Request>, String>>()?;
    let list = open(&read.signed).map_err(|error| format!("its list cannot be used: {error}"))?;
    let mut book = Book::new(list);
    book.moved = read.moved;
    book.blocked = read.blocked;
    book.asked = asked;
    book.settle();
    Ok(book)
}

/// One request. What is asked for is read by what kind of change it is, and there a field that nobody
/// knows is not reported. So it has to say the same when it is written again.
fn request(value: Value) -> Result<Request, String> {
    let wrong = || "one of its requests is not what a request has to be".to_owned();
    let request = Request::deserialize(&value).map_err(|_| wrong())?;
    let again = serde_json::to_value(&request).map_err(|_| wrong())?;
    if again == value {
        Ok(request)
    } else {
        Err(wrong())
    }
}

/// The list in bytes that are no book any more, if at least that is whole. With it a machine that
/// lost the rest still knows its fleet, and never goes back to an older list.
pub(super) fn salvage(bytes: &[u8]) -> Option<Opened> {
    #[derive(Deserialize)]
    struct Signed {
        signed: SignedList,
    }
    let read: Signed = serde_json::from_slice(bytes).ok()?;
    open(&read.signed).ok()
}

/// Opens a list with the fleet key that its own text names. Only for what lies in our own file: who
/// may put a fleet there is decided before it is written.
fn open(signed: &SignedList) -> Result<Opened, String> {
    let claim: Claim = serde_json::from_str(&signed.list).map_err(|error| error.to_string())?;
    Opened::check(&claim.fleet, signed).map_err(|error| error.to_string())
}

/// The sum at the head of the text, and what it was made of.
fn summed(text: &str) -> Option<(&str, &str)> {
    let behind = text.strip_prefix(HEAD)?;
    let sum = behind.get(..SUM)?;
    Some((sum, behind.get(SUM..)?.strip_prefix(BEHIND)?))
}

#[cfg(test)]
mod tests {
    use legion_wire::peers::Change;
    use serde_json::json;

    use super::*;
    use crate::ctx::Door;
    use crate::testing::TestFleet;

    /// A book with something in every part.
    fn book() -> Book {
        let mut fleet = TestFleet::new(&["tower", "pi"]);
        fleet.change(&[Change::Remove {
            key: PeerKey([9; 32]),
            pairing: None,
            stolen: true,
            ssh: vec!["ssh-ed25519 AAAA old".to_owned()],
        }]);
        let mut book = Book::new(Opened::check(&fleet.fleet(), fleet.signed()).unwrap());
        book.moved = Some(Moved {
            from: PeerKey([5; 32]),
            at: "2027-01-01T12:00:00.000Z".to_owned(),
            by: vec![PeerKey([6; 32])],
            door: Door::Ssh,
        });
        let own = fleet.key("tower");
        book.block(
            Block {
                key: fleet.key("pi"),
                pairing: None,
                name: "pi".to_owned(),
                at: "2027-01-01T12:00:00.000Z".to_owned(),
                by: vec![PeerKey([7; 32])],
                stolen: true,
                signed: false,
                ssh: Vec::new(),
            },
            &own,
        )
        .unwrap();
        let request = Request {
            id: String::new(),
            at: String::new(),
            on: "tower".to_owned(),
            door: "mcp".to_owned(),
            by: Vec::new(),
            who: "agent:claude".to_owned(),
            change: Change::Remove {
                key: fleet.key("pi"),
                pairing: None,
                stolen: true,
                ssh: Vec::new(),
            },
        };
        book.ask(request, &own, jiff::Timestamp::UNIX_EPOCH)
            .unwrap();
        book
    }

    fn same(one: &Book, other: &Book) -> bool {
        one.list.signed == other.list.signed
            && one.moved == other.moved
            && one.blocked == other.blocked
            && one.asked == other.asked
    }

    #[test]
    fn a_book_comes_back_as_it_was_written() {
        let book = book();
        let bytes = write(&book).unwrap();
        assert!(same(&book, &read(&bytes).unwrap()));
        assert_eq!(book.blocked.len(), 2);
        // The same as the form in the design, with the sum in front.
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let fields: Vec<&String> = value.as_object().unwrap().keys().collect();
        assert_eq!(fields, ["sum", "v", "signed", "moved", "blocked", "asked"]);
        assert_eq!(salvage(&bytes).unwrap().rank, book.list.rank);
    }

    #[test]
    fn no_byte_can_be_another_one_and_no_end_be_missing() {
        let bytes = write(&book()).unwrap();
        for at in 0..bytes.len() {
            for flip in [0x01, 0x20] {
                let mut other = bytes.clone();
                other[at] ^= flip;
                assert!(read(&other).is_err(), "byte {at} of {}", bytes.len());
            }
        }
        for end in 0..bytes.len() {
            assert!(read(&bytes[..end]).is_err(), "cut off at {end}");
        }
        let mut longer = bytes.clone();
        longer.extend_from_slice(b"{}");
        assert!(read(&longer).is_err());
    }

    #[test]
    fn without_a_sum_every_field_has_to_be_there_and_no_other() {
        let book = book();
        let bytes = write(&book).unwrap();
        let mut value: Value = serde_json::from_slice(&bytes).unwrap();
        value.as_object_mut().unwrap().shift_remove("sum");
        let plain = |value: &Value| read(value.to_string().as_bytes());
        assert!(same(&book, &plain(&value).unwrap()));

        for field in ["v", "signed", "moved", "blocked", "asked"] {
            let mut less = value.clone();
            less.as_object_mut().unwrap().shift_remove(field);
            assert!(plain(&less).is_err(), "{field}");
        }
        let places = [
            "/more",
            "/signed/more",
            "/moved/more",
            "/blocked/0/more",
            "/asked/0/more",
            "/asked/0/change/more",
        ];
        for place in places {
            let (parent, field) = place.rsplit_once('/').unwrap();
            let mut more = value.clone();
            more.pointer_mut(parent).unwrap()[field] = json!(1);
            assert!(plain(&more).is_err(), "{place}");
        }
        for version in [0, 2] {
            let mut other = value.clone();
            other["v"] = json!(version);
            let error = plain(&other).unwrap_err();
            assert!(matches!(&error, Unusable::Lost(why) if why.contains("version")));
        }
        // A list that nobody signed, and one that says to be of a fleet it is not signed by.
        let mut other = value.clone();
        other["signed"]["sig"] = json!("0".repeat(128));
        assert!(plain(&other).is_err());
        assert!(salvage(other.to_string().as_bytes()).is_none());
    }

    #[test]
    fn a_damaged_book_still_gives_its_list() {
        let book = book();
        let mut bytes = write(&book).unwrap();
        let at = bytes.len() - 3;
        bytes.truncate(at);
        assert!(salvage(&bytes).is_none());
        let mut value: Value = serde_json::from_slice(&write(&book).unwrap()).unwrap();
        value["blocked"] = json!("nonsense");
        let damaged = value.to_string();
        assert!(read(damaged.as_bytes()).is_err());
        assert_eq!(salvage(damaged.as_bytes()).unwrap().rank, book.list.rank);
    }
}

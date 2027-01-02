//! Changes TOML that a person has written: only what is different, and every comment stays.
//!
//! Each of the files is read into values and changed there. What comes out is brought into the text
//! of the old one, and the caller reads the new text again before it is written, so that no mistake
//! here can give somebody more than was asked for.

use jiff::Timestamp;
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::PeerKey;
use serde::de::DeserializeOwned;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

/// The most keys an entry names in `by`, as `Call::behalf` gives.
const MAX_BY: usize = 8;

/// What the entries under one key of a file say. One that is wrong is left out alone.
#[derive(Clone, Debug)]
pub(crate) struct Entries<T> {
    /// Those that can be read, each with its place in the file.
    pub good: Vec<(usize, T)>,
    /// What is wrong with the others, in sentences.
    pub bad: Vec<String>,
}

impl<T> Default for Entries<T> {
    fn default() -> Entries<T> {
        Entries {
            good: Vec::new(),
            bad: Vec::new(),
        }
    }
}

impl<T> Entries<T> {
    /// Reads each table as `R` and then as `T`. `means` ends the sentence about one that is wrong,
    /// such as "it grants nothing".
    pub(crate) fn read<R: DeserializeOwned>(
        file: &str,
        key: &str,
        means: &str,
        tables: Vec<toml::Table>,
        understand: impl Fn(R) -> Result<T, String>,
    ) -> Entries<T> {
        let mut entries = Entries::default();
        for (place, table) in tables.into_iter().enumerate() {
            let read = table
                .try_into::<R>()
                .map_err(|error| error.message().trim_end().replace('\n', " "))
                .and_then(&understand);
            match read {
                Ok(entry) => entries.good.push((place, entry)),
                Err(why) => entries.bad.push(format!(
                    "{file}: {means}, because of what stands in [[{key}]] number {}: {}.",
                    place + 1,
                    why.trim_end_matches('.')
                )),
            }
        }
        entries
    }

    /// Takes out every entry that `twice` finds more than once, since nobody knows which is meant.
    pub(crate) fn only_once<K: PartialEq>(
        &mut self,
        what: impl Fn(&T) -> K,
        say: impl Fn(&T) -> String,
    ) {
        let keys: Vec<K> = self.good.iter().map(|(_, entry)| what(entry)).collect();
        let twice: Vec<bool> = keys
            .iter()
            .map(|key| keys.iter().filter(|other| *other == key).count() > 1)
            .collect();
        let mut twice = twice.into_iter();
        let mut said: Vec<String> = Vec::new();
        self.good.retain(|(_, entry)| {
            if !twice.next().unwrap_or_default() {
                return true;
            }
            let text = say(entry);
            if !said.contains(&text) {
                said.push(text);
            }
            false
        });
        self.bad.append(&mut said);
    }

    /// The entries without their places.
    pub(crate) fn all(&self) -> Vec<T>
    where
        T: Clone,
    {
        self.good.iter().map(|(_, entry)| entry.clone()).collect()
    }
}

/// Whether both hold the same, in any order.
pub(crate) fn alike<T: PartialEq>(one: &[T], other: &[T]) -> bool {
    let mut left: Vec<&T> = other.iter().collect();
    one.len() == other.len()
        && one.iter().all(|entry| {
            let found = left.iter().position(|same| *same == entry);
            found.map(|index| left.swap_remove(index)).is_some()
        })
}

/// A time, written as a text or as TOML writes one. It has to say from which clock it is.
pub(crate) fn time(key: &str, value: &toml::Value) -> Result<Timestamp, String> {
    let text = match value {
        toml::Value::String(text) => text.clone(),
        toml::Value::Datetime(time) => time.to_string(),
        _ => return Err(format!("{key} is no time")),
    };
    text.parse().map_err(|_| {
        format!("{key} = {text:?} is not a time such as 2027-01-31T18:00:00Z, with its zone")
    })
}

/// The keys in `by`, as long as they can have come from a call.
pub(crate) fn by(keys: Vec<PeerKey>) -> Result<Vec<PeerKey>, String> {
    if keys.len() > MAX_BY {
        return Err(format!("by names more than {MAX_BY} keys"));
    }
    Ok(keys)
}

/// Whether this can be the name of a service or a guest, which stand in addresses of web pages.
pub(crate) fn name_ok(name: &str) -> bool {
    let plain = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let bytes = name.as_bytes();
    bytes.len() <= 63
        && bytes.first().is_some_and(plain)
        && bytes.iter().all(|byte| plain(byte) || b"_-".contains(byte))
}

/// The text as something that can be changed. It was read before, so it parses.
pub(crate) fn document(text: &str) -> Result<DocumentMut, ErrorBody> {
    text.parse().map_err(|error: toml_edit::TomlError| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("The file cannot be changed: {error}."),
        )
    })
}

/// Gives a key another value, or takes it out. The comments around it stay.
pub(crate) fn set(table: &mut dyn TableLike, key: &str, value: Option<Value>) {
    let Some(mut value) = value else {
        table.remove(key);
        return;
    };
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(old) => {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
}

/// The table under `key`, made if it is not there.
pub(crate) fn table<'a>(doc: &'a mut DocumentMut, key: &str) -> Option<&'a mut dyn TableLike> {
    doc.entry(key)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
}

/// A list of texts.
pub(crate) fn texts<T: ToString>(all: &[T]) -> Value {
    Value::Array(all.iter().map(T::to_string).collect())
}

/// The entries under `key`, as `[[key]]`.
fn entries<'a>(doc: &'a mut DocumentMut, key: &str) -> Option<&'a mut ArrayOfTables> {
    let item = doc
        .entry(key)
        .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()));
    if !item.is_array_of_tables() {
        // Somebody wrote it as `key = [{…}]`.
        *item = std::mem::take(item)
            .into_array_of_tables()
            .map_or_else(|item| item, Item::ArrayOfTables);
    }
    item.as_array_of_tables_mut()
}

/// Brings `new` into the entries under `key`. `old` are those that were read, each with its place in
/// the file. An entry that could not be read has none there and is left as it is.
///
/// `same` says whether two are the same entry, even if something in them is different, and `write`
/// brings an entry into its table.
pub(crate) fn bring_in<T: PartialEq>(
    doc: &mut DocumentMut,
    key: &str,
    old: &[(usize, T)],
    new: &[T],
    same: impl Fn(&T, &T) -> bool,
    write: impl Fn(&T, &mut dyn TableLike),
) {
    let mut left: Vec<&T> = new.iter().collect();
    // First the ones that did not change, so that none of them is taken for another one that did.
    let mut kept: Vec<Option<&T>> = old
        .iter()
        .map(|(_, was)| {
            let index = left.iter().position(|one| *one == was)?;
            Some(left.remove(index))
        })
        .collect();
    for ((_, was), kept) in old.iter().zip(&mut kept) {
        if kept.is_none()
            && let Some(index) = left.iter().position(|one| same(one, was))
        {
            *kept = Some(left.remove(index));
        }
    }
    if left.is_empty()
        && old
            .iter()
            .zip(&kept)
            .all(|((_, was), now)| *now == Some(was))
    {
        return;
    }
    let Some(tables) = entries(doc, key) else {
        return;
    };
    for ((place, was), now) in old.iter().zip(&kept).rev() {
        match now {
            Some(now) if *now == was => {}
            Some(now) => {
                if let Some(table) = tables.get_mut(*place) {
                    write(now, table);
                }
            }
            None => {
                tables.remove(*place);
            }
        }
    }
    for entry in left {
        let mut table = Table::new();
        write(entry, &mut table);
        tables.push(table);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(one: &(String, i64), table: &mut dyn TableLike) {
        set(table, "name", Some(one.0.as_str().into()));
        set(table, "n", Some(one.1.into()));
    }

    fn brought(text: &str, old: &[(usize, (&str, i64))], new: &[(&str, i64)]) -> String {
        let own = |(name, n): &(&str, i64)| ((*name).to_owned(), *n);
        let old: Vec<_> = old.iter().map(|(at, one)| (*at, own(one))).collect();
        let new: Vec<_> = new.iter().map(own).collect();
        let mut doc = document(text).unwrap();
        bring_in(
            &mut doc,
            "a",
            &old,
            &new,
            |one, other| one.0 == other.0,
            write,
        );
        doc.to_string()
    }

    const TEXT: &str = "# top\nv = 1\n\n# the first\n[[a]]\nname = \"one\" # of two\nn = 1\n\n# broken\n[[a]]\nnama = \"x\"\n\n[[a]]\nname = \"two\"\nn = 2 # twice\nmore = 3\n\n# the end\n";

    #[test]
    fn what_did_not_change_stays_byte_for_byte() {
        let old = [(0, ("one", 1)), (2, ("two", 2))];
        assert_eq!(brought(TEXT, &old, &[("one", 1), ("two", 2)]), TEXT);
        // Another order in memory is no change.
        assert_eq!(brought(TEXT, &old, &[("two", 2), ("one", 1)]), TEXT);
        assert_eq!(
            brought(TEXT, &old, &[("one", 1), ("two", 5)]),
            TEXT.replace("n = 2 #", "n = 5 #")
        );
    }

    #[test]
    fn an_entry_goes_and_comes_and_a_broken_one_stays() {
        let old = [(0, ("one", 1)), (2, ("two", 2))];
        let gone = brought(TEXT, &old, &[("two", 2)]);
        assert!(
            !gone.contains("one") && gone.contains("# broken\n[[a]]\nnama"),
            "{gone}"
        );
        assert!(
            gone.contains("n = 2 # twice") && gone.contains("# the end"),
            "{gone}"
        );
        let more = brought(TEXT, &old, &[("one", 1), ("two", 2), ("three", 3)]);
        assert!(more.contains("[[a]]\nname = \"three\"\nn = 3\n"), "{more}");
        assert!(
            more.starts_with(TEXT.trim_end_matches("\n# the end\n")),
            "{more}"
        );
    }

    #[test]
    fn entries_in_one_line_can_be_changed_too() {
        let text = "a = [{ name = \"one\", n = 1 }]\n";
        let new = brought(text, &[(0, ("one", 1))], &[("one", 2), ("two", 2)]);
        let read: toml::Table = new.parse().unwrap();
        let entries = read["a"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{new}");
        assert_eq!(entries[0]["n"].as_integer(), Some(2));
    }

    #[test]
    fn a_file_without_entries_gets_the_first_one() {
        assert_eq!(
            brought("", &[], &[("one", 1)]),
            "[[a]]\nname = \"one\"\nn = 1\n"
        );
        assert_eq!(brought("v = 1\n", &[], &[]), "v = 1\n");
    }
}

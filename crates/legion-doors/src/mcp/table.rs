//! Long lists as tables, so an answer does not fill an agent's context with the same names and
//! values over and over.
//!
//! Every tool's answer goes through here, and only on its way out of this door: the command line,
//! the HTTP API and other nodes read the tool's own form. Nothing is left out. A list stays as the
//! tool gave it unless the table is much shorter, since the plain form is easier to read.

use serde_json::{Map, Value, json};

/// The key, first in an answer that has tables, whose text says how to read them.
const KEY: &str = "tables";

const NOTE: &str = "An object with `columns` and `rows` is a table of entries, with nothing left out. Each row has the values of `columns`, in that order. A row that ends early has the `usual` values in the columns it leaves out. null means that the entry has no such field. Put the `prefix` of a column before each of its values. `also` says how to get a field that has no column.";

/// The least a table has to save, in bytes: more than the note costs.
const LEAST_SAVED: usize = 500;

/// A list of entries with more fields than this stays as it is: entries that share few of their
/// fields would become rows of nulls.
const MOST_COLUMNS: usize = 64;

/// An answer as one line of JSON, its long lists as tables.
pub(super) fn text(mut answer: Value) -> String {
    if !has_rows(&answer)
        && let Value::Object(fields) = &mut answer
        // A tool with a field of this name keeps it, and its own form.
        && !fields.contains_key(KEY)
    {
        let mut tables = false;
        for value in fields.values_mut() {
            tables |= shorten(value);
        }
        if tables {
            fields.shift_insert(0, KEY.to_owned(), json!(NOTE));
        }
    }
    answer.to_string()
}

/// Whether a tool's own data has an object with `rows`, as the answer of a database has. Next to a
/// table nobody could tell the two apart, so such an answer keeps the tool's form as a whole.
fn has_rows(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.contains_key("rows") || fields.values().any(has_rows),
        Value::Array(list) => list.iter().any(has_rows),
        _ => false,
    }
}

/// Turns the long lists in a value into tables, and says whether there was one.
fn shorten(value: &mut Value) -> bool {
    let mut tables = false;
    match value {
        Value::Object(fields) => {
            for field in fields.values_mut() {
                tables |= shorten(field);
            }
        }
        Value::Array(entries) => {
            for entry in entries.iter_mut() {
                tables |= shorten(entry);
            }
            if let Some(table) = table(entries) {
                *value = table;
                tables = true;
            }
        }
        _ => {}
    }
    tables
}

/// A list of objects as a table, when that is shorter by a fifth and by [`LEAST_SAVED`].
fn table(list: &[Value]) -> Option<Value> {
    let entries: Vec<&Map<String, Value>> =
        list.iter().map(Value::as_object).collect::<Option<_>>()?;
    let before = length(list);
    if before < LEAST_SAVED {
        return None;
    }
    let mut columns: Vec<&str> = Vec::new();
    for entry in &entries {
        for (field, value) in *entry {
            // null stands for a field that is not there, so a list that has a null of its own
            // cannot be a table.
            if value.is_null() {
                return None;
            }
            if !columns.contains(&field.as_str()) {
                if columns.len() == MOST_COLUMNS {
                    return None;
                }
                columns.push(field);
            }
        }
    }

    let mut also = Map::new();
    if entries.iter().all(|entry| ends_in_name(entry)) {
        columns.retain(|column| *column != "name");
        also.insert("name".to_owned(), json!("the last part of path"));
    }

    // A value more than half of the entries have is the column's usual one. Those columns come
    // last, the ones that differ most often first, so that most rows can end early.
    let mut plain = Vec::new();
    let mut usual = Vec::new();
    for column in columns {
        match usual_value(&entries, column) {
            Some((value, others)) => usual.push((others, column, value)),
            None => plain.push((column, prefix(&entries, column))),
        }
    }
    usual.sort_by_key(|(others, ..)| std::cmp::Reverse(*others));

    let rows: Vec<Value> = entries
        .iter()
        .map(|entry| {
            let mut row: Vec<Value> = plain
                .iter()
                .map(|(column, prefix)| match entry.get(*column) {
                    Some(Value::String(text)) => json!(text.get(prefix.len()..)),
                    other => json!(other),
                })
                .collect();
            let differs = usual
                .iter()
                .rposition(|(_, column, value)| !same(entry.get(*column), *value))
                .map_or(0, |last| last + 1);
            row.extend(
                usual[..differs]
                    .iter()
                    .map(|(_, column, _)| json!(entry.get(*column))),
            );
            Value::Array(row)
        })
        .collect();

    let mut table = Map::new();
    table.insert(
        "columns".to_owned(),
        plain
            .iter()
            .map(|(column, _)| *column)
            .chain(usual.iter().map(|(_, column, _)| *column))
            .collect(),
    );
    let prefixes: Map<String, Value> = plain
        .iter()
        .filter(|(_, prefix)| !prefix.is_empty())
        .map(|(column, prefix)| ((*column).to_owned(), json!(prefix)))
        .collect();
    let usual: Map<String, Value> = usual
        .into_iter()
        .map(|(_, column, value)| (column.to_owned(), json!(value)))
        .collect();
    for (key, explained) in [("prefix", prefixes), ("also", also), ("usual", usual)] {
        if !explained.is_empty() {
            table.insert(key.to_owned(), Value::Object(explained));
        }
    }
    table.insert("rows".to_owned(), Value::Array(rows));
    let table = Value::Object(table);
    let saved = before.saturating_sub(table.to_string().len());
    (saved >= LEAST_SAVED && saved >= before / 5).then_some(table)
}

/// The bytes a list takes as JSON.
fn length(list: &[Value]) -> usize {
    list.iter().map(|entry| entry.to_string().len() + 1).sum()
}

/// Whether an entry's name only says again how its path ends.
fn ends_in_name(entry: &Map<String, Value>) -> bool {
    let (Some(Value::String(name)), Some(Value::String(path))) =
        (entry.get("name"), entry.get("path"))
    else {
        return false;
    };
    // A name that has a separator in it would be cut short by whoever takes the path apart.
    !name.is_empty()
        && !name.contains(['/', '\\'])
        && path
            .strip_suffix(name.as_str())
            .is_some_and(|directory| directory.ends_with(['/', '\\']))
}

/// What more than half of the entries have in a column, where having nothing counts as well, and
/// how many have something else.
fn usual_value<'a>(
    entries: &[&'a Map<String, Value>],
    column: &str,
) -> Option<(Option<&'a Value>, usize)> {
    // Only the value that is left after each other one has taken one of it away can have a majority.
    let mut candidate = None;
    let mut left = 0;
    for value in entries.iter().map(|entry| entry.get(column)) {
        if left == 0 {
            candidate = value;
        }
        if same(candidate, value) {
            left += 1;
        } else {
            left -= 1;
        }
    }
    let count = entries
        .iter()
        .filter(|entry| same(entry.get(column), candidate))
        .count();
    (count * 2 > entries.len()).then_some((candidate, entries.len() - count))
}

/// Whether two values are written the same. `==` is not enough: it takes -0.0 for 0.0, and an object
/// for one with the same fields in another order.
fn same(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (Some(Value::Number(a)), Some(Value::Number(b))) => {
            a == b && a.as_f64().map(f64::is_sign_negative) == b.as_f64().map(f64::is_sign_negative)
        }
        (Some(Value::Array(a)), Some(Value::Array(b))) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(Some(a), Some(b)))
        }
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((a, one), (b, other))| a == b && same(Some(one), Some(other)))
        }
        _ => a == b,
    }
}

/// The directories every text in a column starts with, or nothing when they are not worth
/// telling.
fn prefix<'a>(entries: &[&'a Map<String, Value>], column: &str) -> &'a str {
    let mut shared: Option<&str> = None;
    for value in entries.iter().filter_map(|entry| entry.get(column)) {
        let Value::String(text) = value else {
            return "";
        };
        let so_far = shared.unwrap_or(text);
        let same = so_far
            .bytes()
            .zip(text.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        // Cut after a separator, which is also never inside a character.
        let end = so_far.as_bytes()[..same]
            .iter()
            .rposition(|byte| matches!(byte, b'/' | b'\\'))
            .map_or(0, |last| last + 1);
        shared = Some(&so_far[..end]);
    }
    shared.filter(|prefix| prefix.len() > 3).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads an answer the way its note says, and gives back what the tool answered. It takes
    /// nothing for a table that is not exactly one.
    fn read(text: &str) -> Value {
        let mut answer: Value = serde_json::from_str(text).unwrap();
        if answer.get(KEY) == Some(&json!(NOTE)) {
            answer.as_object_mut().unwrap().shift_remove(KEY);
            return plain(answer);
        }
        answer
    }

    fn plain(value: Value) -> Value {
        match value {
            Value::Object(table) if table.contains_key("rows") => entries(&table),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(field, value)| (field, plain(value)))
                    .collect(),
            ),
            Value::Array(list) => list.into_iter().map(plain).collect(),
            other => other,
        }
    }

    fn entries(table: &Map<String, Value>) -> Value {
        let none = Map::new();
        let explained = |key: &str| table.get(key).map_or(&none, |it| it.as_object().unwrap());
        let (prefix, also, usual) = (explained("prefix"), explained("also"), explained("usual"));
        for key in table.keys() {
            assert!(
                ["columns", "prefix", "also", "usual", "rows"].contains(&key.as_str()),
                "{key}"
            );
        }
        let columns: Vec<&str> = table["columns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|column| column.as_str().unwrap())
            .collect();
        // The usual values are those of the last columns, in order, and no other column's.
        let plain_columns = columns.len() - usual.len();
        assert!(columns[plain_columns..].iter().copied().eq(usual.keys()));
        for column in prefix.keys() {
            assert!(
                columns[..plain_columns].contains(&column.as_str()),
                "{column}"
            );
        }
        for row in table["rows"].as_array().unwrap() {
            let cells = row.as_array().unwrap().len();
            assert!((plain_columns..=columns.len()).contains(&cells), "{row}");
        }
        let entry = |row: &Value| {
            let mut entry = Map::new();
            for (at, column) in columns.iter().enumerate() {
                let value = match (row.get(at), prefix.get(*column)) {
                    (Some(Value::Null), _) => Value::Null,
                    (Some(text), Some(prefix)) => {
                        json!(format!(
                            "{}{}",
                            prefix.as_str().unwrap(),
                            text.as_str().unwrap()
                        ))
                    }
                    (Some(value), None) => value.clone(),
                    (None, _) => usual[*column].clone(),
                };
                if !value.is_null() {
                    let twice = entry.insert((*column).to_owned(), plain(value));
                    assert_eq!(twice, None, "{column}");
                }
            }
            if !also.is_empty() {
                assert_eq!(
                    *also,
                    *json!({"name": "the last part of path"})
                        .as_object()
                        .unwrap()
                );
                let path = entry["path"].as_str().unwrap();
                let name = path.rsplit(['/', '\\']).next().unwrap().to_owned();
                assert_eq!(entry.insert("name".to_owned(), json!(name)), None);
            }
            Value::Object(entry)
        };
        table["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(entry)
            .collect()
    }

    /// A directory as `fs.list` gives it: mostly programs, every fifth a link.
    fn listing(directory: &str, count: usize) -> Value {
        let entries: Vec<Value> = (0..count)
            .map(|at| {
                let name = format!("program-{at}");
                let path = format!("{directory}{name}");
                if at % 5 == 4 {
                    json!({"name": name, "path": path, "kind": "symlink", "size": 9, "mode": "0777", "target": "program-0"})
                } else {
                    json!({"name": name, "path": path, "kind": "file", "size": 1000 + at, "mode": "0755",
                        "category": "other", "mime": "application/octet-stream"})
                }
            })
            .collect();
        json!({"path": directory, "entries": entries, "total": count, "truncated": false})
    }

    #[test]
    fn a_long_list_is_a_table_that_says_how_to_read_it() {
        let listing = listing("/usr/bin/", 100);
        let text = text(listing.clone());
        assert!(text.len() * 3 < listing.to_string().len(), "{text}");
        assert!(!text.contains('\n'));
        assert!(text.starts_with(r#"{"tables":"An object with `columns`"#));
        let answer: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(answer["total"], json!(100));
        let table = &answer["entries"];
        assert_eq!(
            table["columns"],
            json!(["path", "size", "kind", "mode", "category", "mime", "target"])
        );
        assert_eq!(table["prefix"], json!({"path": "/usr/bin/"}));
        assert_eq!(table["also"], json!({"name": "the last part of path"}));
        assert_eq!(
            table["usual"],
            json!({"kind": "file", "mode": "0755", "category": "other",
                "mime": "application/octet-stream", "target": null})
        );
        assert_eq!(table["rows"][0], json!(["program-0", 1000]));
        assert_eq!(
            table["rows"][4],
            json!(["program-4", 9, "symlink", "0777", null, null, "program-0"])
        );
        assert_eq!(read(&text), listing);
    }

    #[test]
    fn every_kind_of_answer_reads_back_as_the_tool_gave_it() {
        let windows = listing(r"C:\Users\me\My programs\", 40);
        let fan_out = json!({"results": {
            "tower": {"ok": listing("/usr/bin/", 40)},
            "pi": {"ok": {"path": "/srv", "entries": []}},
            "nas": {"error": {"code": "unreachable", "message": "nas does not answer."}},
        }});
        // Lists inside the entries of a list, texts that start alike inside a character, and
        // fields that are empty, missing or of another type from one entry to the next.
        let mixed: Vec<Value> = (0..60)
            .map(|at| match at % 4 {
                0 => json!({"path": "/srv/ä", "deep": {"list": [1, "two", null]}, "on": true}),
                1 => json!({"path": "/srv/ö", "text": "", "on": at}),
                2 => json!({}),
                _ => {
                    json!({"text": "same", "members": listing("/usr/lib/", 30)["entries"]})
                }
            })
            .collect();
        for answer in [windows, fan_out, json!({"mixed": mixed})] {
            let text = text(answer.clone());
            assert!(text.contains("\"columns\""), "{text}");
            assert_eq!(read(&text), answer);
        }
    }

    #[test]
    fn a_tool_that_has_rows_of_its_own_keeps_its_form() {
        let query = json!({"columns": ["path"], "rows": [["/srv/a"], ["/srv/b"]]});
        let mut inside = listing("/usr/bin/", 50);
        inside["entries"][7]["found"] = json!({"rows": 2});
        for answer in [
            json!({"query": query, "entries": listing("/usr/bin/", 50)["entries"]}),
            json!({"columns": ["path"], "rows": listing("/usr/bin/", 50)["entries"]}),
            json!({"results": {"tower": {"ok": listing("/usr/bin/", 50)}, "pi": {"ok": query}}}),
            inside,
        ] {
            assert_eq!(text(answer.clone()), answer.to_string());
        }
    }

    #[test]
    fn values_that_are_equal_and_written_differently_stay_apart() {
        for (usual, other) in [
            ("0.0", "-0.0"),
            ("-0.0", "0"),
            ("0", "0.0"),
            ("1", "1.0"),
            ("18446744073709551615", "18446744073709551616"),
            ("-9223372036854775808", "-9223372036854775808.0"),
            ("[0.0]", "[-0.0]"),
            (r#"{"a":1,"b":2}"#, r#"{"b":2,"a":1}"#),
            (r#"{"a":{"b":0.0}}"#, r#"{"a":{"b":-0.0}}"#),
            (r#""1""#, "1"),
            ("false", "0"),
        ] {
            let mut answer = listing("/usr/bin/", 50);
            for entry in answer["entries"].as_array_mut().unwrap() {
                entry["at"] = serde_json::from_str(usual).unwrap();
            }
            answer["entries"][7]["at"] = serde_json::from_str(other).unwrap();
            let plain = answer["entries"].as_array().unwrap();
            let read = read(&text(answer.clone()));
            for (read, plain) in read["entries"].as_array().unwrap().iter().zip(plain) {
                assert_eq!(read["at"].to_string(), plain["at"].to_string());
            }
        }
    }

    #[test]
    fn a_name_that_is_not_the_end_of_the_path_keeps_its_column() {
        for (name, path) in [
            ("Legion", "/srv/legion-control"),
            ("control", "/srv/legion-control"),
            (r"a\b", r"/srv/a\b"),
        ] {
            let mut answer = listing("/srv/", 50);
            answer["entries"][7]["name"] = json!(name);
            answer["entries"][7]["path"] = json!(path);
            let text = text(answer.clone());
            let table: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(table["entries"].get("also"), None, "{name}");
            assert_eq!(read(&text), answer);
        }
    }

    #[test]
    fn the_plain_form_stays_where_a_table_gains_little_or_would_be_wrong() {
        let mut own_null = listing("/usr/bin/", 50);
        own_null["entries"][3]["target"] = Value::Null;
        let mut own_key = listing("/usr/bin/", 50);
        own_key[KEY] = json!(3);
        let told: Vec<Value> = (0..50)
            .map(|at| json!({"id": at, "text": format!("{at} ").repeat(60)}))
            .collect();
        let unlike: Vec<Value> = (0..100)
            .map(|at| json!({format!("field-{at}"): "x".repeat(20)}))
            .collect();
        for answer in [
            listing("/usr/bin/", 3),
            own_null,
            own_key,
            json!({"told": told}),
            json!({"unlike": unlike}),
            json!({"lines": vec!["the same line"; 200]}),
            json!([1, 2]),
            json!("text"),
        ] {
            assert_eq!(text(answer.clone()), answer.to_string());
        }
    }
}

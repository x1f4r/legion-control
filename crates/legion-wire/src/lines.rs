//! Cutting a byte stream into frames: where a JSON-RPC line ends, and whether it has an `id`.

use std::mem;

use bytes::BytesMut;

use crate::MAX_DATA;
use crate::channel::Gather;
use crate::frame::{Frame, tag};

/// Looks for a top-level `id` in one JSON object that arrives in pieces. It does not check the
/// JSON: a line that is none gets its answer from the program that reads it.
#[derive(Debug, Default)]
struct IdScan {
    found: Option<bool>,
    depth: u32,
    in_string: bool,
    escaped: bool,
    /// The next string at the top level is a key.
    at_key: bool,
    /// The key that is being read, as long as it can still be `id`.
    key: Option<Vec<u8>>,
    /// The last key was `id`.
    was_id: bool,
    /// Its value comes next.
    at_id: bool,
}

/// The longest way to write `id` with escapes, and the quotes: `"\u0069\u0064"`.
const LONGEST_ID: usize = 14;

impl IdScan {
    fn feed(&mut self, mut bytes: &[u8]) {
        while self.found.is_none() {
            if self.in_string && !self.escaped && self.key.is_none() {
                // Long texts are skipped at speed.
                match bytes.iter().position(|byte| matches!(byte, b'"' | b'\\')) {
                    Some(at) => bytes = &bytes[at..],
                    None => return,
                }
            }
            let Some((byte, rest)) = bytes.split_first() else {
                return;
            };
            bytes = rest;
            self.step(*byte);
        }
    }

    fn step(&mut self, byte: u8) {
        if self.in_string {
            if let Some(key) = &mut self.key {
                key.push(byte);
                if key.len() > LONGEST_ID {
                    self.key = None;
                }
            }
            match byte {
                _ if self.escaped => self.escaped = false,
                b'\\' => self.escaped = true,
                b'"' => {
                    self.in_string = false;
                    self.was_id = self.key.take().is_some_and(|key| {
                        serde_json::from_slice::<String>(&key).is_ok_and(|key| key == "id")
                    });
                }
                _ => {}
            }
            return;
        }
        if byte.is_ascii_whitespace() {
            return;
        }
        if self.at_id {
            // Numbers and strings are ids; `null` stands where a request was too broken for one.
            self.found = Some(byte == b'"' || byte == b'-' || byte.is_ascii_digit());
            return;
        }
        match byte {
            b'"' => {
                self.in_string = true;
                if self.depth == 1 && self.at_key {
                    self.key = Some(vec![byte]);
                }
            }
            b'{' | b'[' => {
                self.depth += 1;
                self.at_key = self.depth == 1 && byte == b'{';
            }
            b'}' | b']' => {
                self.depth = self.depth.saturating_sub(1);
                if self.depth == 0 {
                    self.found = Some(false);
                }
            }
            b':' if self.depth == 1 => {
                self.at_key = false;
                self.at_id = mem::take(&mut self.was_id);
            }
            b',' if self.depth == 1 => self.at_key = true,
            _ => {}
        }
    }
}

/// Is this a JSON-RPC line with an `id`, so a request or a reply and no notification? Our writers
/// put it right behind `jsonrpc`, where it is found at once; in any other order the line is read to
/// its end. Such a line ends in a [`tag::MARK`] frame.
pub fn has_id(line: &[u8]) -> bool {
    let mut scan = IdScan::default();
    scan.feed(line);
    scan.found == Some(true)
}

/// Collects bytes until they are worth a frame.
pub(crate) struct Gatherer {
    how: Gather,
    held: BytesMut,
    /// How much of `held` was looked through.
    looked: usize,
    scan: IdScan,
}

impl Gatherer {
    pub(crate) fn new(how: Gather) -> Gatherer {
        Gatherer {
            how,
            held: BytesMut::new(),
            looked: 0,
            scan: IdScan::default(),
        }
    }

    /// Where new bytes are appended.
    pub(crate) fn buffer(&mut self) -> &mut BytesMut {
        &mut self.held
    }

    /// Whether something waits that a pause of the source should send.
    pub(crate) fn waits(&self) -> bool {
        matches!(self.how, Gather::Block) && !self.held.is_empty()
    }

    /// The frames that are complete after bytes were appended.
    pub(crate) fn full(&mut self, frames: &mut Vec<Frame>) {
        loop {
            let reach = self.held.len().min(MAX_DATA);
            let line = match self.how {
                Gather::Line => self.held[self.looked..reach]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map(|at| self.looked + at + 1),
                Gather::Block => None,
            };
            if let Some(end) = line {
                self.look_to(end);
                let tag = if self.scan.found == Some(true) {
                    tag::MARK
                } else {
                    tag::DATA
                };
                self.scan = IdScan::default();
                self.cut(tag, end, frames);
            } else {
                self.look_to(reach);
                if reach < MAX_DATA {
                    return;
                }
                self.cut(tag::DATA, reach, frames);
            }
        }
    }

    /// Whatever is left, also half a line.
    pub(crate) fn rest(&mut self, frames: &mut Vec<Frame>) {
        self.full(frames);
        if !self.held.is_empty() {
            self.cut(tag::DATA, self.held.len(), frames);
        }
    }

    fn look_to(&mut self, end: usize) {
        if matches!(self.how, Gather::Line) {
            self.scan.feed(&self.held[self.looked..end]);
        }
        self.looked = end;
    }

    fn cut(&mut self, tag: u8, end: usize, frames: &mut Vec<Frame>) {
        frames.push(Frame::new(tag, self.held.split_to(end).freeze()));
        self.looked = 0;
    }
}

#[cfg(test)]
mod tests {
    use legion_proto::{Id, Notification, Request, Response, method};
    use proptest::prelude::*;
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn finds_the_id_wherever_it_stands() {
        let request = serde_json::to_vec(&Request::new(7, method::CALL, json!({"id": 1}))).unwrap();
        assert!(has_id(&request));
        let reply = serde_json::to_vec(&Response::ok(Some(Id::from("a")), json!([]))).unwrap();
        assert!(has_id(&reply));
        for with in [
            r#"{"id":0}"#,
            r#"{ "method":"call", "params":{"a":[{"b":"}"}],"c":"\"id\":"}, "id" : -3 }"#,
            r#"{"method":"x\\","id":"q"}"#,
            r#"{"\u0069\u0064":1}"#,
            "{\"jsonrpc\":\"2.0\",\"id\":\"1\"}\r\n",
        ] {
            assert!(has_id(with.as_bytes()), "{with}");
        }
        let event = serde_json::to_vec(&Notification::new(
            method::EVENT,
            json!({"id": 4, "text": "\"id\":5"}),
        ))
        .unwrap();
        assert!(!has_id(&event));
        for without in [
            "",
            "\n",
            "{}",
            "[1]",
            r#"[{"id":1}]"#,
            r#"{"jsonrpc":"2.0","id":null,"error":{"id":1}}"#,
            r#"{"jsonrpc":"2.0","method":"cancel","params":{"id":3}}"#,
            r#"{"idle":1,"a":"id"}"#,
            r#"{"x":"id","y":1}"#,
            "Warning: id: 5",
        ] {
            assert!(!has_id(without.as_bytes()), "{without}");
        }
    }

    fn frames(how: Gather, pieces: &[&[u8]]) -> Vec<(u8, usize)> {
        let mut gatherer = Gatherer::new(how);
        let mut frames = Vec::new();
        for piece in pieces {
            gatherer.buffer().extend_from_slice(piece);
            gatherer.full(&mut frames);
        }
        gatherer.rest(&mut frames);
        frames
            .iter()
            .map(|frame| (frame.tag, frame.body.len()))
            .collect()
    }

    #[test]
    fn a_line_is_one_frame_and_a_long_one_several() {
        let call = b"{\"id\":1}\n";
        let event = b"{\"method\":\"event\"}\n";
        assert_eq!(
            frames(
                Gather::Line,
                &[call, b"{\"id", b"\":2}", b"\n", event, b"{\"i"]
            ),
            [
                (tag::MARK, 9),
                (tag::MARK, 9),
                (tag::DATA, 19),
                (tag::DATA, 3)
            ]
        );
        let long = format!("{{\"id\":1,\"a\":\"{}\"}}\n", "x".repeat(5 * MAX_DATA / 2));
        let length = long.len();
        for id in [long.clone(), long.replace("\"id\"", "\"ie\"")] {
            let last = if id.contains("\"id\"") {
                tag::MARK
            } else {
                tag::DATA
            };
            let pieces: Vec<&[u8]> = id.as_bytes().chunks(70_001).collect();
            assert_eq!(
                frames(Gather::Line, &pieces),
                [
                    (tag::DATA, MAX_DATA),
                    (tag::DATA, MAX_DATA),
                    (last, length - 2 * MAX_DATA)
                ]
            );
        }
        assert_eq!(
            frames(Gather::Block, &[call, long.as_bytes()]),
            [
                (tag::DATA, MAX_DATA),
                (tag::DATA, MAX_DATA),
                (tag::DATA, length + 9 - 2 * MAX_DATA)
            ]
        );
    }

    fn any_json() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::from),
            any::<i64>().prop_map(Value::from),
            "(id|[\"\\\\{}:, a\\n])*".prop_map(Value::from),
        ];
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
                prop::collection::vec(("(id|i|[\"\\\\a:])*", inner), 0..4)
                    .prop_map(|pairs| Value::Object(pairs.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn agrees_with_a_json_reader(value in any_json(), cut in any::<prop::sample::Index>()) {
            let expected = value
                .get("id")
                .filter(|_| value.is_object())
                .is_some_and(|id| id.is_number() || id.is_string());
            let line = serde_json::to_vec(&value).unwrap();
            prop_assert_eq!(has_id(&line), expected);
            let (front, back) = line.split_at(cut.index(line.len() + 1));
            let mut scan = IdScan::default();
            scan.feed(front);
            scan.feed(back);
            prop_assert_eq!(scan.found == Some(true), expected);
        }
    }
}

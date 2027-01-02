//! Cuts what a program prints into text and control sequences, wherever one read ends and the next
//! begins. The screen and the filter of questions use the same one, so they never disagree about
//! where a sequence ends.
//!
//! Terminals do not agree either, and what one of them still takes for a long text is over for
//! another. So whatever could begin a sequence does begin one here, also in the middle of another.

/// How much of one sequence is kept while its end has not come yet. What a program can make us hold
/// is bounded by this, and every sequence that a terminal acts on is far shorter, but for images and
/// the clipboard. Those are handed on in parts.
pub(crate) const LONGEST: usize = 8 * 1024;

/// What a sequence is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `ESC` and one character, perhaps with others between them.
    Escape,
    /// `ESC [`: the most of them, from colours to the cursor.
    Csi,
    /// `ESC ]`: titles, links, colours, the clipboard, images.
    Osc,
    /// `ESC P`: Sixel images and questions about settings.
    Dcs,
    /// `ESC _`: images of Kitty.
    Apc,
    /// `ESC ^` and `ESC X`, which hardly any terminal acts on. Some take them for `ESC _`.
    Note,
}

impl Kind {
    /// The start of a sequence of this kind that no terminal knows, so that it throws away
    /// everything up to the end.
    fn unknown(self) -> &'static [u8] {
        match self {
            Kind::Escape => b"\x1b",
            Kind::Csi => b"\x1b[",
            Kind::Osc => b"\x1b]99999;",
            Kind::Dcs => b"\x1bPz",
            Kind::Apc => b"\x1b_z",
            Kind::Note => b"\x1b^z",
        }
    }
}

/// A piece of output. Together, the pieces are all of it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Piece<'a> {
    /// Text and single control characters. Never cut inside a character.
    Plain(&'a [u8]),
    /// A whole sequence.
    Whole(Kind, &'a [u8]),
    /// The start of a sequence that something else broke off. Most terminals forget it. Without a
    /// kind it is the rest of a long one.
    Broken(Option<Kind>, &'a [u8]),
    /// The first part of a sequence that is longer than [`LONGEST`].
    Begin(Kind, &'a [u8]),
    /// More of it.
    More(&'a [u8]),
    /// Its last part.
    End(&'a [u8]),
}

/// Where in a sequence we are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// In none.
    #[default]
    Ground,
    /// In a character, of which so many bytes are missing.
    Character(u8),
    /// After `ESC`.
    Escape,
    /// After `ESC` and a character that belongs in between.
    Between,
    /// After `ESC [`.
    Csi,
    /// In the text of one of the others.
    Text(Kind),
    /// There, after an `ESC` that may begin its end.
    TextEscape(Kind),
}

/// What a byte did.
enum Step {
    /// It belongs to what came before, and more is missing.
    On,
    /// It is the last one.
    Done,
    /// It cancels the sequence, and is its last one.
    Cancels,
    /// It begins something else, and the sequence is broken off. With `true`, the byte before it
    /// belongs to the new one as well.
    Breaks(bool),
}

/// The cutter. Holds at most [`LONGEST`] bytes of a sequence, and as many of the one before.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    state: State,
    /// Within a sequence, the byte before was 0xC2. Followed by one from 0x80 to 0x9F it is a
    /// control character of the second set, which some terminals obey.
    lead: bool,
    /// The sequence was longer than [`LONGEST`], and its parts are handed on.
    long: bool,
    /// The start of what is not whole yet.
    held: Vec<u8>,
    /// What was handed out last, if it was not whole in one read.
    given: Vec<u8>,
}

impl Scan {
    /// The next piece of `input`, which is moved on. `None` when nothing whole is left in it; the
    /// rest is kept for the next call.
    pub(crate) fn next<'a, 'b: 'a>(&'a mut self, input: &mut &'b [u8]) -> Option<Piece<'a>> {
        let bytes = *input;
        if bytes.is_empty() {
            return None;
        }
        if self.state == State::Ground {
            let length = plain(bytes);
            if length > 0 {
                let (text, rest) = bytes.split_at(length);
                *input = rest;
                return Some(Piece::Plain(text));
            }
            if let Some(length) = simple(bytes) {
                let (sequence, rest) = bytes.split_at(length);
                *input = rest;
                return Some(Piece::Whole(Kind::Csi, sequence));
            }
        }
        let kind = self.kind();
        let room = if self.long {
            bytes.len()
        } else {
            bytes.len().min(LONGEST - self.held.len())
        };
        for (at, &byte) in bytes[..room].iter().enumerate() {
            let step = self.step(byte);
            if matches!(step, Step::On) {
                continue;
            }
            let kind = self.kind().or(kind);
            let long = std::mem::take(&mut self.long);
            self.state = State::Ground;
            self.lead = false;
            let whole = matches!(step, Step::Done);
            let piece = match step {
                Step::Breaks(one_more) => {
                    if one_more && at == 0 {
                        // The byte that belongs to the new one came with an earlier read.
                        let first = self.held.pop();
                        self.give(&[]);
                        if let Some(byte) = first {
                            self.step(byte);
                            self.held.push(byte);
                        }
                        *input = bytes;
                        &self.given
                    } else {
                        let end = at - usize::from(one_more);
                        *input = &bytes[end..];
                        self.join(&bytes[..end])
                    }
                }
                _ => {
                    *input = &bytes[at + 1..];
                    self.join(&bytes[..=at])
                }
            };
            return Some(match kind {
                None => Piece::Plain(piece),
                Some(_) if !whole => Piece::Broken(kind.filter(|_| !long), piece),
                Some(_) if long => Piece::End(piece),
                Some(kind) => Piece::Whole(kind, piece),
            });
        }
        *input = &bytes[room..];
        if !self.long && self.held.len() + room < LONGEST {
            self.held.extend_from_slice(&bytes[..room]);
            return None;
        }
        // A byte that may begin the end, or something else, is not handed on before that is known.
        let open = matches!(self.state, State::TextEscape(_)) || self.lead;
        let begins = !std::mem::replace(&mut self.long, true);
        self.held.extend_from_slice(&bytes[..room]);
        let last = if open { self.held.pop() } else { None };
        self.give(&[]);
        self.held.extend(last);
        Some(match self.kind() {
            Some(kind) if begins => Piece::Begin(kind, &self.given),
            _ => Piece::More(&self.given),
        })
    }

    /// Nothing has begun that is not whole yet.
    pub(crate) fn is_idle(&self) -> bool {
        self.state == State::Ground
    }

    /// What another terminal has to be sent to stand where this one stands: what came of a sequence
    /// whose end is missing. Of a long one it gets a start that it will ignore.
    pub(crate) fn rest(&self) -> Vec<u8> {
        let mut rest = match self.kind() {
            Some(kind) if self.long => kind.unknown().to_vec(),
            _ => Vec::new(),
        };
        rest.extend_from_slice(&self.held);
        rest
    }

    /// Hands out what was held back, for the end of all output.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        let held = std::mem::take(&mut self.held);
        *self = Scan::default();
        held
    }

    /// `bytes` behind what is held, without copying if nothing is.
    fn join<'a>(&'a mut self, bytes: &'a [u8]) -> &'a [u8] {
        if self.held.is_empty() {
            return bytes;
        }
        self.give(bytes);
        &self.given
    }

    fn give(&mut self, bytes: &[u8]) {
        self.held.extend_from_slice(bytes);
        std::mem::swap(&mut self.held, &mut self.given);
        self.held.clear();
    }

    /// What we are in, or `None` for a character.
    fn kind(&self) -> Option<Kind> {
        match self.state {
            State::Ground | State::Character(_) => None,
            State::Escape | State::Between => Some(Kind::Escape),
            State::Csi => Some(Kind::Csi),
            State::Text(kind) | State::TextEscape(kind) => Some(kind),
        }
    }

    fn step(&mut self, byte: u8) -> Step {
        if let State::Ground = self.state {
            self.state = match byte {
                0x1b => State::Escape,
                0xc2..=0xdf => State::Character(1),
                0xe0..=0xef => State::Character(2),
                0xf0..=0xf4 => State::Character(3),
                _ => return Step::Done,
            };
            self.lead = byte == 0xc2;
            return Step::On;
        }
        if std::mem::take(&mut self.lead) {
            let fresh = matches!(self.state, State::Character(_));
            match byte {
                0x90 | 0x98 | 0x9b | 0x9d..=0x9f if fresh => {
                    self.state = match byte {
                        0x90 => State::Text(Kind::Dcs),
                        0x9b => State::Csi,
                        0x9d => State::Text(Kind::Osc),
                        0x9f => State::Text(Kind::Apc),
                        _ => State::Text(Kind::Note),
                    };
                    return Step::On;
                }
                // The older way to ask who we are.
                0x9a if fresh => {
                    self.state = State::Escape;
                    return Step::Done;
                }
                0x90 | 0x98 | 0x9b | 0x9d..=0x9f => return Step::Breaks(true),
                0x9c if matches!(self.state, State::Text(_)) => return Step::Done,
                _ => {}
            }
        }
        match (self.state, byte) {
            (State::Character(missing), 0x80..=0xbf) => {
                if missing > 1 {
                    self.state = State::Character(missing - 1);
                    return Step::On;
                }
                return Step::Done;
            }
            (State::Character(_), _) => return Step::Breaks(false),
            (State::TextEscape(_), b'\\') => return Step::Done,
            (State::TextEscape(_), _) => return Step::Breaks(true),
            (_, 0x18 | 0x1a) => return Step::Cancels,
            (State::Text(kind), 0x1b) => self.state = State::TextEscape(kind),
            (_, 0x1b) => return Step::Breaks(false),
            (_, 0xc2) => self.lead = true,
            (State::Text(Kind::Osc), 0x07) => return Step::Done,
            (State::Escape, b'[') => self.state = State::Csi,
            (State::Escape, b']') => self.state = State::Text(Kind::Osc),
            (State::Escape, b'P') => self.state = State::Text(Kind::Dcs),
            (State::Escape, b'_') => self.state = State::Text(Kind::Apc),
            (State::Escape, b'X' | b'^') => self.state = State::Text(Kind::Note),
            (State::Escape, b' '..=b'/') => self.state = State::Between,
            (State::Escape | State::Between, b'0'..=b'~') => return Step::Done,
            (State::Csi, b'@'..=b'~') => return Step::Done,
            _ => {}
        }
        Step::On
    }
}

/// How many bytes at the start are text: up to what begins a sequence, or a character whose end is
/// missing.
fn plain(bytes: &[u8]) -> usize {
    let mut at = 0;
    while let Some(found) = opening(&bytes[at..]) {
        at += found;
        if bytes[at] == 0x1b {
            return at;
        }
        match bytes.get(at + 1) {
            None | Some(0x90 | 0x98 | 0x9a | 0x9b | 0x9d..=0x9f) => return at,
            Some(_) => at += 1,
        }
    }
    whole(bytes)
}

/// How long the sequence at the start is if it is one like nearly all: `ESC [`, numbers, and the
/// character that ends it. This only saves the way byte by byte.
fn simple(bytes: &[u8]) -> Option<usize> {
    let body = bytes.strip_prefix(b"\x1b[")?;
    let body = &body[..body.len().min(LONGEST - 2)];
    let end = body.iter().position(|byte| !(b' '..=b'?').contains(byte))?;
    (b'@'..=b'~').contains(&body[end]).then_some(end + 3)
}

/// How many bytes there are up to the last character, if the end of that is missing. Otherwise all.
pub(crate) fn whole(bytes: &[u8]) -> usize {
    for (behind, &byte) in bytes.iter().rev().take(3).enumerate() {
        let length = match byte {
            0x80..=0xbf => continue,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        if length > behind + 1 {
            return bytes.len() - behind - 1;
        }
        break;
    }
    bytes.len()
}

/// The first byte that may open a sequence. Between two sequences there is often only a word. The
/// long way through other text is taken in steps the compiler turns into single instructions.
fn opening(bytes: &[u8]) -> Option<usize> {
    let opens = |byte: u8| byte == 0x1b || byte == 0xc2;
    let near = &bytes[..bytes.len().min(16)];
    if let Some(at) = near.iter().position(|&byte| opens(byte)) {
        return Some(at);
    }
    let (chunks, _) = bytes.as_chunks::<32>();
    let clear = chunks
        .iter()
        .take_while(|chunk| !chunk.iter().fold(false, |any, &byte| any | opens(byte)))
        .count()
        * 32;
    bytes[clear..]
        .iter()
        .position(|&byte| opens(byte))
        .map(|at| clear + at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pieces, each as one letter and its bytes, with the parts of a long one joined.
    fn pieces(reads: &[&[u8]]) -> Vec<(char, Vec<u8>)> {
        let mut scan = Scan::default();
        let mut all: Vec<(char, Vec<u8>)> = Vec::new();
        for read in reads {
            let mut input = *read;
            while let Some(piece) = scan.next(&mut input) {
                let (what, bytes) = match piece {
                    Piece::Plain(bytes) => ('t', bytes),
                    Piece::Whole(Kind::Escape, bytes) => ('e', bytes),
                    Piece::Whole(Kind::Csi, bytes) => ('c', bytes),
                    Piece::Whole(Kind::Osc, bytes) => ('o', bytes),
                    Piece::Whole(Kind::Dcs, bytes) => ('d', bytes),
                    Piece::Whole(Kind::Apc, bytes) => ('a', bytes),
                    Piece::Whole(Kind::Note, bytes) => ('n', bytes),
                    Piece::Broken(_, bytes) => ('x', bytes),
                    Piece::Begin(_, bytes) => ('l', bytes),
                    Piece::More(bytes) | Piece::End(bytes) => ('m', bytes),
                };
                match all.last_mut() {
                    Some((last, text)) if (*last == 't' && what == 't') || what == 'm' => {
                        text.extend_from_slice(bytes);
                    }
                    _ => all.push((what, bytes.to_vec())),
                }
            }
        }
        let rest = scan.rest();
        if !rest.is_empty() {
            all.push(('r', rest));
        }
        all
    }

    fn of(text: &[u8]) -> Vec<(char, String)> {
        pieces(&[text])
            .into_iter()
            .map(|(what, bytes)| (what, String::from_utf8_lossy(&bytes).into_owned()))
            .collect()
    }

    fn expect(text: &str, wanted: &[(char, &str)]) {
        let got = of(text.as_bytes());
        let got: Vec<(char, &str)> = got.iter().map(|(what, text)| (*what, &**text)).collect();
        assert_eq!(got, wanted, "for {text:?}");
    }

    #[test]
    fn every_kind_of_sequence_is_told_from_text() {
        expect("plain\r\n", &[('t', "plain\r\n")]);
        expect(
            "a\x1b[1;31mb\x1b7\x1b(0c",
            &[
                ('t', "a"),
                ('c', "\x1b[1;31m"),
                ('t', "b"),
                ('e', "\x1b7"),
                ('e', "\x1b(0"),
                ('t', "c"),
            ],
        );
        expect(
            "\x1b]2;t\x07\x1b]2;t\x1b\\\x1bPq#0\x1b\\\x1b_Ga=q\x1b\\\x1b^n\x1b\\\x1bXn\x1b\\.",
            &[
                ('o', "\x1b]2;t\x07"),
                ('o', "\x1b]2;t\x1b\\"),
                ('d', "\x1bPq#0\x1b\\"),
                ('a', "\x1b_Ga=q\x1b\\"),
                ('n', "\x1b^n\x1b\\"),
                ('n', "\x1bXn\x1b\\"),
                ('t', "."),
            ],
        );
        // The second set of control characters, and letters that start with the same byte.
        expect(
            "12°C\u{9b}6n\u{9d}0;é\u{9c}\u{9a}»",
            &[
                ('t', "12°C"),
                ('c', "\u{9b}6n"),
                ('o', "\u{9d}0;é\u{9c}"),
                ('e', "\u{9a}"),
                ('t', "»"),
            ],
        );
    }

    #[test]
    fn a_sequence_ends_where_another_one_begins() {
        expect("\x1b[3\x1b[1m", &[('x', "\x1b[3"), ('c', "\x1b[1m")]);
        expect("\x1b\x1b[1m", &[('x', "\x1b"), ('c', "\x1b[1m")]);
        expect("\x1b[3\x18m", &[('x', "\x1b[3\x18"), ('t', "m")]);
        expect("\x1b]0;a\x1b[6n", &[('x', "\x1b]0;a"), ('c', "\x1b[6n")]);
        expect(
            "\x1bPq1\u{9b}6n\x1b\\",
            &[('x', "\x1bPq1"), ('c', "\u{9b}6n"), ('e', "\x1b\\")],
        );
        expect("\x1b[1é;\u{9b}6n", &[('x', "\x1b[1é;"), ('c', "\u{9b}6n")]);
        // A bell ends only a text of `ESC ]`.
        expect("\x1b_a\x07b\x1b\\", &[('a', "\x1b_a\x07b\x1b\\")]);
    }

    #[test]
    fn the_cuts_between_reads_change_nothing() {
        let text = "x\x1b[1;2mé€😀\x1b]8;;http://tower.example\x1b\\l\x1b]8;;\x07\u{9b}6n\x1b[3\x1b7\
             \x1bPq#0;2\x1b\\\x1b]0;a\x1b[6n°\x1b_G\u{9b}c\x1b\x1b[m\x1b[\u{9d}1;2\u{9c}end";
        let mut bytes = text.as_bytes().to_vec();
        // And bytes that are no text at all.
        bytes.extend_from_slice(b"\xff\xe2\x82A\xc2\x1b[m\xf0\x9f\x1b7\xe2\x82");
        let whole = pieces(&[&bytes]);
        let joined: Vec<u8> = whole.iter().flat_map(|(_, part)| part.clone()).collect();
        assert_eq!(joined, bytes);
        for one in 0..=bytes.len() {
            for two in one..=bytes.len() {
                let reads = [&bytes[..one], &bytes[one..two], &bytes[two..]];
                assert_eq!(pieces(&reads), whole, "cut at {one} and {two}");
            }
        }
        let single: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(pieces(&single), whole);
    }

    #[test]
    fn the_short_way_ends_where_the_long_one_does() {
        for length in LONGEST - 2..=LONGEST + 2 {
            let mut bytes = b"\x1b[".to_vec();
            bytes.resize(length - 1, b'1');
            bytes.extend_from_slice(b"mafter");
            let single: Vec<&[u8]> = bytes.chunks(1).collect();
            let whole = pieces(&[&bytes]);
            assert_eq!(whole, pieces(&single), "{length}");
            let first = ('c', bytes[..length].to_vec());
            assert_eq!(whole[0] == first, length <= LONGEST, "{length}");
        }
    }

    #[test]
    fn a_long_text_passes_in_parts_and_is_never_held() {
        for end in ["\x1b\\", "\u{9c}"] {
            let mut image = b"\x1bPq".to_vec();
            image.resize(100_000, b'~');
            image.extend_from_slice(end.as_bytes());
            image.extend_from_slice(b"after");
            for size in [1, 7, 4096, LONGEST - 1, LONGEST, LONGEST + 1, 200_000] {
                let mut scan = Scan::default();
                let (mut out, mut ends) = (Vec::new(), 0);
                for read in image.chunks(size) {
                    let mut input = read;
                    while let Some(piece) = scan.next(&mut input) {
                        out.extend_from_slice(match piece {
                            Piece::Begin(Kind::Dcs, bytes) => {
                                assert!(out.is_empty());
                                bytes
                            }
                            Piece::More(bytes) => bytes,
                            Piece::End(bytes) => {
                                ends += 1;
                                bytes
                            }
                            Piece::Plain(bytes) => {
                                assert_eq!(ends, 1);
                                bytes
                            }
                            other => panic!("{other:?}"),
                        });
                    }
                    assert!(scan.held.len() <= LONGEST && scan.given.len() <= LONGEST + size);
                }
                assert_eq!((out == image, ends), (true, 1), "in reads of {size}");
            }
        }
    }

    #[test]
    fn a_question_in_a_long_text_is_found_wherever_a_read_ends() {
        let mut text = b"\x1b]1337;File=:".to_vec();
        text.resize(LONGEST + 100, b'A');
        text.extend_from_slice(b"\x1b[6nB");
        for cut in LONGEST - 2..text.len() {
            let mut found = pieces(&[&text[..cut], &text[cut..]]);
            found.retain(|(what, _)| *what == 'c' || *what == 't');
            assert_eq!(
                found,
                [('c', b"\x1b[6n".to_vec()), ('t', b"B".to_vec())],
                "cut at {cut}"
            );
        }
    }

    /// Who comes in the middle of a long text gets only the end of it, and that could look like the
    /// start of a question if it stood at the start.
    #[test]
    fn the_rest_of_a_long_text_is_nothing_that_a_terminal_knows() {
        for (start, other) in [
            ("\x1b]2;", "\x1b]99999;"),
            ("\x1bPq", "\x1bPz"),
            ("\x1b_Ga=T;", "\x1b_z"),
            ("\x1b^", "\x1b^z"),
            ("\x1bX", "\x1b^z"),
        ] {
            let text = [start, &"a".repeat(2 * LONGEST)].concat();
            let mut scan = Scan::default();
            let mut input = text.as_bytes();
            while scan.next(&mut input).is_some() {}
            assert_eq!(scan.rest(), other.as_bytes(), "{start:?}");
        }
    }

    #[test]
    fn the_rest_brings_another_cutter_to_the_same_place() {
        let text = b"a\x1b[1;2m\x1b]0;title\x1b\\\xe2\x82\xac\x1bPq1\x1b\\\xc2\x9b1m";
        for cut in 0..text.len() {
            let mut one = Scan::default();
            let mut input = &text[..cut];
            while one.next(&mut input).is_some() {}
            let rest = one.rest();
            let mut other = Scan::default();
            let mut input = &rest[..];
            assert_eq!(other.next(&mut input), None, "cut at {cut}");
            assert_eq!(
                (other.state, other.lead, &other.held),
                (one.state, one.lead, &one.held),
                "cut at {cut}"
            );
        }
    }
}

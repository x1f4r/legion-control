//! Reads what stands in a control sequence.

use super::scan::Kind;

/// Every sequence begins with two bytes, `ESC [` or the one character that means the same.
pub(crate) const INTRODUCER: usize = 2;

/// How many numbers of a sequence count. A terminal that gets more forgets the whole sequence.
const NUMBERS: usize = 32;

/// How many digits of a number every terminal counts. Beyond that some stop, and some begin again
/// at 0.
const DIGITS: usize = 9;

/// A sequence of the kind `ESC [`, taken apart.
#[derive(Debug)]
pub(crate) struct Csi {
    /// One of `<=>?` in front of the numbers, or 0.
    pub(crate) mark: u8,
    /// The characters between the numbers and the last one, or 0 each.
    pub(crate) between: [u8; 2],
    /// The last character, which says what to do.
    pub(crate) last: u8,
    /// It follows the rules. A terminal acts on no other, but may still answer one.
    pub(crate) sound: bool,
    /// It has more numbers than are read here, or greater or longer ones than any terminal needs,
    /// or one that belongs to none before it, or some where none may be. What they are to another
    /// terminal is then open.
    pub(crate) odd: bool,
    numbers: [u16; NUMBERS],
    /// Which of the numbers belong to the one before them, as in `4:3`.
    below: u32,
    count: usize,
}

impl Csi {
    /// Reads a whole sequence. Control characters and others that do not belong are passed over.
    pub(crate) fn read(raw: &[u8]) -> Csi {
        let mut csi = Csi {
            mark: 0,
            between: [0; 2],
            last: 0,
            sound: true,
            odd: false,
            numbers: [0; NUMBERS],
            below: 0,
            count: 1,
        };
        let mut first = true;
        let mut digits = 0;
        for &byte in raw.get(INTRODUCER..).unwrap_or_default() {
            match byte {
                b'<'..=b'?' if first => csi.mark = byte,
                b'<'..=b'?' => csi.sound = false,
                b'0'..=b'9' | b':' | b';' if csi.between[0] != 0 => {
                    (csi.sound, csi.odd) = (false, true);
                }
                b'0'..=b'9' => {
                    let number = &mut csi.numbers[csi.count - 1];
                    let more = number
                        .checked_mul(10)
                        .and_then(|number| number.checked_add(u16::from(byte - b'0')));
                    *number = more.unwrap_or(u16::MAX);
                    digits += 1;
                    csi.odd |= more.is_none() || digits > DIGITS;
                }
                b':' | b';' if csi.count == NUMBERS => (csi.sound, csi.odd) = (false, true),
                b':' | b';' => {
                    csi.odd |= byte == b':' && digits == 0;
                    csi.below |= u32::from(byte == b':') << csi.count;
                    csi.count += 1;
                    digits = 0;
                }
                b' '..=b'/' => match csi.between.iter_mut().find(|place| **place == 0) {
                    Some(place) => *place = byte,
                    None => csi.sound = false,
                },
                b'@'..=b'~' => csi.last = byte,
                _ => continue,
            }
            first = false;
        }
        csi
    }

    /// How many numbers there are, not counting those that belong to another one.
    pub(crate) fn len(&self) -> usize {
        self.count - self.below.count_ones() as usize
    }

    /// Every number, also those that belong to another one.
    pub(crate) fn all(&self) -> &[u16] {
        &self.numbers[..self.count]
    }

    /// The numbers, each with those that belong to it.
    pub(crate) fn groups(&self) -> impl Iterator<Item = &[u16]> {
        let mut at = 0;
        std::iter::from_fn(move || {
            if at >= self.count {
                return None;
            }
            let start = at;
            at += 1;
            while at < self.count && self.below & (1 << at) != 0 {
                at += 1;
            }
            Some(&self.numbers[start..at])
        })
    }

    /// The number at a place, and 0 if it is missing.
    pub(crate) fn number(&self, place: usize) -> u16 {
        self.groups().nth(place).map_or(0, |group| group[0])
    }

    /// The number at a place, where both 0 and nothing mean 1.
    pub(crate) fn count_at(&self, place: usize) -> usize {
        usize::from(self.number(place).max(1))
    }
}

/// Takes the characters out of a sequence that do not belong there: the control characters, and the
/// sequence without them. `None` if there are none, which is nearly always so.
///
/// Terminals obey control characters inside a sequence as if they stood in front of it. Only in a
/// text they pass them over, and everywhere others like 0x7F. What is left is still the same
/// sequence to them.
pub(crate) fn apart(kind: Kind, raw: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if let (Kind::Csi, [0x1b, b'[', body @ ..]) = (kind, raw)
        && body.iter().all(|byte| (b' '..0x7f).contains(byte))
    {
        return None;
    }
    let start = start(kind, raw)?;
    let is_text = !matches!(kind, Kind::Escape | Kind::Csi);
    let belongs = |byte: u8| {
        let ends = byte == 0x1b || (byte == 0x07 && kind == Kind::Osc);
        (b' '..0x7f).contains(&byte) || (is_text && (byte >= 0x80 || ends))
    };
    let (head, body) = raw.split_at_checked(start)?;
    if head.len() <= INTRODUCER && body.iter().all(|&byte| belongs(byte)) {
        return None;
    }
    let obeyed = |bytes: &[u8]| -> Vec<u8> {
        let all = bytes.iter().copied();
        all.filter(|byte| *byte < 0x20 && *byte != 0x1b).collect()
    };
    let mut controls = obeyed(head);
    if !is_text {
        controls.extend(obeyed(body));
    }
    let mut rest = match (raw, head) {
        ([0xc2, ..], _) => head.to_vec(),
        (_, [first, .., last]) => vec![*first, *last],
        _ => head.to_vec(),
    };
    rest.extend(body.iter().copied().filter(|&byte| belongs(byte)));
    Some((controls, rest))
}

/// Where the numbers or the text of a sequence begin. `None` if it is broken off before that.
fn start(kind: Kind, raw: &[u8]) -> Option<usize> {
    let opens: &[u8] = match kind {
        Kind::Escape => b"",
        Kind::Csi => b"[",
        Kind::Osc => b"]",
        Kind::Dcs => b"P",
        Kind::Apc => b"_",
        Kind::Note => b"X^",
    };
    match raw {
        // A character of the second set is a whole start.
        [0xc2, ..] => Some(INTRODUCER),
        _ if opens.is_empty() => Some(1),
        _ => Some(raw.iter().position(|byte| opens.contains(byte))? + 1),
    }
}

/// The start of a sequence with a text, the text, and its end, which one that is not whole has not.
pub(crate) fn parts(kind: Kind, raw: &[u8], whole: bool) -> (&[u8], &[u8], &[u8]) {
    let start = start(kind, raw).unwrap_or(raw.len()).min(raw.len());
    let (head, body) = raw.split_at(start);
    let end = match body.last() {
        _ if !whole => 0,
        Some(0x07) => 1,
        _ => body.len().min(2),
    };
    let (body, end) = body.split_at(body.len() - end);
    (head, body, end)
}

/// What stands between the start and the end of a whole sequence with a text, and its end.
pub(crate) fn text(raw: &[u8]) -> (&[u8], &[u8]) {
    let body = raw.get(INTRODUCER..).unwrap_or_default();
    let end = match body.last() {
        Some(0x07) => 1,
        _ => body.len().min(2),
    };
    body.split_at(body.len() - end)
}

/// Splits at the first `;`. Without one, everything is the first part.
pub(crate) fn first_part(text: &[u8]) -> (&[u8], Option<&[u8]>) {
    match text.iter().position(|&byte| byte == b';') {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    }
}

/// A decimal number that is nothing else. Zeros in front of it do not count.
pub(crate) fn decimal(text: &[u8]) -> Option<u32> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let zeros = text.iter().take_while(|&&digit| digit == b'0').count();
    let digits = &text[zeros..];
    (digits.len() <= DIGITS).then(|| {
        digits
            .iter()
            .fold(0, |number, &digit| number * 10 + u32::from(digit - b'0'))
    })
}

/// A colour as programs write it: `#rgb` with one to four digits for each part, or `rgb:r/g/b`.
pub(crate) fn color(text: &[u8]) -> Option<[u8; 3]> {
    // Each part is scaled from as many digits as it has.
    let part = |digits: &[u8]| -> Option<u8> {
        if digits.is_empty() || digits.len() > 4 {
            return None;
        }
        let value = digits.iter().try_fold(0u32, |value, &digit| {
            Some(value * 16 + char::from(digit).to_digit(16)?)
        })?;
        u8::try_from(value * 255 / ((1 << (4 * digits.len())) - 1)).ok()
    };
    if let Some(digits) = text.strip_prefix(b"#") {
        let size = digits.len() / 3;
        if size == 0 || digits.len() % 3 != 0 {
            return None;
        }
        // Here one digit is the upper half of the part, and not all of it.
        let part = |at: usize| {
            let digits = &digits[at * size..(at + 1) * size];
            match digits {
                [one] => part(&[*one, b'0']),
                _ => part(digits.get(..2)?).filter(|_| part(digits).is_some()),
            }
        };
        return Some([part(0)?, part(1)?, part(2)?]);
    }
    let mut parts = text.strip_prefix(b"rgb:")?.split(|&byte| byte == b'/');
    let color = [
        part(parts.next()?)?,
        part(parts.next()?)?,
        part(parts.next()?)?,
    ];
    parts.next().is_none().then_some(color)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(raw: &str) -> Vec<Vec<u16>> {
        Csi::read(raw.as_bytes())
            .groups()
            .map(<[u16]>::to_vec)
            .collect()
    }

    #[test]
    fn numbers_are_read_with_those_that_belong_to_them() {
        assert_eq!(groups("\x1b[m"), [[0]]);
        assert_eq!(groups("\x1b[;5H"), [[0], [5]]);
        assert_eq!(
            groups("\x1b[1;4:3;58:2::9:8:7m"),
            [vec![1], vec![4, 3], vec![58, 2, 0, 9, 8, 7]]
        );
        assert_eq!(groups("\x1b[99999999m"), [[u16::MAX]]);
        let csi = Csi::read(b"\x1b[?2026$p");
        assert_eq!((csi.mark, csi.between, csi.last), (b'?', [b'$', 0], b'p'));
        assert_eq!((csi.len(), csi.number(0), csi.count_at(1)), (1, 2026, 1));
        assert!(csi.sound);
        // The one character that means the same, and a line feed on the way.
        let csi = Csi::read("\u{9b}1\n2;3H".as_bytes());
        assert_eq!((csi.number(0), csi.number(1), csi.sound), (12, 3, true));
    }

    #[test]
    fn a_sequence_against_the_rules_is_not_sound() {
        for raw in ["\x1b[1?h", "\x1b[ 1q", "\x1b[ !\"q", "\x1b[??1h"] {
            assert!(!Csi::read(raw.as_bytes()).sound, "{raw:?}");
        }
        let many = |count: usize| format!("\x1b[{}m", vec!["1"; count].join(";"));
        assert!(Csi::read(many(NUMBERS).as_bytes()).sound);
        assert!(!Csi::read(many(NUMBERS + 1).as_bytes()).sound);
        assert!(!Csi::read(many(5000).as_bytes()).sound);
        // Another terminal may read more of them, or read long ones in another way.
        assert!(!Csi::read(many(NUMBERS).as_bytes()).odd);
        assert!(Csi::read(many(NUMBERS + 1).as_bytes()).odd);
        for (raw, odd) in [
            ("\x1b[1;000000018t", false),
            ("\x1b[1;0000000018t", true),
            ("\x1b[?65535h", false),
            ("\x1b[?65536h", true),
            ("\x1b[4:3;58:2::1:2:3m", true),
            ("\x1b[4:3;58:2:0:1:2:3m", false),
            ("\x1b[:18t", true),
            ("\x1b[;18t", false),
            ("\x1b[1 t", false),
            ("\x1b[1 8t", true),
        ] {
            assert_eq!(Csi::read(raw.as_bytes()).odd, odd, "{raw:?}");
        }
        assert_eq!(Csi::read(b"\x1b[1;4:3m").all(), [1, 4, 3]);
    }

    #[test]
    fn what_does_not_belong_into_a_sequence_is_taken_out() {
        for (kind, raw) in [
            (Kind::Csi, "\x1b[1;2m"),
            (Kind::Csi, "\u{9b}1;2m"),
            (Kind::Escape, "\x1b(0"),
            (Kind::Escape, "\u{9a}"),
            (Kind::Osc, "\x1b]2;\u{4e16}\x07"),
            (Kind::Osc, "\u{9d}2;a\x1b\\"),
            (Kind::Apc, "\x1b_Ga=q\x1b\\"),
            (Kind::Note, "\x1bXn\u{9c}"),
        ] {
            assert_eq!(apart(kind, raw.as_bytes()), None, "{raw:?}");
        }
        for (kind, raw, controls, rest) in [
            (Kind::Csi, "\x1b[1\r;\x7f2\nm", "\r\n", "\x1b[1;2m"),
            (Kind::Csi, "\x1b\n[?\u{e9}6n", "\n", "\x1b[?6n"),
            (Kind::Csi, "\u{9b}1\x082m", "\x08", "\u{9b}12m"),
            (Kind::Csi, "\x1b[1\x18", "\x18", "\x1b[1"),
            (Kind::Escape, "\x1b\t(\x070", "\t\x07", "\x1b(0"),
            (Kind::Escape, "\x1b\u{e9}Z", "", "\x1bZ"),
            (Kind::Osc, "\x1b\n]1\x010;?\x07", "\n", "\x1b]10;?\x07"),
            (Kind::Osc, "\x1b]2;\na\x1b\\", "", "\x1b]2;a\x1b\\"),
            (Kind::Dcs, "\x1b\x7fP\x07$qm\x1b\\", "", "\x1bP$qm\x1b\\"),
        ] {
            assert_eq!(
                apart(kind, raw.as_bytes()),
                Some((controls.as_bytes().to_vec(), rest.as_bytes().to_vec())),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn a_text_is_taken_from_between_its_ends() {
        assert_eq!(text(b"\x1b]2;a\x07"), (&b"2;a"[..], &b"\x07"[..]));
        assert_eq!(text(b"\x1b]2;a\x1b\\"), (&b"2;a"[..], &b"\x1b\\"[..]));
        assert_eq!(text("\u{9d}2;a\u{9c}".as_bytes()).0, b"2;a");
        assert_eq!(text(b"\x1b]\x07").0, b"");
        assert_eq!(first_part(b"2;a;b"), (&b"2"[..], Some(&b"a;b"[..])));
        assert_eq!(first_part(b"104"), (&b"104"[..], None));
    }

    #[test]
    fn a_sequence_with_a_text_has_three_parts() {
        for (kind, raw, whole, parted) in [
            (Kind::Osc, "\x1b]2;a\x07", true, ("\x1b]", "2;a", "\x07")),
            (
                Kind::Osc,
                "\u{9d}2;\x1b\\",
                true,
                ("\u{9d}", "2;", "\x1b\\"),
            ),
            (
                Kind::Osc,
                "\x1b\n]\x012\u{9c}",
                true,
                ("\x1b\n]", "\x012", "\u{9c}"),
            ),
            (Kind::Dcs, "\x1bP$q\x18", false, ("\x1bP", "$q\x18", "")),
            (Kind::Apc, "\x1b_", false, ("\x1b_", "", "")),
            (Kind::Apc, "\x1b", false, ("\x1b", "", "")),
        ] {
            let (head, body, end) = parted;
            assert_eq!(
                parts(kind, raw.as_bytes(), whole),
                (head.as_bytes(), body.as_bytes(), end.as_bytes()),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn colours_are_read_in_every_form() {
        for (text, wanted) in [
            ("#fff", [0xf0, 0xf0, 0xf0]),
            ("#102030", [0x10, 0x20, 0x30]),
            ("#111222333", [0x11, 0x22, 0x33]),
            ("#1111aaaaffff", [0x11, 0xaa, 0xff]),
            ("rgb:f/0/8", [0xff, 0, 0x88]),
            ("rgb:10/20/30", [0x10, 0x20, 0x30]),
            ("rgb:ffff/8080/0000", [0xff, 0x80, 0]),
        ] {
            assert_eq!(color(text.as_bytes()), Some(wanted), "{text}");
        }
        for text in [
            "",
            "#",
            "#12",
            "#12345",
            "#gggggg",
            "red",
            "?",
            "rgb:1/2",
            "rgb:1/2/3/4",
            "rgb:12345/1/1",
            "#123456789abcdef",
            "rgb:+1/1/1",
        ] {
            assert_eq!(color(text.as_bytes()), None, "{text}");
        }
        assert_eq!(decimal(b"255"), Some(255));
        assert_eq!(decimal(b"0"), Some(0));
        assert_eq!(decimal(b"0000000000011"), Some(11));
        assert_eq!(decimal(b"999999999"), Some(999_999_999));
        for text in ["", "-1", "1a", "1234567890"] {
            assert_eq!(decimal(text.as_bytes()), None);
        }
    }
}

//! Terminals of other makes, as far as it takes to know what they would answer. They read the same
//! bytes in different ways: where a text ends, which characters count, and what number it has.
//!
//! Written from what these terminals do and not from the filter, so that it does not agree with the
//! filter by its making.

/// A sequence as a terminal has read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Read {
    Csi {
        mark: u8,
        between: Vec<u8>,
        last: u8,
        numbers: Vec<u64>,
    },
    Osc(u64, String),
    /// The numbers in front of it, for those that see them as such, and the rest.
    Dcs(String, String),
    /// Some take `ESC ^` and `ESC X` for it, too.
    Apc(String),
    /// Who are you, in the older form.
    Who,
}

/// What a terminal does because of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Does {
    Answers(Read),
    Copies(Read),
}

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

pub type Reader = fn(&[u8]) -> Vec<Read>;
pub const MAKES: [(&str, Reader); 8] = [
    ("kitty", kitty),
    ("xterm", xterm),
    ("xterm.js", xterm_js),
    ("st", st),
    ("urxvt", urxvt),
    ("ghostty", ghostty),
    ("mlterm", mlterm),
    ("putty", putty),
];

pub fn does(reader: Reader, bytes: &[u8]) -> Vec<Does> {
    reader(bytes).into_iter().filter_map(judge).collect()
}

/// Kitty looks at bytes. A text goes on up to a bell or `ESC \`, whatever else comes, and a number
/// has at most five digits.
fn kitty(bytes: &[u8]) -> Vec<Read> {
    let mut all = Vec::new();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        if byte != ESC {
            continue;
        }
        let Some(&kind) = bytes.get(at) else { break };
        at += 1;
        match kind {
            b'[' => at = kitty_csi(bytes, at, &mut all),
            b']' | b'P' | b'_' | b'^' | b'X' => {
                let start = at;
                let end = (start..bytes.len())
                    .find(|&at| bytes[at] == BEL || bytes[at..].starts_with(b"\x1b\\"));
                let Some(end) = end else { break };
                at = end + if bytes[end] == BEL { 1 } else { 2 };
                let body = &bytes[start..end];
                let text = |body: &[u8]| String::from_utf8_lossy(body).into_owned();
                match kind {
                    b']' => {
                        let digits = body.iter().take(5).take_while(|b| b.is_ascii_digit());
                        let digits = digits.count();
                        let number = text(&body[..digits]).parse().unwrap_or(0);
                        let rest = &body[digits..];
                        let rest = rest.strip_prefix(b";").unwrap_or(rest);
                        all.push(Read::Osc(number, text(rest)));
                    }
                    b'P' => all.push(Read::Dcs(String::new(), text(body))),
                    b'_' => all.push(Read::Apc(text(body))),
                    _ => {}
                }
            }
            b'%' | b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' | b' ' | b'#' => at += 1,
            _ => {}
        }
    }
    all
}

/// Control characters work inside of it, and everything else that does not belong ends it. Numbers
/// count up to their sixteenth digit.
fn kitty_csi(bytes: &[u8], mut at: usize, all: &mut Vec<Read>) -> usize {
    let (mut mark, mut between) = (0, Vec::new());
    let mut numbers = Vec::new();
    let mut digits = String::new();
    let mut first = true;
    while let Some(&byte) = bytes.get(at) {
        at += 1;
        match byte {
            0x07..=0x0f => continue,
            b'<'..=b'?' if first => mark = byte,
            b'0'..=b'9' if between.is_empty() => {
                if digits.len() < 16 {
                    digits.push(char::from(byte));
                }
            }
            b';' if between.is_empty() => {
                numbers.push(digits.parse().unwrap_or(0));
                digits.clear();
            }
            b':' if between.is_empty() && !first => {
                numbers.extend(digits.parse::<u64>().ok());
                digits.clear();
            }
            b' '..=b'/' if between.is_empty() => {
                numbers.extend(digits.parse::<u64>().ok());
                digits.clear();
                between.push(byte);
            }
            b'@'..=b'~' => {
                numbers.extend(digits.parse::<u64>().ok());
                all.push(Read::Csi {
                    mark,
                    between,
                    last: byte,
                    numbers,
                });
                return at;
            }
            _ => return at,
        }
        first = false;
    }
    at
}

/// How one of the others reads characters.
struct Way {
    /// Characters that it does not see at all.
    unseen: fn(char) -> bool,
    /// The second set of control characters.
    second_set: bool,
    /// What cancels a sequence clears it, and does not leave it.
    stays: bool,
    /// Its texts end at the first zero.
    zero_ends: bool,
    /// Behind `ESC [ <number> u` it is still inside of that sequence.
    goes_on: bool,
    /// In front of what a text `ESC P` is about it passes over `<=>?` as well.
    marks: bool,
    /// A text that another sequence breaks off is whole.
    takes_half: bool,
    number: fn(&str) -> Option<(u64, &str)>,
}

fn xterm(bytes: &[u8]) -> Vec<Read> {
    let way = Way {
        unseen: |c| c.is_control() || c == char::REPLACEMENT_CHARACTER,
        second_set: false,
        stays: false,
        zero_ends: true,
        goes_on: true,
        marks: false,
        takes_half: true,
        // It counts on in 32 bits, and needs no `;`.
        number: |text| {
            let (digits, rest) = split(text, |c| c.is_ascii_digit());
            let number = digits.bytes().fold(0u32, |number, digit| {
                number
                    .wrapping_mul(10)
                    .wrapping_add(u32::from(digit - b'0'))
            });
            (!digits.is_empty()).then_some((number.into(), rest))
        },
    };
    read(&String::from_utf8_lossy(bytes), &way)
}

fn xterm_js(bytes: &[u8]) -> Vec<Read> {
    let way = Way {
        unseen: char::is_control,
        second_set: true,
        stays: false,
        zero_ends: false,
        goes_on: false,
        marks: false,
        takes_half: true,
        number: |text| {
            let (digits, rest) = split(text, |c| c.is_ascii_digit());
            let number = digits.trim_start_matches('0');
            let number = if number.is_empty() {
                0
            } else {
                number.parse().unwrap_or(u64::MAX)
            };
            let sound = !digits.is_empty() && (rest.is_empty() || rest.starts_with(';'));
            sound.then_some((number, rest))
        },
    };
    // What is no text it drops before it looks, and the mark for the order of bytes.
    let text: String = bytes
        .utf8_chunks()
        .flat_map(|chunk| chunk.valid().chars())
        .filter(|&c| c != '\u{feff}')
        .collect();
    read(&text, &way)
}

fn st(bytes: &[u8]) -> Vec<Read> {
    let way = Way {
        unseen: |_| false,
        second_set: true,
        stays: true,
        zero_ends: true,
        goes_on: false,
        marks: false,
        takes_half: true,
        number: atoi,
    };
    // It can be told to read bytes instead of characters, and back.
    let (off, on) = (b"\x1b%@", b"\x1b%G");
    let (mut text, mut rest) = (String::new(), bytes);
    while let Some(at) = find(rest, off) {
        let (front, behind) = rest.split_at(at + off.len());
        let until = find(behind, on).unwrap_or(behind.len());
        text.push_str(&String::from_utf8_lossy(front));
        text.extend(behind[..until].iter().map(|&byte| char::from(byte)));
        rest = &behind[until..];
    }
    text.push_str(&String::from_utf8_lossy(rest));
    read(&text, &way)
}

/// What `atoi` reads in the first part.
fn atoi(text: &str) -> Option<(u64, &str)> {
    let (front, _) = text.split_once(';').unwrap_or((text, ""));
    let rest = &text[front.len()..];
    let front = front.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let front = front.strip_prefix('+').unwrap_or(front);
    let (digits, _) = split(front, |c| c.is_ascii_digit());
    Some((digits.parse().unwrap_or(0), rest))
}

pub fn find(bytes: &[u8], wanted: &[u8]) -> Option<usize> {
    bytes.windows(wanted.len()).position(|some| some == wanted)
}

/// Nothing cancels a sequence here. One byte of the second set begins a text where no letter is.
fn mlterm(bytes: &[u8]) -> Vec<Read> {
    let way = Way {
        unseen: |_| false,
        second_set: false,
        stays: false,
        zero_ends: true,
        goes_on: false,
        marks: true,
        takes_half: false,
        number: atoi,
    };
    let mut text = String::new();
    for chunk in bytes.utf8_chunks() {
        text.extend(chunk.valid().chars().filter(|c| !"\x18\x1a".contains(*c)));
        for &byte in chunk.invalid() {
            text.push_str(if byte == 0x90 { "\x1bP" } else { "\u{fffd}" });
        }
    }
    read(&text, &way)
}

/// Where Ghostty is.
enum Place {
    Ground,
    Escape,
    Between,
    Csi(Vec<u8>),
    /// In a text, by the character that begins it.
    Text(u8, Vec<u8>),
}

/// Ghostty reads characters only outside of sequences. Inside it looks at bytes, where one of the
/// second set begins or ends something wherever it stands, but for the texts of `ESC ]`.
fn ghostty(bytes: &[u8]) -> Vec<Read> {
    let mut all = Vec::new();
    let mut place = Place::Ground;
    for &byte in bytes {
        let is_osc = matches!(place, Place::Text(b']', _));
        let next = match (&mut place, byte) {
            (Place::Ground, ESC) => Place::Escape,
            (Place::Ground, _) => continue,
            (_, ESC) => Place::Escape,
            (_, 0x18 | 0x1a) => Place::Ground,
            (Place::Text(b']', _), BEL) => Place::Ground,
            (_, 0x80..=0x9f) if !is_osc => match byte {
                0x90 => Place::Text(b'P', Vec::new()),
                0x9b => Place::Csi(Vec::new()),
                0x9d => Place::Text(b']', Vec::new()),
                0x98 | 0x9e | 0x9f => Place::Text(b'_', Vec::new()),
                _ => Place::Ground,
            },
            (Place::Text(_, body), _) => {
                body.push(byte);
                continue;
            }
            (_, 0..=0x1f | 0x7f | 0xa0..) => continue,
            (Place::Csi(body), b' '..=b'?') => {
                body.push(byte);
                continue;
            }
            (Place::Csi(body), _) => {
                let mut read = Vec::new();
                body.push(byte);
                kitty_csi(body, 0, &mut read);
                all.append(&mut read);
                Place::Ground
            }
            (Place::Escape, b'[') => Place::Csi(Vec::new()),
            (Place::Escape, b']' | b'P') => Place::Text(byte, Vec::new()),
            (Place::Escape, b'_' | b'^' | b'X') => Place::Text(b'_', Vec::new()),
            (Place::Escape | Place::Between, b' '..=b'/') => Place::Between,
            (Place::Escape, b'Z') => {
                all.push(Read::Who);
                Place::Ground
            }
            _ => Place::Ground,
        };
        // Whatever ends a text, it counts.
        if let Place::Text(kind, body) = std::mem::replace(&mut place, next) {
            let body = String::from_utf8_lossy(&body).into_owned();
            match kind {
                b'_' => all.push(Read::Apc(body)),
                b'P' => {
                    let (numbers, rest) = split(&body, |c| ('0'..=';').contains(c));
                    all.push(Read::Dcs(numbers.to_string(), rest.to_string()));
                }
                _ => {
                    let (number, rest) = split(&body, |c| c.is_ascii_digit());
                    if let (Ok(number), Some(rest)) = (number.parse(), rest.strip_prefix(';')) {
                        all.push(Read::Osc(number, rest.to_string()));
                    }
                }
            }
        }
    }
    all
}

/// Where PuTTY is.
#[derive(Clone, Copy)]
enum Spot {
    Ground,
    Escape,
    Between,
    Csi,
    /// In the numbers in front of a text.
    Numbers,
    /// In the seven digits of a colour, of which so many have come.
    Palette(u8),
    Text,
    /// In a text, behind a byte that may begin its end.
    Lead,
    TextEscape,
}

/// Nothing cancels a sequence in PuTTY. Before a text begins it obeys all control characters, also
/// those of the second set as single bytes. And it forgets the character that ends the numbers in
/// front of a text, whatever that is.
fn putty(bytes: &[u8]) -> Vec<Read> {
    let (mut all, mut spot) = (Vec::new(), Spot::Ground);
    let (mut numbers, mut text, mut is_osc) = (vec![0u32], Vec::new(), true);
    for &byte in bytes {
        let mut byte = byte;
        let obeys = matches!(
            spot,
            Spot::Escape | Spot::Between | Spot::Csi | Spot::Numbers
        );
        if obeys && (0x80..0xa0).contains(&byte) {
            if byte == 0x9a {
                continue;
            }
            (spot, byte) = (Spot::Escape, byte - 0x40);
        }
        let ends = matches!(
            (spot, byte),
            (Spot::Numbers | Spot::Text, BEL) | (Spot::TextEscape, b'\\') | (Spot::Lead, 0x9c)
        );
        if ends {
            let text = text.split(|&byte| byte == 0).next();
            // It has 262 colours, and answers for no other number.
            if is_osc
                && numbers[0] == 4
                && text == Some(b"?")
                && numbers.get(1).is_none_or(|&color| color < 262)
            {
                all.push(Read::Osc(4, "?".to_string()));
            }
            spot = Spot::Ground;
            continue;
        }
        spot = match (spot, byte) {
            (Spot::Numbers | Spot::Text, ESC) => Spot::TextEscape,
            (Spot::Ground | Spot::Escape | Spot::Between | Spot::Csi, ESC) => Spot::Escape,
            (
                Spot::Ground | Spot::Escape | Spot::Between | Spot::Csi | Spot::Numbers,
                0..=0x1f | 0x7f,
            )
            | (Spot::Ground, _) => spot,
            (Spot::TextEscape, b' '..=b'/') => spot,
            (Spot::Escape, b' '..=b'/') => Spot::Between,
            (Spot::Escape | Spot::TextEscape, b'[') => {
                text.clear();
                Spot::Csi
            }
            (Spot::Escape | Spot::TextEscape, b']' | b'X' | b'^' | b'_') => {
                (numbers, is_osc) = (vec![0], byte == b']');
                text.clear();
                Spot::Numbers
            }
            (Spot::Escape | Spot::TextEscape, b'Z') => {
                all.push(Read::Who);
                Spot::Ground
            }
            (Spot::Csi, b' '..=b'?') => {
                text.push(byte);
                spot
            }
            (Spot::Csi, _) => {
                all.extend(putty_csi(&text, byte));
                Spot::Ground
            }
            (Spot::Numbers, b'P') => Spot::Palette(0),
            (Spot::Numbers, b'0'..=b'9') => {
                let number = numbers.last_mut().unwrap();
                *number = number
                    .saturating_mul(10)
                    .saturating_add(u32::from(byte - b'0'));
                spot
            }
            (Spot::Numbers, b';') if numbers == [4] => {
                numbers.push(0);
                spot
            }
            (Spot::Numbers, b'L') if numbers == [2] => {
                numbers = vec![1];
                spot
            }
            // The first one counts up to 21, which is the name of the colour.
            (Spot::Palette(0), b'0'..=b'9' | b'A'..=b'L' | b'a'..=b'l') => Spot::Palette(1),
            (Spot::Palette(count @ 1..6), _) if byte.is_ascii_hexdigit() => {
                Spot::Palette(count + 1)
            }
            (Spot::Numbers | Spot::Text, 0xc2) => Spot::Lead,
            (Spot::Numbers, _) if byte != b'R' => Spot::Text,
            (Spot::Text, _) if !b"\r\n".contains(&byte) => {
                text.push(byte);
                spot
            }
            (Spot::Lead, _) => {
                text.extend([0xc2, byte]);
                Spot::Text
            }
            _ => Spot::Ground,
        };
    }
    all
}

/// Not more than one character may stand beside the numbers.
fn putty_csi(body: &[u8], last: u8) -> Option<Read> {
    let (numbers, others): (Vec<u8>, Vec<u8>) = body
        .iter()
        .partition(|byte| byte.is_ascii_digit() || **byte == b';');
    let (mark, between) = match others[..] {
        [] => (0, vec![]),
        [mark @ b'<'..=b'?'] => (mark, vec![]),
        [one @ b' '..=b'/'] => (0, vec![one]),
        _ => return None,
    };
    let numbers = numbers.split(|&byte| byte == b';').map(|digits| {
        digits.iter().fold(0u64, |number, digit| {
            (number * 10 + u64::from(digit - b'0')).min(u32::MAX.into())
        })
    });
    Some(Read::Csi {
        mark,
        between,
        last,
        // Who it is, it says to every number.
        numbers: if last == b'c' && mark != b'?' {
            vec![0]
        } else {
            numbers.collect()
        },
    })
}

/// It reads on through whatever does not belong, and a sequence inside of another one first.
fn urxvt(bytes: &[u8]) -> Vec<Read> {
    let mut text = Vec::new();
    for chunk in bytes.utf8_chunks() {
        text.extend(chunk.valid().chars());
        text.extend(chunk.invalid().iter().map(|&byte| char::from(byte)));
    }
    let (mut all, mut rest) = (Vec::new(), &text[..]);
    while let Some(c) = next(&mut rest) {
        if c == '\x1b' {
            urxvt_escape(&mut rest, &mut all);
        }
    }
    all
}

fn next(rest: &mut &[char]) -> Option<char> {
    let (first, others) = rest.split_first()?;
    *rest = others;
    Some(*first)
}

fn urxvt_escape(rest: &mut &[char], all: &mut Vec<Read>) -> Option<()> {
    match next(rest)? {
        '#' | '(' | ')' | '*' | '+' | '@' => {
            next(rest)?;
        }
        'Z' => all.push(Read::Who),
        'P' => {
            urxvt_text(rest)?;
        }
        '[' => urxvt_csi(rest, all)?,
        ']' => {
            let mut number = 0u32;
            let mut c = next(rest)?;
            while let Some(digit) = c.to_digit(10) {
                number = number.wrapping_mul(10).wrapping_add(digit);
                c = next(rest)?;
            }
            if c == ';' {
                let text = urxvt_text(rest)?;
                all.push(Read::Osc(number.into(), text));
            }
        }
        _ => {}
    }
    Some(())
}

/// A text, or nothing if something else comes before its end.
fn urxvt_text(rest: &mut &[char]) -> Option<String> {
    let mut text = String::new();
    loop {
        match next(rest)? {
            '\x1b' => return (next(rest)? == '\\').then_some(text),
            '\x07' | '\u{9c}' => return Some(text),
            '\x16' => text.push(next(rest)?),
            '\0'..='\x1f' => return None,
            // It has no place for it.
            '\u{80}'..='\u{ff}' => text.push('?'),
            c => text.push(c),
        }
    }
}

fn urxvt_csi(rest: &mut &[char], all: &mut Vec<Read>) -> Option<()> {
    let (mut mark, mut between) = (0, Vec::new());
    let mut numbers = vec![0u32];
    let mut c = next(rest)?;
    if matches!(c, '<'..='?' | '!') {
        mark = c as u8;
        c = next(rest)?;
    }
    while c < '@' {
        match c {
            '\x1b' => urxvt_escape(rest, all)?,
            '0'..='9' => {
                let number = numbers.last_mut()?;
                *number = number.wrapping_mul(10).wrapping_add(c as u32 - 48);
            }
            ';' => numbers.push(0),
            _ => {}
        }
        // Only the last one counts.
        between = (' '..='/')
            .contains(&c)
            .then_some(c as u8)
            .into_iter()
            .collect();
        c = next(rest)?;
    }
    if c <= '~' {
        all.push(Read::Csi {
            mark,
            between,
            last: c as u8,
            numbers: numbers.into_iter().map(u64::from).collect(),
        });
    }
    Some(())
}

fn split(text: &str, belongs: fn(&char) -> bool) -> (&str, &str) {
    let end = text.find(|c| !belongs(&c)).unwrap_or(text.len());
    text.split_at(end)
}

fn read(text: &str, way: &Way) -> Vec<Read> {
    let mut all = Vec::new();
    let mut rest = text.chars().peekable();
    let mut escaped = false;
    while let Some(c) = rest.next() {
        let kind = match c {
            _ if std::mem::take(&mut escaped) => match c {
                '\x1b' => {
                    escaped = true;
                    continue;
                }
                '\x18' | '\x1a' if !way.stays => continue,
                '\0'..='\x1f' | '\x7f' => {
                    // It works, and the sequence goes on.
                    escaped = true;
                    continue;
                }
                ' '..='/' => {
                    while rest.next_if(|c| (' '..='/').contains(c)).is_some() {}
                    rest.next_if(|c| ('0'..='~').contains(c));
                    continue;
                }
                c => c,
            },
            '\x1b' => {
                escaped = true;
                continue;
            }
            '\u{80}'..='\u{9f}' if way.second_set => {
                char::from(u8::try_from(u32::from(c)).unwrap() - 0x40)
            }
            _ => continue,
        };
        match kind {
            'Z' => all.push(Read::Who),
            '[' => all.extend(read_csi(&mut rest, way)),
            ']' | 'P' | '_' | '^' | 'X' => {
                let mut body = String::new();
                let whole = loop {
                    match rest.next() {
                        None | Some('\x18' | '\x1a') => break false,
                        // Anything else behind it begins a new sequence, and this one counts.
                        Some('\x1b') => {
                            escaped = rest.next_if_eq(&'\\').is_none();
                            break !escaped || way.takes_half;
                        }
                        Some('\x07') if kind == ']' => break true,
                        Some('\u{9c}') if way.second_set => break true,
                        Some('\0') if way.zero_ends => {
                            body.push('\0');
                        }
                        Some(c) if (way.unseen)(c) => {}
                        Some(c) => body.push(c),
                    }
                };
                let body = body.split('\0').next().unwrap_or_default();
                match kind {
                    _ if !whole => {}
                    ']' => {
                        if let Some((number, rest)) = (way.number)(body) {
                            let rest = rest.strip_prefix(';').unwrap_or(rest);
                            all.push(Read::Osc(number, rest.to_string()));
                        }
                    }
                    'P' => {
                        let front = match way.marks {
                            true => |c: &char| ('0'..='?').contains(c),
                            false => |c: &char| ('0'..=';').contains(c),
                        };
                        let (numbers, rest) = split(body, front);
                        all.push(Read::Dcs(numbers.to_string(), rest.to_string()));
                    }
                    '_' => all.push(Read::Apc(body.to_string())),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    all
}

fn read_csi(rest: &mut std::iter::Peekable<std::str::Chars<'_>>, way: &Way) -> Option<Read> {
    let (mut mark, mut between) = (0, Vec::new());
    let mut numbers = vec![0u64];
    let (mut below, mut wrong) = (false, false);
    let mut first = true;
    loop {
        // What begins something else is left for it.
        let c = rest
            .next_if(|&c| c != '\x1b' && !(way.second_set && ('\u{80}'..='\u{9f}').contains(&c)))?;
        match c {
            '\x18' | '\x1a' if way.stays => {
                (mark, first, below, wrong) = (0, true, false, false);
                (numbers, between) = (vec![0], Vec::new());
                continue;
            }
            '\x18' | '\x1a' => return None,
            '\0'..='\x1f' | '\x7f' => continue,
            // Against the rules, and so without effect.
            '0'..='?' if !between.is_empty() => wrong = true,
            '<'..='?' if first => mark = c as u8,
            '<'..='?' => wrong = true,
            '0'..='9' if !below => {
                let number = numbers.last_mut()?;
                *number = number
                    .saturating_mul(10)
                    .saturating_add(u64::from(c as u8 - b'0'));
            }
            '0'..='9' => {}
            ';' => {
                numbers.push(0);
                below = false;
            }
            ':' => below = true,
            ' '..='/' => between.push(c as u8),
            'u' if way.goes_on && !first && (mark, &*between) == (0, &[]) => continue,
            '@'..='~' => {
                let read = Read::Csi {
                    mark,
                    between,
                    last: c as u8,
                    numbers,
                };
                return (!wrong).then_some(read);
            }
            _ => return None,
        }
        first = false;
    }
}

/// What any terminal is known to do for this.
fn judge(read: Read) -> Option<Does> {
    let asks = match &read {
        Read::Who => true,
        Read::Csi {
            mark,
            between,
            last,
            numbers,
        } => csi_asks(*mark, between, *last, numbers),
        Read::Dcs(numbers, text) => {
            let some = ["$q", "+q", "+Q", "@kitty-", "p"];
            some.iter().any(|start| text.starts_with(start))
                || (numbers.is_empty() && text.starts_with('$'))
        }
        Read::Apc(text) => match text.strip_prefix('G') {
            Some(text) => {
                let (settings, _) = text.split_once(';').unwrap_or((text, ""));
                let all: Vec<&str> = settings.split(',').collect();
                // Konsole takes a number for the letter that it stands for.
                let asks = ["a=q", "a=r", "a=113", "a=114"];
                // What is wrong hides the next one from Ghostty. Images without a number are
                // answered by Konsole.
                let sound = all.iter().all(|one| one.as_bytes().get(1) == Some(&b'='));
                let quiet = sound && all.last() == Some(&"q=2");
                !quiet
                    || all
                        .iter()
                        .any(|one| asks.iter().any(|a| one.starts_with(a)))
            }
            None => text.starts_with("25a1;"),
        },
        Read::Osc(number, text) => {
            let mut parts = text.split(';');
            let copies = match number {
                52 => match text.split_once(';') {
                    Some((_, "?")) => false,
                    _ => !text.is_empty(),
                },
                50 | 1337 => ["Copy=", "CopyToClipboard", "EndCopy"]
                    .iter()
                    .any(|key| text.starts_with(key)),
                5522 => text.starts_with("type=w"),
                _ => false,
            };
            if copies {
                return Some(Does::Copies(read));
            }
            match number {
                4 | 5 | 10..=19 | 104..=119 => parts.any(|part| part == "?"),
                21 => parts.any(|part| part.ends_with("=?")),
                50 => text.starts_with('?') || text.starts_with("Report"),
                52 => parts.nth(1) == Some("?"),
                60..=62 | 72 | 5113 | 5522 | 5524 | 5525 => true,
                // Before the second `;` it says what is meant, and behind it is what a notice says.
                99 => parts.next().is_some_and(|settings| {
                    let mut settings = settings.split(':');
                    settings.any(|one| {
                        let starts = |start: &&str| one.starts_with(*start);
                        ["p=?", "p=alive", "c=1"].iter().any(starts)
                    })
                }),
                // The commands of mlterm.
                5379..=5383 => true,
                // VTE has the question mark behind a name.
                666 => parts.any(|part| part.ends_with('?')) || text.ends_with('?'),
                1337 => ["Report", "RequestUpload", "Capabilities", "SendConductor"]
                    .iter()
                    .any(|key| text.starts_with(key)),
                2254 => text.contains("a=q"),
                // A title may be just that.
                0..=2 | 7..=9 | 777 => false,
                _ => text.starts_with('?'),
            }
        }
    };
    asks.then_some(Does::Answers(read))
}

fn csi_asks(mark: u8, between: &[u8], last: u8, numbers: &[u64]) -> bool {
    // Numbers become shorter in some terminals.
    let all = || {
        numbers
            .iter()
            .flat_map(|&number| [number, number & 0xffff_ffff])
    };
    let first: Vec<u64> = numbers
        .first()
        .map_or(vec![0], |&n| vec![n, n & 0xffff_ffff]);
    let is = |some: &[u64]| first.iter().any(|number| some.contains(number));
    match (mark, between, last) {
        (0 | b'<' | b'=' | b'>', _, b'c') => is(&[0]),
        (0 | b'?', _, b'n') => is(&[5, 6, 15, 25, 26, 53, 55, 75, 85, 996, 998]),
        (b'>', _, b'n') => is(&[5, 6]),
        (b'?', [], b'u' | b'S' | b'g') | (b'>', [], b'g') => true,
        (b'?', [], b'm') => is(&[4]),
        // `mlterm` looks at no number, and it and Konsole at nothing behind it.
        (b'>', _, b'q') => true,
        // In foot, and with `$` in all.
        (b'?', [], b'p') | (_, b"$", b'p') => true,
        // They have been reset, say VTE and `mlterm`.
        (0, b"+", b'p') => true,
        (0, _, b't') => is(&[11, 13, 14, 15, 16, 18, 19, 20, 21]),
        (0, _, b'x') => is(&[0, 1]),
        (b'?', _, b'c') => is(&[0]),
        // Konsole looks at no mark.
        (_, b"*", b'y') => true,
        (0, b"*", b'z') | (0, b"$", b'w' | b'u') | (0, b"'", b'|' | b'w') => true,
        (0, b"#", b'R' | b'S' | b'|') => true,
        (_, _, b'h') => all().any(|mode| {
            let mode = if mark == b'?' { mode << 5 } else { mode };
            [2033, 2048, 5522].map(|mode| mode << 5).contains(&mode)
        }),
        _ => false,
    }
}

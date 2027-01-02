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
pub const MAKES: [(&str, Reader); 5] = [
    ("kitty", kitty),
    ("xterm", xterm),
    ("xterm.js", xterm_js),
    ("st", st),
    ("urxvt", urxvt),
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
    number: fn(&str) -> Option<(u64, &str)>,
}

fn xterm(bytes: &[u8]) -> Vec<Read> {
    let way = Way {
        unseen: |c| c.is_control() || c == char::REPLACEMENT_CHARACTER,
        second_set: false,
        stays: false,
        zero_ends: true,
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
        // As `atoi` reads the first part.
        number: |text| {
            let (front, _) = text.split_once(';').unwrap_or((text, ""));
            let rest = &text[front.len()..];
            let front = front.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
            let front = front.strip_prefix('+').unwrap_or(front);
            let (digits, _) = split(front, |c| c.is_ascii_digit());
            Some((digits.parse().unwrap_or(0), rest))
        },
    };
    read(&String::from_utf8_lossy(bytes), &way)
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
                            break true;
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
                        let (numbers, rest) = split(body, |c| matches!(c, '0'..=';'));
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
                let has = |one: &str| settings.split(',').any(|other| other.starts_with(one));
                let quiet = settings.split(',').next_back() == Some("q=2");
                has("a=q") || ((has("i=") || has("I=") || has("q=")) && !quiet)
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
                    settings.any(|one| one.starts_with("p=?") || one.starts_with("p=alive"))
                }),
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
        (0 | b'>' | b'=', _, b'c') => is(&[0]),
        (0 | b'?', _, b'n') => is(&[5, 6, 15, 25, 26, 53, 55, 75, 85, 996, 998]),
        (b'>', _, b'n') => is(&[5, 6]),
        (b'?', [], b'u' | b'S' | b'g') | (b'>', [], b'g') => true,
        (b'?', [], b'm') => is(&[4]),
        (b'>', [], b'q') => is(&[0]),
        (b'>', b" ", b'q') => is(&[100, 101]) || numbers.is_empty(),
        (_, b"$", b'p') => true,
        (0, _, b't') => is(&[11, 13, 14, 15, 16, 18, 19, 20, 21]),
        (0, _, b'x') => is(&[0, 1]),
        (b'?', _, b'c') => is(&[0]),
        (0, b"*", b'y' | b'z') | (0, b"$", b'w' | b'u') | (0, b"'", b'|') => true,
        (0, b"#", b'R' | b'S' | b'|') => true,
        (_, _, b'h') => all().any(|mode| {
            let mode = if mark == b'?' { mode << 5 } else { mode };
            [2033, 2048, 5522].map(|mode| mode << 5).contains(&mode)
        }),
        _ => false,
    }
}

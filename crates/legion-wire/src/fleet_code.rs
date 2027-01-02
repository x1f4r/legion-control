//! The fleet code, which a person keeps on paper, and the fleet key that follows from it.
//!
//! Neither is ever stored on a machine. Both are wiped when they are dropped, and neither can be
//! printed by accident: they have no `Debug`, no `Display` and no JSON form.

use zeroize::{Zeroize, Zeroizing};

use crate::peers::{FleetList, ListError, SignedList, sign_list};
use crate::{PeerKey, VERSION};

/// The purpose for which the key is derived from the code.
const KEY: &str = "legion fleet key v1";
/// How many random bytes a code has.
const RANDOM: usize = 17;
/// How many bytes of their hash stand behind them, so that a mistyped code is noticed.
const CHECK: usize = 3;
/// How many letters and digits all of them take: five bits each.
pub(crate) const SYMBOLS: usize = (RANDOM + CHECK) * 8 / 5;
/// How many of them stand together.
const GROUP: usize = 4;
/// Crockford's alphabet: no I, L, O or U, which are easily taken for something else.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// What a letter or digit stands for in a code. Upper and lower case are the same, O is a 0, and I
/// and L are a 1. `None` for anything else.
pub(crate) const fn symbol(byte: u8) -> Option<u8> {
    let byte = match byte.to_ascii_uppercase() {
        b'O' => b'0',
        b'I' | b'L' => b'1',
        other => other,
    };
    let mut value = 0;
    while value < ALPHABET.len() {
        if ALPHABET[value] == byte {
            return Some(value as u8);
        }
        value += 1;
    }
    None
}

/// What may stand between two letters of a code, and is ignored.
pub(crate) const fn gap(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == b'-'
}

/// Whether the last bytes are the check of the ones before. 1 in 16 million wrong codes passes.
pub(crate) fn check_ok(bytes: &[u8; RANDOM + CHECK]) -> bool {
    let (random, check) = bytes.split_at(RANDOM);
    blake3::hash(random).as_bytes()[..CHECK] == *check
}

/// What the search for a code has to know of a byte is one of these, or zero if it may stand
/// between two symbols. This one may stand in a code, and has its value in the lowest five bits.
const SYMBOL: u8 = 0x20;
/// Belongs to a word, and to no code.
const LETTER: u8 = 0x40;
/// Ends whatever stood before it.
const OTHER: u8 = 0x80;

static KINDS: [u8; 256] = {
    let mut kinds = [OTHER; 256];
    let mut at = 0;
    while at < kinds.len() {
        let byte = at as u8;
        if let Some(value) = symbol(byte) {
            kinds[at] = SYMBOL | value;
        } else if gap(byte) {
            kinds[at] = 0;
        } else if byte == b'_' || byte.is_ascii_alphanumeric() {
            kinds[at] = LETTER;
        }
        at += 1;
    }
    kinds
};

/// Whether a whole code stands in these bytes, and neither begins nor ends within a word. So the
/// digits of a hash are none. In JSON, `\n`, `\r` and `\t` count as the white space they stand for.
///
/// Every frame is looked through before it is packed, and a hash for whatever could be a code would
/// take many times as long as packing it. So only what looks like one is hashed: its letters and
/// digits all together, each alone or in groups of two, four or eight, with a line break anywhere,
/// and [`mixed`] as those of a code are. One in groups of three is read by [`FleetCode::parse`] and
/// not seen here.
pub(crate) fn stands_in(bytes: &[u8]) -> bool {
    !only_numbers(bytes) && any_candidate(bytes, check_ok)
}

/// Whether there is no letter behind F, without which no code is [`mixed`]. Long tables and dumps
/// are known by this at once.
fn only_numbers(bytes: &[u8]) -> bool {
    // A whole block at a time, which the compiler turns into a few instructions.
    bytes.chunks(64).all(|block| {
        let letter = |byte: &u8| (byte | 0x20).wrapping_sub(b'g') <= b'z' - b'g';
        !block.iter().fold(false, |any, byte| any | letter(byte))
    })
}

/// Whether `is_code` says yes to any 32 symbols that stand as a code may stand.
fn any_candidate(bytes: &[u8], is_code: impl Fn(&[u8; RANDOM + CHECK]) -> bool) -> bool {
    // The last 32 symbols, in a ring, and one bit for each of them: whether a word begins with it.
    let mut last = Zeroizing::new([0_u8; SYMBOLS]);
    let (mut count, mut begins, mut in_word) = (0_usize, 0_u32, 0);
    let mut at = 0;
    while let Some(byte) = bytes.get(at) {
        at += 1;
        let kind = KINDS[usize::from(*byte)];
        if kind < LETTER {
            // Without a branch, since nobody can guess where the words of a text end.
            let symbol = u32::from(kind >> 5);
            last[count % SYMBOLS] = kind & 31;
            count = count.wrapping_add(symbol as usize);
            begins = begins << symbol | (symbol & !in_word);
            in_word = symbol;
            if begins >> 31 & symbol == 1
                && in_groups(begins)
                && bytes
                    .get(at)
                    .is_none_or(|next| KINDS[usize::from(*next)] & (SYMBOL | LETTER) == 0)
                && mixed(&last)
                && is_code(&packed(&last, count))
            {
                return true;
            }
        } else if kind == LETTER {
            (begins, in_word) = (0, 1);
        } else {
            in_word = 0;
            if *byte == b'\\' && matches!(bytes.get(at), Some(b'n' | b'r' | b't')) {
                at += 1;
            } else {
                begins = 0;
            }
        }
    }
    false
}

/// Whether 32 symbols, among which words begin at these, stand as somebody would write a code.
fn in_groups(begins: u32) -> bool {
    // The first one is the highest bit. So these are the ones with an odd number in front.
    let odd = begins & 0x5555_5555;
    begins == u32::MAX || odd & odd.wrapping_sub(1) == 0
}

/// Whether each of the five bits is set in some of these symbols and not in others, as in all but
/// one in 400 million codes. In numbers, hex digits and columns of a few letters one of them is
/// not.
fn mixed(symbols: &[u8; SYMBOLS]) -> bool {
    let (any, all) = symbols
        .iter()
        .fold((0, 31), |(any, all), symbol| (any | symbol, all & symbol));
    any == 31 && all == 0
}

/// The bytes for which the symbols of a ring stand, five bits each, the highest first. `first` is
/// the place of the first one.
fn packed(ring: &[u8; SYMBOLS], first: usize) -> Zeroizing<[u8; RANDOM + CHECK]> {
    let mut bytes = Zeroizing::new([0; RANDOM + CHECK]);
    // Eight symbols fill five bytes.
    for (group, bytes) in bytes.as_chunks_mut::<5>().0.iter_mut().enumerate() {
        let bits = (0..8).fold(0_u64, |bits, index| {
            bits << 5 | u64::from(ring[first.wrapping_add(group * 8 + index) % SYMBOLS])
        });
        bytes.copy_from_slice(&bits.to_be_bytes()[3..]);
    }
    bytes
}

/// The secret of a fleet: whoever has it decides who is in.
pub struct FleetCode(Zeroizing<[u8; RANDOM]>);

impl FleetCode {
    /// A new code from the system's randomness.
    pub fn new() -> Result<FleetCode, getrandom::Error> {
        let mut random = Zeroizing::new([0; RANDOM]);
        getrandom::fill(random.as_mut_slice())?;
        Ok(FleetCode(random))
    }

    /// Reads a typed code. Case, spaces and hyphens do not matter. `None` if something in it is
    /// wrong, which the check bytes tell.
    pub fn parse(text: &str) -> Option<FleetCode> {
        let mut symbols = Zeroizing::new([0_u8; SYMBOLS]);
        let mut count = 0;
        for byte in text.bytes().filter(|byte| !gap(*byte)) {
            *symbols.get_mut(count)? = symbol(byte)?;
            count += 1;
        }
        let bytes = packed(&symbols, 0);
        if count != SYMBOLS || !check_ok(&bytes) {
            return None;
        }
        let mut random = Zeroizing::new([0; RANDOM]);
        random.copy_from_slice(&bytes[..RANDOM]);
        Some(FleetCode(random))
    }

    /// The code as it is written down: eight groups of four.
    pub fn show(&self) -> Zeroizing<String> {
        let mut bytes = Zeroizing::new([0_u8; RANDOM + CHECK]);
        bytes[..RANDOM].copy_from_slice(self.0.as_slice());
        bytes[RANDOM..].copy_from_slice(&blake3::hash(self.0.as_slice()).as_bytes()[..CHECK]);
        // With all its room from the start, so that no copy is left behind when it grows.
        let mut text = Zeroizing::new(String::with_capacity(SYMBOLS + SYMBOLS / GROUP));
        for index in 0..SYMBOLS {
            if index > 0 && index % GROUP == 0 {
                text.push('-');
            }
            let (at, offset) = (index * 5 / 8, index * 5 % 8);
            let low = bytes.get(at + 1).copied().unwrap_or_default();
            let bits = u16::from_be_bytes([bytes[at], low]) >> (11 - offset);
            text.push(char::from(ALPHABET[usize::from(bits & 31)]));
        }
        text
    }

    /// The key that signs the list. It is worked out each time and never kept.
    pub fn key(&self) -> FleetKey {
        let mut hasher = blake3::Hasher::new_derive_key(KEY);
        hasher.update(self.0.as_slice());
        let mut key = Zeroizing::new([0; 32]);
        hasher.finalize_xof().fill(key.as_mut_slice());
        hasher.zeroize();
        FleetKey(key)
    }
}

/// The secret half of the fleet key.
pub struct FleetKey(Zeroizing<[u8; 32]>);

impl FleetKey {
    /// The public half, which every machine of the fleet has pinned.
    pub fn public(&self) -> PeerKey {
        PeerKey::from_seed(&self.0)
    }

    /// Signs a list, and the text for the relays that belongs to it. Refuses one that is not of this
    /// fleet, that was made by a newer version or that [`FleetList::check`] refuses.
    ///
    /// `owner` says whether a principal has the owner role. Only beside such a machine the relays
    /// learn its guest door, and only with one they take the keys of guests.
    pub fn sign(
        &self,
        list: &FleetList,
        owner: &dyn Fn(&str) -> bool,
    ) -> Result<SignedList, ListError> {
        if list.v > VERSION {
            return Err(ListError::Newer);
        }
        if list.fleet != self.public() {
            return Err(ListError::OtherFleet);
        }
        list.check()?;
        sign_list(&self.0, list, owner)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::secret::contains_secret;

    /// Worked out by another program, as its key is.
    const SHOWN: &str = "1110-03RY-5MY4-PPK9-F23S-D9DM-RF93-Z7XZ";

    /// Every way in which a person or a program writes it.
    fn forms() -> Vec<String> {
        let plain = SHOWN.replace('-', "");
        vec![
            SHOWN.to_owned(),
            SHOWN.to_lowercase(),
            SHOWN.replace('-', " "),
            SHOWN.replace('-', " - "),
            plain.clone(),
            plain.to_lowercase(),
            SHOWN.replace('0', "O").replace('1', "I"),
            SHOWN.replace('0', "o").replace('1', "l"),
            plain.replacen('1', "L", 1).replacen('1', "i", 1),
            format!("{}\r\n{}", &SHOWN[..20], &SHOWN[20..]),
            in_groups_of(1, &plain),
            in_groups_of(2, &plain),
            in_groups_of(8, &plain),
        ]
    }

    fn in_groups_of(size: usize, plain: &str) -> String {
        let groups = plain.as_bytes().chunks(size);
        groups
            .map(|group| std::str::from_utf8(group).unwrap())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn a_code_is_read_however_it_is_typed() {
        for form in forms() {
            let code = FleetCode::parse(&form).unwrap_or_else(|| panic!("{form:?}"));
            assert_eq!(code.show().as_str(), SHOWN);
        }
        assert_eq!(
            FleetCode::parse(SHOWN).unwrap().key().public().to_string(),
            "7e6805e979d59c3a10372c57789c910f40a8a12e1b717cbca8f3f7e276299901"
        );
        let (one, two) = (FleetCode::new().unwrap(), FleetCode::new().unwrap());
        assert_ne!(one.show().as_str(), two.show().as_str());
        for code in [one, two] {
            let shown = code.show();
            assert_eq!(shown.len(), 39);
            assert_eq!(FleetCode::parse(&shown).unwrap().show(), shown);
        }
    }

    #[test]
    fn one_wrong_letter_and_two_swapped_ones_are_noticed() {
        let plain = SHOWN.replace('-', "").into_bytes();
        let parse = |bytes: &[u8]| FleetCode::parse(std::str::from_utf8(bytes).unwrap());
        for at in 0..plain.len() {
            for other in ALPHABET {
                let mut typed = plain.clone();
                typed[at] = *other;
                assert_eq!(parse(&typed).is_some(), *other == plain[at], "{at}");
            }
            let mut missing = plain.clone();
            missing.remove(at);
            assert!(parse(&missing).is_none());
            let mut twice = plain.clone();
            twice.insert(at, plain[at]);
            assert!(parse(&twice).is_none());
        }
        for at in 1..plain.len() {
            let mut swapped = plain.clone();
            swapped.swap(at - 1, at);
            assert_eq!(parse(&swapped).is_some(), swapped == plain, "{at}");
        }
        for wrong in [
            "",
            "-",
            &SHOWN.replacen('1', "U", 1),
            &SHOWN.replacen('1', "!", 1),
            &SHOWN.replacen('1', "\u{661}", 1),
            &format!("{SHOWN}-{SHOWN}"),
            &"0".repeat(100_000),
        ] {
            assert!(FleetCode::parse(wrong).is_none());
        }
    }

    #[test]
    fn a_text_with_the_code_in_it_holds_a_secret() {
        for form in forms() {
            for text in [
                form.clone(),
                format!("the code is {form}, keep it"),
                format!("{{\"code\":\"{}\"}}", form.escape_debug()),
                format!("{{\"text\":\"one\\n{}\\ntwo\"}}", form.escape_debug()),
                format!("code={form}."),
                // Words before and behind it, which could belong to it as far as anybody can tell.
                format!("add it now {form} to the list"),
                format!("7777 7777 {form} 7777"),
            ] {
                assert!(contains_secret(text.as_bytes()), "{text:?}");
            }
        }
    }

    #[test]
    fn a_code_is_seen_wherever_a_line_ends_in_it() {
        for form in [SHOWN.to_owned(), SHOWN.replace('-', "")] {
            for at in 1..form.len() {
                for end in ["\n", "\r\n    ", "\\n", "\\r\\n"] {
                    let text = format!("{}{end}{}", &form[..at], &form[at..]);
                    assert!(contains_secret(text.as_bytes()), "{text:?}");
                }
            }
        }
    }

    #[test]
    fn every_code_is_seen_and_not_this_one_alone() {
        let mut random = [0; 32];
        for _ in 0..5_000 {
            random = *blake3::hash(&random).as_bytes();
            let mut bytes = Zeroizing::new([0; RANDOM]);
            bytes.copy_from_slice(&random[..RANDOM]);
            let shown = FleetCode(bytes).show();
            let plain = shown.replace('-', "");
            let size = 1 << (random[31] % 4);
            for form in [shown.to_string(), in_groups_of(size, &plain), plain] {
                // Whatever stands in front may fill any part of what the search remembers.
                let before = &"to be or not 12 34 5678 x9 "[usize::from(random[30] % 27)..];
                let text = format!("{before} {form} and more");
                assert!(contains_secret(text.as_bytes()), "{text:?}");
            }
        }
    }

    #[test]
    fn long_data_costs_almost_no_hashes() {
        // One hash takes as long as packing dozens of bytes, so one for each word would make a
        // table many times as slow to send.
        let hashes = |text: &str| {
            let hashes = Cell::new(0);
            let count = |_: &[u8; RANDOM + CHECK]| {
                hashes.set(hashes.get() + 1);
                false
            };
            assert!(!any_candidate(text.as_bytes(), count));
            hashes.get()
        };
        // The same numbers each time, so that the counts are the same too.
        let mut numbers = blake3::Hasher::new().finalize_xof();
        let mut number = || {
            let mut bytes = [0; 4];
            numbers.fill(&mut bytes);
            u32::from_le_bytes(bytes)
        };
        let mut text = |piece: &mut dyn FnMut(u32) -> String| {
            let mut text = String::new();
            while text.len() < 100_000 {
                text.push_str(&piece(number()));
            }
            text
        };
        for numeric in [
            text(&mut |number| format!("{} ", number % 100_000)),
            text(&mut |number| format!("{} ", 1000 + number % 9000)),
            text(&mut |number| format!("{}\t", number % 2)),
            text(&mut |number| format!("{:02x} ", number % 256)),
            text(&mut |number| format!("{:04x} ", number % 65_536)),
            text(&mut |number| format!("{number:08X}-")),
        ] {
            assert_eq!(hashes(&numeric), 0, "{}", &numeric[..40]);
            assert!(only_numbers(numeric.as_bytes()));
        }
        // With letters among them, and columns of few letters.
        for other in [
            text(&mut |number| format!("row {} {} {}\n", number % 97, number % 7919, number >> 9)),
            text(&mut |number| format!("{:04x} {:02x} xyz\n", number % 65_536, number % 256)),
            text(&mut |number| if number % 2 == 0 { "Y\t" } else { "N\t" }.to_owned()),
            text(&mut |number| format!("{} ", ["ACGT", "TTAG", "CCGA"][number as usize % 3])),
        ] {
            assert!(hashes(&other) < 20, "{}: {}", &other[..40], hashes(&other));
        }
        let words = [
            "a", "to", "in", "the", "and", "disk", "moved", "twelve", "machine", "restarts",
        ];
        let prose = text(&mut |number| format!("{} ", words[number as usize % words.len()]));
        assert!(hashes(&prose) < 500, "{}", hashes(&prose));
    }

    #[test]
    fn a_text_that_could_hold_a_code_is_looked_through() {
        for byte in 0..=u8::MAX {
            if symbol(byte).is_some_and(|value| value > 15) {
                for at in [0, 1, 63, 64, 127, 128, 199] {
                    let mut text = [b'7'; 200];
                    text[at] = byte;
                    assert!(!only_numbers(&text), "{byte} at {at}");
                }
            }
        }
        assert!(only_numbers(b"") && only_numbers(b"2001:db8::7 a0-FF, [1, 2]\n"));
    }

    #[test]
    fn what_only_looks_like_a_code_is_no_secret() {
        let hash = blake3::hash(b"a list").to_hex().to_string();
        let plain = SHOWN.replace('-', "");
        for text in [
            hash.clone(),
            hash.to_uppercase(),
            hash[..32].to_owned(),
            format!("sha256:{hash} ok"),
            // Within a longer word, such as base64, and with something that no code has in it.
            format!("x{plain}"),
            format!("{plain}0"),
            format!("{plain}_"),
            format!("{}.{}", &plain[..16], &plain[16..]),
            plain[1..].to_owned(),
            SHOWN.replacen('1', "2", 1),
            "a-b ".repeat(1000),
        ] {
            assert!(!contains_secret(text.as_bytes()), "{text:?}");
        }
    }

    #[test]
    fn the_digits_of_hashes_are_never_taken_for_a_code() {
        // One in sixteen million would be, if their length did not rule them out.
        let mut text = [0; 32];
        for _ in 0..50_000 {
            text = *blake3::hash(&text).as_bytes();
            let digits = crate::hex::encode(&text);
            assert!(!contains_secret(digits.as_bytes()), "{digits}");
        }
    }
}

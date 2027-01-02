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

/// What a byte is to the search for a code.
const fn class(byte: u8) -> Class {
    match symbol(byte) {
        Some(value) => Class::Symbol(value),
        None if gap(byte) => Class::Gap,
        None if byte == b'_' || byte.is_ascii_alphanumeric() => Class::Letter,
        None => Class::Other,
    }
}

#[derive(Clone, Copy)]
enum Class {
    /// May stand in a code, for this value.
    Symbol(u8),
    /// May stand between two symbols of one.
    Gap,
    /// Belongs to a word, and to no code.
    Letter,
    /// Ends whatever stood before it.
    Other,
}

static CLASSES: [Class; 256] = {
    let mut classes = [Class::Other; 256];
    let mut byte = 0;
    while byte < classes.len() {
        classes[byte] = class(byte as u8);
        byte += 1;
    }
    classes
};

/// Whether a whole code stands in these bytes, in any form that [`FleetCode::parse`] reads, and
/// neither begins nor ends within a word. So the digits of a hash are none. In JSON, `\n`, `\r` and
/// `\t` count as the white space they stand for.
pub(crate) fn stands_in(bytes: &[u8]) -> bool {
    // The last 32 symbols, five bits each, and for each of them whether a word begins with it.
    let (mut high, mut low, mut begins) = (0_u32, 0_u128, 0_u32);
    let mut in_word = false;
    let mut at = 0;
    while let Some(byte) = bytes.get(at) {
        at += 1;
        match CLASSES[usize::from(*byte)] {
            Class::Symbol(value) => {
                high = high << 5 | (low >> 123) as u32;
                low = low << 5 | u128::from(value);
                begins = begins << 1 | u32::from(!in_word);
                in_word = true;
                let ends = || {
                    bytes.get(at).is_none_or(|next| {
                        !matches!(
                            CLASSES[usize::from(*next)],
                            Class::Symbol(_) | Class::Letter
                        )
                    })
                };
                if begins >> 31 == 1 && ends() {
                    let mut whole = Zeroizing::new([0; RANDOM + CHECK]);
                    whole[..4].copy_from_slice(&high.to_be_bytes());
                    whole[4..].copy_from_slice(&low.to_be_bytes());
                    if check_ok(&whole) {
                        return true;
                    }
                }
            }
            Class::Gap => in_word = false,
            Class::Letter => (begins, in_word) = (0, true),
            Class::Other => {
                let white = *byte == b'\\'
                    && bytes
                        .get(at)
                        .is_some_and(|next| matches!(next, b'n' | b'r' | b't'));
                if white {
                    at += 1;
                } else {
                    begins = 0;
                }
                in_word = false;
            }
        }
    }
    false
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
        let mut bytes = Zeroizing::new([0_u8; RANDOM + CHECK]);
        let mut count = 0;
        for byte in text.bytes().filter(|byte| !gap(*byte)) {
            let value = symbol(byte)?;
            if count == SYMBOLS {
                return None;
            }
            // Five bits, the highest first. They fall into one byte or into two.
            let (at, offset) = (count * 5 / 8, count * 5 % 8);
            let bits = u16::from(value) << (11 - offset);
            let [high, low] = bits.to_be_bytes();
            bytes[at] |= high;
            if low != 0 {
                bytes[at + 1] |= low;
            }
            count += 1;
        }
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
            plain.chars().map(|letter| format!("{letter} ")).collect(),
        ]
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

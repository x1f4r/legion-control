//! Names of keys, as an agent writes them, and what a terminal sends for them.

use legion_proto::{ErrorBody, ErrorCode};

/// What a program gets for the keys that are neither a character nor one of the few below.
#[derive(Clone, Copy)]
enum Form {
    /// `ESC [ A`, and `ESC O A` if the program has asked for it.
    Cursor(u8),
    /// `ESC O P`.
    Function(u8),
    /// `ESC [ 15 ~`.
    Numbered(u8),
}

const NAMED: [(&str, Form); 25] = [
    ("up", Form::Cursor(b'A')),
    ("down", Form::Cursor(b'B')),
    ("right", Form::Cursor(b'C')),
    ("left", Form::Cursor(b'D')),
    ("end", Form::Cursor(b'F')),
    ("home", Form::Cursor(b'H')),
    ("insert", Form::Numbered(2)),
    ("delete", Form::Numbered(3)),
    ("del", Form::Numbered(3)),
    ("pageup", Form::Numbered(5)),
    ("pgup", Form::Numbered(5)),
    ("pagedown", Form::Numbered(6)),
    ("pgdn", Form::Numbered(6)),
    ("f1", Form::Function(b'P')),
    ("f2", Form::Function(b'Q')),
    ("f3", Form::Function(b'R')),
    ("f4", Form::Function(b'S')),
    ("f5", Form::Numbered(15)),
    ("f6", Form::Numbered(17)),
    ("f7", Form::Numbered(18)),
    ("f8", Form::Numbered(19)),
    ("f9", Form::Numbered(20)),
    ("f10", Form::Numbered(21)),
    ("f11", Form::Numbered(23)),
    ("f12", Form::Numbered(24)),
];

/// Names of the keys that are held down with another one.
const HELD: [(&str, Held); 8] = [
    ("ctrl", Held::CTRL),
    ("control", Held::CTRL),
    ("c", Held::CTRL),
    ("alt", Held::ALT),
    ("meta", Held::ALT),
    ("m", Held::ALT),
    ("shift", Held::SHIFT),
    ("s", Held::SHIFT),
];

/// Which of them are held down, by the numbers that terminals give them.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Held(u8);

impl Held {
    const SHIFT: Held = Held(1);
    const ALT: Held = Held(2);
    const CTRL: Held = Held(4);

    fn has(self, other: Held) -> bool {
        self.0 & other.0 != 0
    }
}

/// The bytes for these keys: `enter`, `up`, `ctrl-c`, `alt-x`, `f5`, or a single character. Also
/// `tab`, `esc`, `backspace`, `space`, `insert`, `delete`, `home`, `end`, `pageup`, `pagedown`, and
/// `shift-` in front of the keys that are not characters. Only for characters it matters whether
/// letters are large or small.
pub fn encode(names: &[String]) -> Result<Vec<u8>, ErrorBody> {
    encode_for(names, false)
}

/// The same for a program that may have asked for other bytes for the keys of the cursor:
/// `application` is [`crate::screen::Screen::mode`] 1. Programs with a full screen, such as `less`,
/// often know no others while they run.
pub fn encode_for(names: &[String], application: bool) -> Result<Vec<u8>, ErrorBody> {
    let mut out = Vec::new();
    for name in names {
        key(name, application, &mut out)?;
    }
    Ok(out)
}

fn key(name: &str, application: bool, out: &mut Vec<u8>) -> Result<(), ErrorBody> {
    let (held, key) = split(name);
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return character(name, c, held, out);
    }
    let key = key.to_ascii_lowercase();
    let simple = match &key[..] {
        "enter" | "return" => Some(b'\r'),
        "tab" => Some(b'\t'),
        "esc" | "escape" => Some(0x1b),
        "backspace" => Some(0x7f),
        "space" => return character(name, ' ', held, out),
        _ => None,
    };
    if let Some(byte) = simple {
        if held.has(Held::ALT) {
            out.push(0x1b);
        }
        match (Held(held.0 & !Held::ALT.0), byte) {
            (Held(0), _) => out.push(byte),
            (Held::SHIFT, b'\t') => out.extend_from_slice(b"\x1b[Z"),
            (Held::CTRL, 0x7f) => out.push(0x08),
            _ => return Err(no_bytes(name, "Use the key without `ctrl-` and `shift-`.")),
        }
        return Ok(());
    }
    let Some((_, form)) = NAMED.iter().find(|(other, _)| *other == key) else {
        return Err(unknown(name));
    };
    let held = held.0 + 1;
    let text = match *form {
        Form::Cursor(last) if held == 1 && application => format!("\x1bO{}", char::from(last)),
        Form::Cursor(last) if held == 1 => format!("\x1b[{}", char::from(last)),
        Form::Function(last) if held == 1 => format!("\x1bO{}", char::from(last)),
        Form::Cursor(last) | Form::Function(last) => format!("\x1b[1;{held}{}", char::from(last)),
        Form::Numbered(number) if held == 1 => format!("\x1b[{number}~"),
        Form::Numbered(number) => format!("\x1b[{number};{held}~"),
    };
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

/// Takes `ctrl-` and the like from the front, also as `C-` or `ctrl+`.
fn split(name: &str) -> (Held, &str) {
    let (mut held, mut rest) = (Held::default(), name);
    while let Some(at) = rest.find(['-', '+'])
        // What is left has to be a key, so `-` alone is one.
        && at + 1 < rest.len()
        && let Some((_, more)) = HELD
            .iter()
            .find(|(other, _)| other.eq_ignore_ascii_case(&rest[..at]))
    {
        held.0 |= more.0;
        rest = &rest[at + 1..];
    }
    (held, rest)
}

fn character(name: &str, c: char, held: Held, out: &mut Vec<u8>) -> Result<(), ErrorBody> {
    if held.has(Held::ALT) {
        out.push(0x1b);
    }
    if held.has(Held::CTRL) {
        // As the keyboards had it that the first terminals came with.
        out.push(match c {
            'a'..='z' | 'A'..='Z' | '[' | '\\' | ']' | '^' | '_' => c as u8 & 0x1f,
            ' ' | '@' | '2' => 0,
            '3' => 0x1b,
            '4' => 0x1c,
            '5' => 0x1d,
            '6' => 0x1e,
            '7' | '/' | '-' => 0x1f,
            '8' | '?' => 0x7f,
            _ => return Err(no_bytes(name, "Use `ctrl-` with a letter from a to z.")),
        });
        return Ok(());
    }
    if held.has(Held::SHIFT) {
        let upper = c.to_uppercase();
        // What is above a digit or a sign depends on the keyboard.
        if c.is_lowercase() {
            out.extend_from_slice(upper.to_string().as_bytes());
            return Ok(());
        }
        if !c.is_uppercase() && c != ' ' {
            return Err(no_bytes(name, "Give the character that the keys bring."));
        }
    }
    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    Ok(())
}

fn shown(name: &str) -> String {
    legion_wire::clean(name).chars().take(40).collect()
}

fn no_bytes(name: &str, hint: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!("A terminal has no bytes for the keys `{}`.", shown(name)),
    )
    .with_hint(hint)
}

fn unknown(name: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!("There is no key `{}`.", shown(name)),
    )
    .with_hint(
        "Give each key by itself: a character, `enter`, `tab`, `esc`, `backspace`, `space`, `up`, \
         `down`, `left`, `right`, `home`, `end`, `pageup`, `pagedown`, `insert`, `delete`, or `f1` \
         to `f12`, with `ctrl-`, `alt-` or `shift-` in front.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(name: &str) -> Result<String, ErrorBody> {
        encode(&[name.to_string()]).map(|bytes| String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn every_name_gives_what_a_terminal_sends() {
        for (name, wanted) in [
            ("a", "a"),
            ("A", "A"),
            ("é", "é"),
            ("-", "-"),
            ("+", "+"),
            (" ", " "),
            ("space", " "),
            ("enter", "\r"),
            ("Enter", "\r"),
            ("return", "\r"),
            ("tab", "\t"),
            ("esc", "\x1b"),
            ("Escape", "\x1b"),
            ("backspace", "\x7f"),
            ("ctrl-c", "\x03"),
            ("Ctrl+C", "\x03"),
            ("C-c", "\x03"),
            ("control-z", "\x1a"),
            ("ctrl-space", "\0"),
            ("ctrl-@", "\0"),
            ("ctrl-[", "\x1b"),
            ("ctrl-\\", "\x1c"),
            ("ctrl--", "\x1f"),
            ("ctrl-?", "\x7f"),
            ("alt-x", "\x1bx"),
            ("alt-X", "\x1bX"),
            ("M-x", "\x1bx"),
            ("meta--", "\x1b-"),
            ("alt-enter", "\x1b\r"),
            ("ctrl-alt-a", "\x1b\x01"),
            ("shift-a", "A"),
            ("shift-tab", "\x1b[Z"),
            ("ctrl-backspace", "\x08"),
            ("alt-backspace", "\x1b\x7f"),
            ("up", "\x1b[A"),
            ("Down", "\x1b[B"),
            ("RIGHT", "\x1b[C"),
            ("left", "\x1b[D"),
            ("home", "\x1b[H"),
            ("end", "\x1b[F"),
            ("ctrl-right", "\x1b[1;5C"),
            ("shift-up", "\x1b[1;2A"),
            ("ctrl-alt-shift-up", "\x1b[1;8A"),
            ("insert", "\x1b[2~"),
            ("delete", "\x1b[3~"),
            ("pageup", "\x1b[5~"),
            ("pagedown", "\x1b[6~"),
            ("ctrl-delete", "\x1b[3;5~"),
            ("f1", "\x1bOP"),
            ("F4", "\x1bOS"),
            ("shift-f1", "\x1b[1;2P"),
            ("f5", "\x1b[15~"),
            ("f6", "\x1b[17~"),
            ("f10", "\x1b[21~"),
            ("f11", "\x1b[23~"),
            ("f12", "\x1b[24~"),
            ("alt-f12", "\x1b[24;3~"),
        ] {
            assert_eq!(bytes(name).as_deref(), Ok(wanted), "{name}");
        }
    }

    #[test]
    fn keys_follow_each_other() {
        let names = ["up", "up", "enter", "ctrl-c"].map(str::to_string);
        assert_eq!(encode(&names), Ok(b"\x1b[A\x1b[A\r\x03".to_vec()));
        assert_eq!(encode(&[]), Ok(Vec::new()));
    }

    #[test]
    fn a_program_may_ask_for_other_keys_of_the_cursor() {
        let names = ["up", "end", "ctrl-up", "f5", "a"].map(str::to_string);
        assert_eq!(
            encode_for(&names, true),
            Ok(b"\x1bOA\x1bOF\x1b[1;5A\x1b[15~a".to_vec())
        );
    }

    #[test]
    fn what_is_no_key_is_named_in_the_error() {
        for name in [
            "",
            "entr",
            "f13",
            "ctrl-",
            "ctrl-entr",
            "hello",
            "super-a",
            "x-a",
        ] {
            let error = bytes(name).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgs);
            assert!(error.message.contains(name), "{}", error.message);
            assert!(error.hint.unwrap().contains("`pageup`"));
        }
        for name in ["ctrl-é", "ctrl-1", "shift-1", "shift-enter", "ctrl-tab"] {
            let error = bytes(name).unwrap_err();
            assert!(error.message.contains("no bytes"), "{}", error.message);
            assert!(error.hint.is_some());
        }
        let error = bytes(&format!("\x1b[31m{}", "x".repeat(1000))).unwrap_err();
        assert!(error.message.len() < 100 && !error.message.contains('\x1b'));
        // Nothing is typed by halves.
        assert!(encode(&["a".to_string(), "entr".to_string()]).is_err());
    }
}

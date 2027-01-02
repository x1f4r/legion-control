//! One line that a person copies from one machine to another: a prefix and JSON in base64url.

use std::io::{BufRead, Read};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use legion_proto::{ErrorBody, ErrorCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use zeroize::{Zeroize, Zeroizing};

/// Far more than a line with four relays needs.
const LONGEST: usize = 16 * 1024;
/// The most that is read to find a line, with all the white space that a mail program put in.
const MOST_READ: usize = 4 * LONGEST;

/// How the lines begin: for a phone, a machine and a guest.
const PREFIXES: &[&str] = &["legion-invite-1.", "legion-join-1.", "legion-guest-1."];

pub(crate) fn write<T: Serialize>(prefix: &str, value: &T) -> String {
    // Plain structs of texts and numbers always have a JSON form.
    let json = Zeroizing::new(serde_json::to_vec(value).unwrap_or_default());
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(&*json))
}

/// What the line holds. Whitespace in it is left out, since a terminal or a mail program may have
/// broken it in two.
pub(crate) fn read<T: DeserializeOwned>(prefix: &str, text: &str) -> Option<T> {
    if text.len() > LONGEST {
        return None;
    }
    let text: Zeroizing<String> = Zeroizing::new(text.split_whitespace().collect());
    let json = Zeroizing::new(URL_SAFE_NO_PAD.decode(text.strip_prefix(prefix)?).ok()?);
    serde_json::from_slice(&json).ok()
}

/// Reads the line of an invitation from `input`, also one that a mail program has broken into
/// several. It stops as soon as the line is whole, so nobody has to say that it is; an empty line or
/// the end of the input ends it too. The line comes back without white space.
pub fn read_from(mut input: impl BufRead) -> Result<Zeroizing<String>, ErrorBody> {
    // With all their room from the start, so that no copy is left behind when they grow.
    let mut text = Zeroizing::new(String::with_capacity(LONGEST));
    let mut part = Zeroizing::new(Vec::with_capacity(LONGEST));
    let mut left = MOST_READ;
    loop {
        // Only what was filled, not all the room each time.
        part.as_mut_slice().zeroize();
        part.clear();
        let count = input
            .by_ref()
            .take(left.min(LONGEST) as u64)
            .read_until(b'\n', &mut part)
            .map_err(|error| refused(format!("The line could not be read: {error}.")))?;
        left -= count;
        let before = text.len();
        // What is no ASCII letter is in no line of ours, so it is found below.
        for byte in part.iter().filter(|byte| !byte.is_ascii_whitespace()) {
            if text.len() + 2 > LONGEST {
                return Err(refused("This is longer than any invitation."));
            }
            text.push(char::from(*byte));
        }
        if !PREFIXES
            .iter()
            .any(|prefix| text.starts_with(prefix) || prefix.starts_with(text.as_str()))
        {
            return Err(refused("This is no line of an invitation."));
        }
        if is_whole(&text) {
            return Ok(text);
        }
        let blank = text.len() == before;
        // White space in front of it is not its end.
        if count == 0 || left == 0 || (blank && before > 0) {
            return Err(refused("The line is not complete."));
        }
    }
}

fn refused(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new(ErrorCode::InvalidArgs, message)
        .with_hint("Copy the whole line, from `legion-` to its last letter, and paste it again.")
}

/// Whether nothing of the line is missing. What it holds is one JSON object, and no part of one is
/// one itself.
fn is_whole(text: &str) -> bool {
    PREFIXES
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .and_then(|rest| URL_SAFE_NO_PAD.decode(rest).ok().map(Zeroizing::new))
        .is_some_and(|json| serde_json::from_slice::<Map<String, Value>>(&json).is_ok())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::PeerKey;
    use crate::codes::JoinCode;

    fn line() -> String {
        JoinCode::new(
            PeerKey::from_seed(&[1; 32]),
            PeerKey::from_seed(&[2; 32]),
            &[3; 32],
            1_800_000_000,
            vec!["https://relay.example".to_owned(); 4],
            vec!["192.0.2.10:41414".to_owned()],
        )
        .to_line()
    }

    /// As mail programs do it, which break after 76 characters.
    fn broken(line: &str, every: usize, by: &str) -> String {
        let parts: Vec<&str> = line
            .as_bytes()
            .chunks(every)
            .map(|part| std::str::from_utf8(part).unwrap())
            .collect();
        parts.join(by)
    }

    #[test]
    fn a_line_is_read_whole_however_it_was_broken() {
        let line = line();
        for text in [
            line.clone(),
            format!("{line}\n"),
            format!("{}\r\n", broken(&line, 76, "\r\n")),
            format!("{}\n", broken(&line, 76, "\n")),
            format!("  {}\n", broken(&line, 76, "\r\n    ")),
            format!("\n \r\n\t{}", broken(&line, 20, " \n\t ")),
            format!("{}\n", broken(&line, 1, "\n")),
            broken(&line, 64, " "),
        ] {
            let read = read_from(text.as_bytes()).unwrap_or_else(|error| panic!("{error:?}"));
            assert_eq!(*read, line, "{text}");
        }
    }

    #[test]
    fn nothing_behind_the_line_is_waited_for() {
        /// A terminal: what was typed, and then nothing for ever.
        struct Terminal(Cursor<Vec<u8>>);

        impl Read for Terminal {
            fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
                let count = self.0.read(into)?;
                assert!(count > 0, "it waits for more");
                Ok(count)
            }
        }

        let line = line();
        let text = format!("{}\nyes\n", broken(&line, 76, "\n"));
        // One byte at a time, so that what follows can be seen to be left alone.
        let mut input = std::io::BufReader::with_capacity(1, Terminal(Cursor::new(text.into())));
        assert_eq!(*read_from(&mut input).unwrap(), line);
        let mut rest = String::new();
        input.read_line(&mut rest).unwrap();
        assert_eq!(rest, "yes\n");
    }

    #[test]
    fn a_part_of_the_line_is_not_taken_for_all_of_it() {
        let line = line();
        for end in 0..line.len() {
            for rest in ["", "\n", "\r\n\r\n"] {
                let error = read_from(format!("{}{rest}", &line[..end]).as_bytes()).unwrap_err();
                assert_eq!(error.message, "The line is not complete.", "{end}");
                assert!(error.hint.is_some());
            }
        }
        // An empty line ends it, and what comes then is not put behind it.
        let (front, back) = line.split_at(100);
        assert!(read_from(format!("{front}\n\n{back}\n").as_bytes()).is_err());
    }

    #[test]
    fn anything_else_is_no_line() {
        for (text, why) in [
            ("hello\n", "no line of an invitation"),
            ("legion-jump-1.e30\n", "no line of an invitation"),
            ("\u{1f600}\n", "no line of an invitation"),
            ("legion-join-1.!\n", "not complete"),
            ("legion-join-1.W10\n", "not complete"),
        ] {
            let error = read_from(text.as_bytes()).unwrap_err();
            assert!(error.message.contains(why), "{text}: {}", error.message);
        }
        assert_eq!(
            *read_from(&b"legion-join-1.e30\n"[..]).unwrap(),
            "legion-join-1.e30"
        );
        // Without an end: it stops by itself.
        let endless =
            std::io::BufReader::new(Cursor::new(b"legion-join-1.").chain(std::io::repeat(b'A')));
        assert!(read_from(endless).unwrap_err().message.contains("longer"));
        let blank = std::io::BufReader::new(std::io::repeat(b'\n'));
        assert!(read_from(blank).is_err());
    }
}

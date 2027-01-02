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
        part.zeroize();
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

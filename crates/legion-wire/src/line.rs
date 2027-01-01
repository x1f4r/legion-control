//! One line that a person copies from one machine to another: a prefix and JSON in base64url.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Far more than a line with four relays needs.
const LONGEST: usize = 16 * 1024;

pub(crate) fn write<T: Serialize>(prefix: &str, value: &T) -> String {
    // Plain structs of texts and numbers always have a JSON form.
    let json = serde_json::to_vec(value).unwrap_or_default();
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(json))
}

/// What the line holds. Whitespace in it is left out, since a terminal or a mail program may have
/// broken it in two.
pub(crate) fn read<T: DeserializeOwned>(prefix: &str, text: &str) -> Option<T> {
    if text.len() > LONGEST {
        return None;
    }
    let text: String = text.split_whitespace().collect();
    let json = URL_SAFE_NO_PAD.decode(text.strip_prefix(prefix)?).ok()?;
    serde_json::from_slice(&json).ok()
}

//! How known secrets begin. The audit log leaves out what holds one, and no frame that holds one is
//! packed, since the length of a packed message tells something about what stands in it.

use std::fmt;

use serde::{Deserialize, Serialize};

/// How a token from a well-known service starts, as a word: GitHub, GitLab, OpenAI, Slack, AWS,
/// Google, npm, PyPI, Hugging Face, Stripe, and Legion's own HTTP tokens, pairing invites, join
/// invites, guest invitations and relay tokens.
pub const PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "AKIA",
    "ASIA",
    "AIza",
    "ya29.",
    "npm_",
    "pypi-",
    "hf_",
    "sk_live_",
    "rk_live_",
    "sk_test_",
    "lgn_",
    "legion-invite-1.",
    "legion-join-1.",
    "legion-guest-1.",
    "lr1.",
];

/// The first bytes of [`PREFIXES`], so that long data is looked through at speed.
const FIRST: [bool; 256] = {
    let mut first = [false; 256];
    let mut index = 0;
    while index < PREFIXES.len() {
        first[PREFIXES[index].as_bytes()[0] as usize] = true;
        index += 1;
    }
    first
};

/// Whether a word in these bytes starts like a known secret. A word is what the audit log takes for
/// one: letters, digits, `_`, `-` and `.`. So `sk-` in `task-list` is none.
///
/// A secret right behind an escape such as `\n` in JSON stands behind a letter there, so the last
/// letter of an escape ends a word as well.
pub fn contains_secret(bytes: &[u8]) -> bool {
    let in_word = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.');
    bytes.iter().enumerate().any(|(at, byte)| {
        FIRST[usize::from(*byte)]
            && (at == 0
                || !in_word(bytes[at - 1])
                || (at >= 2
                    && bytes[at - 2] == b'\\'
                    && matches!(bytes[at - 1], b'n' | b'r' | b't')))
            && PREFIXES
                .iter()
                .any(|prefix| bytes[at..].starts_with(prefix.as_bytes()))
    })
}

/// Text that must never reach a log: shown as `[hidden]` wherever it is printed for debugging.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Hidden(pub String);

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[hidden]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_prefix_as_a_word_and_only_as_a_word() {
        for prefix in PREFIXES {
            for text in [
                format!("{prefix}abc"),
                format!("say {prefix}abc now"),
                format!("{{\"line\":\"{prefix}abc\"}}"),
                format!("{{\"text\":\"one\\n{prefix}abc\"}}"),
            ] {
                assert!(contains_secret(text.as_bytes()), "{text}");
            }
            assert!(!contains_secret(format!("x{prefix}abc").as_bytes()));
        }
        for text in ["task-list", "disk-usage", "{\"a\":1}", "", "l", "url1."] {
            assert!(!contains_secret(text.as_bytes()), "{text}");
        }
    }

    #[test]
    fn hidden_text_is_not_printed() {
        let line = Hidden("legion-join-1.abc".to_owned());
        assert_eq!(format!("{line:?}"), "[hidden]");
        assert_eq!(
            serde_json::to_string(&line).unwrap(),
            "\"legion-join-1.abc\""
        );
    }
}

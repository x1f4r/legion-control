//! How known secrets begin. The audit log leaves out what holds one, and no frame that holds one is
//! packed, since the length of a packed message tells something about what stands in it.

use crate::fleet_code;

/// How a token from a well-known service starts, as a word: GitHub, GitLab, OpenAI, Slack, AWS,
/// Google, npm, PyPI, Hugging Face, Stripe, and Legion's own HTTP tokens and lines of invitations
/// for phones, machines and guests.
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
];

/// For every byte, one bit for each of [`PREFIXES`] that begins with it, and for each that has it
/// second. So long data is looked through at speed, and hardly any word is compared with them all.
static FIRST: [u32; 256] = having(0);
static SECOND: [u32; 256] = having(1);

const fn having(place: usize) -> [u32; 256] {
    assert!(PREFIXES.len() <= u32::BITS as usize);
    let mut having = [0; 256];
    let mut index = 0;
    while index < PREFIXES.len() {
        having[PREFIXES[index].as_bytes()[place] as usize] |= 1 << index;
        index += 1;
    }
    having
}

/// Whether these bytes hold a known secret: a word that starts like one, or a whole fleet code, in
/// groups or not. A word is what the audit log takes for one: letters, digits, `_`, `-` and `.`. So
/// `sk-` in `task-list` is none.
///
/// A secret right behind an escape such as `\n` in JSON stands behind a letter there, so the last
/// letter of an escape ends a word as well.
pub fn contains_secret(bytes: &[u8]) -> bool {
    has_word(bytes) || fleet_code::stands_in(bytes)
}

fn has_word(bytes: &[u8]) -> bool {
    let in_word = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.');
    bytes.windows(2).enumerate().any(|(at, pair)| {
        FIRST[usize::from(pair[0])] & SECOND[usize::from(pair[1])] != 0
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_prefix_as_a_word_and_only_as_a_word() {
        for prefix in PREFIXES {
            for text in [
                (*prefix).to_owned(),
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
}

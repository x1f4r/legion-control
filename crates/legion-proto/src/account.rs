//! What an operating system account may be called where Legion writes its name somewhere.

/// Whether `name` can stand in an `authorized_keys` line, a command line or an ssh configuration
/// without becoming anything else: not empty, at most 128 bytes, no leading `-`, and no space,
/// control character or double quote.
///
/// No system creates such a name by itself. A name that fails here came from somebody who wanted
/// more than to name an account.
pub fn valid_account(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('-')
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '"')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_plain_words() {
        for name in ["me", "First.Last", "me-2", "TOWER\\me", "j\u{f6}rg", "me$"] {
            assert!(valid_account(name), "{name:?}");
        }
        for name in [
            "",
            "-me",
            "me you",
            "me\n",
            "me\tyou",
            "me\u{a0}you",
            "me\"",
            "me\0",
            &"m".repeat(129),
        ] {
            assert!(!valid_account(name), "{name:?}");
        }
    }
}

//! Tokens that let a key through a relay which does not know it yet.
//!
//! A token says who made it, for which key, for which relay and until when. The relay believes it
//! because it knows the maker, so nothing has to be told to the relay before.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::{PeerKey, sign, verify};

const PREFIX: &str = "lr1.";
/// The label its signature is made with.
const LABEL: &str = "legion relay token v1";
const VERSION: u8 = 1;
/// Version, class, time, key, relay and maker: what is signed.
const SIGNED: usize = 1 + 1 + 8 + 32 + 8 + 32;
const WHOLE: usize = SIGNED + 64;
/// How far the clock of the maker may be ahead of the relay's.
const CLOCKS: u64 = 60;

/// What a token is for. The relay takes each from other makers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Class {
    /// A new machine with an invite. Its key is not known yet, so the token is good for any one.
    Join = 1,
    /// The key of an invitation for a guest, and no other.
    Guest = 2,
}

impl Class {
    /// The longest a token may live, in seconds.
    pub fn longest(self) -> u64 {
        match self {
            Class::Join => 15 * 60,
            Class::Guest => 24 * 60 * 60,
        }
    }
}

/// What a relay learns from a good token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked {
    /// What it is for.
    pub class: Class,
    /// When it ends, in unix seconds.
    pub expires: u64,
    /// Who made it.
    pub issuer: PeerKey,
}

/// The first 8 bytes of the hash of a relay's URL.
fn relay_id(url: &str) -> [u8; 8] {
    let mut id = [0; 8];
    id.copy_from_slice(&blake3::hash(url.as_bytes()).as_bytes()[..8]);
    id
}

/// Makes and checks tokens.
#[derive(Debug)]
pub struct RelayToken;

impl RelayToken {
    /// A token made with the secret key `seed` that lets `key` through the relay at `relay_url`
    /// until `expires`, in unix seconds. `key` is ignored for [`Class::Join`].
    pub fn issue(
        seed: &[u8; 32],
        class: Class,
        expires: u64,
        key: &PeerKey,
        relay_url: &str,
    ) -> String {
        let key = match class {
            Class::Join => PeerKey([0; 32]),
            Class::Guest => *key,
        };
        let mut token = Vec::with_capacity(WHOLE);
        token.extend_from_slice(&[VERSION, class as u8]);
        token.extend_from_slice(&expires.to_be_bytes());
        token.extend_from_slice(&key.0);
        token.extend_from_slice(&relay_id(relay_url));
        token.extend_from_slice(&PeerKey::from_seed(seed).0);
        let signature = sign(seed, LABEL, &token);
        token.extend_from_slice(&signature);
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(token))
    }

    /// Whether this token lets `who` through a relay with one of `relay_urls` at the time `now`, in
    /// unix seconds. `issuers` says whether a key may make tokens of a class. The error is for the
    /// relay's log and not for the one who knocks.
    pub fn check(
        token: &str,
        relay_urls: &[&str],
        now: u64,
        issuers: &dyn Fn(Class, &PeerKey) -> bool,
        who: &PeerKey,
    ) -> Result<Checked, &'static str> {
        const FORM: &str = "it is no token";
        let text = token.strip_prefix(PREFIX).ok_or(FORM)?;
        if text.len() > WHOLE.div_ceil(3) * 4 {
            return Err(FORM);
        }
        let token = URL_SAFE_NO_PAD.decode(text).map_err(|_| FORM)?;
        let token: &[u8; WHOLE] = token.as_slice().try_into().map_err(|_| FORM)?;
        let (signed, signature) = token.split_first_chunk::<SIGNED>().ok_or(FORM)?;
        let signature: &[u8; 64] = signature.try_into().map_err(|_| FORM)?;
        let (head, rest) = signed.split_first_chunk::<2>().ok_or(FORM)?;
        let (expires, rest) = rest.split_first_chunk::<8>().ok_or(FORM)?;
        let (key, rest) = rest.split_first_chunk::<32>().ok_or(FORM)?;
        let (relay, issuer) = rest.split_first_chunk::<8>().ok_or(FORM)?;
        let issuer = PeerKey(issuer.try_into().map_err(|_| FORM)?);
        let class = match *head {
            [VERSION, 1] => Class::Join,
            [VERSION, 2] => Class::Guest,
            _ => return Err("it is of another version"),
        };
        let expires = u64::from_be_bytes(*expires);
        if expires <= now {
            return Err("it has expired");
        }
        // Whoever makes one that lasts longer is not to be trusted with the time either.
        if expires - now > class.longest() + CLOCKS {
            return Err("it lasts longer than it may");
        }
        let meant = match class {
            Class::Join => PeerKey([0; 32]),
            Class::Guest => *who,
        };
        if *key != meant.0 {
            return Err("it is for another key");
        }
        if !relay_urls.iter().any(|url| relay_id(url) == *relay) {
            return Err("it is for another relay");
        }
        if !issuers(class, &issuer) {
            return Err("its maker may not make one");
        }
        if !verify(&issuer, LABEL, signed, signature) {
            return Err("its signature is wrong");
        }
        Ok(Checked {
            class,
            expires,
            issuer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::contains_secret;

    const SEED: [u8; 32] = [7; 32];
    const URL: &str = "https://relay.example";
    const NOW: u64 = 1_800_000_000;

    fn check(token: &str, who: &PeerKey) -> Result<Checked, &'static str> {
        let maker = PeerKey::from_seed(&SEED);
        RelayToken::check(
            token,
            &["https://other.example", URL],
            NOW,
            &|_, key| *key == maker,
            who,
        )
    }

    #[test]
    fn a_guest_token_is_for_one_key_one_relay_and_one_day() {
        let who = PeerKey::from_seed(&[1; 32]);
        let other = PeerKey::from_seed(&[2; 32]);
        let token = |until, url| RelayToken::issue(&SEED, Class::Guest, until, &who, url);
        let good = token(NOW + 60, URL);
        // 146 bytes in base64 behind the prefix.
        assert_eq!(good.len(), 4 + 195);
        assert!(contains_secret(good.as_bytes()));
        let checked = check(&good, &who).unwrap();
        assert_eq!(checked.issuer, PeerKey::from_seed(&SEED));
        assert_eq!((checked.class, checked.expires), (Class::Guest, NOW + 60));
        assert!(check(&good, &other).is_err());
        assert!(check(&token(NOW + 60, "https://relay.example.net"), &who).is_err());
        assert!(check(&token(NOW, URL), &who).is_err());
        assert!(check(&token(NOW + 86_460, URL), &who).is_ok());
        assert!(check(&token(NOW + 86_461, URL), &who).is_err());
        assert!(check(&token(u64::MAX, URL), &who).is_err());
    }

    #[test]
    fn a_join_token_is_for_any_key_and_a_quarter_of_an_hour() {
        let who = PeerKey::from_seed(&[1; 32]);
        let token = |until| RelayToken::issue(&SEED, Class::Join, until, &who, URL);
        assert!(check(&token(NOW + 960), &PeerKey::from_seed(&[2; 32])).is_ok());
        assert!(check(&token(NOW + 961), &who).is_err());
    }

    #[test]
    fn only_a_known_maker_and_an_unchanged_token_count() {
        let who = PeerKey::from_seed(&[1; 32]);
        let strange = RelayToken::issue(&[8; 32], Class::Guest, NOW + 60, &who, URL);
        assert!(check(&strange, &who).is_err());
        let good = RelayToken::issue(&SEED, Class::Guest, NOW + 60, &who, URL);
        let bytes = URL_SAFE_NO_PAD.decode(&good[4..]).unwrap();
        for at in 0..bytes.len() {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            let changed = format!("lr1.{}", URL_SAFE_NO_PAD.encode(changed));
            assert!(check(&changed, &who).is_err(), "byte {at}");
        }
        for wrong in ["", "lr1.", "lr1.AAAA", &good[4..], &format!("{good}AAAA")] {
            assert!(check(wrong, &who).is_err());
        }
    }
}

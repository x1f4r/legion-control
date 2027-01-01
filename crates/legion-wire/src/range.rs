//! A range of addresses, as `100.64.0.0/10`.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

/// A range of IPv4 or IPv6 addresses. An address without `/` is a range of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Range {
    /// The first address in it.
    first: IpAddr,
    /// How many bits at the front are the same for all.
    bits: u8,
}

impl Range {
    /// Whether the address lies in it. An IPv4 address in its IPv6 form counts as what it is.
    pub fn contains(&self, address: IpAddr) -> bool {
        cut(address.to_canonical(), self.bits) == Some(self.first)
    }
}

/// The first address of the range of this size around `address`, or `None` if its kind has fewer
/// bits.
fn cut(address: IpAddr, bits: u8) -> Option<IpAddr> {
    let bits = u32::from(bits);
    match address {
        IpAddr::V4(address) => {
            let rest = Ipv4Addr::BITS.checked_sub(bits)?;
            let mask = u32::MAX.checked_shl(rest).unwrap_or(0);
            Some(Ipv4Addr::from_bits(address.to_bits() & mask).into())
        }
        IpAddr::V6(address) => {
            let rest = Ipv6Addr::BITS.checked_sub(bits)?;
            let mask = u128::MAX.checked_shl(rest).unwrap_or(0);
            Some(Ipv6Addr::from_bits(address.to_bits() & mask).into())
        }
    }
}

impl FromStr for Range {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let wrong = || {
            format!(
                "{text:?} is not a range of addresses. Write it as `100.64.0.0/10` or `fd00::/8`."
            )
        };
        let (address, bits) = match text.split_once('/') {
            Some((address, bits)) => (address, Some(bits)),
            None => (text, None),
        };
        let address: IpAddr = address.parse().map_err(|_| wrong())?;
        let bits = match bits {
            Some(bits) if bits.bytes().all(|digit| digit.is_ascii_digit()) => {
                bits.parse().map_err(|_| wrong())?
            }
            Some(_) => return Err(wrong()),
            None if address.is_ipv4() => 32,
            None => 128,
        };
        // IPv4 in its IPv6 form is meant as what it is, as in `contains`.
        let (address, bits) = match (address.to_canonical(), bits) {
            (short @ IpAddr::V4(_), 96..=128) if address.is_ipv6() => (short, bits - 96),
            _ => (address, bits),
        };
        let first = cut(address, bits).ok_or_else(wrong)?;
        Ok(Range { first, bits })
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.first, self.bits)
    }
}

impl Serialize for Range {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Range {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inside(range: &str, address: &str) -> bool {
        let range: Range = range.parse().unwrap();
        range.contains(address.parse().unwrap())
    }

    #[test]
    fn knows_what_lies_in_it() {
        assert!(inside("100.64.0.0/10", "100.64.0.1"));
        assert!(inside("100.64.0.0/10", "100.127.255.255"));
        assert!(!inside("100.64.0.0/10", "100.128.0.0"));
        assert!(!inside("100.64.0.0/10", "100.63.255.255"));
        assert!(inside("100.64.0.0/10", "::ffff:100.64.0.1"));
        assert!(inside("2001:db8::/32", "2001:db8:ffff::1"));
        assert!(!inside("2001:db8::/32", "2001:db9::1"));
        assert!(inside("::ffff:100.64.0.0/106", "100.64.0.1"));
        assert!(inside("192.0.2.7", "192.0.2.7"));
        assert!(!inside("192.0.2.7", "192.0.2.6"));
        assert!(inside("0.0.0.0/0", "192.0.2.1"));
        assert!(!inside("0.0.0.0/0", "2001:db8::1"));
        assert!(inside("::/0", "2001:db8::1"));
        assert!(!inside("::/0", "192.0.2.1"));
    }

    #[test]
    fn is_written_by_its_first_address() {
        let range: Range = "100.100.1.2/10".parse().unwrap();
        assert_eq!(range.to_string(), "100.64.0.0/10");
        assert_eq!(serde_json::to_string(&range).unwrap(), "\"100.64.0.0/10\"");
        assert_eq!(
            "192.0.2.7".parse::<Range>().unwrap().to_string(),
            "192.0.2.7/32"
        );
        for wrong in [
            "",
            "/8",
            "100.64.0.0/",
            "100.64.0.0/33",
            "2001:db8::/129",
            "tower/8",
            "1.2.3.4/+8",
            "1.2.3.4/8/8",
            "1.2.3.4/300",
            " 1.2.3.4/8",
        ] {
            assert!(wrong.parse::<Range>().is_err(), "{wrong:?}");
        }
    }
}

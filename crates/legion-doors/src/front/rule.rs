//! Whether a request may come from where it says it comes: the one rule for the web front, the proxy
//! and the gate of a forwarded port.
//!
//! Only the seam: nothing passes yet.

/// What a request says about itself and about who caused it. A browser writes the last four, and no
/// page can change them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Asked<'a> {
    /// The method.
    pub method: &'a str,
    /// `Host`.
    pub host: Option<&'a str>,
    /// `Origin`.
    pub origin: Option<&'a str>,
    /// `Referer`.
    pub referer: Option<&'a str>,
    /// `Sec-Fetch-Site`.
    pub site: Option<&'a str>,
    /// `Sec-Fetch-Mode`.
    pub mode: Option<&'a str>,
    /// `Sec-Fetch-Dest`.
    pub dest: Option<&'a str>,
}

/// Whether the request may pass. `ours` says whether a host, as it stands in `Host` or in an origin,
/// is one this request may come from. The error is the reason that the answer gives.
pub fn judge(asked: &Asked<'_>, ours: &dyn Fn(&str) -> bool) -> Result<(), &'static str> {
    let _ = (asked, ours);
    Err("This version of legion cannot check yet where a request comes from, so it lets none pass.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_passes_a_rule_that_is_not_there() {
        let asked = Asked {
            method: "GET",
            host: Some("localhost:8080"),
            origin: None,
            referer: None,
            site: Some("same-origin"),
            mode: Some("navigate"),
            dest: Some("document"),
        };
        assert!(judge(&asked, &|_| true).is_err());
    }
}

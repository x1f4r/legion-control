//! What an endpoint tells about its connections.

use legion_wire::{PathInfo, PeerKey};
use serde::{Deserialize, Serialize};

/// How far the connection with a peer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    /// There is none, and nobody needs one.
    Idle,
    /// It is being made.
    Dialing,
    /// It works.
    Up,
    /// Nothing was heard for a while, so new streams go another way until something is.
    Suspect,
    /// A better one took over. What runs on it runs to its end.
    Retiring,
    /// The peer is about to start again.
    Draining,
    /// The peer did not answer, and for a moment nobody tries again.
    Failed,
}

/// The connection with one peer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkStatus {
    /// The key of the peer.
    pub key: PeerKey,
    /// Its name here.
    pub name: String,
    /// How far it is.
    pub state: LinkState,
    /// The path that is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathInfo>,
    /// Every path that is open.
    #[serde(default)]
    pub paths: Vec<PathInfo>,
    /// How many bytes went out.
    #[serde(default)]
    pub sent: u64,
    /// How many came in.
    #[serde(default)]
    pub received: u64,
    /// How many streams are open.
    #[serde(default)]
    pub streams: u32,
    /// How many bytes wait for a reader of this machine.
    #[serde(default)]
    pub unread: u64,
    /// Since when it is in this state, in unix seconds.
    #[serde(default)]
    pub since: u64,
    /// The account the peer named is no account name, so it is treated as if there were none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub account_refused: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_reads_as_the_node_reports_it() {
        let link = LinkStatus {
            key: PeerKey([1; 32]),
            name: "tower".to_owned(),
            state: LinkState::Dialing,
            path: None,
            paths: Vec::new(),
            sent: 1,
            received: 2,
            streams: 3,
            unread: 4,
            since: 1_767_225_600,
            account_refused: false,
        };
        let value = serde_json::to_value(&link).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "key": "01".repeat(32), "name": "tower", "state": "dialing", "paths": [],
                "sent": 1, "received": 2, "streams": 3, "unread": 4, "since": 1_767_225_600,
            })
        );
        assert_eq!(serde_json::from_value::<LinkStatus>(value).unwrap(), link);
    }
}

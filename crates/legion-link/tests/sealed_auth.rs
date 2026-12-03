//! Sealed sessions against in-process fakes: relays that open tunnels to a target whose sshd
//! accepts or refuses this device.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use legion_link::testing::{SealedFleet, TargetAuth};
use legion_link::{DeviceKey, Link, LinkConfig, LinkOptions, NodeLink};
use serde_json::json;

/// `tower` and `pi` are paired relays; `studio` was learned from `tower` and is reachable only
/// through a relay.
fn link_to(fleet: &Arc<SealedFleet>, studio_sealed: bool) -> Link {
    let key = DeviceKey::generate().unwrap();
    let mut config = LinkConfig {
        device_key: Some(key.to_openssh().unwrap().to_string()),
        ..LinkConfig::default()
    };
    config.upsert_node(NodeLink::ssh("tower", fleet.ssh_target(), None));
    config.upsert_node(NodeLink::ssh("pi", fleet.ssh_target(), None));
    let mut studio = NodeLink::learned("studio", fleet.ssh_target(), None, "tower");
    studio.sealed = studio_sealed;
    config.upsert_node(studio);
    Link::with_opener(config, LinkOptions::default(), fleet.opener())
}

#[tokio::test]
async fn the_fixture_opens_a_sealed_session_and_engages_the_ratchet() {
    let fleet = SealedFleet::new("studio", &["tower", "pi"], TargetAuth::Accept).unwrap();
    let link = link_to(&fleet, false);
    let fired = Arc::new(AtomicUsize::new(0));
    let hook_fired = Arc::clone(&fired);
    link.set_on_config_change(Arc::new(move |cfg| {
        if cfg.node("studio").is_some_and(|n| n.sealed) {
            hook_fired.fetch_add(1, Ordering::SeqCst);
        }
    }));

    let answer = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(answer.value["node"], json!("studio"));
    assert_eq!(fleet.tunnels_via("tower"), 1);
    assert_eq!(fleet.target_calls(), 1);
    assert!(link.config().node("studio").unwrap().sealed);
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    link.close().await;
}

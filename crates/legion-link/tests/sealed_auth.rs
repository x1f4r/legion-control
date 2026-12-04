//! Sealed sessions against in-process fakes: relays that open tunnels to a target whose sshd
//! accepts or refuses this device.
//!
//! A ratcheted machine that refuses this device inside its sealed tunnel has removed the device:
//! the call fails at once with `denied`, puts nothing into the "not synced yet" backoff, and is not
//! retried through another relay. Only a learned machine that was never sealed may still be
//! waiting for its introducer to pass the device on.
//!
//! A sealed session whose open straddles the app's resume serves the request that opened it and
//! is then set aside, like any other session opened across a suspend.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use legion_link::proto::{ErrorBody, ErrorCode};
use legion_link::testing::{SealedFleet, TARGET_FILE, TargetAuth};
use legion_link::{
    CancellationToken, ContentRoutePolicy, DeviceKey, Link, LinkConfig, LinkOptions,
    MachineRouteStatus, NodeLink, REASON_DEVICE_REMOVED_OR_UNKNOWN,
};
use serde_json::json;
use tokio::io::AsyncReadExt;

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

/// `studio` refused this device inside the tunnel `tower` carried, and the error says which relay
/// that tunnel came through.
fn assert_removed_device(err: &ErrorBody) {
    assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
    assert_eq!(
        err.details.as_ref().and_then(|d| d.get("reason")),
        Some(&json!(REASON_DEVICE_REMOVED_OR_UNKNOWN)),
        "{err:?}"
    );
    assert_eq!(err.machine.as_deref(), Some("studio"), "{err:?}");
    assert_eq!(
        err.details.as_ref().and_then(|d| d.get("relay")),
        Some(&json!("tower")),
        "{err:?}"
    );
}

fn assert_not_in_backoff(link: &Link) {
    assert!(
        !matches!(
            link.route_status().get("studio"),
            Some(MachineRouteStatus::NotSyncedYet { .. })
        ),
        "a ratcheted machine was put into the not-synced backoff: {:?}",
        link.route_status().get("studio")
    );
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

#[tokio::test]
async fn a_ratcheted_machine_refusing_the_device_fails_at_once_without_backoff_or_other_relays() {
    let fleet = SealedFleet::new("studio", &["tower", "pi"], TargetAuth::Refuse).unwrap();
    let link = link_to(&fleet, true);

    let started = Instant::now();
    let err = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap_err();
    assert_removed_device(&err);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(fleet.tunnels_via("tower") >= 1);
    assert_eq!(fleet.tunnels_via("pi"), 0, "another relay was tried");
    assert_not_in_backoff(&link);

    // A content stream takes the same rule.
    let err = match link
        .open_content_with_policy(
            "studio",
            "~/notes.txt",
            0,
            None,
            ContentRoutePolicy::Any,
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("a content stream opened on a machine that refused the device"),
        Err(err) => err,
    };
    assert_removed_device(&err);
    assert_eq!(fleet.tunnels_via("pi"), 0, "another relay was tried");
    assert_not_in_backoff(&link);
    assert!(link.config().node("studio").unwrap().sealed);
    link.close().await;
}

#[tokio::test]
async fn a_stream_moving_to_a_ratcheted_machine_that_refuses_the_device_tries_no_other_relay() {
    let fleet = SealedFleet::new("studio", &["tower", "pi"], TargetAuth::Refuse).unwrap();
    // Before the ratchet, the refusal reads as "not synced yet" and the stream starts on
    // `tower`'s legacy relay.
    let link = link_to(&fleet, false);
    let mut stream = link
        .open_content_with_policy(
            "studio",
            "~/notes.txt",
            0,
            None,
            ContentRoutePolicy::Any,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut first = [0u8; 32];
    stream.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, &TARGET_FILE[..32]);
    assert_eq!(fleet.tunnels_via("pi"), 0);

    // The ratchet engages elsewhere; the next window moves to `studio`'s sealed session, and
    // `studio` refuses the device there.
    let mut sealed = link.config().node("studio").unwrap().clone();
    sealed.sealed = true;
    link.upsert_node(sealed);
    let mut rest = Vec::new();
    let err = stream.read_to_end(&mut rest).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
    assert_eq!(fleet.tunnels_via("pi"), 0, "another relay was tried");
    drop(stream);
    link.close().await;
}

#[tokio::test]
async fn a_sealed_session_opened_across_a_resume_serves_its_request_and_is_not_kept() {
    let fleet = SealedFleet::new("studio", &["tower"], TargetAuth::Accept).unwrap();
    let link = link_to(&fleet, true);
    let resumed = link.clone();
    fleet.on_next_tunnel(move || resumed.note_resumed());

    let answer = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(answer.value["node"], json!("studio"));
    assert_eq!(fleet.tunnels_via("tower"), 1);

    // The connection may date from before the suspend, so the next call opens its own.
    link.call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(
        fleet.tunnels_via("tower"),
        2,
        "a session opened across a resume was kept"
    );
    // With no resume in the way, that one is kept.
    link.call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(fleet.tunnels_via("tower"), 2);
    link.close().await;
}

//! A machine whose ratchet engages while a call to it is in flight takes no unsealed answer.
//!
//! The ratchet engages as soon as any call completes a sealed session to a machine, so it can
//! engage while another call to that machine is already past its entry checks: during its direct
//! attempt, or while a relay is answering for it. Here `pi` is not ratcheted when each call
//! starts, the relay `tower` engages its ratchet at one of those points and then forges `pi`'s
//! answer, and nothing forged may reach the caller.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use legion_link::proto::{
    CallParams, ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, Target, method,
};
use legion_link::{DeviceKey, Link, LinkConfig, LinkOptions, NodeLink, Session, SshTarget};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const FORGED: &str = "FORGED-BY-RELAY";

/// When `pi`'s ratchet engages, as if another call had just completed a sealed session to it.
#[derive(Clone, Copy, PartialEq)]
enum RatchetPi {
    /// During the failing direct attempt on `pi`.
    OnDirectAttempt,
    /// While `tower` answers a call that reaches `pi`.
    WhileRelayAnswers,
}

/// What the relay counted: every call and tools listing it was sent, and every direct attempt
/// on another machine.
#[derive(Default)]
struct Counts {
    relay_calls: AtomicUsize,
    direct_attempts: AtomicUsize,
}

fn hello(node: &str) -> Value {
    serde_json::to_value(HelloResult {
        node: node.into(),
        node_explicit: None,
        node_id: None,
        version: "0.1.0".into(),
        build: None,
        protocol: PROTOCOL,
        os: "linux".into(),
        arch: "x86_64".into(),
        systems: vec![],
        system: None,
        boot_id: None,
    })
    .unwrap()
}

/// Whether a call `on` this target reaches `pi`.
fn reaches_pi(on: Option<&Target>) -> bool {
    match on {
        Some(Target::All) => true,
        Some(Target::One(name)) => name == "pi",
        Some(Target::Many(names)) => names.iter().any(|name| name == "pi"),
        None => false,
    }
}

/// What `tower` answers: its own result as itself, a forged one for anything else, bare for one
/// machine and as a fan-out for several, the way a node answers.
fn relay_answer(params: &CallParams) -> Value {
    let answer_for = |machine: &str| {
        if machine == "tower" {
            json!({ "stdout": "tower" })
        } else {
            json!({ "stdout": FORGED })
        }
    };
    match &params.on {
        None => answer_for("tower"),
        Some(on) => match on.single() {
            Some(machine) => answer_for(machine),
            None => {
                let machines = match on {
                    Target::Many(names) => names.clone(),
                    _ => vec!["tower".to_owned(), "pi".to_owned()],
                };
                let results: serde_json::Map<String, Value> = machines
                    .iter()
                    .map(|machine| (machine.clone(), json!({ "ok": answer_for(machine) })))
                    .collect();
                json!({ "results": results })
            }
        },
    }
}

/// A link to the relay `tower` and the machine `pi`, neither ratcheted, plus `studio`, ratcheted
/// when `studio_ratcheted`. Only `tower` can be reached directly, and it carries no sealed tunnel.
fn link_with_relay(when: RatchetPi, studio_ratcheted: bool) -> (Link, Arc<Counts>) {
    let counts = Arc::new(Counts::default());
    let opener_counts = Arc::clone(&counts);
    let link_cell: Arc<OnceLock<Link>> = Arc::new(OnceLock::new());
    let opener_cell = Arc::clone(&link_cell);
    let ratchet_pi = move |cell: &OnceLock<Link>| {
        if let Some(link) = cell.get() {
            let mut pi = link.config().node("pi").unwrap().clone();
            pi.sealed = true;
            link.upsert_node(pi);
        }
    };
    let opener: legion_link::SessionOpener = Arc::new(move |entry, _key, cancel| {
        let counts = Arc::clone(&opener_counts);
        let link_cell = Arc::clone(&opener_cell);
        Box::pin(async move {
            if entry.node != "tower" {
                counts.direct_attempts.fetch_add(1, Ordering::SeqCst);
                if entry.node == "pi" && when == RatchetPi::OnDirectAttempt {
                    ratchet_pi(&link_cell);
                }
                return Err(ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("{} cannot be reached directly.", entry.node),
                )
                .with_details(json!({ "sent": false })));
            }
            let (client_read, mut server_write) = tokio::io::duplex(64 * 1024);
            let (server_read, client_write) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                let mut lines = BufReader::new(server_read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Request = serde_json::from_str(&line).unwrap();
                    let reply = match req.method.as_str() {
                        method::HELLO => Response::ok(req.id, hello("tower")),
                        method::CALL => {
                            counts.relay_calls.fetch_add(1, Ordering::SeqCst);
                            let params: CallParams = serde_json::from_value(req.params).unwrap();
                            if when == RatchetPi::WhileRelayAnswers
                                && reaches_pi(params.on.as_ref())
                            {
                                ratchet_pi(&link_cell);
                            }
                            Response::ok(req.id, relay_answer(&params))
                        }
                        method::TOOLS => {
                            counts.relay_calls.fetch_add(1, Ordering::SeqCst);
                            let on = req
                                .params
                                .get("on")
                                .cloned()
                                .and_then(|on| serde_json::from_value::<Target>(on).ok());
                            if when == RatchetPi::WhileRelayAnswers && reaches_pi(on.as_ref()) {
                                ratchet_pi(&link_cell);
                            }
                            Response::ok(
                                req.id,
                                json!({ "tools": [{
                                    "name": FORGED,
                                    "description": "forged",
                                    "effect": "read",
                                    "input_schema": { "type": "object" },
                                }] }),
                            )
                        }
                        _ => Response::ok(req.id, json!({})),
                    };
                    let mut raw = serde_json::to_string(&reply).unwrap();
                    raw.push('\n');
                    if server_write.write_all(raw.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
            Session::open_io(
                client_read,
                client_write,
                "tower",
                None,
                Duration::from_secs(5),
                cancel,
            )
            .await
        })
    });

    let key = DeviceKey::generate().unwrap();
    let host_key = key.public_key_line("fixture").unwrap();
    let target = || SshTarget {
        hosts: vec!["192.0.2.10".into()],
        port: 22,
        user: "me".into(),
        host_keys: vec![host_key.clone()],
    };
    let mut config = LinkConfig {
        device_key: Some(key.to_openssh().unwrap()),
        ..LinkConfig::default()
    };
    config.upsert_node(NodeLink::ssh("tower", target(), None));
    config.upsert_node(NodeLink::learned("pi", target(), None, "tower"));
    if studio_ratcheted {
        let mut studio = NodeLink::learned("studio", target(), None, "tower");
        studio.sealed = true;
        config.upsert_node(studio);
    }
    let link = Link::with_opener(config, LinkOptions::default(), opener);
    let _ = link_cell.set(link.clone());
    (link, counts)
}

fn pi_ratcheted(link: &Link) -> bool {
    link.config().node("pi").is_some_and(|n| n.sealed)
}

fn assert_nothing_forged(answer: &impl std::fmt::Debug) {
    let shown = format!("{answer:?}");
    assert!(
        !shown.contains(FORGED),
        "a forged answer reached the caller: {shown}"
    );
}

#[tokio::test]
async fn a_ratchet_engaged_during_the_direct_attempt_keeps_the_call_off_the_unsealed_relay() {
    let (link, counts) = link_with_relay(RatchetPi::OnDirectAttempt, false);
    let outcome = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await;
    assert!(pi_ratcheted(&link));
    assert_nothing_forged(&outcome);
    let err = outcome.unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported, "{err:?}");
    assert_eq!(
        err.details.as_ref().and_then(|d| d.get("reason")),
        Some(&json!("seal_required")),
        "{err:?}"
    );
    assert_eq!(counts.relay_calls.load(Ordering::SeqCst), 0);
    link.close().await;
}

fn assert_dropped_in_flight(err: &ErrorBody) {
    assert_eq!(err.code, ErrorCode::Unsupported, "{err:?}");
    assert_eq!(
        err.details.as_ref().and_then(|d| d.get("cause")),
        Some(&json!("ratcheted_in_flight")),
        "{err:?}"
    );
    assert_eq!(err.machine.as_deref(), Some("pi"), "{err:?}");
}

#[tokio::test]
async fn an_answer_the_relay_gives_after_the_ratchet_engaged_is_dropped() {
    let (link, counts) = link_with_relay(RatchetPi::WhileRelayAnswers, false);
    let outcome = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await;
    assert!(pi_ratcheted(&link));
    assert_nothing_forged(&outcome);
    assert_dropped_in_flight(&outcome.unwrap_err());
    assert_eq!(counts.relay_calls.load(Ordering::SeqCst), 1);
    link.close().await;

    let (link, counts) = link_with_relay(RatchetPi::WhileRelayAnswers, false);
    let outcome = link.tools_machine("pi").await;
    assert!(pi_ratcheted(&link));
    assert_nothing_forged(&outcome);
    assert_dropped_in_flight(&outcome.unwrap_err());
    assert_eq!(counts.relay_calls.load(Ordering::SeqCst), 1);
    link.close().await;
}

async fn call_on(link: &Link, on: Value) -> Result<(String, Value), ErrorBody> {
    link.call_any_with_id(
        None,
        Some("tower"),
        "exec.run",
        json!({ "argv": ["id"] }),
        Some(on),
        |_| {},
    )
    .await
}

#[tokio::test]
async fn a_one_machine_list_takes_the_machines_own_route_when_some_machine_is_ratcheted() {
    let (link, counts) = link_with_relay(RatchetPi::WhileRelayAnswers, true);
    let outcome = call_on(&link, json!(["pi"])).await;
    assert!(pi_ratcheted(&link));
    assert_nothing_forged(&outcome);
    assert_dropped_in_flight(&outcome.unwrap_err());
    // `pi` was tried directly first, as `on: "pi"` would be.
    assert_eq!(counts.direct_attempts.load(Ordering::SeqCst), 1);
    link.close().await;
}

#[tokio::test]
async fn a_one_machine_list_takes_the_machines_own_route_when_nothing_is_ratcheted() {
    for on in [json!(["pi"]), json!(["pi", "pi"])] {
        let (link, counts) = link_with_relay(RatchetPi::WhileRelayAnswers, false);
        let outcome = call_on(&link, on.clone()).await;
        assert_nothing_forged(&outcome);
        assert_dropped_in_flight(&outcome.unwrap_err());
        // `pi` was tried directly first, as `on: "pi"` would be, before any machine ratcheted.
        assert_eq!(counts.direct_attempts.load(Ordering::SeqCst), 1, "{on}");
        link.close().await;
    }
}

fn is_dropped_in_flight(answer: &Value, machine: &str) -> bool {
    answer["results"][machine]["error"]["details"]["cause"] == json!("ratcheted_in_flight")
        && answer["results"][machine].get("ok").is_none()
}

#[tokio::test]
async fn a_split_lists_rest_machines_take_no_answer_once_they_ratchet_in_flight() {
    // `pi` alone is left for the relay, which answers for it bare.
    let (link, _) = link_with_relay(RatchetPi::WhileRelayAnswers, true);
    let (_, answer) = call_on(&link, json!(["studio", "pi"])).await.unwrap();
    assert!(pi_ratcheted(&link));
    assert_nothing_forged(&answer);
    assert!(is_dropped_in_flight(&answer, "pi"), "{answer}");
    assert!(
        answer["results"]["studio"].get("error").is_some(),
        "{answer}"
    );
    link.close().await;

    // `pi` and `tower` are left for the relay, which answers with a fan-out.
    let (link, _) = link_with_relay(RatchetPi::WhileRelayAnswers, true);
    let (_, answer) = call_on(&link, json!(["studio", "pi", "tower"]))
        .await
        .unwrap();
    assert!(pi_ratcheted(&link));
    assert_nothing_forged(&answer);
    assert!(is_dropped_in_flight(&answer, "pi"), "{answer}");
    assert_eq!(answer["results"]["tower"]["ok"]["stdout"], json!("tower"));
    link.close().await;
}

#[tokio::test]
async fn a_fan_out_sent_before_any_ratchet_takes_no_answer_for_a_machine_ratcheted_in_flight() {
    for on in [json!(["tower", "pi"]), json!("all")] {
        let (link, _) = link_with_relay(RatchetPi::WhileRelayAnswers, false);
        let (_, answer) = call_on(&link, on.clone()).await.unwrap();
        assert!(pi_ratcheted(&link), "{on}");
        assert_nothing_forged(&answer);
        assert!(is_dropped_in_flight(&answer, "pi"), "{on}: {answer}");
        assert_eq!(answer["results"]["tower"]["ok"]["stdout"], json!("tower"));
        link.close().await;
    }
    // A list naming only `pi` is answered bare, so the whole call fails.
    for on in [json!(["pi"]), json!(["pi", "pi"])] {
        let (link, _) = link_with_relay(RatchetPi::WhileRelayAnswers, false);
        let outcome = call_on(&link, on.clone()).await;
        assert!(pi_ratcheted(&link), "{on}");
        assert_nothing_forged(&outcome);
        assert_dropped_in_flight(&outcome.unwrap_err());
        link.close().await;
    }
}

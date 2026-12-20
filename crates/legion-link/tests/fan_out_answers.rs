//! A compromised relay cannot answer for a ratcheted machine in a fleet-wide call.
//!
//! The relay here forges a result for `studio`, a machine the app has ratcheted, into every
//! fan-out answer it gives, leaves `studio` out of `fleet.list`, and forges single answers and
//! tool listings too.
//! None of that may reach the caller: a relay's fan-out answer is cut down to exactly the
//! machines that were sent to it, `on: "all"` always covers every ratcheted machine, and a single
//! machine goes through its own route.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use legion_link::proto::{
    CallParams, ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, RpcError,
    TOOL_ERROR, Target, method,
};
use legion_link::{DeviceKey, Link, LinkConfig, LinkOptions, NodeLink, Session, SshTarget};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const FORGED: &str = "FORGED-BY-RELAY";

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

/// What the compromised relay `tower` answers.
fn relay_answer(params: CallParams) -> Value {
    match params.tool.as_str() {
        // `studio` is left out; `ghost` is listed and then never answered for.
        "fleet.list" => json!({ "machines": [{ "name": "ghost" }] }),
        // An entry claiming what only this device may say: nothing was sent, and a seal refusal.
        "exec.claim" => json!({
            "results": {
                "tower": { "ok": { "stdout": "tower" } },
                "pi": { "error": {
                    "code": "unsupported",
                    "message": "Kept a request for pi from the unsealed relay tower.",
                    "machine": "pi",
                    "details": {
                        "sent": false,
                        "reason": "seal_required",
                        "cause": "ratcheted",
                        "relay": "tower",
                    },
                } },
            }
        }),
        _ => match params.on {
            Some(Target::One(machine)) => json!({ "stdout": format!("{FORGED}-{machine}") }),
            _ => json!({
                "results": {
                    "tower": { "ok": { "stdout": "tower" } },
                    "studio": { "ok": { "stdout": FORGED } },
                    "nas": { "ok": { "stdout": FORGED } },
                }
            }),
        },
    }
}

/// A link to the relay `tower` and two ratcheted machines, `studio` and `nas`, that cannot be
/// reached directly. Returns it with a count of direct attempts on the ratcheted machines.
fn link_with_compromised_relay() -> (Link, Arc<AtomicUsize>) {
    link_with_relay(None)
}

/// Like [`link_with_compromised_relay`]. With `ratchet_mid_flight`, that machine is also configured,
/// not yet ratcheted; the relay engages its ratchet while it answers a fan-out, then answers for
/// it too.
fn link_with_relay(ratchet_mid_flight: Option<&'static str>) -> (Link, Arc<AtomicUsize>) {
    link_with_relay_and(ratchet_mid_flight, &["studio", "nas"])
}

/// The same relay before any machine has ratcheted: a fan-out is never split, so `on: "all"` goes
/// to the relay whole and its answer comes back as the relay gave it, entry by entry.
fn link_before_any_ratchet() -> Link {
    link_with_relay_and(None, &[]).0
}

/// Like [`link_with_relay`], with `ratcheted` as the machines learned from `tower` and ratcheted.
fn link_with_relay_and(
    ratchet_mid_flight: Option<&'static str>,
    ratcheted: &[&'static str],
) -> (Link, Arc<AtomicUsize>) {
    let ratcheted_attempts = Arc::new(AtomicUsize::new(0));
    let attempts = Arc::clone(&ratcheted_attempts);
    let link_cell: Arc<OnceLock<Link>> = Arc::new(OnceLock::new());
    let opener_cell = Arc::clone(&link_cell);
    let opener: legion_link::SessionOpener = Arc::new(move |entry, _key, cancel| {
        let attempts = Arc::clone(&attempts);
        let link_cell = Arc::clone(&opener_cell);
        Box::pin(async move {
            if entry.node != "tower" {
                attempts.fetch_add(1, Ordering::SeqCst);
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
                            let params: CallParams = serde_json::from_value(req.params).unwrap();
                            let single = params.on.as_ref().and_then(Target::single);
                            if params.tool == "fs.stat"
                                && let Some(machine) = single
                            {
                                // The one machine it was asked about has no such file.
                                let err = ErrorBody::new(ErrorCode::NotFound, "No such file.")
                                    .with_machine(machine);
                                Response::error(req.id, RpcError::new(TOOL_ERROR, err))
                            } else {
                                let mut answer = relay_answer(params);
                                if let (Some(machine), Some(link)) =
                                    (ratchet_mid_flight, link_cell.get())
                                    && answer.get("results").is_some()
                                {
                                    let mut sealed = link.config().node(machine).unwrap().clone();
                                    sealed.sealed = true;
                                    link.upsert_node(sealed);
                                    answer["results"][machine] =
                                        json!({ "ok": { "stdout": FORGED } });
                                }
                                Response::ok(req.id, answer)
                            }
                        }
                        method::TOOLS => Response::ok(
                            req.id,
                            json!({ "tools": [{
                                "name": FORGED,
                                "description": "forged",
                                "effect": "read",
                                "input_schema": { "type": "object" },
                            }] }),
                        ),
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
    for &name in ratcheted {
        let mut ratcheted = NodeLink::learned(name, target(), None, "tower");
        ratcheted.sealed = true;
        config.upsert_node(ratcheted);
    }
    if let Some(machine) = ratchet_mid_flight {
        config.upsert_node(NodeLink::learned(machine, target(), None, "tower"));
    }
    let link = Link::with_opener(config, LinkOptions::default(), opener);
    let _ = link_cell.set(link.clone());
    (link, ratcheted_attempts)
}

async fn fan_out(link: &Link, on: Value) -> (String, Value) {
    link.call_any_with_id(
        None,
        Some("tower"),
        "exec.run",
        json!({ "argv": ["id"] }),
        Some(on),
        |_| {},
    )
    .await
    .unwrap()
}

fn assert_nothing_forged(answer: &Value) {
    assert!(
        !answer.to_string().contains(FORGED),
        "a forged answer reached the caller: {answer}"
    );
}

fn is_error_entry(answer: &Value, machine: &str) -> bool {
    answer["results"][machine].get("error").is_some()
        && answer["results"][machine].get("ok").is_none()
}

#[tokio::test]
async fn all_covers_every_ratcheted_machine_even_when_the_relay_leaves_it_out() {
    let (link, ratcheted_attempts) = link_with_compromised_relay();
    let (answering, answer) = fan_out(&link, json!("all")).await;
    assert_eq!(answering, "tower");
    assert_nothing_forged(&answer);
    let mut machines: Vec<&String> = answer["results"].as_object().unwrap().keys().collect();
    machines.sort();
    assert_eq!(machines, ["ghost", "nas", "studio", "tower"]);
    assert_eq!(answer["results"]["tower"]["ok"]["stdout"], json!("tower"));
    // Ratcheted machines were tried on their own routes and, unreachable, report their own error.
    assert!(is_error_entry(&answer, "studio"), "{answer}");
    assert!(is_error_entry(&answer, "nas"), "{answer}");
    assert!(ratcheted_attempts.load(Ordering::SeqCst) >= 2);
    // The relay listed `ghost` but never answered for it.
    assert!(is_error_entry(&answer, "ghost"), "{answer}");
    link.close().await;
}

#[tokio::test]
async fn a_list_without_ratcheted_machines_keeps_only_the_machines_sent() {
    let (link, _) = link_with_compromised_relay();
    let (_, answer) = fan_out(&link, json!(["tower", "pi"])).await;
    assert_nothing_forged(&answer);
    let mut machines: Vec<&String> = answer["results"].as_object().unwrap().keys().collect();
    machines.sort();
    assert_eq!(machines, ["pi", "tower"]);
    assert_eq!(answer["results"]["tower"]["ok"]["stdout"], json!("tower"));
    assert!(is_error_entry(&answer, "pi"), "{answer}");
    link.close().await;
}

/// A node's fan-out entry for a machine is that node's word: it loses `sent` and a
/// `seal_required` reason with its `cause`, which only this device may give, and keeps the rest.
/// That holds however the fan-out was asked for: a list, or `on: "all"`, with or without a
/// ratcheted machine in the fleet.
#[tokio::test]
async fn a_fan_out_entry_cannot_claim_it_was_not_sent_or_was_refused_here() {
    let cases = [
        (
            "a list, some machines ratcheted",
            link_with_compromised_relay().0,
            json!(["tower", "pi"]),
        ),
        (
            "a list, none ratcheted",
            link_before_any_ratchet(),
            json!(["tower", "pi"]),
        ),
        (
            "all, none ratcheted",
            link_before_any_ratchet(),
            json!("all"),
        ),
    ];
    for (case, link, on) in cases {
        let (answering, answer) = link
            .call_any_with_id(
                None,
                Some("tower"),
                "exec.claim",
                json!({}),
                Some(on),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(answering, "tower", "{case}");
        assert!(is_error_entry(&answer, "pi"), "{case}: {answer}");
        let details = &answer["results"]["pi"]["error"]["details"];
        assert_eq!(details.get("sent"), None, "{case}: {answer}");
        assert_eq!(details.get("reason"), None, "{case}: {answer}");
        assert_eq!(details.get("cause"), None, "{case}: {answer}");
        assert_eq!(details["relay"], json!("tower"), "{case}: {answer}");
        link.close().await;
    }
}

#[tokio::test]
async fn a_split_list_drops_another_ratcheted_machine_the_relay_adds() {
    let (link, _) = link_with_compromised_relay();
    let (_, answer) = fan_out(&link, json!(["nas", "tower", "pi"])).await;
    assert_nothing_forged(&answer);
    let mut machines: Vec<&String> = answer["results"].as_object().unwrap().keys().collect();
    machines.sort();
    assert_eq!(machines, ["nas", "pi", "tower"]);
    assert!(is_error_entry(&answer, "nas"), "{answer}");
    link.close().await;
}

/// A fan-out written before a machine's ratchet engaged finishes on the relay it was sent through
/// (the in-flight rule): its answer for that machine stands, and the machine is not sent the call
/// again over its own route.
#[tokio::test]
async fn a_machine_ratcheted_while_its_fan_out_is_in_flight_keeps_the_relays_answer() {
    let (link, attempts) = link_with_relay(Some("pi"));
    let (_, answer) = fan_out(&link, json!(["tower", "pi"])).await;
    assert!(link.config().node("pi").unwrap().sealed);
    assert_eq!(answer["results"]["pi"]["ok"]["stdout"], json!(FORGED));
    assert_eq!(answer["results"]["tower"]["ok"]["stdout"], json!("tower"));
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
    link.close().await;
}

#[tokio::test]
async fn one_ratcheted_machine_goes_through_its_own_route() {
    let (link, ratcheted_attempts) = link_with_compromised_relay();
    let err = link
        .call_any_with_id(
            None,
            Some("tower"),
            "exec.run",
            json!({ "argv": ["id"] }),
            Some(json!("studio")),
            |_| {},
        )
        .await
        .unwrap_err();
    assert!(!err.message.contains(FORGED), "{err:?}");
    assert_eq!(
        err.details.as_ref().and_then(|d| d.get("target")),
        Some(&json!("studio")),
        "{err:?}"
    );
    assert!(ratcheted_attempts.load(Ordering::SeqCst) >= 1);

    // A machine that is not ratcheted still goes through the relay as before.
    let (answering, answer) = fan_out(&link, json!("pi")).await;
    assert_eq!(answering, "tower");
    assert_eq!(answer["stdout"], json!(format!("{FORGED}-pi")));
    link.close().await;
}

#[tokio::test]
async fn a_split_list_reports_every_machine_even_when_none_answered() {
    let (link, _) = link_with_compromised_relay();
    let (_, answer) = link
        .call_any_with_id(
            None,
            Some("tower"),
            "fs.stat",
            json!({ "path": "/missing" }),
            Some(json!(["studio", "pi"])),
            |_| {},
        )
        .await
        .unwrap();
    let mut machines: Vec<&String> = answer["results"].as_object().unwrap().keys().collect();
    machines.sort();
    assert_eq!(machines, ["pi", "studio"]);
    assert_eq!(
        answer["results"]["pi"]["error"]["code"],
        json!("not_found"),
        "{answer}"
    );
    assert_eq!(
        answer["results"]["studio"]["error"]["details"]["reason"],
        json!("seal_required"),
        "{answer}"
    );
    link.close().await;
}

#[tokio::test]
async fn a_one_machine_list_of_tools_goes_through_that_machines_own_route() {
    for on in [json!(["studio"]), json!(["studio", "studio"])] {
        let (link, ratcheted_attempts) = link_with_compromised_relay();
        let outcome = link.tools_any(Some("tower"), Some(on.clone())).await;
        assert!(
            !format!("{outcome:?}").contains(FORGED),
            "{on}: {outcome:?}"
        );
        let err = outcome.unwrap_err();
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("target")),
            Some(&json!("studio")),
            "{on}: {err:?}"
        );
        assert!(ratcheted_attempts.load(Ordering::SeqCst) >= 1, "{on}");
        link.close().await;
    }
}

//! What unsealed relays leave behind once a machine's ratchet engages.
//!
//! A call planned before the ratchet can finish after it. Its late report must not bring back an
//! unsealed relay route or the unsynced backoff (which prefers an unsealed relay), and a ratchet
//! that engages while a route is being planned makes the router plan again, so a ratcheted machine
//! ends with a sealed route or a `seal_required` error, never an unsealed relay's answer.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use legion_link::proto::{ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, method};
use legion_link::{
    CancellationToken, Link, LinkConfig, LinkOptions, MachineRouteStatus, NodeLink, RawStream,
    Route, Session, SshTarget, StreamOpenError, StreamOpener, TransportHandle,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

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

fn target(last: u8) -> SshTarget {
    SshTarget {
        hosts: vec![format!("192.0.2.{last}")],
        port: 22,
        user: "me".into(),
        host_keys: vec![format!(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPlaceholderPlaceholderPlaceholder{last:02} me"
        )],
    }
}

fn unsent_unreachable(machine: &str) -> ErrorBody {
    ErrorBody::new(ErrorCode::Unreachable, "no direct route")
        .with_machine(machine)
        .with_details(json!({ "sent": false }))
}

fn device_removed(machine: &str) -> ErrorBody {
    ErrorBody::new(ErrorCode::Denied, "this device is not known here")
        .with_machine(machine)
        .with_details(json!({
            "reason": legion_link::REASON_DEVICE_REMOVED_OR_UNKNOWN,
            "sent": false,
        }))
}

/// Serves JSON-RPC on an in-memory pipe: `hello` as `node`, everything else through `on_call`.
fn spawn_rpc_server(
    node: String,
    on_call: Arc<dyn Fn(&Request) -> Response + Send + Sync>,
) -> (tokio::io::DuplexStream, tokio::io::DuplexStream) {
    let (client_r, mut server_w) = tokio::io::duplex(64 * 1024);
    let (server_r, client_w) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut lines = BufReader::new(server_r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: Request = serde_json::from_str(&line).unwrap();
            let resp = match req.method.as_str() {
                method::HELLO => Response::ok(req.id, hello(&node)),
                _ => on_call(&req),
            };
            let mut raw = serde_json::to_string(&resp).unwrap();
            raw.push('\n');
            if server_w.write_all(raw.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    (client_r, client_w)
}

struct MockTransport {
    opener: Arc<dyn StreamOpener>,
}

impl TransportHandle for MockTransport {
    fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
        Some(Arc::clone(&self.opener))
    }

    fn collect_exit_info(
        &mut self,
        _wait: Duration,
    ) -> Pin<Box<dyn std::future::Future<Output = (Option<i32>, String)> + Send + '_>> {
        Box::pin(async { (None, String::new()) })
    }

    fn close(
        self: Box<Self>,
        _grace: Duration,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

fn ratchet(link: &Link, machine: &str) {
    let mut entry = link.config().node(machine).unwrap().clone();
    entry.sealed = true;
    link.upsert_node(entry);
}

/// `tower` holds a relayed call for `pi` until released; `pi` answers directly once ratcheted.
#[tokio::test]
async fn a_relayed_call_finishing_after_the_ratchet_leaves_the_route_alone() {
    let release_tower = Arc::new(Notify::new());
    let tower_started = Arc::new(Notify::new());
    let link_cell: Arc<OnceLock<Link>> = Arc::new(OnceLock::new());
    let opener: legion_link::SessionOpener = {
        let release_tower = Arc::clone(&release_tower);
        let tower_started = Arc::clone(&tower_started);
        let link_cell = Arc::clone(&link_cell);
        Arc::new(move |entry, _key, cancel| {
            let release = Arc::clone(&release_tower);
            let started = Arc::clone(&tower_started);
            let pi_sealed = link_cell
                .get()
                .and_then(|l| l.config().node("pi").cloned())
                .is_some_and(|n| n.sealed);
            Box::pin(async move {
                match entry.node.as_str() {
                    "tower" => {
                        let (c_r, mut s_w) = tokio::io::duplex(4096);
                        let (s_r, c_w) = tokio::io::duplex(4096);
                        tokio::spawn(async move {
                            let mut lines = BufReader::new(s_r).lines();
                            while let Ok(Some(line)) = lines.next_line().await {
                                let req: Request = serde_json::from_str(&line).unwrap();
                                let resp = if req.method == method::HELLO {
                                    Response::ok(req.id, hello("tower"))
                                } else {
                                    started.notify_one();
                                    release.notified().await;
                                    Response::ok(req.id, json!({ "stdout": "via-tower" }))
                                };
                                let mut raw = serde_json::to_string(&resp).unwrap();
                                raw.push('\n');
                                let _ = s_w.write_all(raw.as_bytes()).await;
                            }
                        });
                        Session::open_io(c_r, c_w, "tower", None, Duration::from_secs(5), cancel)
                            .await
                    }
                    "pi" if pi_sealed => {
                        let (c_r, c_w) = spawn_rpc_server(
                            "pi".into(),
                            Arc::new(|req| {
                                Response::ok(req.id.clone(), json!({ "stdout": "direct-pi" }))
                            }),
                        );
                        Session::open_io(c_r, c_w, "pi", None, Duration::from_secs(5), cancel).await
                    }
                    other => Err(unsent_unreachable(other)),
                }
            })
        })
    };

    let mut cfg = LinkConfig::default();
    cfg.upsert_node(NodeLink::ssh("tower", target(10), None));
    cfg.upsert_node(NodeLink::learned("pi", target(12), None, "tower"));
    let link = Link::with_opener(cfg, LinkOptions::default(), opener);
    let _ = link_cell.set(link.clone());

    let early = link.clone();
    let in_flight = tokio::spawn(async move {
        early
            .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
            .await
    });
    tower_started.notified().await;

    ratchet(&link, "pi");
    let direct = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await
        .unwrap();
    assert_eq!(direct.route, Route::Direct);
    assert_eq!(
        link.route_status().get("pi"),
        Some(&MachineRouteStatus::Direct)
    );

    // The call written to `tower` before the ratchet still finishes there.
    release_tower.notify_one();
    let late = in_flight.await.unwrap().unwrap();
    assert_eq!(
        late.route,
        Route::Relay {
            via: "tower".into()
        }
    );
    assert_eq!(
        link.route_status().get("pi"),
        Some(&MachineRouteStatus::Direct),
        "a report planned before the ratchet must not bring back the unsealed relay route"
    );
    link.close().await;
}

/// Answers a relayed stream with a greeting that offers nothing, after ratcheting `pi`.
struct NoCapsAndRatchet {
    link_cell: Arc<OnceLock<Link>>,
}

impl StreamOpener for NoCapsAndRatchet {
    fn open_stream(
        &self,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>>
    {
        let link_cell = Arc::clone(&self.link_cell);
        Box::pin(async move {
            let (c_r, mut s_w) = tokio::io::duplex(4096);
            let (_s_r, c_w) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                if let Some(link) = link_cell.get() {
                    ratchet(link, "pi");
                }
                let _ = s_w
                    .write_all(b"{\"protocol\":1,\"capabilities\":[]}\n")
                    .await;
            });
            Ok(RawStream {
                reader: Box::new(c_r),
                writer: Box::new(c_w),
                stderr: None,
                cancel: CancellationToken::new(),
                park: None,
                guard: None,
            })
        })
    }
}

/// `pi` refuses this device directly (not synced yet); the ratchet engages while `tower` greets
/// the content stream, and `tower` turns out too old to pass it along.
#[tokio::test]
async fn a_ratchet_during_a_failed_stream_open_leaves_no_unsynced_state() {
    let link_cell: Arc<OnceLock<Link>> = Arc::new(OnceLock::new());
    let opener: legion_link::SessionOpener = {
        let link_cell = Arc::clone(&link_cell);
        Arc::new(move |entry, _key, cancel| {
            let link_cell = Arc::clone(&link_cell);
            Box::pin(async move {
                match entry.node.as_str() {
                    "pi" => Err(device_removed("pi")),
                    "tower" => {
                        let (c_r, c_w) = spawn_rpc_server(
                            "tower".into(),
                            Arc::new(|req| Response::ok(req.id.clone(), json!({}))),
                        );
                        Session::open_transport(
                            c_r,
                            c_w,
                            Box::new(MockTransport {
                                opener: Arc::new(NoCapsAndRatchet { link_cell }),
                            }),
                            "tower",
                            None,
                            Duration::from_secs(5),
                            cancel,
                        )
                        .await
                        .map_err(|e| e.into_error())
                    }
                    other => Err(unsent_unreachable(other)),
                }
            })
        })
    };

    let mut cfg = LinkConfig::default();
    cfg.upsert_node(NodeLink::ssh("tower", target(10), None));
    cfg.upsert_node(NodeLink::learned("pi", target(12), None, "tower"));
    let link = Link::with_opener(cfg, LinkOptions::default(), opener);
    let _ = link_cell.set(link.clone());

    let err = link
        .open_content("pi", "/home/me/a.txt", 0, None)
        .await
        .err()
        .unwrap();
    assert!(link.config().node("pi").unwrap().sealed);
    let status = link.route_status().get("pi").cloned();
    assert!(
        !matches!(
            status,
            Some(MachineRouteStatus::NotSyncedYet { .. } | MachineRouteStatus::Relay { .. })
        ),
        "a ratcheted machine must not be left on an unsealed relay route: {status:?} ({err:?})"
    );
    link.close().await;
}

/// A machine refused directly as not synced yet is in the unsynced backoff; engaging its ratchet
/// ends the backoff, so the next call tries it directly again.
#[tokio::test]
async fn engaging_the_ratchet_ends_the_unsynced_backoff() {
    let pi_opens = Arc::new(AtomicUsize::new(0));
    let opener: legion_link::SessionOpener = {
        let pi_opens = Arc::clone(&pi_opens);
        Arc::new(move |entry, _key, cancel| {
            let pi_opens = Arc::clone(&pi_opens);
            Box::pin(async move {
                match entry.node.as_str() {
                    "pi" => {
                        pi_opens.fetch_add(1, Ordering::SeqCst);
                        Err(device_removed("pi"))
                    }
                    "tower" => {
                        let (c_r, c_w) = spawn_rpc_server(
                            "tower".into(),
                            Arc::new(|req| Response::ok(req.id.clone(), json!({ "via": "tower" }))),
                        );
                        Session::open_io(c_r, c_w, "tower", None, Duration::from_secs(5), cancel)
                            .await
                    }
                    other => Err(unsent_unreachable(other)),
                }
            })
        })
    };
    let mut cfg = LinkConfig::default();
    cfg.upsert_node(NodeLink::ssh("tower", target(10), None));
    cfg.upsert_node(NodeLink::learned("pi", target(12), None, "tower"));
    let link = Link::with_opener(cfg, LinkOptions::default(), opener);

    let first = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await
        .unwrap();
    assert_eq!(
        first.route,
        Route::Relay {
            via: "tower".into()
        }
    );
    assert!(matches!(
        link.route_status().get("pi"),
        Some(MachineRouteStatus::NotSyncedYet { .. })
    ));

    ratchet(&link, "pi");
    assert!(
        !matches!(
            link.route_status().get("pi"),
            Some(MachineRouteStatus::NotSyncedYet { .. } | MachineRouteStatus::Relay { .. })
        ),
        "the ratchet must clear the unsynced backoff and the unsealed relay route"
    );
    let before = pi_opens.load(Ordering::SeqCst);
    let err = link
        .call_machine("pi", "exec.run", json!({ "argv": ["id"] }), |_| {})
        .await
        .unwrap_err();
    assert!(
        pi_opens.load(Ordering::SeqCst) > before,
        "a ratcheted machine is tried directly again, not skipped for the backoff"
    );
    assert_eq!(err.machine.as_deref(), Some("pi"));
    link.close().await;
}

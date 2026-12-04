//! A content stream that moved from a legacy relay to its machine's sealed session stays with
//! that machine: once the machine is forgotten mid-stream, the next window fails with
//! `not_found` instead of reopening on the relay and reading the relay's own file at that path.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use legion_link::proto::{ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, method};
use legion_link::{
    CancellationToken, ContentRoutePolicy, DeviceKey, Link, LinkConfig, LinkOptions, NodeLink,
    RawStream, Session, SessionOpener, SshTarget, StreamOpenError, StreamOpener, TransportHandle,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const STUDIO_FILE: &[u8] = b"STUDIO-REAL-DATA-000000000000000STUDIO-REAL-DATA-111111111111111STUDIO-REAL-DATA-222222222222222STUDIO-REAL-DATA-333333333333333STUDIO-REAL-DATA-444444444444444";
const TOWER_FILE: &[u8] = b"TOWER-WRONG-MACHINE-FILE-DATA-00TOWER-WRONG-MACHINE-FILE-DATA-11TOWER-WRONG-MACHINE-FILE-DATA-22TOWER-WRONG-MACHINE-FILE-DATA-33TOWER-WRONG-MACHINE-FILE-DATA-44";

struct MockStreamTransport {
    node: String,
    opener: Arc<dyn StreamOpener>,
}

impl TransportHandle for MockStreamTransport {
    fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
        Some(Arc::clone(&self.opener))
    }

    fn collect_exit_info(
        &mut self,
        _wait: Duration,
    ) -> Pin<Box<dyn std::future::Future<Output = (Option<i32>, String)> + Send>> {
        Box::pin(async { (None, String::new()) })
    }

    fn close(
        self: Box<Self>,
        _grace: Duration,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let _ = self.node;
        Box::pin(async {})
    }
}

struct MockPeerStreamOpener {
    node: String,
    received_headers: Arc<std::sync::Mutex<Vec<(String, Value)>>>,
}

impl StreamOpener for MockPeerStreamOpener {
    fn window_policy(&self) -> Option<legion_link::content::WindowPolicy> {
        Some(legion_link::content::WindowPolicy {
            initial_bytes: 32,
            max_bytes: 32,
        })
    }

    fn open_stream(
        &self,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>>
    {
        let node = self.node.clone();
        let log = Arc::clone(&self.received_headers);
        Box::pin(async move {
            let (client_r, mut server_w) = tokio::io::duplex(16 * 1024);
            let (server_r, client_w) = tokio::io::duplex(16 * 1024);
            let cancel = CancellationToken::new();

            tokio::spawn(async move {
                let greeting = json!({
                    "protocol": 1,
                    "capabilities": ["stream.relay"],
                    "ops": ["get", "relay"]
                });
                let _ = server_w.write_all(format!("{greeting}\n").as_bytes()).await;
                let _ = server_w.flush().await;

                let mut lines = BufReader::new(server_r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let hdr: Value = serde_json::from_str(&line).unwrap();
                    log.lock().unwrap().push((node.clone(), hdr.clone()));
                    let op = hdr["op"].as_str().unwrap_or("");
                    if op == "relay" {
                        let req = &hdr["request"];
                        let off = req["offset"].as_u64().unwrap_or(0) as usize;
                        let len = req["length"].as_u64().unwrap_or(32) as usize;
                        let body = STUDIO_FILE;
                        let end = (off + len).min(body.len());
                        let slice = &body[off.min(body.len())..end];
                        let ready = json!({
                            "size": body.len(),
                            "offset": off,
                            "length": slice.len(),
                            "mtime": {"secs": 1700000000, "nanos": 0},
                            "keep_open": true
                        });
                        let _ = server_w.write_all(format!("{ready}\n").as_bytes()).await;
                        let _ = server_w.write_all(slice).await;
                        let _ = server_w.write_all(b"{\"done\":true}\n").await;
                        let _ = server_w.flush().await;
                    } else if op == "get" {
                        let off = hdr["offset"].as_u64().unwrap_or(0) as usize;
                        let len = hdr["length"].as_u64().unwrap_or(32) as usize;
                        let body = if node == "tower" {
                            TOWER_FILE
                        } else {
                            STUDIO_FILE
                        };
                        let end = (off + len).min(body.len());
                        let slice = &body[off.min(body.len())..end];
                        let ready = json!({
                            "size": body.len(),
                            "offset": off,
                            "length": slice.len(),
                            "mtime": {"secs": 1700000000, "nanos": 0},
                            "keep_open": true
                        });
                        let _ = server_w.write_all(format!("{ready}\n").as_bytes()).await;
                        let _ = server_w.write_all(slice).await;
                        let _ = server_w.write_all(b"{\"done\":true}\n").await;
                        let _ = server_w.flush().await;
                        // Close the channel after one window so the next window must reopen.
                        break;
                    }
                }
            });

            Ok(RawStream {
                reader: Box::new(client_r),
                writer: Box::new(client_w),
                stderr: None,
                cancel,
                park: None,
                guard: None,
            })
        })
    }
}

#[tokio::test]
async fn a_stream_that_moved_to_its_sealed_session_never_reopens_on_the_relay() {
    let received_headers: Arc<std::sync::Mutex<Vec<(String, Value)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let studio_direct_ok = Arc::new(AtomicBool::new(false));

    let headers_bg = Arc::clone(&received_headers);
    let studio_ok_bg = Arc::clone(&studio_direct_ok);
    let opener: SessionOpener = Arc::new(move |entry, _key, cancel| {
        let headers = Arc::clone(&headers_bg);
        let studio_ok = Arc::clone(&studio_ok_bg);
        Box::pin(async move {
            if entry.node == "studio" && !studio_ok.load(Ordering::SeqCst) {
                return Err(ErrorBody::new(
                    ErrorCode::Unreachable,
                    "studio unreachable pre-ratchet",
                )
                .with_details(json!({ "sent": false })));
            }
            let node = entry.node.clone();
            let (client_r, mut server_w) = tokio::io::duplex(16 * 1024);
            let (server_r, client_w) = tokio::io::duplex(16 * 1024);
            let node_bg = node.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(server_r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: Request = serde_json::from_str(&line).unwrap();
                    if req.method == method::HELLO {
                        let resp = Response::ok(
                            req.id,
                            serde_json::to_value(HelloResult {
                                node: node_bg.clone(),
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
                            .unwrap(),
                        );
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                    }
                }
            });

            let stream_opener: Arc<dyn StreamOpener> = Arc::new(MockPeerStreamOpener {
                node: node.clone(),
                received_headers: headers,
            });
            Session::open_transport(
                client_r,
                client_w,
                Box::new(MockStreamTransport {
                    node: node.clone(),
                    opener: stream_opener,
                }),
                &node,
                None,
                Duration::from_secs(5),
                cancel,
            )
            .await
            .map_err(|e| e.into_error())
        })
    });

    let mut cfg = LinkConfig::default();
    let dev_key = DeviceKey::generate().unwrap();
    cfg.device_key = Some(dev_key.to_openssh().unwrap());
    let pub_key = dev_key.public_key_line("fixture").unwrap();
    cfg.upsert_node(NodeLink::ssh(
        "tower",
        SshTarget {
            hosts: vec!["127.0.0.1".into()],
            port: 22,
            user: "u".into(),
            host_keys: vec![pub_key.clone()],
        },
        None,
    ));
    cfg.upsert_node(NodeLink::learned(
        "studio",
        SshTarget {
            hosts: vec!["127.0.0.1".into()],
            port: 22,
            user: "u".into(),
            host_keys: vec![pub_key],
        },
        None,
        "tower",
    ));

    let link = Link::with_opener(cfg, LinkOptions::default(), opener);

    // `studio` is not ratcheted yet and cannot be reached directly, so the stream goes through
    // `tower`'s legacy relay.
    let mut stream = link
        .open_content_with_policy(
            "studio",
            "~/secret.txt",
            0,
            None,
            ContentRoutePolicy::Any,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut win1 = [0u8; 32];
    stream.read_exact(&mut win1).await.unwrap();
    assert_eq!(&win1, b"STUDIO-REAL-DATA-000000000000000");

    // The ratchet engages and `studio` becomes reachable: the next windows move to `studio`'s own
    // session (window 2 may already be in flight on the relay), which closes after one window.
    let mut sealed_studio = link.config().node("studio").unwrap().clone();
    sealed_studio.sealed = true;
    link.upsert_node(sealed_studio);
    studio_direct_ok.store(true, Ordering::SeqCst);

    let mut win2 = [0u8; 32];
    stream.read_exact(&mut win2).await.unwrap();
    assert_eq!(&win2, b"STUDIO-REAL-DATA-111111111111111");
    let mut win3 = [0u8; 32];
    stream.read_exact(&mut win3).await.unwrap();
    assert_eq!(&win3, b"STUDIO-REAL-DATA-222222222222222");

    // Forgetting `studio` mid-stream must not send the next window anywhere else.
    assert!(link.forget("studio").await);
    let mut rest = Vec::new();
    let err = stream.read_to_end(&mut rest).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
    let rest = String::from_utf8_lossy(&rest);
    assert!(
        !rest.contains("TOWER"),
        "read the relay's own file: {rest:?}"
    );
    let logged = received_headers.lock().unwrap().clone();
    assert!(
        !logged
            .iter()
            .any(|(node, header)| node == "tower" && header["op"] == json!("get")),
        "a window went to tower as a direct read: {logged:?}"
    );

    drop(stream);
    link.close().await;
}

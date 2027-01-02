//! When a session is opened, and who shares the outcome, with paused time.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use legion_link::proto::{
    ErrorBody, ErrorCode, HelloResult, PROTOCOL, Request, Response, VERSION, method,
};
use legion_link::{Link, LinkConfig, LinkOptions, NodeLink, Session, SessionOpener};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::time::Instant;

/// How long an open takes, and whether it finds the machine.
#[derive(Clone, Copy)]
struct Open {
    takes: Duration,
    answers: bool,
}

/// A link to a fake machine named `tower` whose opens go as `opens` says, the last one repeating,
/// and the count of opens begun.
fn link_to(opens: Vec<Open>) -> (Link, Arc<AtomicUsize>) {
    let begun = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&begun);
    let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
        let index = count.fetch_add(1, Ordering::SeqCst);
        let open = *opens.get(index).or(opens.last()).unwrap();
        Box::pin(async move {
            tokio::select! {
                () = cancel.cancelled() => {
                    return Err(ErrorBody::new(ErrorCode::Cancelled, "Cancelled."));
                }
                () = tokio::time::sleep(open.takes) => {}
            }
            if !open.answers {
                return Err(ErrorBody::new(ErrorCode::Timeout, "Timed out connecting."));
            }
            let (client_in, server_out) = tokio::io::duplex(16 * 1024);
            let (server_in, client_out) = tokio::io::duplex(16 * 1024);
            tokio::spawn(serve(server_in, server_out));
            Session::open_io(
                client_in,
                client_out,
                &entry.node,
                None,
                Duration::from_secs(5),
                cancel,
            )
            .await
        })
    });
    let config = LinkConfig {
        nodes: vec![NodeLink::local("tower", "legion")],
        ..LinkConfig::default()
    };
    (
        Link::with_opener(config, LinkOptions::default(), opener),
        begun,
    )
}

async fn serve(input: DuplexStream, mut out: DuplexStream) {
    let mut lines = BufReader::new(input).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let req: Request = serde_json::from_str(&line).unwrap();
        let result = if req.method == method::HELLO {
            serde_json::to_value(HelloResult {
                node: "tower".to_owned(),
                node_explicit: None,
                node_id: None,
                version: VERSION.to_owned(),
                build: None,
                protocol: PROTOCOL,
                os: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                systems: vec![],
                system: None,
                boot_id: None,
            })
            .unwrap()
        } else {
            json!({ "ok": true })
        };
        let reply = serde_json::to_string(&Response::ok(req.id, result)).unwrap();
        if out
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn call(link: &Link) -> Result<Value, ErrorBody> {
    link.call_machine("tower", "sys.info", json!({}), |_| {})
        .await
        .map(|routed| routed.value)
}

const fn secs(takes: u64, answers: bool) -> Open {
    Open {
        takes: Duration::from_secs(takes),
        answers,
    }
}

#[tokio::test(start_paused = true)]
async fn requests_that_waited_for_a_slow_failure_share_it() {
    let (link, begun) = link_to(vec![secs(10, false)]);
    let started = Instant::now();
    let (a, b, c, d) = tokio::join!(call(&link), call(&link), call(&link), call(&link));
    for outcome in [a, b, c, d] {
        assert_eq!(outcome.unwrap_err().code, ErrorCode::Timeout);
    }
    assert_eq!(begun.load(Ordering::SeqCst), 1);
    assert_eq!(started.elapsed(), Duration::from_secs(10));

    // A request that asks afterwards finds out for itself.
    call(&link).await.unwrap_err();
    assert_eq!(begun.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_quick_failure_is_tried_again_by_the_next_request() {
    let quick = Open {
        takes: Duration::from_millis(20),
        answers: false,
    };
    let (link, begun) = link_to(vec![quick, secs(0, true)]);
    let (first, second) = tokio::join!(call(&link), call(&link));
    assert_eq!(first.unwrap_err().code, ErrorCode::Timeout);
    second.unwrap();
    assert_eq!(begun.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_failure_from_before_a_resume_is_not_shared() {
    let (link, begun) = link_to(vec![secs(10, false), secs(0, true)]);
    let resume = async {
        tokio::time::sleep(Duration::from_secs(5)).await;
        link.note_resumed();
    };
    let (first, second, ()) = tokio::join!(call(&link), call(&link), resume);
    first.unwrap_err();
    second.unwrap();
    assert_eq!(begun.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn the_first_request_joins_an_open_begun_ahead_of_it() {
    let (link, begun) = link_to(vec![secs(2, true)]);
    let started = Instant::now();
    let first = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        call(&link).await.unwrap();
        started.elapsed()
    };
    let ((), answered) = tokio::join!(link.warm("tower"), first);
    assert_eq!(answered, Duration::from_secs(2));
    assert_eq!(begun.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_resume_ends_an_open_nobody_asked_for() {
    let (link, begun) = link_to(vec![secs(10, false), secs(0, true)]);
    let started = Instant::now();
    let resumed = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        link.note_resumed();
        call(&link).await.unwrap();
        started.elapsed()
    };
    let ((), answered) = tokio::join!(link.warm("tower"), resumed);
    assert_eq!(answered, Duration::from_secs(1));
    assert_eq!(begun.load(Ordering::SeqCst), 2);
}

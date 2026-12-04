//! Deadlines that tell a slow peer from a process that was asleep.
//!
//! A phone app is frozen while it sits in the background, and the monotonic clock keeps running
//! meanwhile. A request that was waiting for its reply when the app was frozen finds its deadline
//! long gone when the app comes back, and fails at once although the reply may already be waiting
//! in the socket, queued behind the tasks that have to carry it in. [`timeout`] notices a deadline
//! that fired well after it was due, which only happens when this process did not run, and gives
//! the wait a short grace instead of failing outright. If that is not enough either, the error says
//! so ([`mark_slept`]) and the request may be retried on a fresh connection: whatever this process
//! had open before it slept may have been dropped by the operating system or the network meanwhile.

use std::future::Future;
use std::time::Duration;

use legion_proto::ErrorBody;
use serde_json::{Value, json};
use tokio::time::Instant;

/// How much later than due a deadline has to fire before it counts as slept through rather than
/// merely reached. A busy runtime delays timers by milliseconds; only a frozen process delays them
/// by seconds.
pub(crate) const LATE_DEADLINE: Duration = Duration::from_secs(2);

/// How long a wait whose deadline was slept through keeps waiting, for a reply that arrived while
/// this process was frozen and still has to be read in.
pub(crate) const SLEPT_GRACE: Duration = Duration::from_secs(2);

/// Error `details` key set to `true` on a local timeout whose deadline this process slept through.
/// Never trusted from a peer: [`crate::strip_remote_sent`] removes it from every remote error.
pub(crate) const DETAIL_SLEPT: &str = "slept";

/// A [`timeout`] that ran out, saying whether this process slept through the deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Elapsed {
    /// `true` when the deadline fired late enough that this process cannot have been running, and
    /// the grace that followed ran out too.
    pub slept: bool,
}

/// Like [`tokio::time::timeout`], except that a deadline which fires [`LATE_DEADLINE`] or more
/// after it was due grants `fut` another [`SLEPT_GRACE`] before giving up. Starts no timer beyond
/// the ones it waits on, so it costs nothing once `fut` finishes.
pub(crate) async fn timeout<F: Future>(limit: Duration, fut: F) -> Result<F::Output, Elapsed> {
    let deadline = Instant::now() + limit;
    tokio::pin!(fut);
    tokio::select! {
        biased;
        out = &mut fut => return Ok(out),
        () = tokio::time::sleep_until(deadline) => {}
    }
    if Instant::now().saturating_duration_since(deadline) < LATE_DEADLINE {
        return Err(Elapsed { slept: false });
    }
    tokio::time::timeout(SLEPT_GRACE, fut)
        .await
        .map_err(|_| Elapsed { slept: true })
}

/// Marks `err`, a timeout raised on this device, as one whose deadline this process slept
/// through, so the caller knows a retry on a fresh connection may well succeed.
pub(crate) fn mark_slept(mut err: ErrorBody) -> ErrorBody {
    let mut details = err.details.take().unwrap_or_else(|| json!({}));
    if let Some(obj) = details.as_object_mut() {
        obj.insert(DETAIL_SLEPT.to_owned(), Value::Bool(true));
        err.details = Some(details);
    } else {
        err.details = Some(json!({ DETAIL_SLEPT: true, "detail": details }));
    }
    err
}

/// Returns `true` when `err` carries the [`mark_slept`] marker.
pub(crate) fn is_slept(err: &ErrorBody) -> bool {
    err.details
        .as_ref()
        .and_then(|d| d.get(DETAIL_SLEPT))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Removes the [`mark_slept`] marker, dropping `details` when nothing else is left in it.
pub(crate) fn clear_slept(mut err: ErrorBody) -> ErrorBody {
    if let Some(Value::Object(ref mut obj)) = err.details {
        obj.remove(DETAIL_SLEPT);
        if obj.is_empty() {
            err.details = None;
        }
    }
    err
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use legion_proto::ErrorCode;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn reply_within_the_limit_is_returned() {
        let out = timeout(Duration::from_secs(10), async {
            tokio::time::sleep(Duration::from_secs(9)).await;
            7
        })
        .await;
        assert_eq!(out, Ok(7));
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_reached_on_time_fails_without_grace() {
        let started = Instant::now();
        let out = timeout(Duration::from_secs(10), std::future::pending::<()>()).await;
        assert_eq!(out, Err(Elapsed { slept: false }));
        assert_eq!(started.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_slept_through_waits_for_a_reply_that_arrives_on_resume() {
        let (tx, rx) = tokio::sync::oneshot::channel::<u32>();
        let (plain_tx, plain_rx) = tokio::sync::oneshot::channel::<u32>();
        let waiter = tokio::spawn(timeout(Duration::from_secs(10), rx));
        let plain = tokio::spawn(tokio::time::timeout(Duration::from_secs(10), plain_rx));
        tokio::task::yield_now().await;

        // The process is frozen for 40 s: nothing runs, then the deadline is long gone on resume
        // and the reply comes in only after the timer has already fired.
        tokio::time::advance(Duration::from_secs(40)).await;
        tokio::task::yield_now().await;
        assert!(
            plain.is_finished(),
            "control: a plain timeout fails before the reply is read in"
        );
        assert!(
            !waiter.is_finished(),
            "a slept-through deadline must not fail at once"
        );
        tx.send(5).unwrap();
        let _ = plain_tx.send(5);

        assert!(plain.await.unwrap().is_err());
        assert_eq!(waiter.await.unwrap().map(Result::unwrap), Ok(5));
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_slept_through_still_fails_when_nothing_answers() {
        let waiter = tokio::spawn(timeout(
            Duration::from_secs(10),
            std::future::pending::<()>(),
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(40)).await;
        let resumed = Instant::now();
        assert_eq!(waiter.await.unwrap(), Err(Elapsed { slept: true }));
        assert_eq!(resumed.elapsed(), SLEPT_GRACE);
    }

    #[test]
    fn slept_marker_round_trips_and_keeps_other_details() {
        let plain = ErrorBody::new(ErrorCode::Timeout, "Timed out.");
        assert!(!is_slept(&plain));
        let marked = mark_slept(plain);
        assert!(is_slept(&marked));
        assert_eq!(clear_slept(marked).details, None);

        let detailed = ErrorBody::new(ErrorCode::Timeout, "Timed out.")
            .with_details(json!({ "reason": "timeout" }));
        let marked = mark_slept(detailed);
        assert!(is_slept(&marked));
        assert_eq!(
            clear_slept(marked).details,
            Some(json!({ "reason": "timeout" }))
        );
    }

    #[test]
    fn slept_marker_from_a_peer_is_not_trusted() {
        let spoofed = crate::decode_remote_error(
            &json!({
                "code": "timeout",
                "message": "Timed out.",
                "details": { "slept": true, "extra": 1 }
            }),
            "tower",
        );
        assert!(!is_slept(&spoofed));
        assert_eq!(spoofed.details, Some(json!({ "extra": 1 })));
    }
}

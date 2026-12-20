//! Deadlines that tell a slow peer from a process that was asleep.
//!
//! A phone app is frozen while it sits in the background, and the monotonic clock keeps running
//! meanwhile. A request that was waiting for its reply when the app was frozen finds its deadline
//! long gone when the app comes back, and fails at once although the reply may already be waiting
//! in the socket, queued behind the tasks that have to carry it in. [`timeout`] notices a deadline
//! that fired well after it was due, which only happens when this process did not run, and gives
//! the wait a short grace instead of failing outright. If that is not enough either, the wait says
//! so ([`note_slept`]) to whoever [`watch`]es it, which may then retry on a fresh connection:
//! whatever this process had open before it slept may have been dropped meanwhile.
//!
//! That signal never travels inside an error. It lives in a task-local slot that only [`watch`]
//! sets up, so nothing a peer sends can raise it and nothing of it can reach a caller.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::Instant;

/// How much later than due a deadline has to fire before it counts as slept through rather than
/// merely reached. A busy runtime delays timers by milliseconds; only a frozen process delays them
/// by seconds.
pub(crate) const LATE_DEADLINE: Duration = Duration::from_secs(2);

/// How long a wait whose deadline was slept through keeps waiting, for a reply that arrived while
/// this process was frozen and still has to be read in.
pub(crate) const SLEPT_GRACE: Duration = Duration::from_secs(2);

tokio::task_local! {
    /// Raised by [`note_slept`] inside a [`watch`].
    static SLEPT: Arc<AtomicBool>;
}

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

/// Runs `fut` and says whether a wait inside it gave up on a deadline this process slept through
/// ([`note_slept`]). Only waits polled by `fut` itself count, not tasks it spawns.
pub(crate) async fn watch<F: Future>(fut: F) -> (F::Output, bool) {
    let slept = Arc::new(AtomicBool::new(false));
    let out = SLEPT.scope(Arc::clone(&slept), fut).await;
    (out, slept.load(Ordering::Acquire))
}

/// Tells the enclosing [`watch`], if any, that a wait gave up on a deadline this process slept
/// through. Does nothing outside one.
pub(crate) fn note_slept() {
    let _ = SLEPT.try_with(|slept| slept.store(true, Ordering::Release));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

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

    #[tokio::test]
    async fn watch_reports_a_slept_wait_and_nothing_else() {
        assert_eq!(watch(async { 1 }).await, (1, false));
        assert_eq!(
            watch(async {
                note_slept();
                2
            })
            .await,
            (2, true)
        );
        // Outside a watch there is nobody to tell, and a later watch starts clean.
        note_slept();
        assert_eq!(watch(async { 3 }).await, (3, false));
    }

    #[tokio::test]
    async fn watch_does_not_hear_spawned_tasks() {
        let (out, slept) = watch(async {
            tokio::spawn(async { note_slept() }).await.unwrap();
        })
        .await;
        assert_eq!(out, ());
        assert!(!slept);
    }
}

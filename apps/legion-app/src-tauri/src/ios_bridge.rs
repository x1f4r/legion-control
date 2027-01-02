//! Calls into the Swift half of the app on iOS and iPadOS (`gen/apple/Sources/legion-app`).
//!
//! Every call carries an id and is answered once. Events are what Swift says unasked. The strings
//! cross in `legion_os::ios_bridge`, which holds the only `unsafe` code this needs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::backend::{AppError, ErrorCode};
use crate::transfers::share::share_no_space_error;

type Answer = Result<Value, AppError>;

/// Calls that Swift has not answered yet.
#[derive(Default)]
struct Calls {
    next_id: AtomicU64,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
}

impl Calls {
    fn lock(&self) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<Answer>>> {
        self.waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn start(&self, method: &str, params: &Value) -> (u64, String, oneshot::Receiver<Answer>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        self.lock().insert(id, tx);
        let message = json!({ "id": id, "method": method, "params": params }).to_string();
        (id, message, rx)
    }

    /// Settles the call a message answers, or returns the event it is.
    fn take(&self, message: &str) -> Option<Value> {
        let message: Value = serde_json::from_str(message).ok()?;
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            return message.get("event").is_some().then_some(message);
        };
        if let Some(tx) = self.lock().remove(&id) {
            let _ = tx.send(match message.get("error").and_then(Value::as_str) {
                Some(text) => Err(error(
                    message.get("errorCode").and_then(Value::as_str),
                    text.to_owned(),
                )),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            });
        }
        None
    }
}

fn error(code: Option<&str>, text: String) -> AppError {
    let code = match code {
        Some("denied") => ErrorCode::Denied,
        Some("cancelled") => ErrorCode::Cancelled,
        Some("not_found") => ErrorCode::NotFound,
        Some("unsupported") => ErrorCode::Unsupported,
        Some("no_space") => return share_no_space_error(text),
        _ => ErrorCode::Failed,
    };
    AppError::new(code, text)
}

static CALLS: std::sync::LazyLock<Calls> = std::sync::LazyLock::new(Calls::default);

/// Whether the network costs nothing extra, as Swift last said. False on cellular and personal
/// hotspots, and until Swift has said anything.
#[derive(Default)]
pub struct Unmetered(AtomicBool);

impl Unmetered {
    pub fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Takes in a `network_changed` event and returns what it says.
    pub fn hear(&self, event: &Value) -> bool {
        let unmetered = event["unmetered"] == true;
        self.0.store(unmetered, Ordering::Release);
        unmetered
    }
}

/// Asks Swift to do `method` and waits for its answer, however long a person takes over it.
#[cfg(target_os = "ios")]
pub async fn call(method: &str, params: Value) -> Answer {
    let (id, message, answer) = CALLS.start(method, &params);
    if !legion_os::ios_bridge::send(&message) {
        CALLS.lock().remove(&id);
        return Err(unavailable());
    }
    answer.await.unwrap_or_else(|_| Err(unavailable()))
}

/// Tells Swift to do `method` without waiting. Swift has it when this returns.
#[cfg(target_os = "ios")]
pub fn tell(method: &str, params: Value) {
    let (id, message, _) = CALLS.start(method, &params);
    CALLS.lock().remove(&id);
    legion_os::ios_bridge::send(&message);
}

/// Sets what hears the events Swift sends, by name and with the whole message.
#[cfg(target_os = "ios")]
pub fn on_event(listener: impl Fn(&str, &Value) + Send + Sync + 'static) {
    legion_os::ios_bridge::listen(move |message| {
        if let Some(event) = CALLS.take(message) {
            listener(
                event.get("event").and_then(Value::as_str).unwrap_or(""),
                &event,
            );
        }
    });
}

#[cfg(target_os = "ios")]
fn unavailable() -> AppError {
    AppError::new(
        ErrorCode::Internal,
        "The native side of Legion did not answer.",
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_network_counts_as_metered_until_swift_says_otherwise() {
        let network = Unmetered::default();
        assert!(!network.get(), "nothing said yet");
        assert!(network.hear(&json!({ "event": "network_changed", "unmetered": true })));
        assert!(network.get());
        assert!(!network.hear(&json!({ "event": "network_changed", "unmetered": false })));
        assert!(!network.get());
        assert!(!network.hear(&json!({ "event": "network_changed" })));
    }

    #[test]
    fn answers_reach_their_call_and_events_pass_through() {
        let calls = &*CALLS;
        let (first, message, mut first_rx) =
            calls.start("pickUploadFiles", &json!({ "dir": "/d" }));
        let (second, _, mut second_rx) = calls.start("scanCode", &json!({}));
        let sent: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(sent["id"], first);
        assert_eq!(sent["method"], "pickUploadFiles");
        assert_eq!(sent["params"]["dir"], "/d");

        let refused = json!({ "id": second, "error": "No.", "errorCode": "denied" }).to_string();
        assert!(calls.take(&refused).is_none());
        let err = second_rx.try_recv().unwrap().unwrap_err();
        assert_eq!((err.code, err.message.as_str()), (ErrorCode::Denied, "No."));
        assert!(first_rx.try_recv().is_err(), "the other call still waits");

        let done = json!({ "id": first, "result": { "files": [] } }).to_string();
        assert!(calls.take(&done).is_none());
        assert_eq!(first_rx.try_recv().unwrap().unwrap()["files"], json!([]));
        assert!(
            calls.take(&done).is_none(),
            "a second answer changes nothing"
        );

        let event = calls.take(r#"{"event":"share_received"}"#).unwrap();
        assert_eq!(event["event"], "share_received");
        assert!(calls.take("not json").is_none());
        assert!(calls.take(r#"{"other":1}"#).is_none());
        assert!(calls.lock().is_empty());
    }
}

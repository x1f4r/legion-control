//! The line between the app's Rust and Swift halves on iOS and iPadOS, isolated behind a safe API
//! so `legion-app` keeps `#![forbid(unsafe_code)]`.
//!
//! Both halves are one process. Swift connects once, before Rust starts, and hands over the
//! function that takes Rust's messages. A message either way is one JSON text, copied by whoever
//! receives it before the call returns, so neither side ever holds the other's memory.

use std::ffi::{CStr, CString, c_char};
use std::sync::OnceLock;

/// Takes one NUL-terminated UTF-8 message and copies what it keeps.
type Deliver = extern "C" fn(*const c_char);
type Listener = Box<dyn Fn(&str) + Send + Sync>;

static TO_SWIFT: OnceLock<Deliver> = OnceLock::new();
static FROM_SWIFT: OnceLock<Listener> = OnceLock::new();

/// Sets what takes the messages Swift sends. Only the first listener counts.
pub fn listen(listener: impl Fn(&str) + Send + Sync + 'static) {
    let _ = FROM_SWIFT.set(Box::new(listener));
}

/// Hands `message` to Swift. Returns false when Swift never connected or the message holds a NUL.
pub fn send(message: &str) -> bool {
    let (Some(deliver), Ok(text)) = (TO_SWIFT.get(), CString::new(message)) else {
        return false;
    };
    deliver(text.as_ptr());
    true
}

/// Called by Swift before the app starts, with the function that takes Rust's messages.
#[allow(unsafe_code)]
// SAFETY: the name is unique to this crate, so no other symbol is replaced.
#[unsafe(no_mangle)]
pub extern "C" fn legion_ios_bridge_connect(deliver: Deliver) {
    let _ = TO_SWIFT.set(deliver);
}

/// Called by Swift with a message for Rust.
///
/// # Safety
///
/// `message` is null or points to a NUL-terminated string that stays valid during the call.
#[allow(unsafe_code)]
// SAFETY: the name is unique to this crate, so no other symbol is replaced.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn legion_ios_bridge_receive(message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: not null, and the caller keeps the NUL-terminated string alive during the call.
    let text = unsafe { CStr::from_ptr(message) };
    if let (Ok(text), Some(listener)) = (text.to_str(), FROM_SWIFT.get()) {
        // A panic must not unwind into Swift.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(text)));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static SENT: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static HEARD: Mutex<Vec<String>> = Mutex::new(Vec::new());

    #[allow(unsafe_code)]
    extern "C" fn deliver(message: *const c_char) {
        // SAFETY: `send` passes a live `CString`.
        let text = unsafe { CStr::from_ptr(message) };
        if let (Ok(text), Ok(mut sent)) = (text.to_str(), SENT.lock()) {
            sent.push(text.to_owned());
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn messages_cross_both_ways_and_a_panic_stays_inside() {
        assert!(!send("nobody listens yet"));
        legion_ios_bridge_connect(deliver);
        assert!(send("für Swift"));
        assert!(!send("cut\0short"));
        assert_eq!(*SENT.lock().unwrap(), ["für Swift"]);

        listen(|text| {
            if text == "panic" {
                std::panic::panic_any("simulated listener failure");
            }
            HEARD.lock().unwrap().push(text.to_owned());
        });
        for message in ["panic", "for Rust"] {
            let text = CString::new(message).unwrap();
            // SAFETY: `text` lives past the call.
            unsafe { legion_ios_bridge_receive(text.as_ptr()) };
        }
        // SAFETY: null is allowed.
        unsafe { legion_ios_bridge_receive(std::ptr::null()) };
        assert_eq!(*HEARD.lock().unwrap(), ["for Rust"]);
    }
}

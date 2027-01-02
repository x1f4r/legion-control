//! System notifications of the desktop app.
//!
//! What ends while the person is looking at Legion is already on screen, so only news for someone
//! who is elsewhere is posted.

use tauri::{AppHandle, Manager};

/// True when the main window is in front and has the keyboard.
fn in_front(app: &AppHandle) -> bool {
    app.get_webview_window("main").is_some_and(|window| {
        window.is_visible().unwrap_or(false) && window.is_focused().unwrap_or(false)
    })
}

/// Posts a notification unless the person is looking at Legion. Returns whether it was posted.
pub(crate) fn when_away(app: &AppHandle, title: &str, body: &str) -> bool {
    if in_front(app) {
        return false;
    }
    post(app, title, body);
    true
}

/// Posts a notification with the means of the system. Best effort: a system without them, or one
/// told to keep quiet, shows nothing.
pub(crate) fn post(app: &AppHandle, title: &str, body: &str) {
    #[cfg(debug_assertions)]
    println!("legion-app: notification: {title}: {body}");
    let app = app.clone();
    let title = title.to_owned();
    let body = body.to_owned();
    std::thread::spawn(move || {
        #[cfg(target_os = "linux")]
        if linux(&title, &body).unwrap_or(false) {
            open_legion(&app);
        }
        #[cfg(target_os = "macos")]
        {
            let _ = &app;
            let _ = std::process::Command::new("osascript")
                .args([
                    "-e",
                    "on run argv",
                    "-e",
                    "display notification (item 2 of argv) with title (item 1 of argv)",
                    "-e",
                    "end run",
                    "--",
                    &title,
                    &body,
                ])
                .status();
        }
        #[cfg(target_os = "windows")]
        {
            // The installer gives the Start menu shortcut the bundle identifier.
            let id = app.config().identifier.clone();
            let _ = legion_os::toast::show(&id, &title, &body, move || open_legion(&app));
        }
    });
}

/// What a click on a notification does.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn open_legion(app: &AppHandle) {
    let window = app.clone();
    let _ = app.run_on_main_thread(move || crate::show_main_window(&window));
}

/// Posts over the session bus and waits until the notification is gone. True when it was clicked.
#[cfg(target_os = "linux")]
fn linux(title: &str, body: &str) -> zbus::Result<bool> {
    use std::collections::HashMap;
    use zbus::zvariant::Value;

    let conn = zbus::blocking::Connection::session()?;
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )?;
    let signals = proxy.receive_all_signals()?;
    let hints = HashMap::from([("desktop-entry", Value::from("legion-app"))]);
    let id: u32 = proxy.call(
        "Notify",
        &(
            "Legion",
            0_u32,
            "legion-app",
            title,
            escape_markup(body),
            ["default", "Open Legion"].as_slice(),
            hints,
            -1_i32,
        ),
    )?;
    for signal in signals {
        let header = signal.header();
        match header.member().map(|member| member.as_str()) {
            Some("ActionInvoked") => {
                let (of, _): (u32, String) = signal.body().deserialize()?;
                if of == id {
                    return Ok(true);
                }
            }
            Some("NotificationClosed") => {
                let (of, _): (u32, u32) = signal.body().deserialize()?;
                if of == id {
                    return Ok(false);
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

/// The body of a Linux notification may carry markup; file and machine names may not.
#[cfg(any(target_os = "linux", test))]
fn escape_markup(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Lets the page report something that ended, such as a job on a machine.
#[tauri::command]
pub(crate) fn notify(app: AppHandle, title: String, body: String) -> bool {
    let short = |text: &str| text.chars().take(200).collect::<String>();
    when_away(&app, &short(&title), &short(&body))
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_are_not_read_as_markup() {
        assert_eq!(
            super::escape_markup("<b>a&b</b>"),
            "&lt;b&gt;a&amp;b&lt;/b&gt;"
        );
    }
}

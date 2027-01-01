//! What a Linux desktop needs from the app that the other systems get from their web view or from
//! the package: its name, a page that comes back after a crash, and the title bar of the AppImage.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use webkit2gtk::{WebProcessTerminationReason, WebView, WebViewExt};

/// How many crashes within [`CRASH_WINDOW`] are answered with a new page. After that the page is
/// left alone, so that a page that crashes at once cannot keep the computer busy.
const MAX_RELOADS: usize = 3;
const CRASH_WINDOW: Duration = Duration::from_secs(60);

/// What GTK shows when no desktop says otherwise.
const ALL_BUTTONS: &str = "menu:minimize,maximize,close";

/// Gives the app the name that media controls and the volume mixer show. Without it WebKit uses the
/// name of the program file. Has to run before the first web view.
pub fn set_name() {
    gtk::glib::set_application_name("Legion");
}

/// Lets an AppImage follow the desktop from light to dark and back. Its start script fixes the
/// colours of the moment in `GTK_THEME`, and WebKit then keeps a page that started dark dark. Has to
/// run before GTK starts and before there is a second thread. `APPIMAGE_GTK_THEME` still decides.
pub fn free_theme() {
    if std::env::var_os("APPDIR").is_some() && std::env::var_os("APPIMAGE_GTK_THEME").is_none() {
        gtk::glib::unsetenv("GTK_THEME");
    }
}

/// What to do after a crash.
#[derive(Debug, PartialEq, Eq)]
enum Recovery {
    /// Load the page that was open.
    SamePage,
    /// Load the start page: the page that was open crashed again.
    StartPage,
    GiveUp,
}

/// Remembers the recent crashes of one web view.
#[derive(Default)]
struct Crashes(Vec<Instant>);

impl Crashes {
    fn next(&mut self, now: Instant) -> Recovery {
        self.0
            .retain(|then| now.saturating_duration_since(*then) < CRASH_WINDOW);
        if self.0.len() >= MAX_RELOADS {
            return Recovery::GiveUp;
        }
        self.0.push(now);
        if self.0.len() == 1 {
            Recovery::SamePage
        } else {
            Recovery::StartPage
        }
    }
}

/// Loads the page again when its process dies. WebKitGTK would leave a window that shows the last
/// picture and answers nothing.
pub fn recover_from_crashes(webview: &WebView) {
    let crashes = Mutex::new(Crashes::default());
    webview.connect_web_process_terminated(move |webview, reason| {
        if reason == WebProcessTerminationReason::TerminatedByApi {
            return;
        }
        let recovery = crashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .next(Instant::now());
        eprintln!("legion-app: the page stopped ({reason:?}), {recovery:?}");
        match recovery {
            Recovery::SamePage => webview.reload(),
            Recovery::StartPage => {
                if let Some(uri) = webview.uri() {
                    webview.load_uri(without_fragment(&uri));
                }
            }
            Recovery::GiveUp => {}
        }
    });
}

fn without_fragment(uri: &str) -> &str {
    uri.split_once('#').map_or(uri, |(page, _)| page)
}

/// In an AppImage, gives the title bar GTK's own style and the buttons that the desktop uses. The
/// image brings the plain settings of GNOME, which only have a close button, and cannot see those
/// of the distribution. The answer comes from the desktop portal, in its own time.
pub fn match_title_bar() {
    if std::env::var_os("APPDIR").is_none() {
        return;
    }
    // The only theme in the image. One of the desktop's may not fit its GTK.
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_theme_name(Some("Adwaita"));
    }
    let _ = std::thread::Builder::new()
        .name("legion-title-bar".to_owned())
        .spawn(|| {
            let layout = desktop_button_layout().unwrap_or_else(|| ALL_BUTTONS.to_owned());
            gtk::glib::idle_add_once(move || {
                if let Some(settings) = gtk::Settings::default() {
                    settings.set_gtk_decoration_layout(Some(&layout));
                }
            });
        });
}

fn desktop_button_layout() -> Option<String> {
    let reply = zbus::blocking::Connection::session()
        .ok()?
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.Settings"),
            "ReadOne",
            &("org.gnome.desktop.wm.preferences", "button-layout"),
        )
        .ok()?;
    let value: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    String::try_from(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_that_keeps_crashing_is_left_alone() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut crashes = Crashes::default();
        assert_eq!(crashes.next(after(0)), Recovery::SamePage);
        assert_eq!(crashes.next(after(2)), Recovery::StartPage);
        assert_eq!(crashes.next(after(4)), Recovery::StartPage);
        assert_eq!(crashes.next(after(6)), Recovery::GiveUp);
        assert_eq!(crashes.next(after(70)), Recovery::SamePage);
    }

    #[test]
    fn the_start_page_has_no_fragment() {
        assert_eq!(
            without_fragment("tauri://localhost/index.html#/files/tower//srv"),
            "tauri://localhost/index.html"
        );
        assert_eq!(without_fragment("tauri://localhost"), "tauri://localhost");
    }
}

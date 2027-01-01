//! What a Linux desktop needs from the app that the other systems get from their web view or from
//! the package: its name, a page that comes back after a crash, the title bar of the AppImage and
//! the desktop's own window to choose files in.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use webkit2gtk::{WebProcessTerminationReason, WebView, WebViewExt};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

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
            Some(PORTAL),
            PORTAL_PATH,
            Some("org.freedesktop.portal.Settings"),
            "ReadOne",
            &("org.gnome.desktop.wm.preferences", "button-layout"),
        )
        .ok()?;
    let value: OwnedValue = reply.body().deserialize().ok()?;
    String::try_from(value).ok()
}

/// Which files to choose.
pub struct FileQuestion {
    pub title: &'static str,
    pub multiple: bool,
    /// What the files are called, and their MIME types. Everything when missing.
    pub only: Option<(&'static str, &'static [&'static str])>,
}

/// Asks for files in the desktop's own window, which knows its theme, recent files and network
/// places. Empty when the person chose none, and `None` when this desktop has no such window, so
/// that the caller shows the one of GTK.
pub async fn choose_files(question: FileQuestion) -> Option<Vec<PathBuf>> {
    tokio::task::spawn_blocking(move || choose_files_blocking(&question))
        .await
        .ok()?
}

fn choose_files_blocking(question: &FileQuestion) -> Option<Vec<PathBuf>> {
    static ASKED: AtomicU32 = AtomicU32::new(0);

    let conn = zbus::blocking::Connection::session().ok()?;
    let token = format!("legion{}", ASKED.fetch_add(1, Ordering::Relaxed));
    // Listen before asking, or a quick answer is missed.
    let answer = request_path(conn.unique_name()?.as_str(), &token);
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PORTAL)
        .ok()?
        .interface("org.freedesktop.portal.Request")
        .ok()?
        .member("Response")
        .ok()?
        .path(answer)
        .ok()?
        .build();
    let mut answers = zbus::blocking::MessageIterator::for_match_rule(rule, &conn, None).ok()?;

    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("handle_token", Value::from(token.as_str()));
    options.insert("multiple", Value::from(question.multiple));
    if let Some((name, types)) = question.only {
        // The 1 says that what follows is a MIME type and not a pattern.
        let types: Vec<(u32, &str)> = types.iter().map(|kind| (1, *kind)).collect();
        options.insert("filters", Value::from(vec![(name, types)]));
    }
    conn.call_method(
        Some(PORTAL),
        PORTAL_PATH,
        Some("org.freedesktop.portal.FileChooser"),
        "OpenFile",
        &("", question.title, options),
    )
    .ok()?
    .body()
    .deserialize::<OwnedObjectPath>()
    .ok()?;

    let message = answers.next()?.ok()?;
    let (outcome, results): (u32, HashMap<String, OwnedValue>) =
        message.body().deserialize().ok()?;
    match outcome {
        0 => Some(chosen_paths(results)),
        1 => Some(Vec::new()),
        _ => None,
    }
}

/// Where the portal answers a request with this token.
fn request_path(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("{PORTAL_PATH}/request/{sender}/{token}")
}

fn chosen_paths(mut results: HashMap<String, OwnedValue>) -> Vec<PathBuf> {
    results
        .remove("uris")
        .and_then(|uris| Vec::<String>::try_from(uris).ok())
        .unwrap_or_default()
        .iter()
        .filter_map(|uri| tauri::Url::parse(uri).ok()?.to_file_path().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_portal_answers_where_its_documentation_says() {
        assert_eq!(
            request_path(":1.42", "legion0"),
            "/org/freedesktop/portal/desktop/request/1_42/legion0"
        );
    }

    #[test]
    fn chosen_files_are_paths_on_this_computer() -> Result<(), zbus::zvariant::Error> {
        let uris = Value::from(vec!["file:///home/me/a%20b%23.txt", "sftp://nas/srv/c.txt"]);
        let results = HashMap::from([("uris".to_owned(), OwnedValue::try_from(uris)?)]);
        assert_eq!(chosen_paths(results), [PathBuf::from("/home/me/a b#.txt")]);
        assert!(chosen_paths(HashMap::new()).is_empty());
        Ok(())
    }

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

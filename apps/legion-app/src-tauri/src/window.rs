//! The desktop window: its frame, its colours, and the place it had last time.
//!
//! The page owns the theme. It tells the shell which one was chosen and whether that comes out
//! dark, and the shell carries it to everything the page does not draw: the title bar, the window
//! behind the page while it starts or is resized, and the next start, before there is a page to ask.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::window::Color;
use tauri::{AppHandle, Manager, PhysicalPosition, Theme, WebviewWindow, WindowEvent};

use crate::backend::{AppError, ErrorCode};
use crate::commands::{DesktopImmersiveState, read_desktop_fullscreen};

/// `--bg` of the dark theme in `apps/ui/styles.css`.
const DARK_GROUND: (u8, u8, u8) = (0x17, 0x18, 0x1b);
/// `--bg` of the light theme.
const LIGHT_GROUND: (u8, u8, u8) = (0xff, 0xff, 0xff);
/// `--text` of the dark theme.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
const DARK_INK: (u8, u8, u8) = (0xf1, 0xf2, 0xf4);
/// `--text` of the light theme.
#[cfg(any(target_os = "linux", target_os = "windows", test))]
const LIGHT_INK: (u8, u8, u8) = (0x1b, 0x1c, 0x1f);

const FILENAME: &str = "window.json";
/// A move or resize is written down once the window has rested this long.
const SETTLE: Duration = Duration::from_millis(400);

const ZOOM_STEPS: [f64; 7] = [0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75];

/// Runs in the page before anything is drawn: the chosen theme, so that a light page never starts
/// dark, and on macOS the mark that the page reaches under the title bar.
const PAGE_START: &str = r#"(() => {
  const mark = () => {
    const root = document.documentElement;
    if (!root) return false;
    try {
      const { theme } = JSON.parse(localStorage.getItem('legion.settings.v1') || '{}');
      if (theme === 'light' || theme === 'dark') root.dataset.theme = theme;
    } catch {}
    if (OVERLAY) root.dataset.titlebar = 'overlay';
    return true;
  };
  if (mark()) return;
  const wait = new MutationObserver(() => mark() && wait.disconnect());
  wait.observe(document, { childList: true });
})();"#;

/// The theme a person picked in Appearance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeChoice {
    /// Whatever the computer uses.
    #[default]
    System,
    /// Always light.
    Light,
    /// Always dark.
    Dark,
}

impl ThemeChoice {
    fn native(self) -> Option<Theme> {
        match self {
            Self::System => None,
            Self::Light => Some(Theme::Light),
            Self::Dark => Some(Theme::Dark),
        }
    }
}

/// Where the window was when it was last an ordinary window, in physical pixels but for the size,
/// which has to survive a move to a screen with another scale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Place {
    x: i32,
    y: i32,
    width: f64,
    height: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    theme: ThemeChoice,
    /// How the page came out last time.
    dark: bool,
    place: Option<Place>,
    maximized: bool,
    zoom: f64,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::System,
            dark: true,
            place: None,
            maximized: false,
            zoom: 1.0,
        }
    }
}

/// What is known about the main window, kept in `window.json` in the app's data folder.
pub struct WindowMemory {
    file: PathBuf,
    saved: Mutex<Saved>,
    settling: AtomicBool,
}

impl WindowMemory {
    /// Reads what the last run left. A missing or damaged file counts as a first start.
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join(FILENAME);
        let mut saved: Saved = std::fs::read(&file)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        if !ZOOM_STEPS.contains(&saved.zoom) {
            saved.zoom = 1.0;
        }
        Self {
            file,
            saved: Mutex::new(saved),
            settling: AtomicBool::new(false),
        }
    }

    fn get(&self) -> Saved {
        self.saved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Changes what is remembered and writes it when something changed. A full disk only costs the
    /// memory, so a failed write is let go.
    fn update(&self, change: impl FnOnce(&mut Saved)) -> Saved {
        let mut guard = self
            .saved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = guard.clone();
        change(&mut guard);
        if *guard != before
            && let Ok(raw) = serde_json::to_vec(&*guard)
        {
            let part = self.file.with_extension("json.part");
            if std::fs::write(&part, raw).is_ok() {
                let _ = std::fs::rename(&part, &self.file);
            }
        }
        guard.clone()
    }
}

/// One screen, in physical pixels.
#[derive(Clone, Copy, Debug)]
struct Screen {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
}

/// Turns a remembered place into one that exists now: no larger than its screen, and in the middle
/// of the first screen when there is none or its title bar would lie where no screen is, such as
/// after unplugging one. Returns the size in logical and the position in physical pixels.
fn fit(
    place: Option<Place>,
    screens: &[Screen],
    default: (f64, f64),
) -> ((f64, f64), Option<(i32, i32)>) {
    let size = place.map_or(default, |place| (place.width, place.height));
    let grip = |place: &Place, screen: &Screen| {
        let right = place.x.saturating_add((size.0 * screen.scale) as i32);
        let seen = right.min(screen.x + screen.width as i32) - place.x.max(screen.x);
        let top = place.y - screen.y;
        let reachable = top >= 0
            && top <= screen.height as i32 - (48.0 * screen.scale) as i32
            && seen >= (120.0 * screen.scale) as i32;
        reachable.then_some(seen)
    };
    let home = place.and_then(|place| {
        screens
            .iter()
            .filter_map(|screen| Some((grip(&place, screen)?, screen)))
            .max_by_key(|(seen, _)| *seen)
            .map(|(_, screen)| (screen, (place.x, place.y)))
    });
    let Some(room) = home.map(|(screen, _)| screen).or(screens.first()) else {
        return (size, None);
    };
    let fitted = (
        size.0.min(f64::from(room.width) / room.scale),
        size.1.min(f64::from(room.height) / room.scale),
    );
    let middle = |start: i32, length: u32, part: f64| {
        start + ((f64::from(length) - part * room.scale) / 2.0) as i32
    };
    let at = home.map_or_else(
        || {
            (
                middle(room.x, room.width, fitted.0),
                middle(room.y, room.height, fitted.1),
            )
        },
        |(_, at)| at,
    );
    (fitted, Some(at))
}

fn ground(dark: bool) -> Color {
    let (r, g, b) = if dark { DARK_GROUND } else { LIGHT_GROUND };
    Color(r, g, b, 0xff)
}

/// A position on no screen, for a window whose place was never known.
const NOWHERE: (i32, i32) = (-100_000, -100_000);

/// True on a session where the system does not say where a window is, nor lets it choose.
fn placeless() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("GDK_BACKEND").is_none_or(|backend| backend != "x11")
        && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
}

/// Sets what the window needs before it exists. It starts hidden; [`finish`] shows it.
pub(crate) fn prepare<'a>(
    builder: tauri::WebviewWindowBuilder<'a, tauri::Wry, AppHandle>,
    memory: &WindowMemory,
) -> tauri::WebviewWindowBuilder<'a, tauri::Wry, AppHandle> {
    let overlay = cfg!(target_os = "macos");
    let saved = memory.get();
    let choice = saved.theme;
    let builder = builder
        .visible(false)
        .theme(choice.native())
        .background_color(ground(match choice {
            ThemeChoice::System => saved.dark,
            choice => choice == ThemeChoice::Dark,
        }))
        .initialization_script(
            PAGE_START.replace("OVERLAY", if overlay { "true" } else { "false" }),
        );
    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .traffic_light_position(tauri::LogicalPosition::new(
            TRAFFIC_LIGHTS.0,
            TRAFFIC_LIGHTS.1,
        ));
    builder
}

/// Where the close button sits on macOS: in the middle of the 38 px strip `styles.css` keeps free
/// (`--titlebar`), as far from the left edge as from the top, and all three over the 76 px rail.
#[cfg(target_os = "macos")]
const TRAFFIC_LIGHTS: (f64, f64) = (12.0, 21.0);

/// Puts the new window where it was, in its colours, and shows it.
pub(crate) fn finish(window: &WebviewWindow) {
    let Some(memory) = window.try_state::<WindowMemory>() else {
        let _ = window.show();
        return;
    };
    let saved = memory.get();
    let dark = match saved.theme {
        // A Linux session without a theme of its own counts as light to the window and not to the
        // page, so there the page's last word decides.
        ThemeChoice::System => {
            window.theme().is_ok_and(|theme| theme == Theme::Dark)
                || (cfg!(target_os = "linux") && saved.dark)
        }
        choice => choice == ThemeChoice::Dark,
    };
    paint(window, dark);

    let screens: Vec<Screen> = window
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|monitor| {
            let area = monitor.work_area();
            Screen {
                x: area.position.x,
                y: area.position.y,
                width: area.size.width,
                height: area.size.height,
                scale: monitor.scale_factor().max(0.1),
            }
        })
        .collect();
    let default = window
        .config()
        .app
        .windows
        .first()
        .map_or((1080.0, 740.0), |config| (config.width, config.height));
    let (size, at) = fit(saved.place, &screens, default);
    // First onto its screen, in whose scale the size is then taken.
    if let Some((x, y)) = at.filter(|_| !placeless()) {
        let _ = window.set_position(PhysicalPosition::new(x, y));
    }
    let _ = window.set_size(tauri::LogicalSize::new(size.0, size.1));
    if saved.maximized {
        let _ = window.maximize();
    }
    if saved.zoom != 1.0 {
        let _ = window.set_zoom(saved.zoom);
    }
    let _ = window.show();

    let watched = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Resized(_)
        | WindowEvent::Moved(_)
        | WindowEvent::ScaleFactorChanged { .. } => {
            remember_soon(&watched);
            #[cfg(target_os = "macos")]
            sync_title_bar(&watched);
        }
        WindowEvent::ThemeChanged(theme) => {
            if let Some(memory) = watched.try_state::<WindowMemory>()
                && memory.get().theme == ThemeChoice::System
            {
                paint(&watched, *theme == Theme::Dark);
            }
        }
        _ => {}
    });
}

/// Notes the window's place once it has stopped moving. Reading it at rest keeps the steps of a
/// maximise or full-screen animation out.
fn remember_soon(window: &WebviewWindow) {
    let Some(memory) = window.try_state::<WindowMemory>() else {
        return;
    };
    if memory.settling.swap(true, Ordering::AcqRel) {
        return;
    }
    let window = window.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(SETTLE).await;
        let Some(memory) = window.try_state::<WindowMemory>() else {
            return;
        };
        memory.settling.store(false, Ordering::Release);
        // The size comes from GTK on Linux, which answers on its own thread only.
        let here = window.clone();
        let _ = window.run_on_main_thread(move || remember(&here));
    });
}

/// The size to ask for to get this window again, in logical pixels.
fn page_size(window: &WebviewWindow) -> Option<(f64, f64)> {
    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::GtkWindowExt;
        // With a title bar of its own, as on Wayland, the inner size counts that bar and the shadow,
        // and the window would grow by them at every start.
        let (width, height) = window.gtk_window().ok()?.size();
        Some((f64::from(width), f64::from(height)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let scale = window.scale_factor().ok()?;
        let size = window.inner_size().ok()?.to_logical::<f64>(scale);
        Some((size.width, size.height))
    }
}

/// Also true when the desktop took the window to full screen, which Linux tells only the app.
fn is_fullscreen(window: &WebviewWindow) -> Result<bool, AppError> {
    read_desktop_fullscreen(window, &window.state::<DesktopImmersiveState>())
}

fn remember(window: &WebviewWindow) {
    let Some(memory) = window.try_state::<WindowMemory>() else {
        return;
    };
    if window.is_minimized().unwrap_or(true)
        || is_fullscreen(window).unwrap_or(true)
        || !window.is_visible().unwrap_or(false)
    {
        return;
    }
    let maximized = window.is_maximized().unwrap_or(false);
    let place = (!maximized)
        .then(|| {
            let (width, height) = page_size(window)?;
            let (x, y) = if placeless() {
                memory
                    .get()
                    .place
                    .map_or(NOWHERE, |place| (place.x, place.y))
            } else {
                let at = window.outer_position().ok()?;
                (at.x, at.y)
            };
            Some(Place {
                x,
                y,
                width,
                height,
            })
        })
        .flatten();
    memory.update(|saved| {
        saved.maximized = maximized;
        if place.is_some() {
            saved.place = place;
        }
    });
}

/// Gives the frame and the ground behind the page the colours of the theme in use.
fn paint(window: &WebviewWindow, dark: bool) {
    let _ = window.set_background_color(Some(ground(dark)));
    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = window.hwnd() {
        let (ground, ink) = if dark {
            (DARK_GROUND, DARK_INK)
        } else {
            (LIGHT_GROUND, LIGHT_INK)
        };
        legion_os::window_frame::set_caption_colors(hwnd.0 as isize, ground, ink);
    }
    #[cfg(target_os = "linux")]
    {
        let target = window.clone();
        let _ = window.run_on_main_thread(move || paint_header_bar(&target, dark));
    }
}

/// Style of the title bar GTK draws itself, which it does on Wayland where the desktop draws none.
/// Kept to this window, so a file dialog stays the desktop's own.
#[cfg(any(target_os = "linux", test))]
fn header_bar_css(dark: bool) -> String {
    let hex = |(r, g, b): (u8, u8, u8)| format!("#{r:02x}{g:02x}{b:02x}");
    let (ground, ink) = if dark {
        (hex(DARK_GROUND), hex(DARK_INK))
    } else {
        (hex(LIGHT_GROUND), hex(LIGHT_INK))
    };
    format!(
        "window.legion .titlebar, window.legion .titlebar:backdrop {{ \
         background: {ground}; color: {ink}; border: none; box-shadow: none; text-shadow: none; }}"
    )
}

#[cfg(target_os = "linux")]
fn paint_header_bar(window: &WebviewWindow, dark: bool) {
    use gtk::prelude::{CssProviderExt, GtkWindowExt, StyleContextExt, WidgetExt};
    thread_local! {
        static PROVIDER: gtk::CssProvider = gtk::CssProvider::new();
    }
    let Ok(gtk_window) = window.gtk_window() else {
        return;
    };
    PROVIDER.with(|provider| {
        let _ = provider.load_from_data(header_bar_css(dark).as_bytes());
        let context = gtk_window.style_context();
        if !context.has_class("legion") {
            context.add_class("legion");
            if let Some(screen) = GtkWindowExt::screen(&gtk_window) {
                gtk::StyleContext::add_provider_for_screen(
                    &screen,
                    provider,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
            }
        }
    });
}

/// In full screen macOS hides the buttons, so the page gets their room back.
#[cfg(target_os = "macos")]
fn sync_title_bar(window: &WebviewWindow) {
    static BARE: AtomicBool = AtomicBool::new(false);
    let bare = window.is_fullscreen().unwrap_or(false);
    if BARE.swap(bare, Ordering::AcqRel) != bare {
        let _ = window.eval(if bare {
            "delete document.documentElement.dataset.titlebar"
        } else {
            "document.documentElement.dataset.titlebar = 'overlay'"
        });
    }
}

/// Carries the page's theme to the frame. `dark` is how `theme` comes out right now.
#[tauri::command]
pub(crate) fn window_set_theme(
    window: WebviewWindow,
    memory: tauri::State<'_, WindowMemory>,
    theme: ThemeChoice,
    dark: bool,
) {
    let before = memory.get().theme;
    memory.update(|saved| {
        saved.theme = theme;
        saved.dark = dark;
    });
    if before != theme {
        let _ = window.set_theme(theme.native());
    }
    paint(&window, dark);
}

/// The next zoom from `now`: up, down, or back to normal.
fn zoom_step(now: f64, step: i32) -> f64 {
    if step == 0 {
        return 1.0;
    }
    let at = ZOOM_STEPS.iter().position(|z| *z == now).unwrap_or(2);
    let next = at
        .saturating_add_signed(step.signum() as isize)
        .min(ZOOM_STEPS.len() - 1);
    ZOOM_STEPS[next]
}

/// Makes the whole interface larger (`1`), smaller (`-1`) or its normal size (`0`).
#[tauri::command]
pub(crate) fn window_zoom(
    window: WebviewWindow,
    memory: tauri::State<'_, WindowMemory>,
    step: i32,
) -> Result<f64, AppError> {
    let zoom = zoom_step(memory.get().zoom, step);
    window.set_zoom(zoom).map_err(|err| {
        AppError::new(
            ErrorCode::Failed,
            format!("Could not change the size: {err}"),
        )
    })?;
    memory.update(|saved| saved.zoom = zoom);
    Ok(zoom)
}

/// Does what a shortcut of another system's menu does: `close` or `fullscreen`.
#[tauri::command]
pub(crate) fn window_action(window: WebviewWindow, action: &str) -> Result<(), AppError> {
    let done = match action {
        "close" => window.close(),
        "fullscreen" => window.set_fullscreen(!is_fullscreen(&window)?),
        _ => {
            return Err(AppError::new(
                ErrorCode::InvalidArgs,
                "Unknown window action.",
            ));
        }
    };
    done.map_err(|err| AppError::new(ErrorCode::Failed, format!("The window refused: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP: Screen = Screen {
        x: 0,
        y: 0,
        width: 2880,
        height: 1800,
        scale: 2.0,
    };
    const DESK: Screen = Screen {
        x: 2880,
        y: 0,
        width: 2560,
        height: 1440,
        scale: 1.0,
    };
    const DEFAULT: (f64, f64) = (1080.0, 740.0);

    fn place(x: i32, y: i32, width: f64, height: f64) -> Place {
        Place {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_window_returns_to_the_screen_it_was_on() {
        let place = Some(place(3000, 80, 1400.0, 900.0));
        let (size, at) = fit(place, &[LAPTOP, DESK], DEFAULT);
        assert_eq!(size, (1400.0, 900.0));
        assert_eq!(at, Some((3000, 80)));
    }

    #[test]
    fn a_window_moves_to_the_middle_when_its_screen_is_gone() {
        let place = Some(place(3000, 80, 1400.0, 1200.0));
        let (size, at) = fit(place, &[LAPTOP], DEFAULT);
        assert_eq!(size, (1400.0, 900.0), "no taller than the screen left");
        assert_eq!(at, Some((40, 0)));
    }

    #[test]
    fn a_title_bar_that_cannot_be_grabbed_does_not_count_as_a_place() {
        let middle = Some((360, 160));
        for (x, y) in [(200, -40), (200, 1790), (-2100, 100), (2850, 100)] {
            let (_, at) = fit(Some(place(x, y, 1080.0, 740.0)), &[LAPTOP], DEFAULT);
            assert_eq!(at, middle, "at {x},{y}");
        }
        // Half off the side is how people park a window.
        let (_, at) = fit(Some(place(-900, 100, 1080.0, 740.0)), &[LAPTOP], DEFAULT);
        assert_eq!(at, Some((-900, 100)));
    }

    #[test]
    fn a_first_start_is_in_the_middle_and_no_screen_is_survived() {
        assert_eq!(fit(None, &[LAPTOP], DEFAULT), (DEFAULT, Some((360, 160))));
        let small = Some(place(0, 0, 900.0, 600.0));
        assert_eq!(fit(small, &[], DEFAULT), ((900.0, 600.0), None));
        // From Wayland only the size is known.
        let size_only = Some(place(NOWHERE.0, NOWHERE.1, 800.0, 600.0));
        assert_eq!(fit(size_only, &[LAPTOP], DEFAULT).0, (800.0, 600.0));
        assert!(
            fit(size_only, &[LAPTOP], DEFAULT)
                .1
                .is_some_and(|at| at.0 > 0 && at.1 > 0)
        );
    }

    #[test]
    fn what_was_remembered_survives_a_restart_and_damage_counts_as_a_first_start()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let memory = WindowMemory::load(dir.path());
        assert_eq!(memory.get(), Saved::default());
        memory.update(|saved| {
            saved.theme = ThemeChoice::Light;
            saved.place = Some(place(10, 20, 900.0, 600.0));
            saved.maximized = true;
            saved.zoom = 1.25;
        });
        assert_eq!(WindowMemory::load(dir.path()).get(), memory.get());

        std::fs::write(dir.path().join(FILENAME), b"{ half")?;
        assert_eq!(WindowMemory::load(dir.path()).get(), Saved::default());
        std::fs::write(dir.path().join(FILENAME), br#"{"zoom":40}"#)?;
        assert_eq!(WindowMemory::load(dir.path()).get().zoom, 1.0);
        Ok(())
    }

    #[test]
    fn zoom_moves_by_one_step_and_stops_at_the_ends() {
        assert_eq!(zoom_step(1.0, 1), 1.1);
        assert_eq!(zoom_step(1.0, -1), 0.9);
        assert_eq!(zoom_step(1.5, 0), 1.0);
        assert_eq!(zoom_step(0.8, -1), 0.8);
        assert_eq!(zoom_step(1.75, 1), 1.75);
    }

    /// The frame is drawn by the system and the page by its stylesheet; one look needs one colour.
    #[test]
    fn the_frame_has_the_colours_of_the_page() -> Result<(), Box<dyn std::error::Error>> {
        let css = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui/styles.css"),
        )?;
        let light_at = css
            .find(":root[data-theme=\"light\"] {")
            .ok_or("styles.css has no light theme")?;
        let token = |css: &str, name: &str| -> Option<String> {
            let at = css.find(&format!("{name}: #"))? + name.len() + 2;
            css.get(at..at + 7).map(str::to_lowercase)
        };
        let hex = |(r, g, b): (u8, u8, u8)| Some(format!("#{r:02x}{g:02x}{b:02x}"));
        assert_eq!(token(&css, "--bg"), hex(DARK_GROUND));
        assert_eq!(token(&css, "--text"), hex(DARK_INK));
        assert_eq!(token(&css[light_at..], "--bg"), hex(LIGHT_GROUND));
        assert_eq!(token(&css[light_at..], "--text"), hex(LIGHT_INK));
        assert!(header_bar_css(false).contains("background: #ffffff"));
        Ok(())
    }
}

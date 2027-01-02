//! Native shell for Legion across Android, iOS, macOS, Windows and Linux.

pub mod audio;
pub mod backend;
#[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
pub mod child_env;
pub mod commands;
pub mod content;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod invite_image;
#[cfg(any(target_os = "ios", test))]
mod ios_bridge;
pub mod keep_screen_on;
pub mod link_backend;
#[cfg(target_os = "linux")]
mod linux_desktop;
#[cfg(target_os = "macos")]
mod menu;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod notify;
pub mod store;
#[cfg(test)]
pub(crate) mod test_support;
pub mod transfers;
pub mod updater;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod window;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Maximum time an update install waits for an in-flight passive background refresh (such as
/// Machine Overview's 5-second `sys.info` / `sys.procs` poll) to finish cleanly before proceeding
/// between poll ticks. Automatic installs defer cleanly if a refresh is still mid-call past this
/// bound rather than cutting it off.
pub(crate) const BACKGROUND_REFRESH_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum time the desktop updater exit path waits for cancelled transfers, active relayed
/// content streams, and SSH sessions to tear down cleanly before terminating the process for swap.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) const UPDATE_EXIT_QUIESCE_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(not(any(target_os = "android", target_os = "ios")))]
use tauri::Emitter;
use tauri::WindowEvent;
use tauri::webview::NewWindowResponse;
use tauri::{Manager, RunEvent, Url, WebviewWindowBuilder};

use crate::backend::Backend;
use crate::commands::SharedBackend;
use crate::content::{AppContentServer, SharedContentServer};
use crate::link_backend::LinkBackend;
use crate::store::AppStore;
use crate::transfers::{SharedTransfers, TransferManager, TransferPlatform};
use crate::updater::{SharedUpdater, UpdateManager};

/// Returns `true` when the desktop executable was invoked solely to print its version (`--version`
/// or `-V`), so package checks can verify the binary headlessly without initializing a display.
pub fn is_version_flag(args: &[String]) -> bool {
    matches!(args, [flag] if flag == "--version" || flag == "-V")
}

/// Formats the single-line version banner printed for `legion-app --version`.
pub fn version_line() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let build = env!("LEGION_APP_BUILD_ID").trim();
    if build.is_empty() {
        format!("legion-app {version}")
    } else {
        format!("legion-app {version} ({build})")
    }
}

/// Returns `true` when this desktop process was spawned by the update supervisor purely to verify
/// startup (`LEGION_UPDATE_VERIFY_ONLY=1`) and exit without opening a window.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn is_verify_only_launch() -> bool {
    std::env::var_os("LEGION_UPDATE_VERIFY_ONLY").is_some_and(|v| v == "1")
}

/// Returns `true` when desktop single-instance hand-over should be registered.
///
/// Verify-only update probes skip single-instance hand-over so reopening the app while the
/// window-close supervisor runs can never make the probe hand off and exit before writing
/// `started-<seq>.ok` (which would cause a spurious rollback of a healthy build).
pub const fn should_register_single_instance(verify_only: bool) -> bool {
    !verify_only
}

#[cfg(target_os = "android")]
struct SharedAndroidTransferPlatform(Arc<transfers::android::AndroidTransferPlatform>);

#[cfg(target_os = "android")]
struct SharedAndroidTransferPlugin(Arc<transfers::android::AndroidTransferPluginHandle>);

#[cfg(target_os = "android")]
struct SharedAndroidAudioPlugin(Arc<audio::AndroidAudioPluginHandle>);

#[cfg(target_os = "ios")]
struct SharedIosTransferPlatform(Arc<transfers::ios::IosTransferPlatform>);

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct SharedDesktopTransferPlatform(Arc<transfers::desktop::DesktopTransferPlatform>);

/// Tracks whether the application has begun quitting or the OS session is ending so window-close
/// and drain-exit hooks never start a close-time update supervisor while the OS is tearing down
/// processes.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct SharedExitRequested(Arc<AtomicBool>);

/// Returns `true` only for the bundled app origin on the current platform.
///
/// Linux, macOS and iOS serve bundled assets from `tauri://localhost`; Android and Windows serve
/// them from `http://tauri.localhost` (or `https://tauri.localhost` when HTTPS scheme is enabled).
/// All other schemes, hosts, userinfo, or explicit ports are blocked from navigating the WebView.
pub fn is_allowed_navigation_url(url: &Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        return false;
    }
    #[cfg(any(target_os = "android", target_os = "windows"))]
    {
        matches!(url.scheme(), "http" | "https") && url.host_str() == Some("tauri.localhost")
    }
    #[cfg(not(any(target_os = "android", target_os = "windows")))]
    {
        url.scheme() == "tauri" && url.host_str() == Some("localhost")
    }
}

/// Registers the official `tauri-plugin-barcode-scanner` Kotlin plugin on Android and keeps its
/// `PluginHandle` in managed state so `commands::scan_invite` can invoke it directly from Rust.
#[cfg(target_os = "android")]
fn android_barcode_scanner_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    // Keep the crate linked for Gradle plugin discovery while exposing its PluginHandle to Rust.
    let _ = tauri_plugin_barcode_scanner::init::<tauri::Wry>;
    tauri::plugin::Builder::new("barcode-scanner")
        .setup(|app, api| {
            let handle =
                api.register_android_plugin("app.tauri.barcodescanner", "BarcodeScannerPlugin")?;
            app.manage(commands::ScannerHandle(handle));
            Ok(())
        })
        .build()
}

/// Registers the in-app `AppUpdaterPlugin` Kotlin plugin on Android so `commands::update_install`
/// can install verified APKs via `PackageInstaller`.
#[cfg(target_os = "android")]
fn android_app_updater_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("app-updater")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.x1f4r.legion", "AppUpdaterPlugin")?;
            app.manage(updater::android::AndroidUpdaterHandle(handle));
            Ok(())
        })
        .build()
}

/// Testable core of [`should_defer_to_active_update`] operating on an explicit `updates_dir`.
///
/// Returns `true` when this desktop launch must exit early before registering single-instance,
/// creating the content server, loading `transfers/queue.json`, or opening a window because
/// another process holds an active update lock.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn should_defer_to_active_update_in(
    updates_dir: &std::path::Path,
    verify_only: bool,
    supervised_launch: bool,
) -> bool {
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    should_defer_to_active_update_in_at(updates_dir, verify_only, supervised_launch, now_unix)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn should_defer_to_active_update_in_at(
    updates_dir: &std::path::Path,
    verify_only: bool,
    supervised_launch: bool,
    now_unix: u64,
) -> bool {
    if verify_only || supervised_launch {
        return false;
    }
    match updater::desktop::inspect_update_lock_at(updates_dir, now_unix) {
        updater::desktop::UpdateLockInspection::Active(active_lock) => {
            if active_lock.verify_only {
                updater::desktop::request_reopen_after_update(updates_dir);
            }
            true
        }
        updater::desktop::UpdateLockInspection::StaleCleared { reason } => {
            updater::desktop::record_stale_lock_notice(updates_dir, &reason);
            false
        }
        updater::desktop::UpdateLockInspection::None => false,
    }
}

/// Returns `true` when this desktop launch should defer to an in-progress update instead of
/// grabbing the single-instance lock, starting the content server or transfer queue, opening a
/// window, or holding install files open.
///
/// Runs before `tauri_plugin_single_instance::init` and before `AppContentServer` /
/// `TransferManager` setup so a user double-clicking the app icon during an update never steals
/// the single-instance name, binds a loopback socket, touches `transfers/queue.json`, or blocks
/// the swap/NSIS installer. When the active update is a headless window-close update
/// (`verify_only == true`), leaves a `reopen-requested` flag so the supervisor opens the newly
/// installed app interactively once the swap finishes.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn should_defer_to_active_update(verify_only: bool) -> bool {
    let supervised_launch = updater::desktop::is_supervised_launch();
    if verify_only || supervised_launch {
        return false;
    }
    let Some(updates_dir) = updater::desktop::early_desktop_updates_dir() else {
        return false;
    };
    should_defer_to_active_update_in(&updates_dir, verify_only, supervised_launch)
}

/// Outcome of handling a desktop window-close request when combining the device transfer queue
/// with automatic close-time updates.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DesktopCloseOutcome {
    /// Device transfers are unfinished: keep the app alive hidden until nothing of the queue moves
    /// any more and that is said, and never spawn an update supervisor while transfers run.
    HideForDrain,
    /// No active transfers remain and the detached close-time update supervisor was spawned.
    CloseWithUpdate,
    /// No active transfers remain and no update supervisor was spawned.
    CloseNormally,
}

/// Returns the combined native active-operation count evaluated by desktop close-time updates.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn desktop_close_active_ops(
    backend: &dyn Backend,
    transfers: &TransferManager,
) -> usize {
    backend
        .active_operations()
        .saturating_add(usize::from(transfers.has_active_work()))
}

/// Coordinates desktop window close between active transfers and close-time auto-updates:
/// hides to drain if any transfer is unfinished (`queued`, `running`, or `cancelling`, never
/// spawning a supervisor), waits briefly for any mid-call passive background refresh to finish cleanly so
/// installs run between poll ticks without cutting off an RPC, and only spawns the close-time
/// update supervisor when both `!transfers.has_active_work()` and the native updater gate allow it.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn handle_desktop_close_request(
    updater: &UpdateManager,
    backend: &dyn Backend,
    transfers: &TransferManager,
) -> DesktopCloseOutcome {
    handle_desktop_close_request_with_timeout(
        updater,
        backend,
        transfers,
        BACKGROUND_REFRESH_DRAIN_TIMEOUT,
    )
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn handle_desktop_close_request_with_timeout(
    updater: &UpdateManager,
    backend: &dyn Backend,
    transfers: &TransferManager,
    refresh_drain_timeout: Duration,
) -> DesktopCloseOutcome {
    if transfers.has_unfinished_work() {
        return DesktopCloseOutcome::HideForDrain;
    }
    let active_ops = desktop_close_active_ops(backend, transfers);
    if updater
        .evaluate_auto_install_gate("close", active_ops, false)
        .is_err()
    {
        return DesktopCloseOutcome::CloseNormally;
    }
    if !backend.wait_for_background_refreshes_sync(refresh_drain_timeout) {
        return DesktopCloseOutcome::CloseNormally;
    }
    if transfers.has_unfinished_work() {
        return DesktopCloseOutcome::HideForDrain;
    }
    let active_ops_after = desktop_close_active_ops(backend, transfers);
    if updater.try_spawn_desktop_close_install(active_ops_after) {
        DesktopCloseOutcome::CloseWithUpdate
    } else {
        DesktopCloseOutcome::CloseNormally
    }
}

/// Runs right before a hidden-for-drain desktop app exits once its transfer queue has drained,
/// waiting briefly for any mid-call passive background refresh to finish cleanly and spawning a
/// ready close-time update if no active transfers or user-started native operations remain.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn try_spawn_close_install_after_drain(
    updater: &UpdateManager,
    backend: &dyn Backend,
    transfers: &TransferManager,
) -> bool {
    try_spawn_close_install_after_drain_with_timeout(
        updater,
        backend,
        transfers,
        BACKGROUND_REFRESH_DRAIN_TIMEOUT,
    )
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn try_spawn_close_install_after_drain_with_timeout(
    updater: &UpdateManager,
    backend: &dyn Backend,
    transfers: &TransferManager,
    refresh_drain_timeout: Duration,
) -> bool {
    if transfers.has_active_work() {
        return false;
    }
    let active_ops = desktop_close_active_ops(backend, transfers);
    if updater
        .evaluate_auto_install_gate("close", active_ops, false)
        .is_err()
    {
        return false;
    }
    if !backend.wait_for_background_refreshes_sync(refresh_drain_timeout) {
        return false;
    }
    if transfers.has_active_work() {
        return false;
    }
    let active_ops_after = desktop_close_active_ops(backend, transfers);
    updater.try_spawn_desktop_close_install(active_ops_after)
}

/// Registers the in-app `FilesTransferPlugin` Kotlin plugin on Android for the system file picker,
/// lazy notification permission dialog, and `LocalSocket` bridge connection to
/// `TransferForegroundService`.
#[cfg(target_os = "android")]
fn android_files_transfer_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("files-transfer")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.x1f4r.legion", "FilesTransferPlugin")?;
            let shared = Arc::new(transfers::android::AndroidTransferPluginHandle(handle));
            app.manage(SharedAndroidTransferPlugin(Arc::clone(&shared)));
            if let Some(platform) = app.try_state::<SharedAndroidTransferPlatform>() {
                platform.0.attach_plugin(shared);
            }
            Ok(())
        })
        .build()
}

/// Registers the in-app `AudioPlugin` Kotlin plugin on Android to connect `AudioBridge` to Rust's
/// private `LocalSocket`.
#[cfg(target_os = "android")]
fn android_audio_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("audio-player")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.x1f4r.legion", "AudioPlugin")?;
            let shared = Arc::new(audio::AndroidAudioPluginHandle(handle));
            app.manage(SharedAndroidAudioPlugin(Arc::clone(&shared)));
            if let Some(audio) = app.try_state::<audio::SharedAudio>() {
                audio.0.attach_plugin(shared);
            }
            Ok(())
        })
        .build()
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn reset_desktop_player_state(
    app: &tauri::AppHandle,
    window: Option<&tauri::WebviewWindow>,
) {
    if let Some(keep) = app.try_state::<commands::DesktopKeepScreenOn>() {
        keep.release();
    }
    if let Some(immersive) = app.try_state::<commands::DesktopImmersiveState>() {
        commands::reset_desktop_immersive(window, &immersive);
    }
}

/// Notifies the page that the desktop window is hiding/closing (for drain, normal close, or an
/// update restart) so playback pauses in place, then releases native screen hold and full screen.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn notify_hidden_and_reset_desktop_player(
    app: &tauri::AppHandle,
    window: Option<&tauri::WebviewWindow>,
) {
    if let Some(win) = window {
        let _ = win.emit(commands::EVENT_WINDOW_HIDDEN, ());
    }
    reset_desktop_player_state(app, window);
}

/// Builds the main Legion WebView window from `tauri.conf.json` with our strict bundled-origin
/// navigation guard and new-window denial.
fn build_main_webview_window(app: &tauri::AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    let window_config = app
        .config()
        .app
        .windows
        .first()
        .cloned()
        .ok_or_else(|| tauri::Error::Io(std::io::Error::other("missing main window config")))?;
    let builder = WebviewWindowBuilder::from_config(app, &window_config)?
        .on_navigation(is_allowed_navigation_url)
        .on_new_window(|_, _| NewWindowResponse::Deny);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let builder = {
        let memory = app.state::<window::WindowMemory>();
        window::prepare(builder, &memory).on_permission_request(|_, kind| {
            use tauri::webview::{PermissionKind, PermissionResponse};
            match kind {
                // For the code of an invite. macOS and Windows ask the person themselves.
                PermissionKind::Camera => PermissionResponse::Allow,
                PermissionKind::Microphone | PermissionKind::DisplayCapture => {
                    PermissionResponse::Deny
                }
                _ => PermissionResponse::Default,
            }
        })
    };
    let window = builder.build()?;

    #[cfg(target_os = "linux")]
    {
        if let Ok(gtk_win) = window.gtk_window() {
            use gtk::prelude::WidgetExt;
            if let Some(gdk_win) = gtk_win.window()
                && let Some(immersive) = app.try_state::<commands::DesktopImmersiveState>()
            {
                immersive.set_initial_observed_fullscreen(
                    gdk_win.state().contains(gtk::gdk::WindowState::FULLSCREEN),
                );
            }
            let state_app = app.clone();
            let state_label = window.label().to_owned();
            let last_window_hidden = std::sync::Arc::new(AtomicBool::new(false));
            gtk_win.connect_window_state_event(move |_, event| {
                let new_state = event.new_window_state();
                let changed = event.changed_mask();
                let is_fs = new_state.contains(gtk::gdk::WindowState::FULLSCREEN);
                let changed_fs = changed.contains(gtk::gdk::WindowState::FULLSCREEN);
                if let Some(immersive) = state_app.try_state::<commands::DesktopImmersiveState>()
                    && immersive.record_window_state_fullscreen(is_fs, changed_fs)
                    && let Some(win) = state_app.get_webview_window(&state_label)
                {
                    let _ = win.emit(commands::EVENT_IMMERSIVE_CHANGED, false);
                }
                let hidden_now = new_state.intersects(
                    gtk::gdk::WindowState::ICONIFIED | gtk::gdk::WindowState::WITHDRAWN,
                );
                if last_window_hidden.swap(hidden_now, Ordering::AcqRel) != hidden_now
                    && let Some(win) = state_app.get_webview_window(&state_label)
                {
                    let _ = win.emit(commands::EVENT_WINDOW_VISIBILITY, !hidden_now);
                }
                gtk::glib::Propagation::Proceed
            });
        }

        let term_app = app.clone();
        let term_label = window.label().to_owned();
        let _ = window.with_webview(move |webview| {
            use webkit2gtk::{SettingsExt, WebViewExt};
            let wv = webview.inner();
            if let Some(settings) = WebViewExt::settings(&wv) {
                // Off in WebKitGTK unless asked for: without it a page cannot use the camera.
                settings.set_enable_media_stream(true);
                #[cfg(debug_assertions)]
                if std::env::var_os("LEGION_APP_TEST_CAMERA").is_some() {
                    settings.set_enable_mock_capture_devices(true);
                }
            }
            wv.connect_web_process_terminated(move |_, _| {
                let win = term_app.get_webview_window(&term_label);
                reset_desktop_player_state(&term_app, win.as_ref());
            });
        });
        let _ = window.with_webview(|webview| {
            linux_desktop::recover_from_crashes(&webview.inner());
        });
        linux_desktop::match_title_bar();
    }

    #[cfg(target_os = "windows")]
    {
        let term_app = app.clone();
        let term_label = window.label().to_owned();
        let _ = window.with_webview(move |webview| {
            let controller = webview.controller();
            let _ = legion_os::webview2::register_process_failed_handler(&controller, move || {
                let win = term_app.get_webview_window(&term_label);
                reset_desktop_player_state(&term_app, win.as_ref());
            });
        });
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    window::finish(&window);

    Ok(window)
}

/// Brings the main window back from wherever it is: hidden while transfers finish, minimised, or
/// behind other windows.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn show_main_window(app: &tauri::AppHandle) {
    if let Some(desktop) = app.try_state::<SharedDesktopTransferPlatform>() {
        desktop.0.clear_hidden_for_drain();
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        let _ = window.emit(commands::EVENT_WINDOW_SHOWN, ());
        let _ = window.emit(commands::EVENT_WINDOW_VISIBILITY, true);
    }
}

/// Hands files from outside to the share screen. False when there were none.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn offer_files(app: &tauri::AppHandle, paths: &[std::path::PathBuf]) -> bool {
    app.try_state::<SharedDesktopTransferPlatform>()
        .is_some_and(|desktop| desktop.0.offer_files(paths))
}

/// Builds the main Legion WebView window from `tauri.conf.json` with our strict bundled-origin
/// navigation guard and new-window denial.
///
/// Called on Android if `MainActivity` was swiped away while `TransferForegroundService` kept the
/// process alive and the user later reopens Legion.
pub fn create_main_webview_window(app: &tauri::AppHandle) -> tauri::Result<()> {
    let _ = build_main_webview_window(app)?;
    Ok(())
}

/// The person is back in the app on a phone or tablet: what the system may have cut off meanwhile
/// is set up anew, and the transfers go on.
#[cfg(any(target_os = "android", target_os = "ios"))]
fn came_back(app: &tauri::AppHandle) {
    if let Some(backend) = app.try_state::<SharedBackend>() {
        backend.0.note_resumed();
    }
    if let Some(content) = app.try_state::<SharedContentServer>() {
        content.0.on_app_resumed();
    }
    #[cfg(target_os = "ios")]
    if let Some(platform) = app.try_state::<SharedIosTransferPlatform>() {
        platform.0.entered_foreground();
    }
    if let Some(transfers) = app.try_state::<SharedTransfers>() {
        #[cfg(target_os = "android")]
        transfers
            .0
            .resume_paused_for(transfers::PauseReason::FgsTimeout);
        transfers.0.ask_silent_machines();
    }
}

/// Connects to the active machine in the background, so that the interface's first question, once
/// the web view has loaded it, finds the connection open or well on its way. Not on a phone: its
/// first `Resumed` sets every session aside, and Android may still have to ask for the network.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn warm(backend: &Arc<dyn Backend>) {
    let backend = Arc::clone(backend);
    tauri::async_runtime::spawn(async move { backend.warm().await });
}

/// Starts the Tauri application.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(all(target_os = "android", debug_assertions))]
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("legion-app"),
    );
    #[cfg(all(target_os = "android", not(debug_assertions)))]
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("legion-app")
            .with_filter(
                android_logger::FilterBuilder::new()
                    .parse("error,legion-app=info,legion-transfers=info")
                    .build(),
            ),
    );

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let verify_only = is_verify_only_launch();

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if should_defer_to_active_update(verify_only) {
        return;
    }

    #[cfg(target_os = "linux")]
    {
        linux_desktop::free_theme();
        linux_desktop::set_name();
    }

    let builder = tauri::Builder::default();

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let builder = builder.on_page_load(|webview, payload| {
        if payload.event() == tauri::webview::PageLoadEvent::Started {
            let app = webview.app_handle();
            let win = app.get_webview_window(webview.label());
            reset_desktop_player_state(app, win.as_ref());
        }
    });

    #[cfg(target_os = "macos")]
    let builder = builder
        .menu(menu::build)
        .on_menu_event(|app, event| menu::chosen(app, event.id().as_ref()));

    #[cfg(target_os = "macos")]
    let builder = builder.on_web_content_process_terminate(|webview| {
        let app = webview.app_handle();
        let win = app.get_webview_window(webview.label());
        reset_desktop_player_state(app, win.as_ref());
    });

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let builder = if should_register_single_instance(verify_only) {
        builder.plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            let args = args.into_iter().skip(1).map(std::ffi::OsString::from);
            let files = transfers::desktop_share::files_in_args(args, std::path::Path::new(&cwd));
            show_main_window(app);
            offer_files(app, &files);
        }))
    } else {
        builder
    };

    let builder = builder.setup(move |app| {
        let data_dir = app.path().app_data_dir()?;
        #[cfg(target_os = "windows")]
        let updates_base_dir = app
            .path()
            .app_local_data_dir()
            .unwrap_or_else(|_| data_dir.clone());
        #[cfg(not(target_os = "windows"))]
        let updates_base_dir = data_dir.clone();

        let updater = Arc::new(UpdateManager::for_app(
            &updates_base_dir,
            Some(app.package_info().version.to_string()),
        ));

        // When spawned by the desktop swapper during a window-close update, confirm startup
        // cleanly (writing `started-<seq>.ok`, `current-build.json`, advancing `floor.json`, and
        // recording the post-update notice) and exit without popping a window open.
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if verify_only {
            updater.on_app_ready();
            app.handle().exit(0);
            return Ok(());
        }

        // Clear any leftover `reopen-requested` flag on every normal interactive start (never
        // inside a `verify_only` probe, which must leave the flag for its supervisor to honor).
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        updater::desktop::clear_reopen_marker(&updates_base_dir.join("updates"));

        let store = AppStore::in_dir(&data_dir);
        store.prepare_dir()?;
        let backend: Arc<dyn Backend> = Arc::new(LinkBackend::from_store(store.clone()));
        let content_server = Arc::new(AppContentServer::new(Arc::clone(&backend)));
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        warm(&backend);

        #[cfg(target_os = "android")]
        let platform: Arc<dyn TransferPlatform> = {
            let android_platform =
                transfers::android::AndroidTransferPlatform::new(app.handle().clone(), &data_dir)
                    .map_err(|err| std::io::Error::other(err.message))?;
            app.manage(SharedAndroidTransferPlatform(Arc::clone(&android_platform)));
            android_platform
        };

        #[cfg(target_os = "ios")]
        let platform: Arc<dyn TransferPlatform> = {
            let ios_platform = transfers::ios::IosTransferPlatform::new(app.handle(), &data_dir);
            app.manage(SharedIosTransferPlatform(Arc::clone(&ios_platform)));
            ios_platform
        };

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let platform: Arc<dyn TransferPlatform> = {
            let exit_requested = Arc::new(AtomicBool::new(false));
            let desktop_platform = Arc::new(transfers::desktop::DesktopTransferPlatform::new(
                app.handle().clone(),
                &data_dir,
                Arc::clone(&exit_requested),
            ));
            app.manage(SharedExitRequested(exit_requested));
            app.manage(SharedDesktopTransferPlatform(Arc::clone(&desktop_platform)));
            desktop_platform
        };

        let transfers = TransferManager::load_or_new(&data_dir, Arc::clone(&backend), platform);
        #[cfg(target_os = "android")]
        if let Some(android_platform) = app.try_state::<SharedAndroidTransferPlatform>() {
            android_platform.0.attach_manager(&transfers);
            // Kotlin speaks as soon as it is connected, so the queue has to hear it by then.
            if let Some(plugin) = app.try_state::<SharedAndroidTransferPlugin>() {
                android_platform.0.attach_plugin(Arc::clone(&plugin.0));
            }
        }
        #[cfg(target_os = "ios")]
        if let Some(ios_platform) = app.try_state::<SharedIosTransferPlatform>() {
            ios_platform.0.attach_manager(&transfers);
        }
        transfers.start();

        #[cfg(target_os = "android")]
        let audio = {
            let mgr = audio::AudioManager::new(
                app.handle().clone(),
                &data_dir,
                Arc::clone(&backend),
                Arc::clone(&content_server),
            )
            .map_err(|err| std::io::Error::other(err.message))?;
            if let Some(plugin) = app.try_state::<SharedAndroidAudioPlugin>() {
                mgr.attach_plugin(Arc::clone(&plugin.0));
            }
            mgr
        };
        #[cfg(not(target_os = "android"))]
        let audio = audio::AudioManager::new();

        app.manage(store);
        app.manage(SharedBackend(backend));
        app.manage(SharedContentServer(content_server));
        #[cfg(all(debug_assertions, not(any(target_os = "android", target_os = "ios"))))]
        commands::start_open_check(
            Arc::clone(&transfers),
            app.state::<SharedDesktopTransferPlatform>()
                .0
                .open_externally_cache_dir()
                .to_path_buf(),
        );
        app.manage(SharedTransfers(transfers));
        app.manage(audio::SharedAudio(audio));
        app.manage(SharedUpdater(updater));
        app.manage(commands::DesktopImmersiveState::default());
        app.manage(commands::DesktopKeepScreenOn::default());

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            app.manage(window::WindowMemory::load(&data_dir));
            let cwd = std::env::current_dir().unwrap_or_default();
            let files = transfers::desktop_share::files_in_args(std::env::args_os().skip(1), &cwd);
            offer_files(app.handle(), &files);
        }

        let window = build_main_webview_window(app.handle())?;

        #[cfg(all(
            not(target_os = "linux"),
            not(any(target_os = "android", target_os = "ios"))
        ))]
        {
            let resize_app = app.handle().clone();
            let resize_label = window.label().to_owned();
            #[cfg(target_os = "windows")]
            let was_minimized = AtomicBool::new(false);
            window.on_window_event(move |event| {
                // WebView2 goes on showing its page while the window is minimised, where the other
                // systems hide it, so the page hears it from here and stops asking machines.
                #[cfg(target_os = "windows")]
                if let tauri::WindowEvent::Resized(_) = event
                    && let Some(win) = resize_app.get_webview_window(&resize_label)
                    && let Ok(minimized) = win.is_minimized()
                    && was_minimized.swap(minimized, Ordering::AcqRel) != minimized
                {
                    #[cfg(debug_assertions)]
                    println!("legion-app: window visible: {}", !minimized);
                    let _ = win.emit(commands::EVENT_WINDOW_VISIBILITY, !minimized);
                }
                if let tauri::WindowEvent::Resized(_) = event
                    && let Some(immersive) =
                        resize_app.try_state::<commands::DesktopImmersiveState>()
                    && immersive.is_active()
                    && let Some(win) = resize_app.get_webview_window(&resize_label)
                    && !commands::read_desktop_fullscreen(&win, &immersive).unwrap_or(true)
                    && immersive.sync_external_fullscreen(false)
                {
                    let _ = win.emit(commands::EVENT_IMMERSIVE_CHANGED, false);
                }
            });
        }
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "ios"))]
        let _ = window;

        Ok(())
    });

    macro_rules! legion_invoke_handler {
        ($($extra:path),* $(,)?) => {
            tauri::generate_handler![
                commands::state,
                commands::tools,
                commands::call,
                commands::cancel,
                commands::pair,
                commands::restore_pairing,
                commands::cancel_pair,
                commands::unpair,
                commands::select_node,
                commands::repair_store,
                commands::invalidate_sessions,
                commands::learn,
                commands::accept_identity_change,
                commands::dismiss_identity_change,
                commands::device_name,
                commands::ready,
                commands::content_url,
                commands::content_status,
                commands::content_revoke,
                commands::audio_load_queue,
                commands::audio_command,
                commands::audio_set_modes,
                commands::audio_dismiss,
                commands::audio_state,
                commands::transfer_download,
                commands::transfer_pick_uploads,
                commands::transfer_upload,
                commands::share_pending,
                commands::share_send,
                commands::share_discard,
                commands::transfer_open_externally,
                commands::transfers,
                commands::transfer_control,
                commands::open_transfer,
                commands::show_transfer_in_folder,
                commands::transfer_watch,
                commands::transfer_unwatch,
                commands::transfer_settings,
                commands::transfer_set_settings,
                commands::update_state,
                commands::update_watch,
                commands::update_check,
                commands::update_install,
                commands::update_set_auto,
                commands::update_dismiss_notice,
                commands::update_maybe_auto_install,
                commands::window_set_immersive,
                commands::window_is_fullscreen,
                commands::set_keep_screen_on,
                $($extra,)*
            ]
        };
    }

    #[cfg(target_os = "android")]
    let builder = builder
        .plugin(android_barcode_scanner_plugin())
        .plugin(android_app_updater_plugin())
        .plugin(android_files_transfer_plugin())
        .plugin(android_audio_plugin());

    #[cfg(all(
        any(target_os = "android", target_os = "ios"),
        debug_assertions,
        feature = "test-upload-paths"
    ))]
    let builder = builder.invoke_handler(legion_invoke_handler!(
        commands::scan_invite,
        commands::media_check_spec,
        commands::media_check_report,
        commands::debug_set_window_fullscreen,
        commands::audio_debug_trace,
        commands::transfer_upload_test_files,
    ));

    #[cfg(all(
        any(target_os = "android", target_os = "ios"),
        debug_assertions,
        not(feature = "test-upload-paths")
    ))]
    let builder = builder.invoke_handler(legion_invoke_handler!(
        commands::scan_invite,
        commands::media_check_spec,
        commands::media_check_report,
        commands::debug_set_window_fullscreen,
        commands::audio_debug_trace,
    ));

    #[cfg(all(any(target_os = "android", target_os = "ios"), not(debug_assertions)))]
    let builder = builder.invoke_handler(legion_invoke_handler!(commands::scan_invite));

    #[cfg(all(
        not(any(target_os = "android", target_os = "ios")),
        debug_assertions,
        feature = "test-upload-paths"
    ))]
    let builder = builder.invoke_handler(legion_invoke_handler!(
        commands::media_check_spec,
        commands::media_check_report,
        commands::debug_set_window_fullscreen,
        commands::audio_debug_trace,
        commands::transfer_upload_test_files,
        invite_image::scan_invite,
        invite_image::scan_invite_frame,
        notify::notify,
        window::window_action,
        window::window_set_theme,
        window::window_zoom,
        commands::reveal_local_file,
    ));

    #[cfg(all(
        not(any(target_os = "android", target_os = "ios")),
        debug_assertions,
        not(feature = "test-upload-paths")
    ))]
    let builder = builder.invoke_handler(legion_invoke_handler!(
        commands::media_check_spec,
        commands::media_check_report,
        commands::debug_set_window_fullscreen,
        commands::audio_debug_trace,
        invite_image::scan_invite,
        invite_image::scan_invite_frame,
        notify::notify,
        window::window_action,
        window::window_set_theme,
        window::window_zoom,
        commands::reveal_local_file,
    ));

    #[cfg(all(
        not(any(target_os = "android", target_os = "ios")),
        not(debug_assertions)
    ))]
    let builder = builder.invoke_handler(legion_invoke_handler!(
        invite_image::scan_invite,
        invite_image::scan_invite_frame,
        notify::notify,
        window::window_action,
        window::window_set_theme,
        window::window_zoom,
        commands::reveal_local_file
    ));

    #[allow(clippy::expect_used)]
    // Fatal startup failure before any UI can render; Tauri applications terminate here.
    let app = builder
        .build(tauri::generate_context!())
        .expect("error while building Legion application");

    #[cfg(any(target_os = "android", target_os = "ios"))]
    let mobile_suspended = AtomicBool::new(false);

    app.run(move |app_handle, event| match event {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { api, .. },
            ..
        } => {
            let window = app_handle.get_webview_window(&label);
            notify_hidden_and_reset_desktop_player(app_handle, window.as_ref());
            // Never spawn a close-time update once an app quit or OS session shutdown has begun.
            if app_handle
                .try_state::<SharedExitRequested>()
                .is_some_and(|flag| flag.0.load(Ordering::SeqCst))
            {
                return;
            }
            if let (Some(updater), Some(backend), Some(transfers)) = (
                app_handle.try_state::<SharedUpdater>(),
                app_handle.try_state::<SharedBackend>(),
                app_handle.try_state::<SharedTransfers>(),
            ) {
                let before = transfers.0.notification_summary();
                match handle_desktop_close_request(&updater.0, backend.0.as_ref(), &transfers.0) {
                    DesktopCloseOutcome::HideForDrain => {
                        api.prevent_close();
                        if let Some(window) = window {
                            let _ = window.hide();
                        }
                        if let Some(desktop) =
                            app_handle.try_state::<SharedDesktopTransferPlatform>()
                        {
                            desktop.0.mark_hidden_for_drain(&transfers.0, &before);
                        }
                    }
                    DesktopCloseOutcome::CloseWithUpdate => {
                        if let Some(content) = app_handle.try_state::<SharedContentServer>() {
                            content.0.shutdown();
                        }
                        tauri_plugin_single_instance::destroy(app_handle);
                    }
                    DesktopCloseOutcome::CloseNormally => {}
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::Destroyed,
            ..
        } => {
            let window = app_handle.get_webview_window(&label);
            notify_hidden_and_reset_desktop_player(app_handle, window.as_ref());
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => {
            show_main_window(app_handle);
        }
        #[cfg(target_os = "macos")]
        RunEvent::Opened { urls } => {
            let files: Vec<_> = urls
                .iter()
                .filter_map(|url| url.to_file_path().ok())
                .collect();
            if offer_files(app_handle, &files) {
                show_main_window(app_handle);
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::DragDrop(drag),
            ..
        } => {
            use tauri::DragDropEvent;
            let over = match &drag {
                DragDropEvent::Enter { paths, .. } => !paths.is_empty(),
                DragDropEvent::Over { .. } => return,
                DragDropEvent::Drop { paths, .. } => {
                    offer_files(app_handle, paths);
                    false
                }
                _ => false,
            };
            let _ = app_handle.emit_to(label, commands::EVENT_FILES_OVER, over);
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        RunEvent::WindowEvent {
            event: WindowEvent::Suspended,
            ..
        } => {
            mobile_suspended.store(true, Ordering::Release);
            #[cfg(target_os = "ios")]
            if let Some(platform) = app_handle.try_state::<SharedIosTransferPlatform>() {
                platform.0.entered_background();
            }
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        RunEvent::WindowEvent {
            event: WindowEvent::Resumed,
            ..
        } => {
            mobile_suspended.store(false, Ordering::Release);
            came_back(app_handle);
        }
        #[cfg(target_os = "ios")]
        RunEvent::WindowEvent {
            event: WindowEvent::Focused(true),
            ..
        } => {
            // If iOS went inactive (`sceneWillResignActive`) and returned to active
            // (`sceneDidBecomeActive`) without entering background, `WindowEvent::Resumed` does
            // not fire; still recover the listener and resume background-paused transfers.
            if mobile_suspended.swap(false, Ordering::AcqRel) {
                came_back(app_handle);
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        RunEvent::WindowEvent {
            event: WindowEvent::Focused(true),
            ..
        } => {
            if let Some(transfers) = app_handle.try_state::<SharedTransfers>() {
                transfers.0.ask_silent_machines();
            }
        }
        RunEvent::ExitRequested { code, api, .. } => {
            let Some(transfers) = app_handle.try_state::<SharedTransfers>() else {
                return;
            };
            #[cfg(target_os = "android")]
            {
                let audio_active = app_handle
                    .try_state::<audio::SharedAudio>()
                    .is_some_and(|a| a.0.is_active());
                if code.is_none() && (transfers.0.has_unfinished_or_paused() || audio_active) {
                    api.prevent_exit();
                }
            }
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                if code.is_none() && transfers.0.has_active_work() {
                    if !transfers::desktop::confirm_quit_with_active_transfers() {
                        api.prevent_exit();
                        return;
                    }
                    transfers.0.shutdown();
                }
                // Close-time updates start ONLY from the user closing the window, never from
                // quitting the app or the OS ending the session (`ExitRequested`).
                if let Some(flag) = app_handle.try_state::<SharedExitRequested>() {
                    flag.0.store(true, Ordering::SeqCst);
                }
            }
            #[cfg(target_os = "ios")]
            {
                let _ = (code, api, transfers);
            }
        }
        RunEvent::Exit => {
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                let window = app_handle.get_webview_window("main");
                notify_hidden_and_reset_desktop_player(app_handle, window.as_ref());
                if let Some(flag) = app_handle.try_state::<SharedExitRequested>() {
                    flag.0.store(true, Ordering::SeqCst);
                }
            }
            if let Some(audio) = app_handle.try_state::<audio::SharedAudio>() {
                audio.0.shutdown();
            }
            if let Some(transfers) = app_handle.try_state::<SharedTransfers>() {
                transfers.0.shutdown();
            }
            if let Some(content) = app_handle.try_state::<SharedContentServer>() {
                content.0.shutdown();
            }
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_guard_allows_only_bundled_app_origin() -> Result<(), Box<dyn std::error::Error>> {
        #[cfg(any(target_os = "android", target_os = "windows"))]
        let allowed = [
            "http://tauri.localhost/",
            "http://tauri.localhost/index.html#/machines",
            "https://tauri.localhost/",
        ];
        #[cfg(not(any(target_os = "android", target_os = "windows")))]
        let allowed = [
            "tauri://localhost/",
            "tauri://localhost/index.html#/machines",
        ];

        for raw in allowed {
            let url = Url::parse(raw)?;
            assert!(
                is_allowed_navigation_url(&url),
                "expected app origin {raw} to be allowed"
            );
        }

        let blocked = [
            "https://example.com/",
            "http://localhost:8080/",
            "http://127.0.0.1/",
            "http://127.0.0.1:45123/v1/content/tok/evil.html",
            "http://127.0.0.1:45123/v1/content/tok/evil.html?download=1",
            "http://127.0.0.1:45123/v1/content/tok/evil.svg",
            "http://legion-content.localhost/v1/content/tok/evil.html",
            "http://legion-content.localhost/v1/content/tok/evil.svg",
            "legion-content://localhost/v1/content/tok/evil.html",
            "legion-content://localhost/v1/content/tok/evil.svg",
            "http://tauri.localhost:9999/",
            "http://user@tauri.localhost/",
            "http://tauri.localhost.evil.example/",
            "tauri://evil.example/",
            "tauri://localhost:1234/",
            "tauri://localhost.evil.example/",
            "file:///etc/passwd",
            "data:text/html,<h1>hi</h1>",
            "javascript:alert(1)",
            "about:blank",
            "chrome-error://chromewebdata/",
            "blob:http://127.0.0.1:45123/00000000-0000-0000-0000-000000000000",
            "blob:http://tauri.localhost/00000000-0000-0000-0000-000000000000",
            "blob:tauri://localhost/00000000-0000-0000-0000-000000000000",
            "view-source:http://127.0.0.1:45123/v1/content/tok/evil.html",
            "ws://127.0.0.1:45123/v1/content/tok/evil.html",
        ];

        for raw in blocked {
            let url = Url::parse(raw)?;
            assert!(
                !is_allowed_navigation_url(&url),
                "expected external or unexpected URL {raw} to be blocked"
            );
        }
        Ok(())
    }

    #[test]
    fn linux_deb_package_name_does_not_collide_with_node_package()
    -> Result<(), Box<dyn std::error::Error>> {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let raw = std::fs::read_to_string(manifest_dir.join("tauri.linux.conf.json"))?;
        let conf: serde_json::Value = serde_json::from_str(&raw)?;

        assert_eq!(
            conf.get("productName").and_then(|v| v.as_str()),
            Some("legion-app"),
            "Linux productName must be legion-app so the .deb Package field does not collide with the legion node package"
        );

        let long_desc = conf
            .pointer("/bundle/longDescription")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(
            !long_desc.trim().is_empty(),
            "Linux bundle.longDescription should be set so DEBIAN/control does not emit (none)"
        );

        assert_eq!(
            conf.pointer("/bundle/category").and_then(|v| v.as_str()),
            Some("Utility"),
            "Linux bundle.category should be Utility so legion-app.desktop does not emit an empty Categories= line"
        );

        let template_rel = conf
            .pointer("/bundle/linux/deb/desktopTemplate")
            .and_then(|v| v.as_str())
            .ok_or("missing bundle.linux.deb.desktopTemplate in tauri.linux.conf.json")?;
        let desktop = std::fs::read_to_string(manifest_dir.join(template_rel))?;
        assert!(
            desktop.lines().any(|line| line.trim() == "Name=Legion"),
            "desktop template should keep Name=Legion for application launchers"
        );
        assert!(
            desktop
                .lines()
                .any(|line| line.trim() == "Exec={{exec}} %F"),
            "desktop template should pass the files of \"Open with\" on"
        );
        Ok(())
    }

    #[test]
    fn default_capability_allows_event_listen_without_emit()
    -> Result<(), Box<dyn std::error::Error>> {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let raw = std::fs::read_to_string(manifest_dir.join("capabilities/default.json"))?;
        let cap: serde_json::Value = serde_json::from_str(&raw)?;
        let perms: Vec<&str> = cap
            .get("permissions")
            .and_then(|v| v.as_array())
            .ok_or("missing permissions array in capabilities/default.json")?
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(perms.contains(&"core:event:allow-listen"));
        assert!(perms.contains(&"core:event:allow-unlisten"));
        assert!(!perms.contains(&"core:event:allow-emit"));
        assert!(!perms.contains(&"core:event:allow-emit-to"));
        Ok(())
    }

    #[test]
    fn verify_only_launch_disables_single_instance_handover() {
        assert!(!should_register_single_instance(true));
        assert!(should_register_single_instance(false));
    }

    #[test]
    fn version_flag_and_banner_work_headlessly() {
        assert!(is_version_flag(&["--version".to_owned()]));
        assert!(is_version_flag(&["-V".to_owned()]));
        assert!(!is_version_flag(&[]));
        assert!(!is_version_flag(&[
            "--version".to_owned(),
            "extra".to_owned()
        ]));
        assert!(!is_version_flag(&["--help".to_owned()]));

        let line = version_line();
        assert!(
            line.starts_with(&format!("legion-app {}", env!("CARGO_PKG_VERSION"))),
            "unexpected version banner: {line}"
        );
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn early_second_instance_defers_before_content_server_or_transfer_queue_setup()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let data_dir = dir.path();
        let updates_dir = data_dir.join("updates");
        let transfers_dir = data_dir.join("transfers");

        // No active update lock -> normal launch proceeds.
        assert!(!should_defer_to_active_update_in(
            &updates_dir,
            false,
            false
        ));

        // Hold an active verify-only close-update lock (as Instance 1 does during swap).
        let lock = updater::desktop::try_acquire_update_lock(&updates_dir, 202611250225, true)?
            .ok_or("expected active update lock")?;

        // Normal second launch MUST defer immediately, request interactive reopen after the
        // headless swap completes, and never touch the transfers directory or queue.json.
        assert!(should_defer_to_active_update_in(&updates_dir, false, false));
        assert!(
            updates_dir
                .join(updater::desktop::REOPEN_REQUESTED_FILENAME)
                .is_file(),
            "second interactive launch during verify_only update must leave reopen-requested"
        );
        assert!(
            !transfers_dir.exists(),
            "deferred second instance must exit before TransferManager creates transfers/queue.json"
        );

        // Verify-only probes and supervised launches MUST NOT defer to their own update lock.
        assert!(!should_defer_to_active_update_in(&updates_dir, true, false));
        assert!(!should_defer_to_active_update_in(&updates_dir, false, true));

        drop(lock);
        assert!(!should_defer_to_active_update_in(
            &updates_dir,
            false,
            false
        ));

        // Normal start clears any leftover `reopen-requested` flag.
        updater::desktop::clear_reopen_marker(&updates_dir);
        assert!(
            !updates_dir
                .join(updater::desktop::REOPEN_REQUESTED_FILENAME)
                .exists()
        );

        // Stale (> 3 minutes) or future-dated update.lock MUST NOT block startup, MUST clear the
        // lock file, and MUST record `stale-lock.json` so Updates reports an unfinished update.
        let now: u64 = 1_800_000_000;
        let future_lock = updater::desktop::UpdateLockState {
            owner_pid: std::process::id(),
            supervisor_pid: Some(std::process::id()),
            target_sequence: 202611250226,
            stage: "supervising".to_owned(),
            verify_only: false,
            started_unix: now + 300,
        };
        std::fs::write(
            updates_dir.join(updater::desktop::UPDATE_LOCK_FILENAME),
            serde_json::to_vec(&future_lock)?,
        )?;
        assert!(
            !should_defer_to_active_update_in_at(&updates_dir, false, false, now),
            "future-dated update.lock must never block startup"
        );
        assert!(
            !updates_dir
                .join(updater::desktop::UPDATE_LOCK_FILENAME)
                .exists(),
            "future-dated update.lock must be cleared"
        );
        assert!(
            updates_dir
                .join(updater::desktop::STALE_LOCK_MARKER_FILENAME)
                .is_file(),
            "clearing a stale or future lock must leave stale-lock.json for Updates"
        );
        Ok(())
    }
}

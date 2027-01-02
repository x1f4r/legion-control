//! Desktop transfer platform (Linux, macOS, Windows):
//! - Downloads land in the user's Downloads folder with atomic no-overwrite placement
//!   (`name (2).ext` on collision) and OS download safety marks (Windows Zone.Identifier /
//!   macOS quarantine).
//! - "Open in another app" stages a file from another machine into a size- and age-bounded app
//!   cache and launches the system opener (`open`), refusing executable and installer extensions.
//!   A file on this computer opens where it is ([`TransferPlatform::open_in_place`]), and the
//!   launcher's real answer is reported: `no_handler` only on evidence, `failed` otherwise.
//! - "Show in folder" opens the file manager with the item selected (Finder, Explorer, or the
//!   freedesktop `FileManager1` service, falling back to the containing folder).
//! - Uploads use the native OS file dialog (`rfd`).
//! - Closing the window while transfers are running hides the window, sends a system notification,
//!   and exits automatically once no active transfers remain; quitting outright prompts for
//!   confirmation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

use serde_json::json;

use tauri::{AppHandle, Emitter, Manager};

use crate::backend::{AppError, BoxFuture, ErrorCode};
use crate::notify;
use crate::transfers::desktop_share::DesktopShares;
use crate::transfers::file_policy::{
    MAX_OPEN_EXTERNALLY_CACHE_AGE, MAX_OPEN_EXTERNALLY_CACHE_BYTES,
    MAX_OPEN_EXTERNALLY_CACHE_FILES, REFUSED_OPEN_HINT, REFUSED_OPEN_MESSAGE, can_open_file_name,
    make_room_in_open_cache, mime_for_file_name, place_file_without_overwrite, prune_cache_dir,
    sanitize_file_name, upload_file_name, validate_child_in_dir,
};
#[cfg(any(windows, test))]
use crate::transfers::local::shell_path_from_canonical;
#[cfg(windows)]
use crate::transfers::local::{GONE_HINT, GONE_MESSAGE, NO_PERMISSION_HINT, NO_PERMISSION_MESSAGE};
use crate::transfers::share::{NativeShare, parse_share_path};
use crate::transfers::{
    BatchNotice, DeviceTransfer, FileUploadSource, OPEN_TO_GO_ON, PickedUploadFile,
    QueueNotificationSummary, TransferDirection, TransferManager, TransferPlatform,
    UploadByteSource,
};

/// What became of the transfers that were unfinished when the window was closed.
#[derive(Default)]
struct Drain {
    /// Transfers that failed and that were cancelled since the app started.
    ended: (usize, usize),
    /// The same two counts when the window was closed, until the queue is done or the window is
    /// back.
    closed_at: Option<(usize, usize)>,
}

impl Drain {
    /// The window was closed. `before` is the queue the choice to go on was made on, and `now` the
    /// one after it: what ended in between is done without another word from the queue.
    fn close(
        &mut self,
        before: &QueueNotificationSummary,
        now: &QueueNotificationSummary,
    ) -> Option<(&'static str, String)> {
        self.closed_at = Some((before.failed_since_start, before.cancelled_since_start));
        self.update(now)
    }

    fn reopen(&mut self) {
        self.closed_at = None;
    }

    /// Takes in the queue's latest state. Returns the closing notice, title and text, once nothing
    /// of a closed app's queue moves any more.
    fn update(&mut self, summary: &QueueNotificationSummary) -> Option<(&'static str, String)> {
        self.ended = (
            self.ended.0.max(summary.failed_since_start),
            self.ended.1.max(summary.cancelled_since_start),
        );
        if summary.active_count > 0 || summary.cancelling_count > 0 {
            return None;
        }
        let (failed_before, cancelled_before) = self.closed_at.take()?;
        let failed = self.ended.0 - failed_before;
        let cancelled = self.ended.1 - cancelled_before;
        let missing = match (failed, cancelled) {
            (0, 0) => String::new(),
            (0, _) => format!("{cancelled} cancelled. "),
            (_, 0) => format!("{failed} failed. "),
            _ => format!("{failed} failed, {cancelled} cancelled. "),
        };
        Some(if summary.paused_count > 0 {
            // What waits for a silent machine nobody paused.
            let title = if summary.can_pause {
                "Not everything arrived"
            } else {
                "Transfers paused"
            };
            (title, format!("{missing}{OPEN_TO_GO_ON}"))
        } else if failed > 0 {
            (
                "Not everything arrived",
                format!("{missing}Open Legion to see why."),
            )
        } else if cancelled > 0 {
            ("Transfers finished", missing.trim_end().to_owned())
        } else {
            ("Transfers finished", "Everything has arrived.".to_owned())
        })
    }
}

/// Desktop implementation of [`TransferPlatform`].
pub struct DesktopTransferPlatform {
    app: AppHandle,
    downloads_dir: PathBuf,
    cache_dir: PathBuf,
    shares: DesktopShares,
    drain: Mutex<Drain>,
    /// While the closed app only finishes its queue, one notice at the end stands for all.
    quiet: AtomicBool,
    exit_requested: Arc<AtomicBool>,
}

impl DesktopTransferPlatform {
    /// Creates the desktop transfer platform bound to `app` and prunes stale cache files.
    pub fn new(app: AppHandle, data_dir: &Path, exit_requested: Arc<AtomicBool>) -> Self {
        let downloads_dir = app
            .path()
            .download_dir()
            .ok()
            .unwrap_or_else(|| data_dir.join("Downloads"));
        let cache_dir = app
            .path()
            .app_cache_dir()
            .ok()
            .unwrap_or_else(|| data_dir.join("cache"))
            .join("open-externally");
        prune_cache_dir(
            &cache_dir,
            MAX_OPEN_EXTERNALLY_CACHE_FILES,
            MAX_OPEN_EXTERNALLY_CACHE_AGE,
            MAX_OPEN_EXTERNALLY_CACHE_BYTES,
        );
        Self {
            app,
            downloads_dir,
            cache_dir,
            shares: DesktopShares::load(data_dir),
            drain: Mutex::new(Drain::default()),
            quiet: AtomicBool::new(false),
            exit_requested,
        }
    }

    /// Folder holding the copies opened in another app, for the debug-only CI open check.
    #[cfg(debug_assertions)]
    pub fn open_externally_cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    fn drain(&self) -> std::sync::MutexGuard<'_, Drain> {
        self.drain
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Marks that the user closed the window while transfers are still active so the app hides and
    /// exits automatically once the queue drains. `before` is the queue from before it was found
    /// to be active.
    pub fn mark_hidden_for_drain(
        &self,
        transfers: &TransferManager,
        before: &QueueNotificationSummary,
    ) {
        self.quiet.store(true, Ordering::SeqCst);
        let notice = {
            // Held while the queue is read, so a later change of it finds the window closed.
            let mut drain = self.drain();
            drain.close(before, &transfers.notification_summary())
        };
        match notice {
            Some(notice) => self.finish_drain(notice),
            None => notify::post(
                &self.app,
                "Still transferring",
                "Legion closes by itself when everything has arrived.",
            ),
        }
    }

    /// Says how the closed app's queue ended, then quits.
    fn finish_drain(&self, (title, text): (&'static str, String)) {
        notify::post(&self.app, title, &text);
        let app = self.app.clone();
        let exit_requested = Arc::clone(&self.exit_requested);
        crate::transfers::spawn_bg(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            // If the app is already quitting or the session is ending, never start a close-time
            // update supervisor that the OS will immediately terminate.
            if exit_requested.load(Ordering::SeqCst) {
                return;
            }
            // If the user reopened the window or started a new transfer during the grace
            // period, stay running instead of exiting or installing an update under them.
            if app
                .try_state::<crate::transfers::SharedTransfers>()
                .is_some_and(|t| t.0.has_active_work())
            {
                return;
            }
            if app
                .get_webview_window("main")
                .and_then(|w| w.is_visible().ok())
                == Some(true)
            {
                return;
            }
            if !exit_requested.load(Ordering::SeqCst)
                && let (Some(updater), Some(backend), Some(transfers)) = (
                    app.try_state::<crate::updater::SharedUpdater>(),
                    app.try_state::<crate::commands::SharedBackend>(),
                    app.try_state::<crate::transfers::SharedTransfers>(),
                )
            {
                let updater = Arc::clone(&updater.0);
                let backend = Arc::clone(&backend.0);
                let transfers = Arc::clone(&transfers.0);
                let spawned = tokio::task::spawn_blocking(move || {
                    crate::try_spawn_close_install_after_drain(
                        &updater,
                        backend.as_ref(),
                        &transfers,
                    )
                })
                .await
                .unwrap_or(false);
                if spawned {
                    if let (Some(transfers), Some(content), Some(backend)) = (
                        app.try_state::<crate::transfers::SharedTransfers>(),
                        app.try_state::<crate::content::SharedContentServer>(),
                        app.try_state::<crate::commands::SharedBackend>(),
                    ) {
                        crate::commands::quiesce_for_update_exit(
                            &transfers.0,
                            &content.0,
                            &backend.0,
                            crate::UPDATE_EXIT_QUIESCE_TIMEOUT,
                        )
                        .await;
                    }
                    tauri_plugin_single_instance::destroy(&app);
                }
            }
            app.exit(0);
        });
    }

    /// Clears the hidden-for-drain flag when the user reopens the main window (e.g. second launch
    /// or macOS dock click).
    pub fn clear_hidden_for_drain(&self) {
        self.drain().reopen();
        self.quiet.store(false, Ordering::SeqCst);
    }

    /// Takes files handed over from outside and tells the page to ask where they go.
    pub fn offer_files(&self, paths: &[PathBuf]) -> bool {
        let in_use = self
            .app
            .try_state::<crate::transfers::SharedTransfers>()
            .map(|transfers| transfers.0.shares_in_use())
            .unwrap_or_default();
        let offered = self.shares.offer(paths, &in_use);
        if offered {
            let _ = self.app.emit("legion://share", json!({}));
        }
        offered
    }
}

async fn choose_upload_files() -> Vec<PathBuf> {
    const TITLE: &str = "Add files to machine";
    #[cfg(target_os = "linux")]
    if let Some(paths) = crate::linux_desktop::choose_files(crate::linux_desktop::FileQuestion {
        title: TITLE,
        multiple: true,
        only: None,
    })
    .await
    {
        return paths;
    }
    rfd::AsyncFileDialog::new()
        .set_title(TITLE)
        .pick_files()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|handle| handle.path().to_path_buf())
        .collect()
}

impl TransferPlatform for DesktopTransferPlatform {
    fn pick_upload_files(&self) -> BoxFuture<'_, Result<Vec<PickedUploadFile>, AppError>> {
        Box::pin(async move {
            let paths = choose_upload_files().await;
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                let name = path
                    .file_name()
                    .map(|s| upload_file_name(&s.to_string_lossy()))
                    .unwrap_or_default();
                let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let mime = Some(mime_for_file_name(&name).to_owned());
                out.push(PickedUploadFile {
                    local_path: path.to_string_lossy().into_owned(),
                    name,
                    size,
                    mime,
                });
            }
            Ok(out)
        })
    }

    fn finalize_download<'a>(
        &'a self,
        id: &'a str,
        part_path: &'a Path,
        file_name: &'a str,
        _mime: Option<&'a str>,
        open_after_done: bool,
    ) -> BoxFuture<'a, Result<String, AppError>> {
        Box::pin(async move {
            let dir = if open_after_done {
                make_room_in_open_cache(&self.cache_dir, part_path);
                &self.cache_dir
            } else {
                &self.downloads_dir
            };
            let safe = sanitize_file_name(file_name);
            let target_name = if open_after_done {
                format!("{id}-{safe}")
            } else {
                safe
            };
            let dst =
                place_file_without_overwrite(part_path, dir, &target_name, open_after_done).await?;
            Ok(dst.to_string_lossy().into_owned())
        })
    }

    fn cached_file_exists<'a>(
        &'a self,
        local_path: &'a str,
        expected_size: u64,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let path = PathBuf::from(local_path);
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                return false;
            };
            let Ok(expected) = validate_child_in_dir(&self.cache_dir, name) else {
                return false;
            };
            if expected != path {
                return false;
            }
            tokio::fs::metadata(&path)
                .await
                .map(|m| m.is_file() && m.len() == expected_size)
                .unwrap_or(false)
        })
    }

    fn open_local_file<'a>(
        &'a self,
        local_path: &'a str,
        _mime: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let path = PathBuf::from(local_path);
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if !can_open_file_name(file_name) {
                return Err(AppError::new(ErrorCode::Denied, REFUSED_OPEN_MESSAGE)
                    .with_hint(REFUSED_OPEN_HINT));
            }
            if !path.is_file() {
                return Err(AppError::new(
                    ErrorCode::NotFound,
                    format!("Downloaded file is no longer at {}.", path.display()),
                )
                .with_hint("Download the file again if it was moved or removed."));
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            return open::that_detached(&path).map_err(|err| {
                AppError::new(
                    ErrorCode::Failed,
                    format!("Could not open {} in another app: {err}.", path.display()),
                )
                .with_hint("Download the file to save it instead.")
            });
            // Without the libraries of an AppImage, which would break the other app.
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            tokio::task::spawn_blocking(move || open_in_place_linux(&path))
                .await
                .map_err(|err| {
                    AppError::new(
                        ErrorCode::Internal,
                        format!("The opener stopped unexpectedly: {err}."),
                    )
                })?
        })
    }

    fn open_in_place<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, Result<(), AppError>> {
        let path = path.to_path_buf();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || open_in_place_blocking(&path))
                .await
                .map_err(|err| {
                    AppError::new(
                        ErrorCode::Internal,
                        format!("The opener stopped unexpectedly: {err}."),
                    )
                })?
        })
    }

    fn show_in_folder<'a>(&'a self, local_path: &'a str) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let path = PathBuf::from(local_path);
            if !path.exists() {
                return Err(AppError::new(
                    ErrorCode::NotFound,
                    format!("Downloaded file is no longer at {}.", path.display()),
                )
                .with_hint("Download the file again if it was moved or removed."));
            }
            #[cfg(target_os = "macos")]
            {
                let mut cmd = Command::new("/usr/bin/open");
                // An absolute path cannot be mistaken for an option. A root is opened itself.
                match reveal_target(&path) {
                    Reveal::Select { item, .. } => cmd.arg("-R").arg(item),
                    Reveal::Open(root) => cmd.arg(root),
                };
                tokio::task::spawn_blocking(move || {
                    let outcome = run_and_wait(cmd, MAC_OPEN_WAIT).map_err(|err| {
                        AppError::new(
                            ErrorCode::Failed,
                            format!("Could not show {} in Finder: {err}.", path.display()),
                        )
                    })?;
                    if outcome.still_running || outcome.exit_code == Some(0) {
                        Ok(())
                    } else {
                        Err(launch_failed_error(
                            "open",
                            outcome.exit_code,
                            &outcome.stderr,
                        ))
                    }
                })
                .await
                .map_err(|err| {
                    AppError::new(
                        ErrorCode::Internal,
                        format!("The Finder request stopped unexpectedly: {err}."),
                    )
                })?
            }
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;

                // Explorer parses its own command line: the path must be quoted inside the one
                // `/select,` argument, or a space or comma in it ends the path early. Explorer's
                // exit code means nothing, so only a failure to start it is reported.
                let arg = explorer_arg(&path.to_string_lossy());
                Command::new("explorer.exe")
                    .raw_arg(arg)
                    .spawn()
                    .map_err(|err| {
                        AppError::new(
                            ErrorCode::Failed,
                            format!("Could not show {} in Explorer: {err}.", path.display()),
                        )
                    })?;
                Ok(())
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                tokio::task::spawn_blocking(move || show_in_folder_linux(&path))
                    .await
                    .map_err(|err| {
                        AppError::new(
                            ErrorCode::Internal,
                            format!("The file manager request stopped unexpectedly: {err}."),
                        )
                    })?
            }
        })
    }

    fn open_upload_source<'a>(
        &'a self,
        local_path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn UploadByteSource>, AppError>> {
        Box::pin(async move {
            let path = match parse_share_path(local_path) {
                Some((share_id, n)) => self.shares.path(share_id, n)?,
                None => PathBuf::from(local_path),
            };
            let source = FileUploadSource::open(&path).await?;
            Ok(Box::new(source) as Box<dyn UploadByteSource>)
        })
    }

    fn take_pending_share(
        &self,
        _wait: bool,
    ) -> BoxFuture<'_, Result<Option<NativeShare>, AppError>> {
        Box::pin(async { Ok(self.shares.take()) })
    }

    fn release_share<'a>(&'a self, share_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move { self.shares.release(share_id) })
    }

    fn device_noun(&self) -> String {
        "computer".to_owned()
    }

    fn on_transfer_completed(&self, transfer: &DeviceTransfer) {
        if self.quiet.load(Ordering::SeqCst) {
            return;
        }
        let end = match transfer.direction {
            TransferDirection::Download => "Saved to Downloads".to_owned(),
            TransferDirection::Upload => format!("Sent to {}", transfer.machine),
        };
        notify::when_away(&self.app, &end, &transfer.name);
    }

    fn on_batch_finished(&self, notice: &BatchNotice) {
        if !self.quiet.load(Ordering::SeqCst) {
            notify::when_away(&self.app, &notice.title, &notice.text);
        }
    }

    fn on_queue_updated(&self, summary: QueueNotificationSummary) {
        let notice = self.drain().update(&summary);
        if let Some(notice) = notice {
            self.finish_drain(notice);
        }
    }
}

/// How long a Linux launcher may run before the open counts as handed off. Generic `xdg-open`
/// runs the app in the foreground on some desktops, so a launcher still running is not a failure.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const LINUX_LAUNCH_WAIT: Duration = Duration::from_millis(1500);

/// How long `/usr/bin/open` may take; it normally returns in well under a second.
#[cfg(target_os = "macos")]
const MAC_OPEN_WAIT: Duration = Duration::from_secs(5);

/// How long each `xdg-mime` query may take while classifying a failed launch.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const XDG_MIME_WAIT: Duration = Duration::from_secs(2);

/// Most bytes of a launcher's standard error kept for technical details (the end is kept).
#[cfg(unix)]
const STDERR_KEEP_BYTES: usize = 4096;

/// The plain sentence for a launch that failed for a reason other than a missing app. The card
/// above it already says the open failed, so this says what went wrong.
const LAUNCH_FAILED_MESSAGE: &str = "This computer couldn't start an app for this file.";

/// What a launch attempt ended as.
#[cfg(any(unix, test))]
#[derive(Debug, PartialEq, Eq)]
enum OpenVerdict {
    /// The app started (or the launcher handed the file off and is still running).
    Opened,
    /// Evidence shows no app handles this file type.
    NoHandler,
    /// The launcher failed for another reason.
    Failed,
}

/// Classifies a finished or still-running Linux launcher. `default_handler` is what
/// `xdg-mime query default` printed for the file's type: `Some("")` is evidence that no app
/// handles it, `None` means the question could not be answered, which is never taken as evidence.
/// Only `xdg-open`'s "no tool for this" (3) and "the action failed" (4) can mean a missing app;
/// any other exit is a failure of its own, whatever `xdg-mime` says.
#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
fn classify_linux_launch(
    exit_code: Option<i32>,
    still_running: bool,
    default_handler: Option<&str>,
) -> OpenVerdict {
    if still_running || exit_code == Some(0) {
        return OpenVerdict::Opened;
    }
    match default_handler {
        Some(handler) if is_no_handler_exit(exit_code) && handler.trim().is_empty() => {
            OpenVerdict::NoHandler
        }
        _ => OpenVerdict::Failed,
    }
}

/// `xdg-open`'s exit codes that can mean no app handles the type: 3 (a required tool was not
/// found) and 4 (the action failed).
#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
fn is_no_handler_exit(exit_code: Option<i32>) -> bool {
    matches!(exit_code, Some(3 | 4))
}

/// Classifies `/usr/bin/open`: LaunchServices reports a missing handler as `-10814` or with "No
/// application knows how to open" on standard error.
#[cfg(any(target_os = "macos", test))]
fn classify_macos_open(exit_code: Option<i32>, still_running: bool, stderr: &str) -> OpenVerdict {
    if still_running || exit_code == Some(0) {
        return OpenVerdict::Opened;
    }
    if stderr.contains("-10814") || stderr.contains("No application knows how to open") {
        OpenVerdict::NoHandler
    } else {
        OpenVerdict::Failed
    }
}

/// The `no_handler` error: evidence says no app on this computer handles the file's type.
fn no_handler_error() -> AppError {
    AppError::new(
        ErrorCode::Unsupported,
        "No app on this computer can open this file.",
    )
    .with_hint("Show the file in its folder to choose an app yourself.")
    .with_details(json!({ "reason": "no_handler" }))
}

/// The error for a launcher that failed for a reason other than a missing handler, with the
/// one-line technical reason for the details view.
#[cfg(any(unix, test))]
fn launch_failed_error(launcher: &str, exit_code: Option<i32>, stderr: &str) -> AppError {
    let status = exit_code.map_or_else(
        || "was stopped by a signal".to_owned(),
        |code| format!("exited with status {code}"),
    );
    let last_line = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let detail = if last_line.is_empty() {
        format!("{launcher} {status}.")
    } else {
        format!("{launcher} {status}: {last_line}")
    };
    AppError::new(ErrorCode::Failed, LAUNCH_FAILED_MESSAGE)
        .with_hint("Try again, or show the file in its folder and open it from there.")
        .with_details(json!({
            "reason": "launch_failed",
            "launcher": launcher,
            "exit_code": exit_code,
            "detail": detail,
            "stderr": stderr,
        }))
}

/// Opens `path` in its default app and waits for the operating system's answer.
fn open_in_place_blocking(path: &Path) -> Result<(), AppError> {
    #[cfg(target_os = "windows")]
    {
        open_in_place_windows(path)
    }
    #[cfg(target_os = "macos")]
    {
        open_in_place_macos(path)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        open_in_place_linux(path)
    }
}

#[cfg(target_os = "windows")]
fn open_in_place_windows(path: &Path) -> Result<(), AppError> {
    use legion_os::shell_open::{ShellOpenError, open_path};

    let shell_path = path.to_str().map_or_else(
        || path.to_path_buf(),
        |p| PathBuf::from(shell_path_from_canonical(p)),
    );
    match open_path(&shell_path) {
        // The user closed Windows' own picker: nothing to report, back to idle.
        Ok(()) | Err(ShellOpenError::Cancelled) => Ok(()),
        Err(ShellOpenError::NoAssociation) => Err(no_handler_error()),
        Err(ShellOpenError::NotFound) => {
            Err(AppError::new(ErrorCode::NotFound, GONE_MESSAGE).with_hint(GONE_HINT))
        }
        Err(ShellOpenError::AccessDenied) => {
            Err(AppError::new(ErrorCode::Denied, NO_PERMISSION_MESSAGE)
                .with_hint(NO_PERMISSION_HINT))
        }
        Err(ShellOpenError::Other(code)) => {
            Err(AppError::new(ErrorCode::Failed, LAUNCH_FAILED_MESSAGE)
                .with_hint("Try again, or show the file in its folder and open it from there.")
                .with_details(json!({
                    "reason": "launch_failed",
                    "launcher": "ShellExecuteExW",
                    "win32_error": code,
                    "detail": format!("ShellExecuteExW failed with Win32 error {code}."),
                })))
        }
    }
}

#[cfg(target_os = "macos")]
fn open_in_place_macos(path: &Path) -> Result<(), AppError> {
    let mut cmd = Command::new("/usr/bin/open");
    // An absolute path cannot be mistaken for an option.
    cmd.arg(path);
    let outcome = run_and_wait(cmd, MAC_OPEN_WAIT).map_err(|err| {
        AppError::new(
            ErrorCode::Failed,
            format!("Could not start /usr/bin/open: {err}."),
        )
    })?;
    match classify_macos_open(outcome.exit_code, outcome.still_running, &outcome.stderr) {
        OpenVerdict::Opened => Ok(()),
        OpenVerdict::NoHandler => Err(no_handler_error()),
        OpenVerdict::Failed => Err(launch_failed_error(
            "open",
            outcome.exit_code,
            &outcome.stderr,
        )),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn open_in_place_linux(path: &Path) -> Result<(), AppError> {
    open_in_place_linux_with_env(path, std::env::vars_os())
}

/// [`open_in_place_linux`] with the app's environment passed in, so tests can poison it.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn open_in_place_linux_with_env<I>(path: &Path, raw_env: I) -> Result<(), AppError>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let env = crate::child_env::build_sanitized_unix_env(raw_env, None);
    let Some((launcher, cmd)) = linux_launcher(path, &env) else {
        return Err(AppError::new(
            ErrorCode::Unsupported,
            "This desktop has no way to open files from apps.",
        )
        .with_hint("Install xdg-utils.")
        .with_details(json!({ "reason": "no_opener" })));
    };
    let outcome = run_and_wait(cmd, LINUX_LAUNCH_WAIT).map_err(|err| {
        AppError::new(
            ErrorCode::Failed,
            format!("Could not start {launcher}: {err}."),
        )
    })?;
    if outcome.still_running || outcome.exit_code == Some(0) {
        return Ok(());
    }
    let default_handler = is_no_handler_exit(outcome.exit_code)
        .then(|| xdg_default_handler(path, &env))
        .flatten();
    match classify_linux_launch(
        outcome.exit_code,
        outcome.still_running,
        default_handler.as_deref(),
    ) {
        OpenVerdict::Opened => Ok(()),
        OpenVerdict::NoHandler => Err(no_handler_error()),
        OpenVerdict::Failed => Err(launch_failed_error(
            &launcher,
            outcome.exit_code,
            &outcome.stderr,
        )),
    }
}

/// The first desktop launcher the `open` crate knows (`xdg-open`, `gio open`, `gnome-open`,
/// `kde-open`, `wslview`) that exists on the sanitized `PATH`, as a command with the sanitized
/// environment. The user's locale is kept: the app or file manager it starts inherits it.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn linux_launcher(
    path: &Path,
    env: &crate::child_env::SanitizedUnixEnv,
) -> Option<(String, Command)> {
    open::commands(path).into_iter().find_map(|candidate| {
        let program = candidate.get_program().to_owned();
        let resolved = find_on_path(&program, &env.relaunch_path)?;
        let mut cmd = sanitized_command(&resolved, env);
        cmd.args(candidate.get_args());
        Some((program.to_string_lossy().into_owned(), cmd))
    })
}

/// Asks `xdg-mime` which app handles `path`'s type. `Some("")` means none does; `None` means the
/// question could not be answered (no `xdg-mime`, no type, an error, or no answer in time).
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn xdg_default_handler(path: &Path, env: &crate::child_env::SanitizedUnixEnv) -> Option<String> {
    let xdg_mime = find_on_path(std::ffi::OsStr::new("xdg-mime"), &env.relaunch_path)?;
    let mime = query_stdout(
        &xdg_mime,
        &["query".as_ref(), "filetype".as_ref(), path.as_os_str()],
        env,
    )?;
    if mime.is_empty() {
        return None;
    }
    query_stdout(
        &xdg_mime,
        &["query".as_ref(), "default".as_ref(), mime.as_ref()],
        env,
    )
}

/// Runs `program args` with the sanitized environment and returns its trimmed standard output
/// when it exits successfully within [`XDG_MIME_WAIT`].
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn query_stdout(
    program: &Path,
    args: &[&std::ffi::OsStr],
    env: &crate::child_env::SanitizedUnixEnv,
) -> Option<String> {
    use std::process::Stdio;

    let mut cmd = sanitized_command(program, env);
    // Only this query runs in the C locale, so its output reads the same everywhere.
    cmd.args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("legion-xdg-mime".to_owned())
        .spawn(move || {
            let _ = tx.send(cmd.output());
        })
        .ok()?;
    let output = rx.recv_timeout(XDG_MIME_WAIT).ok()?.ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// A command for `program` that inherits nothing from the app's own environment but the
/// sanitized session variables (the user's `LANG` and `LC_*` among them) and the sanitized `PATH`.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn sanitized_command(program: &Path, env: &crate::child_env::SanitizedUnixEnv) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .envs(&env.session_vars)
        .env("PATH", &env.relaunch_path);
    cmd
}

/// Finds an executable `program` in the directories of `path_list`.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn find_on_path(program: &std::ffi::OsStr, path_list: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    std::env::split_paths(path_list)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// How a launcher run ended, as far as the app waited for it.
#[cfg(unix)]
struct LaunchOutcome {
    /// Exit status when it finished (`None` when stopped by a signal or still running).
    exit_code: Option<i32>,
    /// True when it was still running when the wait ended; a reaper thread waits for it.
    still_running: bool,
    /// The end of its standard error, at most [`STDERR_KEEP_BYTES`].
    stderr: String,
}

/// Starts `cmd` with no input, discarded output and captured standard error, then waits up to
/// `wait` for it to exit. A command still running is left to a reaper thread, which waits for
/// it so it never lingers as a zombie. Standard error is drained to its end by a thread of its
/// own, because an app the launcher starts in the foreground inherits it and could otherwise
/// block on a full pipe; only the last [`STDERR_KEEP_BYTES`] are kept.
#[cfg(unix)]
fn run_and_wait(mut cmd: Command, wait: Duration) -> std::io::Result<LaunchOutcome> {
    use std::io::Read;
    use std::process::Stdio;
    use std::sync::Mutex;
    use std::sync::mpsc;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let (drained_tx, drained_rx) = mpsc::channel::<()>();
    if let Some(mut pipe) = child.stderr.take() {
        let captured = Arc::clone(&captured);
        std::thread::Builder::new()
            .name("legion-open-stderr".to_owned())
            .spawn(move || {
                let mut buf = [0u8; 1024];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut kept = captured.lock().unwrap_or_else(|p| p.into_inner());
                    kept.extend_from_slice(&buf[..n]);
                    let excess = kept.len().saturating_sub(STDERR_KEEP_BYTES);
                    kept.drain(..excess);
                }
                let _ = drained_tx.send(());
            })?;
    }
    let (status_tx, status_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("legion-open-reaper".to_owned())
        .spawn(move || {
            let _ = status_tx.send(child.wait());
        })?;
    let (exit_code, still_running) = match status_rx.recv_timeout(wait) {
        Ok(status) => {
            let status = status?;
            // Give the standard error a moment to reach its end before reading what came.
            let _ = drained_rx.recv_timeout(Duration::from_millis(200));
            (status.code(), false)
        }
        Err(_) => (None, true),
    };
    let stderr = {
        let kept = captured.lock().unwrap_or_else(|p| p.into_inner());
        String::from_utf8_lossy(&kept).into_owned()
    };
    Ok(LaunchOutcome {
        exit_code,
        still_running,
        stderr,
    })
}

/// Reveals `path` with the item selected through the freedesktop `FileManager1` service on the
/// session bus. Without a session bus, or when no file manager answers within
/// [`SHOW_ITEMS_WAIT`], the containing folder is opened instead. A root has no folder above it,
/// so it is opened itself.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn show_in_folder_linux(path: &Path) -> Result<(), AppError> {
    match reveal_target(path) {
        Reveal::Open(root) => open_folder_linux(root, std::env::vars_os()),
        Reveal::Select { item, folder } => {
            if show_items_over_dbus(item) {
                return Ok(());
            }
            open_folder_linux(folder, std::env::vars_os())
        }
    }
}

/// Opens `folder` in the file manager with the first launcher on the sanitized `PATH`.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn open_folder_linux<I>(folder: &Path, raw_env: I) -> Result<(), AppError>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let env = crate::child_env::build_sanitized_unix_env(raw_env, None);
    let Some((launcher, cmd)) = linux_launcher(folder, &env) else {
        return Err(AppError::new(
            ErrorCode::Unsupported,
            "This desktop has no way to open folders from apps.",
        )
        .with_hint("Install xdg-utils.")
        .with_details(json!({ "reason": "no_opener" })));
    };
    let outcome = run_and_wait(cmd, LINUX_LAUNCH_WAIT).map_err(|err| {
        AppError::new(
            ErrorCode::Failed,
            format!("Could not start {launcher}: {err}."),
        )
    })?;
    if outcome.still_running || outcome.exit_code == Some(0) {
        Ok(())
    } else {
        Err(launch_failed_error(
            &launcher,
            outcome.exit_code,
            &outcome.stderr,
        ))
    }
}

/// Calls `org.freedesktop.FileManager1.ShowItems([uri], "")`. Returns false when there is no
/// session bus, no file manager owns the name, the call fails, or no answer comes within
/// [`SHOW_ITEMS_WAIT`]; a late answer is left to its own thread.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn show_items_over_dbus(path: &Path) -> bool {
    let uri = file_uri(path);
    let (tx, rx) = std::sync::mpsc::channel();
    let started = std::thread::Builder::new()
        .name("legion-show-items".to_owned())
        .spawn(move || {
            let shown = zbus::blocking::Connection::session().is_ok_and(|conn| {
                conn.call_method(
                    Some("org.freedesktop.FileManager1"),
                    "/org/freedesktop/FileManager1",
                    Some("org.freedesktop.FileManager1"),
                    "ShowItems",
                    &(vec![uri.as_str()], ""),
                )
                .is_ok()
            });
            let _ = tx.send(shown);
        });
    started.is_ok() && rx.recv_timeout(SHOW_ITEMS_WAIT).unwrap_or(false)
}

/// How long the file manager may take to answer `ShowItems` before the folder is opened instead.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const SHOW_ITEMS_WAIT: Duration = Duration::from_secs(2);

/// What showing an item asks the file manager for.
#[cfg(any(not(target_os = "windows"), test))]
#[derive(Debug, PartialEq, Eq)]
enum Reveal<'a> {
    /// The item, selected in the folder that holds it.
    Select {
        /// The file or folder to select.
        item: &'a Path,
        /// The folder that holds it, opened when selecting is not possible.
        folder: &'a Path,
    },
    /// A root (`/`, a drive, a share), which has no folder above it: opened itself.
    Open(&'a Path),
}

/// Whether `path` is shown selected in its folder or, for a root, opened itself.
#[cfg(any(not(target_os = "windows"), test))]
fn reveal_target(path: &Path) -> Reveal<'_> {
    match path.parent() {
        Some(folder) => Reveal::Select { item: path, folder },
        None => Reveal::Open(path),
    }
}

/// `file://` URI for an absolute local path, percent-encoding every byte outside the unreserved
/// set and `/` (spaces, commas, `#`, `%`, `?`, non-ASCII, and the rest).
#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
fn file_uri(path: &Path) -> String {
    use std::fmt::Write as _;

    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().replace('\\', "/").into_bytes();
    let mut uri = String::from("file://");
    for b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            uri.push(char::from(b));
        } else {
            let _ = write!(uri, "%{b:02X}");
        }
    }
    uri
}

/// Explorer's command line for showing `path`: `/select,"<path>"` with the item selected, after
/// the verbatim prefix that path canonicalization adds and any trailing backslash are removed (a
/// backslash before the closing quote would escape it). A drive root such as `D:\` has no folder
/// above it and is opened as it is, unquoted, since it holds no space; a share root
/// `\\nas\share` is opened quoted. Windows paths cannot contain `"`, so quoting is enough.
#[cfg(any(windows, test))]
fn explorer_arg(path: &str) -> String {
    let shell = shell_path_from_canonical(path);
    let trimmed = shell.trim_end_matches('\\');
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return format!("{trimmed}\\");
    }
    let is_share_root = trimmed
        .strip_prefix(r"\\")
        .is_some_and(|rest| rest.split('\\').filter(|p| !p.is_empty()).count() == 2);
    if is_share_root {
        return format!("\"{trimmed}\"");
    }
    format!("/select,\"{trimmed}\"")
}

/// Shows a native confirmation dialog before quitting outright while transfers are still active.
/// Returns `true` when the user confirmed quitting.
pub fn confirm_quit_with_active_transfers() -> bool {
    // Allow automated headless debug tests to inspect quit handling without blocking on a modal
    // dialog. Completely absent in release builds.
    #[cfg(debug_assertions)]
    if let Ok(mode) = std::env::var("LEGION_APP_TEST_QUIT_CONFIRM") {
        return mode == "allow";
    }
    let choice = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Transfers in progress")
        .set_description(
            "Downloads or uploads are still running. Quit Legion anyway? Unfinished transfers will resume the next time you open Legion.",
        )
        .set_buttons(rfd::MessageButtons::OkCancelCustom(
            "Quit".to_owned(),
            "Keep running".to_owned(),
        ))
        .show();
    matches!(choice, rfd::MessageDialogResult::Ok)
        || matches!(choice, rfd::MessageDialogResult::Custom(ref s) if s == "Quit")
}

/// Shows the same native confirmation dialog when the user clicks manual "Update now" while native
/// device transfers, calls, or content streams are active. Returns `true` when confirmed.
pub fn confirm_update_with_active_work() -> bool {
    #[cfg(debug_assertions)]
    if let Ok(mode) = std::env::var("LEGION_APP_TEST_QUIT_CONFIRM") {
        return mode == "allow";
    }
    let choice = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title("Update and restart now?")
        .set_description(
            "Downloads, uploads, or active work are still running in Legion. Installing the update will restart Legion and interrupt them.",
        )
        .set_buttons(rfd::MessageButtons::OkCancelCustom(
            "Update now".to_owned(),
            "Keep running".to_owned(),
        ))
        .show();
    matches!(choice, rfd::MessageDialogResult::Ok)
        || matches!(choice, rfd::MessageDialogResult::Custom(ref s) if s == "Update now")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_closed_app_says_what_did_not_arrive() {
        let queue = |active_count, paused_count, failed, cancelled| QueueNotificationSummary {
            active_count,
            running_count: active_count,
            paused_count,
            cancelling_count: 0,
            failed_since_start: failed,
            cancelled_since_start: cancelled,
            title: String::new(),
            detail: String::new(),
            bytes_done: 0,
            bytes_total: 0,
            indeterminate: false,
            can_pause: false,
            can_resume: false,
            primary_transfer_id: None,
        };
        // Two failed and one was cancelled while the window was still there.
        let closing = |paused, failed: usize, cancelled: usize| {
            let mut drain = Drain::default();
            assert_eq!(drain.update(&queue(0, 0, 2, 1)), None, "the window is open");
            let open = queue(1, paused, 2, 1);
            assert_eq!(drain.close(&open, &open), None);
            assert_eq!(drain.update(&queue(1, paused, 2 + failed, 1)), None);
            let end = queue(0, paused, 2 + failed, 1 + cancelled);
            let notice = drain.update(&end);
            assert_eq!(drain.update(&end), None, "said once");
            notice.unwrap()
        };
        let said = |title, text: &str| (title, text.to_owned());
        assert_eq!(
            closing(0, 0, 0),
            said("Transfers finished", "Everything has arrived.")
        );
        assert_eq!(
            closing(0, 1, 0),
            said(
                "Not everything arrived",
                "1 failed. Open Legion to see why."
            )
        );
        assert_eq!(
            closing(0, 2, 1),
            said(
                "Not everything arrived",
                "2 failed, 1 cancelled. Open Legion to see why."
            )
        );
        assert_eq!(closing(0, 0, 1), said("Transfers finished", "1 cancelled."));
        assert_eq!(
            closing(1, 0, 0),
            said("Transfers paused", "Open Legion to go on.")
        );
        assert_eq!(
            closing(1, 1, 0),
            said("Transfers paused", "1 failed. Open Legion to go on.")
        );

        // A silent machine is not a pause.
        let mut drain = Drain::default();
        drain.close(&queue(1, 0, 0, 0), &queue(1, 0, 0, 0));
        let mut waiting = queue(0, 1, 0, 0);
        waiting.can_pause = true;
        assert_eq!(
            drain.update(&waiting),
            Some(said("Not everything arrived", "Open Legion to go on."))
        );

        let mut reopened = Drain::default();
        reopened.close(&queue(1, 0, 0, 0), &queue(1, 0, 0, 0));
        reopened.reopen();
        assert_eq!(reopened.update(&queue(0, 0, 1, 0)), None);

        // The last transfer ends between the look at the queue and the closing.
        for (failed, title) in [(0, "Transfers finished"), (1, "Not everything arrived")] {
            let mut drain = Drain::default();
            let (before, end) = (queue(1, 0, 2, 0), queue(0, 0, 2 + failed, 0));
            assert_eq!(drain.update(&before), None);
            assert_eq!(drain.update(&end), None, "the window is still open");
            let notice = drain.close(&before, &end);
            assert_eq!(notice.map(|(title, _)| title), Some(title));
            assert_eq!(drain.update(&end), None, "said once");
        }
    }

    #[test]
    fn linux_launch_is_no_handler_only_when_xdg_mime_says_nobody_handles_the_type() {
        assert_eq!(
            classify_linux_launch(Some(0), false, None),
            OpenVerdict::Opened
        );
        assert_eq!(
            classify_linux_launch(None, true, None),
            OpenVerdict::Opened,
            "a launcher still running after the wait has handed the file off"
        );
        assert_eq!(
            classify_linux_launch(Some(4), false, Some("")),
            OpenVerdict::NoHandler
        );
        assert_eq!(
            classify_linux_launch(Some(3), false, Some("  \n")),
            OpenVerdict::NoHandler
        );
        assert_eq!(
            classify_linux_launch(Some(4), false, Some("org.gnome.TextEditor.desktop")),
            OpenVerdict::Failed,
            "a handler exists, so the failure is something else"
        );
        assert_eq!(
            classify_linux_launch(Some(4), false, None),
            OpenVerdict::Failed,
            "an unanswered question is never evidence"
        );
        assert_eq!(
            classify_linux_launch(None, false, Some("")),
            OpenVerdict::Failed,
            "a launcher stopped by a signal says nothing about handlers"
        );
        for other in [1, 2, 5, 127] {
            assert_eq!(
                classify_linux_launch(Some(other), false, Some("")),
                OpenVerdict::Failed,
                "exit {other} is its own failure, whatever xdg-mime says"
            );
        }
    }

    #[test]
    fn macos_open_reports_no_handler_from_launch_services_errors_only() {
        assert_eq!(classify_macos_open(Some(0), false, ""), OpenVerdict::Opened);
        assert_eq!(classify_macos_open(None, true, ""), OpenVerdict::Opened);
        assert_eq!(
            classify_macos_open(
                Some(1),
                false,
                "LSOpenURLsWithRole() failed with error -10814 for the file /Users/me/data/export.xyz."
            ),
            OpenVerdict::NoHandler
        );
        assert_eq!(
            classify_macos_open(
                Some(1),
                false,
                "No application knows how to open URL file:///Users/me/data/export.xyz"
            ),
            OpenVerdict::NoHandler
        );
        assert_eq!(
            classify_macos_open(Some(1), false, "The file /Users/me/x does not exist."),
            OpenVerdict::Failed
        );
    }

    #[test]
    fn failed_launch_errors_carry_the_technical_line_and_no_handler_its_reason() {
        let err = launch_failed_error(
            "xdg-open",
            Some(4),
            "noise\nxdg-open: no method available for opening '/home/me/x'\n\n",
        );
        assert_eq!(err.code, ErrorCode::Failed);
        let details = err.details.unwrap();
        assert_eq!(details["reason"], "launch_failed");
        assert_eq!(details["exit_code"], 4);
        assert_eq!(
            details["detail"],
            "xdg-open exited with status 4: xdg-open: no method available for opening '/home/me/x'"
        );
        let signalled = launch_failed_error("open", None, "");
        assert_eq!(
            signalled.details.unwrap()["detail"],
            "open was stopped by a signal."
        );

        let none = no_handler_error();
        assert_eq!(none.code, ErrorCode::Unsupported);
        assert_eq!(none.details.unwrap()["reason"], "no_handler");
    }

    #[test]
    fn explorer_argument_selects_items_and_opens_roots_without_an_escaped_quote() {
        assert_eq!(
            explorer_arg(r"\\?\C:\Users\me\My Files\a, b.txt"),
            r#"/select,"C:\Users\me\My Files\a, b.txt""#
        );
        assert_eq!(
            explorer_arg(r"\\?\UNC\nas\share\report.pdf"),
            r#"/select,"\\nas\share\report.pdf""#
        );
        assert_eq!(
            explorer_arg(r"C:\Users\me\Docs\"),
            r#"/select,"C:\Users\me\Docs""#,
            "a trailing backslash would escape the closing quote"
        );
        // Review repro: a drive root became `/select,"D:\"`, whose closing quote is escaped.
        assert_eq!(explorer_arg(r"D:\"), r"D:\");
        assert_eq!(explorer_arg(r"\\?\D:\"), r"D:\");
        assert_eq!(explorer_arg(r"\\?\UNC\nas\share\"), r#""\\nas\share""#);
        for arg in [
            explorer_arg(r"D:\"),
            explorer_arg(r"C:\Users\me\Docs\"),
            explorer_arg(r"\\?\UNC\nas\share\"),
        ] {
            assert!(!arg.ends_with(r#"\""#), "{arg}");
        }
    }

    #[test]
    fn a_root_is_opened_and_anything_else_is_selected_in_its_folder() {
        assert_eq!(reveal_target(Path::new("/")), Reveal::Open(Path::new("/")));
        assert_eq!(
            reveal_target(Path::new("/home/me/a, b.txt")),
            Reveal::Select {
                item: Path::new("/home/me/a, b.txt"),
                folder: Path::new("/home/me"),
            }
        );
    }

    /// A folder for fake launchers next to the test binary: the sanitizer drops `PATH` entries
    /// under the temporary folders, exactly as it should for an AppImage's own mount.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn scratch_outside_tmp() -> tempfile::TempDir {
        let exe = std::env::current_exe().unwrap();
        let base = exe.parent().unwrap();
        assert!(
            !base.starts_with("/tmp") && !base.starts_with(std::env::temp_dir()),
            "the test binary must not live under a temporary folder: {}",
            base.display()
        );
        tempfile::Builder::new()
            .prefix("legion-launcher-test-")
            .tempdir_in(base)
            .unwrap()
    }

    /// Writes an executable shell script.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn write_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The review found that dropping the sanitizing survived every Rust test. A fake `xdg-open`
    /// records what it gets from an app started with an AppImage's variables and a locale the
    /// test process itself never has.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn linux_launcher_gets_a_clean_environment_with_the_users_locale() {
        let root = scratch_outside_tmp();
        let dir = root.path();
        let fake = dir.join("bin");
        let appdir = dir.join("appdir");
        let record = dir.join("record");
        for d in [
            &fake,
            &appdir.join("usr/bin"),
            &appdir.join("usr/lib"),
            &record,
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let record_s = record.display();
        write_script(
            &fake.join("xdg-open"),
            &format!(
                "/usr/bin/env > '{record_s}/open-env'\nprintf '%s\\n' \"$@\" > '{record_s}/open-argv'\nread code < '{record_s}/exit-code'\nexit \"$code\"\n"
            ),
        );
        write_script(
            &fake.join("xdg-mime"),
            &format!(
                "/usr/bin/env > '{record_s}/mime-env'\ncase \"$1 $2\" in\n  \"query filetype\") echo text/plain ;;\n  \"query default\") ;;\n  *) exit 1 ;;\nesac\n"
            ),
        );
        let file = dir.join("Notes, draft 1.txt");
        fs::write(&file, "hello").unwrap();
        let appdir_s = appdir.display().to_string();
        let raw_env = || {
            [
                ("PATH", format!("{appdir_s}/usr/bin:{}", fake.display())),
                ("APPDIR", appdir_s.clone()),
                ("APPIMAGE", format!("{appdir_s}/Legion.AppImage")),
                ("LD_LIBRARY_PATH", format!("{appdir_s}/usr/lib")),
                ("LD_PRELOAD", format!("{appdir_s}/usr/lib/libhook.so")),
                ("XDG_DATA_DIRS", format!("{appdir_s}/usr/share:/usr/share")),
                ("LANG", "eo.UTF-8".to_owned()),
                ("LC_TIME", "eo.UTF-8".to_owned()),
                ("HOME", "/home/me".to_owned()),
            ]
            .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)))
        };
        let read = |name: &str| fs::read_to_string(record.join(name)).unwrap_or_default();

        fs::write(record.join("exit-code"), "0").unwrap();
        open_in_place_linux_with_env(&file, raw_env()).unwrap();
        assert_eq!(read("open-argv"), format!("{}\n", file.display()));
        let env = read("open-env");
        let leaked: Vec<&str> = env
            .lines()
            .filter(|l| {
                l.contains(&appdir_s)
                    || ["APPDIR=", "APPIMAGE=", "LD_LIBRARY_PATH=", "LD_PRELOAD="]
                        .iter()
                        .any(|k| l.starts_with(k))
            })
            .collect();
        assert!(leaked.is_empty(), "the launcher inherited {leaked:?}");
        let lines: Vec<&str> = env.lines().collect();
        assert!(lines.contains(&"LANG=eo.UTF-8"), "{env}");
        assert!(lines.contains(&"LC_TIME=eo.UTF-8"), "{env}");
        assert!(
            !env.lines().any(|l| l.starts_with("LC_ALL=")),
            "the launched app keeps the user's locale: {env}"
        );
        assert!(
            read("mime-env").is_empty(),
            "a clean open asks xdg-mime nothing"
        );

        // A failed launch with no app for the type: only the xdg-mime query runs in the C locale.
        fs::write(record.join("exit-code"), "4").unwrap();
        let err = open_in_place_linux_with_env(&file, raw_env()).unwrap_err();
        assert_eq!(err.details.unwrap()["reason"], "no_handler");
        assert!(read("mime-env").lines().any(|l| l == "LC_ALL=C"));

        // Any other failure is not taken for a missing app.
        fs::write(record.join("exit-code"), "1").unwrap();
        let err = open_in_place_linux_with_env(&file, raw_env()).unwrap_err();
        assert_eq!(err.details.unwrap()["reason"], "launch_failed");

        // Revealing `/` opens `/`.
        fs::write(record.join("exit-code"), "0").unwrap();
        open_folder_linux(Path::new("/"), raw_env()).unwrap();
        assert_eq!(read("open-argv"), "/\n");
    }

    #[test]
    fn show_items_uri_percent_encodes_everything_but_unreserved_and_slashes() {
        assert_eq!(
            file_uri(Path::new("/home/me/a b,c#d%e?f.txt")),
            "file:///home/me/a%20b%2Cc%23d%25e%3Ff.txt"
        );
        assert_eq!(
            file_uri(Path::new("/home/me/Résumé \"final\".pdf")),
            "file:///home/me/R%C3%A9sum%C3%A9%20%22final%22.pdf"
        );
        assert_eq!(
            file_uri(Path::new("/home/me/-dash_~x.md")),
            "file:///home/me/-dash_~x.md"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_and_wait_reports_exit_and_keeps_only_the_end_of_stderr() {
        let mut quick = Command::new("/bin/sh");
        quick.args([
            "-c",
            "printf 'a%.0s' $(seq 1 5000) >&2; printf 'END' >&2; exit 4",
        ]);
        let outcome = run_and_wait(quick, Duration::from_secs(5)).unwrap();
        assert_eq!(outcome.exit_code, Some(4));
        assert!(!outcome.still_running);
        assert_eq!(outcome.stderr.len(), STDERR_KEEP_BYTES);
        assert!(outcome.stderr.ends_with("END"));

        let mut slow = Command::new("/bin/sh");
        slow.args(["-c", "sleep 2"]);
        let started = std::time::Instant::now();
        let outcome = run_and_wait(slow, Duration::from_millis(200)).unwrap();
        assert!(outcome.still_running);
        assert_eq!(outcome.exit_code, None);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}

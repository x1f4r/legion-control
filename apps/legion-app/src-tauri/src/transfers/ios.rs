//! iOS and iPadOS transfer platform:
//! - Downloads land in the app's `Documents/Downloads` directory with atomic no-overwrite
//!   placement, exposed to the Apple Files app via `UIFileSharingEnabled` and
//!   `LSSupportsOpeningDocumentsInPlace` in `Info.plist`.
//! - Files to upload come from the photo library, the Files app or another app's share sheet. iOS
//!   takes back access to an original, so Swift copies it below `transfers/` in the app's data,
//!   where it stays until its upload is done, cancelled or gone from the history, also across a
//!   restart.
//! - Transfers go on for as long as iOS lets an app run after it left the screen, then pause, and
//!   resume when the app returns. When all that is left waits for a silent machine, that time ends
//!   early. A notification says what did not arrive.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde::Deserialize;
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager};

use crate::backend::{AppError, BoxFuture, ErrorCode};
use crate::ios_bridge;
use crate::transfers::file_policy::{
    can_open_file_name, make_room_in_open_cache, place_file_without_overwrite, sanitize_file_name,
};
use crate::transfers::ios_paths::{current_path, first_file, sweep};
use crate::transfers::share::{
    NativeShare, is_share_path, parse_share_path, share_source_gone_error,
};
use crate::transfers::{
    BatchNotice, DeviceTransfer, FileUploadSource, OPEN_TO_GO_ON, PauseReason, PickedUploadFile,
    QueueNotificationSummary, TransferDirection, TransferManager, TransferPlatform,
    UploadByteSource,
};

/// The notification about transfers that wait until the app is on screen again.
const WAITING_NOTICE: &str = "waiting";

/// iOS and iPadOS implementation of [`TransferPlatform`].
pub struct IosTransferPlatform {
    app: AppHandle,
    downloads_dir: PathBuf,
    /// Copies made for another app to open. iOS may empty it.
    cache_dir: PathBuf,
    /// Picked files, each in a folder of its own.
    picked_dir: PathBuf,
    /// Shared files, as `<share>/<n>/<name>`.
    shares_dir: PathBuf,
    tablet: OnceLock<bool>,
    unmetered: ios_bridge::Unmetered,
    notifications_asked: AtomicBool,
    /// True from leaving the screen until iOS runs out of patience, the queue is done or the
    /// person returns.
    in_background: AtomicBool,
    manager: Mutex<Weak<TransferManager>>,
}

#[derive(Deserialize)]
struct PickedFiles {
    files: Vec<PickedFile>,
}

#[derive(Deserialize)]
struct PickedFile {
    path: String,
    name: String,
    size: u64,
}

impl IosTransferPlatform {
    /// Creates the iOS transfer platform placing downloads inside `<Documents>/Downloads`, and
    /// starts listening to the native side.
    pub fn new(app: &AppHandle, data_dir: &Path) -> Arc<Self> {
        let paths = app.path();
        let documents = paths
            .document_dir()
            .unwrap_or_else(|_| data_dir.join("Documents"));
        let cache = paths
            .app_cache_dir()
            .unwrap_or_else(|_| data_dir.join("cache"));
        let platform = Arc::new(Self {
            app: app.clone(),
            downloads_dir: documents.join("Downloads"),
            cache_dir: cache.join("open-externally"),
            picked_dir: data_dir.join("transfers").join("picked"),
            shares_dir: data_dir.join("transfers").join("shares"),
            tablet: OnceLock::new(),
            unmetered: ios_bridge::Unmetered::default(),
            notifications_asked: AtomicBool::new(false),
            in_background: AtomicBool::new(false),
            manager: Mutex::new(Weak::new()),
        });
        let listener = Arc::downgrade(&platform);
        ios_bridge::on_event(move |event, message| {
            if let Some(platform) = listener.upgrade() {
                platform.handle_event(event, message);
            }
        });
        let this = Arc::clone(&platform);
        crate::transfers::spawn_bg(async move {
            if let Ok(info) = ios_bridge::call("deviceInfo", json!({})).await {
                let _ = this.tablet.set(info["tablet"] == true);
            }
        });
        platform
    }

    /// Attaches the loaded queue, and removes copies no upload in it needs any more.
    pub fn attach_manager(&self, manager: &Arc<TransferManager>) {
        *self
            .manager
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::downgrade(manager);
        // Swift may have said so while the queue was still loading.
        if self.unmetered.get() {
            manager.on_network_changed(true);
        }
        let shares = manager.shares_in_use();
        let mut picked = HashSet::new();
        for source in manager.upload_sources() {
            if is_share_path(&source) {
                continue;
            }
            if let Some(folder) = Path::new(&source)
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
            {
                picked.insert(folder.to_owned());
            }
        }
        sweep(&self.picked_dir, &picked);
        sweep(&self.shares_dir, &shares);
    }

    fn manager(&self) -> Option<Arc<TransferManager>> {
        self.manager
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .upgrade()
    }

    /// The app is leaving the screen. Transfers that are moving go on while iOS allows it.
    pub fn entered_background(&self) {
        let Some(manager) = self.manager() else {
            return;
        };
        if manager.has_active_work() {
            if !self.in_background.swap(true, Ordering::AcqRel) {
                ios_bridge::tell("beginBackground", json!({}));
            }
        } else if manager.has_unfinished_work() {
            say_it_waits(&manager.notification_summary());
        }
    }

    /// The app is back, so transfers need no borrowed time and paused ones go on.
    pub fn entered_foreground(&self) {
        self.end_background();
        ios_bridge::tell("withdrawNotice", json!({ "tag": WAITING_NOTICE }));
        if let Some(manager) = self.manager() {
            manager.resume_paused_for(PauseReason::Background);
        }
    }

    fn end_background(&self) {
        if self.in_background.swap(false, Ordering::AcqRel) {
            ios_bridge::tell("endBackground", json!({}));
        }
    }

    fn handle_event(&self, event: &str, message: &Value) {
        match event {
            "share_received" => {
                // The page asks for the share itself; this only tells a running page to ask now.
                let _ = self.app.emit("legion://share", json!({}));
            }
            "background_expired" => {
                // iOS suspends the app as soon as this returns.
                self.in_background.store(false, Ordering::Release);
                if let Some(manager) = self.manager() {
                    let unfinished = manager.notification_summary().can_pause;
                    manager.pause_all_active(PauseReason::Background);
                    if unfinished {
                        say_it_waits(&manager.notification_summary());
                    }
                }
            }
            "network_changed" => {
                let unmetered = self.unmetered.hear(message);
                if let Some(manager) = self.manager() {
                    manager.on_network_changed(unmetered);
                }
            }
            "notification_action" if message["action"] == "retry_batch" => {
                let batch = message["batch"].as_str().unwrap_or("").to_owned();
                if let (Some(manager), 1..=64) = (self.manager(), batch.len()) {
                    crate::transfers::spawn_bg(async move { manager.retry_batch(&batch).await });
                }
            }
            _ => {}
        }
    }

    /// Where the file recorded as `stored` is now. The app's folder moves with every update.
    fn locate(&self, stored: &str) -> PathBuf {
        current_path(
            stored,
            &[
                &self.downloads_dir,
                &self.cache_dir,
                &self.picked_dir,
                &self.shares_dir,
            ],
        )
    }

    fn share_item(&self, share_id: &str, n: u32) -> PathBuf {
        self.shares_dir.join(share_id).join(n.to_string())
    }
}

/// Without borrowed time iOS stops the app, and with it all that is not done.
fn say_it_waits(summary: &QueueNotificationSummary) {
    ios_bridge::tell(
        "notify",
        json!({ "tag": WAITING_NOTICE, "title": summary.title, "text": OPEN_TO_GO_ON }),
    );
}

impl TransferPlatform for IosTransferPlatform {
    fn before_user_transfer(&self) -> BoxFuture<'_, Result<(), AppError>> {
        Box::pin(async move {
            // The transfer does not wait for the answer.
            if !self.notifications_asked.swap(true, Ordering::AcqRel) {
                ios_bridge::tell("requestNotifications", json!({}));
            }
            Ok(())
        })
    }

    fn is_unmetered_wifi(&self) -> bool {
        self.unmetered.get()
    }

    fn pick_upload_files(&self) -> BoxFuture<'_, Result<Vec<PickedUploadFile>, AppError>> {
        Box::pin(async move {
            let picked =
                ios_bridge::call("pickUploadFiles", json!({ "dir": self.picked_dir })).await?;
            let picked: PickedFiles = serde_json::from_value(picked).map_err(|err| {
                AppError::new(
                    ErrorCode::Internal,
                    format!("The picked files could not be read: {err}."),
                )
            })?;
            Ok(picked
                .files
                .into_iter()
                .map(|file| PickedUploadFile {
                    local_path: file.path,
                    name: file.name,
                    size: file.size,
                    mime: None,
                })
                .collect())
        })
    }

    fn open_upload_source<'a>(
        &'a self,
        local_path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn UploadByteSource>, AppError>> {
        Box::pin(async move {
            let path = match parse_share_path(local_path) {
                Some((share_id, n)) => {
                    first_file(&self.share_item(share_id, n)).ok_or_else(share_source_gone_error)?
                }
                None => self.locate(local_path),
            };
            let source = FileUploadSource::open(&path).await?;
            Ok(Box::new(source) as Box<dyn UploadByteSource>)
        })
    }

    fn release_upload_source<'a>(&'a self, local_path: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some((share_id, n)) = parse_share_path(local_path) {
                let _ = fs::remove_dir_all(self.share_item(share_id, n));
                // Goes too once its last item has.
                let _ = fs::remove_dir(self.shares_dir.join(share_id));
                return;
            }
            let path = self.locate(local_path);
            if let Some(folder) = path.parent()
                && folder.parent() == Some(&self.picked_dir)
            {
                let _ = fs::remove_dir_all(folder);
            }
        })
    }

    fn take_pending_share(
        &self,
        _wait: bool,
    ) -> BoxFuture<'_, Result<Option<NativeShare>, AppError>> {
        Box::pin(async move {
            let answer =
                ios_bridge::call("takePendingShare", json!({ "dir": self.shares_dir })).await?;
            match answer.get("share") {
                None | Some(Value::Null) => Ok(None),
                Some(share) => serde_json::from_value(share.clone())
                    .map(Some)
                    .map_err(|err| {
                        AppError::new(
                            ErrorCode::Internal,
                            format!("The shared files could not be read: {err}."),
                        )
                    }),
            }
        })
    }

    fn release_share<'a>(&'a self, share_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // Only what names a share is a folder of one.
            if parse_share_path(&format!("share://{share_id}/0")).is_some() {
                let _ = fs::remove_dir_all(self.shares_dir.join(share_id));
            }
        })
    }

    fn notifications_allowed(&self) -> BoxFuture<'_, bool> {
        Box::pin(async {
            ios_bridge::call("notificationsEnabled", json!({}))
                .await
                .is_ok_and(|answer| answer["enabled"] == true)
        })
    }

    fn device_noun(&self) -> String {
        if self.tablet.get() == Some(&true) {
            "tablet".to_owned()
        } else {
            "phone".to_owned()
        }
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
            let saved = if open_after_done {
                // A folder for each, so the other app sees the file's own name.
                let dir = self.cache_dir.join(sanitize_file_name(id));
                make_room_in_open_cache(&self.cache_dir, part_path);
                place_file_without_overwrite(part_path, &dir, file_name, true).await?
            } else {
                place_file_without_overwrite(part_path, &self.downloads_dir, file_name, false)
                    .await?
            };
            Ok(saved.to_string_lossy().into_owned())
        })
    }

    fn delete_saved_download<'a>(
        &'a self,
        local_path: &'a str,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(
            async move { crate::transfers::remove_file_if_present(&self.locate(local_path)).await },
        )
    }

    fn cached_file_exists<'a>(
        &'a self,
        local_path: &'a str,
        expected_size: u64,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            fs::metadata(self.locate(local_path))
                .is_ok_and(|meta| meta.is_file() && meta.len() == expected_size)
        })
    }

    fn open_local_file<'a>(
        &'a self,
        local_path: &'a str,
        _mime: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let path = self.locate(local_path);
            ios_bridge::call("shareFile", json!({ "path": path }))
                .await
                .map(drop)
        })
    }

    fn show_in_folder<'a>(&'a self, local_path: &'a str) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            let path = self.locate(local_path);
            ios_bridge::call("showInFolder", json!({ "path": path }))
                .await
                .map(drop)
        })
    }

    fn on_queue_updated(&self, summary: QueueNotificationSummary) {
        if summary.active_count > 0 || summary.cancelling_count > 0 {
            return;
        }
        if summary.can_pause && self.in_background.load(Ordering::Acquire) {
            say_it_waits(&summary);
        }
        self.end_background();
    }

    fn on_transfer_completed(&self, transfer: &DeviceTransfer) {
        let name = &transfer.name;
        let (title, text) = match transfer.direction {
            TransferDirection::Upload => (format!("Uploaded {name}"), "Finished uploading"),
            TransferDirection::Download => (
                format!("Downloaded {name}"),
                if can_open_file_name(name) {
                    "Saved in Downloads"
                } else {
                    "Saved in Downloads. Open it from Files."
                },
            ),
        };
        ios_bridge::tell(
            "notify",
            json!({ "tag": transfer.id, "title": title, "text": text }),
        );
    }

    fn on_batch_finished(&self, notice: &BatchNotice) {
        if let Ok(mut params) = serde_json::to_value(notice) {
            params["tag"] = json!(notice.batch);
            ios_bridge::tell("notify", params);
        }
    }
}

//! Share to Legion: files another app hands over through the share sheet of Android or iOS, or that
//! a person drops on the desktop app (`desktop_share.rs`).
//!
//! The native side opens every shared file at once and holds it, so the files stay readable after
//! the person leaves and Android withdraws the temporary grant. This module keeps the matching
//! record here: which share is waiting for the person to press Send, which item went to which
//! transfer, and which batches are still running. Sending goes through the ordinary upload queue;
//! a shared file's source is `share://<shareId>/<n>`, which the platform resolves to the held file.
//!
//! A share is held until every item is done or cancelled, or the person discards it, so a failed
//! send can be retried or sent somewhere else without sharing again. Members of one send form a
//! batch, and a batch posts one notification when its last member ends.

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    DeviceTransfer, PickedUploadFile, QueueState, TransferControlAction, TransferDirection,
    TransferError, TransferManager, TransferRecord, TransferState, new_upload_record,
    now_rfc3339_utc, prune_terminal_locked, remote_separators, split_remote_dir, upload_file_name,
};
use crate::backend::{AppError, ErrorCode};

/// Source address prefix of a held shared file: `share://<shareId>/<n>`.
pub const SHARE_SCHEME: &str = "share://";

/// Most items one share carries. The native side stops at the same number and says so.
pub const MAX_SHARE_ITEMS: usize = 500;

/// Characters of shared text the share screen shows.
const TEXT_PREVIEW_CHARS: usize = 280;

/// Error reason for a shared or picked file that Legion can no longer read (the process restarted,
/// or the source went away).
pub const SHARE_SOURCE_GONE: &str = "share_source_gone";

/// Error reason for a shared file that could not be prepared because this device is out of space.
pub const SHARE_NO_SPACE: &str = "no_space";

/// What was shared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareKind {
    /// One or more files (possibly none readable).
    #[default]
    Files,
    /// Plain text.
    Text,
    /// A single web address.
    Link,
}

/// One shared file as the native side describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeShareItem {
    /// Position of the item inside its share; part of its source address.
    pub n: u32,
    /// Display name the source app gave.
    pub name: String,
    /// Size in bytes, when the source app said.
    #[serde(default)]
    pub size: Option<u64>,
    /// MIME type the source app gave.
    #[serde(default)]
    pub mime: Option<String>,
}

/// A share as the native side hands it over.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeShare {
    /// Identifier the native side holds the files under.
    pub share_id: String,
    /// What was shared.
    #[serde(default)]
    pub kind: ShareKind,
    /// Machine named by a direct-share shortcut, when the person picked one.
    #[serde(default)]
    pub shortcut_machine: Option<String>,
    /// Items that could not be opened and will not be sent.
    #[serde(default)]
    pub skipped: u32,
    /// Folders, which are not sent.
    #[serde(default)]
    pub folders: u32,
    /// True when the share carried more than [`MAX_SHARE_ITEMS`] items and only the first were kept.
    #[serde(default)]
    pub truncated: bool,
    /// Shared text, for a text or link share.
    #[serde(default)]
    pub text: Option<String>,
    /// Subject or title the source app suggested.
    #[serde(default)]
    pub subject: Option<String>,
    /// The files, in the order shared.
    #[serde(default)]
    pub items: Vec<NativeShareItem>,
}

/// One item as the share screen shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareSummaryItem {
    /// Display name.
    pub name: String,
    /// Size in bytes when known.
    #[serde(default)]
    pub size: Option<u64>,
    /// MIME type when known.
    #[serde(default)]
    pub mime: Option<String>,
}

/// Where a share was last sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareSent {
    /// Batch of that send.
    pub batch: String,
    /// Machine it went to.
    pub machine: String,
    /// Folder on that machine.
    pub dir: String,
    /// Transfer of each item, in item order.
    pub ids: Vec<String>,
}

/// What the share screen needs about a held share. Never a device path or content address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareSummary {
    /// Share identifier for `share_send` and `share_discard`.
    pub id: String,
    /// What was shared.
    pub kind: ShareKind,
    /// Items that will be sent.
    pub count: usize,
    /// Sum of the known sizes.
    pub total_bytes: u64,
    /// True when every item's size is known.
    pub size_known: bool,
    /// The items, in order.
    pub items: Vec<ShareSummaryItem>,
    /// Start of the shared text, for a text or link share.
    pub text_preview: Option<String>,
    /// Name the text or link will be saved as.
    pub save_name: Option<String>,
    /// Items that could not be read.
    pub skipped: u32,
    /// Folders, which are not sent.
    pub folders: u32,
    /// True when only the first [`MAX_SHARE_ITEMS`] items were kept.
    pub truncated: bool,
    /// Machine named by a direct-share shortcut.
    pub shortcut_machine: Option<String>,
    /// The last send of this share, when there was one.
    pub sent: Option<ShareSent>,
}

/// Result of `share_send`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareSendResult {
    /// Batch the items now belong to.
    pub batch: String,
    /// Transfer of every item, in item order (finished items keep their finished transfer).
    pub ids: Vec<String>,
    /// Items queued by this call.
    pub count: usize,
    /// False when this device does not show Legion's notifications.
    pub notifications: bool,
}

/// The one notification a batch posts when its last member ends, or a failed transfer that belongs
/// to no batch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchNotice {
    /// Batch or transfer identifier (the Retry action carries it back).
    pub batch: String,
    /// Machine the batch went to.
    pub machine: String,
    /// Folder on that machine.
    pub dir: String,
    /// Notification title.
    pub title: String,
    /// Notification text.
    pub text: String,
    /// True when a Retry action is offered.
    pub retry: bool,
    /// True when tapping opens the folder (everything arrived); otherwise it opens Legion.
    pub open_folder: bool,
}

/// Shares held for sending and the batches still running.
#[derive(Default)]
pub(super) struct ShareRegistry {
    shares: Vec<HeldShare>,
    open_batches: HashSet<String>,
    /// Shares let go of in this process, so ones still cancelling are not rebuilt as orphans.
    discarded: HashSet<String>,
    /// Held while a share is taken over from the system, which hands it out only once.
    taking: Arc<tokio::sync::Mutex<()>>,
}

struct HeldShare {
    id: String,
    kind: ShareKind,
    items: Vec<HeldItem>,
    skipped: u32,
    folders: u32,
    truncated: bool,
    shortcut_machine: Option<String>,
    text: Option<String>,
    sent: Option<SentTo>,
}

struct HeldItem {
    n: u32,
    name: String,
    size: Option<u64>,
    mime: Option<String>,
    transfer_id: Option<String>,
}

#[derive(Clone)]
struct SentTo {
    batch: String,
    machine: String,
    dir: String,
}

/// True when `path` is a held shared file.
pub fn is_share_path(path: &str) -> bool {
    path.starts_with(SHARE_SCHEME)
}

/// Source address of item `n` of share `share_id`.
pub fn share_item_path(share_id: &str, n: u32) -> String {
    format!("{SHARE_SCHEME}{share_id}/{n}")
}

/// The share and item number of an upload whose source is a held shared file.
pub(super) fn share_of(t: &DeviceTransfer) -> Option<(&str, u32)> {
    if t.direction != TransferDirection::Upload {
        return None;
    }
    t.local_path.as_deref().and_then(parse_share_path)
}

/// The last upload of each item of each share. An item that was sent again somewhere else has an
/// earlier one too, which is history and says nothing about the share any more.
fn latest_attempts(items: &[TransferRecord]) -> Vec<&DeviceTransfer> {
    let mut seen = HashSet::new();
    let mut latest: Vec<&DeviceTransfer> = items
        .iter()
        .rev()
        .map(|rec| &rec.transfer)
        .filter(|t| share_of(t).is_some_and(|item| seen.insert(item)))
        .collect();
    latest.reverse();
    latest
}

/// Trying a failed upload again would only find that its shared file is gone, so that is why it did
/// not arrive. Returns whether this changed the transfer.
pub(super) fn fail_for_good(t: &mut DeviceTransfer) -> bool {
    let gone = TransferError::from(&share_source_gone_error());
    let fails = t.state == TransferState::Failed
        && share_of(t).is_some()
        && t.error.as_ref().is_none_or(|e| e.reason != gone.reason);
    if fails {
        t.error = Some(gone);
    }
    fails
}

/// Splits a held shared file's address into its share and item number.
pub fn parse_share_path(path: &str) -> Option<(&str, u32)> {
    let rest = path.strip_prefix(SHARE_SCHEME)?;
    let (id, n) = rest.split_once('/')?;
    if !valid_share_id(id) {
        return None;
    }
    Some((id, n.parse().ok()?))
}

fn valid_share_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The error a read of a shared file reports once the held file is gone.
pub fn share_source_gone_error() -> AppError {
    AppError::new(
        ErrorCode::NotFound,
        "Legion can no longer read this shared file.",
    )
    .with_hint("Share it again from the app it came from.")
    .with_details(json!({ "reason": SHARE_SOURCE_GONE }))
}

/// The error a file to send reports once it can no longer be read.
pub(super) fn source_gone_error(local_path: &str) -> AppError {
    if is_share_path(local_path) {
        return share_source_gone_error();
    }
    AppError::new(
        ErrorCode::NotFound,
        "This file can no longer be read. It was moved, changed or removed.",
    )
    .with_hint("Choose it again.")
    .with_details(json!({ "reason": SHARE_SOURCE_GONE }))
}

/// The error preparing a shared file reports when this device is out of space.
pub fn share_no_space_error(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Failed, message)
        .with_hint("Free some space on this device, then try again.")
        .with_details(json!({ "reason": SHARE_NO_SPACE }))
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl HeldShare {
    fn from_native(native: NativeShare) -> Option<Self> {
        if !valid_share_id(&native.share_id) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        let mut truncated = native.truncated;
        for item in native.items {
            if !seen.insert(item.n) {
                continue;
            }
            if items.len() == MAX_SHARE_ITEMS {
                truncated = true;
                break;
            }
            items.push(HeldItem {
                n: item.n,
                name: upload_file_name(&item.name),
                size: item.size,
                mime: item.mime.filter(|m| !m.trim().is_empty() && m.len() <= 255),
                transfer_id: None,
            });
        }
        let kind = native.kind;
        Some(Self {
            id: native.share_id,
            kind,
            // Files win over text; text is only carried by a text or link share.
            text: if kind == ShareKind::Files {
                None
            } else {
                native.text
            },
            items: if kind == ShareKind::Files {
                items
            } else {
                Vec::new()
            },
            skipped: native.skipped,
            folders: native.folders,
            truncated,
            shortcut_machine: native
                .shortcut_machine
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty() && m.len() <= 255),
            sent: None,
        })
    }

    fn summary(&self) -> ShareSummary {
        let total_bytes = self.items.iter().filter_map(|i| i.size).sum();
        ShareSummary {
            id: self.id.clone(),
            kind: self.kind,
            count: self.items.len(),
            total_bytes,
            size_known: self.items.iter().all(|i| i.size.is_some()),
            items: self
                .items
                .iter()
                .map(|i| ShareSummaryItem {
                    name: i.name.clone(),
                    size: i.size,
                    mime: i.mime.clone(),
                })
                .collect(),
            text_preview: self
                .text
                .as_deref()
                .map(|t| t.chars().take(TEXT_PREVIEW_CHARS).collect()),
            save_name: None,
            skipped: self.skipped,
            folders: self.folders,
            truncated: self.truncated,
            shortcut_machine: self.shortcut_machine.clone(),
            sent: self.sent.as_ref().map(|s| ShareSent {
                batch: s.batch.clone(),
                machine: s.machine.clone(),
                dir: s.dir.clone(),
                ids: self
                    .items
                    .iter()
                    .filter_map(|i| i.transfer_id.clone())
                    .collect(),
            }),
        }
    }

    /// True once every item went out and each one is done or cancelled (or pruned from history).
    fn finished(&self, items: &[TransferRecord]) -> bool {
        self.sent.is_some()
            && self.items.iter().all(|item| {
                item.transfer_id.as_deref().is_some_and(|tid| {
                    items.iter().find(|r| r.transfer.id == tid).is_none_or(|r| {
                        matches!(
                            r.transfer.state,
                            TransferState::Done | TransferState::Cancelled
                        )
                    })
                })
            })
    }
}

pub(super) fn next_batch_id_locked(guard: &mut QueueState, salt: u64) -> String {
    let seq = guard.next_seq;
    guard.next_seq = guard.next_seq.saturating_add(1);
    format!("b-{salt:04x}-{seq}")
}

impl TransferManager {
    /// Takes the share another app just handed over, if any, and returns what the share screen
    /// should show: that share, or else the newest share still held. A newer share replaces an
    /// older one that was never sent.
    pub async fn share_pending(self: &Arc<Self>) -> Result<Option<ShareSummary>, AppError> {
        self.recover_orphaned_shares();
        // The page asks when a share arrives and again when it comes to the front, often at once.
        // Without this the second answer would say there is none while the first still takes it.
        let taking = lock(&self.shares).taking.clone();
        let _turn = taking.lock().await;
        let native = self.platform.take_pending_share(true).await?;
        let mut replaced = Vec::new();
        if let Some(native) = native {
            let native_id = native.share_id.clone();
            match HeldShare::from_native(native) {
                Some(held) => {
                    let mut reg = lock(&self.shares);
                    reg.shares.retain(|s| {
                        let drop = s.sent.is_none() && s.id != held.id;
                        if drop {
                            replaced.push(s.id.clone());
                        }
                        !drop
                    });
                    if !reg.shares.iter().any(|s| s.id == held.id) {
                        reg.shares.push(held);
                    }
                }
                None => replaced.push(native_id),
            }
        }
        for id in replaced {
            self.platform.release_share(&id).await;
        }
        Ok(lock(&self.shares).shares.last().map(HeldShare::summary))
    }

    /// Shares that outlived the process that held them: the queue was kept, the held files were
    /// not, so their unfinished items fail with share_source_gone. They are rebuilt here from the
    /// queue, as already sent, so opening Legion again says what happened and Close clears them.
    fn recover_orphaned_shares(&self) {
        let guard = lock(&self.state);
        let mut reg = lock(&self.shares);
        let mut orphan_ids: Vec<String> = Vec::new();
        for t in latest_attempts(&guard.items) {
            let Some((id, _)) = share_of(t) else { continue };
            // One still cancelling was called off before the app ended.
            let unfinished = !matches!(
                t.state,
                TransferState::Done | TransferState::Cancelled | TransferState::Cancelling
            );
            if unfinished
                && t.batch.is_some()
                && !reg.discarded.contains(id)
                && !reg.shares.iter().any(|s| s.id == id)
                && !orphan_ids.iter().any(|o| o == id)
            {
                orphan_ids.push(id.to_owned());
            }
        }
        for id in orphan_ids {
            let mut members: Vec<(u32, &DeviceTransfer)> = latest_attempts(&guard.items)
                .into_iter()
                .filter_map(|t| {
                    let (sid, n) = share_of(t)?;
                    (sid == id).then_some((n, t))
                })
                .collect();
            members.sort_by_key(|(n, _)| *n);
            let Some((_, first)) = members.iter().find(|(_, t)| t.batch.is_some()) else {
                continue;
            };
            let sent = SentTo {
                batch: first.batch.clone().unwrap_or_default(),
                machine: first.machine.clone(),
                dir: split_remote_dir(&first.path).0,
            };
            let items = members
                .iter()
                .map(|(n, t)| HeldItem {
                    n: *n,
                    name: t.name.clone(),
                    size: (t.bytes_total > 0).then_some(t.bytes_total),
                    mime: t.mime.clone(),
                    transfer_id: Some(t.id.clone()),
                })
                .collect();
            reg.shares.push(HeldShare {
                id,
                kind: ShareKind::Files,
                items,
                skipped: 0,
                folders: 0,
                truncated: false,
                shortcut_machine: None,
                text: None,
                sent: Some(sent),
            });
        }
    }

    /// The shares whose files are still needed: one the person has not sent yet, and one with an
    /// upload that is not done or cancelled, also from before a restart.
    pub fn shares_in_use(&self) -> HashSet<String> {
        let mut ids: HashSet<String> = {
            let guard = lock(&self.state);
            latest_attempts(&guard.items)
                .into_iter()
                .filter(|t| !matches!(t.state, TransferState::Done | TransferState::Cancelled))
                .filter_map(|t| share_of(t).map(|(id, _)| id.to_owned()))
                .collect()
        };
        ids.extend(lock(&self.shares).shares.iter().map(|s| s.id.clone()));
        ids
    }

    /// Sends share `id` to `machine:dir`. Allowed while no item of the share is queued, running,
    /// paused or cancelling; queues every item not yet done. Serves Send, Retry and sending
    /// somewhere else: a retry to the same place resumes the failed transfers in the same batch,
    /// anything else starts a new batch.
    pub async fn share_send(
        self: &Arc<Self>,
        id: &str,
        machine: String,
        dir: String,
    ) -> Result<ShareSendResult, AppError> {
        let (machine, dir) = self.validate_upload_target(&machine, &dir)?;
        {
            let reg = lock(&self.shares);
            let Some(share) = reg.shares.iter().find(|s| s.id == id) else {
                return Err(share_not_held());
            };
            if share.kind != ShareKind::Files || share.items.is_empty() {
                return Err(AppError::new(
                    ErrorCode::Unsupported,
                    "There is nothing in this share Legion can send yet.",
                ));
            }
        }
        // Ask for notification permission the first time.
        let _ = self.platform.before_user_transfer().await;

        let created = now_rfc3339_utc();
        let (result, pruned) = {
            let mut guard = lock(&self.state);
            let wifi_only = guard.settings.wifi_only_large;
            let threshold = guard.settings.large_threshold_bytes;
            let unmetered = self.platform.is_unmetered_wifi();
            let salt = self.id_salt.load(std::sync::atomic::Ordering::Relaxed) & 0xFFFF;
            let mut reg = lock(&self.shares);
            let Some(share) = reg.shares.iter_mut().find(|s| s.id == id) else {
                return Err(share_not_held());
            };

            enum Plan {
                Keep,
                Resume(usize),
                Add,
            }
            let same_target = share
                .sent
                .as_ref()
                .is_some_and(|s| s.machine == machine && s.dir == dir);
            let mut plans = Vec::with_capacity(share.items.len());
            for item in &share.items {
                let pos = item
                    .transfer_id
                    .as_deref()
                    .and_then(|tid| guard.items.iter().position(|r| r.transfer.id == tid));
                let plan = match pos.map(|p| (p, guard.items[p].transfer.state)) {
                    Some((
                        _,
                        TransferState::Queued
                        | TransferState::Running
                        | TransferState::Paused
                        | TransferState::Cancelling,
                    )) => {
                        return Err(AppError::new(
                            ErrorCode::Conflict,
                            "This share is still being sent.",
                        )
                        .with_hint("Wait for it to finish or cancel it first."));
                    }
                    Some((_, TransferState::Done)) => Plan::Keep,
                    Some((p, TransferState::Failed)) if same_target => Plan::Resume(p),
                    _ => Plan::Add,
                };
                plans.push(plan);
            }

            let needs_new_batch = !same_target || plans.iter().any(|p| matches!(p, Plan::Add));
            let batch = match &share.sent {
                Some(sent) if !needs_new_batch => sent.batch.clone(),
                _ => next_batch_id_locked(&mut guard, salt),
            };

            // What failed elsewhere is cancelled: another Retry of it would send the file to both
            // places, and until then it would keep the copy this device holds of it.
            for item in &share.items {
                if let Some(tid) = item.transfer_id.as_deref()
                    && let Some(rec) = guard.items.iter_mut().find(|r| r.transfer.id == tid)
                    && rec.transfer.state == TransferState::Failed
                    && !same_target
                {
                    rec.transfer.state = TransferState::Cancelling;
                    rec.transfer.error = None;
                }
            }

            let mut count = 0;
            for (item, plan) in share.items.iter_mut().zip(plans) {
                match plan {
                    Plan::Keep => {}
                    Plan::Resume(pos) => {
                        let rec = &mut guard.items[pos];
                        rec.transfer.state = TransferState::Queued;
                        rec.transfer.paused_reason = None;
                        rec.transfer.error = None;
                        rec.transfer.finished = None;
                        rec.transfer.unsure = false;
                        rec.transfer.batch = Some(batch.clone());
                        count += 1;
                    }
                    Plan::Add => {
                        let seq = guard.next_seq;
                        guard.next_seq = guard.next_seq.saturating_add(1);
                        let tid = format!("tr-{salt:04x}-{seq}");
                        let size = item.size.unwrap_or(0);
                        guard.items.push(new_upload_record(
                            tid.clone(),
                            &machine,
                            &dir,
                            PickedUploadFile {
                                local_path: share_item_path(&share.id, item.n),
                                name: item.name.clone(),
                                size,
                                mime: item.mime.clone(),
                            },
                            &created,
                            wifi_only && !unmetered && size >= threshold,
                            Some(batch.clone()),
                        ));
                        item.transfer_id = Some(tid);
                        count += 1;
                    }
                }
            }
            share.sent = Some(SentTo {
                batch: batch.clone(),
                machine: machine.clone(),
                dir: dir.clone(),
            });
            let ids = share
                .items
                .iter()
                .filter_map(|i| i.transfer_id.clone())
                .collect();
            if count > 0 {
                reg.open_batches.insert(batch.clone());
            }
            drop(reg);
            let pruned = self.prune_finished_locked(&mut guard.items);
            ((batch, ids, count), pruned)
        };
        self.cleanup_pruned_records(pruned).await;

        let (batch, ids, count) = result;
        if count > 0 {
            self.start();
            self.persist_locked_snapshot();
            self.broadcast_state_change();
            self.schedule_notify.notify_one();
        }
        let notifications = self.platform.notifications_allowed().await;
        Ok(ShareSendResult {
            batch,
            ids,
            count,
            notifications,
        })
    }

    /// Lets go of share `id`: cancels whatever of it is still unfinished (removing what a cancel
    /// removes) and releases the held files. Idempotent.
    pub async fn share_discard(self: &Arc<Self>, id: &str) -> Result<(), AppError> {
        let unfinished: Vec<String> = {
            let guard = lock(&self.state);
            let mut reg = lock(&self.shares);
            reg.discarded.insert(id.to_owned());
            match reg.shares.iter().position(|s| s.id == id) {
                None => Vec::new(),
                Some(pos) => reg
                    .shares
                    .remove(pos)
                    .items
                    .iter()
                    .filter_map(|item| item.transfer_id.as_deref())
                    .filter(|tid| {
                        guard.items.iter().any(|r| {
                            r.transfer.id == *tid
                                && !matches!(
                                    r.transfer.state,
                                    TransferState::Done | TransferState::Cancelled
                                )
                        })
                    })
                    .map(str::to_owned)
                    .collect(),
            }
        };
        self.control_all(unfinished, TransferControlAction::Cancel)
            .await;
        self.platform.release_share(id).await;
        Ok(())
    }

    /// Retries batch `batch` from its notification: a share's batch is sent again to the same
    /// place; a pick of several files resumes its failed members, and a single transfer itself.
    pub async fn retry_batch(self: &Arc<Self>, batch: &str) {
        let share_target = lock(&self.shares)
            .shares
            .iter()
            .find(|s| s.sent.as_ref().is_some_and(|sent| sent.batch == batch))
            .and_then(|s| {
                s.sent
                    .as_ref()
                    .map(|sent| (s.id.clone(), sent.machine.clone(), sent.dir.clone()))
            });
        if let Some((share_id, machine, dir)) = share_target {
            let _ = self.share_send(&share_id, machine, dir).await;
            return;
        }
        let failed: Vec<String> = lock(&self.state)
            .items
            .iter()
            .filter(|r| {
                (r.transfer.batch.as_deref() == Some(batch) || r.transfer.id == batch)
                    && r.transfer.state == TransferState::Failed
            })
            .map(|r| r.transfer.id.clone())
            .collect();
        for id in failed {
            let _ = self.control(&id, TransferControlAction::Resume).await;
        }
    }

    /// [`prune_terminal_locked`] for the batches open now. Called with the queue state locked.
    pub(super) fn prune_finished_locked(
        &self,
        items: &mut Vec<TransferRecord>,
    ) -> Vec<TransferRecord> {
        let open = lock(&self.shares).open_batches.clone();
        prune_terminal_locked(items, &open)
    }

    /// Notes which batches are running and returns the notice of each batch whose last member
    /// just ended. Also forgets shares whose items are all done or cancelled. Called with the
    /// queue state locked.
    pub(super) fn settle_batches_locked(&self, items: &[TransferRecord]) -> Vec<BatchNotice> {
        let mut reg = lock(&self.shares);
        // A batch is open while any member is unfinished, including one resumed from Activity.
        // Cancelling a member of a batch that has ended does not open it again.
        for rec in items {
            if let Some(batch) = &rec.transfer.batch
                && !rec.transfer.state.is_terminal()
                && rec.transfer.state != TransferState::Cancelling
                && !reg.open_batches.contains(batch)
            {
                reg.open_batches.insert(batch.clone());
            }
        }
        let mut notices = Vec::new();
        let open: Vec<String> = reg.open_batches.iter().cloned().collect();
        for batch in open {
            let members: Vec<&DeviceTransfer> = items
                .iter()
                .map(|r| &r.transfer)
                .filter(|t| t.batch.as_deref() == Some(batch.as_str()))
                .collect();
            if members.iter().any(|t| !t.state.is_terminal()) {
                continue;
            }
            reg.open_batches.remove(&batch);
            if let Some(notice) = batch_notice(&batch, &members, &self.platform.device_noun()) {
                notices.push(notice);
            }
        }
        reg.shares.retain(|s| !s.finished(items));
        notices
    }
}

fn share_not_held() -> AppError {
    AppError::new(ErrorCode::NotFound, "This share is no longer held.")
        .with_hint("Share the files again from the app they are in.")
}

/// While every active transfer belongs to one batch: what of it is sent or still to be sent, and the
/// notification title "Sending 3 items to tower", or "Sending IMG_2041.jpg to tower" for one.
pub(super) fn sending_batch<'a>(
    items: &'a [TransferRecord],
    active: &[&DeviceTransfer],
) -> Option<(Vec<&'a DeviceTransfer>, String)> {
    let first = active.first()?;
    let batch = first.batch.as_deref()?;
    if !active
        .iter()
        .all(|t| t.direction == TransferDirection::Upload && t.batch.as_deref() == Some(batch))
    {
        return None;
    }
    let members: Vec<&DeviceTransfer> = items
        .iter()
        .map(|r| &r.transfer)
        .filter(|t| {
            t.batch.as_deref() == Some(batch)
                && (t.state.is_active() || t.state == TransferState::Done)
        })
        .collect();
    let what = match members.as_slice() {
        [one] => one.name.clone(),
        many => format!("{} items", many.len()),
    };
    Some((members, format!("Sending {what} to {}", first.machine)))
}

enum FailureKind {
    Unreachable,
    Denied,
    SourceGone,
    Other,
}

fn failure_kind(error: Option<&TransferError>) -> FailureKind {
    let Some(error) = error else {
        return FailureKind::Other;
    };
    if error.reason.as_deref() == Some(SHARE_SOURCE_GONE) {
        return FailureKind::SourceGone;
    }
    match error.code.as_str() {
        "unreachable" | "timeout" | "busy" | "cancelled" => FailureKind::Unreachable,
        "denied" => FailureKind::Denied,
        _ => FailureKind::Other,
    }
}

/// Last name in a folder path, as people call the folder: "Downloads" for `~/Downloads`.
pub(super) fn folder_display_name(dir: &str) -> String {
    let separators = remote_separators(dir);
    let trimmed = dir.trim_end_matches(separators);
    if trimmed.is_empty() {
        return dir.to_owned();
    }
    trimmed
        .rsplit(separators)
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_owned()
}

/// How a person gets a file back that Legion can no longer read.
fn bring_again(t: &DeviceTransfer) -> &'static str {
    match &t.local_path {
        Some(path) if !is_share_path(path) => "Choose it again.",
        _ => "Share it again.",
    }
}

/// Why nothing of a failed transfer arrived, and whether trying again can help.
fn why_failed(t: &DeviceTransfer, noun: &str) -> (String, bool) {
    match failure_kind(t.error.as_ref()) {
        FailureKind::Unreachable => (format!("{} couldn't be reached.", t.machine), true),
        FailureKind::Denied => {
            let what = match t.direction {
                TransferDirection::Upload => "add",
                TransferDirection::Download => "read",
            };
            (format!("This {noun} can't {what} files there."), false)
        }
        FailureKind::SourceGone if noun == "computer" => {
            ("Moved or removed on this computer.".to_owned(), false)
        }
        FailureKind::SourceGone => (
            format!("Legion can no longer read it. {}", bring_again(t)),
            false,
        ),
        FailureKind::Other => ("Open Legion to see why.".to_owned(), true),
    }
}

/// The notification for a failed transfer that belongs to no batch.
pub(super) fn failed_notice(t: &DeviceTransfer, noun: &str) -> BatchNotice {
    let (text, retry) = why_failed(t, noun);
    let (name, machine) = (&t.name, &t.machine);
    let title = match t.direction {
        TransferDirection::Download => format!("Couldn't download {name}"),
        TransferDirection::Upload if t.unsure => {
            format!("{name} may not have arrived on {machine}")
        }
        TransferDirection::Upload => format!("{name} not sent to {machine}"),
    };
    BatchNotice {
        batch: t.id.clone(),
        machine: machine.clone(),
        dir: split_remote_dir(&t.path).0,
        title,
        text,
        retry,
        open_folder: false,
    }
}

/// The one notification for a batch whose members have all ended, or `None` when the person
/// stopped it themselves.
fn batch_notice(batch: &str, members: &[&DeviceTransfer], noun: &str) -> Option<BatchNotice> {
    let first = members.first()?;
    let machine = first.machine.clone();
    let (dir, _) = split_remote_dir(&first.path);
    let folder = folder_display_name(&dir);
    let done: Vec<&&DeviceTransfer> = members
        .iter()
        .filter(|t| t.state == TransferState::Done)
        .collect();
    let failed: Vec<&&DeviceTransfer> = members
        .iter()
        .filter(|t| t.state == TransferState::Failed)
        .collect();
    let cancelled = members.iter().any(|t| t.state == TransferState::Cancelled);
    let unsure = failed.iter().any(|t| t.unsure);
    // What can still be read can be sent again.
    let readable = failed
        .iter()
        .find(|t| !matches!(failure_kind(t.error.as_ref()), FailureKind::SourceGone));

    let (title, text, retry, open_folder) = if failed.is_empty() {
        if cancelled || done.is_empty() {
            return None;
        }
        let text = match done.as_slice() {
            [one] => format!("{} in {folder}", one.name),
            many => format!("{} items in {folder}", many.len()),
        };
        (format!("Sent to {machine}"), text, false, true)
    } else if done.is_empty() {
        let (text, retry) = why_failed(readable.unwrap_or(&failed[0]), noun);
        let title = if unsure {
            format!("May not have arrived on {machine}")
        } else {
            format!("Not sent to {machine}")
        };
        (title, text, retry, false)
    } else {
        let text = if readable.is_some() {
            "Open Legion to retry the rest.".to_owned()
        } else if noun == "computer" {
            "The other files are no longer where they were.".to_owned()
        } else {
            let again = bring_again(failed[0]);
            format!("Legion can no longer read the rest. {again}")
        };
        (
            format!(
                "{}{} of {} sent to {machine}",
                if unsure { "At least " } else { "" },
                done.len(),
                done.len() + failed.len()
            ),
            text,
            false,
            false,
        )
    };
    Some(BatchNotice {
        batch: batch.to_owned(),
        machine,
        dir,
        title,
        text,
        retry,
        open_folder,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use tokio::sync::Notify;

    use super::super::tests::{MockBackend, MockRemoteState};
    use super::super::{BoxFuture, TransferPlatform, UploadByteSource, build_notification_summary};
    use super::*;

    const FOLDER: &str = "/home/me/Downloads";

    /// Serves shared files from memory and records what the queue asks of the platform.
    #[derive(Default)]
    struct SharePlatform {
        pending: Mutex<Option<NativeShare>>,
        sources: Mutex<HashMap<String, SourceSpec>>,
        released_shares: Mutex<Vec<String>>,
        released_items: Mutex<Vec<String>>,
        notices: Mutex<Vec<BatchNotice>>,
        completed: Mutex<Vec<String>>,
        largest_read: AtomicUsize,
        gate: Mutex<Option<Arc<ReadGate>>>,
        forgets_shares: AtomicBool,
    }

    #[derive(Clone)]
    enum SourceSpec {
        Bytes(Arc<Vec<u8>>),
        /// `len` bytes made on the fly, so the test itself holds no copy.
        Generated(u64),
    }

    struct ReadGate {
        entered: Notify,
        release: Notify,
    }

    struct MemorySource {
        spec: SourceSpec,
        pos: u64,
        platform: Arc<SharePlatform>,
    }

    // The test stream repeats every 251 bytes. Start at the absolute offset so
    // short reads, seeks and 64 KiB boundaries all preserve the same byte sequence.
    fn generated_period(offset: u64) -> [u8; 251] {
        std::array::from_fn(|i| (((offset + i as u64) * 31) % 251) as u8)
    }

    impl UploadByteSource for MemorySource {
        fn known_size(&self) -> Option<u64> {
            Some(match &self.spec {
                SourceSpec::Bytes(b) => b.len() as u64,
                SourceSpec::Generated(len) => *len,
            })
        }

        fn read_chunk<'a>(
            &'a mut self,
            buf: &'a mut [u8],
        ) -> BoxFuture<'a, Result<usize, AppError>> {
            Box::pin(async move {
                self.platform
                    .largest_read
                    .fetch_max(buf.len(), Ordering::SeqCst);
                let gate = self.platform.gate.lock().unwrap().clone();
                if let Some(gate) = gate
                    && self.pos > 0
                {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
                let len = self.known_size().unwrap_or(0);
                let n = (len.saturating_sub(self.pos)).min(buf.len() as u64) as usize;
                match &self.spec {
                    SourceSpec::Bytes(bytes) => {
                        let start = self.pos as usize;
                        buf[..n].copy_from_slice(&bytes[start..start + n]);
                    }
                    SourceSpec::Generated(_) => {
                        let period = generated_period(self.pos);
                        for chunk in buf[..n].chunks_mut(period.len()) {
                            chunk.copy_from_slice(&period[..chunk.len()]);
                        }
                    }
                }
                self.pos += n as u64;
                Ok(n)
            })
        }

        fn seek_to<'a>(&'a mut self, offset: u64) -> BoxFuture<'a, Result<(), AppError>> {
            self.pos = offset;
            Box::pin(async { Ok(()) })
        }
    }

    /// Wraps the shared platform state so `open_upload_source` can hand each source a handle.
    struct PlatformHandle(Arc<SharePlatform>);

    impl TransferPlatform for PlatformHandle {
        fn keeps_shares(&self) -> bool {
            !self.0.forgets_shares.load(Ordering::SeqCst)
        }

        fn pick_upload_files(&self) -> BoxFuture<'_, Result<Vec<PickedUploadFile>, AppError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn open_upload_source<'a>(
            &'a self,
            local_path: &'a str,
        ) -> BoxFuture<'a, Result<Box<dyn UploadByteSource>, AppError>> {
            Box::pin(async move {
                if !is_share_path(local_path) {
                    let src = super::super::FileUploadSource::open(Path::new(local_path)).await?;
                    return Ok(Box::new(src) as Box<dyn UploadByteSource>);
                }
                let spec = self.0.sources.lock().unwrap().get(local_path).cloned();
                match spec {
                    Some(spec) => Ok(Box::new(MemorySource {
                        spec,
                        pos: 0,
                        platform: Arc::clone(&self.0),
                    }) as Box<dyn UploadByteSource>),
                    None => Err(share_source_gone_error()),
                }
            })
        }

        fn release_upload_source<'a>(&'a self, local_path: &'a str) -> BoxFuture<'a, ()> {
            self.0
                .released_items
                .lock()
                .unwrap()
                .push(local_path.to_owned());
            Box::pin(async {})
        }

        fn finalize_download<'a>(
            &'a self,
            _id: &'a str,
            _part_path: &'a Path,
            _file_name: &'a str,
            _mime: Option<&'a str>,
            _open_after_done: bool,
        ) -> BoxFuture<'a, Result<String, AppError>> {
            Box::pin(async { Err(AppError::new(ErrorCode::Unsupported, "uploads only")) })
        }

        fn open_local_file<'a>(
            &'a self,
            _local_path: &'a str,
            _mime: Option<&'a str>,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            Box::pin(async { Err(AppError::new(ErrorCode::Unsupported, "uploads only")) })
        }

        fn on_transfer_completed(&self, transfer: &DeviceTransfer) {
            self.0.completed.lock().unwrap().push(transfer.id.clone());
        }

        fn on_batch_finished(&self, notice: &BatchNotice) {
            self.0.notices.lock().unwrap().push(notice.clone());
        }

        fn take_pending_share(
            &self,
            _wait: bool,
        ) -> BoxFuture<'_, Result<Option<NativeShare>, AppError>> {
            let taken = self.0.pending.lock().unwrap().take();
            Box::pin(async move {
                tokio::task::yield_now().await;
                Ok(taken)
            })
        }

        fn release_share<'a>(&'a self, share_id: &'a str) -> BoxFuture<'a, ()> {
            self.0
                .released_shares
                .lock()
                .unwrap()
                .push(share_id.to_owned());
            Box::pin(async {})
        }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        dir_path: std::path::PathBuf,
        remote: Arc<std::sync::Mutex<MockRemoteState>>,
        platform: Arc<SharePlatform>,
        mgr: Arc<TransferManager>,
    }

    fn harness() -> Harness {
        harness_with_window(Duration::from_secs(30))
    }

    fn harness_with_window(retry_window: Duration) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let remote = Arc::new(std::sync::Mutex::new(MockRemoteState::default()));
        remote.lock().unwrap().advertise_cap_if_exists = true;
        let platform = Arc::new(SharePlatform::default());
        let mgr = TransferManager::with_timeouts(
            dir.path(),
            Arc::new(MockBackend::new(Arc::clone(&remote))),
            Arc::new(PlatformHandle(Arc::clone(&platform))),
            2,
            retry_window,
            retry_window.max(Duration::from_secs(1)),
        );
        Harness {
            dir_path: dir.path().to_path_buf(),
            _dir: dir,
            remote,
            platform,
            mgr,
        }
    }

    fn data(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
            .collect()
    }

    /// Hands the platform a share of `files` (name, bytes) and serves their bytes.
    fn offer_share(h: &Harness, share_id: &str, files: &[(&str, Option<Vec<u8>>)]) {
        let mut items = Vec::new();
        for (n, (name, bytes)) in files.iter().enumerate() {
            let n = n as u32;
            items.push(NativeShareItem {
                n,
                name: (*name).to_owned(),
                size: bytes.as_ref().map(|b| b.len() as u64),
                mime: None,
            });
            if let Some(bytes) = bytes {
                h.platform.sources.lock().unwrap().insert(
                    share_item_path(share_id, n),
                    SourceSpec::Bytes(Arc::new(bytes.clone())),
                );
            }
        }
        *h.platform.pending.lock().unwrap() = Some(NativeShare {
            share_id: share_id.to_owned(),
            items,
            ..NativeShare::default()
        });
    }

    async fn wait_until(step: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {step}");
    }

    async fn wait_all_terminal(mgr: &TransferManager, ids: &[String]) -> Vec<DeviceTransfer> {
        wait_until("every transfer to end", || {
            let list = mgr.list();
            ids.iter()
                .all(|id| list.iter().any(|t| &t.id == id && t.state.is_terminal()))
        })
        .await;
        let list = mgr.list();
        ids.iter()
            .map(|id| list.iter().find(|t| &t.id == id).unwrap().clone())
            .collect()
    }

    fn uploaded(h: &Harness, path: &str) -> Option<Vec<u8>> {
        h.remote.lock().unwrap().uploaded.get(path).cloned()
    }

    #[tokio::test]
    async fn a_newer_share_replaces_an_unsent_one_and_discard_releases_it() {
        let h = harness();
        assert_eq!(h.mgr.share_pending().await.unwrap(), None);

        offer_share(&h, "s-a", &[("a.jpg", Some(data(10, 1)))]);
        let first = h.mgr.share_pending().await.unwrap().unwrap();
        assert_eq!(first.id, "s-a");
        assert_eq!(first.count, 1);
        assert_eq!(first.total_bytes, 10);
        assert!(first.size_known);
        assert_eq!(first.sent, None);

        // Asking again without a new share returns the held one (a reloaded page sees it again).
        assert_eq!(h.mgr.share_pending().await.unwrap().unwrap().id, "s-a");

        offer_share(&h, "s-b", &[("b.jpg", Some(data(5, 2))), ("c.mp4", None)]);
        let second = h.mgr.share_pending().await.unwrap().unwrap();
        assert_eq!(second.id, "s-b");
        assert_eq!(second.count, 2);
        assert!(!second.size_known, "one size was not given");
        assert_eq!(second.total_bytes, 5);
        assert_eq!(*h.platform.released_shares.lock().unwrap(), vec!["s-a"]);

        h.mgr.share_discard("s-b").await.unwrap();
        assert_eq!(
            *h.platform.released_shares.lock().unwrap(),
            vec!["s-a", "s-b"]
        );
        assert_eq!(h.mgr.share_pending().await.unwrap(), None);
        // Discarding again is harmless.
        h.mgr.share_discard("s-b").await.unwrap();
    }

    #[tokio::test]
    async fn asking_twice_at_once_gives_the_new_share_to_both() {
        let h = harness();
        offer_share(&h, "s-a", &[("a.jpg", Some(data(10, 1)))]);
        let (first, second) = tokio::join!(h.mgr.share_pending(), h.mgr.share_pending());
        assert_eq!(first.unwrap().unwrap().id, "s-a");
        assert_eq!(second.unwrap().unwrap().id, "s-a");
    }

    #[tokio::test]
    async fn the_native_side_cannot_name_paths_or_exceed_the_item_limit() {
        let h = harness();
        let items = (0..(MAX_SHARE_ITEMS as u32 + 3))
            .map(|n| NativeShareItem {
                n,
                name: format!("../photo {n}.jpg"),
                size: Some(1),
                mime: None,
            })
            .collect();
        *h.platform.pending.lock().unwrap() = Some(NativeShare {
            share_id: "s-many".into(),
            items,
            ..NativeShare::default()
        });
        let summary = h.mgr.share_pending().await.unwrap().unwrap();
        assert_eq!(summary.count, MAX_SHARE_ITEMS);
        assert!(summary.truncated);
        assert!(summary.items.iter().all(|i| !i.name.contains('/')));

        *h.platform.pending.lock().unwrap() = Some(NativeShare {
            share_id: "../escape".into(),
            ..NativeShare::default()
        });
        // An invalid share id is let go at once and the held share stays.
        assert_eq!(h.mgr.share_pending().await.unwrap().unwrap().id, "s-many");
        assert!(
            h.platform
                .released_shares
                .lock()
                .unwrap()
                .contains(&"../escape".to_owned())
        );
    }

    #[tokio::test]
    async fn a_share_sends_as_one_batch_with_one_notification() {
        let h = harness();
        let a = data(150_000, 3);
        let b = data(20, 4);
        offer_share(
            &h,
            "s-1",
            &[
                ("IMG_2041.jpg", Some(a.clone())),
                ("note.pdf", Some(b.clone())),
            ],
        );
        h.mgr.share_pending().await.unwrap().unwrap();

        // An unknown machine is refused before anything is queued.
        let refused = h
            .mgr
            .share_send("s-1", "pi".into(), FOLDER.into())
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::NotFound);
        assert!(h.mgr.list().is_empty());

        let sent = h
            .mgr
            .share_send("s-1", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        assert_eq!(sent.count, 2);
        assert_eq!(sent.ids.len(), 2);
        let list = h.mgr.list();
        assert!(
            list.iter()
                .all(|t| t.batch.as_deref() == Some(sent.batch.as_str()))
        );
        // Sending again while it runs is refused.
        let busy = h.mgr.share_send("s-1", "tower".into(), FOLDER.into()).await;
        if let Err(err) = busy {
            assert_eq!(err.code, ErrorCode::Conflict);
        }

        let ended = wait_all_terminal(&h.mgr, &sent.ids).await;
        assert!(ended.iter().all(|t| t.state == TransferState::Done));
        assert_eq!(uploaded(&h, "/home/me/Downloads/IMG_2041.jpg"), Some(a));
        assert_eq!(uploaded(&h, "/home/me/Downloads/note.pdf"), Some(b));

        wait_until("the batch notice", || {
            !h.platform.notices.lock().unwrap().is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let notices = h.platform.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].title, "Sent to tower");
        assert_eq!(notices[0].text, "2 items in Downloads");
        assert!(notices[0].open_folder);
        assert!(!notices[0].retry);
        assert_eq!(notices[0].dir, FOLDER);
        assert!(
            h.platform.completed.lock().unwrap().is_empty(),
            "batch members post no notification of their own"
        );
        // Each held file was let go once it arrived, and the finished share is forgotten.
        let released = h.platform.released_items.lock().unwrap().clone();
        assert!(released.contains(&share_item_path("s-1", 0)));
        assert!(released.contains(&share_item_path("s-1", 1)));
        assert_eq!(h.mgr.share_pending().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_second_send_of_the_same_name_is_saved_beside_it() {
        let h = harness();
        h.remote
            .lock()
            .unwrap()
            .files
            .insert("/home/me/Downloads/IMG_2041.jpg".into(), b"older".to_vec());
        offer_share(&h, "s-dup", &[("IMG_2041.jpg", Some(data(64, 9)))]);
        h.mgr.share_pending().await.unwrap();
        let sent = h
            .mgr
            .share_send("s-dup", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        let ended = wait_all_terminal(&h.mgr, &sent.ids).await;
        assert_eq!(ended[0].state, TransferState::Done);
        assert_eq!(ended[0].name, "IMG_2041 (2).jpg");
        assert_eq!(
            uploaded(&h, "/home/me/Downloads/IMG_2041 (2).jpg"),
            Some(data(64, 9))
        );
        wait_until("the batch notice", || {
            !h.platform.notices.lock().unwrap().is_empty()
        })
        .await;
        let notice = h.platform.notices.lock().unwrap()[0].clone();
        assert_eq!(notice.text, "IMG_2041 (2).jpg in Downloads");
    }

    #[tokio::test]
    async fn a_failed_share_says_after_a_restart_whether_its_files_can_still_be_read() {
        let h = harness_with_window(Duration::from_millis(300));
        h.remote.lock().unwrap().drop_mid_put_no_progress = true;
        offer_share(&h, "s-k", &[("big.bin", Some(data(90_000, 5)))]);
        h.mgr.share_pending().await.unwrap();
        let sent = h
            .mgr
            .share_send("s-k", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        wait_all_terminal(&h.mgr, &sent.ids).await;
        h.mgr.shutdown();

        for (forgets, reason) in [(false, None), (true, Some(SHARE_SOURCE_GONE))] {
            h.platform.forgets_shares.store(forgets, Ordering::SeqCst);
            let restarted = TransferManager::load_or_new(
                &h.dir_path,
                Arc::new(MockBackend::new(Arc::clone(&h.remote))),
                Arc::new(PlatformHandle(Arc::clone(&h.platform))),
            );
            let [t] = restarted.list().try_into().unwrap();
            assert_eq!(t.state, TransferState::Failed);
            assert_eq!(t.error.unwrap().reason.as_deref(), reason);
        }
    }

    #[tokio::test]
    async fn retry_resumes_the_failed_items_in_the_same_batch() {
        let h = harness_with_window(Duration::from_millis(300));
        h.remote.lock().unwrap().drop_mid_put_no_progress = true;
        offer_share(&h, "s-r", &[("big.bin", Some(data(90_000, 5)))]);
        h.mgr.share_pending().await.unwrap();
        let first = h
            .mgr
            .share_send("s-r", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        let ended = wait_all_terminal(&h.mgr, &first.ids).await;
        assert_eq!(ended[0].state, TransferState::Failed);
        assert_eq!(ended[0].error.as_ref().unwrap().code, "unreachable");
        wait_until("the failure notice", || {
            !h.platform.notices.lock().unwrap().is_empty()
        })
        .await;
        let failed = h.platform.notices.lock().unwrap()[0].clone();
        assert_eq!(failed.title, "Not sent to tower");
        assert_eq!(failed.text, "tower couldn't be reached.");
        assert!(failed.retry);
        assert!(!failed.open_folder);
        // A failure keeps the shared file held for the retry.
        assert!(h.platform.released_items.lock().unwrap().is_empty());

        // The share is still there to show, with where it went.
        let held = h.mgr.share_pending().await.unwrap().unwrap();
        assert_eq!(held.sent.as_ref().unwrap().ids, first.ids);

        h.remote.lock().unwrap().drop_mid_put_no_progress = false;
        h.mgr.retry_batch(&first.batch).await;
        let ended = wait_all_terminal(&h.mgr, &first.ids).await;
        assert_eq!(ended[0].state, TransferState::Done);
        assert_eq!(ended[0].batch.as_deref(), Some(first.batch.as_str()));
        assert_eq!(
            h.mgr.list().len(),
            1,
            "the failed transfer was resumed, not copied"
        );
        wait_until("the second notice", || {
            h.platform.notices.lock().unwrap().len() == 2
        })
        .await;
        assert_eq!(h.platform.notices.lock().unwrap()[1].title, "Sent to tower");
    }

    #[tokio::test]
    async fn a_partial_failure_posts_one_notice_and_sends_the_rest_elsewhere() {
        let h = harness();
        // The second file's source is gone (Android withdrew it).
        offer_share(
            &h,
            "s-p",
            &[
                ("a.txt", Some(data(30, 1))),
                ("b.txt", None),
                ("c.txt", Some(data(40, 2))),
            ],
        );
        h.mgr.share_pending().await.unwrap();
        let sent = h
            .mgr
            .share_send("s-p", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        let ended = wait_all_terminal(&h.mgr, &sent.ids).await;
        assert_eq!(ended[1].state, TransferState::Failed);
        assert_eq!(
            ended[1].error.as_ref().unwrap().reason.as_deref(),
            Some(SHARE_SOURCE_GONE)
        );
        wait_until("the partial notice", || {
            !h.platform.notices.lock().unwrap().is_empty()
        })
        .await;
        let notice = h.platform.notices.lock().unwrap()[0].clone();
        assert_eq!(notice.title, "2 of 3 sent to tower");
        assert_eq!(
            notice.text,
            "Legion can no longer read the rest. Share it again."
        );
        assert!(!notice.retry);

        // Sending somewhere else queues only the item not yet done, in a new batch.
        h.platform.sources.lock().unwrap().insert(
            share_item_path("s-p", 1),
            SourceSpec::Bytes(Arc::new(data(20, 3))),
        );
        let again = h
            .mgr
            .share_send("s-p", "tower".into(), "/home/me/Inbox".into())
            .await
            .unwrap();
        assert_eq!(again.count, 1);
        assert_ne!(again.batch, sent.batch);
        assert_eq!(again.ids[0], sent.ids[0]);
        assert_ne!(again.ids[1], sent.ids[1]);
        let ended = wait_all_terminal(&h.mgr, &again.ids).await;
        assert!(ended.iter().all(|t| t.state == TransferState::Done));
        assert_eq!(uploaded(&h, "/home/me/Inbox/b.txt"), Some(data(20, 3)));
        assert_eq!(uploaded(&h, "/home/me/Inbox/a.txt"), None);
        // Another Retry of the first attempt would send it to both places.
        let old = wait_all_terminal(&h.mgr, &sent.ids[1..2]).await;
        assert_eq!(old[0].state, TransferState::Cancelled);
        let held = share_item_path("s-p", 1);
        let released = h.platform.released_items.lock().unwrap().clone();
        assert!(released.contains(&held), "nothing needs the copy any more");

        // After a restart that history does not bring the share back: all of it was sent.
        let restarted = TransferManager::load_or_new(
            &h.dir_path,
            Arc::new(MockBackend::new(Arc::clone(&h.remote))),
            Arc::new(PlatformHandle(Arc::clone(&h.platform))),
        );
        assert!(restarted.shares_in_use().is_empty());
        restarted.recover_orphaned_shares();
        assert!(lock(&restarted.shares).shares.is_empty());
    }

    #[tokio::test]
    async fn cancelling_what_had_ended_says_nothing_again_and_brings_no_share_back() {
        let h = harness_with_window(Duration::from_millis(200));
        offer_share(
            &h,
            "s-c",
            &[("a.txt", Some(data(30, 1))), ("b.txt", Some(data(40, 2)))],
        );
        h.mgr.share_pending().await.unwrap();
        // Both arrive, and the machine never says so.
        h.remote.lock().unwrap().lose_every_answer();
        let sent = h
            .mgr
            .share_send("s-c", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        let ended = wait_all_terminal(&h.mgr, &sent.ids).await;
        assert!(ended.iter().all(|t| t.unsure), "{ended:?}");
        let notices = || h.platform.notices.lock().unwrap().len();
        wait_until("the notice", || notices() == 1).await;

        let cancel = async |n: usize, app_ends: bool| {
            let (mgr, id) = (Arc::clone(&h.mgr), sent.ids[n].clone());
            let asking =
                tokio::spawn(async move { mgr.control(&id, TransferControlAction::Cancel).await });
            wait_until("the cancel", || {
                let list = h.mgr.list();
                let found = list.iter().find(|t| t.id == sent.ids[n]);
                found.unwrap().state == TransferState::Cancelling
            })
            .await;
            if app_ends {
                h.mgr.shutdown();
            }
            asking.await.unwrap().unwrap().state
        };
        assert_eq!(cancel(0, false).await, TransferState::Cancelled);
        assert_eq!(
            notices(),
            1,
            "the other one failed before, and that was said"
        );

        // The app ends while the machine is asked about the other one.
        assert_eq!(cancel(1, true).await, TransferState::Cancelling);
        let restarted = TransferManager::load_or_new(
            &h.dir_path,
            Arc::new(MockBackend::new(Arc::clone(&h.remote))),
            Arc::new(PlatformHandle(Arc::clone(&h.platform))),
        );
        assert_eq!(restarted.share_pending().await.unwrap(), None);
    }

    #[tokio::test]
    async fn what_failed_or_was_cancelled_stays_counted_without_its_history() {
        let h = harness();
        let files = [("a.txt", Some(data(30, 1))), ("b.txt", None)];
        offer_share(&h, "s-n", &files);
        h.mgr.share_pending().await.unwrap();
        let sent = h
            .mgr
            .share_send("s-n", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        wait_all_terminal(&h.mgr, &sent.ids).await;
        let counts = || {
            let summary = lock(&h.mgr.state).notification_summary();
            (summary.failed_since_start, summary.cancelled_since_start)
        };
        assert_eq!(counts(), (1, 0));
        h.mgr
            .control(&sent.ids[1], TransferControlAction::Cancel)
            .await
            .unwrap();
        lock(&h.mgr.state).items.clear();
        assert_eq!(counts(), (1, 1));
    }

    #[tokio::test]
    async fn a_share_is_in_use_until_its_last_upload_ends() {
        let h = harness();
        let gate = Arc::new(ReadGate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        *h.platform.gate.lock().unwrap() = Some(Arc::clone(&gate));
        let in_use = HashSet::from(["s-u".to_owned()]);
        offer_share(&h, "s-u", &[("clip.mp4", Some(data(200_000, 6)))]);
        assert!(h.mgr.shares_in_use().is_empty());
        h.mgr.share_pending().await.unwrap();
        assert_eq!(h.mgr.shares_in_use(), in_use, "not sent yet");
        let sent = h
            .mgr
            .share_send("s-u", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
            .await
            .unwrap();
        h.mgr
            .control(&sent.ids[0], TransferControlAction::Pause)
            .await
            .unwrap();
        assert_eq!(h.mgr.shares_in_use(), in_use, "paused");

        // After a restart only the queue knows about it.
        let again = TransferManager::load_or_new(
            &h.dir_path,
            Arc::new(MockBackend::new(Arc::clone(&h.remote))),
            Arc::new(PlatformHandle(Arc::clone(&h.platform))),
        );
        assert_eq!(again.shares_in_use(), in_use, "paused before a restart");
        h.mgr
            .control(&sent.ids[0], TransferControlAction::Cancel)
            .await
            .unwrap();
        assert!(h.mgr.shares_in_use().is_empty());
    }

    #[tokio::test]
    async fn source_gone_after_a_restart_fails_honestly_without_a_final_file() {
        let h = harness();
        let gate = Arc::new(ReadGate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        *h.platform.gate.lock().unwrap() = Some(Arc::clone(&gate));
        offer_share(&h, "s-x", &[("clip.mp4", Some(data(200_000, 6)))]);
        h.mgr.share_pending().await.unwrap();
        let sent = h
            .mgr
            .share_send("s-x", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
            .await
            .unwrap();
        h.mgr.shutdown();
        assert!(
            h.mgr
                .wait_for_workers_stopped(Duration::from_secs(10))
                .await
        );
        gate.release.notify_waiters();

        // The process is gone: a new manager on the same queue, with nothing held natively.
        let fresh = Arc::new(SharePlatform::default());
        let mgr2 = TransferManager::with_options(
            &h.dir_path,
            Arc::new(MockBackend::new(Arc::clone(&h.remote))),
            Arc::new(PlatformHandle(Arc::clone(&fresh))),
            2,
            Duration::from_secs(30),
        );
        mgr2.start();
        let ended = wait_all_terminal(&mgr2, &sent.ids).await;
        assert_eq!(ended[0].state, TransferState::Failed);
        let err = ended[0].error.as_ref().unwrap();
        assert_eq!(err.code, "not_found");
        assert_eq!(err.reason.as_deref(), Some(SHARE_SOURCE_GONE));
        assert_eq!(uploaded(&h, "/home/me/Downloads/clip.mp4"), None);
        wait_until("the notice", || !fresh.notices.lock().unwrap().is_empty()).await;
        let notice = fresh.notices.lock().unwrap()[0].clone();
        assert_eq!(notice.text, "Legion can no longer read it. Share it again.");
        assert!(!notice.retry);

        // Opening Legion again shows the share as sent, so the screen can say what happened.
        let again = mgr2
            .share_pending()
            .await
            .unwrap()
            .expect("the share comes back");
        assert_eq!(again.id, "s-x");
        assert_eq!(again.items[0].name, "clip.mp4");
        let back = again.sent.expect("as sent");
        assert_eq!(back.batch, sent.batch);
        assert_eq!(back.machine, "tower");
        assert_eq!(back.dir, FOLDER);
        assert_eq!(back.ids, sent.ids);
        // Close lets it go for good: the failed item is cancelled and nothing comes back.
        mgr2.share_discard("s-x").await.unwrap();
        assert!(mgr2.share_pending().await.unwrap().is_none());
        let item = mgr2
            .list()
            .into_iter()
            .find(|t| t.id == sent.ids[0])
            .unwrap();
        assert_eq!(item.state, TransferState::Cancelled);
    }

    #[tokio::test]
    async fn the_preparing_pass_reports_its_progress() {
        let h = harness();
        let gate = Arc::new(ReadGate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        *h.platform.gate.lock().unwrap() = Some(Arc::clone(&gate));
        offer_share(&h, "s-ph", &[("video.mp4", Some(data(200_000, 8)))]);
        h.mgr.share_pending().await.unwrap();
        let sent = h
            .mgr
            .share_send("s-ph", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
            .await
            .unwrap();
        let during = h
            .mgr
            .list()
            .into_iter()
            .find(|t| t.id == sent.ids[0])
            .unwrap();
        assert_eq!(during.state, TransferState::Running);
        assert_eq!(during.phase, Some(super::super::TransferPhase::Preparing));
        assert_eq!(during.phase_bytes, Some(64 * 1024));
        assert_eq!(during.bytes_done, 0);
        *h.platform.gate.lock().unwrap() = None;
        gate.release.notify_waiters();
        let ended = wait_all_terminal(&h.mgr, &sent.ids).await;
        assert_eq!(ended[0].state, TransferState::Done);
        assert_eq!(ended[0].phase, None);
        assert_eq!(ended[0].phase_bytes, None);
    }

    #[tokio::test]
    async fn a_large_share_streams_in_bounded_chunks() {
        const LEN: u64 = 256 * 1024 * 1024;
        let h = harness();
        h.platform
            .sources
            .lock()
            .unwrap()
            .insert(share_item_path("s-big", 0), SourceSpec::Generated(LEN));
        *h.platform.pending.lock().unwrap() = Some(NativeShare {
            share_id: "s-big".into(),
            items: vec![NativeShareItem {
                n: 0,
                name: "big.mov".into(),
                size: Some(LEN),
                mime: None,
            }],
            ..NativeShare::default()
        });
        h.mgr.share_pending().await.unwrap();
        let sent = h
            .mgr
            .share_send("s-big", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        let ended = wait_all_terminal(&h.mgr, &sent.ids).await;
        assert_eq!(ended[0].state, TransferState::Done, "{:?}", ended[0].error);
        assert_eq!(ended[0].bytes_done, LEN);
        assert!(h.platform.largest_read.load(Ordering::SeqCst) <= 64 * 1024);
        let got = h
            .remote
            .lock()
            .unwrap()
            .uploaded
            .remove("/home/me/Downloads/big.mov")
            .unwrap();
        assert_eq!(got.len() as u64, LEN);
        let expected = generated_period(0);
        for chunk in got.chunks(expected.len()) {
            assert_eq!(chunk, &expected[..chunk.len()]);
        }
    }

    #[tokio::test]
    async fn several_picked_files_are_one_batch_and_one_is_not() {
        let h = harness();
        let one = h.dir_path.join("one.txt");
        let two = h.dir_path.join("two.txt");
        std::fs::write(&one, b"one").unwrap();
        std::fs::write(&two, b"two").unwrap();
        let input = |p: &std::path::Path, name: &str| super::super::UploadFileInput {
            name: name.into(),
            path: Some(p.to_string_lossy().into_owned()),
            uri: None,
            size: None,
            mime: None,
        };
        let single = h
            .mgr
            .enqueue_upload_paths_for_test(
                "tower".into(),
                FOLDER.into(),
                vec![input(&one, "one.txt")],
            )
            .await
            .unwrap()
            .unwrap();
        let pair = h
            .mgr
            .enqueue_upload_paths_for_test(
                "tower".into(),
                "/home/me/Pair".into(),
                vec![input(&one, "one.txt"), input(&two, "two.txt")],
            )
            .await
            .unwrap()
            .unwrap();
        let mut ids = pair.ids.clone();
        ids.push(single.id.clone());
        let ended = wait_all_terminal(&h.mgr, &ids).await;
        assert!(
            ended.iter().all(|t| t.state == TransferState::Done),
            "{ended:?}"
        );
        assert_eq!(ended[2].batch, None);
        assert!(ended[0].batch.is_some());
        assert_eq!(ended[0].batch, ended[1].batch);
        wait_until("the batch notice", || {
            !h.platform.notices.lock().unwrap().is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*h.platform.completed.lock().unwrap(), vec![single.id]);
        let notices = h.platform.notices.lock().unwrap().clone();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].text, "2 items in Pair");
    }

    #[test]
    fn batch_titles_name_the_batch() {
        let created = "2026-12-04T00:00:00Z";
        let file = |name: &str| PickedUploadFile {
            local_path: share_item_path("s-t", 0),
            name: name.into(),
            size: 10,
            mime: None,
        };
        let rec = |id: &str, name: &str, batch: Option<&str>, state: TransferState| {
            let mut r = new_upload_record(
                id.into(),
                "tower",
                FOLDER,
                file(name),
                created,
                false,
                batch.map(str::to_owned),
            );
            r.transfer.state = state;
            r
        };
        let three = vec![
            rec("t1", "IMG_2041.jpg", Some("b1"), TransferState::Running),
            rec("t2", "IMG_2042.jpg", Some("b1"), TransferState::Queued),
            rec("t3", "IMG_2043.jpg", Some("b1"), TransferState::Done),
            // Not among what is being sent, in the title as in the size.
            rec("t4", "IMG_2044.jpg", Some("b1"), TransferState::Paused),
        ];
        let summary = build_notification_summary(&three);
        assert_eq!(summary.title, "Sending 3 items to tower");
        assert_eq!(summary.bytes_total, 30);
        let one = vec![rec(
            "t1",
            "IMG_2041.jpg",
            Some("b2"),
            TransferState::Running,
        )];
        assert_eq!(
            build_notification_summary(&one).title,
            "Sending IMG_2041.jpg to tower"
        );
        let mixed = vec![
            rec("t1", "a.jpg", Some("b1"), TransferState::Running),
            rec("t2", "b.jpg", None, TransferState::Running),
        ];
        assert_eq!(
            build_notification_summary(&mixed).title,
            "2 transfers in progress"
        );
        let lone = vec![rec("t1", "a.jpg", None, TransferState::Running)];
        assert_eq!(
            build_notification_summary(&lone).title,
            "Uploading a.jpg to tower"
        );
        let mut rest = vec![
            rec("t1", "a.jpg", Some("b1"), TransferState::Done),
            rec("t2", "b.jpg", Some("b1"), TransferState::Running),
        ];
        rest[1].transfer.waiting = true;
        let summary = build_notification_summary(&rest);
        assert_eq!(summary.title, "Waiting for tower: b.jpg");
        assert_eq!(summary.bytes_total, 10);
    }

    /// Item `i` of share `s-<batch>` as the queue records it.
    fn member(batch: &str, i: u32, state: TransferState) -> TransferRecord {
        let mut r = new_upload_record(
            format!("{batch}-{i}"),
            "tower",
            FOLDER,
            PickedUploadFile {
                local_path: share_item_path(&format!("s-{batch}"), i),
                name: format!("{i}.jpg"),
                size: 1,
                mime: None,
            },
            "2026-12-04T00:00:00Z",
            false,
            Some(batch.into()),
        );
        r.transfer.state = state;
        r
    }

    #[tokio::test]
    async fn a_retry_of_a_long_share_sends_only_what_failed() {
        let h = harness();
        {
            let mut guard = lock(&h.mgr.state);
            let states = (0..250).map(|i| match i {
                249 => TransferState::Failed,
                _ => TransferState::Done,
            });
            guard.items = (0..).zip(states).map(|(i, s)| member("a", i, s)).collect();
        }
        h.platform.sources.lock().unwrap().insert(
            share_item_path("s-a", 249),
            SourceSpec::Bytes(Arc::new(data(20, 3))),
        );
        // Another share goes out before the person comes back to the first.
        offer_share(&h, "s-b", &[("b.txt", Some(data(30, 1)))]);
        assert_eq!(h.mgr.share_pending().await.unwrap().unwrap().id, "s-b");
        let other = h
            .mgr
            .share_send("s-b", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        wait_all_terminal(&h.mgr, &other.ids).await;

        let again = h
            .mgr
            .share_send("s-a", "tower".into(), FOLDER.into())
            .await
            .unwrap();
        assert_eq!(again.count, 1, "the others have arrived already");
        assert_eq!(again.ids.len(), 250);
        wait_all_terminal(&h.mgr, &again.ids).await;
        wait_until("the notice of the retry", || {
            let notices = h.platform.notices.lock().unwrap();
            notices.iter().any(|n| n.text == "250 items in Downloads")
        })
        .await;
    }

    #[test]
    fn a_share_with_something_to_retry_leaves_the_history_whole() {
        let prune = |items: &mut Vec<TransferRecord>| {
            prune_terminal_locked(items, &HashSet::new())
                .iter()
                .map(|r| r.transfer.id.clone())
                .collect::<Vec<_>>()
        };
        let done = |batch: &str, count: u32| {
            (0..count)
                .map(|i| member(batch, i, TransferState::Done))
                .collect::<Vec<_>>()
        };
        let long = |last: TransferState| {
            let mut items = done("old", 249);
            items.push(member("old", 249, last));
            items
        };

        let mut items = long(TransferState::Failed);
        items.extend(done("new", 199));
        assert!(prune(&mut items).is_empty());
        // Once there are enough newer ones it goes, and with all it has.
        items.extend(done("newer", 1));
        assert_eq!(prune(&mut items).len(), 250);
        assert_eq!(items.len(), 200);

        // One that is being sent again stays however old it is.
        let mut items = long(TransferState::Running);
        items.extend(done("new", 300));
        assert!(prune(&mut items).iter().all(|id| id.starts_with("new-")));

        // With nothing left to retry, each counts for itself.
        let mut items = long(TransferState::Cancelled);
        assert_eq!(prune(&mut items).len(), 50);
    }

    #[test]
    fn an_early_failure_in_a_long_share_is_still_counted() {
        let mut items = vec![member("long", 0, TransferState::Failed)];
        items.extend((1..500).map(|i| member("long", i, TransferState::Done)));
        let open = HashSet::from(["long".to_owned()]);
        assert!(prune_terminal_locked(&mut items, &open).is_empty());
        let members: Vec<&DeviceTransfer> = items.iter().map(|r| &r.transfer).collect();
        let notice = batch_notice("long", &members, "phone").unwrap();
        assert_eq!(notice.title, "499 of 500 sent to tower");
        items[0].transfer.state = TransferState::Cancelled;
        assert_eq!(
            prune_terminal_locked(&mut items, &HashSet::new()).len(),
            300
        );
    }

    #[test]
    fn notices_say_what_happened() {
        let created = "2026-12-04T00:00:00Z";
        let member = |name: &str, state: TransferState, error: Option<TransferError>| {
            let mut r = new_upload_record(
                name.into(),
                "tower",
                "~/Downloads",
                PickedUploadFile {
                    local_path: share_item_path("s-n", 0),
                    name: name.into(),
                    size: 1,
                    mime: None,
                },
                created,
                false,
                Some("b".into()),
            );
            r.transfer.state = state;
            r.transfer.error = error;
            r.transfer
        };
        let err = |code: &str, reason: Option<&str>| {
            Some(TransferError {
                code: code.into(),
                message: "m".into(),
                hint: None,
                reason: reason.map(str::to_owned),
                details: None,
                local: false,
            })
        };
        let one = member("a.jpg", TransferState::Done, None);
        let n = batch_notice("b", &[&one], "phone").unwrap();
        assert_eq!(
            (n.title.as_str(), n.text.as_str()),
            ("Sent to tower", "a.jpg in Downloads")
        );
        assert_eq!(n.dir, "~/Downloads");

        let denied = member("a.jpg", TransferState::Failed, err("denied", None));
        let n = batch_notice("b", &[&denied], "tablet").unwrap();
        assert_eq!(n.text, "This tablet can't add files there.");
        assert!(!n.retry);

        let other = member("a.jpg", TransferState::Failed, err("failed", None));
        assert!(batch_notice("b", &[&other], "phone").unwrap().retry);

        let gone = member(
            "b.jpg",
            TransferState::Failed,
            err("not_found", Some(SHARE_SOURCE_GONE)),
        );
        let lost = member("c.jpg", TransferState::Failed, err("unreachable", None));
        let words = |members: &[&DeviceTransfer], noun| {
            let n = batch_notice("b", members, noun).unwrap();
            (n.title, n.text, n.retry)
        };
        let said = |title: &str, text: &str, retry| (title.to_owned(), text.to_owned(), retry);
        for (noun, text) in [
            (
                "phone",
                "Legion can no longer read the rest. Share it again.",
            ),
            ("computer", "The other files are no longer where they were."),
        ] {
            assert_eq!(
                words(&[&one, &gone], noun),
                said("1 of 2 sent to tower", text, false)
            );
        }
        assert_eq!(
            words(&[&one, &gone, &lost], "phone").1,
            "Open Legion to retry the rest."
        );
        // What can be sent again decides, whichever failed first.
        for members in [[&gone, &lost], [&lost, &gone]] {
            assert_eq!(
                words(&members, "phone"),
                said("Not sent to tower", "tower couldn't be reached.", true)
            );
        }
        let maybe = DeviceTransfer {
            unsure: true,
            ..lost
        };
        assert_eq!(words(&[&maybe], "phone").0, "May not have arrived on tower");
        assert_eq!(
            words(&[&one, &maybe], "phone").0,
            "At least 1 of 2 sent to tower"
        );

        // One that belongs to no batch.
        let alone = |t: &DeviceTransfer| {
            let n = failed_notice(t, "phone");
            (n.title, n.text, n.retry)
        };
        let mut lone = member("b.jpg", TransferState::Failed, err("unreachable", None));
        lone.batch = None;
        assert_eq!(
            alone(&lone),
            said(
                "b.jpg not sent to tower",
                "tower couldn't be reached.",
                true
            )
        );
        lone.error = err("not_found", Some(SHARE_SOURCE_GONE));
        lone.local_path = Some("content://media/1".into());
        assert_eq!(
            alone(&lone),
            said(
                "b.jpg not sent to tower",
                "Legion can no longer read it. Choose it again.",
                false
            )
        );
        lone.direction = TransferDirection::Download;
        lone.error = err("denied", None);
        assert_eq!(
            alone(&lone),
            said(
                "Couldn't download b.jpg",
                "This phone can't read files there.",
                false
            )
        );

        let cancelled = member("b.jpg", TransferState::Cancelled, None);
        assert_eq!(batch_notice("b", &[&one, &cancelled], "phone"), None);

        assert_eq!(folder_display_name("~/Downloads/"), "Downloads");
        assert_eq!(folder_display_name("C:\\Users\\me\\Desktop"), "Desktop");
        assert_eq!(folder_display_name("/"), "/");
        assert_eq!(folder_display_name("~"), "~");
    }

    #[test]
    fn a_folder_is_called_by_its_name() {
        for (dir, name) in [
            ("~/Downloads/", "Downloads"),
            ("C:\\Users\\me\\", "me"),
            ("/home/me/odd\\", "odd\\"),
            ("/home/me/a\\b", "a\\b"),
            ("/", "/"),
        ] {
            assert_eq!(folder_display_name(dir), name);
        }
    }

    #[test]
    fn share_addresses_round_trip_and_refuse_odd_ids() {
        let path = share_item_path("s-1a", 7);
        assert_eq!(parse_share_path(&path), Some(("s-1a", 7)));
        assert!(is_share_path(&path));
        assert_eq!(parse_share_path("share://../x/1"), None);
        assert_eq!(parse_share_path("share://ok/one"), None);
        assert_eq!(parse_share_path("content://media/1"), None);
    }
}

//! Abstraction traits for the filesystem, remote peer, and durable index store.
//!
//! Keeping these three boundaries behind traits lets the core engine run identically against
//! real disks (`RealFs` + `RedbIndexStore`), network peers (supplied by upper crates), and the
//! deterministic fault-injecting simulator.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use legion_os::atomic::write_sync_state;
use legion_xfer::{EntryKind, Hash, Timestamp};
use serde::{Deserialize, Serialize};

use crate::error::{Result, SyncError};
use crate::flush::Flush;
use crate::model::{
    BinEntry, DeferredItem, FetchOptions, FolderId, FolderMarker, FolderMeta, HandshakeHello,
    HeldBackRecord, IndexRecord, MemberId, PageLimit, PeerCursor, PeerHandshake, PendingOp,
    RecordsPage, SyncProblem, validate_folder_id,
};
use crate::path::IgnoreMatcher;

/// Filesystem capabilities and naming rules for a sync member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsCapabilities {
    /// `true` on case-insensitive filesystems (default macOS APFS/HFS+, Windows NTFS).
    pub case_insensitive: bool,
    /// `true` on Unicode-normalizing filesystems (macOS APFS/HFS+ where NFC and NFD names refer
    /// to the same file).
    #[serde(default)]
    pub unicode_normalizing: bool,
    /// `true` on Windows, enforcing reserved DOS device names, forbidden characters, and no
    /// trailing dots or spaces.
    pub windows_naming: bool,
    /// `true` on Unix where symbolic links are synced as links; `false` on Windows where they are
    /// held back and reported as problems.
    pub supports_symlinks: bool,
    /// Maximum length in bytes of any single path segment (`0` means unlimited).
    pub max_segment_len: usize,
    /// Maximum length in bytes of a relative sync path (`0` means unlimited).
    pub max_path_len: usize,
}

impl FsCapabilities {
    /// Typical Linux / case-sensitive Unix defaults.
    pub const fn unix() -> Self {
        Self {
            case_insensitive: false,
            unicode_normalizing: false,
            windows_naming: false,
            supports_symlinks: true,
            max_segment_len: 255,
            max_path_len: 4096,
        }
    }

    /// Typical macOS default APFS (case-insensitive, Unicode-normalizing, supports symlinks).
    pub const fn macos_case_insensitive() -> Self {
        Self {
            case_insensitive: true,
            unicode_normalizing: true,
            windows_naming: false,
            supports_symlinks: true,
            max_segment_len: 255,
            max_path_len: 1024,
        }
    }

    /// Typical Windows NTFS defaults (case-insensitive, Windows naming rules, symlinks held back).
    pub const fn windows() -> Self {
        Self {
            case_insensitive: true,
            unicode_normalizing: false,
            windows_naming: true,
            supports_symlinks: false,
            max_segment_len: 255,
            max_path_len: 240,
        }
    }
}

/// Non-following metadata snapshot of a filesystem entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsMeta {
    /// Kind of object (`File`, `Dir`, or `Symlink`).
    pub kind: EntryKind,
    /// Byte length (`0` for directories and symlinks).
    pub size: u64,
    /// Last modification timestamp.
    pub mtime: Timestamp,
    /// Unix permission bits (`0o777` mask); `None` on Windows.
    pub mode: Option<u32>,
    /// Verbatim target string for symbolic links.
    pub link_target: Option<String>,
    /// Optional local-only change fingerprint (derived from `(dev, ino, ctime)` on Unix or NTFS
    /// `ChangeTime` + `FileId` on Windows) so same-size, same-mtime overwrites and renames are
    /// detected without re-hashing unchanged files.
    pub change_id: Option<u64>,
    /// Stable filesystem object identity `(dev, ino)` on platforms where atomic rename/exchange
    /// preserves it across placement (Unix); `None` when the platform may not preserve identity
    /// across replacement so post-placement verification re-hashes instead.
    pub file_identity: Option<(u64, u64)>,
}

/// One live entry discovered during a [`SyncFs::walk`] or [`SyncFs::walk_subtree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsWalkEntry {
    /// Normalized forward-slash relative path inside the folder root.
    pub path: String,
    /// Non-following metadata captured during the walk.
    pub meta: FsMeta,
}

/// Output of a filesystem walk pass: readable entries plus any skipped `(path, reason)` errors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FsWalkResult {
    /// Readable live entries sorted lexicographically by [`FsWalkEntry::path`].
    pub entries: Vec<FsWalkEntry>,
    /// Entries or directories that could not be inspected (`(path, reason)`).
    ///
    /// Scanning never records deletions for any path equal to or under a skipped entry.
    pub skipped: Vec<(String, String)>,
}

/// A writable handle to a staged file in `.legion-sync/tmp/` that can be flushed and synced to
/// durable storage before atomic placement.
pub trait SyncWrite: Write + Send {
    /// Flushes buffered bytes and commits data to durable storage (`fsync`).
    fn finish_sync(self: Box<Self>) -> Result<()>;

    /// Applies target modification time and Unix permissions (when supported) on the open handle,
    /// flushes buffered bytes, and commits data and metadata to durable storage in a single
    /// `fsync`.
    ///
    /// Returns `Ok(true)` if the writer applied `mtime` and `mode` directly so the caller does
    /// not need a second open + `fsync` via [`SyncFs::set_tmp_metadata`], or `Ok(false)` after
    /// falling back to [`Self::finish_sync`].
    fn finish_sync_with_metadata(
        self: Box<Self>,
        _mtime: Timestamp,
        _mode: Option<u32>,
    ) -> Result<bool> {
        self.finish_sync()?;
        Ok(false)
    }
}

/// Machine-local storage for each sync folder's random instance token.
///
/// The sync index lives inside `.legion-sync/index.redb` so folder files and sync history travel
/// together. The machine's own state directory keeps only one small value per folder — a random
/// instance token also recorded in the folder's index — so reinstalling, copying or moving a
/// folder to another machine, or restoring onto a new machine presents an unknown token and
/// cleanly rotates the incarnation while keeping all history intact.
pub trait InstanceTokenStore {
    /// Reads the last known instance token for `folder_id` on this machine, if any.
    fn read_token(&self, folder_id: &str) -> Result<Option<String>>;

    /// Atomically persists `token` for `folder_id` on this machine.
    fn write_token(&self, folder_id: &str, token: &str) -> Result<()>;

    /// Removes the stored instance token for `folder_id` on this machine, if present.
    fn remove_token(&self, folder_id: &str) -> Result<()>;
}

/// Filesystem-backed [`InstanceTokenStore`] storing one `<folder_id>.token` file per folder
/// inside a machine-local state directory outside the sync folder.
#[derive(Debug, Clone)]
pub struct FileInstanceTokenStore {
    state_dir: PathBuf,
    flush: Flush,
}

impl FileInstanceTokenStore {
    /// Creates a file-backed token store rooted at `state_dir`.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            state_dir: state_dir.as_ref().to_path_buf(),
            flush: Flush::here(),
        }
    }

    /// Returns the state directory backing this token store.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    fn token_path(&self, folder_id: &str) -> Result<PathBuf> {
        validate_folder_id(folder_id)?;
        Ok(self.state_dir.join(format!("{folder_id}.token")))
    }
}

impl InstanceTokenStore for FileInstanceTokenStore {
    fn read_token(&self, folder_id: &str) -> Result<Option<String>> {
        let path = self.token_path(folder_id)?;
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(trimmed))
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(SyncError::from_io(Some(path.display().to_string()), err)),
        }
    }

    fn write_token(&self, folder_id: &str, token: &str) -> Result<()> {
        let path = self.token_path(folder_id)?;
        std::fs::create_dir_all(&self.state_dir)
            .map_err(|err| SyncError::from_io(Some(self.state_dir.display().to_string()), err))?;
        write_sync_state(&path, format!("{token}\n").as_bytes(), self.flush.waits())
            .map_err(|err| SyncError::from_os(Some(path.display().to_string()), err))?;
        Ok(())
    }

    fn remove_token(&self, folder_id: &str) -> Result<()> {
        let path = self.token_path(folder_id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(SyncError::from_io(Some(path.display().to_string()), err)),
        }
    }
}

/// Shared in-memory [`InstanceTokenStore`] for deterministic tests and the simulator.
///
/// Cloning shares the same underlying map so reopening an engine on the same simulated machine
/// sees its persisted token, while calling [`Self::clear`] or passing a fresh store simulates a
/// reinstall or another machine.
#[derive(Debug, Clone, Default)]
pub struct MemoryInstanceTokenStore {
    tokens: Arc<Mutex<BTreeMap<FolderId, String>>>,
}

impl MemoryInstanceTokenStore {
    /// Creates an empty in-memory instance token store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears every token stored in this simulated machine state directory (simulates reinstall).
    pub fn clear(&self) {
        if let Ok(mut map) = self.tokens.lock() {
            map.clear();
        }
    }
}

impl InstanceTokenStore for MemoryInstanceTokenStore {
    fn read_token(&self, folder_id: &str) -> Result<Option<String>> {
        let map = self.tokens.lock().map_err(|_| SyncError::Storage {
            context: "read instance token".to_string(),
            detail: "instance token store lock poisoned".to_string(),
        })?;
        Ok(map.get(folder_id).cloned())
    }

    fn write_token(&self, folder_id: &str, token: &str) -> Result<()> {
        validate_folder_id(folder_id)?;
        let mut map = self.tokens.lock().map_err(|_| SyncError::Storage {
            context: "write instance token".to_string(),
            detail: "instance token store lock poisoned".to_string(),
        })?;
        map.insert(folder_id.to_string(), token.to_string());
        Ok(())
    }

    fn remove_token(&self, folder_id: &str) -> Result<()> {
        let mut map = self.tokens.lock().map_err(|_| SyncError::Storage {
            context: "remove instance token".to_string(),
            detail: "instance token store lock poisoned".to_string(),
        })?;
        map.remove(folder_id);
        Ok(())
    }
}

/// Filesystem boundary of a single sync folder.
///
/// Operations on the live tree are strictly separated from `.legion-sync/tmp/`,
/// `.legion-sync/bin/`, `.legion-sync/index.redb`, and `.legion-sync/marker.json` so no live
/// operation can touch sync metadata or escape the folder root. All placements and bin moves use
/// non-replacing renames or atomic swaps so an entry created or modified in the race window is
/// never silently overwritten.
pub trait SyncFs {
    /// Returns this filesystem's platform naming and case rules.
    fn capabilities(&self) -> FsCapabilities;

    /// Reads the folder identity marker at `.legion-sync/marker.json`, returning `Ok(None)` if
    /// absent (never creating `.legion-sync/` as a side effect).
    fn read_marker(&self) -> Result<Option<FolderMarker>>;

    /// Atomically writes the folder identity marker to `.legion-sync/marker.json`.
    fn write_marker(&self, marker: &FolderMarker) -> Result<()>;

    /// Ensures `.legion-sync/tmp` and `.legion-sync/bin` exist. Called only when initializing a
    /// new folder or after verifying an existing folder marker.
    fn ensure_internal_dirs(&self) -> Result<()>;

    /// Verifies that this folder is neither inside another sync folder nor contains a nested
    /// sync folder.
    fn check_not_nested(&self) -> Result<()> {
        Ok(())
    }

    /// Returns the free bytes currently available on the filesystem that would hold `live_rel`, or
    /// `Ok(None)` if the backend cannot query free space.
    fn available_space_for(&self, _live_rel: &str) -> Result<Option<u64>> {
        Ok(None)
    }

    /// Returns `true` when `live_rel` resides on a different mount/device than `.legion-sync/tmp`
    /// so staging files must be created beside `live_rel` (under an ignored `.legion-*.tmp` name)
    /// for atomic placement.
    fn needs_local_staging(&self, _live_rel: &str) -> Result<bool> {
        Ok(false)
    }

    /// Walks the entire live tree under the folder root, skipping `.legion-sync` at any depth and
    /// any entry matched by `ignore`.
    fn walk(&self, ignore: &IgnoreMatcher) -> Result<FsWalkResult>;

    /// Walks only the live entry or subtree rooted at `rel_root` (used by file watchers for
    /// incremental rescans without walking 500,000 unrelated files).
    fn walk_subtree(&self, rel_root: &str, ignore: &IgnoreMatcher) -> Result<FsWalkResult>;

    /// Inspects a live path without following symlinks, returning `Ok(None)` when absent.
    fn stat_live(&self, rel_path: &str) -> Result<Option<FsMeta>>;

    /// Computes the BLAKE3 digest and byte count of a live regular file using streaming I/O.
    fn hash_live(&self, rel_path: &str) -> Result<(Hash, u64)>;

    /// Opens a live regular file for reading starting at byte `offset` (used when serving files
    /// and ranged resumes to peers).
    fn open_live_read_at(&self, rel_path: &str, offset: u64) -> Result<Box<dyn Read + Send>>;

    /// Opens a live regular file from offset `0`.
    fn open_live_read(&self, rel_path: &str) -> Result<Box<dyn Read + Send>> {
        self.open_live_read_at(rel_path, 0)
    }

    /// Creates `rel_path` and any missing ancestor directories in the live tree.
    fn create_dir_all_live(&self, rel_path: &str) -> Result<()>;

    /// Lists direct child names of a live directory (excluding `.legion-sync`).
    fn list_dir_live(&self, rel_path: &str) -> Result<Vec<String>>;

    /// Removes an empty live directory.
    fn remove_empty_dir_live(&self, rel_path: &str) -> Result<()>;

    /// Creates a live symbolic link pointing to `target`, refusing to replace an existing entry
    /// (returning `FsErrorKind::AlreadyExists` if `rel_path` already exists).
    fn create_symlink_live(&self, rel_path: &str, target: &str) -> Result<()>;

    /// Removes a live symbolic link without following it.
    fn remove_symlink_live(&self, rel_path: &str) -> Result<()>;

    /// Applies modification time and (on Unix) permission bits to a live file or directory.
    fn set_live_metadata(&self, rel_path: &str, mtime: Timestamp, mode: Option<u32>) -> Result<()>;

    /// Atomically renames a live entry to another live path, refusing to overwrite if `to_rel`
    /// already exists (`FsErrorKind::AlreadyExists`).
    fn rename_live_to_live_no_replace(&self, from_rel: &str, to_rel: &str) -> Result<()>;

    /// Syncs the parent directory of `live_rel` to durable storage (used for batched group
    /// commits).
    fn sync_parent_dir_live(&self, _live_rel: &str) -> Result<()> {
        Ok(())
    }

    /// Syncs `.legion-sync/tmp` to durable storage (used once at the end of a batched group
    /// commit).
    fn sync_tmp_dir(&self) -> Result<()> {
        Ok(())
    }

    /// Creates a new staging file inside `.legion-sync/tmp/<tmp_name>`.
    fn create_tmp(&self, tmp_name: &str) -> Result<Box<dyn SyncWrite>>;

    /// Opens an existing staging file inside `.legion-sync/tmp/<tmp_name>` for appending during a
    /// resumed ranged transfer.
    fn open_tmp_append(&self, tmp_name: &str) -> Result<Box<dyn SyncWrite>>;

    /// Inspects a staged file inside `.legion-sync/tmp/<tmp_name>`.
    fn stat_tmp(&self, tmp_name: &str) -> Result<Option<FsMeta>>;

    /// Applies modification time and (on Unix) permission bits to a staged file inside
    /// `.legion-sync/tmp/<tmp_name>` *before* it is placed into the live tree.
    fn set_tmp_metadata(&self, tmp_name: &str, mtime: Timestamp, mode: Option<u32>) -> Result<()>;

    /// Computes the BLAKE3 digest and byte length of `.legion-sync/tmp/<tmp_name>`.
    fn hash_tmp(&self, tmp_name: &str) -> Result<(Hash, u64)>;

    /// Removes `.legion-sync/tmp/<tmp_name>` if it exists.
    fn remove_tmp(&self, tmp_name: &str) -> Result<()>;

    /// Lists filenames currently present inside `.legion-sync/tmp/`.
    fn list_tmp(&self) -> Result<Vec<String>>;

    /// Atomically places `.legion-sync/tmp/<tmp_name>` at `live_rel`, refusing to replace an
    /// existing entry (`FsErrorKind::AlreadyExists`).
    fn commit_tmp_to_live_no_replace(&self, tmp_name: &str, live_rel: &str) -> Result<()>;

    /// Like [`Self::commit_tmp_to_live_no_replace`], but allows deferring parent-directory and
    /// `.legion-sync/tmp` directory `fsync`s to a batch boundary where [`Self::sync_parent_dir_live`]
    /// and [`Self::sync_tmp_dir`] are called before committing the index batch.
    fn commit_tmp_to_live_no_replace_deferred_dir_sync(
        &self,
        tmp_name: &str,
        live_rel: &str,
    ) -> Result<()> {
        self.commit_tmp_to_live_no_replace(tmp_name, live_rel)
    }

    /// Atomically exchanges `.legion-sync/tmp/<tmp_name>` and existing `live_rel` (Linux
    /// `renameat2(RENAME_EXCHANGE)`, macOS `renamex_np(RENAME_SWAP)`).
    ///
    /// Returns `Ok(true)` if the swap succeeded (`tmp_name` now holds the displaced old live
    /// bytes and `live_rel` holds the new bytes), or `Ok(false)` if this OS/filesystem does not
    /// support atomic swap so the caller falls back to [`Self::replace_live_with_tmp_backup`] or
    /// claim-then-rename.
    fn exchange_tmp_with_live(&self, tmp_name: &str, live_rel: &str) -> Result<bool>;

    /// Atomically replaces existing `live_rel` with `.legion-sync/tmp/<tmp_name>`, moving the
    /// displaced old bytes to `.legion-sync/tmp/<backup_tmp>` (Windows `ReplaceFileW`).
    ///
    /// Returns `Ok(true)` if succeeded, or `Ok(false)` if unsupported on this platform.
    fn replace_live_with_tmp_backup(
        &self,
        _tmp_name: &str,
        _live_rel: &str,
        _backup_tmp: &str,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Atomically claims existing `live_rel` by moving it to `.legion-sync/tmp/<tmp_name>`
    /// without replacing any existing tmp file (used for safe deletes and claim-then-rename).
    fn move_live_to_tmp_no_replace(&self, live_rel: &str, tmp_name: &str) -> Result<()>;

    /// Atomically moves verified `.legion-sync/tmp/<tmp_name>` into
    /// `.legion-sync/bin/<bin_data_name>`, refusing to overwrite an existing bin file.
    fn move_tmp_to_bin_no_replace(&self, tmp_name: &str, bin_data_name: &str) -> Result<()>;

    /// Atomically moves a live file directly into `.legion-sync/bin/<bin_data_name>` without
    /// replacing any existing bin file (used for OS litter inside deleted directories).
    fn move_live_to_bin_no_replace(&self, live_rel: &str, bin_data_name: &str) -> Result<()>;

    /// Atomically writes a JSON sidecar metadata file into `.legion-sync/bin/<meta_name>`.
    fn write_bin_meta(&self, meta_name: &str, bytes: &[u8]) -> Result<()>;

    /// Reads `.legion-sync/bin/<meta_name>`, returning `Ok(None)` if absent.
    fn read_bin_meta(&self, meta_name: &str) -> Result<Option<Vec<u8>>>;

    /// Inspects `.legion-sync/bin/<bin_name>`.
    fn stat_bin(&self, bin_name: &str) -> Result<Option<FsMeta>>;

    /// Computes the BLAKE3 digest and byte count of `.legion-sync/bin/<bin_name>`.
    fn hash_bin(&self, bin_name: &str) -> Result<(Hash, u64)>;

    /// Copies `.legion-sync/bin/<bin_data_name>` into `.legion-sync/tmp/<tmp_name>` and syncs it.
    fn copy_bin_to_tmp(&self, bin_data_name: &str, tmp_name: &str) -> Result<()>;

    /// Moves `.legion-sync/bin/<bin_data_name>` to `live_rel` without replacing an existing live
    /// entry (`FsErrorKind::AlreadyExists`), falling back to a synced cross-device copy if the
    /// live destination sits on a different mount than `.legion-sync/bin`.
    fn move_bin_to_live_no_replace(&self, bin_data_name: &str, live_rel: &str) -> Result<()> {
        let tmp_name = format!("promote-{bin_data_name}");
        self.copy_bin_to_tmp(bin_data_name, &tmp_name)?;
        if let Err(err) = self.commit_tmp_to_live_no_replace(&tmp_name, live_rel) {
            let _ = self.remove_tmp(&tmp_name);
            return Err(err);
        }
        self.remove_bin_file(bin_data_name)
    }

    /// Removes `.legion-sync/bin/<bin_name>` if it exists.
    fn remove_bin_file(&self, bin_name: &str) -> Result<()>;

    /// Lists filenames currently present inside `.legion-sync/bin/`.
    fn list_bin(&self) -> Result<Vec<String>>;
}

/// Remote member boundary used during pull-only synchronization, shaped for network transports
/// (handshake with incarnation, cancellable paginated record fetches, and ranged resumable timed
/// file fetches).
pub trait Peer {
    /// Member identifier of this peer.
    fn member_id(&self) -> &str;

    /// Exchanges bidirectional folder/incarnation/sequence-fingerprint identity before pulling.
    fn handshake(&self, caller: &HandshakeHello) -> Result<PeerHandshake>;

    /// Fetches index records created or updated after `(since_incarnation, since_seq)`, bounded by
    /// both `limit.max_records` and `limit.max_bytes`, from a single consistent snapshot of the
    /// peer's index.
    ///
    /// When `since_incarnation` differs from the peer's active incarnation, the peer starts from
    /// sequence `0`. Implementations should check `cancel` cooperatively if provided.
    fn records_since(
        &self,
        since_incarnation: u64,
        since_seq: u64,
        limit: PageLimit,
        cancel: Option<&AtomicBool>,
    ) -> Result<RecordsPage>;

    /// Streams the bytes of `path` (starting at `options.offset`) whose full-file BLAKE3 digest
    /// must equal `expected_hash`.
    fn fetch_file(
        &self,
        path: &str,
        expected_hash: Hash,
        options: &FetchOptions,
    ) -> Result<Box<dyn Read + Send>>;

    /// Best-effort advisory hint sent when the fetcher verified a different hash or size than the
    /// peer's index promised, so the peer can force a re-hash of `path` on its next scan.
    fn report_hash_mismatch(&self, _path: &str) {}
}

/// Atomic batch of mutations committed in a single [`IndexStore::apply_batch`] transaction.
#[derive(Debug, Default, Clone)]
pub struct StoreBatch {
    /// Updated folder metadata, if changed.
    pub folder_meta: Option<FolderMeta>,
    /// Records to insert or replace (updating seq, tombstone, conflict, and case-folding
    /// secondary indexes automatically).
    pub upsert_records: Vec<IndexRecord>,
    /// Record paths to remove (used when clearing records on rebuild or incarnation rotation).
    pub remove_records: Vec<String>,
    /// Peer cursors to update (`peer -> PeerCursor`).
    pub set_peer_cursors: BTreeMap<MemberId, PeerCursor>,
    /// Peer cursors to remove (when a member leaves the folder).
    pub remove_peer_cursors: Vec<MemberId>,
    /// Bin entries to insert or update.
    pub upsert_bin: Vec<BinEntry>,
    /// Bin entry IDs to remove (restored or expired).
    pub remove_bin: Vec<String>,
    /// Held-back peer records to insert or update (keyed by `(from_peer, record.path)`).
    pub upsert_held_back: Vec<HeldBackRecord>,
    /// Held-back record keys `(from_peer, path)` to remove (resolved, applied, or superseded).
    pub remove_held_back: Vec<(MemberId, String)>,
    /// When `true`, clears all held-back entries (used on incarnation rotation).
    pub clear_held_back: bool,
    /// Update to the write-ahead crash journal (`Some(Some(op))` sets it; `Some(None)` clears it;
    /// `None` leaves it unchanged).
    pub set_pending_op: Option<Option<PendingOp>>,
    /// Staged download tmp filenames written by the engine itself to register before creation so
    /// recovery knows which `.legion-sync/tmp/` entries are disposable engine downloads.
    pub add_staged_tmps: Vec<String>,
    /// Staged download tmp filenames to unregister (once placed, exchanged with a live user file,
    /// or cleaned up).
    pub remove_staged_tmps: Vec<String>,
    /// Dense chained sequence fingerprints `(seq, chain_fp)` to insert for our own incarnation.
    pub upsert_seq_fingerprints: Vec<(u64, Hash)>,
    /// Prune stored sequence fingerprints strictly less than this sequence number.
    pub prune_seq_fingerprints_below: Option<u64>,
    /// Clear all stored sequence fingerprints (used on incarnation rotation).
    pub clear_seq_fingerprints: bool,
    /// Durable problems to insert or update (`key -> SyncProblem`).
    pub upsert_problems: Vec<(String, SyncProblem)>,
    /// Durable problem keys to remove.
    pub remove_problems: Vec<String>,
    /// Durable deferrals to insert or update (keyed by `(peer, path)`).
    pub upsert_deferrals: Vec<DeferredItem>,
    /// Durable deferral keys `(peer, path)` to remove.
    pub remove_deferrals: Vec<(MemberId, String)>,
    /// When `true`, clears all durable deferrals (used on incarnation rotation).
    pub clear_deferrals: bool,
}

impl StoreBatch {
    /// Returns `true` when the batch contains no mutations.
    pub fn is_empty(&self) -> bool {
        self.folder_meta.is_none()
            && self.upsert_records.is_empty()
            && self.remove_records.is_empty()
            && self.set_peer_cursors.is_empty()
            && self.remove_peer_cursors.is_empty()
            && self.upsert_bin.is_empty()
            && self.remove_bin.is_empty()
            && self.upsert_held_back.is_empty()
            && self.remove_held_back.is_empty()
            && !self.clear_held_back
            && self.set_pending_op.is_none()
            && self.add_staged_tmps.is_empty()
            && self.remove_staged_tmps.is_empty()
            && self.upsert_seq_fingerprints.is_empty()
            && self.prune_seq_fingerprints_below.is_none()
            && !self.clear_seq_fingerprints
            && self.upsert_problems.is_empty()
            && self.remove_problems.is_empty()
            && self.upsert_deferrals.is_empty()
            && self.remove_deferrals.is_empty()
            && !self.clear_deferrals
    }
}

/// Durable, atomic key-value storage backend for a member's sync index.
pub trait IndexStore {
    /// Returns the schema version recorded in this store.
    fn schema_version(&self) -> Result<u32>;

    /// Migrates an older supported schema version in place to [`crate::INDEX_SCHEMA_VERSION`]
    /// without dropping any records, deletions, or version history.
    ///
    /// Returns `Ok(true)` if an in-place migration ran, or `Ok(false)` if already current.
    fn migrate_schema_in_place(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// Loads the stored [`FolderMeta`], or `Ok(None)` if this store has not yet been initialized.
    fn load_meta(&self) -> Result<Option<FolderMeta>>;

    /// Loads the stored [`FolderMeta`] for reading only. A store may hand out one decoded value
    /// to every caller until the entry changes, because the entry can list tens of thousands of
    /// recently created files and every served file reads it.
    fn load_shared_meta(&self) -> Result<Option<Arc<FolderMeta>>> {
        Ok(self.load_meta()?.map(Arc::new))
    }

    /// Loads one [`IndexRecord`] by exact relative path.
    fn get_record(&self, path: &str) -> Result<Option<IndexRecord>>;

    /// Visits every [`IndexRecord`] in lexicographical path order inside a single read snapshot.
    fn scan_records_in_order(
        &self,
        visitor: &mut dyn FnMut(IndexRecord) -> Result<bool>,
    ) -> Result<()>;

    /// Visits only [`IndexRecord`]s whose path equals `subtree_root` or is a strict descendant
    /// of `subtree_root`, in lexicographical path order.
    fn scan_subtree_in_order(
        &self,
        subtree_root: &str,
        visitor: &mut dyn FnMut(IndexRecord) -> Result<bool>,
    ) -> Result<()>;

    /// Returns `true` if any live record in the index is a strict descendant of `dir_path`.
    fn has_live_descendant(&self, dir_path: &str) -> Result<bool>;

    /// Returns all live exact paths in the index whose case-folded/normalized form equals
    /// `folded_path`.
    fn live_paths_for_folded(&self, folded_path: &str) -> Result<Vec<String>>;

    /// Reads a consistent page of records with `seq > effective_since_seq`, bounded by both
    /// `limit.max_records` and `limit.max_bytes` (always admitting at least one record), together
    /// with the snapshot's incarnation, `local_seq`, direct `caller_acked` cursor, and head
    /// fingerprint.
    fn records_since(
        &self,
        caller_member: &str,
        since_incarnation: u64,
        since_seq: u64,
        limit: PageLimit,
    ) -> Result<RecordsPage>;

    /// Returns all currently active tombstone records.
    fn list_tombstones(&self) -> Result<Vec<IndexRecord>>;

    /// Returns all currently active live conflict copy records.
    fn list_conflicts(&self) -> Result<Vec<IndexRecord>>;

    /// Loads all direct peer cursors (`peer -> PeerCursor`).
    fn load_peer_cursors(&self) -> Result<BTreeMap<MemberId, PeerCursor>>;

    /// Lists all entries currently tracked in `.legion-sync/bin`.
    fn list_bin_entries(&self) -> Result<Vec<BinEntry>>;

    /// Loads one bin entry by its unique ID.
    fn get_bin_entry(&self, id: &str) -> Result<Option<BinEntry>>;

    /// Lists all currently held-back peer records.
    fn list_held_back(&self) -> Result<Vec<HeldBackRecord>>;

    /// Returns the number of currently held-back records.
    fn held_back_count(&self) -> Result<usize>;

    /// Loads the active write-ahead [`PendingOp`], if any.
    fn load_pending_op(&self) -> Result<Option<PendingOp>>;

    /// Lists tmp filenames currently proven to be engine-written staged downloads.
    fn list_staged_tmps(&self) -> Result<BTreeSet<String>>;

    /// Looks up the stored chained sequence fingerprint at `seq` for our current incarnation.
    fn get_seq_fingerprint(&self, seq: u64) -> Result<Option<Hash>>;

    /// Lists all durable sync problems stored in the index (`(key, SyncProblem)`).
    fn list_problems(&self) -> Result<Vec<(String, SyncProblem)>>;

    /// Lists all durable deferred sync items stored in the index.
    fn list_deferrals(&self) -> Result<Vec<DeferredItem>>;

    /// Returns the total number of records (live + tombstones) in the index.
    fn record_count(&self) -> Result<u64>;

    /// Returns the count of currently live regular files in the index (for the deletion brake).
    fn live_file_count(&self) -> Result<u64>;

    /// Applies every mutation in `batch` in a single atomic transaction.
    fn apply_batch(&mut self, batch: StoreBatch) -> Result<()>;
}

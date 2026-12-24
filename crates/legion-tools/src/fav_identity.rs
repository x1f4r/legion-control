//! Node-local file-identity sidecar and bounded background following for favourites.
//!
//! `favorites.toml` is a fleet-synced document whose schema forbids unknown fields and must never
//! leak machine-local inode or volume details. This module keeps a machine-local sidecar at
//! `<state_dir>/sync/favorites-identity.json` keyed by favourite `id`, storing the `(index,
//! birth_time, kind)` identity, parent directory identity, volume hint, mount point, and last
//! observed `gone` status (`"bin"`, `"volume"`, or `"missing"`).
//!
//! When a favourite's stored path is present with the right kind, path always wins and its stored
//! identity is refreshed (covering editor save-via-rename replacement). Only when the stored path
//! is absent (and readable; permission errors are never treated as missing) does the node check
//! whether the mount point is disconnected or try to follow the file/folder by identity within
//! strict entry and time budgets.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use legion_core::config::{ConfigStore, write_atomically};
use legion_core::policy::NOBODY;
use legion_core::{Access, Door, Grant, Node, Paths, Policy};
use legion_os::file_id::{
    birth_time, birth_time_nofollow, path_identity, path_identity_nofollow, resolve_by_id,
};
use legion_os::fs_kind::{is_mount_point_connected, mount_point_of, supports_stable_file_identity};
use legion_os::lock::{FileLock, LockMode};
use serde::{Deserialize, Serialize};

use crate::fav::{
    FavoriteKind, FavoriteRecord, FavoritesFile, PathChange, TargetOs, apply_path_change_blocking,
    expand_tilde_for_host, load_favorites_snapshot, push_favorites_to_fleet,
    strip_windows_verbatim_prefix_str, validate_path_for_os,
};

/// Schema version of `favorites-identity.json`.
pub const SIDECAR_VERSION: u32 = 1;

/// Maximum directory entries examined while attempting to follow one missing favourite.
pub const MAX_ENTRIES_PER_FAVORITE: usize = 2_000;

/// Maximum wall time spent attempting to follow one missing favourite.
pub const MAX_TIME_PER_FAVORITE: Duration = Duration::from_millis(150);

/// Maximum wall time spent on one full identity-refresh pass.
pub const MAX_TIME_PER_PASS: Duration = Duration::from_secs(1);

/// Minimum interval between routine background refresh passes on the same state directory.
pub const REFRESH_DEBOUNCE: Duration = Duration::from_secs(60);

/// Shorter minimum interval used when `fav.list` observes a previously-live favourite with
/// recorded identity that is now missing on disk.
const NEWLY_MISSING_DEBOUNCE: Duration = Duration::from_millis(250);

/// Maximum time `fav.list` may wait for the very first refresh pass after node startup.
pub const FIRST_PASS_LIST_WAIT: Duration = Duration::from_millis(300);

/// Lock timeout for `<state_dir>/sync/favorites-identity.lock`.
const SIDECAR_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// Node-local sidecar document stored at `<state_dir>/sync/favorites-identity.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentitySidecar {
    /// Sidecar schema version (`1`).
    #[serde(default = "default_version")]
    pub version: u32,
    /// Unix epoch milliseconds when the most recent refresh pass finished for this state dir.
    /// Scopes debounce to the state directory rather than a single process lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass_unix_ms: Option<i64>,
    /// Rotating favourite `id` cursor persisted when a pass stops at its time budget so the next
    /// pass resumes from the unreached tail rather than starving entries at the end of the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_cursor: Option<String>,
    /// Per-favourite identity and missing-state records keyed by favourite `id`.
    #[serde(default)]
    pub entries: BTreeMap<String, StoredIdentity>,
}

fn default_version() -> u32 {
    SIDECAR_VERSION
}

impl Default for IdentitySidecar {
    fn default() -> Self {
        Self {
            version: SIDECAR_VERSION,
            last_pass_unix_ms: None,
            scan_cursor: None,
            entries: BTreeMap::new(),
        }
    }
}

/// Stored identity and last observed missing state for one local favourite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredIdentity {
    /// Stored favourite path when this record was last observed.
    pub path: String,
    /// Canonicalized local path captured while the favourite was live, used by `fs.move` /
    /// `fs.remove` / stream rename to match symlinked, `/var` -> `/private/var`, and Windows 8.3
    /// spellings without touching other favourites' filesystems under the favourites lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_path: Option<String>,
    /// File or directory kind.
    pub kind: FavoriteKind,
    /// Volume/device hint (tried first on macOS; never treated as proof across reboots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_hint: Option<u64>,
    /// Stable file index (inode / NTFS file index), present only when birth time is also known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u64>,
    /// OS birth / creation time (nanoseconds since epoch on Unix, 100-ns ticks since 1601 on
    /// Windows), required to guard against inode reuse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub birth_time: Option<i128>,
    /// Parent directory's file index, used to locate a renamed parent folder first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_index: Option<u64>,
    /// Parent directory's birth time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_birth_time: Option<i128>,
    /// Mount point (Linux/macOS) or drive root (Windows) recorded when the path was present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<String>,
    /// Missing reason (`"bin"`, `"volume"`, or `"missing"`), omitted when present or unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gone: Option<String>,
    /// Number of directory entries already examined in an earlier budget-limited scan, so later
    /// passes advance through large folders rather than re-scanning the same prefix forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_skip: Option<usize>,
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

impl StoredIdentity {
    /// Returns `true` when both `index` and `birth_time` are recorded and eligible for following.
    pub fn has_followable_identity(&self) -> bool {
        self.index.is_some() && self.birth_time.is_some()
    }
}

/// Summary of one [`refresh_blocking`] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshReport {
    /// Number of favourites followed to a new path and rewritten in `favorites.toml`.
    pub followed: usize,
    /// Number of favourites newly recorded or refreshed in the sidecar.
    pub refreshed: usize,
    /// Number of favourites marked as `"bin"`, `"volume"`, or `"missing"`.
    pub marked_gone: usize,
    /// Number of stale sidecar entries pruned because their favourite is no longer live.
    pub pruned: usize,
    /// True if the per-pass or per-item budget cut short at least one lookup.
    pub budget_hit: bool,
}

/// Budget limits for a refresh pass (exposed for deterministic unit tests).
#[derive(Clone, Copy, Debug)]
pub struct RefreshBudget {
    /// Maximum directory entries examined per favourite.
    pub max_entries_per_favorite: usize,
    /// Maximum time spent per favourite.
    pub max_time_per_favorite: Duration,
    /// Maximum total time spent on the pass.
    pub max_time_per_pass: Duration,
}

impl Default for RefreshBudget {
    fn default() -> Self {
        Self {
            max_entries_per_favorite: MAX_ENTRIES_PER_FAVORITE,
            max_time_per_favorite: MAX_TIME_PER_FAVORITE,
            max_time_per_pass: MAX_TIME_PER_PASS,
        }
    }
}

/// Path to `<state_dir>/sync/favorites-identity.json`.
pub fn sidecar_path(paths: &Paths) -> PathBuf {
    paths
        .state_dir()
        .join("sync")
        .join("favorites-identity.json")
}

fn sidecar_lock_path(paths: &Paths) -> PathBuf {
    paths
        .state_dir()
        .join("sync")
        .join("favorites-identity.lock")
}

fn acquire_sidecar_lock(paths: &Paths) -> Option<FileLock> {
    let lock_path = sidecar_lock_path(paths);
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    FileLock::acquire_timeout(&lock_path, LockMode::Exclusive, SIDECAR_LOCK_TIMEOUT).ok()
}

/// Loads `<state_dir>/sync/favorites-identity.json`, returning an empty sidecar if missing or
/// unreadable.
pub fn load_sidecar(paths: &Paths) -> IdentitySidecar {
    let path = sidecar_path(paths);
    let Ok(Some(bytes)) = legion_core::config::read_regular_file(&path) else {
        return IdentitySidecar::default();
    };
    serde_json::from_slice::<IdentitySidecar>(&bytes).unwrap_or_default()
}

/// Atomically writes `<state_dir>/sync/favorites-identity.json`.
pub fn save_sidecar(paths: &Paths, sidecar: &IdentitySidecar) -> io::Result<()> {
    let path = sidecar_path(paths);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(sidecar).map_err(io::Error::other)?;
    write_atomically(&path, &bytes).map_err(|err| io::Error::other(err.to_string()))
}

/// Captures the current filesystem identity for `local_path` if it exists with the expected
/// `kind`. Returns `None` if `local_path` cannot be inspected or does not match `kind`.
fn capture_identity(
    stored_path: &str,
    kind: FavoriteKind,
    local_path: &Path,
) -> Option<StoredIdentity> {
    capture_identity_with_check(stored_path, kind, local_path, supports_stable_file_identity)
}

fn capture_identity_with_check(
    stored_path: &str,
    kind: FavoriteKind,
    local_path: &Path,
    is_stable_fs: impl FnOnce(&Path) -> bool,
) -> Option<StoredIdentity> {
    let meta = std::fs::metadata(local_path).ok()?;
    let matches_kind = match kind {
        FavoriteKind::Dir => meta.is_dir(),
        FavoriteKind::File => !meta.is_dir(),
    };
    if !matches_kind {
        return None;
    }
    let mount_point = mount_point_of(local_path);
    let stable = is_stable_fs(local_path);
    let (volume_hint, index, bt) = if stable {
        match (path_identity(local_path), birth_time(local_path)) {
            (Some(pid), Some(btime)) => (Some(pid.volume), Some(pid.index), Some(btime)),
            _ => (None, None, None),
        }
    } else {
        (None, None, None)
    };
    let (parent_index, parent_birth_time) = if index.is_some()
        && let Some(parent) = local_path.parent()
    {
        match (path_identity(parent), birth_time(parent)) {
            (Some(ppid), Some(pbtime)) => (Some(ppid.index), Some(pbtime)),
            _ => (None, None),
        }
    } else {
        (None, None)
    };

    let canonical_path = std::fs::canonicalize(local_path)
        .ok()
        .map(|p| strip_windows_verbatim_prefix_str(&p.to_string_lossy()).into_owned());
    Some(StoredIdentity {
        path: stored_path.to_owned(),
        canonical_path,
        kind,
        volume_hint,
        index,
        birth_time: bt,
        parent_index,
        parent_birth_time,
        mount_point,
        gone: None,
        scan_skip: None,
    })
}

/// Records or refreshes the sidecar entry for one favourite on this node (`fav.add` / `fav.set`).
pub fn record_entry_blocking(paths: &Paths, id: &str, record: &FavoriteRecord, local_path: &Path) {
    let Some(captured) = capture_identity(&record.path, record.kind, local_path) else {
        return;
    };
    let Some(_lock) = acquire_sidecar_lock(paths) else {
        return;
    };
    let mut sidecar = load_sidecar(paths);
    if sidecar.entries.get(id) != Some(&captured) {
        sidecar.entries.insert(id.to_owned(), captured);
        let _ = save_sidecar(paths, &sidecar);
    }
}

/// Captures filesystem identity for any live local favourite in `favorites` not yet present in the
/// sidecar (metadata lookups only, zero directory scans). Used right after a `favorites.toml` sync
/// merge or on `fav.list` so newly synced local favourites record their identity even within the
/// routine 60 s pass debounce or over one-shot SSH RPC calls.
pub fn record_uncaptured_entries_blocking(
    paths: &Paths,
    favorites: &FavoritesFile,
    node_name: &str,
) -> usize {
    let home = paths.home();
    let initial = load_sidecar(paths);
    let mut captured = Vec::new();
    for (id, rec) in &favorites.entries {
        if rec.machine != node_name || initial.entries.contains_key(id) {
            continue;
        }
        if validate_path_for_os(&rec.path, Some(TargetOs::HOST)).is_err() {
            continue;
        }
        let local_path = expand_tilde_for_host(&rec.path, home);
        if let Some(entry) = capture_identity(&rec.path, rec.kind, &local_path) {
            captured.push((id.clone(), entry));
        }
    }
    if captured.is_empty() {
        return 0;
    }
    let Some(_lock) = acquire_sidecar_lock(paths) else {
        return 0;
    };
    let mut sidecar = load_sidecar(paths);
    let mut added = 0usize;
    for (id, entry) in captured {
        if let std::collections::btree_map::Entry::Vacant(slot) = sidecar.entries.entry(id) {
            slot.insert(entry);
            added += 1;
        }
    }
    if added > 0 {
        let _ = save_sidecar(paths, &sidecar);
    }
    added
}

/// Removes one or more favourite ids from the sidecar (`fav.remove`, tombstones, path removal).
pub fn remove_entries_blocking(paths: &Paths, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let Some(_lock) = acquire_sidecar_lock(paths) else {
        return;
    };
    let mut sidecar = load_sidecar(paths);
    let mut changed = false;
    for id in ids {
        if sidecar.entries.remove(id).is_some() {
            changed = true;
        }
    }
    if changed {
        let _ = save_sidecar(paths, &sidecar);
    }
}

/// Updates sidecar keys after a node-side path move (`apply_path_change_blocking`), transferring
/// and refreshing identities for rewritten ids.
pub fn apply_rewritten_ids_blocking(
    paths: &Paths,
    rewritten: &[(String, String)],
    favorites: &FavoritesFile,
    node_name: &str,
) {
    rewrite_ids_blocking(paths, rewritten, favorites, node_name, false);
}

/// Records the identities under their new ids before `favorites.toml` names those, and keeps the
/// old ones. `legion fav.list` ends while a refresh may still be running: one that ended between the
/// two files would leave a favourite nobody knows the identity of, to be lost at its next move.
pub fn announce_rewritten_ids_blocking(
    paths: &Paths,
    rewritten: &[(String, String)],
    favorites: &FavoritesFile,
    node_name: &str,
) {
    rewrite_ids_blocking(paths, rewritten, favorites, node_name, true);
}

fn rewrite_ids_blocking(
    paths: &Paths,
    rewritten: &[(String, String)],
    favorites: &FavoritesFile,
    node_name: &str,
    keep_old: bool,
) {
    if rewritten.is_empty() {
        return;
    }
    let Some(_lock) = acquire_sidecar_lock(paths) else {
        return;
    };
    let mut sidecar = load_sidecar(paths);
    let mut changed = false;
    for (old_id, new_id) in rewritten {
        let prev = sidecar.entries.get(old_id).cloned();
        if !keep_old && prev.is_some() && old_id != new_id {
            sidecar.entries.remove(old_id);
            changed = true;
        }
        if let Some(rec) = favorites.entries.get(new_id)
            && rec.machine == node_name
        {
            let local_path = expand_tilde_for_host(&rec.path, paths.home());
            if let Some(captured) = capture_identity(&rec.path, rec.kind, &local_path) {
                if sidecar.entries.get(new_id) != Some(&captured) {
                    sidecar.entries.insert(new_id.clone(), captured);
                    changed = true;
                }
            } else if let Some(mut carried) = prev {
                carried.path = rec.path.clone();
                carried.gone = None;
                sidecar.entries.insert(new_id.clone(), carried);
                changed = true;
            }
        }
    }
    if changed {
        let _ = save_sidecar(paths, &sidecar);
    }
}

/// Returns `true` when `path` lies inside an OS trash / recycle-bin folder:
/// `~/.Trash`, `~/.local/share/Trash`, a `.Trash-<uid>` folder at a mount root,
/// macOS external-volume `.Trashes/<uid>`, or `$Recycle.Bin`.
pub fn is_bin_path(path: &Path, home: Option<&Path>) -> bool {
    if let Some(h) = home {
        let mac_trash = h.join(".Trash");
        let linux_trash = h.join(".local").join("share").join("Trash");
        if path == mac_trash
            || path.starts_with(&mac_trash)
            || path == linux_trash
            || path.starts_with(&linux_trash)
        {
            return true;
        }
    }

    let raw = path.to_string_lossy();
    let segs: Vec<&str> = raw
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    for (i, seg) in segs.iter().enumerate() {
        if seg.eq_ignore_ascii_case("$recycle.bin") {
            return true;
        }
        if *seg == ".Trash" {
            return true;
        }
        // macOS external-volume trash: `/Volumes/<vol>/.Trashes/<uid>/...` (or `/.Trashes/<uid>/...`).
        if *seg == ".Trashes"
            && segs
                .get(i + 1)
                .is_some_and(|next| !next.is_empty() && next.bytes().all(|b| b.is_ascii_digit()))
        {
            return true;
        }
        if let Some(uid_part) = seg.strip_prefix(".Trash-")
            && !uid_part.is_empty()
            && uid_part.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
        if *seg == ".local"
            && segs.get(i + 1) == Some(&"share")
            && segs.get(i + 2) == Some(&"Trash")
        {
            return true;
        }
    }
    false
}

#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    Found(PathBuf),
    InBin,
    NotFound,
    BudgetExceeded { next_skip: Option<usize> },
}

struct SearchState {
    entries_examined: usize,
    skip_remaining: usize,
    max_entries: usize,
    item_deadline: Instant,
    pass_deadline: Instant,
    visited_dirs: HashSet<PathBuf>,
}

impl SearchState {
    fn new(budget: RefreshBudget, pass_deadline: Instant, initial_skip: usize) -> Self {
        Self {
            entries_examined: 0,
            skip_remaining: initial_skip,
            max_entries: budget.max_entries_per_favorite,
            item_deadline: Instant::now() + budget.max_time_per_favorite,
            pass_deadline,
            visited_dirs: HashSet::new(),
        }
    }

    fn exhausted(&self) -> bool {
        if self.entries_examined >= self.max_entries {
            return true;
        }
        let now = Instant::now();
        now >= self.item_deadline || now >= self.pass_deadline
    }

    fn time_exhausted(&self) -> bool {
        let now = Instant::now();
        now >= self.item_deadline || now >= self.pass_deadline
    }
}

fn verify_candidate(
    candidate: &Path,
    want_index: u64,
    want_birth: i128,
    want_kind: FavoriteKind,
    required_dev: Option<u64>,
) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(candidate) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    let kind_ok = match want_kind {
        FavoriteKind::Dir => meta.is_dir(),
        FavoriteKind::File => meta.is_file(),
    };
    if !kind_ok {
        return false;
    }
    let Some(pid) = path_identity_nofollow(candidate) else {
        return false;
    };
    if pid.index != want_index {
        return false;
    }
    if let Some(dev) = required_dev
        && pid.volume != dev
    {
        return false;
    }
    if birth_time_nofollow(candidate) != Some(want_birth) {
        return false;
    }
    supports_stable_file_identity(candidate)
}

#[cfg(unix)]
fn dir_entry_inode_hint(entry: &std::fs::DirEntry) -> Option<u64> {
    use std::os::unix::fs::DirEntryExt;
    Some(entry.ino())
}

#[cfg(not(unix))]
fn dir_entry_inode_hint(_entry: &std::fs::DirEntry) -> Option<u64> {
    None
}

fn scan_dir_for_identity(
    dir: &Path,
    want_index: u64,
    want_birth: i128,
    want_kind: FavoriteKind,
    required_dev: Option<u64>,
    state: &mut SearchState,
) -> Option<Result<PathBuf, ()>> {
    if state.exhausted() {
        return Some(Err(()));
    }
    if !state.visited_dirs.insert(dir.to_path_buf()) {
        return None;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return None;
    };
    for entry in read_dir {
        if state.skip_remaining > 0 {
            if state.time_exhausted() {
                return Some(Err(()));
            }
            state.skip_remaining -= 1;
            continue;
        }
        if state.exhausted() {
            return Some(Err(()));
        }
        state.entries_examined += 1;
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let kind_ok = match want_kind {
            FavoriteKind::Dir => ft.is_dir(),
            FavoriteKind::File => ft.is_file(),
        };
        if !kind_ok {
            continue;
        }
        if let Some(ino) = dir_entry_inode_hint(&entry)
            && ino != want_index
        {
            continue;
        }
        let path = entry.path();
        if verify_candidate(&path, want_index, want_birth, want_kind, required_dev) {
            return Some(Ok(path));
        }
    }
    None
}

fn collect_direct_subdirs(
    dir: &Path,
    skip: Option<&Path>,
    required_dev: Option<u64>,
    state: &mut SearchState,
) -> Vec<PathBuf> {
    let mut subdirs = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return subdirs;
    };
    for entry in read_dir {
        if state.exhausted() {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let path = entry.path();
        if skip.is_some_and(|s| s == path) {
            continue;
        }
        if let Some(dev) = required_dev
            && path_identity_nofollow(&path).is_some_and(|p| p.volume != dev)
        {
            continue;
        }
        subdirs.push(path);
    }
    subdirs.sort();
    subdirs
}

fn candidate_bin_dirs(home: Option<&Path>, mount_point: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(h) = home {
        dirs.push(h.join(".local").join("share").join("Trash").join("files"));
        dirs.push(h.join(".local").join("share").join("Trash"));
        dirs.push(h.join(".Trash"));
    }
    #[cfg(unix)]
    if let Some(mp) = mount_point
        && !mp.is_empty()
        && mp != "/"
    {
        let uid = nix::unistd::Uid::effective().as_raw();
        let base = Path::new(mp).join(format!(".Trash-{uid}"));
        dirs.push(base.join("files"));
        dirs.push(base);
        dirs.push(Path::new(mp).join(".Trashes").join(uid.to_string()));
    }
    #[cfg(not(unix))]
    let _ = mount_point;
    dirs
}

fn resolve_missing_favorite(
    local_path: &Path,
    stored: &StoredIdentity,
    home: Option<&Path>,
    budget: RefreshBudget,
    pass_deadline: Instant,
) -> Resolution {
    let (Some(want_index), Some(want_birth)) = (stored.index, stored.birth_time) else {
        return Resolution::NotFound;
    };
    let old_parent = local_path.parent();
    // On Unix, when the old parent folder still exists, reject candidates on a different device
    // (guards against repeated inode numbers across btrfs subvolumes and bind mounts).
    let required_dev = if cfg!(unix) {
        old_parent
            .filter(|p| std::fs::metadata(p).is_ok())
            .and_then(path_identity)
            .map(|p| p.volume)
    } else {
        None
    };

    // 1. OS fast lookup (macOS /.vol + F_GETPATH; Windows NTFS OpenFileById + GetFinalPathName).
    if let Some(fast_path) = resolve_by_id(stored.volume_hint, want_index, local_path)
        && verify_candidate(
            &fast_path,
            want_index,
            want_birth,
            stored.kind,
            required_dev,
        )
    {
        return if is_bin_path(&fast_path, home) {
            Resolution::InBin
        } else {
            Resolution::Found(fast_path)
        };
    }

    // 2. Bounded directory search (all OSes).
    let initial_skip = stored.scan_skip.unwrap_or(0);
    let mut state = SearchState::new(budget, pass_deadline, initial_skip);
    let mut budget_hit = false;

    macro_rules! try_scan {
        ($dir:expr) => {
            match scan_dir_for_identity(
                $dir,
                want_index,
                want_birth,
                stored.kind,
                required_dev,
                &mut state,
            ) {
                Some(Ok(found)) => {
                    return if is_bin_path(&found, home) {
                        Resolution::InBin
                    } else {
                        Resolution::Found(found)
                    };
                }
                Some(Err(())) => {
                    budget_hit = true;
                }
                None => {}
            }
        };
    }

    let grandparent = old_parent.and_then(Path::parent);
    if let Some(parent) = old_parent
        && std::fs::metadata(parent).is_ok()
    {
        // (a) Old parent folder (rename in place).
        try_scan!(parent);
        if !budget_hit {
            // (b) Direct child folders inside the old parent.
            for child in collect_direct_subdirs(parent, None, required_dev, &mut state) {
                try_scan!(&child);
                if budget_hit {
                    break;
                }
            }
        }
        if !budget_hit && let Some(gp) = grandparent {
            // (c) Grandparent folder and sibling folders beside the old parent.
            try_scan!(gp);
            if !budget_hit {
                for sibling in collect_direct_subdirs(gp, Some(parent), required_dev, &mut state) {
                    try_scan!(&sibling);
                    if budget_hit {
                        break;
                    }
                }
            }
        }
    } else {
        // Old parent itself is missing: try locating the renamed parent by its stored identity.
        let mut found_parent: Option<PathBuf> = None;
        if let (Some(p_idx), Some(p_bt)) = (stored.parent_index, stored.parent_birth_time)
            && let Some(gp) = grandparent
        {
            if let Some(fast_parent) = resolve_by_id(stored.volume_hint, p_idx, gp)
                && verify_candidate(&fast_parent, p_idx, p_bt, FavoriteKind::Dir, None)
            {
                found_parent = Some(fast_parent);
            }
            if found_parent.is_none() && !state.exhausted() {
                let mut p_state = SearchState::new(budget, pass_deadline, 0);
                if let Some(Ok(p)) =
                    scan_dir_for_identity(gp, p_idx, p_bt, FavoriteKind::Dir, None, &mut p_state)
                {
                    found_parent = Some(p);
                } else if let Some(ggp) = gp.parent() {
                    for gp_sib in collect_direct_subdirs(ggp, Some(gp), None, &mut p_state) {
                        if let Some(Ok(p)) = scan_dir_for_identity(
                            &gp_sib,
                            p_idx,
                            p_bt,
                            FavoriteKind::Dir,
                            None,
                            &mut p_state,
                        ) {
                            found_parent = Some(p);
                            break;
                        }
                        if p_state.exhausted() {
                            budget_hit = true;
                            break;
                        }
                    }
                }
                state.entries_examined = state
                    .entries_examined
                    .saturating_add(p_state.entries_examined);
            }
        }

        if let Some(ref renamed_parent) = found_parent {
            // O(1) direct check for the same file name inside the renamed parent.
            if let Some(name) = local_path.file_name() {
                let direct = renamed_parent.join(name);
                if verify_candidate(&direct, want_index, want_birth, stored.kind, None) {
                    return if is_bin_path(&direct, home) {
                        Resolution::InBin
                    } else {
                        Resolution::Found(direct)
                    };
                }
            }
            try_scan!(renamed_parent);
            if !budget_hit {
                for child in collect_direct_subdirs(renamed_parent, None, None, &mut state) {
                    try_scan!(&child);
                    if budget_hit {
                        break;
                    }
                }
            }
        }

        if !budget_hit && let Some(gp) = grandparent {
            try_scan!(gp);
            if !budget_hit {
                for sibling in collect_direct_subdirs(gp, None, None, &mut state) {
                    try_scan!(&sibling);
                    if budget_hit {
                        break;
                    }
                }
            }
        }
    }

    // 3. Check standard OS bin folders so trashed files on Linux are reported as `gone: "bin"`
    //    rather than plain `"missing"`. Always try the O(1) direct filename check in each bin
    //    folder even if the parent scan hit the time budget (guards against huge parent folders or
    //    brief scheduler stalls misclassifying a trashed file as plain missing for 60 s).
    let bin_dirs = candidate_bin_dirs(home, stored.mount_point.as_deref());
    if let Some(name) = local_path.file_name() {
        for bin_dir in &bin_dirs {
            if !bin_dir.is_dir() {
                continue;
            }
            if verify_candidate(
                &bin_dir.join(name),
                want_index,
                want_birth,
                stored.kind,
                None,
            ) {
                return Resolution::InBin;
            }
        }
    }
    if !budget_hit {
        for bin_dir in &bin_dirs {
            if !bin_dir.is_dir() {
                continue;
            }
            match scan_dir_for_identity(
                bin_dir,
                want_index,
                want_birth,
                stored.kind,
                None,
                &mut state,
            ) {
                Some(Ok(_)) => return Resolution::InBin,
                Some(Err(())) => {
                    budget_hit = true;
                    break;
                }
                None => {}
            }
        }
    }

    if budget_hit || state.exhausted() {
        let max_skip_cap = budget.max_entries_per_favorite.saturating_mul(10);
        let advanced = initial_skip.saturating_add(state.entries_examined);
        let next_skip = (advanced > initial_skip && advanced < max_skip_cap).then_some(advanced);
        Resolution::BudgetExceeded { next_skip }
    } else {
        Resolution::NotFound
    }
}

/// Builds a non-admin grant from `policy.toml` (falling back to the default policy) so the
/// follower enforces Legion's own dirs, built-in secret locations (such as `~/.ssh`), and any
/// owner-configured `secrets = [...]` entries before accepting a resolved destination.
fn follower_visibility_grant(paths: &Paths) -> Grant {
    let policy = ConfigStore::new(paths.config_dir())
        .get::<Policy>()
        .map(|p| (*p).clone())
        .unwrap_or_default();
    policy.grant(NOBODY, paths)
}

/// On case-insensitive filesystems (macOS, Windows), detects when an existing non-symlink entry's
/// on-disk final component differs only in letter case from `stored_path`, returning the updated
/// stored path with only the final component replaced.
#[cfg(any(target_os = "macos", windows))]
fn detect_case_only_rename(local_path: &Path, stored_path: &str) -> Option<String> {
    let sym = std::fs::symlink_metadata(local_path).ok()?;
    if sym.file_type().is_symlink() {
        return None;
    }
    let stored_name = local_path.file_name()?.to_str()?;
    let canon = std::fs::canonicalize(local_path).ok()?;
    let canon_name = canon.file_name()?.to_str()?;
    if canon_name == stored_name || !canon_name.eq_ignore_ascii_case(stored_name) {
        return None;
    }
    let trimmed = stored_path.trim_end_matches(['/', '\\']);
    if !trimmed.ends_with(stored_name) {
        return None;
    }
    let prefix = &trimmed[..trimmed.len() - stored_name.len()];
    Some(format!("{prefix}{canon_name}"))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn detect_case_only_rename(_local_path: &Path, _stored_path: &str) -> Option<String> {
    None
}

/// Runs one synchronous identity refresh pass for `node_name` under `paths` using default budgets.
///
/// For each live favourite on `node_name`:
/// - Path present with matching kind -> records or refreshes identity and clears `gone` (D7).
/// - Path unreadable (`PermissionDenied`) -> leaves `gone` unset (D5).
/// - Path absent with disconnected mount point -> marks `gone: "volume"`, never follows or prunes.
/// - Path absent with recorded identity -> resolves via OS fast path / bounded search (D11), then
///   follows via [`apply_path_change_blocking`] (D10) or marks `gone: "bin"` / `gone: "missing"`.
/// - Prunes sidecar entries that no longer correspond to any live favourite on `node_name`.
pub fn refresh_blocking(paths: &Paths, node_name: &str) -> RefreshReport {
    refresh_blocking_with_budget(paths, node_name, RefreshBudget::default())
}

/// Like [`refresh_blocking`] with explicit entry and time budgets (for unit tests).
pub fn refresh_blocking_with_budget(
    paths: &Paths,
    node_name: &str,
    budget: RefreshBudget,
) -> RefreshReport {
    let Ok(favorites) = load_favorites_snapshot(paths) else {
        return RefreshReport::default();
    };
    let initial_sidecar = load_sidecar(paths);
    let follow_grant = follower_visibility_grant(paths);
    let mut upserts: BTreeMap<String, StoredIdentity> = BTreeMap::new();
    let mut rewritten_removals: HashSet<String> = HashSet::new();
    let mut report = RefreshReport::default();
    let pass_deadline = Instant::now() + budget.max_time_per_pass;
    let home = paths.home();

    // Collect local entries: unmarked entries (gone = None) run before already-marked ones.
    // Within unmarked entries, directories run before files so a newly renamed folder moves its
    // descendants in one rewrite; within already-marked entries, drop the dirs-first key so
    // marked folders cannot starve marked files, and rotate `scan_cursor` across the whole group.
    let resume_cursor = initial_sidecar.scan_cursor.as_deref();
    let mut local_entries: Vec<(String, FavoriteRecord)> = favorites
        .entries
        .iter()
        .filter(|(_, rec)| rec.machine == node_name)
        .map(|(id, rec)| (id.clone(), rec.clone()))
        .collect();
    local_entries.sort_by(|(id_a, a), (id_b, b)| {
        let marked_a = initial_sidecar
            .entries
            .get(id_a)
            .is_some_and(|s| s.gone.is_some());
        let marked_b = initial_sidecar
            .entries
            .get(id_b)
            .is_some_and(|s| s.gone.is_some());
        let dir_a = !marked_a && a.kind != FavoriteKind::Dir;
        let dir_b = !marked_b && b.kind != FavoriteKind::Dir;
        let wrapped_a = resume_cursor.is_some_and(|c| id_a.as_str() < c);
        let wrapped_b = resume_cursor.is_some_and(|c| id_b.as_str() < c);
        marked_a
            .cmp(&marked_b)
            .then_with(|| dir_a.cmp(&dir_b))
            .then_with(|| wrapped_a.cmp(&wrapped_b))
            .then_with(|| id_a.cmp(id_b))
    });

    // Track ids already rewritten earlier in this pass (for example a file inside a renamed dir).
    let mut rewritten_old_ids: HashSet<String> = HashSet::new();
    let mut next_cursor: Option<String> = None;
    let mut looked_up = false;

    for (id, rec) in local_entries {
        if rewritten_old_ids.contains(&id) {
            continue;
        }
        if validate_path_for_os(&rec.path, Some(TargetOs::HOST)).is_err() {
            continue;
        }
        let local_path = expand_tilde_for_host(&rec.path, home);

        match std::fs::metadata(&local_path) {
            Ok(meta) => {
                let kind_ok = match rec.kind {
                    FavoriteKind::Dir => meta.is_dir(),
                    FavoriteKind::File => !meta.is_dir(),
                };
                if kind_ok {
                    // On case-insensitive disks (macOS, Windows), pick up cheap case-only external
                    // renames when the on-disk final component's casing changed.
                    if let Some(updated_path) = detect_case_only_rename(&local_path, &rec.path)
                        && let Ok(change_report) = apply_path_change_blocking(
                            paths,
                            node_name,
                            PathChange::Moved {
                                from: rec.path.clone(),
                                to: updated_path.clone(),
                                is_dir: rec.kind == FavoriteKind::Dir,
                            },
                        )
                        && change_report.moved > 0
                    {
                        report.followed += change_report.moved;
                        for (old_id, new_id) in &change_report.rewritten_ids {
                            rewritten_old_ids.insert(old_id.clone());
                            if old_id != new_id {
                                rewritten_removals.insert(old_id.clone());
                            }
                        }
                        if let Ok(latest) = load_favorites_snapshot(paths) {
                            for (_, new_id) in &change_report.rewritten_ids {
                                if let Some(new_rec) = latest.entries.get(new_id) {
                                    let lp = expand_tilde_for_host(&new_rec.path, home);
                                    if let Some(cap) =
                                        capture_identity(&new_rec.path, new_rec.kind, &lp)
                                    {
                                        upserts.insert(new_id.clone(), cap);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    // D7: path wins; refresh stored identity and clear any previous gone state.
                    if let Some(captured) = capture_identity(&rec.path, rec.kind, &local_path)
                        && initial_sidecar.entries.get(&id) != Some(&captured)
                    {
                        upserts.insert(id.clone(), captured);
                        report.refreshed += 1;
                    }
                    continue;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                // D5: access denied is not "moved" or "missing".
                if let Some(stored) = initial_sidecar.entries.get(&id)
                    && stored.gone.is_some()
                {
                    let mut updated = stored.clone();
                    updated.gone = None;
                    updated.scan_skip = None;
                    upserts.insert(id.clone(), updated);
                }
                continue;
            }
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                continue;
            }
            Err(_) => {}
        }

        // Path is absent (or replaced by the wrong kind). Even a pass that had no time left when it
        // got here looks one up, or on a slow machine the same one would be next forever. That
        // lookup knows the deadline too and stops at its first step.
        if looked_up && Instant::now() >= pass_deadline {
            report.budget_hit = true;
            next_cursor = Some(id.clone());
            break;
        }
        looked_up = true;

        let existing_stored = initial_sidecar.entries.get(&id).cloned();

        // Check whether the recorded mount point / drive root is disconnected.
        if let Some(ref stored) = existing_stored
            && let Some(ref mp) = stored.mount_point
            && !is_mount_point_connected(mp)
        {
            if stored.gone.as_deref() != Some("volume") {
                let mut updated = stored.clone();
                updated.gone = Some("volume".to_owned());
                updated.scan_skip = None;
                upserts.insert(id.clone(), updated);
                report.marked_gone += 1;
            }
            continue;
        }

        if let Some(ref stored) = existing_stored
            && stored.has_followable_identity()
        {
            match resolve_missing_favorite(&local_path, stored, home, budget, pass_deadline) {
                Resolution::Found(new_path) => {
                    let new_str = new_path.to_string_lossy().into_owned();
                    let visible = follow_grant.check_path(&new_path, Access::Read).is_ok();
                    let valid = visible
                        && !is_bin_path(&new_path, home)
                        && validate_path_for_os(&new_str, Some(TargetOs::HOST)).is_ok();
                    if valid {
                        match apply_path_change_blocking(
                            paths,
                            node_name,
                            PathChange::Moved {
                                from: rec.path.clone(),
                                to: new_str.clone(),
                                is_dir: rec.kind == FavoriteKind::Dir,
                            },
                        ) {
                            Ok(change_report) if change_report.moved > 0 => {
                                report.followed += change_report.moved;
                                for (old_id, new_id) in &change_report.rewritten_ids {
                                    rewritten_old_ids.insert(old_id.clone());
                                    if old_id != new_id {
                                        rewritten_removals.insert(old_id.clone());
                                    }
                                }
                                if let Ok(latest) = load_favorites_snapshot(paths) {
                                    for (_, new_id) in &change_report.rewritten_ids {
                                        if let Some(new_rec) = latest.entries.get(new_id) {
                                            let lp = expand_tilde_for_host(&new_rec.path, home);
                                            if let Some(cap) =
                                                capture_identity(&new_rec.path, new_rec.kind, &lp)
                                            {
                                                upserts.insert(new_id.clone(), cap);
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                    // Could not follow (for example hidden/secret path, own dir, or write error):
                    // treat as not found and mark missing without revealing the path.
                    if stored.gone.as_deref() != Some("missing") || stored.scan_skip.is_some() {
                        let mut updated = stored.clone();
                        updated.gone = Some("missing".to_owned());
                        updated.scan_skip = None;
                        upserts.insert(id.clone(), updated);
                        report.marked_gone += 1;
                    }
                }
                Resolution::InBin => {
                    if stored.gone.as_deref() != Some("bin") || stored.scan_skip.is_some() {
                        let mut updated = stored.clone();
                        updated.gone = Some("bin".to_owned());
                        updated.scan_skip = None;
                        upserts.insert(id.clone(), updated);
                        report.marked_gone += 1;
                    }
                }
                Resolution::NotFound => {
                    if stored.gone.as_deref() != Some("missing") || stored.scan_skip.is_some() {
                        let mut updated = stored.clone();
                        updated.gone = Some("missing".to_owned());
                        updated.scan_skip = None;
                        upserts.insert(id.clone(), updated);
                        report.marked_gone += 1;
                    }
                }
                Resolution::BudgetExceeded { next_skip } => {
                    report.budget_hit = true;
                    // Mark missing right away so `fav.list` does not re-trigger a 1 s storm, and
                    // store scan progress so the next routine pass advances past the scanned prefix.
                    let mut updated = stored.clone();
                    let newly_marked = updated.gone.as_deref() != Some("missing");
                    updated.gone = Some("missing".to_owned());
                    updated.scan_skip = next_skip;
                    upserts.insert(id.clone(), updated);
                    if newly_marked {
                        report.marked_gone += 1;
                    }
                }
            }
        } else {
            // No followable identity recorded: mark missing in sidecar.
            let needs_update = initial_sidecar
                .entries
                .get(&id)
                .and_then(|s| s.gone.as_deref())
                != Some("missing");
            if needs_update {
                let mut entry = existing_stored.unwrap_or(StoredIdentity {
                    path: rec.path.clone(),
                    canonical_path: None,
                    kind: rec.kind,
                    volume_hint: None,
                    index: None,
                    birth_time: None,
                    parent_index: None,
                    parent_birth_time: None,
                    mount_point: None,
                    gone: None,
                    scan_skip: None,
                });
                entry.gone = Some("missing".to_owned());
                entry.scan_skip = None;
                upserts.insert(id.clone(), entry);
                report.marked_gone += 1;
            }
        }
    }

    #[cfg(test)]
    run_before_sidecar_save_hook(paths);

    // Merge updates onto the latest on-disk sidecar under the sidecar lock so concurrent `fav.add`
    // or `fav.set` writes that happened while this pass scanned the filesystem are never clobbered.
    if let Some(_lock) = acquire_sidecar_lock(paths) {
        let mut disk_sidecar = load_sidecar(paths);
        let latest_live_ids: HashSet<String> = load_favorites_snapshot(paths)
            .map(|latest| {
                latest
                    .entries
                    .iter()
                    .filter(|(_, rec)| rec.machine == node_name)
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_else(|_| {
                favorites
                    .entries
                    .iter()
                    .filter(|(_, rec)| rec.machine == node_name)
                    .map(|(id, _)| id.clone())
                    .collect()
            });

        let mut changed = false;
        if disk_sidecar.scan_cursor != next_cursor {
            disk_sidecar.scan_cursor = next_cursor;
            changed = true;
        }
        for old_id in &rewritten_removals {
            if disk_sidecar.entries.remove(old_id).is_some() {
                changed = true;
            }
        }
        for (id, entry) in upserts {
            if !latest_live_ids.contains(&id) {
                continue;
            }
            // Do not overwrite a fresher live entry written concurrently for a different path.
            if let Some(existing) = disk_sidecar.entries.get(&id)
                && existing.path != entry.path
                && existing.gone.is_none()
                && entry.gone.is_some()
            {
                continue;
            }
            if disk_sidecar.entries.get(&id) != Some(&entry) {
                disk_sidecar.entries.insert(id, entry);
                changed = true;
            }
        }

        let before_len = disk_sidecar.entries.len();
        disk_sidecar
            .entries
            .retain(|id, _| latest_live_ids.contains(id));
        let pruned = before_len - disk_sidecar.entries.len();
        if pruned > 0 {
            report.pruned = pruned;
            changed = true;
        }

        let now_ms = now_unix_ms();
        let stamp_stale = disk_sidecar.last_pass_unix_ms.is_none_or(|prev| {
            now_ms.saturating_sub(prev) >= (REFRESH_DEBOUNCE.as_millis() as i64)
        });
        if changed || stamp_stale || report.followed > 0 || report.budget_hit {
            disk_sidecar.last_pass_unix_ms = Some(now_ms);
            let _ = save_sidecar(paths, &disk_sidecar);
        }
    }

    report
}

struct PassScheduler {
    in_flight: bool,
    completed_passes: u64,
    last_completed: Option<Instant>,
    done_rx: tokio::sync::watch::Receiver<bool>,
}

impl PassScheduler {
    fn new() -> Self {
        let (_tx, done_rx) = tokio::sync::watch::channel(true);
        Self {
            in_flight: false,
            completed_passes: 0,
            last_completed: None,
            done_rx,
        }
    }
}

fn scheduler_map() -> &'static StdMutex<HashMap<PathBuf, Arc<StdMutex<PassScheduler>>>> {
    static MAP: OnceLock<StdMutex<HashMap<PathBuf, Arc<StdMutex<PassScheduler>>>>> =
        OnceLock::new();
    MAP.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn scheduler_for(state_dir: &Path) -> Arc<StdMutex<PassScheduler>> {
    let mut guard = scheduler_map().lock().unwrap_or_else(|p| p.into_inner());
    Arc::clone(
        guard
            .entry(state_dir.to_path_buf())
            .or_insert_with(|| Arc::new(StdMutex::new(PassScheduler::new()))),
    )
}

fn persisted_debounce_active(paths: &Paths, debounce: Duration) -> (bool, bool) {
    let sidecar = load_sidecar(paths);
    let Some(last_ms) = sidecar.last_pass_unix_ms else {
        return (false, true);
    };
    let elapsed_ms = now_unix_ms().saturating_sub(last_ms);
    let within = elapsed_ms >= 0 && (elapsed_ms as u128) < debounce.as_millis();
    (within, false)
}

/// Spawns a debounced background refresh pass for `node`, pushing `favorites.toml` to reachable
/// peers if any favourite was followed to a new path.
pub fn spawn_background_refresh(
    node: &Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<jiff::Timestamp>,
    force_if_stale: bool,
) -> Option<tokio::sync::watch::Receiver<bool>> {
    let sched = scheduler_for(node.paths().state_dir());
    let debounce = if force_if_stale {
        NEWLY_MISSING_DEBOUNCE
    } else {
        REFRESH_DEBOUNCE
    };
    let (disk_debounced, _) = persisted_debounce_active(node.paths(), debounce);
    let (done_tx, done_rx) = {
        let mut guard = sched.lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_flight {
            return Some(guard.done_rx.clone());
        }
        if disk_debounced {
            return None;
        }
        if let Some(last) = guard.last_completed
            && last.elapsed() < debounce
        {
            return None;
        }
        let (tx, rx) = tokio::sync::watch::channel(false);
        guard.in_flight = true;
        guard.done_rx = rx.clone();
        (tx, rx)
    };

    let node_cloned = node.clone();
    let sched_cloned = Arc::clone(&sched);
    tokio::spawn(async move {
        let paths = node_cloned.paths().clone();
        let node_name = node_cloned.name();
        let report = tokio::task::spawn_blocking(move || refresh_blocking(&paths, &node_name))
            .await
            .unwrap_or_default();

        {
            let mut guard = sched_cloned.lock().unwrap_or_else(|p| p.into_inner());
            guard.in_flight = false;
            guard.completed_passes = guard.completed_passes.saturating_add(1);
            guard.last_completed = Some(Instant::now());
        }
        let _ = done_tx.send(true);

        if report.followed > 0 {
            let _ = push_favorites_to_fleet(&node_cloned, door, device, credential_expires).await;
        }
    });

    Some(done_rx)
}

/// Triggers an asynchronous identity refresh pass at node startup.
pub fn spawn_startup_refresh(node: &Node) {
    let _ = spawn_background_refresh(node, Door::Cli, None, None, false);
}

/// Triggers an identity refresh pass after a `favorites.toml` merge brought in entries for this
/// node (bypassing the 60 s routine debounce so newly synced local favourites record their
/// identity promptly).
pub fn spawn_post_merge_refresh(
    node: &Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<jiff::Timestamp>,
) {
    let _ = spawn_background_refresh(node, door, device, credential_expires, true);
}

/// Triggered by `fav.list`: schedules a background pass if due (or if a previously-live local
/// favourite with recorded identity is now absent on disk). Awaits the pass for up to
/// [`FIRST_PASS_LIST_WAIT`] (300 ms) only for the very first pass on this state directory or when
/// a newly-missing local favourite triggered a fresh pass; steady-state calls answer immediately
/// from the sidecar without blocking.
pub async fn maybe_refresh_for_list(
    node: &Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<jiff::Timestamp>,
    has_newly_missing_local: bool,
) -> bool {
    let debounce = if has_newly_missing_local {
        NEWLY_MISSING_DEBOUNCE
    } else {
        REFRESH_DEBOUNCE
    };
    let (disk_debounced, never_ran_on_state_dir) =
        persisted_debounce_active(node.paths(), debounce);
    if disk_debounced {
        return false;
    }
    let Some(mut done_rx) = spawn_background_refresh(
        node,
        door,
        device,
        credential_expires,
        has_newly_missing_local,
    ) else {
        return false;
    };
    if never_ran_on_state_dir || has_newly_missing_local {
        let _ = tokio::time::timeout(FIRST_PASS_LIST_WAIT, done_rx.wait_for(|&done| done)).await;
        return true;
    }
    false
}

#[cfg(test)]
type BeforeSaveHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
fn before_save_hooks() -> &'static StdMutex<HashMap<PathBuf, BeforeSaveHook>> {
    static HOOKS: OnceLock<StdMutex<HashMap<PathBuf, BeforeSaveHook>>> = OnceLock::new();
    HOOKS.get_or_init(|| StdMutex::new(HashMap::new()))
}

#[cfg(test)]
fn set_before_sidecar_save_hook(state_dir: PathBuf, hook: BeforeSaveHook) {
    before_save_hooks()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(state_dir, hook);
}

#[cfg(test)]
fn run_before_sidecar_save_hook(paths: &Paths) {
    let hook = before_save_hooks()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(paths.state_dir());
    if let Some(f) = hook {
        f();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fav::{favorite_id, write_favorites_for_test};

    /// The default budget with more time than any machine takes, so that only its limit on entries
    /// can end a search.
    const PATIENT: RefreshBudget = RefreshBudget {
        max_entries_per_favorite: MAX_ENTRIES_PER_FAVORITE,
        max_time_per_favorite: Duration::from_secs(60),
        max_time_per_pass: Duration::from_secs(60),
    };

    fn make_disk_tempdir() -> tempfile::TempDir {
        // Use the worktree's target dir (ext4/btrfs/APFS/NTFS) rather than /tmp (tmpfs may lack
        // STATX_BTIME on some Linux kernels).
        let base = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        tempfile::tempdir_in(&base).unwrap_or_else(|_| tempfile::tempdir().unwrap())
    }

    fn seed_favorite(
        paths: &Paths,
        node: &str,
        path: &Path,
        kind: FavoriteKind,
        label: Option<&str>,
        pinned: bool,
    ) -> String {
        let path_str = path.to_string_lossy().into_owned();
        let id = favorite_id(node, &path_str);
        let mut favs = load_favorites_snapshot(paths).unwrap_or_default();
        let stamp = "2026-01-10T10:00:00.000Z".to_owned();
        favs.entries.insert(
            id.clone(),
            FavoriteRecord {
                machine: node.to_owned(),
                path: path_str,
                kind,
                label: label.map(str::to_owned),
                pinned,
                added_at: stamp.clone(),
                added_by: "owner".to_owned(),
                updated_at: stamp.clone(),
                updated_on: node.to_owned(),
                label_updated_at: stamp.clone(),
                label_updated_on: node.to_owned(),
                pinned_updated_at: stamp,
                pinned_updated_on: node.to_owned(),
            },
        );
        write_favorites_for_test(paths, &favs);
        id
    }

    #[test]
    fn bin_path_detection_matches_all_os_trash_shapes() {
        let home = Path::new("/home/me");
        assert!(is_bin_path(
            Path::new("/home/me/.local/share/Trash/files/plan.md"),
            Some(home)
        ));
        assert!(is_bin_path(
            Path::new("/home/me/.Trash/plan.md"),
            Some(home)
        ));
        assert!(is_bin_path(
            Path::new("/Volumes/Backup/.Trashes/501/plan.md"),
            Some(home)
        ));
        assert!(is_bin_path(Path::new("/.Trashes/501/plan.md"), Some(home)));
        assert!(is_bin_path(
            Path::new("/mnt/data/.Trash-1000/files/plan.md"),
            Some(home)
        ));
        assert!(is_bin_path(
            Path::new(r"C:\$Recycle.Bin\S-1-5-21\plan.md"),
            None
        ));
        assert!(is_bin_path(Path::new(r"D:\$RECYCLE.BIN\plan.md"), None));
        assert!(!is_bin_path(
            Path::new("/home/me/notes/plan.md"),
            Some(home)
        ));
        assert!(!is_bin_path(
            Path::new("/home/me/TrashNotes/plan.md"),
            Some(home)
        ));
    }

    #[test]
    fn identity_follows_rename_sibling_move_parent_rename_and_atomic_replace() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        let notes = home.join("notes");
        let archive = home.join("archive");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);

        let plan = notes.join("plan.md");
        std::fs::write(&plan, b"v1").unwrap();

        // Skip filesystem-dependent assertions only if the test filesystem has no birth time.
        if birth_time(&plan).is_none() || !supports_stable_file_identity(&plan) {
            return;
        }

        let id1 = seed_favorite(
            &paths,
            "tower",
            &plan,
            FavoriteKind::File,
            Some("My Plan"),
            true,
        );

        // 1. Initial pass records identity in sidecar.
        let r0 = refresh_blocking(&paths, "tower");
        assert_eq!(r0.refreshed, 1);
        let sidecar0 = load_sidecar(&paths);
        let stored0 = sidecar0.entries.get(&id1).unwrap();
        assert!(stored0.has_followable_identity());
        assert!(stored0.gone.is_none());

        // 2. Atomic replace at the same path refreshes identity (D7: path wins).
        let tmp = notes.join("plan.md.tmp");
        std::fs::write(&tmp, b"v2").unwrap();
        std::fs::rename(&tmp, &plan).unwrap();
        let r_replace = refresh_blocking(&paths, "tower");
        assert_eq!(r_replace.followed, 0);
        let sidecar1 = load_sidecar(&paths);
        let stored1 = sidecar1.entries.get(&id1).unwrap();
        assert_eq!(stored1.index, path_identity(&plan).map(|p| p.index));
        assert_eq!(stored1.birth_time, birth_time(&plan));

        // 3. Rename in place outside Legion -> followed automatically.
        let roadmap = notes.join("roadmap.md");
        std::fs::rename(&plan, &roadmap).unwrap();
        let r_rename = refresh_blocking_with_budget(&paths, "tower", PATIENT);
        assert_eq!(r_rename.followed, 1);
        let favs_after_rename = load_favorites_snapshot(&paths).unwrap();
        let id2 = favorite_id("tower", &roadmap.to_string_lossy());
        assert!(!favs_after_rename.entries.contains_key(&id1));
        assert_eq!(
            favs_after_rename.entries[&id2].label.as_deref(),
            Some("My Plan")
        );
        assert!(favs_after_rename.entries[&id2].pinned);

        // 4. Move to sibling folder (`notes` -> `archive`) outside Legion -> followed.
        let archived = archive.join("roadmap.md");
        std::fs::rename(&roadmap, &archived).unwrap();
        let r_sib = refresh_blocking_with_budget(&paths, "tower", PATIENT);
        assert_eq!(r_sib.followed, 1);
        let id3 = favorite_id("tower", &archived.to_string_lossy());
        assert!(
            load_favorites_snapshot(&paths)
                .unwrap()
                .entries
                .contains_key(&id3)
        );

        // 5. Rename parent folder (`archive` -> `vault`) outside Legion -> followed via parent id.
        let vault = home.join("vault");
        std::fs::rename(&archive, &vault).unwrap();
        let r_parent = refresh_blocking_with_budget(&paths, "tower", PATIENT);
        assert_eq!(r_parent.followed, 1);
        let in_vault = vault.join("roadmap.md");
        let id4 = favorite_id("tower", &in_vault.to_string_lossy());
        assert!(
            load_favorites_snapshot(&paths)
                .unwrap()
                .entries
                .contains_key(&id4)
        );
    }

    #[test]
    fn identity_respects_birth_time_mismatch_bin_budget_and_pruning() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        let notes = home.join("notes");
        let trash = home.join(".local/share/Trash/files");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::create_dir_all(&trash).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);

        let doc = notes.join("doc.md");
        std::fs::write(&doc, b"hello").unwrap();
        if birth_time(&doc).is_none() || !supports_stable_file_identity(&doc) {
            return;
        }

        // 1. Birth time mismatch (simulating reused inode) must NOT follow.
        let id_doc = seed_favorite(&paths, "tower", &doc, FavoriteKind::File, None, false);
        refresh_blocking(&paths, "tower");
        let mut sc = load_sidecar(&paths);
        sc.entries.get_mut(&id_doc).unwrap().birth_time = Some(123_456_789);
        save_sidecar(&paths, &sc).unwrap();

        let renamed = notes.join("doc-renamed.md");
        std::fs::rename(&doc, &renamed).unwrap();
        let r_mismatch = refresh_blocking(&paths, "tower");
        assert_eq!(r_mismatch.followed, 0);
        let sc_after = load_sidecar(&paths);
        assert_eq!(
            sc_after
                .entries
                .get(&id_doc)
                .and_then(|e| e.gone.as_deref()),
            Some("missing")
        );

        // 2. Move into bin -> marked `gone: "bin"`, never followed.
        let id_bin = seed_favorite(&paths, "tower", &renamed, FavoriteKind::File, None, false);
        refresh_blocking(&paths, "tower");
        let trashed = trash.join("doc-renamed.md");
        std::fs::rename(&renamed, &trashed).unwrap();
        let r_bin = refresh_blocking(&paths, "tower");
        assert_eq!(r_bin.followed, 0);
        let sc_bin = load_sidecar(&paths);
        assert_eq!(
            sc_bin.entries.get(&id_bin).and_then(|e| e.gone.as_deref()),
            Some("bin")
        );

        // 3. Budget cut-off marks missing immediately (preventing a 1 s fav.list storm) and records
        //    scan progress so subsequent bounded passes advance through the folder and find the file.
        let big = home.join("big");
        std::fs::create_dir_all(&big).unwrap();
        for i in 0..25 {
            std::fs::write(big.join(format!("filler-{i:02}.txt")), b"x").unwrap();
        }
        let target = big.join("target.md");
        std::fs::write(&target, b"find me").unwrap();
        let id_budget = seed_favorite(&paths, "tower", &target, FavoriteKind::File, None, false);
        refresh_blocking(&paths, "tower");
        let target_moved = big.join("zzz-target.md");
        std::fs::rename(&target, &target_moved).unwrap();

        let tight = RefreshBudget {
            max_entries_per_favorite: 5,
            ..PATIENT
        };
        let mut followed = false;
        let mut saw_budget_hit = false;
        for _ in 0..10 {
            let r = refresh_blocking_with_budget(&paths, "tower", tight);
            if r.followed > 0 {
                followed = true;
                break;
            }
            if r.budget_hit {
                saw_budget_hit = true;
                let sc = load_sidecar(&paths);
                let entry = sc.entries.get(&id_budget).unwrap();
                assert_eq!(
                    entry.gone.as_deref(),
                    Some("missing"),
                    "budget overrun must mark gone so fav.list does not rescan every second"
                );
                assert!(
                    entry.scan_skip.is_some(),
                    "budget overrun must record scan progress"
                );
            }
        }
        assert!(
            followed,
            "bounded passes must advance through the folder and eventually follow the file"
        );
        let _ = saw_budget_hit;

        // 4. Sidecar pruning drops entries no longer present in favorites.toml.
        let mut sc_orphan = load_sidecar(&paths);
        sc_orphan.entries.insert(
            "fav-0000000000000000".to_owned(),
            StoredIdentity {
                path: "/home/me/stale.md".to_owned(),
                canonical_path: None,
                kind: FavoriteKind::File,
                volume_hint: None,
                index: None,
                birth_time: None,
                parent_index: None,
                parent_birth_time: None,
                mount_point: None,
                gone: Some("missing".to_owned()),
                scan_skip: None,
            },
        );
        save_sidecar(&paths, &sc_orphan).unwrap();
        let r_prune = refresh_blocking(&paths, "tower");
        assert!(r_prune.pruned >= 1);
        assert!(
            !load_sidecar(&paths)
                .entries
                .contains_key("fav-0000000000000000")
        );

        // 5. Missing birth time -> never followed, marked missing.
        let no_bt = notes.join("nobt.md");
        std::fs::write(&no_bt, b"no birth").unwrap();
        let id_nobt = seed_favorite(&paths, "tower", &no_bt, FavoriteKind::File, None, false);
        refresh_blocking(&paths, "tower");
        let mut sc_nobt = load_sidecar(&paths);
        sc_nobt.entries.get_mut(&id_nobt).unwrap().birth_time = None;
        save_sidecar(&paths, &sc_nobt).unwrap();
        std::fs::rename(&no_bt, notes.join("nobt-2.md")).unwrap();
        let r_nobt = refresh_blocking(&paths, "tower");
        assert_eq!(r_nobt.followed, 0);
        assert_eq!(
            load_sidecar(&paths)
                .entries
                .get(&id_nobt)
                .and_then(|e| e.gone.as_deref()),
            Some("missing")
        );
    }

    #[test]
    fn follower_refuses_secret_locations_and_own_dirs_and_respects_volume_fs_and_permissions() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        let notes = home.join("notes");
        let ssh_dir = home.join(".ssh");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::create_dir_all(paths.state_dir()).unwrap();

        // 1. Secret location (~/.ssh) must never be followed or revealed (treated as missing).
        let backup = notes.join("id_backup");
        std::fs::write(&backup, b"secret-key").unwrap();
        if birth_time(&backup).is_some() {
            let id_secret =
                seed_favorite(&paths, "tower", &backup, FavoriteKind::File, None, false);
            refresh_blocking(&paths, "tower");
            let moved_secret = ssh_dir.join("id_backup");
            std::fs::rename(&backup, &moved_secret).unwrap();

            let r_sec = refresh_blocking(&paths, "tower");
            assert_eq!(r_sec.followed, 0, "must never follow into ~/.ssh");
            let favs = load_favorites_snapshot(&paths).unwrap();
            assert!(
                favs.entries.contains_key(&id_secret),
                "old favourite must stay at old path"
            );
            assert!(
                !favs.entries.values().any(|r| r.path.contains(".ssh")),
                "~/.ssh must never appear in favorites.toml: {:?}",
                favs.entries
            );
            assert_eq!(
                load_sidecar(&paths)
                    .entries
                    .get(&id_secret)
                    .and_then(|e| e.gone.as_deref()),
                Some("missing")
            );
        }

        // 2. Legion's own config/state dir must never be followed into (kills M8).
        let cfg_file = paths.config_dir().parent().unwrap().join("outside-cfg.txt");
        std::fs::write(&cfg_file, b"cfg").unwrap();
        if birth_time(&cfg_file).is_some() {
            let id_own = seed_favorite(&paths, "tower", &cfg_file, FavoriteKind::File, None, false);
            refresh_blocking(&paths, "tower");
            let into_cfg = paths.config_dir().join("moved-into-config.txt");
            std::fs::rename(&cfg_file, &into_cfg).unwrap();

            let r_own = refresh_blocking(&paths, "tower");
            assert_eq!(
                r_own.followed, 0,
                "must never follow into Legion config_dir"
            );
            assert!(
                load_favorites_snapshot(&paths)
                    .unwrap()
                    .entries
                    .contains_key(&id_own)
            );
            assert_eq!(
                load_sidecar(&paths)
                    .entries
                    .get(&id_own)
                    .and_then(|e| e.gone.as_deref()),
                Some("missing")
            );
        }

        // 3. Disconnected volume reports `gone: "volume"` rather than `"missing"` (kills M6).
        let fake_mount = dir.path().join("unmounted-drive-legion-test");
        let fake_file = fake_mount.join("movie.mkv");
        let id_vol = seed_favorite(&paths, "tower", &fake_file, FavoriteKind::File, None, false);
        let mut sc_vol = load_sidecar(&paths);
        sc_vol.entries.insert(
            id_vol.clone(),
            StoredIdentity {
                path: fake_file.to_string_lossy().into_owned(),
                canonical_path: None,
                kind: FavoriteKind::File,
                volume_hint: Some(99),
                index: Some(12345),
                birth_time: Some(1),
                parent_index: None,
                parent_birth_time: None,
                mount_point: Some(fake_mount.to_string_lossy().into_owned()),
                gone: None,
                scan_skip: None,
            },
        );
        save_sidecar(&paths, &sc_vol).unwrap();
        let r_vol = refresh_blocking(&paths, "tower");
        assert_eq!(r_vol.followed, 0);
        assert_eq!(
            load_sidecar(&paths)
                .entries
                .get(&id_vol)
                .and_then(|e| e.gone.as_deref()),
            Some("volume"),
            "disconnected mount point must report gone=volume"
        );

        // 4. Denied filesystem (vfat/msdos/exfat/network) must not record followable identity
        //    even when the OS reports both a file index and a birth time (kills M7).
        let stable_sample = notes.join("unstable-fs-check.txt");
        std::fs::write(&stable_sample, b"hello").unwrap();
        if birth_time(&stable_sample).is_some() && path_identity(&stable_sample).is_some() {
            let cap_unstable = capture_identity_with_check(
                &stable_sample.to_string_lossy(),
                FavoriteKind::File,
                &stable_sample,
                |_| false,
            )
            .unwrap();
            assert!(
                !cap_unstable.has_followable_identity(),
                "unstable filesystem must never record followable identity"
            );
            let cap_stable = capture_identity_with_check(
                &stable_sample.to_string_lossy(),
                FavoriteKind::File,
                &stable_sample,
                |_| true,
            )
            .unwrap();
            assert!(cap_stable.has_followable_identity());
        }
        #[cfg(target_os = "linux")]
        if let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") {
            for line in mountinfo.lines() {
                let Some((pre, post)) = line.split_once(" - ") else {
                    continue;
                };
                let fstype = post.split_whitespace().next().unwrap_or("");
                if !matches!(fstype, "vfat" | "msdos" | "exfat") {
                    continue;
                }
                let Some(mp) = pre.split_whitespace().nth(4) else {
                    continue;
                };
                assert!(
                    !supports_stable_file_identity(Path::new(mp)),
                    "denied filesystem {fstype} at {mp} must report unstable"
                );
                break;
            }
        }

        // 5. Cross-volume candidate is rejected on Unix when old parent exists (kills M3).
        #[cfg(target_os = "linux")]
        {
            let dev_dir = Path::new("/dev");
            let shm_dir = Path::new("/dev/shm");
            if let (Some(dev_id), Some(shm_id)) = (path_identity(dev_dir), path_identity(shm_dir))
                && dev_id.volume != shm_id.volume
                && let Ok(shm_tmp) = tempfile::NamedTempFile::new_in(shm_dir)
                && let (Some(pid), Some(bt)) =
                    (path_identity(shm_tmp.path()), birth_time(shm_tmp.path()))
            {
                let stored = StoredIdentity {
                    path: "/dev/legion_m3_ghost_entry".to_owned(),
                    canonical_path: None,
                    kind: FavoriteKind::File,
                    volume_hint: Some(dev_id.volume),
                    index: Some(pid.index),
                    birth_time: Some(bt),
                    parent_index: None,
                    parent_birth_time: None,
                    mount_point: Some("/dev".to_owned()),
                    gone: None,
                    scan_skip: None,
                };
                let res = resolve_missing_favorite(
                    Path::new("/dev/legion_m3_ghost_entry"),
                    &stored,
                    Some(&home),
                    PATIENT,
                    Instant::now() + PATIENT.max_time_per_pass,
                );
                assert_eq!(
                    res,
                    Resolution::NotFound,
                    "must not follow a candidate on a different device (/dev/shm vs /dev)"
                );
            }
        }

        // 6. PermissionDenied is never treated as missing and clears any stale gone state (kills M9).
        #[cfg(unix)]
        if nix::unistd::Uid::effective().as_raw() != 0 {
            use std::os::unix::fs::PermissionsExt;
            let locked_dir = notes.join("locked");
            std::fs::create_dir_all(&locked_dir).unwrap();
            let locked_file = locked_dir.join("private.txt");
            std::fs::write(&locked_file, b"ok").unwrap();
            let id_perm = seed_favorite(
                &paths,
                "tower",
                &locked_file,
                FavoriteKind::File,
                None,
                false,
            );
            refresh_blocking(&paths, "tower");
            // Pre-seed a stale `gone = "missing"` so PermissionDenied must actively clear it.
            let mut sc_perm = load_sidecar(&paths);
            sc_perm.entries.get_mut(&id_perm).unwrap().gone = Some("missing".to_owned());
            save_sidecar(&paths, &sc_perm).unwrap();

            struct RestoreMode(PathBuf);
            impl Drop for RestoreMode {
                fn drop(&mut self) {
                    let _ =
                        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
                }
            }
            std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
            let _restore = RestoreMode(locked_dir.clone());

            refresh_blocking(&paths, "tower");
            assert_eq!(
                load_sidecar(&paths)
                    .entries
                    .get(&id_perm)
                    .and_then(|e| e.gone.as_deref()),
                None,
                "PermissionDenied must never mark a favourite as missing and must clear stale gone"
            );
        }

        // 7. State-dir-scoped debounce is persisted on disk across processes, and concurrent
        //    sidecar record_entry_blocking is preserved when refresh merges on save.
        let sc_now = load_sidecar(&paths);
        assert!(
            sc_now.last_pass_unix_ms.is_some(),
            "refresh pass must persist last_pass_unix_ms in sidecar"
        );
        let (debounced, never_ran) = persisted_debounce_active(&paths, REFRESH_DEBOUNCE);
        assert!(debounced && !never_ran);

        let extra_file = notes.join("concurrent.txt");
        std::fs::write(&extra_file, b"hi").unwrap();
        let id_extra = seed_favorite(
            &paths,
            "tower",
            &extra_file,
            FavoriteKind::File,
            None,
            false,
        );
        let favs_snap = load_favorites_snapshot(&paths).unwrap();
        record_entry_blocking(
            &paths,
            &id_extra,
            &favs_snap.entries[&id_extra],
            &extra_file,
        );
        refresh_blocking(&paths, "tower");
        assert!(load_sidecar(&paths).entries.contains_key(&id_extra));

        // 8. A newly synced local favourite arriving within the 60 s routine debounce still gets
        //    its identity recorded by record_uncaptured_entries_blocking so a subsequent external
        //    rename can be followed immediately.
        let synced_file = notes.join("synced-before-rename.txt");
        std::fs::write(&synced_file, b"synced").unwrap();
        let id_synced = seed_favorite(
            &paths,
            "tower",
            &synced_file,
            FavoriteKind::File,
            None,
            false,
        );
        assert!(
            !load_sidecar(&paths).entries.contains_key(&id_synced),
            "freshly synced entry is not yet in sidecar"
        );
        let favs_after_sync = load_favorites_snapshot(&paths).unwrap();
        assert_eq!(
            record_uncaptured_entries_blocking(&paths, &favs_after_sync, "tower"),
            1
        );
        assert_eq!(
            record_uncaptured_entries_blocking(&paths, &favs_after_sync, "tower"),
            0,
            "second call is a no-op once recorded"
        );
        assert!(
            load_sidecar(&paths)
                .entries
                .get(&id_synced)
                .is_some_and(StoredIdentity::has_followable_identity)
        );
    }

    #[test]
    fn missing_entries_do_not_starve_under_pass_budget() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        let big = home.join("big");
        std::fs::create_dir_all(&big).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);
        // Large enough that each missing-entry lookup hits the per-entry time cap on every OS
        // without slowing down Windows NTFS file creation.
        let filler_count: usize = if cfg!(windows) { 1_500 } else { 30_000 };
        for i in 0..filler_count {
            std::fs::write(big.join(format!("filler-{i:05}.txt")), b"").unwrap();
        }
        // Reserve the highest ID before seeding. The temporary root changes the hashes on
        // every run, so a fixed number of later guesses may never outrank the first eight.
        let mut stars: Vec<_> = (0..9).map(|i| big.join(format!("star-{i}.md"))).collect();
        stars.sort_by_cached_key(|path| favorite_id("tower", &path.to_string_lossy()));
        let late_path = stars.pop().unwrap();
        let late_id = favorite_id("tower", &late_path.to_string_lossy());
        let mut ids = Vec::new();
        for f in &stars {
            std::fs::write(f, b"x").unwrap();
            if birth_time(f).is_none() || !supports_stable_file_identity(f) {
                return;
            }
            ids.push(seed_favorite(
                &paths,
                "tower",
                f,
                FavoriteKind::File,
                None,
                false,
            ));
        }
        assert!(ids.iter().all(|id| id < &late_id));
        refresh_blocking(&paths, "tower");
        for f in &stars {
            std::fs::remove_file(f).unwrap();
        }
        let slow = RefreshBudget {
            max_entries_per_favorite: usize::MAX / 4,
            max_time_per_favorite: Duration::from_millis(4),
            max_time_per_pass: Duration::from_millis(12),
        };
        for _ in 0..8 {
            let _ = refresh_blocking_with_budget(&paths, "tower", slow);
        }
        let sc = load_sidecar(&paths);
        let unmarked = ids
            .iter()
            .filter(|id| {
                sc.entries
                    .get(*id)
                    .and_then(|e| e.gone.as_deref())
                    .is_none()
            })
            .count();
        assert_eq!(
            unmarked, 0,
            "{unmarked} of 8 missing favourites were never reached after bounded passes"
        );
        // Even once all 8 are marked gone, subsequent time-capped passes advance `scan_cursor`
        // rather than re-running the same prefix forever (unconditional assertion).
        let tight = RefreshBudget {
            max_entries_per_favorite: usize::MAX / 4,
            max_time_per_favorite: Duration::from_millis(3),
            max_time_per_pass: Duration::from_millis(6),
        };
        let r1 = refresh_blocking_with_budget(&paths, "tower", tight);
        let c1 = load_sidecar(&paths).scan_cursor;
        let r2 = refresh_blocking_with_budget(&paths, "tower", tight);
        let c2 = load_sidecar(&paths).scan_cursor;
        assert!(
            r1.budget_hit && r2.budget_hit,
            "tight pass budget must trigger mid-pass budget_hit"
        );
        assert!(
            c1.is_some() && c2.is_some(),
            "scan_cursor must be persisted"
        );
        assert_ne!(
            c1, c2,
            "rotating scan_cursor must advance across already-marked entries"
        );

        // Unmarked-first ordering (kills N1a-no-unmarked-first): a newly deleted star must be
        // processed in the very next tight pass ahead of the 8 already-marked stars even when its
        // id sorts last and `scan_cursor` is cleared.
        std::fs::write(&late_path, b"late").unwrap();
        let seeded_late =
            seed_favorite(&paths, "tower", &late_path, FavoriteKind::File, None, false);
        assert_eq!(seeded_late, late_id);
        let fav_snap = load_favorites_snapshot(&paths).unwrap();
        record_entry_blocking(&paths, &late_id, &fav_snap.entries[&late_id], &late_path);
        std::fs::remove_file(&late_path).unwrap();
        let mut sc_reset = load_sidecar(&paths);
        sc_reset.scan_cursor = None;
        save_sidecar(&paths, &sc_reset).unwrap();

        let _ = refresh_blocking_with_budget(&paths, "tower", tight);
        assert_eq!(
            load_sidecar(&paths)
                .entries
                .get(&late_id)
                .and_then(|e| e.gone.as_deref()),
            Some("missing"),
            "unmarked missing favourite must run ahead of already-marked entries"
        );
    }

    #[test]
    fn a_pass_without_any_time_still_looks_up_one_missing_entry() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);
        let files: Vec<_> = (0..3).map(|i| home.join(format!("star-{i}.md"))).collect();
        for file in &files {
            std::fs::write(file, b"x").unwrap();
            if birth_time(file).is_none() || !supports_stable_file_identity(file) {
                return;
            }
            seed_favorite(&paths, "tower", file, FavoriteKind::File, None, false);
        }
        refresh_blocking(&paths, "tower");
        for file in &files {
            std::fs::remove_file(file).unwrap();
        }
        let none = RefreshBudget {
            max_time_per_pass: Duration::ZERO,
            ..RefreshBudget::default()
        };
        let marked = || {
            let sidecar = load_sidecar(&paths);
            sidecar
                .entries
                .values()
                .filter(|entry| entry.gone.is_some())
                .count()
        };
        for expected in 1..=3 {
            assert!(refresh_blocking_with_budget(&paths, "tower", none).budget_hit);
            assert_eq!(marked(), expected);
        }
        // And round and round once all of them are marked.
        let mut cursors = HashSet::new();
        for _ in 0..3 {
            refresh_blocking_with_budget(&paths, "tower", none);
            cursors.insert(load_sidecar(&paths).scan_cursor);
        }
        assert_eq!(cursors.len(), 3, "{cursors:?}");
    }

    #[test]
    fn marked_dirs_do_not_starve_marked_files() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        let big = home.join("big");
        let small = home.join("small");
        std::fs::create_dir_all(&big).unwrap();
        std::fs::create_dir_all(&small).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);
        let filler_count: usize = if cfg!(windows) {
            300
        } else if cfg!(target_os = "macos") {
            1_000
        } else {
            2_000
        };
        for i in 0..filler_count {
            std::fs::create_dir(big.join(format!("filler-dir-{i:04}"))).unwrap();
        }
        let mut dir_ids = Vec::new();
        for i in 0..8 {
            let d = big.join(format!("dstar-{i}"));
            std::fs::create_dir_all(&d).unwrap();
            if birth_time(&d).is_none() || !supports_stable_file_identity(&d) {
                return;
            }
            dir_ids.push(seed_favorite(
                &paths,
                "tower",
                &d,
                FavoriteKind::Dir,
                None,
                false,
            ));
        }
        let f = small.join("zstar.md");
        std::fs::write(&f, b"x").unwrap();
        let file_id = seed_favorite(&paths, "tower", &f, FavoriteKind::File, None, false);
        refresh_blocking(&paths, "tower");

        for i in 0..8 {
            std::fs::remove_dir(big.join(format!("dstar-{i}"))).unwrap();
        }
        let renamed = small.join("zstar-renamed.md");
        std::fs::rename(&f, &renamed).unwrap();

        // Seed all 8 folders and the file into the already-marked (`gone = "missing"`) tier
        // deterministically so the test exercises only marked-tier rotation (independent of
        // runner I/O speed during setup). Start the cursor at the first folder id so pass 1
        // begins in the marked folders.
        dir_ids.sort();
        let mut sc_marked = load_sidecar(&paths);
        for id in dir_ids.iter().chain(std::iter::once(&file_id)) {
            let entry = sc_marked
                .entries
                .get_mut(id)
                .expect("seeded favourite must have recorded identity");
            entry.gone = Some("missing".to_owned());
            entry.scan_skip = None;
        }
        sc_marked.scan_cursor = Some(dir_ids[0].clone());
        save_sidecar(&paths, &sc_marked).unwrap();

        let (per_fav_ms, per_pass_ms) = if cfg!(windows) {
            (20, 40)
        } else if cfg!(target_os = "macos") {
            (10, 20)
        } else {
            (3, 6)
        };
        let slow = RefreshBudget {
            max_entries_per_favorite: usize::MAX / 4,
            max_time_per_favorite: Duration::from_millis(per_fav_ms),
            max_time_per_pass: Duration::from_millis(per_pass_ms),
        };
        let mut seen_cursors = HashSet::new();
        // A busy machine can use up a turn of the file. Without a rotation it never gets one.
        for _ in 0..500 {
            let _ = refresh_blocking_with_budget(&paths, "tower", slow);
            let sc = load_sidecar(&paths);
            seen_cursors.insert(sc.scan_cursor.clone());
            let fav = load_favorites_snapshot(&paths).unwrap();
            if !fav.entries.contains_key(&file_id) {
                return;
            }
        }
        panic!(
            "marked file was starved behind marked folders after 500 passes; cursors {seen_cursors:?}"
        );
    }

    #[test]
    fn direct_bin_check_reports_bin_even_when_parent_scan_hits_budget() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        let big = home.join("big");
        let trash_files = home
            .join(".local")
            .join("share")
            .join("Trash")
            .join("files");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&big).unwrap();
        std::fs::create_dir_all(&trash_files).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);

        for i in 0..50 {
            std::fs::write(big.join(format!("filler-{i:03}.txt")), b"").unwrap();
        }
        let report = big.join("report.md");
        std::fs::write(&report, b"real report").unwrap();
        if birth_time(&report).is_none() || !supports_stable_file_identity(&report) {
            return;
        }
        let other = big.join("other.md");
        std::fs::write(&other, b"moved away").unwrap();

        let report_id = seed_favorite(&paths, "tower", &report, FavoriteKind::File, None, false);
        let other_id = seed_favorite(&paths, "tower", &other, FavoriteKind::File, None, false);
        refresh_blocking(&paths, "tower");

        // Trash `report.md` under its original name, and move `other.md` outside the scan scope
        // while placing an unrelated `other.md` into the trash (negative control).
        std::fs::rename(&report, trash_files.join("report.md")).unwrap();
        std::fs::rename(&other, outside.join("other-elsewhere.md")).unwrap();
        std::fs::write(trash_files.join("other.md"), b"unrelated").unwrap();

        // Tight entry budget guarantees the parent scan hits `budget_hit = true` before reaching
        // the directory-scan bin fallback, exercising the unconditional direct bin check.
        let tight = RefreshBudget {
            max_entries_per_favorite: 10,
            max_time_per_favorite: Duration::from_millis(100),
            max_time_per_pass: Duration::from_secs(2),
        };
        // Slow runners (Windows lookups take ~150 ms) may not reach every entry in one pass, so
        // run passes until both are settled. The unrelated trashed file must never count as the
        // favourite's in any pass.
        let mut sc = IdentitySidecar::default();
        let mut first_report_gone: Option<String> = None;
        for _ in 0..20 {
            let _ = refresh_blocking_with_budget(&paths, "tower", tight);
            sc = load_sidecar(&paths);
            let other_gone = sc.entries.get(&other_id).and_then(|e| e.gone.clone());
            assert_ne!(
                other_gone.as_deref(),
                Some("bin"),
                "unrelated same-name file in trash must never be reported as gone=\"bin\""
            );
            let report_gone = sc.entries.get(&report_id).and_then(|e| e.gone.clone());
            if first_report_gone.is_none() {
                first_report_gone.clone_from(&report_gone);
            }
            if report_gone.as_deref() == Some("bin") {
                break;
            }
        }
        // The first verdict must already be `bin`: without the direct check, the budget-hit
        // pass marks it missing first and only a later full scan finds the bin.
        assert_eq!(
            first_report_gone.as_deref(),
            Some("bin"),
            "direct bin check must report gone=\"bin\" even when parent scan hits budget"
        );
        // Whether a pass has reached the out-of-scope favourite yet varies by runner speed; what
        // matters is that the unrelated trashed file never counts as it (checked every pass).
        assert_ne!(
            sc.entries.get(&other_id).and_then(|e| e.gone.as_deref()),
            Some("bin"),
            "a favourite moved out of scope is never binned by a same-name stranger"
        );
    }

    #[tokio::test]
    async fn spawn_background_refresh_signals_watch_on_completion() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        let node = Node::new(paths.clone(), legion_core::Registry::new());

        let mut done_rx = spawn_background_refresh(&node, Door::Cli, None, None, true)
            .expect("fresh state dir must spawn background refresh");
        let first = tokio::time::timeout(Duration::from_secs(60), done_rx.wait_for(|&done| done))
            .await
            .expect("watch receiver must wake when background pass completes")
            .expect("background pass must send `true` rather than dropping sender silently");
        assert!(*first);
        drop(first);

        // Waiting again after completion must resolve immediately without missing a wakeup.
        let second =
            tokio::time::timeout(Duration::from_millis(50), done_rx.wait_for(|&done| done))
                .await
                .expect("wait_for on completed watch receiver must return immediately")
                .expect("completed watch value must remain readable");
        assert!(*second);
    }

    #[tokio::test]
    async fn spawn_background_refresh_respects_persisted_disk_debounce() {
        // A fresh process whose state directory says when the last pass ended.
        let started = |last_pass_unix_ms: i64| {
            let dir = make_disk_tempdir();
            let home = dir.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let paths = Paths::under(dir.path()).with_home(&home);
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
            let sidecar = IdentitySidecar {
                last_pass_unix_ms: Some(last_pass_unix_ms),
                ..Default::default()
            };
            save_sidecar(&paths, &sidecar).unwrap();
            (Node::new(paths, legion_core::Registry::new()), dir)
        };
        let spawned =
            |node: &Node, forced| spawn_background_refresh(node, Door::Cli, None, None, forced);

        // Just after a pass, neither the routine nor the forced one starts another. Only a forced
        // one that was asked in time tells, and a busy machine may need a few tries for that.
        let in_time = (0..200).any(|_| {
            let ended = now_unix_ms();
            let (node, _dir) = started(ended);
            let forced = spawned(&node, true);
            if now_unix_ms() - ended >= NEWLY_MISSING_DEBOUNCE.as_millis() as i64 {
                return false;
            }
            assert!(
                forced.is_none(),
                "post-merge pass within NEWLY_MISSING_DEBOUNCE must be debounced by persisted stamp"
            );
            true
        });
        assert!(in_time, "a pass was never asked for within 250 ms");
        let (node, _dir) = started(now_unix_ms());
        assert!(
            spawned(&node, false).is_none(),
            "startup pass must be debounced by persisted last_pass_unix_ms"
        );

        // Once older than NEWLY_MISSING_DEBOUNCE (250 ms) but younger than REFRESH_DEBOUNCE (60 s),
        // routine pass stays debounced while forced post-merge pass is allowed to spawn.
        let (node, _dir) = started(now_unix_ms() - 1_000);
        assert!(
            spawned(&node, false).is_none(),
            "routine pass within 60 s must stay debounced"
        );
        let mut done_rx = spawned(&node, true).expect("post-merge pass past 250 ms must spawn");
        let _ = tokio::time::timeout(Duration::from_secs(60), done_rx.wait_for(|&done| done)).await;
    }

    #[test]
    fn refresh_sidecar_merge_preserves_concurrent_record_entry() {
        let dir = make_disk_tempdir();
        let home = dir.path().join("home");
        let notes = home.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let paths = Paths::under(dir.path()).with_home(&home);

        // Seed one existing favourite that will go missing during the pass so the pass definitely
        // writes the sidecar on save.
        let gone_file = notes.join("vanished.txt");
        std::fs::write(&gone_file, b"bye").unwrap();
        let id_gone = seed_favorite(&paths, "tower", &gone_file, FavoriteKind::File, None, false);
        refresh_blocking(&paths, "tower");
        std::fs::remove_file(&gone_file).unwrap();

        // Prepare a second file that will be starred and recorded via `record_entry_blocking`
        // mid-pass (after `refresh_blocking` loaded `initial_sidecar`, before it saves).
        let added_file = notes.join("added-mid-pass.txt");
        std::fs::write(&added_file, b"fresh").unwrap();
        let paths_hook = paths.clone();
        let added_hook = added_file.clone();
        let id_added_cell: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
        let id_added_hook = Arc::clone(&id_added_cell);

        set_before_sidecar_save_hook(
            paths.state_dir().to_path_buf(),
            Box::new(move || {
                let id_new = seed_favorite(
                    &paths_hook,
                    "tower",
                    &added_hook,
                    FavoriteKind::File,
                    None,
                    false,
                );
                let snap = load_favorites_snapshot(&paths_hook).unwrap();
                record_entry_blocking(&paths_hook, &id_new, &snap.entries[&id_new], &added_hook);
                *id_added_hook.lock().unwrap() = Some(id_new);
            }),
        );

        refresh_blocking(&paths, "tower");

        let id_added = id_added_cell
            .lock()
            .unwrap()
            .clone()
            .expect("hook must have run during refresh_blocking");
        let sc = load_sidecar(&paths);
        assert_eq!(
            sc.entries.get(&id_gone).and_then(|e| e.gone.as_deref()),
            Some("missing")
        );
        assert!(
            sc.entries.contains_key(&id_added),
            "refresh merge-on-save must preserve concurrent record_entry_blocking writes"
        );
    }
}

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
use std::time::{Duration, Instant};

use legion_core::config::write_atomically;
use legion_core::{Door, Node, Paths};
use legion_os::file_id::{
    birth_time, birth_time_nofollow, path_identity, path_identity_nofollow, resolve_by_id,
};
use legion_os::fs_kind::{is_mount_point_connected, mount_point_of, supports_stable_file_identity};
use legion_os::lock::{FileLock, LockMode};
use serde::{Deserialize, Serialize};

use crate::fav::{
    FavoriteKind, FavoriteRecord, FavoritesFile, PathChange, TargetOs, apply_path_change_blocking,
    expand_tilde_for_host, load_favorites_snapshot, push_favorites_to_fleet, validate_path_for_os,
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
const NEWLY_MISSING_DEBOUNCE: Duration = Duration::from_secs(1);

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
            entries: BTreeMap::new(),
        }
    }
}

/// Stored identity and last observed missing state for one local favourite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredIdentity {
    /// Stored favourite path when this record was last observed.
    pub path: String,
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
    let meta = std::fs::metadata(local_path).ok()?;
    let matches_kind = match kind {
        FavoriteKind::Dir => meta.is_dir(),
        FavoriteKind::File => !meta.is_dir(),
    };
    if !matches_kind {
        return None;
    }
    let mount_point = mount_point_of(local_path);
    let stable = supports_stable_file_identity(local_path);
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

    Some(StoredIdentity {
        path: stored_path.to_owned(),
        kind,
        volume_hint,
        index,
        birth_time: bt,
        parent_index,
        parent_birth_time,
        mount_point,
        gone: None,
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
    if rewritten.is_empty() {
        return;
    }
    let Some(_lock) = acquire_sidecar_lock(paths) else {
        return;
    };
    let mut sidecar = load_sidecar(paths);
    let mut changed = false;
    for (old_id, new_id) in rewritten {
        let prev = if old_id != new_id {
            sidecar.entries.remove(old_id)
        } else {
            sidecar.entries.get(old_id).cloned()
        };
        if prev.is_some() && old_id != new_id {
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
/// `~/.Trash`, `~/.local/share/Trash`, a `.Trash-<uid>` folder at a mount root, or `$Recycle.Bin`.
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
    BudgetExceeded,
}

struct SearchState {
    entries_examined: usize,
    max_entries: usize,
    item_deadline: Instant,
    pass_deadline: Instant,
    visited_dirs: HashSet<PathBuf>,
}

impl SearchState {
    fn new(budget: RefreshBudget, pass_deadline: Instant) -> Self {
        Self {
            entries_examined: 0,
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
    let mut state = SearchState::new(budget, pass_deadline);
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
                let mut p_state = SearchState::new(budget, pass_deadline);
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

    // 3. Check standard OS bin folders within the remaining budget so trashed files on Linux are
    //    reported as `gone: "bin"` rather than plain `"missing"`.
    if !budget_hit {
        for bin_dir in candidate_bin_dirs(home, stored.mount_point.as_deref()) {
            if !bin_dir.is_dir() {
                continue;
            }
            match scan_dir_for_identity(
                &bin_dir,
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
        Resolution::BudgetExceeded
    } else {
        Resolution::NotFound
    }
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
    let mut sidecar = load_sidecar(paths);
    let mut sidecar_dirty = false;
    let mut report = RefreshReport::default();
    let pass_deadline = Instant::now() + budget.max_time_per_pass;
    let home = paths.home();

    // Collect local entries deterministically; process directories before files so a renamed
    // directory favourite moves its nested favourites in one rewrite.
    let mut local_entries: Vec<(String, FavoriteRecord)> = favorites
        .entries
        .iter()
        .filter(|(_, rec)| rec.machine == node_name)
        .map(|(id, rec)| (id.clone(), rec.clone()))
        .collect();
    local_entries.sort_by(|(id_a, a), (id_b, b)| {
        let dir_a = a.kind != FavoriteKind::Dir;
        let dir_b = b.kind != FavoriteKind::Dir;
        dir_a.cmp(&dir_b).then_with(|| id_a.cmp(id_b))
    });

    // Track ids already rewritten earlier in this pass (for example a file inside a renamed dir).
    let mut rewritten_old_ids: HashSet<String> = HashSet::new();
    let mut current_live_ids: HashSet<String> = favorites
        .entries
        .iter()
        .filter(|(_, rec)| rec.machine == node_name)
        .map(|(id, _)| id.clone())
        .collect();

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
                    // D7: path wins; refresh stored identity and clear any previous gone state.
                    if let Some(captured) = capture_identity(&rec.path, rec.kind, &local_path)
                        && sidecar.entries.get(&id) != Some(&captured)
                    {
                        sidecar.entries.insert(id.clone(), captured);
                        sidecar_dirty = true;
                        report.refreshed += 1;
                    }
                    continue;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                // D5: access denied is not "moved" or "missing".
                if let Some(entry) = sidecar.entries.get_mut(&id)
                    && entry.gone.take().is_some()
                {
                    sidecar_dirty = true;
                }
                continue;
            }
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                continue;
            }
            Err(_) => {}
        }

        // Path is absent (or replaced by the wrong kind).
        if Instant::now() >= pass_deadline {
            report.budget_hit = true;
            break;
        }

        let existing_stored = sidecar.entries.get(&id).cloned();

        // Check whether the recorded mount point / drive root is disconnected.
        if let Some(ref stored) = existing_stored
            && let Some(ref mp) = stored.mount_point
            && !is_mount_point_connected(mp)
        {
            if stored.gone.as_deref() != Some("volume") {
                let mut updated = stored.clone();
                updated.gone = Some("volume".to_owned());
                sidecar.entries.insert(id.clone(), updated);
                sidecar_dirty = true;
                report.marked_gone += 1;
            }
            continue;
        }

        if let Some(stored) = existing_stored
            && stored.has_followable_identity()
        {
            match resolve_missing_favorite(&local_path, &stored, home, budget, pass_deadline) {
                Resolution::Found(new_path) => {
                    let new_str = new_path.to_string_lossy().into_owned();
                    let in_own_dirs = (new_path.starts_with(paths.config_dir())
                        && !local_path.starts_with(paths.config_dir()))
                        || (new_path.starts_with(paths.state_dir())
                            && !local_path.starts_with(paths.state_dir()));
                    let valid = !in_own_dirs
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
                                        current_live_ids.remove(old_id);
                                        sidecar.entries.remove(old_id);
                                    }
                                    current_live_ids.insert(new_id.clone());
                                }
                                if let Ok(latest) = load_favorites_snapshot(paths) {
                                    for (_, new_id) in &change_report.rewritten_ids {
                                        if let Some(new_rec) = latest.entries.get(new_id) {
                                            let lp = expand_tilde_for_host(&new_rec.path, home);
                                            if let Some(cap) =
                                                capture_identity(&new_rec.path, new_rec.kind, &lp)
                                            {
                                                sidecar.entries.insert(new_id.clone(), cap);
                                            }
                                        }
                                    }
                                }
                                sidecar_dirty = true;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    // Could not follow (e.g. invalid path or write error): mark missing.
                    if stored.gone.as_deref() != Some("missing") {
                        let mut updated = stored;
                        updated.gone = Some("missing".to_owned());
                        sidecar.entries.insert(id.clone(), updated);
                        sidecar_dirty = true;
                        report.marked_gone += 1;
                    }
                }
                Resolution::InBin => {
                    if stored.gone.as_deref() != Some("bin") {
                        let mut updated = stored;
                        updated.gone = Some("bin".to_owned());
                        sidecar.entries.insert(id.clone(), updated);
                        sidecar_dirty = true;
                        report.marked_gone += 1;
                    }
                }
                Resolution::NotFound => {
                    if stored.gone.as_deref() != Some("missing") {
                        let mut updated = stored;
                        updated.gone = Some("missing".to_owned());
                        sidecar.entries.insert(id.clone(), updated);
                        sidecar_dirty = true;
                        report.marked_gone += 1;
                    }
                }
                Resolution::BudgetExceeded => {
                    report.budget_hit = true;
                }
            }
        } else {
            // No followable identity recorded: mark missing in sidecar.
            let needs_update =
                sidecar.entries.get(&id).and_then(|s| s.gone.as_deref()) != Some("missing");
            if needs_update {
                let entry = sidecar.entries.entry(id.clone()).or_insert(StoredIdentity {
                    path: rec.path.clone(),
                    kind: rec.kind,
                    volume_hint: None,
                    index: None,
                    birth_time: None,
                    parent_index: None,
                    parent_birth_time: None,
                    mount_point: None,
                    gone: None,
                });
                entry.gone = Some("missing".to_owned());
                sidecar_dirty = true;
                report.marked_gone += 1;
            }
        }
    }

    // Prune sidecar entries whose favourite is no longer live on this node.
    let before_len = sidecar.entries.len();
    sidecar
        .entries
        .retain(|id, _| current_live_ids.contains(id));
    let pruned = before_len - sidecar.entries.len();
    if pruned > 0 {
        report.pruned = pruned;
        sidecar_dirty = true;
    }

    if sidecar_dirty && let Some(_lock) = acquire_sidecar_lock(paths) {
        let _ = save_sidecar(paths, &sidecar);
    }

    report
}

struct PassScheduler {
    in_flight: bool,
    completed_passes: u64,
    last_completed: Option<Instant>,
    done_notify: Arc<tokio::sync::Notify>,
}

impl PassScheduler {
    fn new() -> Self {
        Self {
            in_flight: false,
            completed_passes: 0,
            last_completed: None,
            done_notify: Arc::new(tokio::sync::Notify::new()),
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

/// Spawns a debounced background refresh pass for `node`, pushing `favorites.toml` to reachable
/// peers if any favourite was followed to a new path.
pub fn spawn_background_refresh(
    node: &Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<jiff::Timestamp>,
    force_if_stale: bool,
) -> Option<Arc<tokio::sync::Notify>> {
    let sched = scheduler_for(node.paths().state_dir());
    let debounce = if force_if_stale {
        NEWLY_MISSING_DEBOUNCE
    } else {
        REFRESH_DEBOUNCE
    };
    let notify = {
        let mut guard = sched.lock().unwrap_or_else(|p| p.into_inner());
        if guard.in_flight {
            return Some(Arc::clone(&guard.done_notify));
        }
        if let Some(last) = guard.last_completed
            && last.elapsed() < debounce
        {
            return None;
        }
        guard.in_flight = true;
        guard.done_notify = Arc::new(tokio::sync::Notify::new());
        Arc::clone(&guard.done_notify)
    };

    let node_cloned = node.clone();
    let sched_cloned = Arc::clone(&sched);
    let notify_cloned = Arc::clone(&notify);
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
        notify_cloned.notify_waiters();

        if report.followed > 0 {
            let _ = push_favorites_to_fleet(&node_cloned, door, device, credential_expires).await;
        }
    });

    Some(notify)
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
/// [`FIRST_PASS_LIST_WAIT`] (300 ms) ONLY for the very first pass after process start; later
/// calls answer immediately from the sidecar's last result.
pub async fn maybe_refresh_for_list(
    node: &Node,
    door: Door,
    device: Option<String>,
    credential_expires: Option<jiff::Timestamp>,
    has_newly_missing_local: bool,
) -> bool {
    let sched = scheduler_for(node.paths().state_dir());
    let is_first_pass = {
        let guard = sched.lock().unwrap_or_else(|p| p.into_inner());
        guard.completed_passes == 0
    };
    let Some(notify) = spawn_background_refresh(
        node,
        door,
        device,
        credential_expires,
        has_newly_missing_local,
    ) else {
        return false;
    };
    if is_first_pass {
        let _ = tokio::time::timeout(FIRST_PASS_LIST_WAIT, notify.notified()).await;
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fav::{favorite_id, write_favorites_for_test};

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
        let r_rename = refresh_blocking(&paths, "tower");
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
        let r_sib = refresh_blocking(&paths, "tower");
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
        let r_parent = refresh_blocking(&paths, "tower");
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

        // 3. Budget cut-off leaves work for the next pass without falsely marking missing.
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
            max_entries_per_favorite: 1,
            max_time_per_favorite: Duration::from_secs(1),
            max_time_per_pass: Duration::from_secs(1),
        };
        let r_tight = refresh_blocking_with_budget(&paths, "tower", tight);
        if r_tight.followed == 0 {
            assert!(r_tight.budget_hit);
            // Must not have marked missing while budget cut it short.
            assert!(
                load_sidecar(&paths)
                    .entries
                    .get(&id_budget)
                    .and_then(|e| e.gone.as_deref())
                    .is_none()
            );
            // Next pass with full budget follows it cleanly.
            let r_full = refresh_blocking(&paths, "tower");
            assert_eq!(r_full.followed, 1);
        }

        // 4. Sidecar pruning drops entries no longer present in favorites.toml.
        let mut sc_orphan = load_sidecar(&paths);
        sc_orphan.entries.insert(
            "fav-0000000000000000".to_owned(),
            StoredIdentity {
                path: "/home/me/stale.md".to_owned(),
                kind: FavoriteKind::File,
                volume_hint: None,
                index: None,
                birth_time: None,
                parent_index: None,
                parent_birth_time: None,
                mount_point: None,
                gone: Some("missing".to_owned()),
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
}

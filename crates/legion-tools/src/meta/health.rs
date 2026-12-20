//! Local health checks for `meta.doctor`: storage (`disk`), local signed update sets (`update`),
//! kernel clock sync (`clock`), Linux browser-access service (`serve`), and sealed-session
//! capability (`seal`).
//!
//! Every check is purely local (no network, no remote machines) and is built around a pure
//! evaluation function over fixture data so every branch is tested deterministically on every OS.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::time::Duration;

use legion_core::Ctx;
#[cfg(target_os = "linux")]
use legion_core::Door;
#[cfg(target_os = "linux")]
use legion_os::run::{RunOptions, run};
#[cfg(target_os = "linux")]
use legion_os::shell::CommandSpec;
use legion_update::{
    Arch, CHECKSUMS_FILENAME, Channel, MANIFEST_FILENAME, MAX_MANIFEST_BYTES, MAX_SIG_BYTES,
    MAX_SUMS_BYTES, Os, Program, SIGNATURE_FILENAME, TrustAnchors, UpdateManifest,
    check_sequence_plausibility, compiled_sequence, verify_set_metadata,
};
use serde::Serialize;
use serde_json::json;

use crate::package::{PackageManager, detect_package_manager};
use crate::sys::disks::{self, Disk};

use super::{Check, CheckFix, CheckGroup, FixKind};

/// Service unit inspected by the `serve` health check on Linux.
pub const SERVE_UNIT: &str = "legion-serve.service";

/// Wall-clock limit for `systemctl --user show legion-serve.service`.
#[cfg(target_os = "linux")]
const SERVE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Storage "low" absolute threshold (2 GiB), paired with the 20% guard.
const LOW_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Storage "full" absolute threshold (200 MiB).
const FULL_FREE_BYTES: u64 = 200 * 1024 * 1024;

/// Boot/firmware mounts ignored unless one holds Legion's state directory.
const IGNORED_BOOT_MOUNTS: &[&str] = &["/efi", "/boot", "/boot/efi", "/boot/firmware"];

/// Storage health level for one disk in `meta.doctor`'s `disk` check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskLevel {
    /// Plenty of free space.
    Ok,
    /// Almost full (under 5% free, or under 2 GiB and under 20% free).
    Low,
    /// Critically full (under 1% free or under 200 MiB free).
    Full,
}

/// One disk entry in `meta.doctor`'s `disk` check `data.disks`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DoctorDisk {
    /// Mount point.
    pub mount: String,
    /// Total capacity in bytes.
    pub total: u64,
    /// Free bytes available to non-root processes.
    pub available: u64,
    /// Computed storage health level.
    pub level: DiskLevel,
    /// Whether this mount holds Legion's state directory.
    pub holds_state: bool,
}

/// Newest local signed update set metadata returned in `meta.doctor`'s `update` check `data.newest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DoctorNewestUpdate {
    /// Semantic version string.
    pub version: String,
    /// Build revision string.
    pub build: String,
    /// Monotonic build sequence.
    pub sequence: u64,
    /// Update channel (`stable` or `preview`).
    pub channel: Channel,
    /// RFC 3339 UTC publication timestamp.
    pub published_at: String,
}

/// Parsed subset of `systemctl --user show legion-serve.service`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServeUnitStatus {
    /// Unit name (`legion-serve.service`).
    pub unit: String,
    /// Whether the unit file is enabled (`enabled`, `enabled-runtime`, or `alias`).
    pub enabled: bool,
    /// Whether the unit is currently active (`ActiveState=active`).
    pub active: bool,
    /// Raw systemd `ActiveState` (for example `active`, `inactive`, `failed`).
    pub state: String,
}

/// Runs the local health checks (`disk`, `update`, `clock`, `serve`, `seal`) and appends them.
///
/// `cached_linger` avoids running `loginctl` twice when full `meta.doctor` runs both `linger` and
/// `serve`.
pub(super) async fn append_health_checks(
    ctx: &Ctx,
    cached_linger: Option<(Option<bool>, Option<String>)>,
    checks: &mut Vec<Check>,
) {
    let state_dir = ctx.paths().state_dir().to_path_buf();
    let exe_path = legion_core::current_exe().ok();
    let package_manager = exe_path.as_deref().and_then(detect_package_manager);
    let allow_update = caller_allows_tool(ctx, "meta.update");
    let allow_start_serve = caller_allows_tool(ctx, "svc.start");

    let state_dir_for_blocking = state_dir.clone();
    let pm_for_blocking = package_manager.clone();
    let blocking_fut = tokio::task::spawn_blocking(move || {
        let updates_root = state_dir_for_blocking.join("updates");
        let update = check_update_store(
            &updates_root,
            compiled_sequence(),
            Os::current(),
            Arch::current(),
            &TrustAnchors::compiled_in(),
            pm_for_blocking.as_ref(),
            allow_update,
        );

        let clock = check_clock(legion_os::clock::is_synchronized());
        (update, clock)
    });

    let (disk_probe, blocking_res) = tokio::join!(
        disks::probe_disks_bounded(disks::DISK_PROBE_TIMEOUT),
        blocking_fut,
    );
    let disk_status = if disk_probe.timed_out {
        DiskCheckStatus::TimedOut
    } else if disk_probe.busy {
        DiskCheckStatus::Busy
    } else {
        DiskCheckStatus::Ok
    };
    let disk_check = check_disks_with_status(&disk_probe.disks, &state_dir, disk_status);
    let (update_check, clock_check) = blocking_res.unwrap_or_else(|_| {
        (
            check_update_store(
                &state_dir.join("updates"),
                compiled_sequence(),
                Os::current(),
                Arch::current(),
                &TrustAnchors::compiled_in(),
                package_manager.as_ref(),
                allow_update,
            ),
            check_clock(None),
        )
    });

    checks.push(disk_check);
    checks.push(update_check);
    checks.push(clock_check);

    #[cfg(target_os = "linux")]
    {
        if let Some(status) = query_linux_serve_unit(ctx).await {
            let via_http = ctx.door() == Door::Http;
            let (linger_enabled, username) = if status.enabled && (status.active || via_http) {
                match cached_linger {
                    Some(pair) => pair,
                    None => {
                        super::doctor::query_linux_lingering_bounded(ctx, SERVE_PROBE_TIMEOUT).await
                    }
                }
            } else {
                (None, None)
            };
            checks.push(check_serve_unit(
                &status,
                via_http,
                linger_enabled,
                username.as_deref(),
                allow_start_serve,
            ));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cached_linger, allow_start_serve);
    }

    checks.push(check_seal(true));
}

fn caller_allows_tool(ctx: &Ctx, tool_name: &str) -> bool {
    ctx.node()
        .registry()
        .get(tool_name)
        .is_some_and(|tool| ctx.grant().allows(tool.spec()))
}

// ── disk ─────────────────────────────────────────────────────────────────────────────────────

/// Classifies one disk's free space as `ok`, `low`, or `full`.
///
/// - `full`: free space under 1% of the disk, or under 200 MiB.
/// - `low`: free space under 5% of the disk, or under 2 GiB while also under 20% of the disk.
/// - `ok`: everything else.
pub fn classify_disk_level(total: u64, available: u64) -> DiskLevel {
    if total == 0 {
        return DiskLevel::Ok;
    }
    let avail = u128::from(available);
    let cap = u128::from(total);
    if available < FULL_FREE_BYTES || avail * 100 < cap {
        return DiskLevel::Full;
    }
    if avail * 100 < cap * 5 || (available < LOW_FREE_BYTES && avail * 100 < cap * 20) {
        return DiskLevel::Low;
    }
    DiskLevel::Ok
}

/// Returns `true` for inherently read-only disc/image file systems (ISO, UDF, CDFS).
fn is_readonly_media_fs(fs: &str) -> bool {
    matches!(
        fs.trim().to_ascii_lowercase().as_str(),
        "iso9660" | "udf" | "cdfs"
    )
}

/// Outcome of the underlying mount enumeration passed into [`check_disks_with_status`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskCheckStatus {
    /// Mount enumeration completed within its time limit.
    Ok,
    /// Another mount enumeration was already in flight on the single-flight slot.
    Busy,
    /// Full mount enumeration exceeded its time limit (for example a hung FUSE/network mount).
    TimedOut,
}

/// Evaluates the `disk` health check from a list of summarised disks and Legion's state directory.
pub fn check_disks(disks: &[Disk], state_dir: &Path) -> Check {
    check_disks_with_status(disks, state_dir, DiskCheckStatus::Ok)
}

/// Evaluates the `disk` health check with explicit probe status (`Ok`, `Busy`, or `TimedOut`).
///
/// Never claims storage is fine when no disks were read or when full enumeration was busy or timed
/// out.
pub fn check_disks_with_status(disks: &[Disk], state_dir: &Path, status: DiskCheckStatus) -> Check {
    let state = resolve_existing_prefix(state_dir);
    disk_check_for(disks, &state.to_string_lossy(), status)
}

/// The `disk` check against a state directory already resolved to the spelling mounts use.
fn disk_check_for(disks: &[Disk], state: &str, status: DiskCheckStatus) -> Check {
    let state_idx = state_disk_index(disks, state);
    let mut entries = Vec::new();
    for (idx, disk) in disks.iter().enumerate() {
        let holds_state = state_idx == Some(idx);
        if !holds_state
            && (IGNORED_BOOT_MOUNTS.contains(&disk.mount.as_str())
                || disk.read_only
                || is_readonly_media_fs(&disk.fs))
        {
            continue;
        }
        entries.push(DoctorDisk {
            mount: disk.mount.clone(),
            total: disk.total,
            available: disk.available,
            level: classify_disk_level(disk.total, disk.available),
            holds_state,
        });
    }

    let make_data = |entries: &[DoctorDisk]| match status {
        DiskCheckStatus::TimedOut => json!({ "timed_out": true, "disks": entries }),
        DiskCheckStatus::Busy => json!({ "busy": true, "disks": entries }),
        DiskCheckStatus::Ok => json!({ "disks": entries }),
    };

    let full_state = entries
        .iter()
        .find(|d| d.level == DiskLevel::Full && d.holds_state);
    if let Some(d) = full_state {
        return Check {
            id: "disk".to_owned(),
            group: CheckGroup::Health,
            name: "storage".to_owned(),
            ok: false,
            warning: false,
            detail: format!(
                "{} is full ({} free of {}) and holds Legion's state directory.",
                d.mount,
                format_bytes_human(d.available),
                format_bytes_human(d.total)
            ),
            hint: Some(format!(
                "Free up space on {}, or move data to another disk.",
                d.mount
            )),
            data: Some(make_data(&entries)),
            fix: None,
        };
    }

    let worst_warn = entries
        .iter()
        .filter(|d| matches!(d.level, DiskLevel::Full | DiskLevel::Low))
        .min_by(|a, b| {
            let rank = |lvl: DiskLevel| match lvl {
                DiskLevel::Full => 0u8,
                DiskLevel::Low => 1u8,
                DiskLevel::Ok => 2u8,
            };
            rank(a.level).cmp(&rank(b.level)).then_with(|| {
                let lhs = u128::from(a.available) * u128::from(b.total.max(1));
                let rhs = u128::from(b.available) * u128::from(a.total.max(1));
                lhs.cmp(&rhs)
            })
        });

    if let Some(d) = worst_warn {
        let mut detail = if d.level == DiskLevel::Full {
            format!(
                "{} is full ({} free of {}).",
                d.mount,
                format_bytes_human(d.available),
                format_bytes_human(d.total)
            )
        } else {
            format!(
                "{} has {} free of {}.",
                d.mount,
                format_bytes_human(d.available),
                format_bytes_human(d.total)
            )
        };
        match status {
            DiskCheckStatus::TimedOut => {
                detail.push_str(" Some mounts did not answer in time and were skipped.");
            }
            DiskCheckStatus::Busy => {
                detail.push_str(" Another disk check was already in progress.");
            }
            DiskCheckStatus::Ok => {}
        }
        return Check {
            id: "disk".to_owned(),
            group: CheckGroup::Health,
            name: "storage".to_owned(),
            ok: true,
            warning: true,
            detail,
            hint: Some(format!(
                "Free up space on {}, or move data to another disk.",
                d.mount
            )),
            data: Some(make_data(&entries)),
            fix: None,
        };
    }

    if status == DiskCheckStatus::TimedOut {
        return Check {
            id: "disk".to_owned(),
            group: CheckGroup::Health,
            name: "storage".to_owned(),
            ok: true,
            warning: true,
            detail: "Listing all mounted disks timed out (a FUSE or network mount did not answer in time).".to_owned(),
            hint: Some(
                "Check for hung network or FUSE mounts such as sshfs or rclone.".to_owned(),
            ),
            data: Some(make_data(&entries)),
            fix: None,
        };
    }

    if status == DiskCheckStatus::Busy {
        return Check {
            id: "disk".to_owned(),
            group: CheckGroup::Health,
            name: "storage".to_owned(),
            ok: true,
            warning: true,
            detail: "Another storage check is already in progress; full disk listing was skipped."
                .to_owned(),
            hint: Some("Wait a moment and run the check again.".to_owned()),
            data: Some(make_data(&entries)),
            fix: None,
        };
    }

    let Some(primary) = entries.iter().find(|d| d.holds_state).or(entries.first()) else {
        return Check {
            id: "disk".to_owned(),
            group: CheckGroup::Health,
            name: "storage".to_owned(),
            ok: true,
            warning: true,
            detail: "No mounted disks could be read.".to_owned(),
            hint: Some("Run the check again or inspect mounted storage directly.".to_owned()),
            data: Some(make_data(&entries)),
            fix: None,
        };
    };

    Check {
        id: "disk".to_owned(),
        group: CheckGroup::Health,
        name: "storage".to_owned(),
        ok: true,
        warning: false,
        detail: format!(
            "{} has {} free of {}.",
            primary.mount,
            format_bytes_human(primary.available),
            format_bytes_human(primary.total)
        ),
        hint: None,
        data: Some(make_data(&entries)),
        fix: None,
    }
}

fn state_disk_index(disks: &[Disk], state_str: &str) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;

    for (idx, disk) in disks.iter().enumerate() {
        if mount_contains_path(&disk.mount, state_str) {
            let len = disk.mount.len();
            if best.is_none_or(|(best_len, _)| len > best_len) {
                best = Some((len, idx));
            }
        }
    }
    best.map(|(_, idx)| idx)
}

fn resolve_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = dunce::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = dunce::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
        current = parent;
    }
    path.to_path_buf()
}

fn mount_contains_path(mount: &str, path: &str) -> bool {
    if mount.is_empty() {
        return false;
    }
    if mount.contains('\\') || path.contains('\\') {
        let m = mount.replace('/', "\\").to_ascii_lowercase();
        let p = path.replace('/', "\\").to_ascii_lowercase();
        let m_trim = m.trim_end_matches('\\');
        if m_trim.is_empty() {
            return p.starts_with('\\');
        }
        if p == m_trim {
            return true;
        }
        return p.starts_with(m_trim) && p.as_bytes().get(m_trim.len()) == Some(&b'\\');
    }
    if mount == "/" {
        return path.starts_with('/');
    }
    let m_trim = mount.trim_end_matches('/');
    if path == m_trim {
        return true;
    }
    path.starts_with(m_trim) && path.as_bytes().get(m_trim.len()) == Some(&b'/')
}

fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    const TB: f64 = 1_000_000_000_000.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.1} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.0} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

// ── update ───────────────────────────────────────────────────────────────────────────────────

/// Evaluates the local `update` health check against `<state_dir>/updates`.
///
/// Purely local: reads only verified signed sets already held on disk, never touches the network.
pub fn check_update_store(
    updates_root: &Path,
    running_sequence: u64,
    target_os: Option<Os>,
    target_arch: Option<Arch>,
    anchors: &TrustAnchors,
    package_manager: Option<&PackageManager>,
    allow_update: bool,
) -> Check {
    let command = package_manager.and_then(PackageManager::upgrade_command);

    if running_sequence == 0 {
        let mut data = serde_json::Map::new();
        data.insert("development".to_owned(), json!(true));
        if let Some(cmd) = command {
            data.insert("command".to_owned(), json!(cmd));
        }
        return Check {
            id: "update".to_owned(),
            group: CheckGroup::Health,
            name: "legion version".to_owned(),
            ok: true,
            warning: false,
            detail: "Development build (sequence 0); update comparison is off.".to_owned(),
            hint: None,
            data: Some(serde_json::Value::Object(data)),
            fix: None,
        };
    }

    let newest = match (target_os, target_arch) {
        (Some(os), Some(arch)) => {
            find_newest_verified_node_update(updates_root, running_sequence, os, arch, anchors)
        }
        _ => None,
    };

    let mut data = serde_json::Map::new();
    if let Some(ref cmd) = command {
        data.insert("command".to_owned(), json!(cmd));
    }

    if let Some(newest) = newest {
        let detail = format!(
            "A newer Legion build is available ({} sequence {}, published {}).",
            newest.version, newest.sequence, newest.published_at
        );
        data.insert("newest".to_owned(), json!(newest));
        let (fix, hint) = match package_manager {
            Some(pm) => (None, Some(pm.upgrade_hint())),
            None => (
                Some(CheckFix {
                    kind: FixKind::Update,
                    allowed: allow_update,
                }),
                Some(format!(
                    "This machine holds a newer signed build ({} sequence {}). `legion meta.update` installs the newest stable release, which may not be this build.",
                    newest.version, newest.sequence
                )),
            ),
        };
        return Check {
            id: "update".to_owned(),
            group: CheckGroup::Health,
            name: "legion version".to_owned(),
            ok: true,
            warning: true,
            detail,
            hint,
            data: Some(serde_json::Value::Object(data)),
            fix,
        };
    }

    Check {
        id: "update".to_owned(),
        group: CheckGroup::Health,
        name: "legion version".to_owned(),
        ok: true,
        warning: false,
        detail: "This is the newest build this machine knows of.".to_owned(),
        hint: None,
        data: Some(serde_json::Value::Object(data)),
        fix: None,
    }
}

fn find_newest_verified_node_update(
    updates_root: &Path,
    running_sequence: u64,
    target_os: Os,
    target_arch: Arch,
    anchors: &TrustAnchors,
) -> Option<DoctorNewestUpdate> {
    let mut best: Option<DoctorNewestUpdate> = None;

    for channel in Channel::ALL {
        let ch_dir = updates_root.join(channel.as_str());
        let Ok(entries) = fs::read_dir(&ch_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(seq_str) = file_name.to_str() else {
                continue;
            };
            let Ok(dir_seq) = seq_str.parse::<u64>() else {
                continue;
            };
            if dir_seq <= running_sequence {
                continue;
            }
            let dir = entry.path();
            let Ok(meta) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            let Some(cand) = verify_candidate_set(
                &dir,
                channel,
                dir_seq,
                running_sequence,
                target_os,
                target_arch,
                anchors,
            ) else {
                continue;
            };
            let replace = match &best {
                None => true,
                Some(prev) => {
                    cand.sequence > prev.sequence
                        || (cand.sequence == prev.sequence && cand.channel < prev.channel)
                }
            };
            if replace {
                best = Some(cand);
            }
        }
    }

    best
}

fn verify_candidate_set(
    dir: &Path,
    expected_channel: Channel,
    expected_sequence: u64,
    running_sequence: u64,
    target_os: Os,
    target_arch: Arch,
    anchors: &TrustAnchors,
) -> Option<DoctorNewestUpdate> {
    let manifest_bytes = read_regular_bounded(&dir.join(MANIFEST_FILENAME), MAX_MANIFEST_BYTES)?;
    let manifest = UpdateManifest::parse(&manifest_bytes).ok()?;
    if manifest.channel != expected_channel || manifest.sequence != expected_sequence {
        return None;
    }
    if manifest.sequence <= running_sequence {
        return None;
    }
    check_sequence_plausibility(manifest.sequence, running_sequence).ok()?;

    let has_node_artifact = manifest.artifacts.iter().any(|art| {
        art.program == Program::Node
            && art.os == target_os
            && (art.arch == target_arch || art.arch == Arch::Universal)
    });
    if !has_node_artifact {
        return None;
    }

    let sums_bytes = read_regular_bounded(&dir.join(CHECKSUMS_FILENAME), MAX_SUMS_BYTES)?;
    let sig_bytes = read_regular_bounded(&dir.join(SIGNATURE_FILENAME), MAX_SIG_BYTES)?;
    let sig_text = std::str::from_utf8(&sig_bytes).ok()?;
    verify_set_metadata(&sums_bytes, sig_text, &manifest_bytes, anchors).ok()?;

    Some(DoctorNewestUpdate {
        version: manifest.version,
        build: manifest.build,
        sequence: manifest.sequence,
        channel: manifest.channel,
        published_at: manifest.published_at,
    })
}

fn read_regular_bounded(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > limit as u64 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > limit {
        return None;
    }
    Some(buf)
}

// ── clock ────────────────────────────────────────────────────────────────────────────────────

/// Evaluates the `clock` health check from the OS synchronisation flag (`None` on macOS/Windows).
pub fn check_clock(synced: Option<bool>) -> Check {
    match synced {
        Some(true) => Check {
            id: "clock".to_owned(),
            group: CheckGroup::Health,
            name: "clock".to_owned(),
            ok: true,
            warning: false,
            detail: "The clock is kept by a time service.".to_owned(),
            hint: None,
            data: Some(json!({ "synced": true })),
            fix: None,
        },
        Some(false) => Check {
            id: "clock".to_owned(),
            group: CheckGroup::Health,
            name: "clock".to_owned(),
            ok: true,
            warning: true,
            detail: "The system clock is not synchronised by a time service.".to_owned(),
            hint: Some(
                "Enable automatic time synchronisation (for example `sudo timedatectl set-ntp true`)."
                    .to_owned(),
            ),
            data: Some(json!({ "synced": false })),
            fix: None,
        },
        None => Check {
            id: "clock".to_owned(),
            group: CheckGroup::Health,
            name: "clock".to_owned(),
            ok: true,
            warning: false,
            detail: "Clock synchronisation status is not reported on this platform.".to_owned(),
            hint: None,
            data: Some(json!({})),
            fix: None,
        },
    }
}

// ── serve ────────────────────────────────────────────────────────────────────────────────────

/// Parses `systemctl --user show legion-serve.service -p LoadState,UnitFileState,ActiveState,SubState`.
///
/// Returns `None` when the unit does not exist (`LoadState=not-found`) or output is empty.
pub fn parse_serve_show(stdout: &str) -> Option<ServeUnitStatus> {
    let mut props: BTreeMap<&str, &str> = BTreeMap::new();
    for raw in stdout.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if let Some((k, v)) = line.split_once('=') {
            props.insert(k, v);
        }
    }
    let load_state = props.get("LoadState").copied()?;
    if load_state.is_empty() || load_state == "not-found" {
        return None;
    }
    let unit_file_state = props.get("UnitFileState").copied().unwrap_or("");
    let active_state = props.get("ActiveState").copied().unwrap_or("unknown");
    let enabled = matches!(unit_file_state, "enabled" | "enabled-runtime" | "alias");
    let active = active_state == "active";
    let state = if active_state.is_empty() {
        "unknown".to_owned()
    } else {
        active_state.to_owned()
    };

    Some(ServeUnitStatus {
        unit: SERVE_UNIT.to_owned(),
        enabled,
        active,
        state,
    })
}

/// Evaluates the `serve` health check for `legion-serve.service`.
pub fn check_serve_unit(
    status: &ServeUnitStatus,
    via_http: bool,
    linger_enabled: Option<bool>,
    username: Option<&str>,
    allow_start_serve: bool,
) -> Check {
    let active = via_http || status.active;
    let state = if via_http {
        "active"
    } else {
        status.state.as_str()
    };
    let data = json!({
        "unit": status.unit,
        "enabled": status.enabled,
        "active": active,
        "state": state,
    });

    if status.enabled && !active {
        if matches!(state, "activating" | "reloading") {
            let verb = if state == "reloading" {
                "reloading"
            } else {
                "starting"
            };
            return Check {
                id: "serve".to_owned(),
                group: CheckGroup::Health,
                name: "browser access".to_owned(),
                ok: true,
                warning: true,
                detail: format!("{} is {verb} ({state}).", status.unit),
                hint: Some("Wait a moment and run the check again.".to_owned()),
                data: Some(data),
                fix: None,
            };
        }
        return Check {
            id: "serve".to_owned(),
            group: CheckGroup::Health,
            name: "browser access".to_owned(),
            ok: false,
            warning: false,
            detail: format!("{} is enabled but not running ({state}).", status.unit),
            hint: Some(format!(
                "Start it with `systemctl --user start {}`.",
                status.unit
            )),
            data: Some(data),
            fix: Some(CheckFix {
                kind: FixKind::StartServe,
                allowed: allow_start_serve,
            }),
        };
    }

    if status.enabled && active && linger_enabled == Some(false) {
        let user_label = username.filter(|u| !u.is_empty()).unwrap_or("<user>");
        return Check {
            id: "serve".to_owned(),
            group: CheckGroup::Health,
            name: "browser access".to_owned(),
            ok: true,
            warning: true,
            detail: format!(
                "{} is running, but systemd lingering is disabled for {user_label} so it stops on logout.",
                status.unit
            ),
            hint: Some(format!(
                "Enable lingering with `sudo loginctl enable-linger {user_label}`."
            )),
            data: Some(data),
            fix: None,
        };
    }

    if active {
        return Check {
            id: "serve".to_owned(),
            group: CheckGroup::Health,
            name: "browser access".to_owned(),
            ok: true,
            warning: false,
            detail: format!("{} is running.", status.unit),
            hint: None,
            data: Some(data),
            fix: None,
        };
    }

    Check {
        id: "serve".to_owned(),
        group: CheckGroup::Health,
        name: "browser access".to_owned(),
        ok: true,
        warning: false,
        detail: format!("{} is installed and disabled ({state}).", status.unit),
        hint: None,
        data: Some(data),
        fix: None,
    }
}

#[cfg(target_os = "linux")]
async fn query_linux_serve_unit(ctx: &Ctx) -> Option<ServeUnitStatus> {
    let spec = CommandSpec::argv(
        "systemctl",
        [
            "--user",
            "show",
            SERVE_UNIT,
            "-p",
            "LoadState,UnitFileState,ActiveState,SubState",
        ],
    );
    let options = RunOptions::new(spec)
        .c_locale()
        .timeout(SERVE_PROBE_TIMEOUT)
        .cancel(ctx.cancel_token().child_token());
    let output = run(options).await.ok()?;
    if !output.success() {
        return None;
    }
    parse_serve_show(&output.stdout.text)
}

// ── seal ─────────────────────────────────────────────────────────────────────────────────────

/// Reports whether this build's stream greeting advertises sealed sessions (`stream.tunnel` and
/// `stream.relay.tunnel`). Never connects to loopback `sshd`.
pub fn check_seal(supported: bool) -> Check {
    Check {
        id: "seal".to_owned(),
        group: CheckGroup::Health,
        name: "sealed connections".to_owned(),
        ok: true,
        warning: false,
        detail: if supported {
            "This machine can take sealed connections.".to_owned()
        } else {
            "This build does not advertise sealed connections.".to_owned()
        },
        hint: None,
        data: Some(json!({ "supported": supported })),
        fix: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use ed25519_dalek::{Signer, SigningKey};
    use legion_update::{encode_signature_bytes, sha256_bytes};

    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;

    fn disk(mount: &str, total: u64, available: u64) -> Disk {
        Disk {
            mount: mount.to_owned(),
            fs: "ext4".to_owned(),
            total,
            available,
            read_only: false,
        }
    }

    #[test]
    fn disk_levels_hit_every_boundary_and_state_disk_rule() {
        // 5% boundary on a 100 GiB disk.
        assert_eq!(classify_disk_level(100 * GIB, 5 * GIB), DiskLevel::Ok);
        assert_eq!(classify_disk_level(100 * GIB, 5 * GIB - 1), DiskLevel::Low);

        // 2 GiB with the 20% guard:
        // 2 GiB partition with 1 GiB free (50%): stays Ok.
        assert_eq!(classify_disk_level(2 * GIB, GIB), DiskLevel::Ok);
        // 10 GiB disk with 1.99 GiB free (19.9% < 20% and < 2 GiB): Low.
        assert_eq!(
            classify_disk_level(10 * GIB, 2 * GIB - 10 * MIB),
            DiskLevel::Low
        );
        // 10 GiB disk with 2 GiB free (20%): Ok.
        assert_eq!(classify_disk_level(10 * GIB, 2 * GIB), DiskLevel::Ok);

        // 1% boundary on a 100 GiB disk.
        assert_eq!(classify_disk_level(100 * GIB, GIB), DiskLevel::Low);
        assert_eq!(classify_disk_level(100 * GIB, GIB - 1), DiskLevel::Full);

        // 200 MiB boundary on a 5 GiB disk (200 MiB is ~3.9% -> Low; 199 MiB -> Full).
        assert_eq!(classify_disk_level(5 * GIB, 200 * MIB), DiskLevel::Low);
        assert_eq!(classify_disk_level(5 * GIB, 200 * MIB - 1), DiskLevel::Full);

        // Full disk NOT holding state dir -> ok: true, warning: true.
        let non_state_full = disk_check_for(
            &[
                disk("/", 100 * GIB, 50 * GIB),
                disk("/mnt/photos", 100 * GIB, 100 * MIB),
                disk("/boot/efi", 512 * MIB, 100 * MIB),
            ],
            "/home/me/.local/state/legion",
            DiskCheckStatus::Ok,
        );
        assert_eq!(non_state_full.id, "disk");
        assert_eq!(non_state_full.group, CheckGroup::Health);
        assert!(non_state_full.ok && non_state_full.warning);
        let listed = non_state_full.data.as_ref().unwrap()["disks"]
            .as_array()
            .unwrap();
        // /boot/efi is ignored because it does not hold state dir.
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["mount"], json!("/"));
        assert_eq!(listed[0]["holds_state"], json!(true));
        assert_eq!(listed[1]["mount"], json!("/mnt/photos"));
        assert_eq!(listed[1]["level"], json!("full"));
        assert_eq!(listed[1]["holds_state"], json!(false));

        // Full disk HOLDING state dir -> ok: false, warning: false.
        let state_full = disk_check_for(
            &[
                disk("/", 100 * GIB, 50 * GIB),
                disk("/home", 100 * GIB, 100 * MIB),
            ],
            "/home/me/.local/state/legion",
            DiskCheckStatus::Ok,
        );
        assert!(!state_full.ok && !state_full.warning);
        let listed = state_full.data.as_ref().unwrap()["disks"]
            .as_array()
            .unwrap();
        assert_eq!(listed[0]["holds_state"], json!(false));
        assert_eq!(listed[1]["holds_state"], json!(true));
        assert_eq!(listed[1]["level"], json!("full"));

        // Windows drive letters match whatever the spelling and case.
        let windows = disk_check_for(
            &[
                disk("C:\\", 100 * GIB, 50 * GIB),
                disk("D:\\", 100 * GIB, 100 * MIB),
            ],
            "c:\\Users\\me\\AppData\\Local\\legion",
            DiskCheckStatus::Ok,
        );
        assert!(windows.ok && windows.warning);
        let listed = windows.data.as_ref().unwrap()["disks"].as_array().unwrap();
        assert_eq!(listed[0]["holds_state"], json!(true));
        assert_eq!(listed[1]["holds_state"], json!(false));

        // Read-only media (mounted ISO / optical disc with available 0) is skipped unless it
        // holds Legion's state directory.
        let iso = Disk {
            mount: "/run/media/me/DISC".to_owned(),
            fs: "iso9660".to_owned(),
            total: 4 * GIB,
            available: 0,
            read_only: true,
        };
        let with_iso = disk_check_for(
            &[disk("/", 100 * GIB, 50 * GIB), iso],
            "/home/me/.local/state/legion",
            DiskCheckStatus::Ok,
        );
        assert!(with_iso.ok && !with_iso.warning);
        let listed = with_iso.data.as_ref().unwrap()["disks"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["mount"], json!("/"));

        // Timed-out mount enumeration raises warning with data.timed_out = true.
        let timed = disk_check_for(
            &[disk("/", 100 * GIB, 50 * GIB)],
            "/home/me/.local/state/legion",
            DiskCheckStatus::TimedOut,
        );
        assert!(timed.ok && timed.warning);
        assert_eq!(timed.data.as_ref().unwrap()["timed_out"], json!(true));

        // Busy mount enumeration raises warning with data.busy = true, even with empty fallback.
        let busy = disk_check_for(&[], "/home/me/.local/state/legion", DiskCheckStatus::Busy);
        assert!(busy.ok && busy.warning);
        assert_eq!(busy.data.as_ref().unwrap()["busy"], json!(true));

        // Empty disk list never reports storage as fine.
        let empty = disk_check_for(&[], "/home/me/.local/state/legion", DiskCheckStatus::Ok);
        assert!(empty.ok && empty.warning);
    }

    fn keypair(seed: u8) -> (SigningKey, [u8; 32]) {
        let signing = SigningKey::from_bytes(&[seed; 32]);
        let verifying = signing.verifying_key().to_bytes();
        (signing, verifying)
    }

    fn write_signed_update_set(
        root: &Path,
        channel: &str,
        version: &str,
        sequence: u64,
        os: &str,
        arch: &str,
        signer: &SigningKey,
    ) {
        let dir = root.join(channel).join(sequence.to_string());
        fs::create_dir_all(&dir).unwrap();
        let art_name = format!("legion-{version}-{os}-{arch}");
        let art_bytes = b"fake-node-binary";
        fs::write(dir.join(&art_name), art_bytes).unwrap();

        let manifest_val = json!({
            "channel": channel,
            "version": version,
            "build": "1a2b3c4d5e6f",
            "sequence": sequence,
            "published_at": "2026-12-04T02:22:00Z",
            "notes": "Update check fixture.",
            "artifacts": [{
                "name": art_name,
                "program": "node",
                "os": os,
                "arch": arch,
                "kind": "binary",
                "size": art_bytes.len(),
            }],
        });
        let manifest_bytes = serde_json::to_vec_pretty(&manifest_val).unwrap();
        fs::write(dir.join(MANIFEST_FILENAME), &manifest_bytes).unwrap();

        let sums = format!(
            "{}  {}\n{}  {}\n",
            sha256_bytes(art_bytes),
            art_name,
            sha256_bytes(&manifest_bytes),
            MANIFEST_FILENAME
        );
        fs::write(dir.join(CHECKSUMS_FILENAME), sums.as_bytes()).unwrap();

        let sig = signer.sign(sums.as_bytes());
        fs::write(
            dir.join(SIGNATURE_FILENAME),
            encode_signature_bytes(&sig.to_bytes()),
        )
        .unwrap();
    }

    #[test]
    fn update_check_covers_empty_older_newer_wrong_os_untrusted_package_and_dev() {
        let (rel_sign, rel_pub) = keypair(0x11);
        let (other_sign, _other_pub) = keypair(0x99);
        let anchors = TrustAnchors::with_keys(rel_pub, None);
        let running = 202612010000;

        // 1. Sequence 0 (development build): data.development = true, no warning, no fix.
        let empty = tempfile::tempdir().unwrap();
        let dev = check_update_store(
            empty.path(),
            0,
            Some(Os::Linux),
            Some(Arch::X86_64),
            &anchors,
            None,
            true,
        );
        assert!(dev.ok && !dev.warning && dev.fix.is_none());
        assert_eq!(dev.data.as_ref().unwrap()["development"], json!(true));

        // 2. No update sets on disk.
        let none = check_update_store(
            empty.path(),
            running,
            Some(Os::Linux),
            Some(Arch::X86_64),
            &anchors,
            None,
            true,
        );
        assert!(none.ok && !none.warning && none.fix.is_none());
        assert_eq!(none.data, Some(json!({})));

        // 3. Only an older set, a set for another OS, and an untrusted signer -> all ignored.
        let store = tempfile::tempdir().unwrap();
        write_signed_update_set(
            store.path(),
            "stable",
            "0.1.0",
            202611010000,
            "linux",
            "x86_64",
            &rel_sign,
        );
        write_signed_update_set(
            store.path(),
            "stable",
            "0.2.0",
            202612040222,
            "macos",
            "aarch64",
            &rel_sign,
        );
        write_signed_update_set(
            store.path(),
            "stable",
            "0.2.1",
            202612050000,
            "linux",
            "x86_64",
            &other_sign,
        );
        let ignored = check_update_store(
            store.path(),
            running,
            Some(Os::Linux),
            Some(Arch::X86_64),
            &anchors,
            None,
            true,
        );
        assert!(ignored.ok && !ignored.warning && ignored.fix.is_none());

        // 4. Newer trusted set matching OS + arch -> warning + fix (allowed reflects caller).
        write_signed_update_set(
            store.path(),
            "stable",
            "0.2.0",
            202612040222,
            "linux",
            "x86_64",
            &rel_sign,
        );
        let found_owner = check_update_store(
            store.path(),
            running,
            Some(Os::Linux),
            Some(Arch::X86_64),
            &anchors,
            None,
            true,
        );
        assert!(found_owner.ok && found_owner.warning);
        assert_eq!(
            found_owner.fix,
            Some(CheckFix {
                kind: FixKind::Update,
                allowed: true,
            })
        );
        assert_eq!(
            found_owner.data.as_ref().unwrap()["newest"]["sequence"],
            json!(202612040222u64)
        );
        assert_eq!(
            found_owner.data.as_ref().unwrap()["newest"]["channel"],
            json!("stable")
        );
        let hint = found_owner.hint.as_deref().unwrap();
        assert!(
            hint.contains("newest stable release"),
            "unexpected hint: {hint}"
        );
        assert!(
            !hint.contains("fleet's newest build"),
            "hint must not claim an unimplemented fleet-set install action: {hint}"
        );

        let found_observer = check_update_store(
            store.path(),
            running,
            Some(Os::Linux),
            Some(Arch::X86_64),
            &anchors,
            None,
            false,
        );
        assert_eq!(
            found_observer.fix,
            Some(CheckFix {
                kind: FixKind::Update,
                allowed: false,
            })
        );

        // 5. Package install: warning + data.command, NO fix.
        let pkg = check_update_store(
            store.path(),
            running,
            Some(Os::Linux),
            Some(Arch::X86_64),
            &anchors,
            Some(&PackageManager::Deb),
            true,
        );
        assert!(pkg.ok && pkg.warning && pkg.fix.is_none());
        assert!(
            pkg.data.as_ref().unwrap()["command"]
                .as_str()
                .unwrap()
                .contains("apt-get")
        );
    }

    #[test]
    fn clock_check_handles_synced_unsynced_and_unknown() {
        let synced = check_clock(Some(true));
        assert_eq!(synced.id, "clock");
        assert!(synced.ok && !synced.warning && synced.hint.is_none());
        assert_eq!(synced.data, Some(json!({ "synced": true })));

        let unsynced = check_clock(Some(false));
        assert!(unsynced.ok && unsynced.warning && unsynced.hint.is_some());
        assert_eq!(unsynced.data, Some(json!({ "synced": false })));

        let unknown = check_clock(None);
        assert!(unknown.ok && !unknown.warning && unknown.hint.is_none());
        assert_eq!(unknown.data, Some(json!({})));
    }

    #[test]
    fn serve_check_parses_recorded_systemctl_output_for_all_states() {
        // not-found -> omitted (None).
        let not_found =
            "LoadState=not-found\nUnitFileState=\nActiveState=inactive\nSubState=dead\n";
        assert_eq!(parse_serve_show(not_found), None);

        // enabled + active.
        let active_raw =
            "LoadState=loaded\nUnitFileState=enabled\nActiveState=active\nSubState=running\n";
        let active = parse_serve_show(active_raw).unwrap();
        let ok = check_serve_unit(&active, false, Some(true), Some("me"), true);
        assert_eq!(ok.id, "serve");
        assert!(ok.ok && !ok.warning && ok.fix.is_none());
        assert_eq!(
            ok.data,
            Some(json!({
                "unit": "legion-serve.service",
                "enabled": true,
                "active": true,
                "state": "active",
            }))
        );

        // enabled + active while lingering is off -> warning with loginctl hint, no fix.
        let no_linger = check_serve_unit(&active, false, Some(false), Some("me"), true);
        assert!(no_linger.ok && no_linger.warning && no_linger.fix.is_none());
        assert!(
            no_linger
                .hint
                .as_deref()
                .unwrap()
                .contains("sudo loginctl enable-linger me")
        );

        // enabled + activating / reloading -> warning without a fix (restart in progress).
        for state in ["activating", "reloading"] {
            let raw = format!(
                "LoadState=loaded\nUnitFileState=enabled\nActiveState={state}\nSubState=start\n"
            );
            let parsed = parse_serve_show(&raw).unwrap();
            let check = check_serve_unit(&parsed, false, Some(true), Some("me"), true);
            assert!(check.ok && check.warning && check.fix.is_none());
            assert_eq!(check.data.as_ref().unwrap()["state"], json!(state));
        }

        // enabled + failed -> ok: false + fix start_serve.
        let failed_raw =
            "LoadState=loaded\nUnitFileState=enabled\nActiveState=failed\nSubState=failed\n";
        let failed = parse_serve_show(failed_raw).unwrap();
        let broken = check_serve_unit(&failed, false, Some(true), Some("me"), true);
        assert!(!broken.ok && !broken.warning);
        assert_eq!(
            broken.fix,
            Some(CheckFix {
                kind: FixKind::StartServe,
                allowed: true,
            })
        );
        assert_eq!(broken.data.as_ref().unwrap()["state"], json!("failed"));

        // Arriving via HTTP door forces active: true.
        let via_http = check_serve_unit(&failed, true, Some(true), Some("me"), false);
        assert!(via_http.ok && !via_http.warning && via_http.fix.is_none());
        assert_eq!(via_http.data.as_ref().unwrap()["active"], json!(true));

        // disabled + inactive -> ok: true, no warning, no fix.
        let disabled_raw =
            "LoadState=loaded\nUnitFileState=disabled\nActiveState=inactive\nSubState=dead\n";
        let disabled = parse_serve_show(disabled_raw).unwrap();
        let dis = check_serve_unit(&disabled, false, None, Some("me"), true);
        assert!(dis.ok && !dis.warning && dis.fix.is_none());
    }

    #[test]
    fn seal_check_reports_supported() {
        let check = check_seal(true);
        assert_eq!(check.id, "seal");
        assert_eq!(check.group, CheckGroup::Health);
        assert!(check.ok && !check.warning);
        assert_eq!(check.data, Some(json!({ "supported": true })));
    }
}

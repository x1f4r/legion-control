//! Additional environment, policy, and fleet checks appended to `meta.doctor`.
//!
//! Each check is built around a pure evaluation function over canned inputs so every branch can be
//! verified deterministically across Linux, macOS, and Windows without depending on host state.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use legion_core::Ctx;
use legion_core::config::NodeFile;
use legion_core::policy::{OWNER, Policy, Role};
use legion_core::proto::{Effect, ErrorBody, ErrorCode, ToolSpec};
use legion_os::run::{RunOptions, run};
use legion_os::sandbox::{SandboxReport, dev_unsandboxed_override_active};
use legion_os::shell::CommandSpec;
use serde::Deserialize;
use serde_json::json;

use crate::agent::find_program_on_env_path;
use crate::package::{PackageManager, detect_package_manager};

use super::{Check, CheckGroup};

/// Timeout for probing the user's login shell `PATH` or `loginctl`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-machine timeout when `meta.doctor` checks fleet reachability.
const FLEET_PING_TIMEOUT_S: f64 = 5.0;

/// Maximum number of matching `exec` tool names shown per role in `meta.doctor`.
const MAX_NAMED_EXEC_TOOLS: usize = 5;

/// Maximum number of policy rules that cannot be read shown in `meta.doctor`.
const MAX_NAMED_UNREAD_RULES: usize = 8;

/// Unique sentinel wrapping `$PATH` in login-shell probe output so profile banners are ignored.
const PATH_MARKER: &str = "__LEGION_LOGIN_PATH__";

/// One machine's ping summary as returned by `fleet.ping`.
#[derive(Clone, Debug, Deserialize)]
pub struct FleetPingEntry {
    /// Machine name in `fleet.toml`.
    pub machine: String,
    /// Whether the machine answered `hello`.
    pub reachable: bool,
    /// Node name reported by the machine.
    #[serde(default)]
    pub node: Option<String>,
    /// Legion version reported by the machine.
    #[serde(default)]
    pub version: Option<String>,
    /// Round-trip latency in milliseconds.
    #[serde(default)]
    pub latency_ms: Option<u64>,
    /// Error body when unreachable.
    #[serde(default)]
    pub error: Option<ErrorBody>,
}

#[derive(Deserialize)]
struct FleetPingResponse {
    results: Vec<FleetPingEntry>,
}

/// Runs the local setup and environment checks and appends them.
///
/// On Linux, returns the queried `(linger_enabled, username)` pair so the `serve` health check
/// does not need to probe `loginctl` a second time.
pub(super) async fn append_setup_checks(
    ctx: &Ctx,
    checks: &mut Vec<Check>,
) -> Option<(Option<bool>, Option<String>)> {
    let exe_path = legion_core::current_exe().ok();
    let package_manager = exe_path.as_deref().and_then(detect_package_manager);
    checks.push(check_installation(
        exe_path.as_deref(),
        package_manager.as_ref(),
    ));

    let exe_dir = exe_path
        .as_deref()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let login_path = query_login_shell_path(ctx).await;
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    checks.push(check_executable_on_path(
        exe_dir.as_deref(),
        login_path.as_deref(),
        cfg!(windows),
        shell.as_deref(),
    ));

    let cached_linger;
    #[cfg(target_os = "linux")]
    {
        let (linger, user) = query_linux_lingering_bounded(ctx, PROBE_TIMEOUT).await;
        checks.push(check_linux_lingering(linger, user.as_deref()));
        cached_linger = Some((linger, user));
    }
    #[cfg(not(target_os = "linux"))]
    {
        cached_linger = None;
    }

    let ssh_path = find_program_on_env_path("ssh");
    checks.push(check_ssh_on_path(ssh_path.as_deref()));

    let mut decoding_available = true;
    if crate::fs::worker_enabled() {
        let sandbox_report = crate::fs::probe_worker_sandbox(ctx.cancel_token().clone()).await;
        let dev_override = dev_unsandboxed_override_active();
        decoding_available = sandbox_report.available || dev_override;
        checks.push(check_worker_sandbox(&sandbox_report, dev_override));
    }
    checks.push(check_picture_previews(
        decoding_available,
        crate::fs::resolve_ffmpeg_path().as_deref(),
    ));

    if let Ok(policy) = ctx.config().get::<Policy>() {
        let specs = ctx.tools();
        checks.push(check_policy_exec_roles(&policy, &specs));
        if let Some(check) = check_policy_unmarked_device_principals(&policy) {
            checks.push(check);
        }
    }

    let fleet_machines = read_fleet_machine_names(&ctx.paths().config_file("fleet.toml"));
    if let Some(check) =
        check_self_in_fleet(ctx.node_name(), ctx.node_name_explicit(), &fleet_machines)
    {
        checks.push(check);
    }

    cached_linger
}

/// Runs the local runtime health checks for pending power actions and paired-device integrity.
pub(super) fn append_health_extra_checks(ctx: &Ctx, checks: &mut Vec<Check>) {
    if let Some(pending) = crate::power::pending::pending(ctx.paths(), ctx.boot_id().as_deref()) {
        checks.push(check_pending_power(&pending));
    }

    if let Ok(policy) = ctx.config().get::<Policy>() {
        let principal_conflicts =
            crate::device::registry::inspect_device_principal_conflicts(ctx.paths(), &policy);
        if let Some(check) = check_device_principal_conflicts(&principal_conflicts) {
            checks.push(check);
        }
        if let Some(check) = check_policy_unread_rules(&policy) {
            checks.push(check);
        }
    }

    let orphans = query_orphaned_device_lines(ctx);
    if let Some(check) = check_orphaned_device_lines(&orphans) {
        checks.push(check);
    }

    if let Ok(node_file) = ctx.config().get::<NodeFile>() {
        let conflicts =
            crate::device::registry::inspect_device_key_conflicts(ctx.paths(), &node_file);
        checks.extend(check_device_key_conflicts(
            &conflicts.duplicate_groups,
            &conflicts.foreign_conflicts,
        ));
    }

    let quarantined = crate::device::registry::inspect_quarantined_devices(ctx.paths());
    if let Some(check) = check_quarantined_devices(&quarantined) {
        checks.push(check);
    }

    let immutable_conflicts =
        crate::device::registry::inspect_immutable_conflict_devices(ctx.paths());
    if let Some(check) = check_immutable_conflict_devices(&immutable_conflicts) {
        checks.push(check);
    }

    let role_conflicts = crate::device::registry::inspect_role_conflict_devices(ctx.paths());
    if let Some(check) = check_role_conflict_devices(&role_conflicts) {
        checks.push(check);
    }

    let rollback_failures = crate::device::registry::inspect_rollback_failures(ctx.paths());
    if let Some(check) = check_config_rollback_failures(
        &rollback_failures,
        &crate::device::registry::rollback_failure_record_path(ctx.paths()),
    ) {
        checks.push(check);
    }
}

/// Runs the remote fleet reachability and `devices.toml` drift checks (skipped when `only` is set
/// or `quick` is true).
pub(super) async fn append_fleet_checks(ctx: &Ctx, checks: &mut Vec<Check>) {
    if let Some(ping_tool) = ctx.node().registry().get("fleet.ping")
        && ctx.grant().allows(ping_tool.spec())
        && let Ok(value) = ping_tool
            .call(ctx, json!({"timeout_s": FLEET_PING_TIMEOUT_S}))
            .await
        && let Ok(parsed) = serde_json::from_value::<FleetPingResponse>(value)
    {
        checks.extend(fleet_ping_checks(&parsed.results));
    }

    if let Some(sync_tool) = ctx.node().registry().get("fleet.sync")
        && ctx.grant().allows(sync_tool.spec())
        && let Ok(value) = sync_tool
            .call(
                ctx,
                json!({
                    "direction": "status",
                    "documents": ["devices.toml"],
                    "timeout_s": FLEET_PING_TIMEOUT_S,
                }),
            )
            .await
        && let Ok(parsed) = serde_json::from_value::<FleetDevicesSyncResponse>(value)
        && let Some(check) = check_fleet_device_drift(&parsed.results)
    {
        checks.push(check);
    }
}

/// Subset of one peer's `fleet.sync` status outcome for `devices.toml`.
#[derive(Clone, Debug, Deserialize)]
pub struct FleetDeviceSyncEntry {
    /// Sync status (`same`, `changed_here`, `changed_there`, `both`, `only_here`, `only_there`, `error`).
    pub status: String,
    /// Error body when the peer could not be reached or failed.
    #[serde(default)]
    pub error: Option<ErrorBody>,
}

#[derive(Deserialize)]
struct FleetDevicesSyncResponse {
    results: BTreeMap<String, BTreeMap<String, FleetDeviceSyncEntry>>,
}

/// Summarizes the OS decode worker sandbox health in one actionable sentence for `meta.doctor`.
pub fn check_worker_sandbox(report: &SandboxReport, dev_override: bool) -> Check {
    const ID: &str = "sandbox";
    const NAME: &str = "decode worker sandbox";
    if dev_override {
        return Check {
            id: ID.to_owned(),
            group: CheckGroup::Setup,
            name: NAME.to_owned(),
            ok: true,
            warning: true,
            detail: "Decode worker OS sandbox is bypassed by LEGION_ALLOW_UNSANDBOXED_DECODE=1 in this debug build (ignored in release builds).".to_owned(),
            hint: Some(
                "Unset LEGION_ALLOW_UNSANDBOXED_DECODE to re-enable OS-sandboxed media decoding."
                    .to_owned(),
            ),
            data: None,
            fix: None,
        };
    }
    if report.available && report.complete {
        return Check {
            id: ID.to_owned(),
            group: CheckGroup::Setup,
            name: NAME.to_owned(),
            ok: true,
            warning: false,
            detail: report.detail.clone(),
            hint: None,
            data: None,
            fix: None,
        };
    }
    if report.available {
        return Check {
            id: ID.to_owned(),
            group: CheckGroup::Setup,
            name: NAME.to_owned(),
            ok: true,
            warning: true,
            detail: report.detail.clone(),
            hint: Some(
                "Enable Windows AppContainer profiles for this account so the decode worker also blocks user file reads and network access."
                    .to_owned(),
            ),
            data: None,
            fix: None,
        };
    }
    let missing = report.missing.as_deref().unwrap_or("OS sandbox");
    Check {
        id: ID.to_owned(),
        group: CheckGroup::Setup,
        name: NAME.to_owned(),
        ok: false,
        warning: false,
        detail: format!(
            "Decode worker OS sandbox is unavailable ({missing}): {}; fs.thumb and fs.tags refuse untrusted media until fixed.",
            report.detail
        ),
        hint: Some(
            "Run Legion on a kernel/OS that permits unprivileged sandboxing (Linux seccomp-BPF, macOS Seatbelt, or Windows AppContainer/Job Objects)."
                .to_owned(),
        ),
        data: None,
        fix: None,
    }
}

/// Says which files `fs.thumb` can preview on this machine and which stay a generic icon, and
/// why. Every picture decoder is built in and runs in the sandboxed decode worker, so only that
/// sandbox and `ffmpeg` change the answer from one machine to the next. Video posters never go
/// through the decode worker: `ffmpeg` runs as its own process under its own sandbox, so the
/// check says so rather than implying the worker's heap cap covers videos.
pub fn check_picture_previews(decoding_available: bool, ffmpeg: Option<&Path>) -> Check {
    const ID: &str = "previews";
    const NAME: &str = "picture previews";
    const BUILT_IN: &str = "JPEG, PNG, GIF, WebP, BMP, TIFF and HEIC/HEIF pictures, and camera raw files (DNG, CR2, CR3, NEF, ARW, RAF, ORF, RW2, PEF, SRW and other TIFF-based raws) through the JPEG preview the camera embeds";
    const ICON_ONLY: &str = "AVIF, JPEG XL, PSD and the less common image types, MRW and X3F raws, and raws without an embedded preview show an icon";
    let (video, hint) = match ffmpeg {
        Some(path) => (
            format!(
                "video posters use ffmpeg at {}, which runs outside the decode worker in its own sandbox",
                path.display()
            ),
            None,
        ),
        None => (
            "videos show an icon because ffmpeg is not on PATH".to_owned(),
            Some("Install ffmpeg and put it on PATH to show video posters.".to_owned()),
        ),
    };
    if !decoding_available {
        return Check {
            id: ID.to_owned(),
            group: CheckGroup::Setup,
            name: NAME.to_owned(),
            ok: true,
            warning: true,
            detail: format!(
                "Pictures and audio covers show generic icons: fs.thumb decodes none while the decode worker sandbox is unavailable; {video}."
            ),
            hint: Some("Fix the decode worker sandbox check above to turn previews on.".to_owned()),
            data: None,
            fix: None,
        };
    }
    Check {
        id: ID.to_owned(),
        group: CheckGroup::Setup,
        name: NAME.to_owned(),
        ok: true,
        warning: false,
        detail: format!("Previews {BUILT_IN}, with built-in decoders; {video}. {ICON_ONLY}."),
        hint,
        data: None,
        fix: None,
    }
}

/// Builds `meta.doctor` warnings when two live devices in `devices.toml` share a public key or
/// when a live device's public key sits on a foreign line of `authorized_keys`.
pub fn check_device_key_conflicts(
    duplicate_groups: &[Vec<(String, String)>],
    foreign_conflicts: &[(String, String)],
) -> Vec<Check> {
    let mut out = Vec::new();
    if !duplicate_groups.is_empty() {
        let rendered: Vec<String> = duplicate_groups
            .iter()
            .map(|group| {
                let members: Vec<String> = group
                    .iter()
                    .map(|(name, id)| format!("{name} ({id})"))
                    .collect();
                format!("[{}]", members.join(", "))
            })
            .collect();
        out.push(Check {
            id: "devices.duplicate_keys".to_owned(),
            group: CheckGroup::Health,
            name: "duplicate device keys".to_owned(),
            ok: true,
            warning: true,
            detail: format!(
                "Live entries in devices.toml share the same SSH public key; no authorized_keys line is active for any of them: {}.",
                rendered.join("; ")
            ),
            hint: Some(
                "Remove the conflicting entries with `legion device.remove id=<pairing_id>` and pair each device with its own Ed25519 key."
                    .to_owned(),
            ),
            data: None,
            fix: None,
        });
    }
    if !foreign_conflicts.is_empty() {
        let rendered: Vec<String> = foreign_conflicts
            .iter()
            .map(|(name, id)| format!("{name} ({id})"))
            .collect();
        out.push(Check {
            id: "devices.foreign_keys".to_owned(),
            group: CheckGroup::Health,
            name: "foreign key collisions".to_owned(),
            ok: true,
            warning: true,
            detail: format!(
                "Paired device(s) are not active here because their key is already on another line of authorized_keys: {}.",
                rendered.join(", ")
            ),
            hint: Some(
                "Remove the conflicting line from authorized_keys or re-pair the device with a dedicated Ed25519 key."
                    .to_owned(),
            ),
            data: None,
            fix: None,
        });
    }
    out
}

/// Builds a `meta.doctor` warning when one or more live paired devices in `devices.toml` are
/// quarantined because their creator device was removed at or before they were paired.
pub fn check_quarantined_devices(quarantined: &[(String, String, String)]) -> Option<Check> {
    if quarantined.is_empty() {
        return None;
    }
    let items: Vec<String> = quarantined
        .iter()
        .map(|(name, id, reason)| format!("{name} ({id}): {reason}"))
        .collect();
    Some(Check {
        id: "devices.quarantined".to_owned(),
        group: CheckGroup::Health,
        name: "quarantined devices".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "{} paired device(s) are quarantined and blocked from connecting: {}.",
            quarantined.len(),
            items.join("; ")
        ),
        hint: Some(
            "Inspect with `legion device.list`, then either confirm legitimate devices as owner with `legion device.set id=<pairing_id> confirm=true` or remove them with `legion device.remove id=<pairing_id>`."
                .to_owned(),
        ),
        data: None,
        fix: None,
    })
}

/// Builds a `meta.doctor` warning when one or more live paired devices in `devices.toml` have
/// conflicting immutable identity or pairing-provenance fields across peers.
pub fn check_immutable_conflict_devices(conflicts: &[(String, String)]) -> Option<Check> {
    if conflicts.is_empty() {
        return None;
    }
    let items: Vec<String> = conflicts
        .iter()
        .map(|(name, id)| format!("{name} ({id})"))
        .collect();
    Some(Check {
        id: "devices.conflicts".to_owned(),
        group: CheckGroup::Health,
        name: "conflicting device entries".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "{} paired device(s) have conflicting immutable identity or pairing provenance across peers and are blocked from connecting: {}.",
            conflicts.len(),
            items.join(", ")
        ),
        hint: Some(
            "Inspect with `legion device.list`, remove each conflicted entry with `legion device.remove id=<pairing_id>`, and re-pair if needed."
                .to_owned(),
        ),
        data: None,
        fix: None,
    })
}

/// Builds a `meta.doctor` warning when one or more live paired devices in `devices.toml` have a
/// role tie-break conflict (equal `(role_updated_at, role_updated_on)` with differing roles across
/// peers).
pub fn check_role_conflict_devices(conflicts: &[(String, String)]) -> Option<Check> {
    if conflicts.is_empty() {
        return None;
    }
    let items: Vec<String> = conflicts
        .iter()
        .map(|(name, id)| format!("{name} ({id})"))
        .collect();
    Some(Check {
        id: "devices.role_conflicts".to_owned(),
        group: CheckGroup::Health,
        name: "role-conflicting device entries".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "{} paired device(s) have conflicting role updates with equal stamp and origin across peers and are blocked from connecting: {}.",
            conflicts.len(),
            items.join(", ")
        ),
        hint: Some(
            "Inspect with `legion device.list`, then resolve each entry as owner with `legion device.set id=<pairing_id> role=<role>` or remove it with `legion device.remove id=<pairing_id>`."
                .to_owned(),
        ),
        data: None,
        fix: None,
    })
}

/// Builds a failing `meta.doctor` check when a previous `device.enrol` or `device.set` rollback
/// failed to restore a configuration snapshot (`policy.toml` or `devices.toml`).
pub fn check_config_rollback_failures(
    failures: &[crate::device::registry::RollbackFailureRecord],
    record_path: &Path,
) -> Option<Check> {
    if failures.is_empty() {
        return None;
    }
    let items: Vec<String> = failures
        .iter()
        .map(|rec| {
            format!(
                "{} ({} on {}): {}",
                rec.operation, rec.time, rec.file, rec.error
            )
        })
        .collect();
    Some(Check {
        id: "devices.rollback".to_owned(),
        group: CheckGroup::Health,
        name: "config rollback failures".to_owned(),
        ok: false,
        warning: false,
        detail: format!(
            "{} configuration rollback failure(s) recorded — policy.toml and devices.toml may have diverged: {}.",
            failures.len(),
            items.join("; ")
        ),
        hint: Some(format!(
            "Inspect policy.toml and devices.toml, run `legion device.list` to verify device principals, then acknowledge and clear this record as owner with `legion meta.doctor acknowledge=devices-rollback` (or delete {} once verified).",
            record_path.display()
        )),
        data: None,
        fix: None,
    })
}

/// Builds a `meta.doctor` warning when `policy.toml` defines any `device:*` principal without a
/// `device = "<pairing_id>"` ownership marker (which device sync and `device.set` leave untouched).
pub fn check_policy_unmarked_device_principals(policy: &Policy) -> Option<Check> {
    let unmarked = policy.unmarked_device_principals();
    if unmarked.is_empty() {
        return None;
    }
    Some(Check {
        id: "policy.unmarked".to_owned(),
        group: CheckGroup::Setup,
        name: "unmarked device principals".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "policy.toml defines `device:*` principal(s) without a `device = \"<pairing_id>\"` ownership marker: {}. Device reconciliation and `device.set role=` leave them untouched, and any matching device in devices.toml is not activated.",
            unmarked.join(", ")
        ),
        hint: Some(
            "Rename human-authored principals so they do not start with `device:`, or add `device = \"<pairing_id>\"` if a principal belongs exclusively to one paired device."
                .to_owned(),
        ),
        data: None,
        fix: None,
    })
}

/// Builds a `meta.doctor` warning when `policy.toml` has a rule this version cannot read, saying for
/// each what it costs: one under `allow` grants nothing, and one under `deny` refuses its role.
pub fn check_policy_unread_rules(policy: &Policy) -> Option<Check> {
    let unread = policy.unread_rules();
    if unread.is_empty() {
        return None;
    }
    let mut found: Vec<String> = unread
        .iter()
        .take(MAX_NAMED_UNREAD_RULES)
        .map(|(role, list, unread)| {
            let cost = if *list == "deny" {
                format!("the role {role} is refused as a whole")
            } else {
                "it grants nothing".to_owned()
            };
            format!(
                "{list} rule {:?} of the role {role}, so {cost} ({})",
                unread.rule, unread.reason
            )
        })
        .collect();
    if unread.len() > found.len() {
        found.push(format!("and {} more", unread.len() - found.len()));
    }
    Some(Check {
        id: "policy.unread".to_owned(),
        group: CheckGroup::Health,
        name: "policy rules".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "policy.toml has rules this version of legion cannot read: {}.",
            found.join("; ")
        ),
        hint: Some(
            "Update legion on this machine if a newer version wrote the rule. Otherwise correct it in policy.toml."
                .to_owned(),
        ),
        data: None,
        fix: None,
    })
}

/// Builds a `meta.doctor` warning when one or more live paired devices in `devices.toml` are
/// blocked from activation because their `device:*` principal is unmarked in `policy.toml`,
/// marked for a different pairing id, shared/tombstoned, or assigned a different role in
/// `policy.toml` than recorded in `devices.toml`.
pub fn check_device_principal_conflicts(conflicts: &[(String, String, String)]) -> Option<Check> {
    if conflicts.is_empty() {
        return None;
    }
    let items: Vec<String> = conflicts
        .iter()
        .map(|(name, id, reason)| format!("{name} ({id}): {reason}"))
        .collect();
    Some(Check {
        id: "devices.principal_conflicts".to_owned(),
        group: CheckGroup::Health,
        name: "device principal conflicts".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "{} paired device(s) are not active here because of a `device:*` principal conflict in policy.toml or devices.toml: {}.",
            conflicts.len(),
            items.join("; ")
        ),
        hint: Some(
            "Inspect with `legion device.list`, fix or remove the conflicting `device:*` entry in policy.toml, or remove the device with `legion device.remove id=<pairing_id>`."
                .to_owned(),
        ),
        data: None,
        fix: None,
    })
}

/// Builds a `meta.doctor` warning when any reachable fleet peer has a different paired-device list
/// (`devices.toml`) from this node. Unreachable peers and `Denied` responses (when the caller does
/// not have admin permission on the peer) are ignored rather than reported as drift.
pub fn check_fleet_device_drift(
    results: &BTreeMap<String, BTreeMap<String, FleetDeviceSyncEntry>>,
) -> Option<Check> {
    let mut drifted: Vec<String> = Vec::new();
    let mut need_push = false;
    let mut pull_from: Vec<String> = Vec::new();
    for (machine, docs) in results {
        let Some(entry) = docs.get("devices.toml") else {
            continue;
        };
        if entry.status == "same" || entry.status == "skipped" {
            continue;
        }
        if entry.status == "error"
            && (is_unreachable_warning(entry.error.as_ref())
                || entry
                    .error
                    .as_ref()
                    .is_some_and(|err| err.code == ErrorCode::Denied))
        {
            continue;
        }
        let label = match entry.status.as_str() {
            "only_here" => {
                need_push = true;
                format!("{machine} (only here)")
            }
            "only_there" => {
                pull_from.push(machine.clone());
                format!("{machine} (only there)")
            }
            "changed_here" => {
                need_push = true;
                format!("{machine} (ahead here)")
            }
            "changed_there" => {
                pull_from.push(machine.clone());
                format!("{machine} (ahead there)")
            }
            "both" => {
                need_push = true;
                pull_from.push(machine.clone());
                format!("{machine} (changes on both)")
            }
            other => format!("{machine} ({other})"),
        };
        drifted.push(label);
    }

    if drifted.is_empty() {
        return None;
    }

    let mut commands = Vec::new();
    if need_push {
        commands.push(
            "push local devices with `legion fleet.sync direction=push documents='[\"devices.toml\"]'`"
                .to_owned(),
        );
    }
    for peer in &pull_from {
        commands.push(format!(
            "pull live devices from {peer} with `legion fleet.sync direction=pull from={peer} documents='[\"devices.toml\"]'`"
        ));
    }
    let hint = if commands.is_empty() {
        "Run `legion fleet.sync direction=push documents='[\"devices.toml\"]'` to push local devices, or `legion fleet.sync direction=pull from=<machine> documents='[\"devices.toml\"]'` to import a peer's live devices."
            .to_owned()
    } else {
        format!(
            "Push sends local devices (never importing a peer's live entries): {}.",
            commands.join("; ")
        )
    };

    Some(Check {
        id: "fleet.devices".to_owned(),
        group: CheckGroup::Fleet,
        name: "fleet devices".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "Paired device list (devices.toml) differs from reachable peer(s): {}.",
            drifted.join(", ")
        ),
        hint: Some(hint),
        data: None,
        fix: None,
    })
}

/// One Legion-managed `authorized_keys` line whose pinned Legion home no longer exists on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrphanedDeviceLine {
    /// `"device"` or `"invite"`.
    pub kind: &'static str,
    /// Device name or invite id.
    pub label: String,
    /// Missing pinned Legion home path.
    pub home: String,
}

/// Read-only scan of `authorized_keys` for Legion device or invite lines pointing at a missing
/// Legion home (missing config directory or `node.toml`). Never creates files or directories.
fn query_orphaned_device_lines(ctx: &Ctx) -> Vec<OrphanedDeviceLine> {
    let Ok(node_file) = ctx.config().get::<NodeFile>() else {
        return Vec::new();
    };
    let Ok(target) = crate::device::authkeys::resolve_target(ctx.paths(), &node_file) else {
        return Vec::new();
    };
    let Ok(write_path) =
        crate::device::authkeys::resolve_safe_write_path(&target, ctx.paths().home())
    else {
        return Vec::new();
    };
    if !write_path.is_file() {
        return Vec::new();
    }
    let caller_account = legion_os::user::current_username().ok();
    let Ok(auth_keys) = crate::device::authkeys::read_auth_keys(&write_path) else {
        return Vec::new();
    };

    let mut orphans = Vec::new();
    for line in &auth_keys.lines {
        match &line.kind {
            crate::device::authkeys::LineKind::Device {
                name,
                home: Some(pinned),
                account,
                ..
            } if crate::device::authkeys::line_matches_account(
                account.as_deref(),
                caller_account.as_deref(),
                target.windows_admin_acl,
                cfg!(windows),
            ) && !pinned.config_exists() =>
            {
                orphans.push(OrphanedDeviceLine {
                    kind: "device",
                    label: name.clone(),
                    home: pinned.display_label(),
                });
            }
            crate::device::authkeys::LineKind::Invite {
                id,
                home: Some(pinned),
                account,
                ..
            } if crate::device::authkeys::line_matches_account(
                account.as_deref(),
                caller_account.as_deref(),
                target.windows_admin_acl,
                cfg!(windows),
            ) && !pinned.config_exists() =>
            {
                orphans.push(OrphanedDeviceLine {
                    kind: "invite",
                    label: id.clone(),
                    home: pinned.display_label(),
                });
            }
            _ => {}
        }
    }
    orphans
}

/// Builds a `meta.doctor` warning when `authorized_keys` contains Legion device or invite lines
/// whose pinned Legion home no longer exists on disk.
pub fn check_orphaned_device_lines(orphans: &[OrphanedDeviceLine]) -> Option<Check> {
    if orphans.is_empty() {
        return None;
    }
    let items: Vec<String> = orphans
        .iter()
        .take(5)
        .map(|o| format!("{} {} (missing home {})", o.kind, o.label, o.home))
        .collect();
    let suffix = if orphans.len() > 5 {
        format!(", and {} more", orphans.len() - 5)
    } else {
        String::new()
    };
    Some(Check {
        id: "devices.orphaned".to_owned(),
        group: CheckGroup::Health,
        name: "orphaned device keys".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "authorized_keys has {} orphaned Legion key line(s) pointing at a missing Legion home: {}{suffix}.",
            orphans.len(),
            items.join("; ")
        ),
        hint: Some(
            "Inspect them with `legion device.list` and remove stale keys with `legion device.remove name=<device> foreign=true` (or `id=<invite> foreign=true`).".to_owned(),
        ),
        data: None,
        fix: None,
    })
}

/// A warning while a sleep, restart or shutdown has been handed over and not carried out yet: the
/// machine is going to go down, and someone looking at its health should know, and how to stop it.
pub fn check_pending_power(pending: &crate::power::pending::Pending) -> Check {
    let what = match &pending.into {
        Some(into) => format!("{} into {into}", pending.action.as_str()),
        None => pending.action.as_str().to_owned(),
    };
    let due = crate::power::pending::due_at(pending)
        .map_or_else(String::new, |due| format!(", due at {due}"));
    Check {
        id: "power.pending".to_owned(),
        group: CheckGroup::Health,
        name: "pending power action".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "A {what} handed over at {} is still to happen{due}.",
            pending.since
        ),
        hint: Some(
            "power.cancel calls it off until then; power.status shows it under pending.".to_owned(),
        ),
        data: Some(json!({
            "action": pending.action.as_str(),
            "since": pending.since,
        })),
        fix: None,
    }
}

/// Reports how this `legion` binary was installed and whether in-place self-update is managed by
/// a system package manager.
pub fn check_installation(exe: Option<&Path>, manager: Option<&PackageManager>) -> Check {
    let detail = match (exe, manager) {
        (Some(path), Some(pm)) => format!(
            "Installed at {}, managed by {} (upgrade through the package manager; meta.update is disabled).",
            path.display(),
            pm.display_name()
        ),
        (None, Some(pm)) => format!(
            "Managed by {} (upgrade through the package manager; meta.update is disabled).",
            pm.display_name()
        ),
        (Some(path), None) => format!(
            "Installed at {} as a standalone binary (self-update via meta.update is enabled).",
            path.display()
        ),
        (None, None) => {
            "Installed as a standalone binary (executable path could not be determined).".to_owned()
        }
    };
    Check {
        id: "install".to_owned(),
        group: CheckGroup::Setup,
        name: "installation".to_owned(),
        ok: true,
        warning: false,
        detail,
        hint: None,
        data: None,
        fix: None,
    }
}

/// Checks whether the directory holding the running `legion` binary appears on a login shell's `PATH`.
pub fn check_executable_on_path(
    exe_dir: Option<&Path>,
    login_path: Option<&str>,
    windows: bool,
    shell: Option<&str>,
) -> Check {
    let Some(exe_dir) = exe_dir else {
        return Check {
            id: "path".to_owned(),
            group: CheckGroup::Setup,
            name: "executable on PATH".to_owned(),
            ok: true,
            warning: true,
            detail: "Could not determine the directory holding the running legion executable."
                .to_owned(),
            hint: Some(
                "Ensure `legion` is installed in a directory on your login shell PATH.".to_owned(),
            ),
            data: None,
            fix: None,
        };
    };

    let Some(login_path) = login_path else {
        return Check {
            id: "path".to_owned(),
            group: CheckGroup::Setup,
            name: "executable on PATH".to_owned(),
            ok: true,
            warning: true,
            detail: format!(
                "Could not read login shell PATH to verify whether {} is listed.",
                exe_dir.display()
            ),
            hint: Some(path_hint(exe_dir, windows, shell)),
            data: None,
            fix: None,
        };
    };

    let sep = if windows { ';' } else { ':' };
    let exe_norm = normalize_dir_str(&exe_dir.to_string_lossy(), windows);
    let exe_canon = dunce::canonicalize(exe_dir).ok();

    let on_path = login_path
        .split(sep)
        .filter(|part| !part.is_empty())
        .any(|entry| {
            if normalize_dir_str(entry, windows) == exe_norm {
                return true;
            }
            if let Some(ref want) = exe_canon
                && let Ok(found) = dunce::canonicalize(Path::new(entry))
            {
                return &found == want;
            }
            false
        });

    if on_path {
        Check {
            id: "path".to_owned(),
            group: CheckGroup::Setup,
            name: "executable on PATH".to_owned(),
            ok: true,
            warning: false,
            detail: format!("{} is on PATH for login shells.", exe_dir.display()),
            hint: None,
            data: None,
            fix: None,
        }
    } else {
        Check {
            id: "path".to_owned(),
            group: CheckGroup::Setup,
            name: "executable on PATH".to_owned(),
            ok: true,
            warning: true,
            detail: format!("{} is not on PATH for login shells.", exe_dir.display()),
            hint: Some(path_hint(exe_dir, windows, shell)),
            data: None,
            fix: None,
        }
    }
}

fn normalize_dir_str(raw: &str, windows: bool) -> String {
    let trimmed = raw.trim();
    if windows {
        let unified = trimmed.replace('/', "\\");
        let stripped = unified.trim_end_matches('\\');
        // Keep drive roots such as `C:\` distinct from bare `C:`.
        let kept = if stripped.len() == 2 && stripped.ends_with(':') {
            format!("{stripped}\\")
        } else {
            stripped.to_owned()
        };
        kept.to_ascii_lowercase()
    } else {
        let stripped = trimmed.trim_end_matches('/');
        if stripped.is_empty() && !trimmed.is_empty() {
            "/".to_owned()
        } else {
            stripped.to_owned()
        }
    }
}

fn path_hint(exe_dir: &Path, windows: bool, shell: Option<&str>) -> String {
    let dir = exe_dir.display();
    if windows {
        return format!(
            "Add {dir} to your User or System PATH environment variable so shells and ssh sessions find `legion`."
        );
    }
    let shell_name = shell
        .map(Path::new)
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .unwrap_or("sh");
    let line = match shell_name {
        "fish" => format!("Run `fish_add_path {dir}` once"),
        "csh" | "tcsh" => format!("Add `setenv PATH \"{dir}:$PATH\"` to ~/.cshrc"),
        _ => format!("Add `export PATH=\"{dir}:$PATH\"` to your login shell profile"),
    };
    format!("{line} (or install legion in a directory already on PATH such as ~/.local/bin).")
}

/// Extracts the `$PATH` payload between [`PATH_MARKER`] sentinels from a login-shell probe.
pub fn extract_login_path(stdout: &str) -> Option<&str> {
    let (_, after_start) = stdout.split_once(PATH_MARKER)?;
    let (payload, _) = after_start.split_once(PATH_MARKER)?;
    Some(payload)
}

async fn query_login_shell_path(ctx: &Ctx) -> Option<String> {
    if cfg!(windows) {
        return std::env::var("PATH").ok();
    }

    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".to_owned());
    query_login_shell_path_with_shell(ctx.cancel_token().child_token(), &shell)
        .await
        .or_else(|| std::env::var("PATH").ok())
}

/// The program and arguments that print `$PATH` the way the user's shell sets it up.
///
/// csh and tcsh take `-l` only as their sole flag, so they run with `-c` alone: that still reads
/// `~/.cshrc` (or `~/.tcshrc`), where csh users set `PATH`, and it is how sshd runs a command.
fn login_path_probe(shell: &str) -> (&str, Vec<String>) {
    let shell_name = Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sh");
    let posix_print = format!("printf '{PATH_MARKER}%s{PATH_MARKER}' \"$PATH\"");
    match shell_name {
        "fish" => (
            shell,
            vec![
                "-l".to_owned(),
                "-c".to_owned(),
                format!("printf '{PATH_MARKER}%s{PATH_MARKER}' (string join : $PATH)"),
            ],
        ),
        "csh" | "tcsh" => (shell, vec!["-c".to_owned(), posix_print]),
        _ => (shell, vec!["-l".to_owned(), "-c".to_owned(), posix_print]),
    }
}

async fn query_login_shell_path_with_shell(
    cancel: legion_core::CancellationToken,
    shell: &str,
) -> Option<String> {
    let (program, args) = login_path_probe(shell);
    let spec = CommandSpec::argv(program, args);
    let options = RunOptions::new(spec)
        .c_locale()
        .timeout(PROBE_TIMEOUT)
        .cancel(cancel);
    if let Ok(output) = run(options).await
        && output.success()
        && let Some(extracted) = extract_login_path(&output.stdout.text)
    {
        return Some(extracted.to_owned());
    }
    None
}

/// Parses `loginctl show-user --property=Linger` output (`Linger=yes`, `Linger=no`, `yes`, `no`).
pub fn parse_linger_output(stdout: &str) -> Option<bool> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        let value = trimmed.strip_prefix("Linger=").unwrap_or(trimmed);
        match value {
            "yes" => return Some(true),
            "no" => return Some(false),
            _ => {}
        }
    }
    None
}

/// Evaluates Linux systemd user lingering status and builds the check with the exact enable command.
pub fn check_linux_lingering(linger_enabled: Option<bool>, username: Option<&str>) -> Check {
    let user_label = username.filter(|u| !u.is_empty()).unwrap_or("<user>");
    let enable_cmd = format!("sudo loginctl enable-linger {user_label}");
    match linger_enabled {
        Some(true) => Check {
            id: "linger".to_owned(),
            group: CheckGroup::Setup,
            name: "systemd lingering".to_owned(),
            ok: true,
            warning: false,
            detail: format!(
                "Systemd user lingering is enabled for {user_label}, so background jobs survive logout."
            ),
            hint: None,
            data: None,
            fix: None,
        },
        Some(false) => Check {
            id: "linger".to_owned(),
            group: CheckGroup::Setup,
            name: "systemd lingering".to_owned(),
            ok: true,
            warning: true,
            detail: format!(
                "Systemd user lingering is disabled for {user_label}; without it, background jobs may not survive logout."
            ),
            hint: Some(format!("Enable lingering with `{enable_cmd}`.")),
            data: None,
            fix: None,
        },
        None => Check {
            id: "linger".to_owned(),
            group: CheckGroup::Setup,
            name: "systemd lingering".to_owned(),
            ok: true,
            warning: true,
            detail: "Could not check whether systemd user lingering is enabled; without it, background jobs may not survive logout.".to_owned(),
            hint: Some(format!("On a systemd host, enable lingering with `{enable_cmd}`.")),
            data: None,
            fix: None,
        },
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn query_linux_lingering_bounded(
    ctx: &Ctx,
    timeout: Duration,
) -> (Option<bool>, Option<String>) {
    let username = std::env::var("USER")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("LOGNAME").ok().filter(|s| !s.is_empty()));

    if let Some(ref user) = username
        && Path::new("/var/lib/systemd/linger").join(user).is_file()
    {
        return (Some(true), username);
    }

    let mut args = vec!["show-user".to_owned()];
    if let Some(ref user) = username {
        args.push(user.clone());
    }
    args.push("--property=Linger".to_owned());

    let options = RunOptions::new(CommandSpec::argv("loginctl", args))
        .c_locale()
        .timeout(timeout)
        .cancel(ctx.cancel_token().child_token());
    let enabled = match run(options).await {
        Ok(output) if output.success() => parse_linger_output(&output.stdout.text),
        _ => None,
    };
    (enabled, username)
}

/// Checks whether the `ssh` client is available on `PATH`.
pub fn check_ssh_on_path(found: Option<&Path>) -> Check {
    match found {
        Some(path) => Check {
            id: "ssh".to_owned(),
            group: CheckGroup::Setup,
            name: "ssh".to_owned(),
            ok: true,
            warning: false,
            detail: format!("ssh found at {}.", path.display()),
            hint: None,
            data: None,
            fix: None,
        },
        None => Check {
            id: "ssh".to_owned(),
            group: CheckGroup::Setup,
            name: "ssh".to_owned(),
            ok: true,
            warning: true,
            detail: "ssh was not found on PATH.".to_owned(),
            hint: Some(
                "Install an OpenSSH client and ensure `ssh` is on PATH so Legion can reach remote machines."
                    .to_owned(),
            ),
            data: None,
            fix: None,
        },
    }
}

/// Checks whether any role other than `owner` in `policy.toml` allows any live `Effect::Exec` tool
/// (built-in or extension) from `specs`, naming the matching tools (bounded per role).
pub fn check_policy_exec_roles(policy: &Policy, specs: &[ToolSpec]) -> Check {
    let mut exec_specs: Vec<&ToolSpec> = specs
        .iter()
        .filter(|spec| spec.effect == Effect::Exec)
        .collect();
    exec_specs.sort_by(|a, b| a.name.cmp(&b.name));
    exec_specs.dedup_by(|a, b| a.name == b.name);

    let mut flagged: Vec<String> = Vec::new();
    for (name, role) in &policy.roles {
        if name.as_str() == OWNER {
            continue;
        }
        let matched: Vec<&str> = exec_specs
            .iter()
            .filter(|spec| {
                !role.deny.iter().any(|rule| rule.matches(spec))
                    && role.allow.iter().any(|rule| rule.matches(spec))
            })
            .map(|spec| spec.name.as_str())
            .collect();
        if !matched.is_empty() {
            flagged.push(format!("{name} ({})", format_bounded_tools(&matched)));
        } else if exec_specs.is_empty() && role_allows_exec_effect_broadly(role) {
            flagged.push(format!("{name} (effect:exec)"));
        }
    }

    if flagged.is_empty() {
        Check {
            id: "policy.exec".to_owned(),
            group: CheckGroup::Setup,
            name: "policy exec roles".to_owned(),
            ok: true,
            warning: false,
            detail: "No non-owner role allows any `exec` tool.".to_owned(),
            hint: None,
            data: None,
            fix: None,
        }
    } else {
        Check {
            id: "policy.exec".to_owned(),
            group: CheckGroup::Setup,
            name: "policy exec roles".to_owned(),
            ok: true,
            warning: true,
            detail: format!(
                "Role(s) {} allow `exec` tools. Any role with `exec` is as strong as the account, admin included: a command can read, write, and start anything the operating system lets the user do, and neither `paths` nor denying `effect:admin` contains it.",
                flagged.join("; ")
            ),
            hint: Some(
                "Only assign roles with `exec` to principals you trust with the whole account. A role that needs a real boundary must omit `exec` (for example, `observer` or `editor`)."
                    .to_owned(),
            ),
            data: None,
            fix: None,
        }
    }
}

fn format_bounded_tools(tools: &[&str]) -> String {
    if tools.len() <= MAX_NAMED_EXEC_TOOLS {
        tools.join(", ")
    } else {
        let shown = tools[..MAX_NAMED_EXEC_TOOLS].join(", ");
        let extra = tools.len() - MAX_NAMED_EXEC_TOOLS;
        format!("{shown}, and {extra} more")
    }
}

fn role_allows_exec_effect_broadly(role: &Role) -> bool {
    let probe = ToolSpec {
        name: "exec.run".to_owned(),
        description: String::new(),
        effect: Effect::Exec,
        input_schema: json!({"type": "object"}),
    };
    !role.deny.iter().any(|rule| rule.matches(&probe))
        && role.allow.iter().any(|rule| rule.matches(&probe))
}

fn is_unreachable_warning(error: Option<&ErrorBody>) -> bool {
    match error {
        None => true,
        Some(err) => match err.code {
            ErrorCode::Unreachable | ErrorCode::Timeout => {
                let non_protocol = err
                    .details
                    .as_ref()
                    .and_then(|d| d.get("reason"))
                    .and_then(|v| v.as_str())
                    == Some("non_protocol_output")
                    || err.message.contains("non-protocol lines")
                    || err.message.contains("hello reply was invalid");
                !non_protocol
            }
            _ => false,
        },
    }
}

fn read_fleet_machine_names(fleet_path: &Path) -> Vec<String> {
    let Ok(Some(bytes)) = legion_core::config::read_regular_file(fleet_path) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    let Some(machines) = doc.get("machines").and_then(toml_edit::Item::as_table) else {
        return Vec::new();
    };
    let mut names: Vec<String> = machines.iter().map(|(k, _)| k.to_owned()).collect();
    names.sort();
    names
}

/// Builds a `meta.doctor` warning when `fleet.toml` lists machines but does not include this
/// node's own name — which happens when a machine's host-derived or explicit name differs from
/// its fleet name, causing it to treat its own fleet entry as a remote peer.
pub fn check_self_in_fleet(
    here: &str,
    name_explicit: Option<bool>,
    fleet_machines: &[String],
) -> Option<Check> {
    if fleet_machines.is_empty() || fleet_machines.iter().any(|name| name == here) {
        return None;
    }
    let origin = match name_explicit {
        Some(true) => "set explicitly in node.toml",
        Some(false) => "derived from the host name; no explicit name in node.toml",
        None => "fallback host name",
    };
    let hint = match name_explicit {
        Some(false) => format!(
            "If one of those entries is this machine, run `legion fleet.sync direction=push` from another machine or set `name = \"<fleet name>\"` in node.toml; otherwise add `[machines.{here}]` to fleet.toml."
        ),
        _ => format!(
            "If one of those entries is this machine, set `name = \"<fleet name>\"` in node.toml (or rename the entry in fleet.toml); otherwise add `[machines.{here}]` to fleet.toml."
        ),
    };
    Some(Check {
        id: "fleet.self".to_owned(),
        group: CheckGroup::Setup,
        name: "node name in fleet".to_owned(),
        ok: true,
        warning: true,
        detail: format!(
            "This node calls itself {here} ({origin}), which is not listed in fleet.toml (fleet.toml lists: {}).",
            fleet_machines.join(", ")
        ),
        hint: Some(hint),
        data: None,
        fix: None,
    })
}

/// Converts `fleet.ping` outcomes into one `meta.doctor` check per machine.
///
/// A machine that simply does not answer (unreachable or timed out) or answers under a different
/// node name becomes a warning (`ok: true`, `warning: true`); protocol mismatches, unparseable
/// replies, and local configuration errors remain failures (`ok: false`).
pub fn fleet_ping_checks(results: &[FleetPingEntry]) -> Vec<Check> {
    results
        .iter()
        .map(|entry| {
            let id = format!("fleet.ping.{}", entry.machine);
            let name = format!("fleet: {}", entry.machine);
            if entry.reachable {
                let node = entry.node.as_deref().unwrap_or(&entry.machine);
                let version = entry.version.as_deref().unwrap_or("unknown");
                if node != entry.machine {
                    let detail = match entry.latency_ms {
                        Some(ms) => format!(
                            "{} calls itself {node} (v{version}, {ms} ms).",
                            entry.machine
                        ),
                        None => format!("{} calls itself {node} (v{version}).", entry.machine),
                    };
                    return Check {
                        id,
                        group: CheckGroup::Fleet,
                        name,
                        ok: true,
                        warning: true,
                        detail,
                        hint: Some(format!(
                            "Run `legion fleet.sync direction=push machines='[\"{}\"]'` to set its name, or set `name = \"{}\"` in its node.toml.",
                            entry.machine, entry.machine
                        )),
                        data: None,
                        fix: None,
                    };
                }
                let detail = match entry.latency_ms {
                    Some(ms) => format!("Answered as {node} (v{version}, {ms} ms)."),
                    None => format!("Answered as {node} (v{version})."),
                };
                Check {
                    id,
                    group: CheckGroup::Fleet,
                    name,
                    ok: true,
                    warning: false,
                    detail,
                    hint: None,
                    data: None,
                    fix: None,
                }
            } else if is_unreachable_warning(entry.error.as_ref()) {
                let default_hint = format!(
                    "If {} should be online, check ssh connectivity and that `legion` is installed on it.",
                    entry.machine
                );
                let (detail, hint) = match &entry.error {
                    Some(err) => (
                        format!(
                            "{} did not answer (it may simply be off): {}",
                            entry.machine, err.message
                        ),
                        err.hint.clone().or(Some(default_hint)),
                    ),
                    None => (
                        format!("{} did not answer (it may simply be off).", entry.machine),
                        Some(default_hint),
                    ),
                };
                Check {
                    id,
                    group: CheckGroup::Fleet,
                    name,
                    ok: true,
                    warning: true,
                    detail,
                    hint,
                    data: None,
                    fix: None,
                }
            } else {
                let (detail, hint) = match &entry.error {
                    Some(err) => (err.message.clone(), err.hint.clone()),
                    None => (
                        format!("{} returned an unexpected error.", entry.machine),
                        None,
                    ),
                };
                Check {
                    id,
                    group: CheckGroup::Fleet,
                    name,
                    ok: false,
                    warning: false,
                    detail,
                    hint,
                    data: None,
                    fix: None,
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use legion_core::config::parse;
    use legion_core::proto::ErrorCode;

    use super::*;

    #[test]
    fn rules_of_the_policy_that_cannot_be_read_are_a_warning_that_says_what_each_costs() {
        let policy =
            |text: &str| parse::<Policy>(Path::new("policy.toml"), text.as_bytes()).unwrap();
        let known = policy("[roles.observer]\nallow = [\"effect:read\"]\ndeny = [\"audit.*\"]\n");
        assert_eq!(check_policy_unread_rules(&known), None);
        assert_eq!(check_policy_unread_rules(&Policy::default()), None);

        let check = check_policy_unread_rules(&policy(
            "[roles.observer]\nallow = [\"effect:read\", \"effect:future\"]\n\
             [roles.operator]\nallow = [\"*\"]\ndeny = [\"tag:secret\"]\n",
        ))
        .unwrap();
        assert_eq!(check.id, "policy.unread");
        // A warning: the node works, and what it refuses it refuses on purpose.
        assert!(check.ok && check.warning);
        for part in [
            "allow rule \"effect:future\" of the role observer, so it grants nothing",
            "deny rule \"tag:secret\" of the role operator, so the role operator is refused as a whole",
        ] {
            assert!(check.detail.contains(part), "{}", check.detail);
        }
        assert!(check.hint.unwrap().contains("Update legion"));

        let many: Vec<String> = (0..20).map(|n| format!("\"effect:future{n}\"")).collect();
        let check = check_policy_unread_rules(&policy(&format!(
            "[roles.x]\nallow = [{}]\n",
            many.join(", ")
        )))
        .unwrap();
        assert!(check.detail.ends_with("; and 12 more."), "{}", check.detail);
    }

    #[test]
    fn a_pending_power_action_is_a_warning_that_names_power_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let paths = legion_core::Paths::under(dir.path());
        let power = crate::power::pending::dir(&paths);
        assert!(crate::power::pending::pending(&paths, Some("boot-1")).is_none());
        let record = crate::power::pending::Pending {
            id: "a1".to_owned(),
            action: crate::power::plan::Action::Restart,
            into: Some("windows".to_owned()),
            argv: vec![
                "shutdown".to_owned(),
                "/r".to_owned(),
                "/t".to_owned(),
                "600".to_owned(),
            ],
            delay_s: 600,
            hold_s: 0,
            since: crate::power::pending::now(),
            boot_id: Some("boot-1".to_owned()),
            runner: false,
            taken: None,
            disarm: None,
            abandoned: false,
            fired: None,
            force: false,
            config_dir: None,
            readback: None,
        };
        crate::power::pending::write_pending(&power, &record).unwrap();
        let pending = crate::power::pending::pending(&paths, Some("boot-1")).unwrap();
        let check = check_pending_power(&pending);
        assert!(check.ok && check.warning);
        assert!(
            check
                .detail
                .starts_with("A restart into windows handed over at")
                && check.detail.contains(", due at "),
            "{}",
            check.detail
        );
        assert!(check.hint.unwrap().contains("power.cancel"));
    }

    #[test]
    fn executable_on_path_checks_unix_and_windows_paths() {
        let on_unix = check_executable_on_path(
            Some(Path::new("/home/me/.local/share/legion")),
            Some("/usr/bin:/home/me/.local/share/legion/:/bin"),
            false,
            None,
        );
        assert!(on_unix.ok && !on_unix.warning && on_unix.hint.is_none());

        let missing_unix = check_executable_on_path(
            Some(Path::new("/home/me/.local/share/legion")),
            Some("/usr/bin:/bin"),
            false,
            None,
        );
        assert!(missing_unix.ok && missing_unix.warning);
        assert!(
            missing_unix
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("/home/me/.local/share/legion"))
        );

        let on_windows = check_executable_on_path(
            Some(Path::new(r"C:\Users\me\AppData\Local\legion")),
            Some(r"C:\Windows\System32;c:\users\me\appdata\local\legion\"),
            true,
            None,
        );
        assert!(on_windows.ok && !on_windows.warning);

        let missing_windows = check_executable_on_path(
            Some(Path::new(r"C:\Users\me\legion")),
            Some(r"C:\Windows\System32"),
            true,
            None,
        );
        assert!(missing_windows.ok && missing_windows.warning && missing_windows.hint.is_some());

        assert_eq!(
            extract_login_path(
                "MOTD banner\n__LEGION_LOGIN_PATH__/usr/bin:/bin__LEGION_LOGIN_PATH__\n"
            ),
            Some("/usr/bin:/bin")
        );
        assert_eq!(extract_login_path("no markers here"), None);

        let hint_for = |shell| {
            check_executable_on_path(
                Some(Path::new("/opt/legion")),
                Some("/usr/bin"),
                false,
                Some(shell),
            )
            .hint
            .unwrap()
        };
        assert!(hint_for("/bin/tcsh").contains("setenv PATH \"/opt/legion:$PATH\"` to ~/.cshrc"));
        assert!(hint_for("/usr/bin/fish").contains("fish_add_path /opt/legion"));
        assert!(hint_for("/bin/zsh").contains("export PATH=\"/opt/legion:$PATH\""));
    }

    #[test]
    fn linux_lingering_check_parses_output_and_gives_exact_enable_command() {
        assert_eq!(parse_linger_output("Linger=yes\n"), Some(true));
        assert_eq!(parse_linger_output("Linger=no\n"), Some(false));
        assert_eq!(parse_linger_output(""), None);

        let enabled = check_linux_lingering(Some(true), Some("me"));
        assert!(enabled.ok && !enabled.warning && enabled.hint.is_none());

        let disabled = check_linux_lingering(Some(false), Some("me"));
        assert!(disabled.ok && disabled.warning);
        assert!(disabled.detail.contains("survive logout"));
        assert!(
            disabled
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("sudo loginctl enable-linger me"))
        );

        let unknown = check_linux_lingering(None, None);
        assert!(unknown.ok && unknown.warning);
        assert!(
            unknown
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("sudo loginctl enable-linger <user>"))
        );
    }

    #[test]
    fn ssh_check_reports_present_and_missing() {
        let present = check_ssh_on_path(Some(Path::new("/usr/bin/ssh")));
        assert!(present.ok && !present.warning && present.hint.is_none());

        let missing = check_ssh_on_path(None);
        assert!(missing.ok && missing.warning && missing.hint.is_some());
    }

    #[test]
    fn picture_previews_check_names_formats_ffmpeg_and_the_sandbox() {
        let full = check_picture_previews(true, Some(Path::new("/usr/bin/ffmpeg")));
        assert!(full.ok && !full.warning && full.hint.is_none());
        for format in [
            "HEIC/HEIF",
            "TIFF",
            "DNG",
            "CR3",
            "RAF",
            "/usr/bin/ffmpeg",
            "AVIF",
        ] {
            assert!(full.detail.contains(format), "{format}: {}", full.detail);
        }

        let no_ffmpeg = check_picture_previews(true, None);
        assert!(no_ffmpeg.ok && !no_ffmpeg.warning);
        assert!(no_ffmpeg.detail.contains("ffmpeg is not on PATH"));
        assert!(no_ffmpeg.hint.is_some_and(|h| h.contains("ffmpeg")));

        assert!(
            full.detail
                .contains("ffmpeg at /usr/bin/ffmpeg, which runs outside the decode worker"),
            "{}",
            full.detail
        );

        let no_sandbox = check_picture_previews(false, Some(Path::new("/usr/bin/ffmpeg")));
        assert!(no_sandbox.ok && no_sandbox.warning);
        assert!(no_sandbox.detail.contains("generic icons"));
        assert!(
            no_sandbox.detail.contains("outside the decode worker"),
            "videos do not depend on the decode worker: {}",
            no_sandbox.detail
        );
    }

    #[test]
    fn policy_exec_roles_warns_against_every_live_exec_spec_with_bounded_tool_list() {
        let make_spec = |name: &str, effect: Effect| ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            effect,
            input_schema: json!({"type": "object"}),
        };
        let live_specs = vec![
            make_spec("fs.read", Effect::Read),
            make_spec("exec.run", Effect::Exec),
            make_spec("job.start", Effect::Exec),
            make_spec("job.cancel", Effect::Exec),
            make_spec("proj.pull", Effect::Exec),
            make_spec("proj.run", Effect::Exec),
            make_spec("svc.restart", Effect::Exec),
            make_spec("ops.deploy", Effect::Exec),
            make_spec("ops.info", Effect::Read),
        ];

        let safe = parse::<Policy>(
            Path::new("policy.toml"),
            b"[roles.writer]\nallow = [\"effect:read\", \"effect:write\", \"ops.info\"]\npaths = [\"~/projects/**\"]\n",
        )
        .unwrap();
        let safe_check = check_policy_exec_roles(&safe, &live_specs);
        assert!(safe_check.ok && !safe_check.warning && safe_check.hint.is_none());

        // Built-in owner alone never triggers a warning.
        let owner_only = Policy::default();
        let owner_check = check_policy_exec_roles(&owner_only, &live_specs);
        assert!(owner_check.ok && !owner_check.warning && owner_check.hint.is_none());

        // Role allowing `proj.pull` by exact name and role matching an exec extension by glob
        // (`ops.*`) are both caught and name the matching tools; broad roles bound the tool list.
        let policy = parse::<Policy>(
            Path::new("policy.toml"),
            b"\
[roles.puller]
allow = [\"proj.pull\"]

[roles.deployer]
allow = [\"ops.*\"]

[roles.operator]
allow = [\"effect:read\", \"effect:write\", \"effect:exec\", \"effect:destroy\"]
deny = [\"effect:power\", \"effect:admin\"]
",
        )
        .unwrap();
        let warn = check_policy_exec_roles(&policy, &live_specs);
        assert!(warn.ok && warn.warning);
        assert!(
            warn.detail.contains("puller (proj.pull)"),
            "{}",
            warn.detail
        );
        assert!(
            warn.detail.contains("deployer (ops.deploy)"),
            "{}",
            warn.detail
        );
        assert!(
            warn.detail.contains("operator (") && warn.detail.contains("and 2 more)"),
            "{}",
            warn.detail
        );
        assert!(
            warn.detail
                .contains("as strong as the account, admin included")
        );
        assert!(warn.hint.is_some());
    }

    #[test]
    fn fleet_ping_checks_maps_reachable_unreachable_and_protocol_failures() {
        let checks = fleet_ping_checks(&[
            FleetPingEntry {
                machine: "pi".to_owned(),
                reachable: true,
                node: Some("pi".to_owned()),
                version: Some("0.1.0".to_owned()),
                latency_ms: Some(12),
                error: None,
            },
            FleetPingEntry {
                machine: "tower".to_owned(),
                reachable: false,
                node: None,
                version: None,
                latency_ms: None,
                error: Some(
                    ErrorBody::new(ErrorCode::Unreachable, "tower did not answer.")
                        .with_hint("Check ssh tower."),
                ),
            },
            FleetPingEntry {
                machine: "laptop".to_owned(),
                reachable: false,
                node: None,
                version: None,
                latency_ms: None,
                error: Some(ErrorBody::new(
                    ErrorCode::Timeout,
                    "Timed out waiting for laptop after 5s.",
                )),
            },
            FleetPingEntry {
                machine: "oldbox".to_owned(),
                reachable: false,
                node: None,
                version: None,
                latency_ms: None,
                error: Some(ErrorBody::new(
                    ErrorCode::Unsupported,
                    "oldbox speaks protocol 99, and this node speaks protocol 1.",
                )),
            },
            FleetPingEntry {
                machine: "garbled".to_owned(),
                reachable: false,
                node: None,
                version: None,
                latency_ms: None,
                error: Some(ErrorBody::new(
                    ErrorCode::Failed,
                    "Could not open a legion session on garbled: hello reply was invalid (missing field).",
                )),
            },
            FleetPingEntry {
                machine: "noisy".to_owned(),
                reachable: false,
                node: None,
                version: None,
                latency_ms: None,
                error: Some(
                    ErrorBody::new(
                        ErrorCode::Unreachable,
                        "Could not open a legion session on noisy: received 200 non-protocol lines (4096 bytes) before hello.",
                    )
                    .with_details(json!({"reason": "non_protocol_output"})),
                ),
            },
        ]);
        assert_eq!(checks.len(), 6);
        assert_eq!(checks[0].name, "fleet: pi");
        assert!(checks[0].ok && !checks[0].warning);
        assert!(checks[0].detail.contains("12 ms"));

        // Unreachable and timed-out machines are warnings (`ok: true`, `warning: true`).
        assert_eq!(checks[1].name, "fleet: tower");
        assert!(checks[1].ok && checks[1].warning);
        assert!(checks[1].detail.contains("tower") && checks[1].detail.contains("off"));
        assert_eq!(checks[1].hint.as_deref(), Some("Check ssh tower."));

        assert_eq!(checks[2].name, "fleet: laptop");
        assert!(checks[2].ok && checks[2].warning);
        assert!(checks[2].detail.contains("laptop") && checks[2].detail.contains("off"));

        // Protocol mismatch and unparseable replies stay failures (`ok: false`).
        assert_eq!(checks[3].name, "fleet: oldbox");
        assert!(!checks[3].ok && !checks[3].warning);
        assert!(checks[3].detail.contains("protocol 99"));

        assert_eq!(checks[4].name, "fleet: garbled");
        assert!(!checks[4].ok && !checks[4].warning);
        assert!(checks[4].detail.contains("hello reply was invalid"));

        assert_eq!(checks[5].name, "fleet: noisy");
        assert!(!checks[5].ok && !checks[5].warning);
        assert!(checks[5].detail.contains("non-protocol lines"));
    }

    #[test]
    fn installation_check_reports_standalone_and_package_managers() {
        let standalone = check_installation(Some(Path::new("/home/me/.local/bin/legion")), None);
        assert_eq!(standalone.name, "installation");
        assert!(standalone.ok && !standalone.warning && standalone.hint.is_none());
        assert!(standalone.detail.contains("standalone"));

        let deb = check_installation(
            Some(Path::new("/usr/bin/legion")),
            Some(&PackageManager::Deb),
        );
        assert!(deb.ok && !deb.warning);
        assert!(deb.detail.contains("deb (apt)"));
        assert!(deb.detail.contains("meta.update is disabled"));

        let pacman = check_installation(
            Some(Path::new("/usr/bin/legion")),
            Some(&PackageManager::Pacman),
        );
        assert!(pacman.ok && !pacman.warning);
        assert!(pacman.detail.contains("pacman"));
    }

    #[test]
    fn orphaned_device_lines_check_warns_only_when_present() {
        assert!(check_orphaned_device_lines(&[]).is_none());

        let check = check_orphaned_device_lines(&[OrphanedDeviceLine {
            kind: "device",
            label: "old-phone".to_owned(),
            home: "/home/me/deleted-legion".to_owned(),
        }])
        .unwrap();
        assert_eq!(check.name, "orphaned device keys");
        assert!(check.ok && check.warning);
        assert!(check.detail.contains("old-phone"));
        assert!(check.detail.contains("/home/me/deleted-legion"));
        assert!(
            check
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("foreign=true")),
            "{:?}",
            check.hint
        );
    }

    #[test]
    fn fleet_device_drift_warns_for_drifted_reachable_peers_only() {
        let mut results: BTreeMap<String, BTreeMap<String, FleetDeviceSyncEntry>> = BTreeMap::new();
        results.insert(
            "pi".to_owned(),
            BTreeMap::from([(
                "devices.toml".to_owned(),
                FleetDeviceSyncEntry {
                    status: "same".to_owned(),
                    error: None,
                },
            )]),
        );
        results.insert(
            "offline".to_owned(),
            BTreeMap::from([(
                "devices.toml".to_owned(),
                FleetDeviceSyncEntry {
                    status: "error".to_owned(),
                    error: Some(ErrorBody::new(
                        ErrorCode::Unreachable,
                        "offline did not answer.",
                    )),
                },
            )]),
        );
        assert!(check_fleet_device_drift(&results).is_none());

        results.insert(
            "tower".to_owned(),
            BTreeMap::from([(
                "devices.toml".to_owned(),
                FleetDeviceSyncEntry {
                    status: "both".to_owned(),
                    error: None,
                },
            )]),
        );
        let warn = check_fleet_device_drift(&results).unwrap();
        assert_eq!(warn.name, "fleet devices");
        assert!(warn.ok && warn.warning);
        assert!(warn.detail.contains("tower"), "{}", warn.detail);
        assert!(!warn.detail.contains("offline"), "{}", warn.detail);
        assert!(!warn.detail.contains("pi"), "{}", warn.detail);
        assert!(
            warn.hint.as_deref().is_some_and(
                |h| h.contains("direction=push") && h.contains("direction=pull from=tower")
            ),
            "{:?}",
            warn.hint
        );

        // Denied `config.read` must NEVER be reported as drift.
        let mut denied_only: BTreeMap<String, BTreeMap<String, FleetDeviceSyncEntry>> =
            BTreeMap::new();
        denied_only.insert(
            "secret-box".to_owned(),
            BTreeMap::from([(
                "devices.toml".to_owned(),
                FleetDeviceSyncEntry {
                    status: "error".to_owned(),
                    error: Some(ErrorBody::new(
                        ErrorCode::Denied,
                        "observer may not use config.read",
                    )),
                },
            )]),
        );
        assert!(
            check_fleet_device_drift(&denied_only).is_none(),
            "Denied config.read must not be reported as drift"
        );
    }

    #[test]
    fn self_in_fleet_warns_only_when_fleet_lists_other_machines_without_this_node() {
        assert!(check_self_in_fleet("studio", Some(true), &[]).is_none());
        assert!(
            check_self_in_fleet(
                "studio",
                Some(true),
                &["studio".to_owned(), "tower".to_owned()]
            )
            .is_none()
        );

        let host_derived = check_self_in_fleet(
            "someones-laptop",
            Some(false),
            &["studio".to_owned(), "tower".to_owned()],
        )
        .unwrap();
        assert_eq!(host_derived.name, "node name in fleet");
        assert!(host_derived.ok && host_derived.warning);
        assert!(host_derived.detail.contains("someones-laptop"));
        assert!(host_derived.detail.contains("studio, tower"));
        assert!(host_derived.detail.contains("host name"));
        assert!(
            host_derived
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("fleet.sync"))
        );

        let explicit = check_self_in_fleet("other", Some(true), &["studio".to_owned()]).unwrap();
        assert!(explicit.ok && explicit.warning);
        assert!(explicit.detail.contains("explicitly in node.toml"));
        assert!(
            explicit
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("node.toml"))
        );
    }

    #[test]
    fn fleet_ping_checks_warns_when_reachable_machine_reports_different_node_name() {
        let checks = fleet_ping_checks(&[FleetPingEntry {
            machine: "studio".to_owned(),
            reachable: true,
            node: Some("someones-laptop".to_owned()),
            version: Some("0.1.0".to_owned()),
            latency_ms: Some(4),
            error: None,
        }]);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "fleet: studio");
        assert!(checks[0].ok && checks[0].warning);
        assert!(
            checks[0]
                .detail
                .contains("studio calls itself someones-laptop")
        );
        assert!(
            checks[0]
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("fleet.sync"))
        );
    }

    #[test]
    fn worker_sandbox_check_reports_complete_partial_unavailable_and_dev_override() {
        let complete = SandboxReport {
            available: true,
            complete: true,
            platform: "linux".to_owned(),
            mechanism: "seccomp-bpf+landlock".to_owned(),
            detail: "Linux decode worker sandbox active (seccomp-BPF + Landlock).".to_owned(),
            missing: None,
        };
        let ok_check = check_worker_sandbox(&complete, false);
        assert_eq!(ok_check.name, "decode worker sandbox");
        assert!(ok_check.ok && !ok_check.warning);
        assert!(ok_check.hint.is_none());

        let override_check = check_worker_sandbox(&complete, true);
        assert!(override_check.ok && override_check.warning);
        assert!(
            override_check
                .detail
                .contains("LEGION_ALLOW_UNSANDBOXED_DECODE")
        );

        let partial = SandboxReport {
            available: true,
            complete: false,
            platform: "windows".to_owned(),
            mechanism: "restricted-token+job".to_owned(),
            detail: "Windows Low-IL restricted token fallback active.".to_owned(),
            missing: Some("AppContainer".to_owned()),
        };
        let warn_check = check_worker_sandbox(&partial, false);
        assert!(warn_check.ok && warn_check.warning);
        assert!(
            warn_check
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("AppContainer"))
        );

        let unavailable = SandboxReport {
            available: false,
            complete: false,
            platform: "linux".to_owned(),
            mechanism: "none".to_owned(),
            detail: "prctl(PR_SET_SECCOMP) failed: ENOSYS".to_owned(),
            missing: Some("seccomp-bpf".to_owned()),
        };
        let fail_check = check_worker_sandbox(&unavailable, false);
        assert!(!fail_check.ok && !fail_check.warning);
        assert!(fail_check.detail.contains("seccomp-bpf"));
        assert!(fail_check.hint.is_some());
    }

    #[test]
    fn login_path_probe_runs_the_users_shell_with_flags_it_accepts() {
        let (program, args) = login_path_probe("/usr/bin/tcsh");
        assert_eq!(
            program, "/usr/bin/tcsh",
            "csh users set PATH in ~/.cshrc, which /bin/sh never reads"
        );
        assert_eq!(
            args[0], "-c",
            "csh and tcsh reject -l unless it is their only flag"
        );
        assert_eq!(args.len(), 2);
        assert_eq!(login_path_probe("/bin/csh").1.len(), 2);

        let (program, args) = login_path_probe("/bin/zsh");
        assert_eq!(
            (program, args[0].as_str(), args[1].as_str()),
            ("/bin/zsh", "-l", "-c")
        );
        let (_, args) = login_path_probe("/usr/bin/fish");
        assert!(args[2].contains("string join"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn query_login_shell_path_waits_for_slow_login_shell_past_two_seconds() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_shell = dir.path().join("slow-sh");
        std::fs::write(
            &fake_shell,
            format!(
                "#!/bin/sh\nsleep 2.3\nprintf '{PATH_MARKER}/fake/slow-login/bin{PATH_MARKER}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_shell, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A busy machine can use up what is left of the limit; only then is there another try.
        let mut got = None;
        for _ in 0..5 {
            let started = std::time::Instant::now();
            got = query_login_shell_path_with_shell(
                legion_core::CancellationToken::new(),
                &fake_shell.to_string_lossy(),
            )
            .await;
            if got.is_some() || started.elapsed() < PROBE_TIMEOUT {
                break;
            }
        }
        assert_eq!(
            got.as_deref(),
            Some("/fake/slow-login/bin"),
            "login shell taking >2s (e.g. profile init) must not time out and fall back"
        );
    }

    #[test]
    fn every_emitted_doctor_check_id_is_unique_and_matches_the_contract_snapshot() {
        use std::collections::BTreeSet;

        use super::super::health::{
            ServeUnitStatus, check_clock, check_disks, check_seal, check_serve_unit,
            check_update_store,
        };
        use super::super::{Use, config_document_id, directory_check, source_check_id};

        let dir = tempfile::tempdir().unwrap();
        let mut emitted: Vec<(String, CheckGroup)> = Vec::new();
        let record = |emitted: &mut Vec<(String, CheckGroup)>, c: Check| {
            emitted.push((c.id, c.group));
        };

        // Directory and config checks.
        record(
            &mut emitted,
            directory_check(
                "config.dir",
                "configuration directory",
                dir.path(),
                Use::Read,
            ),
        );
        record(
            &mut emitted,
            directory_check("state.dir", "state directory", dir.path(), Use::Write),
        );
        for doc in [
            "node.toml",
            "policy.toml",
            "fleet.toml",
            "devices.toml",
            "tokens.toml",
            "projects.toml",
            "favorites.toml",
        ] {
            emitted.push((config_document_id(doc), CheckGroup::Health));
        }
        emitted.push((source_check_id("tools.d"), CheckGroup::Health));

        // Pending power + device integrity health checks.
        let pending = crate::power::pending::Pending {
            id: "a1".to_owned(),
            action: crate::power::plan::Action::Restart,
            into: None,
            argv: vec![],
            delay_s: 60,
            hold_s: 0,
            since: "2026-12-04T10:00:00Z".to_owned(),
            boot_id: None,
            runner: false,
            taken: None,
            disarm: None,
            abandoned: false,
            fired: None,
            force: false,
            config_dir: None,
            readback: None,
        };
        record(&mut emitted, check_pending_power(&pending));
        for c in check_device_key_conflicts(
            &[vec![("a".to_owned(), "1".to_owned())]],
            &[("b".to_owned(), "2".to_owned())],
        ) {
            record(&mut emitted, c);
        }
        record(
            &mut emitted,
            check_quarantined_devices(&[("a".to_owned(), "1".to_owned(), "r".to_owned())]).unwrap(),
        );
        record(
            &mut emitted,
            check_immutable_conflict_devices(&[("a".to_owned(), "1".to_owned())]).unwrap(),
        );
        record(
            &mut emitted,
            check_role_conflict_devices(&[("a".to_owned(), "1".to_owned())]).unwrap(),
        );
        record(
            &mut emitted,
            check_config_rollback_failures(
                &[crate::device::registry::RollbackFailureRecord {
                    operation: "enrol".to_owned(),
                    time: "2026-12-04T10:00:00Z".to_owned(),
                    file: "policy.toml".to_owned(),
                    error: "io".to_owned(),
                }],
                Path::new("/home/me/.local/state/legion/devices-rollback-error.json"),
            )
            .unwrap(),
        );
        record(
            &mut emitted,
            check_device_principal_conflicts(&[("a".to_owned(), "1".to_owned(), "r".to_owned())])
                .unwrap(),
        );
        record(
            &mut emitted,
            check_orphaned_device_lines(&[OrphanedDeviceLine {
                kind: "device",
                label: "phone".to_owned(),
                home: "/home/me/missing".to_owned(),
            }])
            .unwrap(),
        );

        // New local health checks.
        record(&mut emitted, check_disks(&[], dir.path()));
        record(
            &mut emitted,
            check_update_store(
                dir.path(),
                0,
                None,
                None,
                &legion_update::TrustAnchors::compiled_in(),
                None,
                false,
            ),
        );
        record(&mut emitted, check_clock(Some(true)));
        record(
            &mut emitted,
            check_serve_unit(
                &ServeUnitStatus {
                    unit: "legion-serve.service".to_owned(),
                    enabled: true,
                    active: true,
                    state: "active".to_owned(),
                },
                false,
                Some(true),
                Some("me"),
                true,
            ),
        );
        record(&mut emitted, check_seal(true));

        // Setup checks.
        record(&mut emitted, check_installation(None, None));
        record(
            &mut emitted,
            check_executable_on_path(None, None, false, None),
        );
        record(&mut emitted, check_linux_lingering(Some(true), Some("me")));
        record(&mut emitted, check_ssh_on_path(None));
        record(
            &mut emitted,
            check_worker_sandbox(
                &SandboxReport {
                    available: true,
                    complete: true,
                    platform: "linux".to_owned(),
                    mechanism: "seccomp".to_owned(),
                    detail: "ok".to_owned(),
                    missing: None,
                },
                false,
            ),
        );
        record(&mut emitted, check_picture_previews(true, None));
        record(
            &mut emitted,
            check_policy_exec_roles(&Policy::default(), &[]),
        );
        let unmarked_policy = parse::<Policy>(
            Path::new("policy.toml"),
            b"[principals.\"device:phone\"]\nrole = \"owner\"\n",
        )
        .unwrap();
        record(
            &mut emitted,
            check_policy_unmarked_device_principals(&unmarked_policy).unwrap(),
        );
        record(
            &mut emitted,
            check_self_in_fleet("tower", Some(true), &["pi".to_owned()]).unwrap(),
        );

        // Fleet checks.
        for c in fleet_ping_checks(&[FleetPingEntry {
            machine: "pi".to_owned(),
            reachable: true,
            node: Some("pi".to_owned()),
            version: Some("0.1.0".to_owned()),
            latency_ms: Some(1),
            error: None,
        }]) {
            record(&mut emitted, c);
        }
        let drift = BTreeMap::from([(
            "pi".to_owned(),
            BTreeMap::from([(
                "devices.toml".to_owned(),
                FleetDeviceSyncEntry {
                    status: "changed_here".to_owned(),
                    error: None,
                },
            )]),
        )]);
        record(&mut emitted, check_fleet_device_drift(&drift).unwrap());

        // Assert uniqueness.
        let mut seen = BTreeSet::new();
        for (id, _) in &emitted {
            assert!(seen.insert(id.clone()), "duplicate doctor check id: {id}");
            assert!(
                id.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'_' | b'-')),
                "check id must be lower case dotted: {id}"
            );
        }

        // Exact snapshot of every stable check id and its group.
        let expected: Vec<(&str, CheckGroup)> = vec![
            ("config.dir", CheckGroup::Health),
            ("state.dir", CheckGroup::Health),
            ("config.node", CheckGroup::Health),
            ("config.policy", CheckGroup::Health),
            ("config.fleet", CheckGroup::Health),
            ("config.devices", CheckGroup::Health),
            ("config.tokens", CheckGroup::Health),
            ("config.projects", CheckGroup::Health),
            ("config.favorites", CheckGroup::Health),
            ("config.tools", CheckGroup::Health),
            ("power.pending", CheckGroup::Health),
            ("devices.duplicate_keys", CheckGroup::Health),
            ("devices.foreign_keys", CheckGroup::Health),
            ("devices.quarantined", CheckGroup::Health),
            ("devices.conflicts", CheckGroup::Health),
            ("devices.role_conflicts", CheckGroup::Health),
            ("devices.rollback", CheckGroup::Health),
            ("devices.principal_conflicts", CheckGroup::Health),
            ("devices.orphaned", CheckGroup::Health),
            ("disk", CheckGroup::Health),
            ("update", CheckGroup::Health),
            ("clock", CheckGroup::Health),
            ("serve", CheckGroup::Health),
            ("seal", CheckGroup::Health),
            ("install", CheckGroup::Setup),
            ("path", CheckGroup::Setup),
            ("linger", CheckGroup::Setup),
            ("ssh", CheckGroup::Setup),
            ("sandbox", CheckGroup::Setup),
            ("previews", CheckGroup::Setup),
            ("policy.exec", CheckGroup::Setup),
            ("policy.unmarked", CheckGroup::Setup),
            ("fleet.self", CheckGroup::Setup),
            ("fleet.ping.pi", CheckGroup::Fleet),
            ("fleet.devices", CheckGroup::Fleet),
        ];
        let actual: Vec<(&str, CheckGroup)> =
            emitted.iter().map(|(id, g)| (id.as_str(), *g)).collect();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn only_health_skips_setup_and_fleet_calls_and_returns_now_and_legion() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use legion_core::{BoxFuture, Call, Door, Node, Paths, Tool, ToolError};

        struct CountingTool {
            spec: ToolSpec,
            calls: Arc<AtomicUsize>,
        }

        impl Tool for CountingTool {
            fn spec(&self) -> &ToolSpec {
                &self.spec
            }
            fn call<'a>(
                &'a self,
                _ctx: &'a Ctx,
                _args: serde_json::Value,
            ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
                self.calls.fetch_add(1, Ordering::AcqRel);
                Box::pin(async { Ok(json!({ "results": [] })) })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let fleet_calls = Arc::new(AtomicUsize::new(0));
        let mut registry = crate::registry();
        for name in ["fleet.ping", "fleet.sync"] {
            registry.add(CountingTool {
                spec: ToolSpec {
                    name: name.to_owned(),
                    description: "Counting fake fleet tool.".to_owned(),
                    effect: Effect::Read,
                    input_schema: json!({"type": "object", "additionalProperties": false}),
                },
                calls: Arc::clone(&fleet_calls),
            });
        }

        let node = Node::new(
            Paths::under(dir.path()).with_home(dir.path().join("home")),
            registry,
        );

        // `only=health` (even with quick=false) must never run setup checks or fleet tools.
        let health = node
            .call(Call::new(
                Door::Cli,
                "meta.doctor",
                json!({"only": "health", "quick": false}),
            ))
            .await
            .unwrap();
        assert_eq!(
            fleet_calls.load(Ordering::Acquire),
            0,
            "only=health must never call fleet tools"
        );
        let now_str = health["now"].as_str().unwrap();
        let parsed_now: jiff::Timestamp = now_str.parse().unwrap();
        assert!(parsed_now.as_second() > 0);
        assert!(
            now_str.ends_with('Z') && now_str.contains('.'),
            "now must be RFC 3339 UTC with milliseconds: {now_str}"
        );
        assert_eq!(
            health["legion"]["sequence"],
            json!(legion_update::compiled_sequence())
        );
        assert_eq!(health["legion"]["version"], json!(legion_core::VERSION));
        assert!(health["legion"]["install"].is_string());

        let checks = health["checks"].as_array().unwrap();
        assert!(
            checks.iter().all(|c| c["group"] == json!("health")),
            "unexpected non-health check in only=health: {checks:#?}"
        );
        let ids: Vec<&str> = checks.iter().map(|c| c["id"].as_str().unwrap()).collect();
        for required in ["config.dir", "state.dir", "disk", "update", "clock", "seal"] {
            assert!(ids.contains(&required), "missing {required} in {ids:?}");
        }
        assert!(!ids.contains(&"install"));
        assert!(!ids.contains(&"path"));
        assert!(!ids.contains(&"ssh"));

        // `only=setup` runs only setup checks and makes no fleet call.
        let setup = node
            .call(Call::new(
                Door::Cli,
                "meta.doctor",
                json!({"only": "setup", "quick": false}),
            ))
            .await
            .unwrap();
        assert_eq!(fleet_calls.load(Ordering::Acquire), 0);
        let setup_checks = setup["checks"].as_array().unwrap();
        assert!(
            setup_checks.iter().all(|c| c["group"] == json!("setup")),
            "unexpected non-setup check in only=setup: {setup_checks:#?}"
        );
        let setup_ids: Vec<&str> = setup_checks
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert!(setup_ids.contains(&"install"));
        assert!(!setup_ids.contains(&"disk"));
    }

    #[test]
    fn fix_allowed_reflects_owner_operator_and_observer_grants() {
        let dir = tempfile::tempdir().unwrap();
        let paths = legion_core::Paths::under(dir.path());
        let policy = parse::<Policy>(
            Path::new("policy.toml"),
            b"\
[principals.ops]
role = \"operator\"

[principals.viewer]
role = \"observer\"

[roles.operator]
allow = [\"effect:read\", \"effect:write\", \"effect:exec\", \"effect:destroy\"]
deny = [\"effect:power\", \"effect:admin\"]

[roles.observer]
allow = [\"effect:read\"]
",
        )
        .unwrap();

        let registry = crate::registry();
        let update_spec = registry.get("meta.update").unwrap().spec();
        let start_spec = registry.get("svc.start").unwrap().spec();
        let doctor_spec = registry.get("meta.doctor").unwrap().spec();

        let owner = policy.authorize("owner", doctor_spec, &paths).unwrap();
        assert!(owner.allows(update_spec));
        assert!(owner.allows(start_spec));

        let operator = policy.authorize("ops", doctor_spec, &paths).unwrap();
        assert!(!operator.allows(update_spec));
        assert!(operator.allows(start_spec));

        let observer = policy.authorize("viewer", doctor_spec, &paths).unwrap();
        assert!(!observer.allows(update_spec));
        assert!(!observer.allows(start_spec));
    }
}

//! `job`: background commands that outlive the call, the `legion` process, and the SSH session
//! that started them.
//!
//! `job.start` writes the job record atomically under `<state dir>/jobs/<id>/`, then re-executes
//! the current binary as a detached supervisor (`legion job-supervise <id>`) via
//! `legion_os::detach::spawn_detached`. The supervisor holds an exclusive kernel file lock on
//! `<job_dir>/lock` for its entire lifetime, streams stdout and stderr to `output.log` in bounded
//! memory, and writes `exit.json` atomically when done. All read tools compute state on the fly
//! without writing to disk.

mod logs;
mod platform;
mod store;
mod supervise;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use legion_core::policy::{Grant, Policy};
use legion_core::proto::{Effect, ErrorBody, ErrorCode, EventKind, ToolSpec};
use legion_core::{
    Access, BoxFuture, Ctx, LazySpec, Paths, Registry, Tool, ToolError, input_schema, parse_args,
};
use legion_os::OsError;
use legion_os::detach::{
    DetachHandle, DetachOptions, WINDOWS_WMI_LAUNCH_DEADLINE, detached_active, spawn_detached,
    stop_detached,
};
use legion_os::lock::{FileLock, LockMode};
use legion_os::procid;
use legion_os::shell::CommandSpec;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use store::{ExclusiveJob, JobKind, JobProgress, JobState};
pub use supervise::{MARKS_START_FLAG, try_supervise_cli};

use logs::{DEFAULT_LOG_LIMIT, DEFAULT_TAIL_LINES, MAX_LOG_LIMIT, MAX_TAIL_LINES};
use store::{
    ExitOutcome, ExitRecord, JobRecord, LOCK_FILE, LOG_FILE, LaunchingState, ProgressFile,
    STARTED_FILE, StartOutcome, cancel_requested, command_summary, compare_newest_first,
    create_exit_reserve, default_job_name, derive_status_async, find_by_key, generate_job_id,
    is_decided, job_dir, jobs_dir, jobs_lock_path, load_all_records, mark_started, not_found_job,
    now_rfc3339, probe_lock, prune_retention, read_exit_record, read_job_record,
    read_progress_file, remove_exit_reserve, settle_start, start_unknown, validate_job_id,
    write_cancel_request, write_env_file, write_exit_record, write_job_record, write_progress_file,
};

/// Default and maximum `limit` for `job.list`.
const LIST_LIMIT: (u32, u32) = (50, 500);
/// Default and maximum `timeout_s` for `job.wait`.
const WAIT_TIMEOUT_S: (f64, f64) = (60.0, 3600.0);
/// Maximum bytes allowed for an idempotency `key`.
const MAX_KEY_BYTES: usize = 256;
/// Maximum time `job.start` waits for the node-wide jobs lock.
const JOBS_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum time `job.start` waits for the detached supervisor to acquire the job lock or finish.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
/// Explicit launch-state deadline window written into `job.json` before spawning the detached
/// supervisor: covers the full 60 s detached-launch budget plus supervisor startup and margin so
/// `job.status` reports `starting` and idempotency `key` retries match the in-flight launch.
const LAUNCH_DEADLINE_WINDOW: Duration =
    Duration::from_secs(WINDOWS_WMI_LAUNCH_DEADLINE.as_secs() + STARTUP_TIMEOUT.as_secs() + 10);
/// Poll interval while `job.start` waits for supervisor readiness.
const STARTUP_POLL: Duration = Duration::from_millis(20);
/// Cooperative grace period `job.cancel` gives the supervisor before escalating to `stop_detached`.
const CANCEL_GRACE: Duration = Duration::from_secs(6);
/// Poll interval during `job.cancel`.
const CANCEL_POLL: Duration = Duration::from_millis(50);
/// Settle window waiting for the kernel to release `lock` after `stop_detached`.
const LOCK_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long settling a start waits for whoever holds the job's lock to mark the job or let go.
const MARK_TIMEOUT: Duration = Duration::from_secs(1);
/// Initial and maximum poll interval for `job.wait`.
const WAIT_INITIAL_POLL: Duration = Duration::from_millis(25);
const WAIT_MAX_POLL: Duration = Duration::from_millis(100);

/// Adds the `job` tools.
pub fn register(registry: &mut Registry) {
    registry.add_fn(
        "job.start",
        Effect::Exec,
        "Start a command as a detached background job that outlives this call, this legion process, and any ssh session. Give `argv` to run a program with exact arguments or `cmd` for the platform shell (sh on Linux and macOS, PowerShell on Windows). Returns as soon as the job supervisor has the job; afterwards poll `job.logs` with `next_offset` to read output as it arrives, call `job.wait` to wait for completion, or inspect `job.status`. Pass `key` to make retries after a dropped connection idempotent: a key matches an active job or one that ran (succeeded, failed, cancelled, or interrupted mid-run); a failed start whose supervisor never took the lock, or never got to run the command, does not match and is replaced. When the launch goes wrong, `details.started` of the error is false if the job never ran and never will, and null if that is unknown: look at the job `details.id` before you start it again. Set `exclusive: true` when the job should mark this machine busy.",
        start,
    );
    registry.add_fn(
        "job.list",
        Effect::Read,
        "List background jobs recorded on this node, newest first, with their id, name, current derived state, timestamps, exit code, and command summary. Filter by `state` to find running, failed, or interrupted jobs. Any principal with the read effect sees its own jobs, and unconfined roles see every job's command and output on this node; path-confined roles see another principal's transfer job only when every path it names is inside their `paths`, and another principal's command job only when allowed `job.start` or `exec.run`. Reading never modifies job files.",
        list,
    );
    registry.add_fn(
        "job.status",
        Effect::Read,
        "Inspect one background job's full record (without environment values), current derived state, exit code or signal, duration, output size, and failure or interruption detail without modifying anything on disk. Pass an `id` from `job.start` or `job.list`; use `job.logs` to read output or `job.wait` to wait until it finishes. Jobs hidden by path confinement report `not_found`.",
        status,
    );
    registry.add_fn(
        "job.logs",
        Effect::Read,
        "Read captured stdout and stderr from a background job without loading the whole log into memory. Stdout and stderr are merged into one log: each stream stays in its own order and lines (up to 64 KiB) are written whole under one lock so the two streams never split a line mid-way, while relative order between stdout and stderr is unspecified. Pass `offset` (feeding back `next_offset` from each reply) to stream new output incrementally while the job runs, or omit `offset` to read the last `tail` lines (default 100, max 5000). Replies are capped at `limit` bytes (default 65536, max 1048576), never split a UTF-8 character, and replace invalid UTF-8 bytes. Large logs rotate once into `output.log.1` and are read across both segments transparently; `output_dropped` and `dropped_bytes` report when earlier output was discarded by rotation. Any principal with the read effect sees its own jobs, and unconfined roles see every job's command and output on this node; path-confined roles only see jobs within their scope.",
        read_logs,
    );
    registry.add_fn(
        "job.wait",
        Effect::Read,
        "Wait until a background job is no longer starting or running and return the same status object as `job.status`, plus `timed_out`. Returns as soon as the job reaches a terminal state, or returns with `timed_out: true` when `timeout_s` elapses (default 60, max 3600). Stops waiting immediately if this call is cancelled. Use this after `job.start` instead of polling `job.status` in a tight loop.",
        wait,
    );
    registry.add(JobCancelTool {
        spec: LazySpec::new(
            "job.cancel",
            Effect::Exec,
            "Stop a running background job and its entire process tree. Asks the job supervisor to terminate the command cleanly and escalates to stopping the detached process group or systemd scope if it does not finish within a short grace period; set `force: true` to stop the detached handle immediately. Returns only once the job is gone or reports any surviving process ids. Any principal with the exec effect can cancel any visible job on this node. A caller without the exec effect may still cancel a transfer job they started themselves (matched by principal, pairing id when paired, and `kind: \"transfer\"`), and nothing else. Cancelling a job that already finished is not an error and returns its final state.",
            input_schema::<CancelArgs>,
        ),
    });
}

struct JobCancelTool {
    spec: LazySpec,
}

impl Tool for JobCancelTool {
    fn spec(&self) -> &ToolSpec {
        self.spec.get()
    }

    fn name(&self) -> &str {
        self.spec.name()
    }

    fn effect(&self) -> Effect {
        self.spec.effect()
    }

    fn authorize(
        &self,
        policy: &Policy,
        principal: &str,
        pairing_id: Option<&str>,
        paths: &Paths,
        args: &Value,
    ) -> Result<Grant, ErrorBody> {
        match policy.authorize(principal, self.spec.get(), paths) {
            Ok(grant) => Ok(grant),
            Err(denied) => {
                // Only callers not explicitly denied `job.cancel` by name/glob may use the
                // narrow owner exception, and only for a `kind: "transfer"` job whose recorded
                // principal and pairing_id match the caller. Anything else returns the original
                // denial so no information leaks about other jobs or principals.
                if !policy.is_denied_by_name(principal, self.spec.name())
                    && let Some(id) = args.get("id").and_then(Value::as_str)
                    && validate_job_id(id).is_ok()
                {
                    let dir = job_dir(paths.state_dir(), id);
                    if let Ok(record) = read_job_record(&dir, id)
                        && record.kind == JobKind::Transfer
                        && record.principal == principal
                        && record.pairing_id.as_deref() == pairing_id
                    {
                        return Ok(policy.grant(principal, paths));
                    }
                }
                Err(denied)
            }
        }
    }

    fn call<'a>(&'a self, ctx: &'a Ctx, args: Value) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let parsed = parse_args::<CancelArgs>(self.spec.name(), args)?;
            let out = cancel(ctx, parsed).await?;
            serde_json::to_value(&out).map_err(|error| {
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!(
                        "job.cancel returned a result that cannot be written as JSON: {error}."
                    ),
                )
            })
        })
    }
}

/// Lists every `exclusive` background job that is currently starting or running on this node.
///
/// Used by busy checks (such as `power.*`) to see whether exclusive jobs are active. Pure read:
/// never writes or creates files under `paths.state_dir()`.
pub fn exclusive_running_jobs(paths: &Paths) -> Result<Vec<ExclusiveJob>, ErrorBody> {
    store::exclusive_running_jobs_in(paths.state_dir())
}

/// The same, for a process that knows only the state directory, such as a power action's runner.
pub(crate) fn exclusive_running_jobs_in(
    state_dir: &std::path::Path,
) -> Result<Vec<ExclusiveJob>, ErrorBody> {
    store::exclusive_running_jobs_in(state_dir)
}

/// Settles the overdue launches of `exclusive` jobs. A power action calls this right before it
/// asks whether the machine is busy, unless it is a dry run.
pub(crate) fn settle_exclusive_launches(state_dir: &std::path::Path) {
    store::settle_exclusive_launches(state_dir);
}

/// Returns the IDs of currently starting or running background jobs attributed to paired device
/// `device` (matched by `pairing_id` when known, or device name / principal for legacy records).
/// Pure read; never touches or stops any job.
pub(crate) fn running_job_ids_for_device(
    paths: &Paths,
    device: &str,
    pairing_id: Option<&str>,
    principal: &str,
) -> Vec<String> {
    store::running_job_ids_for_device_in(paths.state_dir(), device, pairing_id, principal)
}

/// Checks whether a principal calling through `ctx` is allowed to see `record`.
///
/// - A principal always sees its own jobs (matching `pairing_id` when the caller is a paired
///   device so a re-paired device with the same name never inherits its predecessor's jobs).
/// - Unconfined roles (`roots().is_none()`) see all jobs on the node.
/// - Path-confined roles see another principal's transfer job only when every path the job names
///   lies inside the caller's `paths`, and see another principal's command job only when allowed
///   `job.start` or `exec.run`.
fn can_grant_see_job(
    paths: &Paths,
    grant: &legion_core::Grant,
    pairing_id: Option<&str>,
    record: &JobRecord,
) -> bool {
    let is_own = record.principal == grant.principal()
        && match pairing_id {
            Some(pid) => record.pairing_id.as_deref() == Some(pid),
            None => true,
        };
    if is_own {
        return true;
    }
    if grant.roots().is_none() {
        return true;
    }
    match record.kind {
        JobKind::Transfer => {
            let local_paths: Vec<&str> = record
                .transfer_local_from
                .as_deref()
                .into_iter()
                .chain(record.transfer_local_to.as_deref())
                .collect();
            if record.transfer_has_remote
                || (!local_paths.is_empty() && record.transfer_paths.len() > local_paths.len())
            {
                // This node does not hold the remote machine's policy.toml, so it cannot judge
                // whether a path-confined caller is allowed to see the remote path: fail closed.
                return false;
            }
            if !local_paths.is_empty() {
                local_paths
                    .iter()
                    .all(|path| grant.check_path(path, Access::Read).is_ok())
            } else {
                !record.transfer_paths.is_empty()
                    && record
                        .transfer_paths
                        .iter()
                        .all(|path| grant.check_path(path, Access::Read).is_ok())
            }
        }
        JobKind::Exec => {
            let config = legion_core::ConfigStore::new(paths.config_dir());
            let Ok(policy) = config.get::<Policy>() else {
                return false;
            };
            policy
                .authorize_name(grant.principal(), "job.start", Some(Effect::Exec), paths)
                .is_ok()
                || policy
                    .authorize_name(grant.principal(), "exec.run", Some(Effect::Exec), paths)
                    .is_ok()
        }
    }
}

/// Checks whether a principal holding `grant` (and optional `pairing_id`) is allowed to see job
/// `job_id` on this node. Used by `stream::lock` to decide whether a busy lock may name the job
/// holding it.
pub fn can_principal_see_job(
    paths: &Paths,
    grant: &legion_core::Grant,
    pairing_id: Option<&str>,
    job_id: &str,
) -> bool {
    let dir = job_dir(paths.state_dir(), job_id);
    let Ok(record) = read_job_record(&dir, job_id) else {
        return false;
    };
    can_grant_see_job(paths, grant, pairing_id, &record)
}

fn can_see_job(ctx: &Ctx, record: &JobRecord) -> bool {
    can_grant_see_job(ctx.paths(), ctx.grant(), ctx.pairing_id(), record)
}

/// Loads live `policy.toml` and `devices.toml` from `paths` and returns whether `record` (a
/// transfer job) still holds its required device membership and policy permissions.
fn transfer_record_still_authorized(
    paths: &Paths,
    policy: &Policy,
    devices: Option<&crate::device::registry::DevicesFile>,
    record: &JobRecord,
) -> bool {
    if let Some(pid) = record.pairing_id.as_deref()
        && let Some(devices) = devices
    {
        if devices.removed.contains_key(pid) || !devices.devices.contains_key(pid) {
            return false;
        }
        if crate::device::registry::held_back_device(devices, pid).is_some() {
            return false;
        }
    }
    let Ok(grant) =
        policy.authorize_name(&record.principal, "fs.transfer", Some(Effect::Write), paths)
    else {
        return false;
    };
    if let Some(ref from_path) = record.transfer_local_from {
        if grant.check_path(from_path, Access::Read).is_err() {
            return false;
        }
        if record.transfer_move && grant.check_path(from_path, Access::Write).is_err() {
            return false;
        }
    }
    if let Some(ref to_path) = record.transfer_local_to
        && grant.check_path(to_path, Access::Write).is_err()
    {
        return false;
    }
    !(record.transfer_move
        && policy
            .authorize_name(&record.principal, "fs.remove", Some(Effect::Destroy), paths)
            .is_err())
}

fn load_live_policy_and_devices(
    paths: &Paths,
) -> Option<(Policy, Option<crate::device::registry::DevicesFile>)> {
    use legion_core::config::Document as _;
    let policy_file = paths.config_file(Policy::FILE);
    let policy = match legion_core::config::read_regular_file(&policy_file) {
        Ok(Some(bytes)) => legion_core::config::parse::<Policy>(&policy_file, &bytes).ok()?,
        Ok(None) => Policy::default(),
        Err(_) => return None,
    };
    // Fail closed if `devices.toml` exists on disk but cannot be read or parsed.
    let devices = crate::device::registry::load_devices_raw(paths).ok()?;
    Some((policy, devices))
}

/// Pause between consecutive confirmation reads before treating `policy.toml` or `devices.toml` as
/// broken or as having revoked a running transfer's permissions.
const AUTH_RECHECK_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Number of confirmation re-reads after an initial negative policy/devices check (so 3 consecutive
/// negative reads over ~400 ms are required before cancelling an active transfer).
const AUTH_RECHECK_RETRIES: usize = 2;

fn is_transfer_job_authorized_once(paths: &Paths, id: &str) -> bool {
    let dir = job_dir(paths.state_dir(), id);
    let Ok(record) = read_job_record(&dir, id) else {
        return false;
    };
    let Some((policy, devices)) = load_live_policy_and_devices(paths) else {
        return false;
    };
    transfer_record_still_authorized(paths, &policy, devices.as_ref(), &record)
}

/// Checks live `policy.toml` and `devices.toml` for a running transfer job by id.
///
/// Used periodically by the detached transfer supervisor so direct edits to `policy.toml` or
/// `devices.toml` revoke a running transfer promptly. Before treating a file as broken or as
/// having removed a right (which can happen transiently during an editor's in-place save), re-reads
/// twice after [`AUTH_RECHECK_RETRY_DELAY`] and returns `false` only if every read agrees.
pub fn is_transfer_job_authorized(paths: &Paths, id: &str) -> bool {
    is_transfer_job_authorized_with_pause(paths, id, std::thread::sleep)
}

/// Like [`is_transfer_job_authorized`], but invokes `pause` instead of sleeping so tests can
/// drive transient policy-save retries deterministically without wall-clock sleeps.
pub fn is_transfer_job_authorized_with_pause(
    paths: &Paths,
    id: &str,
    mut pause: impl FnMut(Duration),
) -> bool {
    if is_transfer_job_authorized_once(paths, id) {
        return true;
    }
    for _ in 0..AUTH_RECHECK_RETRIES {
        pause(AUTH_RECHECK_RETRY_DELAY);
        if is_transfer_job_authorized_once(paths, id) {
            return true;
        }
    }
    false
}

/// Async counterpart to [`is_transfer_job_authorized`] for callers on a Tokio runtime so the
/// confirmation pauses do not block worker threads.
pub async fn is_transfer_job_authorized_async(paths: &Paths, id: &str) -> bool {
    for attempt in 0..=AUTH_RECHECK_RETRIES {
        if attempt > 0 {
            tokio::time::sleep(AUTH_RECHECK_RETRY_DELAY).await;
        }
        let paths_clone = paths.clone();
        let id_owned = id.to_owned();
        let ok = tokio::task::spawn_blocking(move || {
            is_transfer_job_authorized_once(&paths_clone, &id_owned)
        })
        .await
        .unwrap_or(false);
        if ok {
            return true;
        }
    }
    false
}

/// Cancels every active (`starting` or `running`) `kind: "transfer"` job belonging to the given
/// paired device, returning the ids of jobs that were cancelled.
pub async fn cancel_transfer_jobs_for_device(
    paths: &Paths,
    device: &str,
    pairing_id: Option<&str>,
    principal: Option<&str>,
) -> Vec<String> {
    let state_dir = paths.state_dir().to_path_buf();
    let device_owned = device.to_owned();
    let pairing_owned = pairing_id.map(str::to_owned);
    let principal_owned = principal.map(str::to_owned);
    let Ok((records, boot)) = blocking("job.cancel", move || {
        let records = load_all_records(&state_dir)?;
        let boot = procid::boot_id().ok();
        Ok((records, boot))
    })
    .await
    else {
        return Vec::new();
    };
    let now = jiff::Timestamp::now();
    let mut cancelled = Vec::new();
    for (dir, record) in records {
        if record.kind != JobKind::Transfer {
            continue;
        }
        let matches_device = match (pairing_owned.as_deref(), record.pairing_id.as_deref()) {
            (Some(pid), Some(rec_pid)) => rec_pid == pid,
            (Some(_), None) => record.device.as_deref() == Some(device_owned.as_str()),
            (None, _) => record.device.as_deref() == Some(device_owned.as_str()),
        };
        let matches_dedicated_principal = principal_owned.as_deref().is_some_and(|p| {
            p.starts_with(crate::device::registry::DEVICE_PRINCIPAL_PREFIX) && record.principal == p
        });
        if !matches_device && !matches_dedicated_principal {
            continue;
        }
        let derived = derive_status_async(&dir, &record, boot.as_deref(), now).await;
        if !derived.state.is_active() {
            continue;
        }
        if cancel_job_internal(paths.state_dir(), &record.id, false)
            .await
            .is_ok()
        {
            cancelled.push(record.id);
        }
    }
    cancelled
}

/// Cancels every active (`starting` or `running`) `kind: "transfer"` job whose principal or paired
/// device no longer satisfies live `policy.toml` and `devices.toml`.
pub async fn cancel_revoked_transfer_jobs(
    paths: &Paths,
    principal_filter: Option<&str>,
    pairing_id_filter: Option<&str>,
) -> Vec<String> {
    let mut live_auth = None;
    for attempt in 0..=AUTH_RECHECK_RETRIES {
        if attempt > 0 {
            tokio::time::sleep(AUTH_RECHECK_RETRY_DELAY).await;
        }
        let paths_clone = paths.clone();
        let Ok(loaded) =
            tokio::task::spawn_blocking(move || load_live_policy_and_devices(&paths_clone)).await
        else {
            return Vec::new();
        };
        if loaded.is_some() {
            live_auth = loaded;
            break;
        }
    }
    let state_dir = paths.state_dir().to_path_buf();
    let Ok((records, boot)) = blocking("job.cancel", move || {
        let records = load_all_records(&state_dir)?;
        let boot = procid::boot_id().ok();
        Ok((records, boot))
    })
    .await
    else {
        return Vec::new();
    };
    let now = jiff::Timestamp::now();
    let mut cancelled = Vec::new();
    for (dir, record) in records {
        if record.kind != JobKind::Transfer {
            continue;
        }
        if let Some(p) = principal_filter
            && record.principal != p
        {
            continue;
        }
        if let Some(pid) = pairing_id_filter
            && record.pairing_id.as_deref() != Some(pid)
        {
            continue;
        }
        let derived = derive_status_async(&dir, &record, boot.as_deref(), now).await;
        if !derived.state.is_active() {
            continue;
        }
        // Fail closed when `policy.toml` or `devices.toml` cannot be parsed or read.
        let still_authorized = match live_auth.as_ref() {
            Some((policy, devices)) => {
                transfer_record_still_authorized(paths, policy, devices.as_ref(), &record)
            }
            None => false,
        };
        if !still_authorized
            && cancel_job_internal(paths.state_dir(), &record.id, false)
                .await
                .is_ok()
        {
            cancelled.push(record.id);
        }
    }
    cancelled
}

/// Parameters for creating a `kind: "transfer"` job directory under `<state_dir>/jobs/<id>/`.
#[derive(Clone, Debug)]
pub struct TransferJobSpec {
    /// Short name for the job.
    pub name: String,
    /// Human-readable title shown in `job.list` and `job.status`.
    pub title: String,
    /// Principal that started the transfer (preserved as the job owner).
    pub principal: String,
    /// Paired device name, when started through a paired device gate.
    pub device: Option<String>,
    /// Paired device pairing id, when started through a paired device gate.
    pub pairing_id: Option<String>,
    /// Local paths named by the transfer for path-confined visibility.
    pub transfer_paths: Vec<String>,
    /// `true` when either endpoint is on a remote machine whose policy this node does not hold.
    pub transfer_has_remote: bool,
    /// Local source path on this node (when `from` is local), for live revocation checks.
    pub transfer_local_from: Option<String>,
    /// Local destination path on this node (when `to` is local), for live revocation checks.
    pub transfer_local_to: Option<String>,
    /// Whether the transfer removes the source (`move: true`).
    pub transfer_move: bool,
    /// Whether the job marks this machine busy while running.
    pub exclusive: bool,
}

/// Newly created transfer job directory and identifier.
#[derive(Clone, Debug)]
pub struct CreatedTransferJob {
    /// Allocated job identifier.
    pub id: String,
    /// Directory `<state_dir>/jobs/<id>/`.
    pub dir: PathBuf,
    /// RFC 3339 UTC creation timestamp.
    pub created: String,
    record: JobRecord,
}

/// Allocates a new `kind: "transfer"` job under `<state_dir>/jobs/<id>/`, writing `job.json`
/// atomically under the node-wide jobs lock.
pub async fn create_transfer_job(
    state_dir: &Path,
    spec: TransferJobSpec,
) -> Result<CreatedTransferJob, ErrorBody> {
    let state_dir = state_dir.to_path_buf();
    let state_dir_for_prepare = state_dir.clone();
    blocking("fs.transfer", move || {
        std::fs::create_dir_all(&state_dir_for_prepare).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "Cannot create state directory {}: {err}.",
                    state_dir_for_prepare.display()
                ),
            )
        })
    })
    .await?;

    let lock_path = jobs_lock_path(&state_dir);
    let jobs_lock =
        FileLock::acquire_async(&lock_path, LockMode::Exclusive, Some(JOBS_LOCK_TIMEOUT))
            .await
            .map_err(|err| match err {
                OsError::TimedOut { .. } => ErrorBody::new(
                    ErrorCode::Timeout,
                    "Timed out waiting for another background job to start.",
                )
                .with_hint("Retry the call shortly."),
                other => ErrorBody::new(
                    ErrorCode::Failed,
                    format!("Cannot lock job state {}: {other}.", lock_path.display()),
                ),
            })?;

    let state_dir_for_create = state_dir.clone();
    let created = blocking("fs.transfer", move || {
        let now = jiff::Timestamp::now();
        let jobs_root = jobs_dir(&state_dir_for_create);
        platform::ensure_private_dir(&jobs_root).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "Cannot create jobs directory {}: {err}.",
                    jobs_root.display()
                ),
            )
        })?;

        prune_retention(&state_dir_for_create, now);

        let (id, dir) = allocate_job_dir(&state_dir_for_create)?;
        let boot_id = procid::boot_id().map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("Cannot determine the system boot id: {err}."),
            )
        })?;
        let launch_deadline = now
            .checked_add(jiff::SignedDuration::try_from(LAUNCH_DEADLINE_WINDOW).unwrap_or_default())
            .unwrap_or(now);
        let created = store::format_timestamp(now);
        let record = JobRecord {
            id: id.clone(),
            name: spec.name,
            kind: JobKind::Transfer,
            title: Some(spec.title),
            key: None,
            cmd: None,
            argv: None,
            cwd: None,
            env_names: Vec::new(),
            principal: spec.principal,
            device: spec.device,
            pairing_id: spec.pairing_id,
            transfer_paths: spec.transfer_paths,
            transfer_has_remote: spec.transfer_has_remote,
            transfer_local_from: spec.transfer_local_from,
            transfer_local_to: spec.transfer_local_to,
            transfer_move: spec.transfer_move,
            created: created.clone(),
            boot_id,
            exclusive: spec.exclusive,
            marks_start: true,
            launching: Some(LaunchingState {
                deadline: store::format_timestamp(launch_deadline),
            }),
            detach: None,
        };
        write_job_record(&dir, &record)?;
        Ok(CreatedTransferJob {
            id,
            dir,
            created,
            record,
        })
    })
    .await;

    let _ = jobs_lock.unlock();
    created
}

/// Ends the start of a transfer job once its launcher has returned. Returns the launch's warnings,
/// or an error that says whether the transfer can still run.
pub async fn finish_transfer_start(
    created: &CreatedTransferJob,
    launched: Result<DetachHandle, OsError>,
) -> Result<Vec<String>, ErrorBody> {
    let (_, warnings) = finish_start(&created.dir, created.record.clone(), launched).await?;
    Ok(warnings)
}

/// Records why a transfer job whose supervisor was never launched did not start.
pub async fn record_transfer_start_failure(state_dir: &Path, id: &str, detail: &str) {
    if validate_job_id(id).is_ok() {
        settle(&job_dir(state_dir, id), detail).await;
    }
}

/// Validates a job id for a transfer job.
pub fn validate_transfer_job_id(id: &str) -> Result<(), ErrorBody> {
    validate_job_id(id)
}

/// Returns `<state_dir>/jobs/<id>` after validating `id`.
pub fn transfer_job_dir(state_dir: &Path, id: &str) -> Result<PathBuf, ErrorBody> {
    validate_job_id(id)?;
    Ok(job_dir(state_dir, id))
}

/// Acquires the exclusive supervisor lock on `<dir>/lock`. Returns `Ok(None)` if another
/// supervisor already holds it.
pub async fn acquire_transfer_supervisor_lock(dir: &Path) -> Result<Option<FileLock>, String> {
    let lock_path = dir.join(LOCK_FILE);
    match FileLock::acquire_async(
        &lock_path,
        LockMode::Exclusive,
        Some(Duration::from_secs(1)),
    )
    .await
    {
        Ok(guard) => Ok(Some(guard)),
        Err(OsError::WouldBlock { .. } | OsError::TimedOut { .. }) => Ok(None),
        Err(err) => Err(format!(
            "cannot acquire job lock {}: {err}",
            lock_path.display()
        )),
    }
}

/// Whether a supervisor that has taken the lock must leave the transfer alone, because it has an
/// exit record or another supervisor ran it.
pub fn transfer_is_decided(dir: &Path) -> Result<bool, String> {
    is_decided(dir)
}

/// Marks the transfer as run; if that fails, the supervisor must not run it.
pub fn mark_transfer_started(dir: &Path) -> Result<(), String> {
    mark_started(dir).map_err(|err| err.message)
}

/// Whether `<dir>/cancel` has been requested by `job.cancel`.
pub fn transfer_cancel_requested(dir: &Path) -> Result<bool, String> {
    cancel_requested(dir)
}

/// Reserves space for `exit.json` on disk so a full filesystem cannot lose completion state.
pub fn prepare_transfer_exit_reserve(dir: &Path) {
    let _ = create_exit_reserve(dir);
}

/// Releases the `exit.reserve` placeholder without writing `exit.json`.
pub fn remove_transfer_exit_reserve(dir: &Path) {
    remove_exit_reserve(dir);
}

/// Atomically writes `<dir>/progress.json` for a transfer job.
pub fn write_transfer_progress(
    dir: &Path,
    progress: &JobProgress,
    title: Option<String>,
) -> Result<(), ErrorBody> {
    write_progress_file(
        dir,
        &ProgressFile {
            progress: progress.clone(),
            title,
        },
    )
}

/// Appends one line to `<dir>/output.log` for a transfer job (best effort).
pub fn append_transfer_log(dir: &Path, line: &str) {
    if let Ok(mut file) = platform::open_private_append(&dir.join(LOG_FILE)) {
        let _ = writeln!(file, "{line}");
    }
}

/// Writes a successful `exit.json` carrying the foreground transfer result object.
pub fn finish_transfer_job_ok(dir: &Path, result: Value) -> Result<(), ErrorBody> {
    let exit = ExitRecord {
        outcome: ExitOutcome::Succeeded,
        exit_code: Some(0),
        signal: None,
        finished: now_rfc3339(),
        forced: false,
        startup_failed: false,
        detail: None,
        result: Some(result),
        error: None,
    };
    write_exit_record(dir, &exit)
}

/// Writes a failed `exit.json` carrying the structured transfer error.
pub fn finish_transfer_job_err(dir: &Path, error: ErrorBody) -> Result<(), ErrorBody> {
    let detail = Some(error.message.clone());
    let exit = ExitRecord {
        outcome: ExitOutcome::Failed,
        exit_code: Some(1),
        signal: None,
        finished: now_rfc3339(),
        forced: false,
        startup_failed: false,
        detail,
        result: None,
        error: Some(error),
    };
    write_exit_record(dir, &exit)
}

/// Writes a cancelled `exit.json` for a transfer job.
pub fn finish_transfer_job_cancelled(dir: &Path, detail: &str) -> Result<(), ErrorBody> {
    let exit = ExitRecord {
        outcome: ExitOutcome::Cancelled,
        exit_code: None,
        signal: None,
        finished: now_rfc3339(),
        forced: false,
        startup_failed: false,
        detail: Some(detail.to_owned()),
        result: None,
        error: None,
    };
    write_exit_record(dir, &exit)
}

/// Arguments of `job.start`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartArgs {
    /// A command line handed whole to the platform shell: sh on Linux and macOS, PowerShell on
    /// Windows. Give this or `argv`, not both.
    #[serde(default)]
    cmd: Option<String>,
    /// The program and its arguments, run exactly as given with no shell in between. Give this
    /// or `cmd`, not both.
    #[serde(default)]
    argv: Option<Vec<String>>,
    /// The absolute directory to run in (accepts `~`); legion's own when absent.
    #[serde(default)]
    cwd: Option<String>,
    /// Environment variables to set on top of legion's own. Values are stored in a private file
    /// and never included in job records or replies.
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
    /// Short human-readable name for the job; defaults to the command's program name.
    #[serde(default)]
    name: Option<String>,
    /// Caller-chosen idempotency key. Matches an active job or one that ran (succeeded, failed,
    /// cancelled, or interrupted mid-run): re-calling with the same key and identical command,
    /// `cwd`, and environment variable names returns that job instead of starting a second one,
    /// while differing arguments fail with `conflict`. A failed start that never ran the command
    /// does not match and is replaced.
    #[serde(default)]
    key: Option<String>,
    /// Mark this machine busy while the job runs (blocks unattended `power.*` operations).
    #[serde(default)]
    exclusive: bool,
}

/// What `job.start` returns.
#[derive(Debug, Serialize)]
pub struct Started {
    /// The job's identifier; pass it to `job.status`, `job.logs`, `job.wait`, or `job.cancel`.
    pub id: String,
    /// The job's name.
    pub name: String,
    /// The job's current derived state.
    pub state: JobState,
    /// When the job was created (RFC 3339 UTC).
    pub created: String,
    /// `true` when an existing job with the same `key` was returned instead of starting a new one.
    pub existing: bool,
    /// Non-fatal launch warnings from the platform detach layer (for example disabled systemd
    /// lingering).
    pub warnings: Vec<String>,
}

/// Arguments of `job.list`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    /// Keep only jobs currently in this derived state.
    #[serde(default)]
    state: Option<JobState>,
    /// Maximum number of jobs to return, 1 to 500; 50 when absent.
    #[serde(default)]
    #[schemars(range(min = 1, max = 500))]
    limit: Option<u32>,
}

/// One summary entry returned by `job.list`.
#[derive(Debug, Serialize)]
pub struct JobSummary {
    /// The job's identifier.
    pub id: String,
    /// The job's name.
    pub name: String,
    /// What kind of work this job runs (`exec` or `transfer`).
    pub kind: JobKind,
    /// Readable title for the job, when present (such as `"Copy Holiday.mp4 to pi"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Current derived state.
    pub state: JobState,
    /// When the job was created (RFC 3339 UTC).
    pub created: String,
    /// When the job finished (RFC 3339 UTC), when it has an exit record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished: Option<String>,
    /// Process exit code, when the command exited normally.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Latest progress snapshot for transfer jobs, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<JobProgress>,
    /// Command string or joined argv, cut at 200 characters.
    pub command: String,
}

/// What `job.list` returns.
#[derive(Debug, Serialize)]
pub struct JobList {
    /// Matching jobs, newest first.
    pub jobs: Vec<JobSummary>,
    /// Whether more matching jobs exist beyond `limit`.
    pub truncated: bool,
}

/// Arguments of `job.status`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    /// The job identifier returned by `job.start` or `job.list`.
    id: String,
}

/// What `job.status` returns.
#[derive(Debug, Serialize)]
pub struct JobStatus {
    /// The job's identifier.
    pub id: String,
    /// The job's name.
    pub name: String,
    /// What kind of work this job runs (`exec` or `transfer`).
    pub kind: JobKind,
    /// Readable title for the job, when present (such as `"Copy Holiday.mp4 to pi"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Caller-chosen idempotency key, when one was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Shell command string, when started with `cmd`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    /// Exact argument vector, when started with `argv`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    /// Working directory, when one was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Names of environment variables supplied to the job (values are never returned).
    pub env_names: Vec<String>,
    /// Principal that started the job.
    pub principal: String,
    /// When the job was created (RFC 3339 UTC).
    pub created: String,
    /// System boot identifier recorded when the job was created.
    pub boot_id: String,
    /// Whether the job marks the node busy while running.
    pub exclusive: bool,
    /// Platform detach handle of the supervisor once started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detach: Option<DetachHandle>,
    /// Current derived state.
    pub state: JobState,
    /// Whether the job supervisor is attached while the job is active (`false` when the supervisor
    /// died while the command tree keeps running; omitted once finished or interrupted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supervised: Option<bool>,
    /// Exit code when the command exited normally.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Signal number that ended the command on Unix, when one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// When the job finished (RFC 3339 UTC), when an exit record exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished: Option<String>,
    /// Duration in seconds (elapsed so far while running, or total once finished).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    /// Current size of captured log files (`output.log.1` and `output.log`) in bytes.
    pub output_bytes: u64,
    /// Latest progress snapshot for transfer jobs, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<JobProgress>,
    /// Structured tool result when the job finished with one (such as a transfer report).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Structured error when a tool job failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
    /// Explanation when the job was interrupted or failed to start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Arguments of `job.logs`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LogsArgs {
    /// The job identifier returned by `job.start` or `job.list`.
    id: String,
    /// Byte offset to read forward from (feed back `next_offset` to poll incrementally). Omit to
    /// read the last `tail` lines instead.
    #[serde(default)]
    offset: Option<u64>,
    /// Number of trailing lines to read when `offset` is omitted (1 to 5000; 100 by default).
    #[serde(default)]
    #[schemars(range(min = 1, max = 5000))]
    tail: Option<u32>,
    /// Maximum bytes to return in one reply (1 to 1048576; 65536 by default).
    #[serde(default)]
    #[schemars(range(min = 1, max = 1048576))]
    limit: Option<u64>,
}

/// What `job.logs` returns.
#[derive(Debug, Serialize)]
pub struct JobLogs {
    /// The job's identifier.
    pub id: String,
    /// Current derived state of the job.
    pub state: JobState,
    /// Log text for the returned byte range (invalid UTF-8 replaced with U+FFFD).
    pub content: String,
    /// Logical byte offset where `content` starts in the job's output stream.
    pub offset: u64,
    /// Logical byte offset immediately after `content`; pass as `offset` on the next call to
    /// follow output.
    pub next_offset: u64,
    /// Whether this read reached the current end of captured output.
    pub eof: bool,
    /// Whether bytes exist outside the returned range (earlier bytes in tail mode, or later bytes
    /// in offset mode).
    pub truncated: bool,
    /// `true` when earlier output was discarded because the log rotated past its size cap.
    pub output_dropped: bool,
    /// Number of earliest bytes dropped due to log rotation, present when `output_dropped` is
    /// `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_bytes: Option<u64>,
}

/// Arguments of `job.wait`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    /// The job identifier returned by `job.start` or `job.list`.
    id: String,
    /// Seconds to wait before returning with `timed_out: true` (up to 3600; 60 when absent).
    #[serde(default)]
    timeout_s: Option<f64>,
}

/// What `job.wait` returns: the full [`JobStatus`] plus whether the wait timed out.
#[derive(Debug, Serialize)]
pub struct JobWait {
    /// Full job status at the moment `job.wait` returned.
    #[serde(flatten)]
    pub status: JobStatus,
    /// `true` when `timeout_s` elapsed while the job was still starting or running.
    pub timed_out: bool,
}

/// Arguments of `job.cancel`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CancelArgs {
    /// The job identifier returned by `job.start` or `job.list`.
    id: String,
    /// Skip waiting for the supervisor to cancel cooperatively and terminate the detached process
    /// tree or systemd scope immediately.
    #[serde(default)]
    force: bool,
}

/// What `job.cancel` returns.
#[derive(Debug, Serialize)]
pub struct CancelledJob {
    /// The job's identifier.
    pub id: String,
    /// Final derived state of the job.
    pub state: JobState,
    /// Process ids still alive if the system refused to stop them.
    pub survivors: Vec<u32>,
}

pub(crate) async fn start(ctx: &Ctx, args: StartArgs) -> Result<Started, ToolError> {
    start_with_launcher(ctx, args, |options| Box::pin(spawn_detached(options))).await
}

async fn start_with_launcher<F>(ctx: &Ctx, args: StartArgs, launch: F) -> Result<Started, ToolError>
where
    F: FnOnce(DetachOptions) -> BoxFuture<'static, Result<DetachHandle, OsError>>,
{
    validate_command(args.cmd.as_deref(), args.argv.as_deref())?;
    let env = args.env.unwrap_or_default();
    validate_env(&env)?;
    let env_names: Vec<String> = env.keys().cloned().collect();
    let explicit_name = validate_name(args.name)?;
    let key = validate_key(args.key)?;

    let cwd_path = args
        .cwd
        .as_deref()
        .map(|cwd| ctx.grant().check_path(cwd, Access::Read))
        .transpose()?;
    if let Some(ref cwd) = cwd_path {
        validate_existing_dir(cwd).await?;
    }
    let cwd_str = cwd_path.map(|path| path.to_string_lossy().into_owned());

    let state_dir = ctx.paths().state_dir().to_path_buf();
    let principal = ctx.principal().to_owned();
    let device = ctx.device().map(str::to_owned);
    let pairing_id = ctx.pairing_id().map(str::to_owned);

    // Ensure `<state dir>` exists before taking the node-wide jobs lock.
    let state_dir_for_prepare = state_dir.clone();
    blocking("job.start", move || {
        std::fs::create_dir_all(&state_dir_for_prepare).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "Cannot create state directory {}: {err}.",
                    state_dir_for_prepare.display()
                ),
            )
        })
    })
    .await?;

    let lock_path = jobs_lock_path(&state_dir);
    let jobs_lock =
        FileLock::acquire_async(&lock_path, LockMode::Exclusive, Some(JOBS_LOCK_TIMEOUT))
            .await
            .map_err(|err| match err {
                OsError::TimedOut { .. } => ErrorBody::new(
                    ErrorCode::Timeout,
                    "Timed out waiting for another job.start call to finish.",
                )
                .with_hint("Retry the call shortly."),
                other => ErrorBody::new(
                    ErrorCode::Failed,
                    format!("Cannot lock job state {}: {other}.", lock_path.display()),
                ),
            })?;

    // Check idempotency key, prune expired finished jobs, and write `job.json` + `env.json`
    // atomically while holding the node-wide jobs lock.
    let state_dir_for_create = state_dir.clone();
    let create_outcome = blocking("job.start", move || {
        let now = jiff::Timestamp::now();
        let boot = procid::boot_id().ok();
        if let Some(ref key_str) = key
            && let Some((_existing_dir, existing, derived)) =
                find_by_key(&state_dir_for_create, key_str, boot.as_deref(), now)?
        {
            if existing.cmd == args.cmd
                && existing.argv == args.argv
                && existing.cwd == cwd_str
                && existing.env_names == env_names
            {
                return Ok(CreateOutcome::Existing(Started {
                    id: existing.id,
                    name: existing.name,
                    state: derived.state,
                    created: existing.created,
                    existing: true,
                    warnings: Vec::new(),
                }));
            }
            return Err(ErrorBody::new(
                ErrorCode::Conflict,
                format!(
                    "A job with key {key_str:?} (id {}) already exists with a different command, working directory, or environment.",
                    existing.id
                ),
            )
            .with_hint(
                "Use a new `key` for a different command, or inspect the existing job with `job.status`.",
            )
            .with_details(json!({"id": existing.id, "key": key_str})));
        }

        let jobs_root = jobs_dir(&state_dir_for_create);
        platform::ensure_private_dir(&jobs_root).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "Cannot create jobs directory {}: {err}.",
                    jobs_root.display()
                ),
            )
        })?;

        prune_retention(&state_dir_for_create, now);

        let (id, dir) = allocate_job_dir(&state_dir_for_create)?;
        let name = explicit_name
            .unwrap_or_else(|| default_job_name(args.cmd.as_deref(), args.argv.as_deref(), &id));
        let boot_id = procid::boot_id().map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("Cannot determine the system boot id: {err}."),
            )
        })?;
        let launch_deadline = now
            .checked_add(
                jiff::SignedDuration::try_from(LAUNCH_DEADLINE_WINDOW).unwrap_or_default(),
            )
            .unwrap_or(now);
        let record = JobRecord {
            id,
            name,
            kind: JobKind::Exec,
            title: None,
            key,
            cmd: args.cmd,
            argv: args.argv,
            cwd: cwd_str,
            env_names,
            principal,
            device,
            pairing_id,
            transfer_paths: Vec::new(),
            transfer_has_remote: false,
            transfer_local_from: None,
            transfer_local_to: None,
            transfer_move: false,
            created: store::format_timestamp(now),
            boot_id,
            exclusive: args.exclusive,
            marks_start: true,
            launching: Some(LaunchingState {
                deadline: store::format_timestamp(launch_deadline),
            }),
            detach: None,
        };

        if !env.is_empty() {
            write_env_file(&dir, &env)?;
        }
        write_job_record(&dir, &record)?;
        Ok(CreateOutcome::Created {
            dir,
            record: Box::new(record),
        })
    })
    .await;

    let _ = jobs_lock.unlock();

    let (dir, record) = match create_outcome? {
        CreateOutcome::Existing(started) => return Ok(started),
        CreateOutcome::Created { dir, record } => (dir, *record),
    };

    let exe = match legion_core::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            settle(&dir, &err.message).await;
            return Err(err);
        }
    };

    let supervisor_cmd = CommandSpec::argv(
        exe,
        [
            supervise::SUBCOMMAND.to_owned(),
            record.id.clone(),
            supervise::STATE_DIR_FLAG.to_owned(),
            state_dir.to_string_lossy().into_owned(),
            MARKS_START_FLAG.to_owned(),
        ],
    );

    let launched = launch(DetachOptions::new(supervisor_cmd).name(&record.id)).await;
    let (state, warnings) = finish_start(&dir, record.clone(), launched).await?;

    Ok(Started {
        id: record.id,
        name: record.name,
        state,
        created: record.created,
        existing: false,
        warnings,
    })
}

/// What went wrong with a start. By itself it does not say whether the job runs.
struct Trouble {
    code: ErrorCode,
    problem: String,
    /// Processes that were left when the supervisor was stopped for taking too long.
    survivors: Vec<u32>,
}

/// Ends a start once the launcher has returned: the job's state and warnings if it started, or an
/// error that says whether it can still run.
async fn finish_start(
    dir: &Path,
    mut record: JobRecord,
    launched: Result<DetachHandle, OsError>,
) -> Result<(JobState, Vec<String>), ErrorBody> {
    let mut warnings = Vec::new();
    let trouble = match launched {
        Ok(handle) => {
            warnings.extend(handle.warnings.iter().cloned());
            record.detach = Some(handle.clone());
            // The supervisor is there whether or not this can be written.
            if let Err(err) = write_launched(dir, &mut record).await {
                // Nobody else will know of it.
                record.detach = None;
                warnings.push(format!(
                    "`job.cancel` can only ask this job to stop, because its process was not recorded: {}",
                    err.message
                ));
            }
            wait_for_supervisor(dir, &handle, STARTUP_TIMEOUT).await
        }
        Err(err) => Some(Trouble {
            code: ErrorCode::Failed,
            problem: format!("Could not launch the detached job supervisor: {err}."),
            survivors: Vec::new(),
        }),
    };
    if let Some(trouble) = trouble {
        warnings.push(after_trouble(dir, &record.id, trouble).await?);
    }
    // What `job.status` says, so that the two never differ.
    let status = derive_status_async(dir, &record, None, jiff::Timestamp::now()).await;
    Ok((status.state, warnings))
}

/// Settles a start that `trouble` came up in: a warning if the job started all the same, otherwise
/// the error, whose `started` is `false` or, when that cannot be told, `null`.
async fn after_trouble(dir: &Path, id: &str, trouble: Trouble) -> Result<String, ErrorBody> {
    let (mut error, started) = match settle(dir, &trouble.problem).await {
        StartOutcome::Started => {
            return Ok(format!(
                "The job started, but not cleanly: {}",
                trouble.problem
            ));
        }
        StartOutcome::NotStarted(reason) => (
            ErrorBody::new(trouble.code, reason).with_hint(
                "The job did not run and never will, so it can be started again. `meta.doctor` checks the state directory and `sys.info` shows the load.",
            ),
            Some(false),
        ),
        StartOutcome::Unknown(why) => (start_unknown(id, &trouble.problem, &why), None),
    };
    error.code = trouble.code;
    Err(error.with_details(json!({
        "id": id,
        "started": started,
        "survivors": trouble.survivors,
    })))
}

/// Writes `job.json` again once the supervisor's handle is known.
async fn write_launched(dir: &Path, record: &mut JobRecord) -> Result<(), ErrorBody> {
    if let Ok(wait_deadline) = jiff::Timestamp::now().checked_add(
        jiff::SignedDuration::try_from(STARTUP_TIMEOUT + Duration::from_secs(5))
            .unwrap_or_default(),
    ) {
        record.launching = Some(LaunchingState {
            deadline: store::format_timestamp(wait_deadline),
        });
    }
    let dir = dir.to_path_buf();
    let record = record.clone();
    blocking("job.start", move || write_job_record(&dir, &record)).await
}

enum CreateOutcome {
    Existing(Started),
    Created {
        dir: PathBuf,
        record: Box<JobRecord>,
    },
}

fn allocate_job_dir(state_dir: &Path) -> Result<(String, PathBuf), ErrorBody> {
    for _ in 0..32 {
        let id = generate_job_id();
        let dir = job_dir(state_dir, &id);
        match platform::create_private_dir_new(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(ErrorBody::new(
                    ErrorCode::Failed,
                    format!("Cannot create job directory {}: {err}.", dir.display()),
                ));
            }
        }
    }
    Err(ErrorBody::new(
        ErrorCode::Internal,
        "Could not allocate a unique job directory after repeated attempts.",
    ))
}

/// Settles whether a job whose start went wrong has run; see [`settle_start`].
async fn settle(dir: &Path, detail: &str) -> StartOutcome {
    // Waiting a moment lets a reader's short probe of the lock pass, and a supervisor that has just
    // taken it mark the job.
    let lock =
        FileLock::acquire_async(dir.join(LOCK_FILE), LockMode::Exclusive, Some(MARK_TIMEOUT)).await;
    let dir = dir.to_path_buf();
    let detail = detail.to_owned();
    tokio::task::spawn_blocking(move || settle_start(&dir, lock, &detail))
        .await
        .unwrap_or_else(|err| StartOutcome::Unknown(err.to_string()))
}

/// Waits until the newly detached supervisor has the job or is done with it. Returns what went
/// wrong if that does not happen.
async fn wait_for_supervisor(
    dir: &Path,
    handle: &DetachHandle,
    patience: Duration,
) -> Option<Trouble> {
    let deadline = Instant::now() + patience;
    loop {
        match probe_start(dir, handle.process).await {
            StartProbe::Ready => return None,
            StartProbe::Gone => {
                return Some(Trouble {
                    code: ErrorCode::Failed,
                    problem: "The detached job supervisor exited early.".to_owned(),
                    survivors: Vec::new(),
                });
            }
            StartProbe::Pending if Instant::now() >= deadline => {
                let stopped = stop_detached(handle, Duration::from_secs(1)).await;
                return Some(startup_timeout(stopped));
            }
            StartProbe::Pending => {}
        }
        tokio::time::sleep(STARTUP_POLL).await;
    }
}

enum StartProbe {
    /// The supervisor has marked the job or written its exit record.
    Ready,
    /// The supervisor is gone, or has refused the job.
    Gone,
    /// Neither. It may hold the lock already, which by itself is no start.
    Pending,
}

async fn probe_start(dir: &Path, supervisor: procid::ProcessId) -> StartProbe {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        // In the opposite order of what a supervisor does, so that nothing it did is missed.
        let alive = procid::is_alive(&supervisor);
        let marked = dir.join(STARTED_FILE).exists();
        match read_exit_record(&dir) {
            Some(exit) if exit.startup_failed => StartProbe::Gone,
            Some(_) => StartProbe::Ready,
            None if marked => StartProbe::Ready,
            None if alive => StartProbe::Pending,
            None => StartProbe::Gone,
        }
    })
    .await
    .unwrap_or(StartProbe::Gone)
}

/// The trouble with a supervisor that took too long, after the attempt to stop it.
fn startup_timeout(stopped: Result<procid::KillTreeReport, OsError>) -> Trouble {
    let (end, survivors) = match stopped {
        Ok(report) => {
            let survivors: Vec<u32> = report.survivors.iter().map(|process| process.pid).collect();
            if survivors.is_empty() {
                ("was stopped".to_owned(), survivors)
            } else {
                (
                    format!("left processes that could not be stopped: {survivors:?}"),
                    survivors,
                )
            }
        }
        Err(err) => (format!("could not be stopped: {err}"), Vec::new()),
    };
    Trouble {
        code: ErrorCode::Timeout,
        problem: format!(
            "The detached job supervisor did not become ready within {} seconds and {end}.",
            STARTUP_TIMEOUT.as_secs()
        ),
        survivors,
    }
}

async fn list(ctx: &Ctx, args: ListArgs) -> Result<JobList, ToolError> {
    let limit = args.limit.unwrap_or(LIST_LIMIT.0);
    if limit == 0 || limit > LIST_LIMIT.1 {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!(
                "job.list: `limit` must be between 1 and {}, not {limit}.",
                LIST_LIMIT.1
            ),
        )
        .with_hint("Filter by `state` to narrow the list instead of asking for more."));
    }
    let state_dir = ctx.paths().state_dir().to_path_buf();
    let filter_state = args.state;
    let keep = usize::try_from(limit).unwrap_or(usize::MAX);

    let (records, boot) = blocking("job.list", move || {
        let mut records = load_all_records(&state_dir)?;
        records.sort_by(|(_, a), (_, b)| compare_newest_first(a, b));
        let boot = procid::boot_id().ok();
        Ok((records, boot))
    })
    .await?;

    let now = jiff::Timestamp::now();
    let mut jobs = Vec::new();
    let mut truncated = false;
    for (dir, record) in records {
        if !can_see_job(ctx, &record) {
            continue;
        }
        let derived = derive_status_async(&dir, &record, boot.as_deref(), now).await;
        if filter_state.is_some_and(|want| derived.state != want) {
            continue;
        }
        if jobs.len() == keep {
            truncated = true;
            break;
        }
        let progress_file = read_progress_file(&dir);
        let title = progress_file
            .as_ref()
            .and_then(|pf| pf.title.clone())
            .or_else(|| record.title.clone());
        let command = command_summary(&record, title.as_deref());
        jobs.push(JobSummary {
            command,
            id: record.id,
            name: record.name,
            kind: record.kind,
            title,
            state: derived.state,
            created: record.created,
            finished: derived.finished,
            exit_code: derived.exit_code,
            progress: progress_file.map(|pf| pf.progress),
        });
    }
    Ok(JobList { jobs, truncated })
}

async fn status(ctx: &Ctx, args: StatusArgs) -> Result<JobStatus, ToolError> {
    validate_job_id(&args.id)?;
    load_status_for_ctx(ctx, &args.id).await
}

async fn load_status_for_ctx(ctx: &Ctx, id: &str) -> Result<JobStatus, ErrorBody> {
    let dir = job_dir(ctx.paths().state_dir(), id);
    let dir_for_read = dir.clone();
    let id_for_read = id.to_owned();
    let (record, boot) = blocking("job.status", move || {
        let record = read_job_record(&dir_for_read, &id_for_read)?;
        let boot = procid::boot_id().ok();
        Ok((record, boot))
    })
    .await?;
    if !can_see_job(ctx, &record) {
        return Err(not_found_job(id));
    }

    let now = jiff::Timestamp::now();
    let derived = derive_status_async(&dir, &record, boot.as_deref(), now).await;
    // After the state: a job writes its last progress before it ends, so one that has ended never
    // shows what was left to do a moment earlier.
    let progress_file = read_progress_file(&dir);
    let title = progress_file
        .as_ref()
        .and_then(|pf| pf.title.clone())
        .or(record.title);
    Ok(JobStatus {
        id: record.id,
        name: record.name,
        kind: record.kind,
        title,
        key: record.key,
        cmd: record.cmd,
        argv: record.argv,
        cwd: record.cwd,
        env_names: record.env_names,
        principal: record.principal,
        created: record.created,
        boot_id: record.boot_id,
        exclusive: record.exclusive,
        detach: record.detach,
        state: derived.state,
        supervised: derived.supervised,
        exit_code: derived.exit_code,
        signal: derived.signal,
        finished: derived.finished,
        duration_s: derived.duration_s,
        output_bytes: derived.output_bytes,
        progress: progress_file.map(|pf| pf.progress),
        result: derived.result,
        error: derived.error,
        detail: derived.detail,
    })
}

async fn read_logs(ctx: &Ctx, args: LogsArgs) -> Result<JobLogs, ToolError> {
    validate_job_id(&args.id)?;
    if args.offset.is_some() && args.tail.is_some() {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "job.logs: give `offset` or `tail`, not both.",
        )
        .with_hint(
            "Pass `offset` (starting at 0 or a previous `next_offset`) to poll incrementally, or omit `offset` and use `tail` for the last lines.",
        ));
    }
    let tail = args.tail.unwrap_or(DEFAULT_TAIL_LINES);
    if tail == 0 || tail > MAX_TAIL_LINES {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("job.logs: `tail` must be between 1 and {MAX_TAIL_LINES}, not {tail}."),
        )
        .with_hint("Use `offset` to page through longer logs incrementally."));
    }
    let limit = args.limit.unwrap_or(DEFAULT_LOG_LIMIT);
    if limit == 0 || limit > MAX_LOG_LIMIT {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("job.logs: `limit` must be between 1 and {MAX_LOG_LIMIT} bytes, not {limit}."),
        )
        .with_hint("Poll with `next_offset` to read larger logs in chunks."));
    }

    let state_dir = ctx.paths().state_dir().to_path_buf();
    let id = args.id;
    let offset = args.offset;
    let tail_usize = usize::try_from(tail).unwrap_or(usize::MAX);
    let limit_usize = usize::try_from(limit).unwrap_or(usize::MAX);

    let dir = job_dir(&state_dir, &id);
    let dir_for_read = dir.clone();
    let id_for_read = id.clone();
    let (record, boot) = blocking("job.logs", move || {
        let record = read_job_record(&dir_for_read, &id_for_read)?;
        let boot = procid::boot_id().ok();
        Ok((record, boot))
    })
    .await?;
    if !can_see_job(ctx, &record) {
        return Err(not_found_job(&id));
    }

    let derived = derive_status_async(&dir, &record, boot.as_deref(), jiff::Timestamp::now()).await;
    let actively_writing = derived.supervised == Some(true);

    let slice = blocking("job.logs", move || match offset {
        Some(off) => logs::read_offset(&dir, off, limit_usize, actively_writing),
        None => logs::read_tail(&dir, tail_usize, limit_usize, actively_writing),
    })
    .await?;

    Ok(JobLogs {
        id,
        state: derived.state,
        content: slice.content,
        offset: slice.offset,
        next_offset: slice.next_offset,
        eof: slice.eof,
        truncated: slice.truncated,
        output_dropped: slice.output_dropped,
        dropped_bytes: slice.dropped_bytes,
    })
}

async fn wait(ctx: &Ctx, args: WaitArgs) -> Result<JobWait, ToolError> {
    validate_job_id(&args.id)?;
    let timeout = wait_timeout_of(args.timeout_s)?;
    let id = args.id;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut pause = WAIT_INITIAL_POLL;
    let mut last_progress: Option<JobProgress> = None;

    loop {
        let current = load_status_for_ctx(ctx, &id).await?;
        if let Some(ref progress) = current.progress
            && last_progress.as_ref() != Some(progress)
        {
            if let Ok(value) = serde_json::to_value(progress) {
                ctx.emit(EventKind::Progress, value);
            }
            last_progress = Some(progress.clone());
        }
        if !current.state.is_active() {
            return Ok(JobWait {
                status: current,
                timed_out: false,
            });
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(JobWait {
                status: current,
                timed_out: true,
            });
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::select! {
            biased;
            () = ctx.cancelled() => {
                return Err(ErrorBody::new(
                    ErrorCode::Cancelled,
                    "The call to job.wait was cancelled before the job finished.",
                ));
            }
            () = tokio::time::sleep(pause.min(remaining)) => {}
        }
        pause = (pause * 2).min(WAIT_MAX_POLL);
    }
}

async fn cancel(ctx: &Ctx, args: CancelArgs) -> Result<CancelledJob, ToolError> {
    validate_job_id(&args.id)?;
    let state_dir = ctx.paths().state_dir().to_path_buf();
    let dir = job_dir(&state_dir, &args.id);
    let dir_for_check = dir.clone();
    let id_for_check = args.id.clone();
    let record = blocking("job.cancel", move || {
        read_job_record(&dir_for_check, &id_for_check)
    })
    .await?;
    if !can_see_job(ctx, &record) {
        return Err(not_found_job(&args.id));
    }
    cancel_job_internal(&state_dir, &args.id, args.force).await
}

async fn cancel_job_internal(
    state_dir: &Path,
    id: &str,
    force: bool,
) -> Result<CancelledJob, ErrorBody> {
    let id = id.to_owned();
    let dir = job_dir(state_dir, &id);

    let dir_for_read = dir.clone();
    let id_for_read = id.clone();
    let (initial_record, current_boot) = blocking("job.cancel", move || {
        let record = read_job_record(&dir_for_read, &id_for_read)?;
        let boot = procid::boot_id().ok();
        Ok((record, boot))
    })
    .await?;
    let same_boot = current_boot
        .as_deref()
        .is_none_or(|cur| procid::same_boot(&initial_record.boot_id, cur));

    let stop_grace = if force {
        Duration::ZERO
    } else {
        Duration::from_secs(1)
    };

    // Never touch records from a previous boot: nothing from that boot can still be running, so
    // report the true derived state without writing `cancel` or `exit.json`.
    if !same_boot {
        let derived = derive_status_async(
            &dir,
            &initial_record,
            current_boot.as_deref(),
            jiff::Timestamp::now(),
        )
        .await;
        return Ok(CancelledJob {
            id,
            state: derived.state,
            survivors: Vec::new(),
        });
    }

    // Cancelling a job that already has an exit record is not an error: wait briefly if the
    // supervisor is still releasing its lock, sweep any surviving detached descendants on the
    // same boot, and return the job's final state unchanged (or `running` if descendants survive).
    let dir_for_exit = dir.clone();
    if let Some(exit) = blocking("job.cancel", move || Ok(read_exit_record(&dir_for_exit))).await? {
        wait_for_lock_release(&dir, LOCK_SETTLE_TIMEOUT).await;
        let record = reload_job_record(&dir, &id, initial_record).await;
        let (survivors, still_active) =
            sweep_job_handle(&id, &record, same_boot, stop_grace).await?;
        let state = if still_active {
            JobState::Running
        } else {
            JobState::from(exit.outcome)
        };
        return Ok(CancelledJob {
            id,
            state,
            survivors,
        });
    }

    // If the job is already dead (`interrupted`) and nothing under its handle is active, leave its
    // directory untouched so cancel never rewrites history.
    let initial_status = derive_status_async(
        &dir,
        &initial_record,
        current_boot.as_deref(),
        jiff::Timestamp::now(),
    )
    .await;
    if !initial_status.state.is_active() {
        let (survivors, still_active) = if initial_status.state == JobState::Interrupted {
            (Vec::new(), false)
        } else {
            // `exit.json` appeared between the earlier check and `derive_status_async`.
            wait_for_lock_release(&dir, LOCK_SETTLE_TIMEOUT).await;
            let record = reload_job_record(&dir, &id, initial_record).await;
            sweep_job_handle(&id, &record, same_boot, stop_grace).await?
        };
        let state = if still_active {
            JobState::Running
        } else {
            initial_status.state
        };
        return Ok(CancelledJob {
            id,
            state,
            survivors,
        });
    }

    // Write the cancel marker file so a live supervisor stops the command tree cooperatively.
    let dir_for_cancel = dir.clone();
    blocking("job.cancel", move || write_cancel_request(&dir_for_cancel)).await?;

    if !force {
        let deadline = Instant::now() + CANCEL_GRACE;
        loop {
            let probe_dir = dir.clone();
            let detach_proc = initial_record.detach.as_ref().map(|h| h.process);
            let check = blocking("job.cancel", move || {
                let (_, lock_held) = probe_lock(&probe_dir);
                let exit = read_exit_record(&probe_dir);
                if let Some(exit) = exit {
                    return Ok(CancelPoll::Finished {
                        state: JobState::from(exit.outcome),
                        lock_held,
                    });
                }
                if !lock_held && detach_proc.is_none_or(|proc_id| !procid::is_alive(&proc_id)) {
                    return Ok(CancelPoll::SupervisorGone);
                }
                Ok(CancelPoll::StillRunning)
            })
            .await?;

            match check {
                CancelPoll::Finished { state, lock_held } => {
                    if lock_held {
                        wait_for_lock_release(&dir, LOCK_SETTLE_TIMEOUT).await;
                    }
                    let record = reload_job_record(&dir, &id, initial_record).await;
                    let (survivors, still_active) =
                        sweep_job_handle(&id, &record, same_boot, Duration::from_secs(1)).await?;
                    let reported_state = if still_active {
                        JobState::Running
                    } else {
                        state
                    };
                    return Ok(CancelledJob {
                        id,
                        state: reported_state,
                        survivors,
                    });
                }
                CancelPoll::SupervisorGone => break,
                CancelPoll::StillRunning => {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    tokio::time::sleep(CANCEL_POLL.min(remaining)).await;
                }
            }
        }
    }

    // Re-read the record in case `job.start` attached the detach handle while we waited.
    let record = reload_job_record(&dir, &id, initial_record).await;
    let (survivors, still_active) = sweep_job_handle(&id, &record, same_boot, stop_grace).await?;

    if !still_active && survivors.is_empty() {
        wait_for_lock_release(&dir, LOCK_SETTLE_TIMEOUT).await;
        // Re-check both the detached tree and the kernel lock right before writing `exit.json`.
        // Never write an exit record while the lock is held (for example if the starter died
        // before writing `detach` into `job.json`) or while anything under the handle is active.
        let tree_still_active = match record.detach.as_ref() {
            Some(handle) if same_boot => detached_active(handle).await.unwrap_or(true),
            _ => false,
        };
        if !tree_still_active {
            let dir_for_finalize = dir.clone();
            let final_state = blocking("job.cancel", move || {
                if let Some(exit) = read_exit_record(&dir_for_finalize) {
                    return Ok(Some(JobState::from(exit.outcome)));
                }
                if probe_lock(&dir_for_finalize).1 {
                    return Ok(None);
                }
                if let Some(exit) = read_exit_record(&dir_for_finalize) {
                    return Ok(Some(JobState::from(exit.outcome)));
                }
                let exit = ExitRecord {
                    outcome: ExitOutcome::Cancelled,
                    exit_code: None,
                    signal: None,
                    finished: now_rfc3339(),
                    forced: true,
                    startup_failed: false,
                    detail: Some(
                        "Cancelled forcefully; detached process tree was stopped.".to_owned(),
                    ),
                    result: None,
                    error: None,
                };
                write_exit_record(&dir_for_finalize, &exit)?;
                Ok(Some(JobState::Cancelled))
            })
            .await?;
            if let Some(state) = final_state {
                return Ok(CancelledJob {
                    id,
                    state,
                    survivors,
                });
            }
        }
    }

    // Something of it is left. That is a run, unless its supervisor has not marked it yet.
    let now = jiff::Timestamp::now();
    let left = derive_status_async(&dir, &record, current_boot.as_deref(), now).await;
    Ok(CancelledJob {
        id: record.id,
        state: match left.state {
            JobState::Starting => JobState::Starting,
            _ => JobState::Running,
        },
        survivors,
    })
}

async fn reload_job_record(dir: &Path, id: &str, fallback: JobRecord) -> JobRecord {
    let dir = dir.to_path_buf();
    let id = id.to_owned();
    blocking("job.cancel", move || read_job_record(&dir, &id))
        .await
        .unwrap_or(fallback)
}

/// Calls `stop_detached` on the job's stored handle (when on the same boot) and confirms via
/// `detached_active` that no processes remain under the handle.
async fn sweep_job_handle(
    id: &str,
    record: &JobRecord,
    same_boot: bool,
    grace: Duration,
) -> Result<(Vec<u32>, bool), ErrorBody> {
    if !same_boot {
        return Ok((Vec::new(), false));
    }
    let Some(ref handle) = record.detach else {
        return Ok((Vec::new(), false));
    };
    let report = stop_detached(handle, grace).await.map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Could not stop detached job {id}: {err}."),
        )
        .with_hint("Inspect remaining processes with `sys.procs` or retry with `force: true`.")
    })?;
    let survivors: Vec<u32> = report.survivors.iter().map(|proc_id| proc_id.pid).collect();
    let still_active = if !survivors.is_empty() {
        true
    } else {
        detached_active(handle).await.unwrap_or(true)
    };
    Ok((survivors, still_active))
}

enum CancelPoll {
    Finished { state: JobState, lock_held: bool },
    SupervisorGone,
    StillRunning,
}

async fn wait_for_lock_release(dir: &Path, limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        let probe_dir = dir.to_path_buf();
        let held = tokio::task::spawn_blocking(move || probe_lock(&probe_dir).1)
            .await
            .unwrap_or(false);
        if !held || Instant::now() >= deadline {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(Duration::from_millis(20).min(remaining)).await;
    }
}

/// Validates that exactly one of `cmd` or `argv` is supplied, using the same rules and wording as
/// `exec.run`.
fn validate_command(cmd: Option<&str>, argv: Option<&[String]>) -> Result<(), ErrorBody> {
    let invalid = |message: &str| {
        ErrorBody::new(ErrorCode::InvalidArgs, format!("job.start: {message}")).with_hint(
            "Give `argv`, such as [\"git\", \"status\"], to run a program exactly, or `cmd`, such as \"git status | head\", for the platform shell.",
        )
    };
    match (cmd, argv) {
        (Some(_), Some(_)) => Err(invalid("give `cmd` or `argv`, not both.")),
        (None, None) => Err(invalid("give the command to run, as `cmd` or `argv`.")),
        (Some(cmd), None) if cmd.trim().is_empty() => Err(invalid("`cmd` is empty.")),
        (Some(_), None) => Ok(()),
        (None, Some(argv)) => match argv.first() {
            None => Err(invalid("`argv` is empty.")),
            Some(program) if program.is_empty() => {
                Err(invalid("`argv` starts with an empty program name."))
            }
            Some(_) => Ok(()),
        },
    }
}

fn validate_env(env: &BTreeMap<String, String>) -> Result<(), ErrorBody> {
    for (name, value) in env {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "job.start: `env` cannot set {name:?}: a name is not empty and holds no `=`, and neither holds a NUL character."
                ),
            )
            .with_details(json!({"field": format!("env.{name}")})));
        }
    }
    Ok(())
}

fn validate_name(name: Option<String>) -> Result<Option<String>, ErrorBody> {
    match name {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    "job.start: `name` must not be empty.",
                )
                .with_hint("Omit `name` to use the command name automatically.")
                .with_details(json!({"field": "name"})));
            }
            Ok(Some(trimmed.to_owned()))
        }
    }
}

fn validate_key(key: Option<String>) -> Result<Option<String>, ErrorBody> {
    match key {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_KEY_BYTES || trimmed.contains('\0') {
                return Err(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!(
                        "job.start: `key` must be non-empty, at most {MAX_KEY_BYTES} bytes, and contain no NUL characters."
                    ),
                )
                .with_hint("Choose a short stable identifier such as \"build-2026-01\".")
                .with_details(json!({"field": "key"})));
            }
            Ok(Some(trimmed.to_owned()))
        }
    }
}

async fn validate_existing_dir(cwd: &Path) -> Result<(), ErrorBody> {
    let cwd_owned = cwd.to_path_buf();
    blocking("job.start", move || match std::fs::metadata(&cwd_owned) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!(
                "{} is not a directory, so the command cannot run in it.",
                cwd_owned.display()
            ),
        )
        .with_hint("Give a directory as `cwd`.")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(ErrorBody::new(
            ErrorCode::NotFound,
            format!(
                "The directory {} does not exist, so the job was not started.",
                cwd_owned.display()
            ),
        )
        .with_hint("Give an existing directory as `cwd`.")),
        Err(err) => Err(ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot access directory {}: {err}.", cwd_owned.display()),
        )),
    })
    .await
}

fn wait_timeout_of(seconds: Option<f64>) -> Result<Duration, ErrorBody> {
    let seconds = seconds.unwrap_or(WAIT_TIMEOUT_S.0);
    if !(seconds > 0.0 && seconds <= WAIT_TIMEOUT_S.1) {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!(
                "job.wait: `timeout_s` must be more than 0 and at most {}, not {seconds}.",
                WAIT_TIMEOUT_S.1
            ),
        )
        .with_hint("Call `job.wait` again if the job is still running when a wait returns."));
    }
    Ok(Duration::from_secs_f64(seconds))
}

async fn blocking<T: Send + 'static>(
    tool: &'static str,
    work: impl FnOnce() -> Result<T, ErrorBody> + Send + 'static,
) -> Result<T, ErrorBody> {
    tokio::task::spawn_blocking(work).await.map_err(|err| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("{tool} stopped unexpectedly: {err}."),
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_and_arg_validation_matches_exec_rules() {
        assert_eq!(
            validate_command(None, None).unwrap_err().code,
            ErrorCode::InvalidArgs
        );
        assert_eq!(
            validate_command(Some("echo hi"), Some(&["echo".into()]))
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgs
        );
        assert_eq!(
            validate_command(Some("  "), None).unwrap_err().code,
            ErrorCode::InvalidArgs
        );
        assert_eq!(
            validate_command(None, Some(&[])).unwrap_err().code,
            ErrorCode::InvalidArgs
        );
        assert_eq!(
            validate_command(None, Some(&[String::new()]))
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgs
        );
        assert!(validate_command(Some("echo hi"), None).is_ok());
        assert!(validate_command(None, Some(&["echo".into()])).is_ok());

        assert!(validate_name(Some("  ".into())).is_err());
        assert_eq!(
            validate_name(Some(" build ".into())).unwrap().as_deref(),
            Some("build")
        );
        assert!(validate_key(Some(String::new())).is_err());
        assert!(validate_key(Some("x".repeat(MAX_KEY_BYTES + 1))).is_err());
        assert!(validate_env(&BTreeMap::from([("A=B".into(), "1".into())])).is_err());
        assert!(wait_timeout_of(Some(0.0)).is_err());
        assert!(wait_timeout_of(Some(3601.0)).is_err());
        assert_eq!(wait_timeout_of(None).unwrap(), Duration::from_secs(60));
    }

    fn own_transfer(principal: &str, pairing_id: Option<&str>) -> TransferJobSpec {
        TransferJobSpec {
            name: "copy-mine".to_owned(),
            title: "Copy a.txt to b.txt".to_owned(),
            principal: principal.to_owned(),
            device: None,
            pairing_id: pairing_id.map(str::to_owned),
            transfer_paths: vec!["~/a.txt".to_owned(), "~/b.txt".to_owned()],
            transfer_has_remote: false,
            transfer_local_from: Some("~/a.txt".to_owned()),
            transfer_local_to: Some("~/b.txt".to_owned()),
            transfer_move: false,
            exclusive: false,
        }
    }

    #[tokio::test]
    async fn a_policy_that_refuses_a_principal_also_keeps_it_from_its_own_transfer_job() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(dir.path().join("home"));
        let job = create_transfer_job(paths.state_dir(), own_transfer("phone", None))
            .await
            .unwrap();
        let registry = crate::registry();
        let cancel = registry.get("job.cancel").unwrap();
        let may = |policy: &Policy, who: &str| {
            cancel
                .authorize(policy, who, None, &paths, &json!({"id": job.id}))
                .map(|grant| grant.role().to_owned())
                .map_err(|error| error.code)
        };
        let parse = |text: &str| {
            legion_core::config::parse::<Policy>(Path::new("policy.toml"), text.as_bytes()).unwrap()
        };

        // A principal may cancel its own transfer although its role allows no job tools.
        let writer =
            parse("[principals.phone]\nrole = \"writer\"\n[roles.writer]\nallow = [\"fs.*\"]\n");
        assert_eq!(may(&writer, "phone"), Ok("writer".to_owned()));
        assert_eq!(may(&writer, "stranger"), Err(ErrorCode::Denied));

        // Not where the role is refused as a whole, and not while nobody can say what it is.
        let refused = parse(
            "[principals.phone]\nrole = \"writer\"\n\
             [roles.writer]\nallow = [\"fs.*\"]\ndeny = [\"effect:future\"]\n",
        );
        for policy in [&refused, &Policy::owner_only()] {
            assert_eq!(may(policy, "phone"), Err(ErrorCode::Denied));
            assert_eq!(may(policy, "stranger"), Err(ErrorCode::Denied));
            assert_eq!(may(policy, "owner"), Ok("owner".to_owned()));
        }
    }

    #[tokio::test]
    async fn a_transfer_job_ends_with_what_keeps_its_device_from_connecting() {
        use crate::device::registry::{DevicesFile, next_updated_timestamp};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(dir.path().join("home"));
        let pairing = "0c".repeat(16);
        let job = create_transfer_job(paths.state_dir(), own_transfer("owner", Some(&pairing)))
            .await
            .unwrap();
        let record = read_job_record(&job.dir, &job.id).unwrap();
        let now = next_updated_timestamp(None).unwrap();
        let key = crate::device::keys::ed25519_public_key_from_seed(&[0x0c; 32]);
        let may_go_on = |flags: &str| {
            let text = format!(
                "version = 1\n\n[devices.{pairing}]\nname = \"phone\"\npublic_key = \"{key}\"\n\
                 principal = \"owner\"\npaired_at = \"{now}\"\npaired_on = \"tower\"\n\
                 updated_at = \"{now}\"\nupdated_on = \"tower\"\n\
                 name_updated_at = \"{now}\"\nname_updated_on = \"tower\"\n\
                 role_updated_at = \"{now}\"\nrole_updated_on = \"tower\"\n{flags}"
            );
            let devices: DevicesFile =
                legion_core::config::parse(Path::new("devices.toml"), text.as_bytes()).unwrap();
            transfer_record_still_authorized(&paths, &Policy::default(), Some(&devices), &record)
        };
        assert!(may_go_on(""));
        assert!(!may_go_on("conflict = true\n"));
        assert!(!may_go_on("role_conflict = true\n"));
    }

    #[tokio::test]
    async fn after_a_startup_timeout_the_answer_follows_the_job_and_not_the_stop() {
        type Stop = fn() -> Result<procid::KillTreeReport, OsError>;
        let stopped: Stop = || {
            Ok(procid::KillTreeReport {
                all_gone: true,
                survivors: Vec::new(),
                unverified_survivors: Vec::new(),
            })
        };
        let left_over: Stop = || {
            Ok(procid::KillTreeReport {
                all_gone: false,
                survivors: vec![procid::current().unwrap()],
                unverified_survivors: Vec::new(),
            })
        };
        let not_stopped: Stop = || {
            Err(OsError::Platform {
                detail: "simulated stop failure".into(),
            })
        };
        for (stop, reason) in [
            (stopped, "was stopped"),
            (left_over, "left processes"),
            (not_stopped, "simulated stop failure"),
        ] {
            let survivors = stop().map_or(0, |report| report.survivors.len());
            let details = |err: ErrorBody| {
                assert_eq!(err.code, ErrorCode::Timeout);
                assert!(err.message.contains(reason), "{err:?}");
                let details = err.details.unwrap();
                assert_eq!(details["id"], json!("job-1"));
                assert_eq!(details["survivors"].as_array().unwrap().len(), survivors);
                details["started"].clone()
            };

            // Never marked: the record keeps whatever is left of the supervisor from running it.
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let answer = after_trouble(dir, "job-1", startup_timeout(stop())).await;
            assert_eq!(details(answer.unwrap_err()), json!(false));
            assert!(read_exit_record(dir).unwrap().startup_failed);

            // The lock is held, and nobody can tell by whom.
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let lock = FileLock::try_lock_exclusive(dir.join(LOCK_FILE)).unwrap();
            let answer = after_trouble(dir, "job-1", startup_timeout(stop())).await;
            assert_eq!(details(answer.unwrap_err()), Value::Null);
            assert!(!dir.join(store::EXIT_FILE).exists());

            // Marked just before it was stopped, or still running. Both are starts with a reason.
            mark_started(dir).unwrap();
            for lock in [Some(lock), None] {
                let answer = after_trouble(dir, "job-1", startup_timeout(stop())).await;
                assert!(answer.unwrap().contains(reason));
                drop(lock);
            }
            assert!(!dir.join(store::EXIT_FILE).exists());
        }
    }

    #[tokio::test]
    async fn a_supervisor_that_never_gets_ready_is_given_up_and_kept_from_running_the_job() {
        let sleep = if cfg!(windows) {
            "Start-Sleep 30"
        } else {
            "sleep 30"
        };
        // A lock that is held but not followed by the mark is no start, however long it is held.
        for held in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let lock = held.then(|| FileLock::try_lock_exclusive(dir.join(LOCK_FILE)).unwrap());
            let handle =
                spawn_detached(DetachOptions::new(CommandSpec::shell(sleep)).name("never-ready"))
                    .await
                    .unwrap();
            let patience = MARK_TIMEOUT + Duration::from_millis(500);
            let begun = Instant::now();
            let trouble = wait_for_supervisor(dir, &handle, patience).await.unwrap();
            assert!(begun.elapsed() >= patience);
            assert_eq!(trouble.code, ErrorCode::Timeout);
            let err = after_trouble(dir, "job-1", trouble).await.unwrap_err();
            let started = if held { Value::Null } else { json!(false) };
            assert_eq!(err.details.unwrap()["started"], started);
            assert_eq!(read_exit_record(dir).is_some(), !held);
            drop(lock);
        }
    }

    #[tokio::test]
    async fn concurrent_job_start_with_same_key_while_launching_returns_same_id_and_starts_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::under(tmp.path());
        let state_dir = paths.state_dir().to_path_buf();

        let launch_count = Arc::new(AtomicUsize::new(0));
        let launch_entered = Arc::new(Notify::new());
        let release_launch = Arc::new(Notify::new());

        struct TestStartTool {
            spec: legion_core::proto::ToolSpec,
            count: Arc<AtomicUsize>,
            entered: Arc<Notify>,
            release: Arc<Notify>,
            state_dir: PathBuf,
        }

        impl legion_core::Tool for TestStartTool {
            fn spec(&self) -> &legion_core::proto::ToolSpec {
                &self.spec
            }

            fn call<'a>(
                &'a self,
                ctx: &'a Ctx,
                args: serde_json::Value,
            ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
                Box::pin(async move {
                    let parsed: StartArgs = legion_core::parse_args("job.start_test", args)?;
                    let count = Arc::clone(&self.count);
                    let entered = Arc::clone(&self.entered);
                    let release = Arc::clone(&self.release);
                    let state = self.state_dir.clone();
                    let started = start_with_launcher(ctx, parsed, move |options| {
                        Box::pin(async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            let job_id = options.name.expect("job.start sets name to job id");
                            let dir = job_dir(&state, &job_id);
                            entered.notify_one();
                            release.notified().await;
                            let exit = ExitRecord {
                                outcome: ExitOutcome::Succeeded,
                                exit_code: Some(0),
                                signal: None,
                                finished: now_rfc3339(),
                                forced: false,
                                startup_failed: false,
                                detail: None,
                                result: None,
                                error: None,
                            };
                            write_exit_record(&dir, &exit).unwrap();
                            Ok(DetachHandle {
                                process: procid::current().unwrap(),
                                root_start_key: None,
                                systemd_unit: None,
                                windows_job: None,
                                marker: None,
                                warnings: Vec::new(),
                            })
                        })
                    })
                    .await?;
                    Ok(serde_json::to_value(started).unwrap())
                })
            }
        }

        let mut registry = Registry::new();
        register(&mut registry);
        registry.add(TestStartTool {
            spec: legion_core::proto::ToolSpec {
                name: "job.start_test".to_owned(),
                description: "test-only job.start with controllable launcher".to_owned(),
                effect: Effect::Exec,
                input_schema: legion_core::input_schema::<StartArgs>(),
            },
            count: Arc::clone(&launch_count),
            entered: Arc::clone(&launch_entered),
            release: Arc::clone(&release_launch),
            state_dir,
        });

        let node = Arc::new(legion_core::Node::new(paths, registry));
        let args = json!({
            "cmd": "echo hello",
            "key": "same-launch-key",
        });

        // Start call #1 in the background; wait until it has written `job.json` with its explicit
        // launching state and paused inside the detached launcher.
        let node1 = Arc::clone(&node);
        let args1 = args.clone();
        let first_task = tokio::spawn(async move {
            node1
                .call(legion_core::Call::new(
                    legion_core::Door::Cli,
                    "job.start_test",
                    args1,
                ))
                .await
        });
        launch_entered.notified().await;

        // While call #1 is still launching, call #2 with the same key must return the exact same
        // job id with `existing: true` and `state: "starting"` without invoking a second launcher.
        let second = node
            .call(legion_core::Call::new(
                legion_core::Door::Cli,
                "job.start_test",
                args,
            ))
            .await
            .unwrap();
        let second_id = second["id"].as_str().unwrap().to_owned();
        assert_eq!(second["existing"], json!(true), "{second:#}");
        assert_eq!(second["state"], json!("starting"), "{second:#}");

        // `job.status` also reports `"starting"` (not `"interrupted"`) while call #1 is launching.
        let mid_status = node
            .call(legion_core::Call::new(
                legion_core::Door::Cli,
                "job.status",
                json!({ "id": &second_id }),
            ))
            .await
            .unwrap();
        assert_eq!(mid_status["state"], json!("starting"), "{mid_status:#}");

        // Release call #1 and verify both calls returned the same id and only one supervisor ran.
        release_launch.notify_one();
        let first = first_task.await.unwrap().unwrap();
        assert_eq!(first["id"].as_str().unwrap(), second_id);
        assert_eq!(first["existing"], json!(false), "{first:#}");
        assert_eq!(
            launch_count.load(Ordering::SeqCst),
            1,
            "exactly one supervisor should have been launched"
        );
    }

    type Launch = dyn Fn(&Path) -> Result<DetachHandle, OsError> + Send + Sync;

    /// `job.start` with `launch`, which gets the job's folder, in place of the launcher.
    struct LaunchedBy {
        spec: ToolSpec,
        launch: std::sync::Arc<Launch>,
    }

    impl legion_core::Tool for LaunchedBy {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn call<'a>(
            &'a self,
            ctx: &'a Ctx,
            args: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                let args: StartArgs = legion_core::parse_args("job.start_test", args)?;
                let state_dir = ctx.paths().state_dir().to_path_buf();
                let launch = std::sync::Arc::clone(&self.launch);
                let started = start_with_launcher(ctx, args, move |options| {
                    let id = options.name.unwrap();
                    let CommandSpec::Argv { args, .. } = options.command else {
                        panic!("the supervisor is not started through a shell");
                    };
                    assert_eq!(supervise::parse_args(&args[1..]).unwrap().0, id);
                    assert!(args.contains(&MARKS_START_FLAG.into()), "{args:?}");
                    let dir = job_dir(&state_dir, &id);
                    Box::pin(async move { launch(&dir) })
                })
                .await?;
                Ok(serde_json::to_value(started).unwrap())
            })
        }
    }

    fn node_launching(
        root: &Path,
        launch: impl Fn(&Path) -> Result<DetachHandle, OsError> + Send + Sync + 'static,
    ) -> legion_core::Node {
        let mut registry = Registry::new();
        register(&mut registry);
        registry.add(LaunchedBy {
            spec: ToolSpec {
                name: "job.start_test".to_owned(),
                description: "job.start with a launcher of the test".to_owned(),
                effect: Effect::Exec,
                input_schema: legion_core::input_schema::<StartArgs>(),
            },
            launch: std::sync::Arc::new(launch),
        });
        legion_core::Node::new(Paths::under(root), registry)
    }

    async fn start_once(node: &legion_core::Node) -> Result<Value, ErrorBody> {
        let args = json!({"cmd": "echo hello", "key": "once"});
        node.call(legion_core::Call::new(
            legion_core::Door::Cli,
            "job.start_test",
            args,
        ))
        .await
    }

    fn lost_track() -> OsError {
        OsError::Platform {
            detail: "the launcher lost track of it".to_owned(),
        }
    }

    fn dead_process() -> DetachHandle {
        DetachHandle {
            process: procid::ProcessId {
                pid: u32::MAX,
                start_time: 1,
            },
            root_start_key: None,
            systemd_unit: None,
            windows_job: None,
            marker: None,
            warnings: Vec::new(),
        }
    }

    fn finished(dir: &Path) {
        let exit = ExitRecord {
            outcome: ExitOutcome::Failed,
            exit_code: Some(7),
            signal: None,
            finished: now_rfc3339(),
            forced: false,
            startup_failed: false,
            detail: None,
            result: None,
            error: None,
        };
        write_exit_record(dir, &exit).unwrap();
    }

    /// Makes a file of the job impossible to write, also for root.
    fn block(path: &Path) {
        let _ = std::fs::remove_file(path);
        std::fs::create_dir(path).unwrap();
        std::fs::write(path.join("in-the-way"), b"").unwrap();
    }

    /// Lets the launch of the only job lie so far back that nobody waits for it any more.
    fn expire_launch(state_dir: &Path) -> PathBuf {
        let (dir, mut record) = load_all_records(state_dir).unwrap().remove(0);
        record.launching.as_mut().unwrap().deadline = "2026-01-01T00:00:00.000Z".to_owned();
        write_job_record(&dir, &record).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_failed_launch_says_what_became_of_the_job() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        enum Answer {
            Started(&'static str),
            NotStarted,
            Unknown,
        }
        // What the launcher leaves in the job's folder, and a lock that stays held.
        type Leave = fn(&Path) -> Option<FileLock>;
        let cases: [(&str, Leave, Answer); 7] = [
            (
                "a running supervisor",
                |dir| {
                    let lock = FileLock::try_lock_exclusive(dir.join(LOCK_FILE)).unwrap();
                    mark_started(dir).unwrap();
                    Some(lock)
                },
                Answer::Started("running"),
            ),
            (
                "a finished job",
                |dir| {
                    finished(dir);
                    None
                },
                Answer::Started("failed"),
            ),
            (
                "a supervisor that died while the job ran",
                |dir| {
                    drop(FileLock::try_lock_exclusive(dir.join(LOCK_FILE)).unwrap());
                    mark_started(dir).unwrap();
                    None
                },
                Answer::Started("interrupted"),
            ),
            ("nothing", |_| None, Answer::NotStarted),
            (
                "a reader that holds the lock",
                |dir| Some(FileLock::try_lock_shared(dir.join(LOCK_FILE)).unwrap()),
                Answer::Unknown,
            ),
            (
                "a lock that cannot be taken",
                |dir| {
                    block(&dir.join(LOCK_FILE));
                    None
                },
                Answer::Unknown,
            ),
            (
                "no way to write the record",
                |dir| {
                    block(&dir.join(store::EXIT_FILE));
                    None
                },
                Answer::Unknown,
            ),
        ];
        for (left, leave, answer) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let state_dir = Paths::under(tmp.path()).state_dir().to_path_buf();
            let launches = Arc::new(AtomicUsize::new(0));
            let held = Mutex::new(Vec::new());
            let count = Arc::clone(&launches);
            let node = node_launching(tmp.path(), move |dir| {
                count.fetch_add(1, Ordering::SeqCst);
                held.lock().unwrap().push(leave(dir));
                Err(lost_track())
            });

            let first = start_once(&node).await;
            let again = start_once(&node).await;
            let launches = launches.load(Ordering::SeqCst);
            match answer {
                Answer::Started(state) => {
                    let first = first.unwrap();
                    assert_eq!(first["state"], json!(state), "{left}: {first:#}");
                    let warning = first["warnings"][0].as_str().unwrap();
                    assert!(warning.contains("lost track of it"), "{left}: {first:#}");
                    let again = again.unwrap();
                    assert_eq!(again["id"], first["id"], "{left}");
                    assert_eq!(again["state"], first["state"], "{left}");
                    assert_eq!(launches, 1, "{left}: the job was started twice");
                }
                Answer::NotStarted => {
                    for err in [first.unwrap_err(), again.unwrap_err()] {
                        let details = err.details.unwrap();
                        assert_eq!(details["started"], json!(false), "{left}: {details:#}");
                        let dir = job_dir(&state_dir, details["id"].as_str().unwrap());
                        // What keeps a supervisor that comes late from running the command.
                        assert!(read_exit_record(&dir).unwrap().startup_failed);
                        assert!(!probe_lock(&dir).1, "the lock was not given back");
                    }
                    assert_eq!(launches, 2, "a job that never ran may be started again");
                }
                Answer::Unknown => {
                    let err = first.unwrap_err();
                    assert!(err.message.contains("lost track of it"), "{left}: {err:?}");
                    let details = err.details.unwrap();
                    assert_eq!(details["started"], Value::Null, "{left}: {details:#}");
                    let again = again.unwrap();
                    assert_eq!(again["id"], details["id"], "{left}");
                    assert_eq!(again["state"], json!("starting"), "{left}");
                    assert_eq!(launches, 1, "{left}: the job was started twice");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_key_is_free_again_only_once_its_job_can_no_longer_run() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = Paths::under(tmp.path()).state_dir().to_path_buf();
        let launches = AtomicUsize::new(0);
        let node = node_launching(tmp.path(), move |dir| {
            if launches.fetch_add(1, Ordering::SeqCst) == 0 {
                block(&dir.join(store::EXIT_FILE));
                return Err(lost_track());
            }
            finished(dir);
            Ok(dead_process())
        });
        let unknown = start_once(&node).await.unwrap_err().details.unwrap();
        let dir = expire_launch(&state_dir);

        // The launcher took the lock, which is no sign that the job ran; nor is it settled yet.
        let still = start_once(&node).await.unwrap_err().details.unwrap();
        assert_eq!(still["id"], unknown["id"]);
        assert_eq!(still["started"], Value::Null);

        std::fs::remove_dir_all(dir.join(store::EXIT_FILE)).unwrap();
        let replaced = start_once(&node).await.unwrap();
        assert_eq!(replaced["existing"], json!(false), "{replaced:#}");
        assert_ne!(replaced["id"], unknown["id"]);
        assert!(read_exit_record(&dir).unwrap().startup_failed);
    }

    #[tokio::test]
    async fn a_launch_without_an_error_says_what_became_of_the_job() {
        // The handle cannot be recorded, which does not undo the start.
        let tmp = tempfile::tempdir().unwrap();
        let node = node_launching(tmp.path(), |dir| {
            finished(dir);
            block(&dir.join(store::JOB_FILE));
            Ok(dead_process())
        });
        let started = start_once(&node).await.unwrap();
        assert_eq!(started["state"], json!("failed"), "{started:#}");
        let warning = started["warnings"][0].as_str().unwrap();
        assert!(warning.contains("not recorded"), "{started:#}");

        // Nor can anybody else tell then that something of the job is left without its supervisor.
        let tmp = tempfile::tempdir().unwrap();
        let node = node_launching(tmp.path(), |dir| {
            mark_started(dir).unwrap();
            block(&dir.join(store::JOB_FILE));
            Ok(current_process())
        });
        let started = start_once(&node).await.unwrap();
        assert_eq!(started["state"], json!("interrupted"), "{started:#}");

        // The supervisor ran the job and died before anybody looked.
        let tmp = tempfile::tempdir().unwrap();
        let node = node_launching(tmp.path(), |dir| {
            mark_started(dir).unwrap();
            Ok(dead_process())
        });
        let started = start_once(&node).await.unwrap();
        assert_eq!(started["state"], json!("interrupted"), "{started:#}");

        // It died before it ran the job.
        let tmp = tempfile::tempdir().unwrap();
        let node = node_launching(tmp.path(), |_| Ok(dead_process()));
        let details = start_once(&node).await.unwrap_err().details.unwrap();
        assert_eq!(details["started"], json!(false), "{details:#}");

        // It could not mark the job, said so in the record and ran nothing.
        let tmp = tempfile::tempdir().unwrap();
        let node = node_launching(tmp.path(), |dir| {
            block(&dir.join(STARTED_FILE));
            mark_started(dir).unwrap_err();
            Ok(current_process())
        });
        let err = start_once(&node).await.unwrap_err();
        assert!(err.message.contains("was not run"), "{err:?}");
        assert_eq!(err.details.unwrap()["started"], json!(false));
    }

    /// The real supervisor comes at different times around the launcher's error. Whatever
    /// `job.start` then says has to be true.
    #[tokio::test]
    async fn what_is_said_after_a_launch_error_is_what_happens() {
        use std::sync::{Arc, Mutex, mpsc};

        // PowerShell takes long to start.
        const STEPS: u64 = if cfg!(windows) { 16 } else { 80 };
        const SPREAD: Duration = Duration::from_millis(40);
        const LAUNCH: Duration = Duration::from_millis(15);

        let tmp = tempfile::tempdir().unwrap();
        let supervisors = Arc::new(Mutex::new(Vec::new()));
        let (delays, next_delay) = mpsc::channel::<Option<Duration>>();
        let next_delay = Mutex::new(next_delay);
        let running = Arc::clone(&supervisors);
        let node = node_launching(tmp.path(), move |dir| {
            let id = dir.file_name().unwrap().to_str().unwrap().to_owned();
            let state_dir = dir.parent().unwrap().parent().unwrap().to_path_buf();
            let delay = next_delay.lock().unwrap().recv().unwrap();
            let supervisor = std::thread::spawn(move || {
                std::thread::sleep(delay.unwrap_or_default());
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime
                    .block_on(supervise::supervise(&state_dir, &id))
                    .unwrap();
            });
            if delay.is_some() {
                std::thread::sleep(LAUNCH);
                running.lock().unwrap().push(supervisor);
            } else {
                supervisor.join().unwrap();
            }
            Err(lost_track())
        });

        let (mut started, mut refused) = (0, 0);
        // First one that is done before the error, last one that comes long after the answer.
        let spread = (0..STEPS).map(|step| Some(SPREAD * step as u32 / STEPS as u32));
        let all = [None]
            .into_iter()
            .chain(spread)
            .chain([Some(Duration::from_secs(1))]);
        for (step, delay) in all.enumerate() {
            let ran = tmp.path().join(format!("ran-{step}"));
            let cmd = if cfg!(windows) {
                format!("Set-Content -LiteralPath '{}' -Value ran", ran.display())
            } else {
                format!("printf ran > '{}'", ran.display())
            };
            delays.send(delay).unwrap();
            let answer = node
                .call(legion_core::Call::new(
                    legion_core::Door::Cli,
                    "job.start_test",
                    json!({"cmd": cmd}),
                ))
                .await;
            for supervisor in supervisors.lock().unwrap().drain(..) {
                supervisor.join().unwrap();
            }
            match answer {
                Ok(answer) => {
                    assert!(ran.exists(), "{delay:?}: did not run: {answer:#}");
                    started += 1;
                }
                Err(err) => {
                    let details = err.details.unwrap();
                    // On a slow machine the supervisor may need more than a second to mark it.
                    if details["started"] == json!(false) {
                        assert!(!ran.exists(), "{delay:?}: ran all the same");
                        refused += 1;
                    }
                }
            }
        }
        assert!(
            started > 0 && refused > 0,
            "{started} started, {refused} refused"
        );
    }

    fn current_process() -> DetachHandle {
        DetachHandle {
            process: procid::current().unwrap(),
            ..dead_process()
        }
    }

    /// A supervisor has the job only once it has marked it: until then it can still give up.
    #[tokio::test]
    async fn a_held_lock_alone_is_not_yet_a_start() {
        let tmp = tempfile::tempdir().unwrap();
        let node = node_launching(tmp.path(), |dir| {
            let lock = FileLock::try_lock_exclusive(dir.join(LOCK_FILE)).unwrap();
            let dir = dir.to_path_buf();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                // As another call does that settles the job, or a supervisor that cannot mark it.
                settle_start(&dir, Ok(lock), "It was not run.");
            });
            Ok(current_process())
        });
        let err = start_once(&node).await.unwrap_err();
        assert!(err.message.contains("was not run"), "{err:?}");
        assert_eq!(err.details.unwrap()["started"], json!(false));
    }

    /// A job of which nobody knows whether it started has not ended, however long ago that was,
    /// and reading it does not end it.
    #[tokio::test]
    async fn an_unknown_start_ends_only_when_it_is_settled() {
        #[derive(Debug, PartialEq)]
        enum Then {
            Nothing,
            Cancel { force: bool },
        }
        for then in [
            Then::Nothing,
            Then::Cancel { force: false },
            Then::Cancel { force: true },
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let state_dir = Paths::under(tmp.path()).state_dir().to_path_buf();
            let reader = std::sync::Arc::new(std::sync::Mutex::new(None));
            let held = std::sync::Arc::clone(&reader);
            let node = node_launching(tmp.path(), move |dir| {
                let lock = FileLock::try_lock_shared(dir.join(LOCK_FILE)).unwrap();
                *held.lock().unwrap() = Some(lock);
                Err(lost_track())
            });
            let call = async |tool: &str, args: Value| {
                node.call(legion_core::Call::new(legion_core::Door::Cli, tool, args))
                    .await
                    .unwrap()
            };
            let unknown = start_once(&node).await.unwrap_err().details.unwrap();
            assert_eq!(unknown["started"], Value::Null);
            reader.lock().unwrap().take();
            let dir = expire_launch(&state_dir);
            let id = unknown["id"].clone();

            let status = call("job.status", json!({"id": id})).await;
            assert_eq!(status["state"], json!("starting"), "{status:#}");
            let detail = status["detail"].as_str().unwrap();
            assert!(detail.contains("may still run"), "{status:#}");
            let list = call("job.list", json!({})).await;
            assert_eq!(list["jobs"][0]["state"], json!("starting"), "{list:#}");
            let wait = call("job.wait", json!({"id": id, "timeout_s": 0.2})).await;
            assert_eq!(wait["timed_out"], json!(true), "{wait:#}");
            assert!(
                !dir.join(store::EXIT_FILE).exists(),
                "reading wrote a record"
            );

            let end = match then {
                Then::Nothing => "succeeded",
                Then::Cancel { force } => {
                    let args = json!({"id": id, "force": force});
                    let cancelled = call("job.cancel", args).await;
                    assert_eq!(cancelled["state"], json!("cancelled"), "{cancelled:#}");
                    "cancelled"
                }
            };
            // The supervisor comes after all.
            supervise::supervise(&state_dir, id.as_str().unwrap())
                .await
                .unwrap();
            let status = call("job.status", json!({"id": id})).await;
            assert_eq!(status["state"], json!(end), "{then:?}: {status:#}");
            assert_eq!(dir.join(STARTED_FILE).exists(), then == Then::Nothing);
        }
    }
}

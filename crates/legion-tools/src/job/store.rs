//! On-disk job state under `<state dir>/jobs/<id>/`, liveness checks, idempotency lookup, and
//! retention pruning.
//!
//! Every read operation is strictly read-only: it never creates `<state dir>/jobs`, `jobs.lock`,
//! or a job's `lock` file. Liveness is proven by attempting a non-blocking shared kernel lock on
//! an already-existing `lock` file, with a second check of `exit.json` whenever the lock is free
//! so a supervisor exiting between the two checks never looks interrupted.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use legion_core::proto::{ErrorBody, ErrorCode};
use legion_os::OsError;
use legion_os::atomic::{WriteOptions, write_atomic, write_sync_state};
use legion_os::detach::{DetachHandle, detached_active};
use legion_os::lock::{FileLock, LockMode};
use legion_os::procid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::platform;

/// Subdirectory of `<state dir>` holding one directory per job.
pub(super) const JOBS_DIR: &str = "jobs";
/// Node-wide kernel lock serializing job creation, idempotent key checks, and retention.
pub(super) const JOBS_LOCK: &str = "jobs.lock";
/// Job metadata written atomically before the supervisor starts.
pub(super) const JOB_FILE: &str = "job.json";
/// Private environment values for the job; never copied into `job.json` or replies.
pub(super) const ENV_FILE: &str = "env.json";
/// Exit record written atomically when the command finishes or is forcefully stopped.
pub(super) const EXIT_FILE: &str = "exit.json";
/// Placeholder file allocated by the supervisor on startup and removed immediately before
/// `exit.json` is written so a full disk cannot lose a finished job's exit code.
pub(super) const EXIT_RESERVE_FILE: &str = "exit.reserve";
/// Size of [`EXIT_RESERVE_FILE`] in bytes (16 KiB, comfortably above any `exit.json`).
pub(super) const EXIT_RESERVE_BYTES: usize = 16 * 1024;
/// Combined stdout and stderr output appended as chunks arrive.
pub(super) const LOG_FILE: &str = "output.log";
/// Single rotated segment holding the previous [`MAX_LOG_FILE_BYTES`] chunk of output.
pub(super) const LOG_ROTATED_FILE: &str = "output.log.1";
/// Rotation metadata recording how many earliest log bytes were dropped.
pub(super) const LOG_META_FILE: &str = "output.meta";
/// Maximum size of a single `output.log` segment before rotating once to `output.log.1` (256 MiB).
/// At most twice this cap is kept on disk across `output.log.1` and `output.log`.
pub(super) const MAX_LOG_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Kernel lock file held exclusively by the supervisor for its whole life.
pub(super) const LOCK_FILE: &str = "lock";
/// Written by the supervisor under the job's lock before it runs anything, and never removed: what
/// says that the job ran. The lock file does not, because recording a failed start creates it too.
pub(super) const STARTED_FILE: &str = "started";
/// Cancel request marker file polled by the supervisor.
pub(super) const CANCEL_FILE: &str = "cancel";
/// Atomic progress snapshot written by transfer job supervisors.
pub(super) const PROGRESS_FILE: &str = "progress.json";
/// Prefix used for atomic tombstone renames when pruning expired or excess job directories.
/// Leading `.` cannot occur in any validated job id.
const TOMBSTONE_PREFIX: &str = ".deleting-";

/// Maximum number of finished jobs retained when starting a new job.
pub(super) const RETENTION_MAX_FINISHED: usize = 200;
/// Maximum age of finished jobs retained when starting a new job (30 days in milliseconds).
pub(super) const RETENTION_MAX_AGE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// How long the launch of a record of an older version, which names no deadline, may take.
const STARTING_GRACE: jiff::SignedDuration = jiff::SignedDuration::from_secs(25);
/// How long a same-key start or a power action waits for the lock of a job it settles.
const SETTLE_WAIT: Duration = Duration::from_millis(250);
/// Maximum characters kept in `job.list`'s command summary.
const COMMAND_SUMMARY_CHARS: usize = 200;
/// Maximum characters for a derived default job name.
const DEFAULT_NAME_CHARS: usize = 60;
/// Maximum length accepted for a job identifier.
const MAX_JOB_ID_LEN: usize = 128;

/// Process-local counter mixed into generated job IDs so tight back-to-back starts stay unique.
static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Derived lifecycle state of a background job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// The job is recorded, and its supervisor has not run it yet but still may.
    Starting,
    /// The supervisor holds the job's kernel lock and is running the command.
    Running,
    /// The command exited with code 0.
    Succeeded,
    /// The command exited with a non-zero code, ended on a signal, or failed to start.
    Failed,
    /// The job was stopped via `job.cancel`.
    Cancelled,
    /// The job ran and has no exit record, and its supervisor's lock is free (the supervisor died),
    /// or the machine rebooted.
    Interrupted,
}

impl JobState {
    /// Whether the job may still be making progress or starting up.
    pub(super) fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running)
    }
}

/// Terminal outcome written into `exit.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExitOutcome {
    Succeeded,
    Failed,
    Cancelled,
}

impl From<ExitOutcome> for JobState {
    fn from(outcome: ExitOutcome) -> Self {
        match outcome {
            ExitOutcome::Succeeded => JobState::Succeeded,
            ExitOutcome::Failed => JobState::Failed,
            ExitOutcome::Cancelled => JobState::Cancelled,
        }
    }
}

/// Explicit launching state written into `job.json` while `job.start` is launching the detached
/// supervisor and waiting for it to acquire `lock`.
///
/// While `now < deadline`, `find_by_key` returns this job so retries with the same `key` never start
/// a second supervisor. After that, such a retry settles first whether the job can still run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LaunchingState {
    /// RFC 3339 UTC deadline until which the launch is considered in progress.
    pub deadline: String,
}

/// What kind of work a background job runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// A command started by `job.start`.
    #[default]
    Exec,
    /// A file or tree transfer started by `fs.transfer` with `background: true`.
    Transfer,
}

/// Progress snapshot reported for a transfer job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobProgress {
    /// Bytes moved so far (monotonic within one attempt; resets if a stale partial restarts from
    /// offset 0 on a new attempt).
    pub bytes_done: u64,
    /// Total bytes expected across the transfer, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_total: Option<u64>,
    /// Files completed so far (monotonic within one run).
    pub files_done: u64,
    /// Total files expected across the transfer, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_total: Option<u64>,
    /// Path currently being transferred, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    /// Recent transfer rate in bytes per second.
    pub rate: u64,
    /// 1-based attempt number, included when a file transfer restarted from offset 0 (such as
    /// after a stale partial failed hash verification).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
}

/// On-disk progress snapshot stored in `<state dir>/jobs/<id>/progress.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProgressFile {
    #[serde(flatten)]
    pub progress: JobProgress,
    /// Refined human-readable title once the transfer knows the item count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// On-disk record stored in `<state dir>/jobs/<id>/job.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct JobRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: JobKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env_names: Vec<String>,
    pub principal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transfer_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transfer_has_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_local_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_local_to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transfer_move: bool,
    pub created: String,
    pub boot_id: String,
    #[serde(default)]
    pub exclusive: bool,
    /// `true` when the job's supervisor writes [`STARTED_FILE`]; jobs of older versions lack it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub marks_start: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launching: Option<LaunchingState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detach: Option<DetachHandle>,
}

/// On-disk completion record stored in `<state dir>/jobs/<id>/exit.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ExitRecord {
    pub outcome: ExitOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub finished: String,
    #[serde(default)]
    pub forced: bool,
    /// `true` when the job never ran. Its supervisor runs nothing once this record exists.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub startup_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Tool result payload when the job returns structured data (such as a transfer report).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Structured error returned by a failing tool job (such as a background transfer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

/// Status derived on read from `job.json`, `exit.json`, `lock`, `detached_active`, and
/// `output.log`.
#[derive(Clone, Debug)]
pub(super) struct DerivedStatus {
    pub state: JobState,
    pub supervised: Option<bool>,
    pub startup_failed: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub finished: Option<String>,
    pub duration_s: Option<f64>,
    pub output_bytes: u64,
    pub detail: Option<String>,
    pub result: Option<serde_json::Value>,
    pub error: Option<ErrorBody>,
}

/// An exclusive background job that is currently starting or running on this node.
///
/// Busy checks (such as `power.*`) call [`super::exclusive_running_jobs`] to see which exclusive
/// jobs are holding the machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExclusiveJob {
    /// The job's identifier.
    pub id: String,
    /// The job's name.
    pub name: String,
    /// When the job was started (RFC 3339 UTC).
    pub since: String,
    /// Whether its launch had all its time without showing that the job runs.
    pub overdue: bool,
}

/// Current UTC time as RFC 3339 to the millisecond, matching the audit log.
pub(super) fn now_rfc3339() -> String {
    format_timestamp(jiff::Timestamp::now())
}

/// Formats `ts` as RFC 3339 UTC to the millisecond.
pub(super) fn format_timestamp(ts: jiff::Timestamp) -> String {
    ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Parses an RFC 3339 timestamp string.
pub(super) fn parse_timestamp(text: &str) -> Option<jiff::Timestamp> {
    text.trim().parse().ok()
}

/// Directory containing all job subdirectories under `state_dir`.
pub(super) fn jobs_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(JOBS_DIR)
}

/// Path to the node-wide jobs lock file beside `jobs/`.
pub(super) fn jobs_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(JOBS_LOCK)
}

/// Directory for one job. Caller must validate `id` first with [`validate_job_id`].
pub(super) fn job_dir(state_dir: &Path, id: &str) -> PathBuf {
    jobs_dir(state_dir).join(id)
}

/// Ensures `id` is a safe single path segment and valid systemd unit suffix.
pub(super) fn validate_job_id(id: &str) -> Result<(), ErrorBody> {
    let valid = !id.is_empty()
        && id.len() <= MAX_JOB_ID_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if !valid {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("{id:?} is not a valid job id."),
        )
        .with_hint("Pass a job id returned by `job.start` or `job.list`.")
        .with_details(json!({"field": "id"})));
    }
    Ok(())
}

/// Generates a short, unique, time-sortable identifier safe for filenames and systemd unit names.
///
/// Format: 9 zero-padded base-36 characters of Unix epoch milliseconds followed by `-` and 6
/// base-36 characters hashed from OS entropy, process id, nanoseconds, and a monotonic counter.
pub(super) fn generate_job_id() -> String {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX);
    let nanos = since_epoch.subsec_nanos();
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();

    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(millis);
    hasher.write_u32(nanos);
    hasher.write_u64(seq);
    hasher.write_u32(pid);
    let seed_a = hasher.finish();
    let seed_b = RandomState::new().build_hasher().finish();

    let mut material = [0u8; 36];
    material[0..8].copy_from_slice(&millis.to_be_bytes());
    material[8..12].copy_from_slice(&nanos.to_be_bytes());
    material[12..20].copy_from_slice(&seq.to_be_bytes());
    material[20..28].copy_from_slice(&seed_a.to_be_bytes());
    material[28..36].copy_from_slice(&seed_b.to_be_bytes());
    let digest = blake3::hash(&material);
    let mut rand_bytes = [0u8; 8];
    rand_bytes.copy_from_slice(&digest.as_bytes()[..8]);
    let entropy = u64::from_be_bytes(rand_bytes) % 2_176_782_336; // 36^6

    format!("{}-{}", encode_base36(millis, 9), encode_base36(entropy, 6))
}

fn encode_base36(mut value: u64, width: usize) -> String {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = vec![b'0'; width];
    for slot in out.iter_mut().rev() {
        let digit = usize::try_from(value % 36).unwrap_or(0);
        *slot = ALPHABET[digit];
        value /= 36;
    }
    String::from_utf8(out).unwrap_or_default()
}

/// Derives a readable default name when `job.start` is called without `name`.
pub(super) fn default_job_name(
    cmd: Option<&str>,
    argv: Option<&[String]>,
    fallback_id: &str,
) -> String {
    let raw = match (cmd, argv) {
        (Some(cmd), _) => cmd.split_whitespace().next().unwrap_or_default(),
        (None, Some(argv)) => argv.first().map(String::as_str).unwrap_or_default(),
        (None, None) => "",
    };
    let stem = Path::new(raw)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(raw)
        .trim();
    if stem.is_empty() {
        fallback_id.to_owned()
    } else {
        cut_chars(stem, DEFAULT_NAME_CHARS)
    }
}

/// Formats a job's command for `job.list`, cut at 200 characters on a character boundary.
pub(super) fn command_summary(record: &JobRecord, title_override: Option<&str>) -> String {
    if record.kind == JobKind::Transfer {
        let title = title_override
            .or(record.title.as_deref())
            .unwrap_or(&record.name);
        return cut_chars(title, COMMAND_SUMMARY_CHARS);
    }
    let full = match (&record.cmd, &record.argv) {
        (Some(cmd), _) => cmd.clone(),
        (None, Some(argv)) => argv.join(" "),
        (None, None) => String::new(),
    };
    cut_chars(&full, COMMAND_SUMMARY_CHARS)
}

/// Returns the first `max` Unicode scalar values of `text`, appending `…` when cut.
pub(super) fn cut_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Returns the standard `not_found` error for a missing or hidden job id.
pub(super) fn not_found_job(id: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::NotFound,
        format!("There is no job with id {id:?} on this machine."),
    )
    .with_hint("Run `job.list` to see the jobs recorded on this node.")
    .with_details(json!({"id": id}))
}

/// Reads `<job_dir>/job.json`, returning `not_found` with a hint to `job.list` when absent.
pub(super) fn read_job_record(dir: &Path, id: &str) -> Result<JobRecord, ErrorBody> {
    let path = dir.join(JOB_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(not_found_job(id));
        }
        Err(err) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Cannot read job record {}: {err}.", path.display()),
            ));
        }
    };
    serde_json::from_slice(&bytes).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Job record {} is not valid JSON: {err}.", path.display()),
        )
    })
}

/// Reads `<job_dir>/exit.json` if it exists and parses.
pub(super) fn read_exit_record(dir: &Path) -> Option<ExitRecord> {
    let bytes = fs::read(dir.join(EXIT_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Reads `<job_dir>/progress.json` if it exists and parses.
pub(super) fn read_progress_file(dir: &Path) -> Option<ProgressFile> {
    let bytes = fs::read(dir.join(PROGRESS_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Atomically writes `<job_dir>/progress.json` with owner-only permissions.
pub(super) fn write_progress_file(dir: &Path, progress: &ProgressFile) -> Result<(), ErrorBody> {
    let path = dir.join(PROGRESS_FILE);
    let bytes = serde_json::to_vec(progress).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Cannot serialize job progress: {err}."),
        )
    })?;
    write_atomic(&path, &bytes, WriteOptions::with_mode(0o600)).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot write job progress {}: {err}.", path.display()),
        )
    })
}

/// Reads `<job_dir>/env.json` if present; returns an empty map when absent.
pub(super) fn read_env_file(dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let path = dir.join(ENV_FILE);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| format!("cannot parse {}: {err}", path.display())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(format!("cannot read {}: {err}", path.display())),
    }
}

/// Atomically writes `<job_dir>/job.json` with owner-only permissions.
pub(super) fn write_job_record(dir: &Path, record: &JobRecord) -> Result<(), ErrorBody> {
    let path = dir.join(JOB_FILE);
    let bytes = serde_json::to_vec_pretty(record).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Cannot serialize job record: {err}."),
        )
    })?;
    write_atomic(&path, &bytes, WriteOptions::with_mode(0o600)).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot write job record {}: {err}.", path.display()),
        )
    })
}

/// Atomically writes `<job_dir>/env.json` with owner-only permissions on Unix (`0o600`).
///
/// On Windows the file has no access control list of its own beyond what its parent directory
/// inherits; the supervisor deletes `env.json` immediately after reading it so secret values sit
/// on disk only for milliseconds rather than for the job's retention period.
pub(super) fn write_env_file(dir: &Path, env: &BTreeMap<String, String>) -> Result<(), ErrorBody> {
    let path = dir.join(ENV_FILE);
    let bytes = serde_json::to_vec(env).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Cannot serialize job environment: {err}."),
        )
    })?;
    write_atomic(&path, &bytes, WriteOptions::with_mode(0o600)).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot write job environment {}: {err}.", path.display()),
        )
    })
}

/// Removes `<job_dir>/env.json` once the supervisor has loaded it (or when startup fails).
pub(super) fn remove_env_file(dir: &Path) {
    let _ = fs::remove_file(dir.join(ENV_FILE));
}

/// Metadata written atomically to `<job_dir>/output.meta` when log rotation discards earlier
/// output beyond `output.log.1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LogMeta {
    #[serde(default)]
    pub dropped_bytes: u64,
}

/// Reads `<job_dir>/output.meta`, defaulting to zero dropped bytes when absent.
pub(super) fn read_log_meta(dir: &Path) -> LogMeta {
    fs::read(dir.join(LOG_META_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Atomically updates `<job_dir>/output.meta` with the total number of dropped log bytes.
pub(super) fn write_log_meta(dir: &Path, dropped_bytes: u64) -> Result<(), ErrorBody> {
    let path = dir.join(LOG_META_FILE);
    let meta = LogMeta { dropped_bytes };
    let bytes = serde_json::to_vec(&meta).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Cannot serialize job log metadata: {err}."),
        )
    })?;
    write_atomic(&path, &bytes, WriteOptions::with_mode(0o600)).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot write log metadata {}: {err}.", path.display()),
        )
    })
}

/// Allocates real incompressible disk blocks in `<job_dir>/exit.reserve` so removing it right
/// before writing `exit.json` guarantees space even if the job fills the filesystem.
pub(super) fn create_exit_reserve(dir: &Path) -> io::Result<()> {
    let path = dir.join(EXIT_RESERVE_FILE);
    let mut file = platform::create_private_file(&path)?;
    // Fill with deterministic incompressible bytes (blake3 XOF) so compressing filesystems such as
    // btrfs or ZFS still allocate real physical blocks.
    let mut buf = [0u8; EXIT_RESERVE_BYTES];
    blake3::Hasher::new()
        .update(b"legion-job-exit-reserve")
        .finalize_xof()
        .fill(&mut buf);
    file.write_all(&buf)?;
    file.sync_all()
}

/// Removes `<job_dir>/exit.reserve` to release reserved disk space right before writing
/// `exit.json` (or on early supervisor exit).
pub(super) fn remove_exit_reserve(dir: &Path) {
    let _ = fs::remove_file(dir.join(EXIT_RESERVE_FILE));
}

/// Total bytes currently stored across `output.log.1` and `output.log`.
pub(super) fn total_log_bytes(dir: &Path) -> u64 {
    let active = fs::metadata(dir.join(LOG_FILE))
        .map(|meta| meta.len())
        .unwrap_or(0);
    let rotated = fs::metadata(dir.join(LOG_ROTATED_FILE))
        .map(|meta| meta.len())
        .unwrap_or(0);
    active.saturating_add(rotated)
}

/// Atomically writes `<job_dir>/exit.json` with owner-only permissions.
///
/// Always removes `<job_dir>/exit.reserve` immediately beforehand so reserved disk blocks are
/// freed for the exit record when the filesystem is full.
pub(super) fn write_exit_record(dir: &Path, exit: &ExitRecord) -> Result<(), ErrorBody> {
    remove_exit_reserve(dir);
    let path = dir.join(EXIT_FILE);
    let bytes = serde_json::to_vec_pretty(exit).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Cannot serialize job exit record: {err}."),
        )
    })?;
    write_atomic(&path, &bytes, WriteOptions::with_mode(0o600)).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot write exit record {}: {err}.", path.display()),
        )
    })
}

/// The exit record of a job that never ran.
fn start_failure(detail: &str) -> ExitRecord {
    ExitRecord {
        outcome: ExitOutcome::Failed,
        exit_code: None,
        signal: None,
        finished: now_rfc3339(),
        forced: false,
        startup_failed: true,
        detail: Some(detail.to_owned()),
        result: None,
        error: None,
    }
}

/// Whether a supervisor that has just taken the lock must leave the job alone: it has an exit
/// record, or another supervisor ran it and died.
pub(super) fn is_decided(dir: &Path) -> Result<bool, String> {
    Ok(has_file(dir, EXIT_FILE)? || has_file(dir, STARTED_FILE)?)
}

/// Whether `job.cancel` has asked the job to stop.
pub(super) fn cancel_requested(dir: &Path) -> Result<bool, String> {
    has_file(dir, CANCEL_FILE)
}

/// Keeps "not there" apart from "cannot look": a supervisor must run nothing in the second case.
fn has_file(dir: &Path, name: &str) -> Result<bool, String> {
    let path = dir.join(name);
    path.try_exists()
        .map_err(|err| format!("cannot look for {}: {err}", path.display()))
}

/// Marks the job as run. The supervisor calls this under the lock and runs nothing if it fails,
/// because nobody could tell afterwards that the job ran.
///
/// Others act on the mark as soon as they see it. So it appears only once its file is safe on the
/// disk, and it is never taken back. If only the folder cannot be synced then, the job runs: that
/// matters only if the power fails at this moment, and some file systems never can.
pub(super) fn mark_started(dir: &Path) -> Result<(), ErrorBody> {
    let path = dir.join(STARTED_FILE);
    write_sync_state(&path, b"", true).map_err(|err| {
        let message = format!(
            "The job was not run because {} cannot be written: {err}.",
            path.display()
        );
        let _ = write_exit_record(dir, &start_failure(&message));
        ErrorBody::new(ErrorCode::Failed, message)
    })
}

/// Whether the supervisor got as far as running the job. Fails if that cannot be looked at.
fn job_ran(dir: &Path, record: &JobRecord) -> Result<bool, String> {
    // All that older versions leave is the lock file.
    let mark = if record.marks_start {
        STARTED_FILE
    } else {
        LOCK_FILE
    };
    has_file(dir, mark)
}

/// What became of a job whose start went wrong.
#[derive(Debug)]
pub(super) enum StartOutcome {
    /// A supervisor has it, or had it.
    Started,
    /// It never ran and never will, for this reason.
    NotStarted(String),
    /// It may have run or may still run; this is why that cannot be told.
    Unknown(String),
}

/// Settles whether a job whose start went wrong has run and, if it has not, records `detail` so
/// that it never will. `lock` is the attempt to take the job's lock exclusively.
///
/// A launch can fail or time out after the supervisor was created, so the error alone says
/// nothing. A supervisor marks the job before it runs it and runs nothing once there is an exit
/// record, both under the lock. So only a record written under the lock with no mark there makes
/// it certain that the job never runs.
pub(super) fn settle_start(
    dir: &Path,
    lock: Result<FileLock, OsError>,
    detail: &str,
) -> StartOutcome {
    if let Some(exit) = read_exit_record(dir) {
        return if exit.startup_failed {
            StartOutcome::NotStarted(exit.detail.unwrap_or_default())
        } else {
            StartOutcome::Started
        };
    }
    match has_file(dir, STARTED_FILE) {
        Ok(true) => return StartOutcome::Started,
        Ok(false) => {}
        Err(why) => return StartOutcome::Unknown(why),
    }
    match lock {
        // Held until the record is there, so that no supervisor begins meanwhile.
        Ok(_held) => match write_exit_record(dir, &start_failure(detail)) {
            Ok(()) => {
                remove_env_file(dir);
                StartOutcome::NotStarted(detail.to_owned())
            }
            // The supervisor may still come, so its environment stays.
            Err(err) => StartOutcome::Unknown(err.message.trim_end_matches('.').to_owned()),
        },
        // Its supervisor, which has not marked it yet, or only a reader.
        Err(OsError::WouldBlock { .. } | OsError::TimedOut { .. }) => {
            StartOutcome::Unknown("its lock is in use".to_owned())
        }
        Err(err) => StartOutcome::Unknown(format!("cannot take its lock: {err}")),
    }
}

/// The answer when nobody can tell whether a job started.
pub(super) fn start_unknown(id: &str, problem: &str, why: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Failed,
        format!("{problem} Whether job {id} started is unknown: {why}."),
    )
    .with_hint(
        "It may still run. Look at `job.status` with this id before you start it again, or make sure that it does not run with `job.cancel`.",
    )
    .with_details(json!({"id": id, "started": null}))
}

/// Atomically writes `<job_dir>/cancel` so the supervisor stops the job promptly.
pub(super) fn write_cancel_request(dir: &Path) -> Result<(), ErrorBody> {
    let path = dir.join(CANCEL_FILE);
    write_atomic(&path, b"cancel\n", WriteOptions::with_mode(0o600)).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Cannot write cancel request {}: {err}.", path.display()),
        )
    })
}

/// Tests whether the supervisor holds the exclusive kernel lock on `<job_dir>/lock` without
/// creating or modifying any file.
///
/// Returns `(lock_file_exists, lock_is_held)`.
pub(super) fn probe_lock(dir: &Path) -> (bool, bool) {
    let lock_path = dir.join(LOCK_FILE);
    // Check existence before calling `try_lock_shared`, because `legion_os::lock` opens with
    // `create(true)` and read tools must never create files.
    if fs::metadata(&lock_path).is_err() {
        return (false, false);
    }
    match FileLock::try_lock_shared(&lock_path) {
        Ok(guard) => {
            let _ = guard.unlock();
            (true, false)
        }
        Err(OsError::WouldBlock { .. }) => (true, true),
        Err(_) => (true, false),
    }
}

/// Intermediate result of synchronous local file/lock inspection before an optional
/// `detached_active` check.
enum LocalInspect {
    Ready(DerivedStatus),
    NeedsTreeCheck {
        handle: DetachHandle,
        created_ts: Option<jiff::Timestamp>,
        output_bytes: u64,
    },
}

/// Whether the launch of `record` has had all the time it may take.
fn launch_overdue(record: &JobRecord, now: jiff::Timestamp) -> bool {
    let deadline = match record.launching {
        Some(ref launching) => parse_timestamp(&launching.deadline),
        None => parse_timestamp(&record.created)
            .and_then(|created| created.checked_add(STARTING_GRACE).ok()),
    };
    deadline.is_none_or(|deadline| now >= deadline)
}

/// Whether the job's launch has had its time and nobody knows yet what became of it.
fn is_overdue(record: &JobRecord, status: &DerivedStatus, now: jiff::Timestamp) -> bool {
    status.state == JobState::Starting && launch_overdue(record, now)
}

/// Checks `legion_os::detach::detached_active` from synchronous code without panicking when
/// invoked inside a Tokio runtime worker thread.
pub(super) fn detached_active_sync(handle: &DetachHandle) -> bool {
    let handle = handle.clone();
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return false;
                };
                rt.block_on(detached_active(&handle)).unwrap_or(false)
            })
            .join()
            .unwrap_or(false)
    })
}

/// Derives a job's live state purely from disk state, kernel locks, and `detached_active` without
/// writing anything (async path for tool handlers).
pub(super) async fn derive_status_async(
    dir: &Path,
    record: &JobRecord,
    current_boot_id: Option<&str>,
    now: jiff::Timestamp,
) -> DerivedStatus {
    match inspect_local(dir, record, current_boot_id, now) {
        LocalInspect::Ready(status) => status,
        LocalInspect::NeedsTreeCheck {
            handle,
            created_ts,
            output_bytes,
        } => {
            let active = detached_active(&handle).await.unwrap_or(false);
            finish_same_boot_unlocked(dir, record, created_ts, output_bytes, active, now)
        }
    }
}

/// Derives a job's live state purely from disk state, kernel locks, and `detached_active` without
/// writing anything (sync path for `exclusive_running_jobs`, retention, and unit tests).
pub(super) fn derive_status(
    dir: &Path,
    record: &JobRecord,
    current_boot_id: Option<&str>,
    now: jiff::Timestamp,
) -> DerivedStatus {
    match inspect_local(dir, record, current_boot_id, now) {
        LocalInspect::Ready(status) => status,
        LocalInspect::NeedsTreeCheck {
            handle,
            created_ts,
            output_bytes,
        } => {
            let active = detached_active_sync(&handle);
            finish_same_boot_unlocked(dir, record, created_ts, output_bytes, active, now)
        }
    }
}

fn inspect_local(
    dir: &Path,
    record: &JobRecord,
    current_boot_id: Option<&str>,
    now: jiff::Timestamp,
) -> LocalInspect {
    let output_bytes = total_log_bytes(dir);
    let created_ts = parse_timestamp(&record.created);

    if let Some(exit) = read_exit_record(dir) {
        return LocalInspect::Ready(derived_from_exit(exit, created_ts, output_bytes));
    }

    // Before the lock: a job marked by then whose lock is free has lost its supervisor.
    let ran = job_ran(dir, record);
    if ran == Ok(true) && probe_lock(dir).1 {
        let duration_s = created_ts.map(|started| elapsed_seconds(started, now));
        return LocalInspect::Ready(DerivedStatus {
            state: JobState::Running,
            supervised: Some(true),
            startup_failed: false,
            exit_code: None,
            signal: None,
            finished: None,
            duration_s,
            output_bytes,
            detail: None,
            result: None,
            error: None,
        });
    }

    // The supervisor writes `exit.json` before releasing `lock`. Re-checking after seeing the lock
    // free closes the window where a job finished cleanly between our first check and the lock
    // probe.
    if let Some(exit) = read_exit_record(dir) {
        return LocalInspect::Ready(derived_from_exit(exit, created_ts, output_bytes));
    }

    let same_boot = current_boot_id.is_none_or(|cur| procid::same_boot(&record.boot_id, cur));
    if !same_boot {
        let detail = interrupted_detail(dir, record, false, created_ts, now);
        return LocalInspect::Ready(DerivedStatus {
            state: JobState::Interrupted,
            supervised: None,
            startup_failed: false,
            exit_code: None,
            signal: None,
            finished: None,
            duration_s: None,
            output_bytes,
            detail: Some(detail),
            result: None,
            error: None,
        });
    }

    // Without a record that it never runs, its supervisor can still come, however late. So it has
    // not ended. Whoever cancels it or starts it again settles that; reading writes nothing.
    // A job of an older version gets no such record, so it ends with its launch, as it did there.
    // Its lock file is there a moment before its supervisor holds the lock.
    // If nobody can look whether it ran, it has not ended as far as anybody knows.
    let may_come = match ran {
        Ok(ran) if record.marks_start => !ran,
        Ok(ran) => (!ran || record.detach.is_none()) && !launch_overdue(record, now),
        Err(_) => true,
    };
    if may_come {
        let duration_s = created_ts.map(|started| elapsed_seconds(started, now));
        return LocalInspect::Ready(DerivedStatus {
            state: JobState::Starting,
            supervised: Some(true),
            startup_failed: false,
            exit_code: None,
            signal: None,
            finished: None,
            duration_s,
            output_bytes,
            detail: launch_overdue(record, now).then(|| {
                "The launch did not finish in time, and the job may still run. `job.cancel` makes sure that it does not."
                    .to_owned()
            }),
            result: None,
            error: None,
        });
    }

    if let Some(handle) = record.detach.clone() {
        return LocalInspect::NeedsTreeCheck {
            handle,
            created_ts,
            output_bytes,
        };
    }

    let detail = interrupted_detail(dir, record, true, created_ts, now);
    LocalInspect::Ready(DerivedStatus {
        state: JobState::Interrupted,
        supervised: None,
        startup_failed: false,
        exit_code: None,
        signal: None,
        finished: None,
        duration_s: None,
        output_bytes,
        detail: Some(detail),
        result: None,
        error: None,
    })
}

fn finish_same_boot_unlocked(
    dir: &Path,
    record: &JobRecord,
    created_ts: Option<jiff::Timestamp>,
    output_bytes: u64,
    tree_active: bool,
    now: jiff::Timestamp,
) -> DerivedStatus {
    // With no exit record and the lock free, if anything started under the detach handle is still
    // active on the same boot, the job is still running without its supervisor.
    if tree_active {
        let duration_s = created_ts.map(|started| elapsed_seconds(started, now));
        return DerivedStatus {
            state: JobState::Running,
            supervised: Some(false),
            startup_failed: false,
            exit_code: None,
            signal: None,
            finished: None,
            duration_s,
            output_bytes,
            detail: Some(
                "The job supervisor is gone, so output is no longer captured; the command is still running and `job.cancel` will stop it."
                    .to_owned(),
            ),
            result: None,
            error: None,
        };
    }

    let detail = interrupted_detail(dir, record, true, created_ts, now);
    DerivedStatus {
        state: JobState::Interrupted,
        supervised: None,
        startup_failed: false,
        exit_code: None,
        signal: None,
        finished: None,
        duration_s: None,
        output_bytes,
        detail: Some(detail),
        result: None,
        error: None,
    }
}

fn derived_from_exit(
    exit: ExitRecord,
    created_ts: Option<jiff::Timestamp>,
    output_bytes: u64,
) -> DerivedStatus {
    let duration_s = created_ts
        .zip(parse_timestamp(&exit.finished))
        .map(|(started, finished)| elapsed_seconds(started, finished));
    DerivedStatus {
        state: JobState::from(exit.outcome),
        supervised: None,
        startup_failed: exit.startup_failed,
        exit_code: exit.exit_code,
        signal: exit.signal,
        finished: Some(exit.finished),
        duration_s,
        output_bytes,
        detail: exit.detail,
        result: exit.result,
        error: exit.error,
    }
}

fn interrupted_detail(
    dir: &Path,
    record: &JobRecord,
    same_boot: bool,
    created_ts: Option<jiff::Timestamp>,
    now: jiff::Timestamp,
) -> String {
    let ran_for = interrupted_runtime_phrase(dir, created_ts, now);
    if !same_boot {
        return format!(
            "The machine rebooted before the job finished; it had been running for {ran_for}."
        );
    }
    if !dir.join(LOCK_FILE).exists() {
        return format!(
            "The job supervisor exited before taking the job lock; the job was created {ran_for} ago."
        );
    }
    match record.detach.as_ref() {
        Some(handle) => format!(
            "The job supervisor (pid {}) stopped unexpectedly without writing an exit record; it had been running for {ran_for}.",
            handle.process.pid
        ),
        None => format!(
            "The job supervisor stopped unexpectedly without writing an exit record; it had been running for {ran_for}."
        ),
    }
}

/// Estimates how long an interrupted job ran from `created`, the last log write time, and `now`.
fn interrupted_runtime_phrase(
    dir: &Path,
    created_ts: Option<jiff::Timestamp>,
    now: jiff::Timestamp,
) -> String {
    let Some(created) = created_ts else {
        return "an unknown duration".to_owned();
    };
    let since_created = elapsed_seconds(created, now);
    let last_log = [LOG_FILE, LOG_ROTATED_FILE]
        .into_iter()
        .filter_map(|name| {
            let meta = fs::metadata(dir.join(name)).ok()?;
            (meta.len() > 0)
                .then(|| meta.modified().ok())
                .flatten()
                .and_then(|mtime| jiff::Timestamp::try_from(mtime).ok())
        })
        .filter(|&mtime| mtime >= created)
        .max();

    match last_log {
        Some(last_write) => {
            let active = elapsed_seconds(created, last_write);
            if since_created - active >= 2.0 {
                format!(
                    "at least {} (last output after {}, started {} ago)",
                    format_duration(active),
                    format_duration(active),
                    format_duration(since_created)
                )
            } else {
                format_duration(since_created)
            }
        }
        None => format_duration(since_created),
    }
}

fn elapsed_seconds(start: jiff::Timestamp, end: jiff::Timestamp) -> f64 {
    let ms = end.as_millisecond().saturating_sub(start.as_millisecond());
    if ms <= 0 {
        0.0
    } else {
        let secs = ms as f64 / 1000.0;
        (secs * 1000.0).round() / 1000.0
    }
}

fn format_duration(seconds: f64) -> String {
    if seconds < 60.0 {
        format!("{seconds:.1}s")
    } else if seconds < 3600.0 {
        let total = seconds.round() as u64;
        format!("{}m {}s", total / 60, total % 60)
    } else {
        let total = seconds.round() as u64;
        format!("{}h {}m", total / 3600, (total % 3600) / 60)
    }
}

/// Reads every valid job record under `<state dir>/jobs/` without writing anything.
pub(super) fn load_all_records(state_dir: &Path) -> Result<Vec<(PathBuf, JobRecord)>, ErrorBody> {
    let root = jobs_dir(state_dir);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Cannot list jobs directory {}: {err}.", root.display()),
            ));
        }
    };

    let mut records = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TOMBSTONE_PREFIX))
        {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(bytes) = fs::read(path.join(JOB_FILE)) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<JobRecord>(&bytes) else {
            continue;
        };
        records.push((path, record));
    }
    Ok(records)
}

/// The job's state once a launch that is overdue is settled, which keeps a supervisor that comes
/// later from running the job. Fails if that cannot be settled: then the job may still run.
///
/// `wait` is for a reader, or another call that settles the job, which is done in a moment. Jobs of
/// older versions are left alone: taking the lock would look as if they had run.
fn settled_status(
    dir: &Path,
    record: &JobRecord,
    current_boot_id: Option<&str>,
    now: jiff::Timestamp,
    wait: Duration,
) -> Result<DerivedStatus, ErrorBody> {
    let status = derive_status(dir, record, current_boot_id, now);
    if !record.marks_start || !is_overdue(record, &status, now) {
        return Ok(status);
    }
    let problem = "The job did not start in time.";
    let lock = FileLock::acquire_timeout(dir.join(LOCK_FILE), LockMode::Exclusive, wait);
    match settle_start(dir, lock, problem) {
        StartOutcome::Unknown(why) => Err(start_unknown(&record.id, problem, &why)),
        _ => Ok(derive_status(dir, record, current_boot_id, now)),
    }
}

/// Finds the newest matching job with `key` under `state_dir`.
///
/// A key matches a job that is active (`starting` or `running`) or that ran (`succeeded`,
/// `failed`, `cancelled`, or interrupted mid-run). A job that never ran does not match, so a retry
/// can replace it, but only once it is certain that it never will: a job whose launch went wrong
/// without a record gets that record here, and the call fails if it cannot be written. One of an
/// older version is replaced as soon as its launch is overdue.
pub(super) fn find_by_key(
    state_dir: &Path,
    key: &str,
    current_boot_id: Option<&str>,
    now: jiff::Timestamp,
) -> Result<Option<(PathBuf, JobRecord, DerivedStatus)>, ErrorBody> {
    let mut matches: Vec<(PathBuf, JobRecord)> = load_all_records(state_dir)?
        .into_iter()
        .filter(|(_, record)| record.key.as_deref() == Some(key))
        .collect();
    matches.sort_by(|(_, a), (_, b)| compare_newest_first(a, b));
    for (dir, record) in matches {
        let derived = settled_status(&dir, &record, current_boot_id, now, SETTLE_WAIT)?;
        // It ended without having run: with an earlier boot, or as a launch of an older version.
        if derived.state == JobState::Interrupted && job_ran(&dir, &record) == Ok(false) {
            continue;
        }
        if !derived.startup_failed {
            return Ok(Some((dir, record, derived)));
        }
    }
    Ok(None)
}

/// Ordering comparator sorting newer jobs first, breaking ties by id descending.
pub(super) fn compare_newest_first(a: &JobRecord, b: &JobRecord) -> std::cmp::Ordering {
    let a_ts = parse_timestamp(&a.created);
    let b_ts = parse_timestamp(&b.created);
    b_ts.cmp(&a_ts).then_with(|| b.id.cmp(&a.id))
}

/// Removes finished jobs beyond [`RETENTION_MAX_FINISHED`] or finished more than 30 days ago.
///
/// Running and starting jobs are never removed, but a launch that is overdue is settled first. Each
/// pruned directory is first renamed atomically to a `.deleting-*` tombstone before removal so a
/// concurrent reader (especially on Windows) never leaves a half-deleted directory without
/// `job.json`; leftover tombstones are swept on every pass. Called under the node-wide jobs lock on
/// `job.start`.
pub(super) fn prune_retention(state_dir: &Path, now: jiff::Timestamp) {
    let root = jobs_dir(state_dir);
    sweep_tombstones(&root);

    let Ok(records) = load_all_records(state_dir) else {
        return;
    };
    let current_boot = procid::boot_id().ok();

    let mut terminal: Vec<(i64, String, PathBuf)> = Vec::new();
    for (dir, record) in records {
        // One look each: the jobs lock is held, and the next start comes by again.
        let once = Duration::ZERO;
        let Ok(status) = settled_status(&dir, &record, current_boot.as_deref(), now, once) else {
            continue;
        };
        if status.state.is_active() {
            continue;
        }
        let stamp_ms = status
            .finished
            .as_deref()
            .and_then(parse_timestamp)
            .or_else(|| parse_timestamp(&record.created))
            .map(jiff::Timestamp::as_millisecond)
            .unwrap_or(0);
        terminal.push((stamp_ms, record.id, dir));
    }

    // Keep the newest finished jobs up to the cap; delete older excess or anything past 30 days.
    terminal.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let now_ms = now.as_millisecond();

    for (index, (stamp_ms, id, dir)) in terminal.into_iter().enumerate() {
        let too_many = index >= RETENTION_MAX_FINISHED;
        let too_old = now_ms.saturating_sub(stamp_ms) > RETENTION_MAX_AGE_MS;
        if too_many || too_old {
            // Double-check the supervisor lock is not held before renaming the directory.
            if !probe_lock(&dir).1 {
                remove_job_dir_with_tombstone(&root, &dir, &id);
            }
        }
    }
}

fn sweep_tombstones(jobs_root: &Path) {
    let Ok(entries) = fs::read_dir(jobs_root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TOMBSTONE_PREFIX))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn remove_job_dir_with_tombstone(jobs_root: &Path, dir: &Path, id: &str) {
    let tombstone = jobs_root.join(format!("{TOMBSTONE_PREFIX}{id}-{}", generate_job_id()));
    // If renaming fails (for example a Windows reader holds a file open inside `dir`), leave the
    // directory intact so `job.json` stays valid until the next retention pass retries.
    if fs::rename(dir, &tombstone).is_ok() {
        let _ = fs::remove_dir_all(&tombstone);
    }
}

/// Settles the overdue launches of `exclusive` jobs, so that none of them keeps the machine busy
/// for good or begins while the machine goes down. What cannot be settled stays busy.
pub(super) fn settle_exclusive_launches(state_dir: &Path) {
    let current_boot = procid::boot_id().ok();
    let now = jiff::Timestamp::now();
    for (dir, record) in load_all_records(state_dir).unwrap_or_default() {
        if record.exclusive {
            let _ = settled_status(&dir, &record, current_boot.as_deref(), now, SETTLE_WAIT);
        }
    }
}

/// Lists every `exclusive` job that is currently starting or running under `state_dir`.
///
/// Pure read: never creates or modifies any files.
pub(super) fn exclusive_running_jobs_in(state_dir: &Path) -> Result<Vec<ExclusiveJob>, ErrorBody> {
    let records = load_all_records(state_dir)?;
    let current_boot = procid::boot_id().ok();
    let now = jiff::Timestamp::now();
    let mut busy = Vec::new();
    for (dir, record) in records {
        if !record.exclusive {
            continue;
        }
        let status = derive_status(&dir, &record, current_boot.as_deref(), now);
        if status.state.is_active() {
            busy.push(ExclusiveJob {
                overdue: is_overdue(&record, &status, now),
                id: record.id,
                name: record.name,
                since: record.created,
            });
        }
    }
    busy.sort_by(|a, b| a.since.cmp(&b.since).then_with(|| a.id.cmp(&b.id)));
    Ok(busy)
}

/// Returns the IDs of active (`starting` or `running`) background jobs under `state_dir` that
/// were started by paired device `device` / `pairing_id` (or without a device tag under
/// `principal`).
///
/// Pure read: never creates, modifies, or stops any job.
pub(super) fn running_job_ids_for_device_in(
    state_dir: &Path,
    device: &str,
    pairing_id: Option<&str>,
    principal: &str,
) -> Vec<String> {
    let Ok(records) = load_all_records(state_dir) else {
        return Vec::new();
    };
    let current_boot = procid::boot_id().ok();
    let now = jiff::Timestamp::now();
    let mut active: Vec<(String, String)> = Vec::new();
    for (dir, record) in records {
        if !job_matches_device(&record, device, pairing_id, principal) {
            continue;
        }
        let status = derive_status(&dir, &record, current_boot.as_deref(), now);
        if status.state.is_active() {
            active.push((record.created, record.id));
        }
    }
    active.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    active.into_iter().map(|(_, id)| id).collect()
}

pub(super) fn job_matches_device(
    record: &JobRecord,
    device: &str,
    pairing_id: Option<&str>,
    principal: &str,
) -> bool {
    match (pairing_id, record.pairing_id.as_deref()) {
        (Some(want), Some(got)) => want == got,
        _ => match record.device.as_deref() {
            Some(recorded_device) => recorded_device == device,
            None => record.principal == principal,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(id: &str, created: &str, boot_id: &str) -> JobRecord {
        JobRecord {
            id: id.to_owned(),
            name: "sample".to_owned(),
            kind: JobKind::Exec,
            title: None,
            key: None,
            cmd: Some("echo hi".to_owned()),
            argv: None,
            cwd: None,
            env_names: Vec::new(),
            principal: "owner".to_owned(),
            device: None,
            pairing_id: None,
            transfer_paths: Vec::new(),
            transfer_has_remote: false,
            transfer_local_from: None,
            transfer_local_to: None,
            transfer_move: false,
            created: created.to_owned(),
            boot_id: boot_id.to_owned(),
            exclusive: false,
            marks_start: true,
            launching: None,
            detach: None,
        }
    }

    #[test]
    fn generated_ids_are_short_unique_sortable_and_unit_safe() {
        let mut ids = Vec::new();
        for _ in 0..20 {
            let id = generate_job_id();
            assert!(validate_job_id(&id).is_ok(), "{id}");
            assert_eq!(id.len(), 16, "{id}");
            ids.push(id);
        }
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());

        let earlier = encode_base36(1_700_000_000_000, 9);
        let later = encode_base36(1_700_000_000_001, 9);
        assert!(earlier < later, "{earlier} vs {later}");
    }

    #[test]
    fn invalid_ids_including_traversal_are_rejected() {
        for bad in ["", "../etc", "a/b", "a\\b", "a b", "a.b", "id\0x"] {
            assert_eq!(
                validate_job_id(bad).unwrap_err().code,
                ErrorCode::InvalidArgs,
                "{bad:?}"
            );
        }
        for good in ["0mk8p4z2q-a7f3k9", "job_1", "ABC-123"] {
            assert!(validate_job_id(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn derive_status_identifies_reboot_vs_dead_supervisor_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("job-1");
        fs::create_dir_all(&dir).unwrap();
        let created = "2026-01-01T00:00:00.000Z";
        let now: jiff::Timestamp = "2026-01-01T00:01:30.000Z".parse().unwrap();

        // Rebooted (different boot id), no lock file at all: must not create lock.
        let rec = sample_record("job-1", created, "old-boot-uuid");
        let status = derive_status(&dir, &rec, Some("new-boot-uuid"), now);
        assert_eq!(status.state, JobState::Interrupted);
        let detail = status.detail.unwrap();
        assert!(detail.contains("rebooted"), "{detail}");
        assert!(detail.contains("1m 30s"), "{detail}");
        assert!(!dir.join(LOCK_FILE).exists());

        // Same boot, marked, with free lock file: supervisor died.
        fs::write(dir.join(LOCK_FILE), b"").unwrap();
        mark_started(&dir).unwrap();
        let status = derive_status(&dir, &rec, Some("old-boot-uuid"), now);
        assert_eq!(status.state, JobState::Interrupted);
        let detail = status.detail.unwrap();
        assert!(detail.contains("supervisor"), "{detail}");
        assert!(detail.contains("1m 30s"), "{detail}");
    }

    #[test]
    fn derive_status_reports_running_when_lock_is_held_and_starting_before_grace() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("job-2");
        fs::create_dir_all(&dir).unwrap();
        let now = jiff::Timestamp::now();
        let rec = sample_record("job-2", &format_timestamp(now), "same-boot");

        let starting = derive_status(&dir, &rec, Some("same-boot"), now);
        assert_eq!(starting.state, JobState::Starting);
        assert!(!dir.join(LOCK_FILE).exists());

        // Whoever holds the lock has not run the job before it has marked it.
        let guard = FileLock::try_lock_exclusive(dir.join(LOCK_FILE)).unwrap();
        let held = derive_status(&dir, &rec, Some("same-boot"), now);
        assert_eq!(held.state, JobState::Starting);
        // The lock is all there is of a job of an older version.
        let old = JobRecord {
            marks_start: false,
            ..rec.clone()
        };
        let running = derive_status(&dir, &old, Some("same-boot"), now);
        assert_eq!(running.state, JobState::Running);

        mark_started(&dir).unwrap();
        let running = derive_status(&dir, &rec, Some("same-boot"), now);
        assert_eq!(running.state, JobState::Running);
        drop(guard);
    }

    /// Without the right to read it, a folder can be changed but not opened to sync it.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_synced_does_not_keep_a_job_from_running() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o300)).unwrap();
        mark_started(tmp.path()).unwrap();
        assert!(tmp.path().join(STARTED_FILE).exists());
        assert!(!tmp.path().join(EXIT_FILE).exists());
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn retention_settles_launches_that_are_overdue() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let now = jiff::Timestamp::now();
        let boot = procid::boot_id().unwrap();
        let launch = |id: &str, age_s: i64, marks_start: bool| {
            let dir = job_dir(state_dir, id);
            fs::create_dir_all(&dir).unwrap();
            let created = format_timestamp(now - jiff::SignedDuration::from_secs(age_s));
            let record = JobRecord {
                marks_start,
                ..sample_record(id, &created, &boot)
            };
            write_job_record(&dir, &record).unwrap();
            dir
        };
        let overdue = launch("overdue", 3600, true);
        let older_version = launch("older-version", 3600, false);
        let recent = launch("recent", 0, true);
        let held: Vec<_> = (0..8)
            .map(|i| launch(&format!("held-{i}"), 3600, true))
            .collect();
        let _guards: Vec<_> = held
            .iter()
            .map(|dir| FileLock::try_lock_exclusive(dir.join(LOCK_FILE)).unwrap())
            .collect();

        // It waits for none of the locks, because other starts wait for it.
        let begun = std::time::Instant::now();
        prune_retention(state_dir, now);
        assert!(begun.elapsed() < SETTLE_WAIT * 8);

        assert!(read_exit_record(&overdue).unwrap().startup_failed);
        for left in held.iter().chain([&recent, &older_version]) {
            assert!(left.join(JOB_FILE).exists());
            assert!(!left.join(EXIT_FILE).exists());
        }
        for file in [LOCK_FILE, CANCEL_FILE] {
            assert!(!older_version.join(file).exists());
        }
    }

    #[test]
    fn default_name_and_command_summary_cut_on_character_boundaries() {
        assert_eq!(
            default_job_name(Some("/usr/bin/cargo build --release"), None, "id1"),
            "cargo"
        );
        assert_eq!(
            default_job_name(None, Some(&["/opt/tools/runner".into(), "x".into()]), "id1"),
            "runner"
        );
        assert_eq!(default_job_name(Some("   "), None, "id1"), "id1");

        let mut rec = sample_record("id1", "2026-01-01T00:00:00.000Z", "b");
        rec.cmd = Some("é".repeat(250));
        let summary = command_summary(&rec, None);
        assert_eq!(summary.chars().count(), 201);
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn tombstones_are_ignored_on_read_and_swept_on_retention() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let root = jobs_dir(state_dir);
        let stale = root.join(format!("{TOMBSTONE_PREFIX}leftover"));
        fs::create_dir_all(&stale).unwrap();
        write_job_record(
            &stale,
            &sample_record("leftover", "2026-01-01T00:00:00.000Z", "b"),
        )
        .unwrap();
        fs::write(stale.join(LOG_FILE), b"partial").unwrap();

        assert!(load_all_records(state_dir).unwrap().is_empty());
        prune_retention(state_dir, jiff::Timestamp::now());
        assert!(!stale.exists());
    }

    #[test]
    fn explicit_launching_state_reports_starting_and_matches_key_until_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let dir = job_dir(state_dir, "job-launching");
        fs::create_dir_all(&dir).unwrap();

        let created: jiff::Timestamp = "2026-01-01T00:00:00.000Z".parse().unwrap();
        let deadline: jiff::Timestamp = "2026-01-01T00:01:30.000Z".parse().unwrap();
        let at_45s: jiff::Timestamp = "2026-01-01T00:00:45.000Z".parse().unwrap();
        let at_95s: jiff::Timestamp = "2026-01-01T00:01:35.000Z".parse().unwrap();

        let mut rec = sample_record("job-launching", &format_timestamp(created), "boot-1");
        rec.key = Some("deploy-42".to_owned());
        rec.launching = Some(LaunchingState {
            deadline: format_timestamp(deadline),
        });
        write_job_record(&dir, &rec).unwrap();

        // At 45s (past the 25s legacy grace, before the 90s launch deadline), status is `starting`
        // and `find_by_key` returns this job so a retry with the same key does not start a second.
        let status = derive_status(&dir, &rec, Some("boot-1"), at_45s);
        assert_eq!(status.state, JobState::Starting);
        let found = find_by_key(state_dir, "deploy-42", Some("boot-1"), at_45s)
            .unwrap()
            .expect("key should match job while in explicit launching state");
        assert_eq!(found.1.id, "job-launching");
        assert_eq!(found.2.state, JobState::Starting);

        // Once the explicit launch deadline elapses with no lock, it has still not ended, but a
        // retry with the same key settles that it never runs and is no longer blocked.
        let expired = derive_status(&dir, &rec, Some("boot-1"), at_95s);
        assert_eq!(expired.state, JobState::Starting);
        assert!(expired.detail.is_some());
        assert!(
            find_by_key(state_dir, "deploy-42", Some("boot-1"), at_95s)
                .unwrap()
                .is_none()
        );
        let settled = derive_status(&dir, &rec, Some("boot-1"), at_95s);
        assert_eq!(settled.state, JobState::Failed);
        assert!(settled.startup_failed);
    }

    #[test]
    fn a_lock_file_says_that_a_job_ran_only_for_jobs_of_older_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path();
        let dir = job_dir(state_dir, "job-locked");
        fs::create_dir_all(&dir).unwrap();
        let now = jiff::Timestamp::now();
        let find = || {
            find_by_key(state_dir, "deploy-42", Some("boot-1"), now)
                .unwrap()
                .map(|(_, _, derived)| derived.state)
        };

        let mut rec = sample_record("job-locked", "2026-01-01T00:00:00.000Z", "boot-1");
        rec.key = Some("deploy-42".to_owned());
        fs::write(dir.join(LOCK_FILE), b"").unwrap();

        // `job.json` as older versions write it.
        rec.marks_start = false;
        write_job_record(&dir, &rec).unwrap();
        assert!(
            !fs::read_to_string(dir.join(JOB_FILE))
                .unwrap()
                .contains("marks_start")
        );
        assert_eq!(find(), Some(JobState::Interrupted));
        assert!(!dir.join(EXIT_FILE).exists());

        rec.marks_start = true;
        write_job_record(&dir, &rec).unwrap();
        mark_started(&dir).unwrap();
        assert_eq!(find(), Some(JobState::Interrupted));
        fs::remove_file(dir.join(STARTED_FILE)).unwrap();
        assert_eq!(find(), None);
        assert!(read_exit_record(&dir).unwrap().startup_failed);

        // From an earlier boot, when nothing can run it any more and nothing needs to be written.
        fs::remove_file(dir.join(EXIT_FILE)).unwrap();
        rec.boot_id = "boot-0".to_owned();
        write_job_record(&dir, &rec).unwrap();
        assert_eq!(find(), None);
        assert!(!dir.join(EXIT_FILE).exists());
    }

    /// Its launch is overdue and there is no lock file, but what was launched is still there.
    #[test]
    fn a_job_of_an_older_version_has_not_ended_while_its_supervisor_lives() {
        let tmp = tempfile::tempdir().unwrap();
        let mut rec = sample_record("job-1", "2026-01-01T00:00:00.000Z", "boot-1");
        rec.marks_start = false;
        let gone = procid::ProcessId::new(i32::MAX as u32, 1);
        for (process, state) in [
            (procid::current().unwrap(), JobState::Running),
            (gone, JobState::Interrupted),
        ] {
            rec.detach = Some(DetachHandle {
                process,
                root_start_key: None,
                systemd_unit: None,
                windows_job: None,
                marker: None,
                warnings: Vec::new(),
            });
            let now = jiff::Timestamp::now();
            let status = derive_status(tmp.path(), &rec, Some("boot-1"), now);
            assert_eq!(status.state, state);
        }
    }

    /// A lookup that fails says neither that the job ran nor that it did not.
    #[cfg(unix)]
    #[test]
    fn a_job_that_cannot_be_looked_at_is_neither_ended_nor_started_again() {
        for (marks_start, mark) in [(true, STARTED_FILE), (false, LOCK_FILE)] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = job_dir(tmp.path(), "job-1");
            fs::create_dir_all(&dir).unwrap();
            let now = jiff::Timestamp::now();
            let mut rec = sample_record("job-1", "2026-01-01T00:00:00.000Z", "boot-1");
            rec.key = Some("deploy-42".to_owned());
            rec.marks_start = marks_start;
            write_job_record(&dir, &rec).unwrap();
            let find = || find_by_key(tmp.path(), "deploy-42", Some("boot-1"), now);

            // A link to itself cannot be followed.
            std::os::unix::fs::symlink(mark, dir.join(mark)).unwrap();
            let status = derive_status(&dir, &rec, Some("boot-1"), now);
            assert_eq!(status.state, JobState::Starting, "{mark}");
            match find() {
                Err(unknown) => {
                    assert!(marks_start);
                    assert!(unknown.details.unwrap()["started"].is_null());
                }
                // Nothing settles a job of an older version, so it is the one with this key.
                Ok(found) => {
                    assert!(!marks_start);
                    assert_eq!(found.unwrap().2.state, JobState::Starting);
                }
            }
            // Nor is it free to start again after a reboot: it may have run before.
            let rebooted = find_by_key(tmp.path(), "deploy-42", Some("boot-2"), now).unwrap();
            assert_eq!(rebooted.unwrap().2.state, JobState::Interrupted, "{mark}");
            // It may be running, so it is not cancelled either.
            assert!(!dir.join(CANCEL_FILE).exists() && !dir.join(EXIT_FILE).exists());

            fs::remove_file(dir.join(mark)).unwrap();
            assert!(find().unwrap().is_none(), "{mark}");
            assert_eq!(read_exit_record(&dir).is_some(), marks_start, "{mark}");
        }
    }

    #[test]
    fn settling_waits_a_moment_for_another_call_that_settles_the_same_job() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = sample_record("job-1", "2026-01-01T00:00:00.000Z", "boot-1");
        let lock = FileLock::try_lock_exclusive(tmp.path().join(LOCK_FILE)).unwrap();
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(lock);
        });
        let now = jiff::Timestamp::now();
        let status = settled_status(tmp.path(), &rec, Some("boot-1"), now, SETTLE_WAIT);
        assert!(status.unwrap().startup_failed);
        other.join().unwrap();
    }
}

//! Relayed `legion stream` operations (`op: "relay"`).
//!
//! When a device is paired with one node (`tower`) and needs bulk file data on another fleet node
//! (`studio`), the device sends `{"protocol": 1, "op": "relay", "on": "studio", "request": {...}}`
//! to `tower`. This module authorises the inner operation against `tower`'s own live `policy.toml`
//! (without checking paths, which belong to `studio`), enforces [`MAX_HOPS`], opens a downstream
//! `legion stream` pipe via [`Fleet::open_relay_stream_pipe`], attaches `"as": "<principal>"` so
//! `studio` authorises the same caller principal, and streams bytes in both directions with fixed
//! bounded buffers and backpressure.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use legion_core::config::ConfigStore;
use legion_core::policy::Policy;
use legion_core::{CancellationToken, Door, Paths};
use legion_proto::{Effect, ErrorBody, ErrorCode, ToolSpec};
use legion_xfer::blocks::{ByteRange, MAX_BLOCKS, check_ranges, ranges_from, ranges_len};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt,
    BufReader as AsyncBufReader,
};
use tokio::process::ChildStdin;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc as async_mpsc};

use crate::config::validate_machine_name;
use crate::connector::{PipeHandle, PipeReader, StderrTail};
use crate::pool::{Fleet, MAX_HOPS, RelayPipe};
use crate::stream::{
    ActsAs, CAP_STREAM_RELAY, CAP_STREAM_RELAY_TUNNEL, CAP_STREAM_TUNNEL, GetAuditBucket, GetReady,
    HEARTBEAT, Header, Host, NextHeader, OPS, OUTPUT_BUFFER, Op, PutReady, QUEUED_CHUNKS,
    RECHECK_INTERVAL_BYTES, RECHECK_INTERVAL_TIME, RECHECK_POLL_INTERVAL, STREAM_PROTOCOL,
    StreamServeOptions, check_pairing_not_revoked, gone, line, machine_or, read_next_header,
    record_for_target, refuse_stray_ranges, reply_error, unsupported, validate_op_enabled,
};
use crate::stream_tunnel::{authorise_tunnel_relay, validate_tunnel_fields};
use crate::transfer::{MOST_LINE, write_line};

/// Maximum time to wait for a downstream node's opening `{"protocol": 1}` greeting line.
const DOWNSTREAM_GREETING_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum non-protocol login banner lines skipped before downstream's `{"protocol": 1}` greeting.
const MAX_NOISE_LINES: usize = 64;
/// Maximum cumulative login banner bytes skipped before giving up.
const MAX_NOISE_BYTES: usize = 64 * 1024;
/// Maximum reply line length forwarded from downstream (e.g. `manifest` lines, `GetReady`, errors).
const MAX_REPLY_LINE: usize = 1024 * 1024;
/// Maximum length of a reply that lists a file's blocks: a hash of 64 digits for each, and what any
/// other reply may have around them.
const MAX_BLOCKS_LINE: usize = (MAX_BLOCKS as usize) * 64 + MAX_REPLY_LINE;
/// Maximum `{"done": true}` trailer line length on a `keep_open` `get`.
const MAX_DONE_LINE: usize = 1024;
/// Bounded grace period when tearing down a downstream stream process after normal completion or
/// clean EOF delivery (such as a revoked upload/unpack so the target removes temporary files).
const DOWNSTREAM_CLOSE_GRACE: Duration = Duration::from_millis(600);
/// Short grace period when tearing down a timed-out, cancelled, or abandoned downstream process.
const DOWNSTREAM_ABORT_GRACE: Duration = Duration::from_millis(200);
/// Fallback delay before [`DownstreamGuard`] kills a write-op downstream process on revocation if
/// the main relay task did not finish its clean EOF close first.
const DOWNSTREAM_WRITE_REVOKE_FALLBACK: Duration = Duration::from_secs(2);
/// Poll slice used to notice `shutdown` or `client_gone` while awaiting downstream I/O.
const SHUTDOWN_POLL_SLICE: Duration = Duration::from_millis(50);

enum DownstreamWait<T> {
    Ready(T),
    Shutdown,
    ClientGone,
    Revoked,
    TimedOut,
}

fn format_timeout(duration: Duration) -> String {
    if duration.as_secs() > 0 && duration.subsec_millis() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis().max(1))
    }
}

fn downstream_timeout_error(target: &str, timeout: Duration) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Timeout,
        format!(
            "{target} stopped responding on the relayed stream for {}.",
            format_timeout(timeout)
        ),
    )
    .with_machine(target)
}

fn busy_too_long_error(target: &str, limit: Duration) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Timeout,
        format!(
            "{target} said on the relayed stream that it was busy for {}, and nothing came of it.",
            format_timeout(limit)
        ),
    )
    .with_machine(target)
}

/// What the task that writes to a target tells the one that waits for its answer: that bytes were
/// taken, and when that last was.
#[derive(Default)]
struct Progress {
    made: Notify,
    last: Mutex<Option<Instant>>,
}

impl Progress {
    fn note(&self) {
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        self.made.notify_one();
    }

    fn last(&self) -> Option<Instant> {
        *self.last.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub(crate) fn client_gone_error(relay: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Cancelled,
        "The client closed the relayed stream.",
    )
    .with_machine(relay)
}

pub(crate) fn relay_shutdown_error(relay: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Cancelled,
        "The stream stopped because the node is shutting down.",
    )
    .with_machine(relay)
}

fn relay_revoked_error(relay: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Denied,
        "Permissions or device access were revoked mid-stream.",
    )
    .with_machine(relay)
}

async fn wait_downstream<F, T>(
    fut: F,
    timeout: Duration,
    shutdown: Option<&CancellationToken>,
    client_gone: Option<&CancellationToken>,
    abort_on_revoke: Option<&CancellationToken>,
    progress: Option<&Notify>,
    external_timeout: Option<&CancellationToken>,
) -> DownstreamWait<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(fut);
    let sleep = tokio::time::sleep(timeout);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            biased;
            () = async {
                match shutdown {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending().await,
                }
            } => return DownstreamWait::Shutdown,
            () = async {
                match abort_on_revoke {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending().await,
                }
            } => return DownstreamWait::Revoked,
            () = async {
                match client_gone {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending().await,
                }
            } => return DownstreamWait::ClientGone,
            () = async {
                match external_timeout {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending().await,
                }
            } => return DownstreamWait::TimedOut,
            res = &mut fut => return DownstreamWait::Ready(res),
            () = async {
                match progress {
                    Some(notify) => notify.notified().await,
                    None => std::future::pending().await,
                }
            } => {
                sleep.as_mut().reset(tokio::time::Instant::now() + timeout);
            }
            () = &mut sleep => return DownstreamWait::TimedOut,
        }
    }
}

/// Validates the target machine name and inner `request` of a `relay` header.
///
/// Any `"as"` field inside `request` is stripped so a caller can never escalate identity inside
/// the inner payload; the relaying node always supplies the principal resolved from the outer
/// header and `pinned`.
pub(crate) fn validate_relay_header(
    host: &Host,
    on: &str,
    request: Value,
) -> Result<(Op, Map<String, Value>), ErrorBody> {
    if let Err(reason) = validate_machine_name(on) {
        return Err(ErrorBody::new(ErrorCode::InvalidArgs, format!("{reason}."))
            .with_hint("Set `on` to a valid fleet machine name.")
            .with_machine(host.name()));
    }
    parse_relay_inner(host, request)
}

pub(crate) fn parse_relay_inner(
    host: &Host,
    request: Value,
) -> Result<(Op, Map<String, Value>), ErrorBody> {
    let Value::Object(mut fields) = request else {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "A relay stream's `request` must be a JSON object.",
        )
        .with_hint("Pass the inner stream operation header inside `request`.")
        .with_machine(host.name()));
    };
    match fields.get("protocol") {
        Some(Value::Number(number)) if number.as_u64() == Some(u64::from(STREAM_PROTOCOL)) => {}
        Some(Value::Number(number)) => {
            return Err(unsupported(format!(
                "The relayed request asks for stream protocol {number}, and this node speaks stream protocol {STREAM_PROTOCOL}."
            ))
            .with_machine(host.name()));
        }
        _ => {
            return Err(unsupported(format!(
                "The relayed request names no protocol, and this node speaks stream protocol {STREAM_PROTOCOL}."
            ))
            .with_machine(host.name()));
        }
    }
    match fields.get("op").and_then(Value::as_str) {
        Some("relay") => {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                "A relay request cannot wrap another relay operation.",
            )
            .with_hint("Set `on` to the final target machine instead of nesting relay headers.")
            .with_machine(host.name()));
        }
        Some("tunnel") => {
            validate_tunnel_fields(&fields).map_err(|err| err.with_machine(host.name()))?;
        }
        Some(op) if OPS.contains(&op) => {}
        Some(op) => {
            return Err(unsupported(format!(
                "This node does not know the stream operation {op}; it knows {}.",
                OPS.join(", ")
            ))
            .with_machine(host.name()));
        }
        None => {
            return Err(unsupported(format!(
                "The stream's header names no operation; this node knows {}.",
                OPS.join(", ")
            ))
            .with_machine(host.name()));
        }
    }
    refuse_stray_ranges(&fields).map_err(|err| err.with_machine(host.name()))?;
    let inner_op = Op::deserialize(&fields).map_err(|error| {
        ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("The relayed request is not a valid stream operation: {error}."),
        )
        .with_machine(host.name())
    })?;
    validate_op_enabled(&inner_op).map_err(|error| error.with_machine(host.name()))?;
    if matches!(
        &inner_op,
        Op::Lock { .. } | Op::ProbeWrite { hold: true, .. }
    ) {
        return Err(unsupported(format!(
            "This node cannot relay the interactive stream operation {}.",
            inner_op.name()
        ))
        .with_machine(host.name()));
    }
    fields.remove("as");
    Ok((inner_op, fields))
}

#[allow(clippy::too_many_arguments)]
fn authorise_relay(
    host: &Host,
    config: &ConfigStore,
    pinned: Option<&str>,
    door: Door,
    pairing_id: Option<&str>,
    as_principal: Option<&str>,
    inner_op: &Op,
) -> Result<String, (Option<String>, ErrorBody)> {
    if matches!(inner_op, Op::Tunnel) {
        return authorise_tunnel_relay(host, config, pinned, door, pairing_id, as_principal);
    }
    if let Some(pid) = pairing_id
        && let Err(error) = check_pairing_not_revoked(config, pid)
    {
        return Err((pinned.map(str::to_owned), machine_or(error, host.name())));
    }
    let policy = config
        .get::<Policy>()
        .map_err(|error| (pinned.map(str::to_owned), machine_or(error, host.name())))?;
    let principal = policy.resolve(as_principal, pinned).map_err(|error| {
        let caller = pinned.map_or_else(|| policy.default_principal().to_owned(), str::to_owned);
        (Some(caller), machine_or(error, host.name()))
    })?;
    let (tool, effect) = inner_op.authorised_as();
    policy
        .authorize_name(&principal, tool, Some(effect), host.paths())
        .map_err(|error| (Some(principal.clone()), machine_or(error, host.name())))?;
    if let Some((tool, effect)) = inner_op.also_needs() {
        policy
            .authorize_name(&principal, tool, Some(effect), host.paths())
            .map_err(|error| (Some(principal.clone()), machine_or(error, host.name())))?;
    }
    Ok(principal)
}

/// Authorisation rule re-checked live by [`RelayAuthCheck`].
#[derive(Clone, Copy)]
pub(crate) enum RelayAuthTarget {
    /// The tool an operation amounts to, and what else it needs ([`Op::also_needs`]).
    Tool((&'static str, Effect), Option<(&'static str, Effect)>),
    Tunnel,
}

/// Live relay-side permission and device-revocation checker matching [`StreamAuthCheck`] on direct
/// streams: re-verifies every `recheck_bytes` or `recheck_interval` (whichever comes first) and
/// from [`RelayRevokeWatchdog`] even when no bytes are flowing.
#[derive(Clone)]
pub(crate) struct RelayAuthCheck {
    host_name: String,
    paths: Paths,
    config: Arc<ConfigStore>,
    pairing_id: Option<String>,
    acts_as: Arc<Mutex<ActsAs>>,
    target: RelayAuthTarget,
    recheck_bytes: u64,
    recheck_interval: Duration,
    last_check: Arc<Mutex<Instant>>,
    denied: Arc<Mutex<Option<ErrorBody>>>,
    revoked: CancellationToken,
    abort_on_revoke: Option<CancellationToken>,
}

impl RelayAuthCheck {
    pub(crate) fn new(
        host: &Host,
        config: Arc<ConfigStore>,
        acts_as: ActsAs,
        options: &StreamServeOptions,
        target: RelayAuthTarget,
    ) -> Self {
        Self {
            host_name: host.name().to_owned(),
            paths: host.paths().clone(),
            config,
            pairing_id: options.pairing_id.clone(),
            acts_as: Arc::new(Mutex::new(acts_as)),
            target,
            recheck_bytes: options.recheck_bytes.clamp(1, RECHECK_INTERVAL_BYTES),
            recheck_interval: options.recheck_interval.min(RECHECK_INTERVAL_TIME),
            last_check: Arc::new(Mutex::new(Instant::now())),
            denied: Arc::new(Mutex::new(None)),
            revoked: CancellationToken::new(),
            abort_on_revoke: options.abort_on_revoke.clone(),
        }
    }

    fn set_acts_as(&self, acts_as: ActsAs) {
        *self.acts_as.lock().unwrap_or_else(|p| p.into_inner()) = acts_as;
    }

    pub(crate) fn revoke_token(&self) -> &CancellationToken {
        &self.revoked
    }

    pub(crate) fn denied_error(&self) -> Option<ErrorBody> {
        self.denied.lock().ok().and_then(|slot| slot.clone())
    }

    pub(crate) fn denied_or_generic(&self) -> ErrorBody {
        self.denied_error()
            .unwrap_or_else(|| relay_revoked_error(&self.host_name))
    }

    fn is_revoked(&self) -> bool {
        self.revoked.is_cancelled()
            || self
                .abort_on_revoke
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }

    fn verify_once(&self) -> Result<(), ErrorBody> {
        if let Some(ref pid) = self.pairing_id {
            check_pairing_not_revoked(&self.config, pid)
                .map_err(|err| machine_or(err, &self.host_name))?;
        }
        let policy = self
            .config
            .get::<Policy>()
            .map_err(|err| machine_or(err, &self.host_name))?;
        let acts_as = self
            .acts_as
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let principal = acts_as
            .still(&policy)
            .map_err(|err| machine_or(err, &self.host_name))?;
        match self.target {
            RelayAuthTarget::Tool(needed, also) => {
                for (tool, effect) in [Some(needed), also].into_iter().flatten() {
                    let spec = ToolSpec {
                        name: tool.to_owned(),
                        description: String::new(),
                        effect,
                        input_schema: json!({"type": "object"}),
                    };
                    let _ = policy
                        .authorize(principal, &spec, &self.paths)
                        .map_err(|err| machine_or(err, &self.host_name))?;
                }
            }
            RelayAuthTarget::Tunnel => {
                if self.pairing_id.is_none() {
                    let caller = acts_as
                        .pinned()
                        .unwrap_or_else(|| policy.default_principal());
                    let (_, caller_role) = policy.role_of(caller);
                    if !caller_role.delegate {
                        return Err(ErrorBody::new(
                            ErrorCode::Denied,
                            format!("{caller} may no longer delegate an open stream tunnel."),
                        )
                        .with_machine(&self.host_name));
                    }
                }
                if let Some(refused) = policy.refused_role(principal) {
                    return Err(ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "{principal} has {} and may not hold an open stream tunnel.",
                            refused.role
                        ),
                    )
                    .with_hint(refused.hint)
                    .with_machine(&self.host_name));
                }
            }
        }
        Ok(())
    }

    fn record_verify_result(&self, res: Result<(), ErrorBody>) -> Result<(), ErrorBody> {
        if let Ok(mut last) = self.last_check.lock() {
            *last = Instant::now();
        }
        match res {
            Ok(()) => Ok(()),
            Err(error) => {
                if let Ok(mut slot) = self.denied.lock()
                    && slot.is_none()
                {
                    *slot = Some(error.clone());
                }
                self.revoked.cancel();
                if let Some(ref abort) = self.abort_on_revoke {
                    abort.cancel();
                }
                Err(error)
            }
        }
    }

    fn verify(&self) -> Result<(), ErrorBody> {
        const RETRY_DELAY: Duration = Duration::from_millis(200);
        const RETRIES: usize = 2;

        if self.is_revoked() {
            return Err(self.denied_or_generic());
        }
        let mut res = self.verify_once();
        if res.is_err() {
            // Confirm a negative read twice after a short pause so an in-place editor save or
            // momentary unreadable file never cancels an active relayed stream spuriously.
            for _ in 0..RETRIES {
                if self.is_revoked() {
                    return Err(self.denied_or_generic());
                }
                std::thread::sleep(RETRY_DELAY);
                if self.is_revoked() {
                    return Err(self.denied_or_generic());
                }
                res = self.verify_once();
                if res.is_ok() {
                    break;
                }
            }
        }
        self.record_verify_result(res)
    }

    async fn verify_async(&self, stop: Option<&CancellationToken>) -> Result<(), ErrorBody> {
        const RETRY_DELAY: Duration = Duration::from_millis(200);
        const RETRIES: usize = 2;

        if self.is_revoked() {
            return Err(self.denied_or_generic());
        }
        let mut res = self.verify_once();
        if res.is_err() {
            for _ in 0..RETRIES {
                tokio::select! {
                    biased;
                    () = self.revoked.cancelled() => return Err(self.denied_or_generic()),
                    () = async {
                        match stop {
                            Some(tok) => tok.cancelled().await,
                            None => std::future::pending().await,
                        }
                    } => return Err(self.denied_or_generic()),
                    () = tokio::time::sleep(RETRY_DELAY) => {}
                }
                if self.is_revoked() {
                    return Err(self.denied_or_generic());
                }
                res = self.verify_once();
                if res.is_ok() {
                    break;
                }
            }
        }
        self.record_verify_result(res)
    }

    fn maybe_recheck(&self, bytes_since: &mut u64) -> Result<(), ErrorBody> {
        if let Some(err) = self.denied_error() {
            return Err(err);
        }
        if self.is_revoked() {
            self.revoked.cancel();
            return Err(self.denied_or_generic());
        }
        let due_by_time = self
            .last_check
            .lock()
            .map(|last| last.elapsed() >= self.recheck_interval)
            .unwrap_or(true);
        if *bytes_since >= self.recheck_bytes || due_by_time {
            *bytes_since = 0;
            self.verify()?;
        }
        Ok(())
    }

    pub(crate) async fn maybe_recheck_async(
        &self,
        bytes_since: &mut u64,
        stop: Option<&CancellationToken>,
    ) -> Result<(), ErrorBody> {
        if let Some(err) = self.denied_error() {
            return Err(err);
        }
        if self.is_revoked() {
            self.revoked.cancel();
            return Err(self.denied_or_generic());
        }
        let due_by_time = self
            .last_check
            .lock()
            .map(|last| last.elapsed() >= self.recheck_interval)
            .unwrap_or(true);
        if *bytes_since >= self.recheck_bytes || due_by_time {
            *bytes_since = 0;
            self.verify_async(stop).await?;
        }
        Ok(())
    }
}

/// Background watchdog started for every relayed operation so revocation on the relay stops the
/// stream within the same bound as a direct stream even when no bytes are flowing or output is
/// stalled.
pub(crate) struct RelayRevokeWatchdog {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RelayRevokeWatchdog {
    pub(crate) fn start(check: RelayAuthCheck) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let poll_interval = RECHECK_POLL_INTERVAL
            .min(check.recheck_interval / 2)
            .max(Duration::from_millis(20));
        let handle = std::thread::spawn(move || {
            let (lock, cvar) = &*stop_bg;
            let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !*stopped {
                let (next, _) = cvar
                    .wait_timeout(stopped, poll_interval)
                    .unwrap_or_else(|p| p.into_inner());
                stopped = next;
                if *stopped {
                    break;
                }
                drop(stopped);
                if check
                    .abort_on_revoke
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    check.revoked.cancel();
                    break;
                }
                let mut zero = 0u64;
                if check.maybe_recheck(&mut zero).is_err() {
                    break;
                }
                stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for RelayRevokeWatchdog {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.stop;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Ensures the downstream child process is torn down promptly on revocation even if the main relay
/// task is blocked inside a synchronous write to a stalled client.
struct DownstreamGuard {
    handle: Arc<AsyncMutex<Option<PipeHandle>>>,
    killer: tokio::task::JoinHandle<()>,
}

impl DownstreamGuard {
    fn new(handle: PipeHandle, revoked: CancellationToken, revoke_kill_delay: Duration) -> Self {
        let shared = Arc::new(AsyncMutex::new(Some(handle)));
        let kill_shared = Arc::clone(&shared);
        let killer = tokio::spawn(async move {
            revoked.cancelled().await;
            // Give the main relay task a chance to close cleanly first (short for reads that may
            // be blocked writing to a stalled upstream client; longer for uploads/unpacks that
            // deliver stdin EOF so the target cleans up temporary files before exiting).
            tokio::time::sleep(revoke_kill_delay).await;
            if let Some(pipe_handle) = kill_shared.lock().await.take() {
                pipe_handle.close(Duration::from_millis(50)).await;
            }
        });
        Self {
            handle: shared,
            killer,
        }
    }

    async fn close(self, grace: Duration) {
        self.killer.abort();
        if let Some(pipe_handle) = self.handle.lock().await.take() {
            pipe_handle.close(grace).await;
        }
    }
}

fn build_downstream_header(
    mut inner_map: Map<String, Value>,
    principal: &str,
    target: &str,
    chained: bool,
    next_hops: u32,
) -> Vec<u8> {
    let payload = if chained {
        let mut relay = json!({
            "protocol": STREAM_PROTOCOL,
            "op": "relay",
            "on": target,
            "hops": next_hops,
            "as": principal,
        });
        // Not inside `json!`, which would build it a second time.
        relay["request"] = Value::Object(inner_map);
        relay
    } else {
        inner_map.insert("as".to_owned(), Value::String(principal.to_owned()));
        Value::Object(inner_map)
    };
    let mut bytes = payload.to_string().into_bytes();
    bytes.push(b'\n');
    bytes
}

pub(crate) enum RuntimeChoice {
    Borrowed(tokio::runtime::Handle),
    Owned(tokio::runtime::Runtime),
}

impl RuntimeChoice {
    pub(crate) fn acquire(options: &StreamServeOptions, host: &Host) -> Result<Self, ErrorBody> {
        // Bidirectional relays and tunnels run synchronous `output.write_all` on the caller thread
        // inside `block_on` while `writer_task` runs on the Tokio runtime; borrowing a
        // `current_thread` runtime would let a blocked stdout stall the opposite direction.
        if let Some(handle) = options
            .runtime
            .clone()
            .filter(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
            .or_else(|| {
                tokio::runtime::Handle::try_current()
                    .ok()
                    .filter(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
            })
        {
            return Ok(RuntimeChoice::Borrowed(handle));
        }
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map(RuntimeChoice::Owned)
            .map_err(|error| {
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Could not start relay runtime: {error}."),
                )
                .with_machine(host.name())
            })
    }

    pub(crate) fn handle(&self) -> &tokio::runtime::Handle {
        match self {
            RuntimeChoice::Borrowed(handle) => handle,
            RuntimeChoice::Owned(runtime) => runtime.handle(),
        }
    }
}

struct RelayFleet {
    fleet: Fleet,
    owned: bool,
}

impl RelayFleet {
    fn acquire(host: &Host, options: &StreamServeOptions) -> Self {
        match options.fleet.clone() {
            Some(fleet) => Self {
                fleet,
                owned: false,
            },
            None => Self {
                fleet: Fleet::new(host.paths()),
                owned: true,
            },
        }
    }

    async fn finish(self) {
        if self.owned {
            self.fleet.close().await;
        }
    }
}

/// Serves a remote `op: "relay"` stream when `input` is `Send + 'static` (`serve_with_options`,
/// used by `legion stream` and `legion gate`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn serve_relay_remote_spawned<R: Read + Send + 'static, W: Write>(
    host: &Host,
    pinned: Option<&str>,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    as_principal: Option<String>,
    on: String,
    request: Value,
    hops: u32,
    recorded: Value,
    started: Instant,
    mut input: BufReader<R>,
    mut output: BufWriter<W>,
) -> Result<(), ErrorBody> {
    let config = Arc::new(ConfigStore::new(host.paths().config_dir()));
    let (inner_op, inner_map) = match validate_relay_header(host, &on, request) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = reply_error(&mut output, &error);
            record_for_target(
                host,
                &on,
                pinned.map(str::to_owned),
                door,
                device,
                "stream.relay",
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };
    let audit_tool = format!("stream.{}", inner_op.name());
    let next_hops = hops.saturating_add(1);
    if next_hops > MAX_HOPS {
        let error = ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "Relaying stream.{} to {on} exceeded the maximum of {MAX_HOPS} hops (possible routing loop).",
                inner_op.name()
            ),
        )
        .with_hint(
            "Check fleet.toml and node.toml on the machines along the path so they do not forward to each other in a cycle.",
        )
        .with_machine(host.name());
        let _ = reply_error(&mut output, &error);
        record_for_target(
            host,
            &on,
            pinned.map(str::to_owned),
            door,
            device,
            &audit_tool,
            recorded,
            started,
            &Err(error.clone()),
        );
        return Err(error);
    }

    let principal = match authorise_relay(
        host,
        &config,
        pinned,
        door,
        options.pairing_id.as_deref(),
        as_principal.as_deref(),
        &inner_op,
    ) {
        Ok(principal) => principal,
        Err((principal, error)) => {
            let _ = reply_error(&mut output, &error);
            record_for_target(
                host,
                &on,
                principal,
                door,
                device,
                &audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    let rt = match RuntimeChoice::acquire(options, host) {
        Ok(rt) => rt,
        Err(error) => {
            let _ = reply_error(&mut output, &error);
            record_for_target(
                host,
                &on,
                Some(principal),
                door,
                device,
                &audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };
    let relay_fleet = RelayFleet::acquire(host, options);
    let handle = rt.handle().clone();
    let auth_target = if matches!(inner_op, Op::Tunnel) {
        RelayAuthTarget::Tunnel
    } else {
        RelayAuthTarget::Tool(inner_op.authorised_as(), inner_op.also_needs())
    };
    let auth_check = RelayAuthCheck::new(
        host,
        Arc::clone(&config),
        ActsAs::new(pinned, as_principal.as_deref(), &principal),
        options,
        auth_target,
    );
    let _watchdog = RelayRevokeWatchdog::start(auth_check.clone());

    if matches!(
        inner_op,
        Op::Get {
            keep_open: true,
            ..
        }
    ) {
        let (tx, rx) = mpsc::sync_channel::<Result<Option<(Header, Value)>, ErrorBody>>(1);
        std::thread::spawn(move || {
            loop {
                let next = read_next_header(&mut input);
                let stop = matches!(next, Ok(None) | Err(_));
                if tx.send(next).is_err() || stop {
                    break;
                }
            }
        });
        return handle.block_on(async move {
            let res = relay_keep_open_gets(
                host,
                &config,
                &relay_fleet.fleet,
                pinned,
                door,
                device,
                options,
                &auth_check,
                &on,
                as_principal,
                principal,
                inner_op,
                inner_map,
                next_hops,
                recorded,
                started,
                &mut output,
                |bucket| {
                    let idle_since = Instant::now();
                    loop {
                        if options
                            .shutdown
                            .as_ref()
                            .is_some_and(CancellationToken::is_cancelled)
                            || auth_check.is_revoked()
                            || options
                                .client_gone
                                .as_ref()
                                .is_some_and(CancellationToken::is_cancelled)
                        {
                            return NextHeader::IdleExit;
                        }
                        if let Some(pending) = bucket.as_ref()
                            && pending.started.elapsed() >= options.audit_coalesce_window
                            && let Some(finished) = bucket.take()
                        {
                            finished.flush(host, door, device);
                        }
                        let elapsed_idle = idle_since.elapsed();
                        if elapsed_idle >= options.keep_open_idle_timeout {
                            return NextHeader::IdleExit;
                        }
                        let until_idle =
                            options.keep_open_idle_timeout.saturating_sub(elapsed_idle);
                        let until_flush = bucket
                            .as_ref()
                            .map(|b| {
                                options
                                    .audit_coalesce_window
                                    .saturating_sub(b.started.elapsed())
                            })
                            .unwrap_or(until_idle);
                        let wait = until_idle.min(until_flush).min(SHUTDOWN_POLL_SLICE);
                        match rx.recv_timeout(wait) {
                            Ok(Ok(Some(pair))) => return NextHeader::Header(pair),
                            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
                                return NextHeader::Eof;
                            }
                            Ok(Err(err)) => return NextHeader::Error(err),
                            Err(RecvTimeoutError::Timeout) => {}
                        }
                    }
                },
            )
            .await;
            relay_fleet.finish().await;
            res
        });
    }

    handle.block_on(async move {
        let declared = match &inner_op {
            Op::Put { size, .. } => Some((*size, None)),
            Op::Patch { size, ranges, .. } => Some((*size, Some(ranges.as_slice()))),
            _ => None,
        };
        let res = match &inner_op {
            Op::Put { .. } | Op::Patch { .. } | Op::Unpack { .. } => {
                relay_write_spawned(
                    host,
                    &config,
                    &relay_fleet.fleet,
                    door,
                    device,
                    options,
                    &auth_check,
                    &on,
                    principal,
                    &audit_tool,
                    declared,
                    inner_map,
                    next_hops,
                    recorded,
                    started,
                    input,
                    &mut output,
                )
                .await
            }
            Op::Tunnel => {
                relay_tunnel_spawned(
                    host,
                    &config,
                    &relay_fleet.fleet,
                    door,
                    device,
                    options,
                    &auth_check,
                    &on,
                    principal,
                    inner_map,
                    next_hops,
                    recorded,
                    started,
                    input,
                    &mut output,
                )
                .await
            }
            _ => {
                relay_read_or_control(
                    host,
                    &config,
                    &relay_fleet.fleet,
                    door,
                    device,
                    options,
                    &auth_check,
                    &on,
                    principal,
                    inner_op,
                    inner_map,
                    next_hops,
                    recorded,
                    started,
                    &mut output,
                )
                .await
            }
        };
        relay_fleet.finish().await;
        res
    })
}

struct OpenedDownstream {
    stdin: ChildStdin,
    stdout: AsyncBufReader<PipeReader>,
    guard: DownstreamGuard,
    stderr: std::sync::Arc<StderrTail>,
    next_hop: String,
    chained: bool,
}

#[allow(clippy::too_many_arguments)]
async fn open_and_greet_downstream(
    fleet: &Fleet,
    config: &ConfigStore,
    host: &Host,
    target: &str,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    revoke_kill_delay: Duration,
    is_tunnel: bool,
) -> Result<OpenedDownstream, ErrorBody> {
    let pipe_cancel = CancellationToken::new();
    let opened_pipe = tokio::select! {
        biased;
        () = async {
            match options.shutdown.as_ref() {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        } => {
            pipe_cancel.cancel();
            return Err(relay_shutdown_error(host.name()));
        }
        () = auth_check.revoke_token().cancelled() => {
            pipe_cancel.cancel();
            return Err(auth_check.denied_or_generic());
        }
        () = async {
            match options.client_gone.as_ref() {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        } => {
            pipe_cancel.cancel();
            return Err(client_gone_error(host.name()));
        }
        res = fleet.open_relay_stream_pipe(config, host.name(), target, pipe_cancel.clone()) => res?,
    };
    let RelayPipe {
        pipe,
        next_hop,
        chained,
    } = opened_pipe;
    let stderr = pipe.stderr_tail().clone();
    let (stdin, stdout, handle) = pipe.into_parts();
    let mut stdout = AsyncBufReader::with_capacity(OUTPUT_BUFFER, stdout);

    let timeout = options.downstream_read_timeout;
    #[cfg(debug_assertions)]
    let timeout = host.relay_startup_timeout.unwrap_or(timeout);
    let greet_timeout = DOWNSTREAM_GREETING_TIMEOUT.min(timeout);
    let greet_res = match wait_downstream(
        read_downstream_greeting(&mut stdout, &next_hop, target, chained, is_tunnel, &stderr),
        greet_timeout,
        options.shutdown.as_ref(),
        options.client_gone.as_ref(),
        Some(auth_check.revoke_token()),
        None,
        None,
    )
    .await
    {
        DownstreamWait::Ready(inner) => inner,
        DownstreamWait::Shutdown => Err(relay_shutdown_error(host.name())),
        DownstreamWait::Revoked => Err(auth_check.denied_or_generic()),
        DownstreamWait::ClientGone => Err(client_gone_error(host.name())),
        DownstreamWait::TimedOut => {
            let mut err = ErrorBody::new(
                ErrorCode::Timeout,
                format!(
                    "Timed out waiting for {next_hop} to start legion stream after {}.",
                    format_timeout(greet_timeout)
                ),
            )
            .with_machine(&next_hop);
            let text = stderr.text();
            if !text.is_empty() {
                err = err.with_hint(format!("Remote stderr: {text}"));
            }
            Err(err)
        }
    };

    match greet_res {
        Ok(()) => Ok(OpenedDownstream {
            stdin,
            stdout,
            guard: DownstreamGuard::new(
                handle,
                auth_check.revoke_token().clone(),
                revoke_kill_delay,
            ),
            stderr,
            next_hop,
            chained,
        }),
        Err(err) => {
            drop(stdin);
            drop(stdout);
            handle.close(DOWNSTREAM_ABORT_GRACE).await;
            Err(err)
        }
    }
}

async fn read_downstream_greeting(
    stdout: &mut AsyncBufReader<PipeReader>,
    next_hop: &str,
    target: &str,
    chained: bool,
    is_tunnel: bool,
    stderr: &std::sync::Arc<StderrTail>,
) -> Result<(), ErrorBody> {
    let mut noise_lines = 0usize;
    let mut noise_bytes = 0usize;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = read_bounded_async_line(stdout, &mut buf, MAX_REPLY_LINE, || {})
            .await
            .map_err(|err| {
                ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("Reading stream greeting from {next_hop} failed: {err}."),
                )
                .with_machine(next_hop)
            })?;
        if n == 0 {
            let mut err = ErrorBody::new(
                ErrorCode::Unreachable,
                format!("The stream to {next_hop} closed before answering."),
            )
            .with_machine(next_hop);
            let text = stderr.text();
            if !text.is_empty() {
                err = err.with_hint(format!("Remote stderr: {text}"));
            }
            return Err(err);
        }
        if let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(&buf)
            && let Some(spoken) = fields.get("protocol")
        {
            if spoken.as_u64() != Some(u64::from(STREAM_PROTOCOL)) {
                return Err(ErrorBody::new(
                    ErrorCode::Unsupported,
                    format!(
                        "{next_hop} speaks stream protocol {spoken}, and this node speaks stream protocol {STREAM_PROTOCOL}."
                    ),
                )
                .with_hint("Update legion on whichever machine is older.")
                .with_machine(next_hop));
            }
            let has_cap = |cap: &str| {
                fields
                    .get("capabilities")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().filter_map(Value::as_str).any(|c| c == cap))
            };
            if chained {
                let required = if is_tunnel {
                    CAP_STREAM_RELAY_TUNNEL
                } else {
                    CAP_STREAM_RELAY
                };
                if !has_cap(required) {
                    let message = if is_tunnel {
                        format!(
                            "{next_hop} needs an update before it can relay sealed sessions to {target}."
                        )
                    } else {
                        format!(
                            "{next_hop} needs an update before it can pass files along from {target}."
                        )
                    };
                    let hint = if is_tunnel {
                        format!(
                            "Update legion on {next_hop} so it advertises `{CAP_STREAM_RELAY_TUNNEL}`."
                        )
                    } else {
                        format!("Update legion on {next_hop} so it supports relayed streams.")
                    };
                    return Err(ErrorBody::new(ErrorCode::Unsupported, message)
                        .with_hint(hint)
                        .with_machine(next_hop)
                        .with_details(json!({
                            "reason": "relay_too_old",
                            "relay": next_hop,
                            "target": target,
                        })));
                }
            } else if is_tunnel && !has_cap(CAP_STREAM_TUNNEL) {
                return Err(ErrorBody::new(
                    ErrorCode::Unsupported,
                    format!(
                        "{target} needs an update before it can accept sealed tunnel sessions."
                    ),
                )
                .with_hint(format!(
                    "Update legion on {target} so it advertises `{CAP_STREAM_TUNNEL}`."
                ))
                .with_machine(target)
                .with_details(json!({
                    "reason": "target_too_old",
                    "target": target,
                })));
            }
            return Ok(());
        }
        noise_lines += 1;
        noise_bytes += buf.len();
        if noise_lines > MAX_NOISE_LINES || noise_bytes > MAX_NOISE_BYTES {
            return Err(ErrorBody::new(
                ErrorCode::Unreachable,
                format!(
                    "{next_hop} sent too much non-protocol output before starting legion stream."
                ),
            )
            .with_machine(next_hop));
        }
    }
}

/// Tells whoever waits, when something long is on its way through this node, that it still is, as
/// often as a target at work does.
struct OnItsWay<'a, W: Write> {
    output: &'a mut BufWriter<W>,
    said: tokio::time::Instant,
}

impl<'a, W: Write> OnItsWay<'a, W> {
    fn new(output: &'a mut BufWriter<W>) -> Self {
        Self {
            output,
            said: tokio::time::Instant::now(),
        }
    }

    /// Some more of it came or went.
    fn moved(&mut self) {
        if self.said.elapsed() >= HEARTBEAT {
            self.said = tokio::time::Instant::now();
            // That it cannot be written shows when the answer is passed on.
            let _ = line(self.output, &json!({"busy": true})).and_then(|()| self.output.flush());
        }
    }
}

/// Sends the header of a request on, which can list so many ranges that a slow link takes minutes.
#[allow(clippy::too_many_arguments)]
async fn send_downstream_header<W: Write>(
    stdin: &mut (impl AsyncWrite + Unpin),
    header: &[u8],
    host: &Host,
    target: &str,
    next_hop: &str,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let idle = options.downstream_read_timeout;
    let mut on_its_way = OnItsWay::new(output);
    let sent = wait_downstream(
        write_line(stdin, header, idle, || on_its_way.moved()),
        // Both limits are kept by `write_line`.
        Duration::MAX,
        options.shutdown.as_ref(),
        options.client_gone.as_ref(),
        Some(auth_check.revoke_token()),
        None,
        None,
    )
    .await;
    match sent {
        DownstreamWait::Ready(Ok(())) => Ok(()),
        DownstreamWait::Ready(Err(err)) => {
            let code = match err.kind() {
                io::ErrorKind::TimedOut => ErrorCode::Timeout,
                _ => ErrorCode::Unreachable,
            };
            let message = format!("Could not send the stream request to {next_hop}: {err}.");
            Err(ErrorBody::new(code, message).with_machine(next_hop))
        }
        DownstreamWait::Shutdown => Err(relay_shutdown_error(host.name())),
        DownstreamWait::Revoked => Err(auth_check.denied_or_generic()),
        DownstreamWait::ClientGone => Err(client_gone_error(host.name())),
        DownstreamWait::TimedOut => Err(downstream_timeout_error(target, idle)),
    }
}

/// Passes on a reply that can be some megabytes long, such as a list of blocks, for as long as the
/// caller may have it.
async fn pass_on_checked<W: Write>(
    reply: &[u8],
    host: &Host,
    auth_check: &RelayAuthCheck,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let mut since_check = 0;
    for chunk in reply.chunks(OUTPUT_BUFFER) {
        auth_check
            .maybe_recheck_async(&mut since_check, None)
            .await?;
        output
            .write_all(chunk)
            .and_then(|()| output.flush())
            .map_err(|err| machine_or(gone(&err), host.name()))?;
        since_check += chunk.len() as u64;
    }
    Ok(())
}

enum ReplyLine {
    /// A non-busy, non-error JSON reply line (raw bytes ending in `\n`) and its parsed object.
    Json(Vec<u8>, Map<String, Value>),
    /// Downstream returned `{"error": ...}` (with `machine` ensured).
    RemoteError(ErrorBody),
    /// Downstream closed stdout cleanly before sending a reply.
    Eof,
}

/// Reads downstream JSON lines, forwarding any `{"busy": true}` heartbeats verbatim to `output`
/// until the first non-busy reply line, remote error, or EOF arrives. A target that says nothing else
/// for [`StreamServeOptions::most_busy`], while nothing is written to it either, is given up on.
#[allow(clippy::too_many_arguments)]
async fn read_downstream_reply_forwarding_busy<W: Write>(
    stdout: &mut (impl AsyncBufRead + Unpin),
    host: &Host,
    target: &str,
    options: &StreamServeOptions,
    longest: usize,
    auth_check: &RelayAuthCheck,
    progress: Option<&Progress>,
    external_timeout: Option<&CancellationToken>,
    heartbeat: Option<&Notify>,
    output: &mut BufWriter<W>,
) -> Result<ReplyLine, ErrorBody> {
    let started = Instant::now();
    let mut buf = Vec::new();
    let only_read = Notify::new();
    // What is written and what is read both show that the target has not stalled.
    let moved = progress.map_or(&only_read, |progress| &progress.made);
    loop {
        buf.clear();
        // A line is passed on once it is whole.
        let mut on_its_way = OnItsWay::new(output);
        let arriving = || {
            moved.notify_one();
            on_its_way.moved();
        };
        let read_res = match wait_downstream(
            read_bounded_async_line(stdout, &mut buf, longest, arriving),
            options.downstream_read_timeout,
            options.shutdown.as_ref(),
            options.client_gone.as_ref(),
            Some(auth_check.revoke_token()),
            Some(moved),
            external_timeout,
        )
        .await
        {
            DownstreamWait::Ready(res) => res,
            DownstreamWait::Shutdown => {
                return Err(relay_shutdown_error(host.name()));
            }
            DownstreamWait::Revoked => {
                return Err(auth_check.denied_or_generic());
            }
            DownstreamWait::ClientGone => {
                return Err(client_gone_error(host.name()));
            }
            DownstreamWait::TimedOut => {
                return Err(downstream_timeout_error(
                    target,
                    options.downstream_read_timeout,
                ));
            }
        };
        let n = read_res.map_err(|err| unread_line_error("stream reply", target, &err))?;
        if n == 0 {
            return Ok(ReplyLine::Eof);
        }
        let Value::Object(fields) = serde_json::from_slice::<Value>(&buf).map_err(|_| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{target} answered the relayed stream with non-JSON output."),
            )
            .with_machine(target)
        })?
        else {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{target} answered the relayed stream with a non-object JSON line."),
            )
            .with_machine(target));
        };
        if fields.len() == 1 && fields.get("busy") == Some(&Value::Bool(true)) {
            let moved = progress.and_then(Progress::last).unwrap_or(started);
            if moved.elapsed() > options.most_busy {
                return Err(busy_too_long_error(target, options.most_busy));
            }
            if let Some(heartbeat) = heartbeat {
                heartbeat.notify_one();
            }
            output
                .write_all(&buf)
                .and_then(|()| output.flush())
                .map_err(|err| machine_or(gone(&err), host.name()))?;
            continue;
        }
        if let Some(err_val) = fields.get("error") {
            let body = match serde_json::from_value::<ErrorBody>(err_val.clone()) {
                Ok(body) => machine_or(body, target),
                Err(_) => {
                    let message = err_val
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            format!(
                                "{target} answered the relayed stream with an unrecognised error."
                            )
                        });
                    let machine = err_val
                        .get("machine")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(target);
                    let mut fallback =
                        ErrorBody::new(ErrorCode::Failed, message).with_machine(machine);
                    if let Some(hint) = err_val
                        .get("hint")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        fallback = fallback.with_hint(hint);
                    }
                    fallback
                }
            };
            return Ok(ReplyLine::RemoteError(body));
        }
        return Ok(ReplyLine::Json(buf, fields));
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay_read_or_control<W: Write>(
    host: &Host,
    config: &ConfigStore,
    fleet: &Fleet,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    target: &str,
    principal: String,
    inner_op: Op,
    inner_map: Map<String, Value>,
    next_hops: u32,
    recorded: Value,
    started: Instant,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let audit_tool = format!("stream.{}", inner_op.name());
    let opened = match open_and_greet_downstream(
        fleet,
        config,
        host,
        target,
        options,
        auth_check,
        Duration::from_millis(80),
        false,
    )
    .await
    {
        Ok(opened) => opened,
        Err(error) => {
            let error = machine_or(error, host.name());
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                &audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    let OpenedDownstream {
        mut stdin,
        mut stdout,
        guard,
        stderr,
        next_hop,
        chained,
    } = opened;

    let header_bytes = build_downstream_header(inner_map, &principal, target, chained, next_hops);
    let sent = send_downstream_header(
        &mut stdin,
        &header_bytes,
        host,
        target,
        &next_hop,
        options,
        auth_check,
        output,
    )
    .await;
    // Read/control operations carry no request body; half-close downstream stdin immediately.
    drop(stdin);

    if let Err(error) = sent {
        drop(stdout);
        guard.close(DOWNSTREAM_ABORT_GRACE).await;
        let _ = reply_error(output, &error);
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            &audit_tool,
            recorded,
            started,
            &Err(error.clone()),
        );
        return Err(error);
    }

    let longest_reply = match inner_op {
        Op::Blocks { .. } | Op::Stat { blocks: true, .. } => MAX_BLOCKS_LINE,
        _ => MAX_REPLY_LINE,
    };
    let first_reply = read_downstream_reply_forwarding_busy(
        &mut stdout,
        host,
        target,
        options,
        longest_reply,
        auth_check,
        None,
        None,
        None,
        output,
    )
    .await;

    if let Some(denied) = auth_check.denied_error() {
        drop(stdout);
        guard.close(DOWNSTREAM_ABORT_GRACE).await;
        let _ = reply_error(output, &denied);
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            &audit_tool,
            recorded,
            started,
            &Err(denied.clone()),
        );
        return Err(denied);
    }

    let (first_raw, first_fields) = match first_reply {
        Ok(ReplyLine::Json(raw, fields)) => (raw, fields),
        Ok(ReplyLine::RemoteError(error)) => {
            drop(stdout);
            guard.close(DOWNSTREAM_CLOSE_GRACE).await;
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                &audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
        Ok(ReplyLine::Eof) => {
            drop(stdout);
            guard.close(DOWNSTREAM_ABORT_GRACE).await;
            let mut error = ErrorBody::new(
                ErrorCode::Unreachable,
                format!("The stream to {target} closed before answering."),
            )
            .with_machine(target);
            let text = stderr.text();
            if !text.is_empty() {
                error = error.with_hint(format!("Remote stderr: {text}"));
            }
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                &audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
        Err(error) => {
            drop(stdout);
            guard.close(DOWNSTREAM_ABORT_GRACE).await;
            let error = machine_or(error, host.name());
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                &audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    let outcome: Result<(), ErrorBody> = match inner_op {
        Op::Blocks { .. } | Op::Stat { blocks: true, .. } => {
            pass_on_checked(&first_raw, host, auth_check, output).await
        }
        Op::Stat { .. }
        | Op::Delete { .. }
        | Op::Rename { .. }
        | Op::ProbeRead { .. }
        | Op::ProbeWrite { .. } => output
            .write_all(&first_raw)
            .and_then(|()| output.flush())
            .map_err(|err| machine_or(gone(&err), host.name())),
        Op::Manifest { .. } => {
            let first_done = first_fields.get("done") == Some(&Value::Bool(true));
            let res = output
                .write_all(&first_raw)
                .and_then(|()| output.flush())
                .map_err(|err| machine_or(gone(&err), host.name()));
            if res.is_err() || first_done {
                res
            } else {
                pump_manifest_lines(&mut stdout, host, target, options, auth_check, output).await
            }
        }
        Op::Get { .. } | Op::GetRanges { .. } => {
            let ready: Result<GetReady, _> = serde_json::from_value(Value::Object(first_fields));
            match ready {
                Ok(ready) => {
                    if let Err(err) = output.write_all(&first_raw).and_then(|()| output.flush()) {
                        Err(machine_or(gone(&err), host.name()))
                    } else {
                        pump_exact_bytes(
                            &mut stdout,
                            ready.length,
                            host,
                            options,
                            auth_check,
                            target,
                            output,
                        )
                        .await
                    }
                }
                Err(_) => {
                    let error = ErrorBody::new(
                        ErrorCode::Failed,
                        format!("{target} answered relayed get with an unexpected reply."),
                    )
                    .with_machine(target);
                    let _ = reply_error(output, &error);
                    Err(error)
                }
            }
        }
        Op::Pack { .. } => {
            if let Err(err) = output.write_all(&first_raw).and_then(|()| output.flush()) {
                Err(machine_or(gone(&err), host.name()))
            } else {
                pump_bytes_to_eof(&mut stdout, host, target, options, auth_check, output).await
            }
        }
        Op::Put { .. }
        | Op::Patch { .. }
        | Op::Unpack { .. }
        | Op::Relay { .. }
        | Op::Tunnel
        | Op::Lock { .. } => {
            unreachable!()
        }
    };

    drop(stdout);
    let close_grace = if outcome.is_ok() {
        DOWNSTREAM_CLOSE_GRACE
    } else {
        DOWNSTREAM_ABORT_GRACE
    };
    guard.close(close_grace).await;

    let outcome = match (outcome, auth_check.denied_error()) {
        (Err(_), Some(denied)) => Err(denied),
        (other, _) => other,
    };

    record_for_target(
        host,
        target,
        Some(principal),
        door,
        device,
        &audit_tool,
        recorded,
        started,
        &outcome,
    );
    outcome
}

async fn pump_manifest_lines<W: Write>(
    stdout: &mut AsyncBufReader<PipeReader>,
    host: &Host,
    target: &str,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let mut buf = Vec::new();
    let mut since_check = 0u64;
    let moved = Notify::new();
    loop {
        if let Err(err) = auth_check.maybe_recheck_async(&mut since_check, None).await {
            let _ = reply_error(output, &err);
            return Err(err);
        }
        buf.clear();
        let read_res = match wait_downstream(
            read_bounded_async_line(stdout, &mut buf, MAX_REPLY_LINE, || moved.notify_one()),
            options.downstream_read_timeout,
            options.shutdown.as_ref(),
            options.client_gone.as_ref(),
            Some(auth_check.revoke_token()),
            Some(&moved),
            None,
        )
        .await
        {
            DownstreamWait::Ready(res) => res,
            DownstreamWait::Shutdown => {
                let err = relay_shutdown_error(host.name());
                let _ = reply_error(output, &err);
                return Err(err);
            }
            DownstreamWait::Revoked => {
                let err = auth_check.denied_or_generic();
                let _ = reply_error(output, &err);
                return Err(err);
            }
            DownstreamWait::ClientGone => {
                return Err(client_gone_error(host.name()));
            }
            DownstreamWait::TimedOut => {
                let err = downstream_timeout_error(target, options.downstream_read_timeout);
                let _ = reply_error(output, &err);
                return Err(err);
            }
        };
        let n = match read_res {
            Ok(n) => n,
            Err(err) => {
                let error = unread_line_error("manifest stream", target, &err);
                let _ = reply_error(output, &error);
                return Err(error);
            }
        };
        if n == 0 {
            let error = ErrorBody::new(
                ErrorCode::Failed,
                format!("The manifest stream from {target} ended before finishing."),
            )
            .with_machine(target);
            let _ = reply_error(output, &error);
            return Err(error);
        }
        output
            .write_all(&buf)
            .and_then(|()| output.flush())
            .map_err(|err| machine_or(gone(&err), host.name()))?;
        since_check = since_check.saturating_add(n as u64);
        if let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(&buf) {
            if fields.get("done") == Some(&Value::Bool(true)) {
                return Ok(());
            }
            if let Some(err_val) = fields.get("error")
                && let Ok(body) = serde_json::from_value::<ErrorBody>(err_val.clone())
            {
                return Err(machine_or(body, target));
            }
        }
    }
}

async fn pump_exact_bytes<W: Write>(
    stdout: &mut AsyncBufReader<PipeReader>,
    expected: u64,
    host: &Host,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    target: &str,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let mut remaining = expected;
    let mut since_check = 0u64;
    let mut buf = vec![0u8; OUTPUT_BUFFER];

    while remaining > 0 {
        if options
            .shutdown
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(relay_shutdown_error(host.name()));
        }
        auth_check
            .maybe_recheck_async(&mut since_check, None)
            .await?;
        if options
            .client_gone
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(client_gone_error(host.name()));
        }
        let want = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let read_res = match wait_downstream(
            stdout.read(&mut buf[..want]),
            options.downstream_read_timeout,
            options.shutdown.as_ref(),
            options.client_gone.as_ref(),
            Some(auth_check.revoke_token()),
            None,
            None,
        )
        .await
        {
            DownstreamWait::Ready(res) => res,
            DownstreamWait::Shutdown => {
                return Err(relay_shutdown_error(host.name()));
            }
            DownstreamWait::Revoked => {
                return Err(auth_check.denied_or_generic());
            }
            DownstreamWait::ClientGone => {
                return Err(client_gone_error(host.name()));
            }
            DownstreamWait::TimedOut => {
                return Err(downstream_timeout_error(
                    target,
                    options.downstream_read_timeout,
                ));
            }
        };
        let n = read_res.map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("Reading relayed bytes from {target} failed: {err}."),
            )
            .with_machine(target)
        })?;
        if n == 0 {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("The relayed stream from {target} ended with {remaining} bytes remaining."),
            )
            .with_machine(target));
        }
        // Flush per fixed chunk so backpressure stays tight and a client disappearing mid-get is
        // noticed within one bounded buffer rather than buffered silently.
        output
            .write_all(&buf[..n])
            .and_then(|()| output.flush())
            .map_err(|err| machine_or(gone(&err), host.name()))?;
        remaining -= n as u64;
        since_check = since_check.saturating_add(n as u64);
        auth_check
            .maybe_recheck_async(&mut since_check, None)
            .await?;
    }
    Ok(())
}

async fn pump_bytes_to_eof<W: Write>(
    stdout: &mut AsyncBufReader<PipeReader>,
    host: &Host,
    target: &str,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let mut buf = vec![0u8; OUTPUT_BUFFER];
    let mut since_check = 0u64;
    loop {
        if options
            .shutdown
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(relay_shutdown_error(host.name()));
        }
        auth_check
            .maybe_recheck_async(&mut since_check, None)
            .await?;
        if options
            .client_gone
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(client_gone_error(host.name()));
        }
        let read_res = match wait_downstream(
            stdout.read(&mut buf),
            options.downstream_read_timeout,
            options.shutdown.as_ref(),
            options.client_gone.as_ref(),
            Some(auth_check.revoke_token()),
            None,
            None,
        )
        .await
        {
            DownstreamWait::Ready(res) => res,
            DownstreamWait::Shutdown => {
                return Err(relay_shutdown_error(host.name()));
            }
            DownstreamWait::Revoked => {
                return Err(auth_check.denied_or_generic());
            }
            DownstreamWait::ClientGone => {
                return Err(client_gone_error(host.name()));
            }
            DownstreamWait::TimedOut => {
                return Err(downstream_timeout_error(
                    target,
                    options.downstream_read_timeout,
                ));
            }
        };
        let n = read_res.map_err(|err| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("Reading relayed archive from {target} failed: {err}."),
            )
            .with_machine(target)
        })?;
        if n == 0 {
            return Ok(());
        }
        output
            .write_all(&buf[..n])
            .and_then(|()| output.flush())
            .map_err(|err| machine_or(gone(&err), host.name()))?;
        since_check = since_check.saturating_add(n as u64);
        auth_check
            .maybe_recheck_async(&mut since_check, None)
            .await?;
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay_keep_open_gets<W: Write>(
    host: &Host,
    config: &ConfigStore,
    fleet: &Fleet,
    pinned: Option<&str>,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    target: &str,
    first_as_principal: Option<String>,
    first_principal: String,
    first_op: Op,
    first_inner_map: Map<String, Value>,
    first_next_hops: u32,
    first_recorded: Value,
    first_started: Instant,
    output: &mut BufWriter<W>,
    mut next_header: impl FnMut(&mut Option<GetAuditBucket>) -> NextHeader,
) -> Result<(), ErrorBody> {
    let opened = match open_and_greet_downstream(
        fleet,
        config,
        host,
        target,
        options,
        auth_check,
        Duration::from_millis(80),
        false,
    )
    .await
    {
        Ok(opened) => opened,
        Err(error) => {
            let error = machine_or(error, host.name());
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(first_principal),
                door,
                device,
                "stream.get",
                first_recorded,
                first_started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    let OpenedDownstream {
        mut stdin,
        mut stdout,
        guard,
        stderr,
        next_hop,
        chained,
    } = opened;

    struct PendingRelayedGet {
        as_principal: Option<String>,
        principal: String,
        path: String,
        inner_map: Map<String, Value>,
        next_hops: u32,
        recorded: Value,
        started: Instant,
    }

    let first_path = match &first_op {
        Op::Get { path, .. } => path.clone(),
        _ => String::new(),
    };
    let mut current = Some(PendingRelayedGet {
        as_principal: first_as_principal,
        principal: first_principal,
        path: first_path,
        inner_map: first_inner_map,
        next_hops: first_next_hops,
        recorded: first_recorded,
        started: first_started,
    });
    let mut bucket: Option<GetAuditBucket> = None;

    let res: Result<(), ErrorBody> = loop {
        let req = match current.take() {
            Some(req) => req,
            None => match next_header(&mut bucket) {
                NextHeader::Header((hdr, rec)) => {
                    let started = Instant::now();
                    let Op::Relay {
                        on: next_on,
                        request: next_req,
                        hops: next_hops_in,
                    } = hdr.op
                    else {
                        let err = ErrorBody::new(
                            ErrorCode::InvalidArgs,
                            "A persistent relayed keep_open stream accepts only relay get operations.",
                        )
                        .with_machine(host.name());
                        if reply_error(output, &err).is_err() {
                            break Err(err);
                        }
                        record_for_target(
                            host,
                            target,
                            pinned.map(str::to_owned),
                            door,
                            device,
                            &format!("stream.{}", hdr.op.name()),
                            rec,
                            started,
                            &Err(err),
                        );
                        continue;
                    };
                    if next_on != target {
                        let err = ErrorBody::new(
                            ErrorCode::InvalidArgs,
                            format!(
                                "A persistent relayed stream to {target} cannot switch to {next_on}."
                            ),
                        )
                        .with_machine(host.name());
                        if reply_error(output, &err).is_err() {
                            break Err(err);
                        }
                        record_for_target(
                            host,
                            &next_on,
                            pinned.map(str::to_owned),
                            door,
                            device,
                            "stream.relay",
                            rec,
                            started,
                            &Err(err),
                        );
                        continue;
                    }
                    let (inner_op, inner_map) = match parse_relay_inner(host, next_req) {
                        Ok(parsed) => parsed,
                        Err(err) => {
                            if reply_error(output, &err).is_err() {
                                break Err(err);
                            }
                            record_for_target(
                                host,
                                target,
                                pinned.map(str::to_owned),
                                door,
                                device,
                                "stream.relay",
                                rec,
                                started,
                                &Err(err),
                            );
                            continue;
                        }
                    };
                    let Op::Get { path, .. } = &inner_op else {
                        let err = ErrorBody::new(
                            ErrorCode::InvalidArgs,
                            "A persistent keep_open stream accepts only get operations.",
                        )
                        .with_machine(host.name());
                        if reply_error(output, &err).is_err() {
                            break Err(err);
                        }
                        record_for_target(
                            host,
                            target,
                            pinned.map(str::to_owned),
                            door,
                            device,
                            &format!("stream.{}", inner_op.name()),
                            rec,
                            started,
                            &Err(err),
                        );
                        continue;
                    };
                    let path = path.clone();
                    let next_hops = next_hops_in.saturating_add(1);
                    if next_hops > MAX_HOPS {
                        let err = ErrorBody::new(
                            ErrorCode::Failed,
                            format!(
                                "Relaying stream.get to {target} exceeded the maximum of {MAX_HOPS} hops (possible routing loop)."
                            ),
                        )
                        .with_machine(host.name());
                        if reply_error(output, &err).is_err() {
                            break Err(err);
                        }
                        record_for_target(
                            host,
                            target,
                            pinned.map(str::to_owned),
                            door,
                            device,
                            "stream.get",
                            rec,
                            started,
                            &Err(err),
                        );
                        continue;
                    }
                    let principal = match authorise_relay(
                        host,
                        config,
                        pinned,
                        door,
                        options.pairing_id.as_deref(),
                        hdr.as_principal.as_deref(),
                        &inner_op,
                    ) {
                        Ok(p) => p,
                        Err((principal, error)) => {
                            if let Some(pending) = bucket.take() {
                                pending.flush(host, door, device);
                            }
                            if reply_error(output, &error).is_err() {
                                break Err(error);
                            }
                            record_for_target(
                                host,
                                target,
                                principal,
                                door,
                                device,
                                "stream.get",
                                rec,
                                started,
                                &Err(error),
                            );
                            continue;
                        }
                    };
                    PendingRelayedGet {
                        as_principal: hdr.as_principal,
                        principal,
                        path,
                        inner_map,
                        next_hops,
                        recorded: rec,
                        started,
                    }
                }
                NextHeader::Eof | NextHeader::IdleExit => break Ok(()),
                NextHeader::Error(error) => {
                    let error = machine_or(error, host.name());
                    let _ = reply_error(output, &error);
                    break Err(error);
                }
            },
        };

        auth_check.set_acts_as(ActsAs::new(
            pinned,
            req.as_principal.as_deref(),
            &req.principal,
        ));
        let header_bytes = build_downstream_header(
            req.inner_map,
            &req.principal,
            target,
            chained,
            req.next_hops,
        );
        let sent = send_downstream_header(
            &mut stdin,
            &header_bytes,
            host,
            target,
            &next_hop,
            options,
            auth_check,
            output,
        )
        .await;
        if let Err(error) = sent {
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(req.principal),
                door,
                device,
                "stream.get",
                req.recorded,
                req.started,
                &Err(error.clone()),
            );
            break Err(error);
        }

        let reply = read_downstream_reply_forwarding_busy(
            &mut stdout,
            host,
            target,
            options,
            MAX_REPLY_LINE,
            auth_check,
            None,
            None,
            None,
            output,
        )
        .await;
        if let Some(denied) = auth_check.denied_error() {
            let _ = reply_error(output, &denied);
            record_for_target(
                host,
                target,
                Some(req.principal),
                door,
                device,
                "stream.get",
                req.recorded,
                req.started,
                &Err(denied.clone()),
            );
            break Err(denied);
        }
        let (raw_ready, ready_fields) = match reply {
            Ok(ReplyLine::Json(raw, fields)) => (raw, fields),
            Ok(ReplyLine::RemoteError(error)) => {
                if error.code == ErrorCode::Denied
                    && let Some(pending) = bucket.take()
                {
                    pending.flush(host, door, device);
                }
                if reply_error(output, &error).is_err() {
                    break Err(error);
                }
                record_for_target(
                    host,
                    target,
                    Some(req.principal),
                    door,
                    device,
                    "stream.get",
                    req.recorded,
                    req.started,
                    &Err(error),
                );
                continue;
            }
            Ok(ReplyLine::Eof) => {
                let mut error = ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("The stream to {target} closed before answering."),
                )
                .with_machine(target);
                let text = stderr.text();
                if !text.is_empty() {
                    error = error.with_hint(format!("Remote stderr: {text}"));
                }
                let _ = reply_error(output, &error);
                record_for_target(
                    host,
                    target,
                    Some(req.principal),
                    door,
                    device,
                    "stream.get",
                    req.recorded,
                    req.started,
                    &Err(error.clone()),
                );
                break Err(error);
            }
            Err(error) => {
                let error = machine_or(error, host.name());
                let _ = reply_error(output, &error);
                record_for_target(
                    host,
                    target,
                    Some(req.principal),
                    door,
                    device,
                    "stream.get",
                    req.recorded,
                    req.started,
                    &Err(error.clone()),
                );
                break Err(error);
            }
        };

        let ready: GetReady = match serde_json::from_value(Value::Object(ready_fields)) {
            Ok(ready) => ready,
            Err(_) => {
                let error = ErrorBody::new(
                    ErrorCode::Failed,
                    format!("{target} answered relayed get with an unexpected reply."),
                )
                .with_machine(target);
                let _ = reply_error(output, &error);
                record_for_target(
                    host,
                    target,
                    Some(req.principal),
                    door,
                    device,
                    "stream.get",
                    req.recorded,
                    req.started,
                    &Err(error.clone()),
                );
                break Err(error);
            }
        };

        if let Err(err) = output.write_all(&raw_ready).and_then(|()| output.flush()) {
            let error = machine_or(gone(&err), host.name());
            record_for_target(
                host,
                target,
                Some(req.principal),
                door,
                device,
                "stream.get",
                req.recorded,
                req.started,
                &Err(error.clone()),
            );
            break Err(error);
        }

        if let Err(error) = pump_exact_bytes(
            &mut stdout,
            ready.length,
            host,
            options,
            auth_check,
            target,
            output,
        )
        .await
        {
            let error = auth_check.denied_error().unwrap_or(error);
            record_for_target(
                host,
                target,
                Some(req.principal),
                door,
                device,
                "stream.get",
                req.recorded,
                req.started,
                &Err(error.clone()),
            );
            break Err(error);
        }

        let target_keep_open = ready.keep_open == Some(true);
        if target_keep_open {
            let mut trailer = Vec::with_capacity(32);
            let trailer_wait = wait_downstream(
                read_bounded_async_line(&mut stdout, &mut trailer, MAX_DONE_LINE, || {}),
                options.downstream_read_timeout,
                options.shutdown.as_ref(),
                options.client_gone.as_ref(),
                Some(auth_check.revoke_token()),
                None,
                None,
            )
            .await;
            let trailer_err = match trailer_wait {
                DownstreamWait::Ready(Ok(n))
                    if n > 0
                        && serde_json::from_slice::<Value>(&trailer)
                            .ok()
                            .and_then(|v| v.as_object().cloned())
                            .is_some_and(|m| {
                                m.len() == 1 && m.get("done") == Some(&Value::Bool(true))
                            }) =>
                {
                    None
                }
                DownstreamWait::Shutdown => Some(relay_shutdown_error(host.name())),
                DownstreamWait::Revoked => Some(auth_check.denied_or_generic()),
                DownstreamWait::ClientGone => Some(client_gone_error(host.name())),
                DownstreamWait::TimedOut => Some(downstream_timeout_error(
                    target,
                    options.downstream_read_timeout,
                )),
                DownstreamWait::Ready(_) => Some(
                    ErrorBody::new(
                        ErrorCode::Failed,
                        format!(
                            "The relayed keep_open stream from {target} ended without its frame terminator."
                        ),
                    )
                    .with_machine(target),
                ),
            };
            if let Some(error) = trailer_err {
                record_for_target(
                    host,
                    target,
                    Some(req.principal),
                    door,
                    device,
                    "stream.get",
                    req.recorded,
                    req.started,
                    &Err(error.clone()),
                );
                break Err(error);
            }
            if let Err(err) = output.write_all(&trailer).and_then(|()| output.flush()) {
                let error = machine_or(gone(&err), host.name());
                record_for_target(
                    host,
                    target,
                    Some(req.principal),
                    door,
                    device,
                    "stream.get",
                    req.recorded,
                    req.started,
                    &Err(error.clone()),
                );
                break Err(error);
            }
        }

        let matches_existing = bucket
            .as_ref()
            .is_some_and(|b| b.principal == req.principal && b.path == req.path);
        if matches_existing {
            if let Some(b) = bucket.as_mut() {
                b.requests = b.requests.saturating_add(1);
                b.bytes = b.bytes.saturating_add(ready.length);
                if b.started.elapsed() >= options.audit_coalesce_window
                    && let Some(finished) = bucket.take()
                {
                    finished.flush(host, door, device);
                }
            }
        } else {
            if let Some(prev) = bucket.take() {
                prev.flush(host, door, device);
            }
            bucket = Some(GetAuditBucket {
                target: target.to_owned(),
                principal: req.principal,
                path: req.path,
                requests: 1,
                bytes: ready.length,
                started: req.started,
            });
        }

        if !target_keep_open {
            break Ok(());
        }
    };

    if let Some(pending) = bucket.take() {
        pending.flush(host, door, device);
    }
    let _ = output.flush();
    drop(stdin);
    drop(stdout);
    let close_grace = if res.is_ok() {
        DOWNSTREAM_CLOSE_GRACE
    } else {
        DOWNSTREAM_ABORT_GRACE
    };
    guard.close(close_grace).await;
    res
}

/// Relays a `put` or `unpack` when `input: Read + Send + 'static`: reads client bytes on a
/// dedicated OS thread into a bounded channel so target death or relay-side revocation mid-upload
/// closes both sides immediately without blocking on stdin.
///
/// `declared` is the size of a `put` or a `patch`, and the ranges of it that are sent for the latter.
#[allow(clippy::too_many_arguments)]
async fn relay_write_spawned<R: Read + Send + 'static, W: Write>(
    host: &Host,
    config: &ConfigStore,
    fleet: &Fleet,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    target: &str,
    principal: String,
    audit_tool: &str,
    declared: Option<(u64, Option<&[ByteRange]>)>,
    inner_map: Map<String, Value>,
    next_hops: u32,
    recorded: Value,
    started: Instant,
    mut input: BufReader<R>,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let opened = match open_and_greet_downstream(
        fleet,
        config,
        host,
        target,
        options,
        auth_check,
        DOWNSTREAM_WRITE_REVOKE_FALLBACK,
        false,
    )
    .await
    {
        Ok(opened) => opened,
        Err(error) => {
            let error = machine_or(error, host.name());
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    let OpenedDownstream {
        mut stdin,
        mut stdout,
        guard,
        stderr,
        next_hop,
        chained,
    } = opened;

    let header_bytes = build_downstream_header(inner_map, &principal, target, chained, next_hops);
    let sent = send_downstream_header(
        &mut stdin,
        &header_bytes,
        host,
        target,
        &next_hop,
        options,
        auth_check,
        output,
    )
    .await;
    if let Err(error) = sent {
        drop(stdin);
        drop(stdout);
        guard.close(DOWNSTREAM_ABORT_GRACE).await;
        let _ = reply_error(output, &error);
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            audit_tool,
            recorded,
            started,
            &Err(error.clone()),
        );
        return Err(error);
    }

    let first_reply = read_downstream_reply_forwarding_busy(
        &mut stdout,
        host,
        target,
        options,
        MAX_REPLY_LINE,
        auth_check,
        None,
        None,
        None,
        output,
    )
    .await;
    if let Some(denied) = auth_check.denied_error() {
        drop(stdin);
        drop(stdout);
        guard.close(DOWNSTREAM_ABORT_GRACE).await;
        let _ = reply_error(output, &denied);
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            audit_tool,
            recorded,
            started,
            &Err(denied.clone()),
        );
        return Err(denied);
    }
    let (ready_raw, ready_fields) = match first_reply {
        Ok(ReplyLine::Json(raw, fields)) => (raw, fields),
        Ok(ReplyLine::RemoteError(error)) => {
            drop(stdin);
            drop(stdout);
            guard.close(DOWNSTREAM_CLOSE_GRACE).await;
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
        Ok(ReplyLine::Eof) => {
            drop(stdin);
            drop(stdout);
            guard.close(DOWNSTREAM_CLOSE_GRACE).await;
            let mut error = ErrorBody::new(
                ErrorCode::Unreachable,
                format!("The stream to {target} closed before answering."),
            )
            .with_machine(target);
            let text = stderr.text();
            if !text.is_empty() {
                error = error.with_hint(format!("Remote stderr: {text}"));
            }
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
        Err(error) => {
            drop(stdin);
            drop(stdout);
            guard.close(DOWNSTREAM_CLOSE_GRACE).await;
            let error = machine_or(error, host.name());
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    let body_limit = match declared {
        Some((size, ranges)) => {
            let ready = match serde_json::from_value::<PutReady>(Value::Object(ready_fields)) {
                Ok(ready)
                    if ready.offset <= size
                        && ranges.is_none_or(|ranges| check_ranges(ranges, size).is_ok()) =>
                {
                    ready
                }
                _ => {
                    drop(stdin);
                    drop(stdout);
                    guard.close(DOWNSTREAM_CLOSE_GRACE).await;
                    let error = ErrorBody::new(
                        ErrorCode::Failed,
                        format!("{target} answered relayed put with an invalid resume offset."),
                    )
                    .with_machine(target);
                    let _ = reply_error(output, &error);
                    record_for_target(
                        host,
                        target,
                        Some(principal),
                        door,
                        device,
                        audit_tool,
                        recorded,
                        started,
                        &Err(error.clone()),
                    );
                    return Err(error);
                }
            };
            Some(match ranges {
                Some(ranges) => ranges_len(&ranges_from(ranges, ready.offset)),
                None => size - ready.offset,
            })
        }
        None => None,
    };

    if let Err(err) = output.write_all(&ready_raw).and_then(|()| output.flush()) {
        drop(stdin);
        drop(stdout);
        guard.close(DOWNSTREAM_CLOSE_GRACE).await;
        let error = machine_or(gone(&err), host.name());
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            audit_tool,
            recorded,
            started,
            &Err(error.clone()),
        );
        return Err(error);
    }

    let (chunk_tx, mut chunk_rx) = async_mpsc::channel::<Vec<u8>>(QUEUED_CHUNKS);
    let stop_writing = CancellationToken::new();
    let writer_stop = stop_writing.clone();
    let writer_shutdown = options.shutdown.clone();
    let writer_client_gone = options.client_gone.clone();
    let writer_auth = auth_check.clone();
    let writer_revoke = auth_check.revoke_token().clone();
    let write_timeout = options.downstream_read_timeout;
    let most_busy = options.most_busy;
    let write_progress = Arc::new(Progress::default());
    let writer_progress = Arc::clone(&write_progress);
    // Between two ranges the target may copy any amount of its old file, and takes nothing then.
    // As long as it says it is busy, that is no stall, as for a transfer without a relay.
    let waits_while_busy = matches!(declared, Some((_, Some(_))));
    let heartbeat = Arc::new(Notify::new());
    let writer_heartbeat = Arc::clone(&heartbeat);
    let write_timed_out = CancellationToken::new();
    let writer_timed_out = write_timed_out.clone();
    let reader_revoke = auth_check.revoke_token().clone();

    // Dedicated OS thread feeds bounded chunks from client stdin so returning early when the
    // target dies or access is revoked mid-put never blocks on an unread client stdin.
    std::thread::spawn(move || {
        let mut left = body_limit.unwrap_or(u64::MAX);
        let mut buf = vec![0u8; OUTPUT_BUFFER];
        while left > 0 && !reader_revoke.is_cancelled() {
            let want = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
            match input.read(&mut buf[..want]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if reader_revoke.is_cancelled()
                        || chunk_tx.blocking_send(buf[..n].to_vec()).is_err()
                    {
                        break;
                    }
                    left -= n as u64;
                }
            }
        }
    });

    let mut writer_task = tokio::spawn(async move {
        let mut since_check = 0u64;
        loop {
            if writer_auth
                .maybe_recheck_async(&mut since_check, Some(&writer_stop))
                .await
                .is_err()
            {
                break;
            }
            let next = tokio::select! {
                biased;
                () = writer_stop.cancelled() => None,
                () = async {
                    match writer_shutdown.as_ref() {
                        Some(tok) => tok.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => None,
                () = writer_revoke.cancelled() => None,
                () = async {
                    match writer_client_gone.as_ref() {
                        Some(tok) => tok.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => None,
                chunk = chunk_rx.recv() => chunk,
            };
            match next {
                Some(bytes) => {
                    if writer_auth
                        .maybe_recheck_async(&mut since_check, Some(&writer_stop))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    let chunk_len = bytes.len() as u64;
                    let written = tokio::time::timeout(
                        most_busy,
                        wait_downstream(
                            stdin.write_all(&bytes),
                            write_timeout,
                            writer_shutdown.as_ref(),
                            writer_client_gone.as_ref(),
                            Some(&writer_revoke),
                            waits_while_busy.then_some(writer_heartbeat.as_ref()),
                            Some(&writer_stop),
                        ),
                    )
                    .await
                    .unwrap_or(DownstreamWait::TimedOut);
                    match written {
                        DownstreamWait::Ready(Ok(())) => {
                            writer_progress.note();
                            since_check = since_check.saturating_add(chunk_len);
                            if writer_auth
                                .maybe_recheck_async(&mut since_check, Some(&writer_stop))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        DownstreamWait::TimedOut => {
                            if !writer_stop.is_cancelled() {
                                writer_timed_out.cancel();
                            }
                            break;
                        }
                        DownstreamWait::Ready(Err(_))
                        | DownstreamWait::Shutdown
                        | DownstreamWait::Revoked
                        | DownstreamWait::ClientGone => {
                            break;
                        }
                    }
                }
                None => {
                    if !writer_revoke.is_cancelled() && !writer_stop.is_cancelled() {
                        let _ = tokio::time::timeout(DOWNSTREAM_ABORT_GRACE, stdin.flush()).await;
                    }
                    break;
                }
            }
        }
        // Dropping `stdin` delivers EOF to the target so it either finishes verifying or leaves
        // its partial file intact (identical to a direct cancelled/revoked put or unpack).
        drop(stdin);
    });

    let final_reply = read_downstream_reply_forwarding_busy(
        &mut stdout,
        host,
        target,
        options,
        MAX_REPLY_LINE,
        auth_check,
        Some(write_progress.as_ref()),
        Some(&write_timed_out),
        Some(heartbeat.as_ref()),
        output,
    )
    .await;

    stop_writing.cancel();
    if tokio::time::timeout(DOWNSTREAM_ABORT_GRACE, &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
        let _ = writer_task.await;
    }

    drop(stdout);
    let revoked_denied = auth_check.denied_error();
    let normal_ok = revoked_denied.is_none() && matches!(final_reply, Ok(ReplyLine::Json(_, _)));
    let close_grace = if normal_ok || revoked_denied.is_some() {
        DOWNSTREAM_CLOSE_GRACE
    } else {
        DOWNSTREAM_ABORT_GRACE
    };
    guard.close(close_grace).await;

    let outcome = if let Some(denied) = revoked_denied {
        let _ = reply_error(output, &denied);
        Err(denied)
    } else {
        match final_reply {
            Ok(ReplyLine::Json(raw, _fields)) => output
                .write_all(&raw)
                .and_then(|()| output.flush())
                .map_err(|err| machine_or(gone(&err), host.name())),
            Ok(ReplyLine::RemoteError(error)) => {
                let _ = reply_error(output, &error);
                Err(error)
            }
            Ok(ReplyLine::Eof) => {
                let mut error = ErrorBody::new(
                    ErrorCode::Failed,
                    format!("The upload stream to {target} ended before finishing."),
                )
                .with_machine(target);
                let text = stderr.text();
                if !text.is_empty() {
                    error = error.with_hint(format!("Remote stderr: {text}"));
                }
                let _ = reply_error(output, &error);
                Err(error)
            }
            Err(error) => {
                let error = machine_or(error, host.name());
                let _ = reply_error(output, &error);
                Err(error)
            }
        }
    };

    record_for_target(
        host,
        target,
        Some(principal),
        door,
        device,
        audit_tool,
        recorded,
        started,
        &outcome,
    );
    outcome
}

/// Relays `op: "tunnel"` to `target` (over direct ssh, `command`, dual-boot `systems`, or chained
/// `via` up to `MAX_HOPS`): waits for the downstream `{"tunnel":true}\n` ready line, forwards it,
/// and then copies raw bytes in both directions without parsing anything and with no idle timeout,
/// cutting both ends promptly on EOF, client disconnect, shutdown, or live revocation.
#[allow(clippy::too_many_arguments)]
async fn relay_tunnel_spawned<R: Read + Send + 'static, W: Write>(
    host: &Host,
    config: &ConfigStore,
    fleet: &Fleet,
    door: Door,
    device: Option<&str>,
    options: &StreamServeOptions,
    auth_check: &RelayAuthCheck,
    target: &str,
    principal: String,
    inner_map: Map<String, Value>,
    next_hops: u32,
    recorded: Value,
    started: Instant,
    mut input: BufReader<R>,
    output: &mut BufWriter<W>,
) -> Result<(), ErrorBody> {
    let audit_tool = "stream.tunnel";
    // On the first-hop relay (live paired device session), cap concurrent open tunnels per pairing
    // using the existing `state/device-sessions/` registry before opening downstream SSH.
    let _tunnel_slot = if let Some(pid) = options.pairing_id.as_deref() {
        let slot_device = device.unwrap_or(pid);
        match legion_tools::device::sessions::acquire_tunnel_slot(
            host.paths(),
            slot_device,
            pid,
            &principal,
            legion_tools::device::sessions::MAX_CONCURRENT_TUNNELS_PER_PAIRING,
        ) {
            Ok(slot) => Some(slot),
            Err(error) => {
                let error = machine_or(error, host.name());
                let _ = reply_error(output, &error);
                record_for_target(
                    host,
                    target,
                    Some(principal),
                    door,
                    device,
                    audit_tool,
                    recorded,
                    started,
                    &Err(error.clone()),
                );
                return Err(error);
            }
        }
    } else {
        None
    };
    let opened = match open_and_greet_downstream(
        fleet,
        config,
        host,
        target,
        options,
        auth_check,
        Duration::from_millis(80),
        true,
    )
    .await
    {
        Ok(opened) => opened,
        Err(error) => {
            let error = machine_or(error, host.name());
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    let OpenedDownstream {
        mut stdin,
        mut stdout,
        guard,
        stderr,
        next_hop,
        chained,
    } = opened;

    #[cfg(not(debug_assertions))]
    let setup = options;
    #[cfg(debug_assertions)]
    let setup = match host.relay_startup_timeout {
        Some(timeout) if timeout != options.downstream_read_timeout => &StreamServeOptions {
            downstream_read_timeout: timeout,
            ..options.clone()
        },
        _ => options,
    };
    let header_bytes = build_downstream_header(inner_map, &principal, target, chained, next_hops);
    let header_err = match wait_downstream(
        async {
            stdin.write_all(&header_bytes).await?;
            stdin.flush().await
        },
        setup.downstream_read_timeout,
        options.shutdown.as_ref(),
        options.client_gone.as_ref(),
        Some(auth_check.revoke_token()),
        None,
        None,
    )
    .await
    {
        DownstreamWait::Ready(Ok(())) => None,
        DownstreamWait::Ready(Err(err)) => Some(
            ErrorBody::new(
                ErrorCode::Unreachable,
                format!("Could not send stream tunnel request to {next_hop}: {err}."),
            )
            .with_machine(&next_hop),
        ),
        DownstreamWait::Shutdown => Some(relay_shutdown_error(host.name())),
        DownstreamWait::Revoked => Some(auth_check.denied_or_generic()),
        DownstreamWait::ClientGone => Some(client_gone_error(host.name())),
        DownstreamWait::TimedOut => Some(downstream_timeout_error(
            target,
            setup.downstream_read_timeout,
        )),
    };
    if let Some(error) = header_err {
        drop(stdin);
        drop(stdout);
        guard.close(DOWNSTREAM_ABORT_GRACE).await;
        let _ = reply_error(output, &error);
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            audit_tool,
            recorded,
            started,
            &Err(error.clone()),
        );
        return Err(error);
    }

    let first_reply = read_downstream_reply_forwarding_busy(
        &mut stdout,
        host,
        target,
        setup,
        MAX_REPLY_LINE,
        auth_check,
        None,
        None,
        None,
        output,
    )
    .await;
    if let Some(denied) = auth_check.denied_error() {
        drop(stdin);
        drop(stdout);
        guard.close(DOWNSTREAM_ABORT_GRACE).await;
        let _ = reply_error(output, &denied);
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            audit_tool,
            recorded,
            started,
            &Err(denied.clone()),
        );
        return Err(denied);
    }

    let (ready_raw, ready_fields) = match first_reply {
        Ok(ReplyLine::Json(raw, fields)) => (raw, fields),
        Ok(ReplyLine::RemoteError(error)) => {
            drop(stdin);
            drop(stdout);
            guard.close(DOWNSTREAM_CLOSE_GRACE).await;
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
        Ok(ReplyLine::Eof) => {
            drop(stdin);
            drop(stdout);
            guard.close(DOWNSTREAM_ABORT_GRACE).await;
            let mut error = ErrorBody::new(
                ErrorCode::Unreachable,
                format!("The tunnel stream to {target} closed before answering."),
            )
            .with_machine(target);
            let text = stderr.text();
            if !text.is_empty() {
                error = error.with_hint(format!("Remote stderr: {text}"));
            }
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
        Err(error) => {
            drop(stdin);
            drop(stdout);
            guard.close(DOWNSTREAM_ABORT_GRACE).await;
            let error = machine_or(error, host.name());
            let _ = reply_error(output, &error);
            record_for_target(
                host,
                target,
                Some(principal),
                door,
                device,
                audit_tool,
                recorded,
                started,
                &Err(error.clone()),
            );
            return Err(error);
        }
    };

    if ready_fields.get("tunnel") != Some(&Value::Bool(true)) {
        drop(stdin);
        drop(stdout);
        guard.close(DOWNSTREAM_ABORT_GRACE).await;
        let error = ErrorBody::new(
            ErrorCode::Failed,
            format!("{target} answered relayed tunnel with an unexpected reply."),
        )
        .with_machine(target);
        let _ = reply_error(output, &error);
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            audit_tool,
            recorded,
            started,
            &Err(error.clone()),
        );
        return Err(error);
    }

    if let Err(err) = output.write_all(&ready_raw).and_then(|()| output.flush()) {
        drop(stdin);
        drop(stdout);
        guard.close(DOWNSTREAM_ABORT_GRACE).await;
        let error = machine_or(gone(&err), host.name());
        record_for_target(
            host,
            target,
            Some(principal),
            door,
            device,
            audit_tool,
            recorded,
            started,
            &Err(error.clone()),
        );
        return Err(error);
    }

    let (chunk_tx, mut chunk_rx) = async_mpsc::channel::<Vec<u8>>(QUEUED_CHUNKS);
    let stop_writing = CancellationToken::new();
    let reader_stop = stop_writing.clone();
    let reader_revoke = auth_check.revoke_token().clone();

    std::thread::spawn(move || {
        let mut buf = vec![0u8; OUTPUT_BUFFER];
        while !reader_stop.is_cancelled() && !reader_revoke.is_cancelled() {
            match input.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if reader_stop.is_cancelled()
                        || reader_revoke.is_cancelled()
                        || chunk_tx.blocking_send(buf[..n].to_vec()).is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let writer_stop = stop_writing.clone();
    let writer_shutdown = options.shutdown.clone();
    let writer_client_gone = options.client_gone.clone();
    let writer_auth = auth_check.clone();
    let writer_revoke = auth_check.revoke_token().clone();
    let mut writer_task = tokio::spawn(async move {
        let mut since_check = 0u64;
        loop {
            if writer_auth
                .maybe_recheck_async(&mut since_check, Some(&writer_stop))
                .await
                .is_err()
            {
                break;
            }
            let next = tokio::select! {
                biased;
                () = writer_stop.cancelled() => None,
                () = async {
                    match writer_shutdown.as_ref() {
                        Some(tok) => tok.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => None,
                () = writer_revoke.cancelled() => None,
                () = async {
                    match writer_client_gone.as_ref() {
                        Some(tok) => tok.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => None,
                chunk = chunk_rx.recv() => chunk,
            };
            match next {
                Some(bytes) => {
                    let chunk_len = bytes.len() as u64;
                    let write_ok = tokio::select! {
                        biased;
                        () = writer_stop.cancelled() => false,
                        () = async {
                            match writer_shutdown.as_ref() {
                                Some(tok) => tok.cancelled().await,
                                None => std::future::pending().await,
                            }
                        } => false,
                        () = writer_revoke.cancelled() => false,
                        () = async {
                            match writer_client_gone.as_ref() {
                                Some(tok) => tok.cancelled().await,
                                None => std::future::pending().await,
                            }
                        } => false,
                        res = async {
                            stdin.write_all(&bytes).await?;
                            stdin.flush().await
                        } => res.is_ok(),
                    };
                    if !write_ok {
                        break;
                    }
                    since_check = since_check.saturating_add(chunk_len);
                }
                None => {
                    if !writer_revoke.is_cancelled() && !writer_stop.is_cancelled() {
                        let _ = tokio::time::timeout(DOWNSTREAM_ABORT_GRACE, stdin.flush()).await;
                    }
                    break;
                }
            }
        }
        drop(stdin);
    });

    // Pump downstream -> upstream with NO idle timeout: a live SSH session over the tunnel may sit
    // idle for minutes while SSH keepalives and the revocation watchdog monitor liveness.
    let mut buf = vec![0u8; OUTPUT_BUFFER];
    let mut since_check = 0u64;
    let outcome: Result<(), ErrorBody> = loop {
        if let Err(err) = auth_check.maybe_recheck_async(&mut since_check, None).await {
            break Err(err);
        }
        enum ReadEvent {
            Data(io::Result<usize>),
            Shutdown,
            ClientGone,
            Revoked,
        }
        let event = tokio::select! {
            biased;
            () = async {
                match options.shutdown.as_ref() {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending().await,
                }
            } => ReadEvent::Shutdown,
            () = auth_check.revoke_token().cancelled() => ReadEvent::Revoked,
            () = async {
                match options.client_gone.as_ref() {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending().await,
                }
            } => ReadEvent::ClientGone,
            res = stdout.read(&mut buf) => ReadEvent::Data(res),
        };
        match event {
            ReadEvent::Shutdown => break Err(relay_shutdown_error(host.name())),
            ReadEvent::Revoked => break Err(auth_check.denied_or_generic()),
            ReadEvent::ClientGone => break Err(client_gone_error(host.name())),
            ReadEvent::Data(Ok(0)) => break Ok(()),
            ReadEvent::Data(Ok(n)) => {
                if let Err(err) = output.write_all(&buf[..n]).and_then(|()| output.flush()) {
                    break Err(machine_or(gone(&err), host.name()));
                }
                since_check = since_check.saturating_add(n as u64);
            }
            ReadEvent::Data(Err(err)) => {
                break Err(ErrorBody::new(
                    ErrorCode::Failed,
                    format!("Reading relayed tunnel bytes from {target} failed: {err}."),
                )
                .with_machine(target));
            }
        }
    };

    stop_writing.cancel();
    if tokio::time::timeout(DOWNSTREAM_ABORT_GRACE, &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
        let _ = writer_task.await;
    }
    drop(stdout);
    let close_grace = if outcome.is_ok() {
        DOWNSTREAM_CLOSE_GRACE
    } else {
        DOWNSTREAM_ABORT_GRACE
    };
    guard.close(close_grace).await;

    let outcome = match (outcome, auth_check.denied_error()) {
        (Err(_), Some(denied)) => Err(denied),
        (other, _) => other,
    };

    record_for_target(
        host,
        target,
        Some(principal),
        door,
        device,
        audit_tool,
        recorded,
        started,
        &outcome,
    );
    outcome
}

/// Reads one line of at most `limit` bytes into `out` and gives its length, 0 at the end. Calls
/// `arriving` whenever some of it came and more is to come, which may go on for [`MOST_LINE`].
async fn read_bounded_async_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    out: &mut Vec<u8>,
    limit: usize,
    mut arriving: impl FnMut(),
) -> io::Result<usize> {
    let mut total = 0usize;
    let mut began = None;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "downstream stream reply line exceeded maximum length",
                ));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let n = available.len();
        if total + n > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "downstream stream reply line exceeded maximum length",
            ));
        }
        out.extend_from_slice(available);
        reader.consume(n);
        total += n;
        let began = *began.get_or_insert_with(tokio::time::Instant::now);
        if began.elapsed() > MOST_LINE {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "one line of the downstream stream took too long to arrive",
            ));
        }
        arriving();
    }
}

/// The error of [`read_bounded_async_line`] when it read `what` from `target`.
fn unread_line_error(what: &str, target: &str, err: &io::Error) -> ErrorBody {
    let code = match err.kind() {
        io::ErrorKind::TimedOut => ErrorCode::Timeout,
        _ => ErrorCode::Failed,
    };
    ErrorBody::new(code, format!("Reading {what} from {target} failed: {err}."))
        .with_machine(target)
}

/// Unwraps a subsequent header on a local `on == host.name` `keep_open` relayed stream.
pub(crate) fn unwrap_local_relay_next(host: &Host, next: NextHeader) -> NextHeader {
    match next {
        NextHeader::Header((hdr, rec)) => match hdr.op {
            Op::Relay { on, request, .. } => {
                if on != host.name() {
                    return NextHeader::Error(
                        ErrorBody::new(
                            ErrorCode::InvalidArgs,
                            format!(
                                "A persistent relayed stream to {} cannot switch to {on}.",
                                host.name()
                            ),
                        )
                        .with_machine(host.name()),
                    );
                }
                match parse_relay_inner(host, request) {
                    Ok((inner_op, _)) => NextHeader::Header((
                        Header {
                            as_principal: hdr.as_principal,
                            op: inner_op,
                        },
                        rec,
                    )),
                    Err(err) => NextHeader::Error(err),
                }
            }
            _ => NextHeader::Error(
                ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    "A persistent relayed keep_open stream accepts only relay get operations.",
                )
                .with_machine(host.name()),
            ),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_line_may_arrive_slowly_but_not_for_ever() {
        for (pieces, whole) in [(200, true), (4000, false)] {
            let (reader, mut writer) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                for _ in 0..pieces {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let _ = writer.write_all(b"some of it ").await;
                }
                let _ = writer.write_all(b"\n").await;
            });
            let mut reader = AsyncBufReader::new(reader);
            let (mut read, mut told) = (Vec::new(), 0);
            let started = tokio::time::Instant::now();
            let ended =
                read_bounded_async_line(&mut reader, &mut read, MAX_REPLY_LINE, || told += 1).await;
            if whole {
                assert_eq!(ended.unwrap(), 200 * 11 + 1);
                assert!(told >= 199, "{told}");
            } else {
                assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::TimedOut);
                assert!(started.elapsed() < MOST_LINE + Duration::from_secs(5));
            }
        }
    }

    /// What a relay checked is what the target reads: a field given twice goes on once, as it was
    /// checked, one that this node does not know goes on as it came, and nobody's `as` does.
    #[test]
    fn a_target_is_sent_what_the_relay_checked() {
        let host = Host::new(Paths::under(std::env::temp_dir().join("legion")), "relay");
        let sent = r#"{"protocol":1,"op":"relay","on":"studio","as":"phone","request":{"op":"delete"},
            "request":{"as":"owner","op":"delete","path":"b","new":{"as":[1]},"protocol":1,
                "op":"get","path":"a","as":"owner"}}"#;
        let sent = sent.replace('\n', " ") + "\n";
        let read = |line: &[u8]| read_next_header(&mut &line[..]).unwrap().unwrap().0;
        let header = read(sent.as_bytes());
        let Op::Relay { on, request, .. } = header.op else {
            panic!("{header:?}");
        };
        let (checked, fields) = validate_relay_header(&host, &on, request).unwrap();
        assert!(matches!(&checked, Op::Get { path, .. } if path == "a"));
        for chained in [false, true] {
            let passed = build_downstream_header(fields.clone(), "phone", "studio", chained, 1);
            let text = String::from_utf8(passed.clone()).unwrap();
            let count = |what: &str| text.matches(what).count();
            assert_eq!(count(r#""path""#), 1, "{text}");
            assert_eq!(count("delete") + count("owner"), 0, "{text}");
            assert_eq!(count(r#""new":{"as":[1]}"#), 1, "{text}");
            let target = read(&passed);
            assert_eq!(target.as_principal.as_deref(), Some("phone"));
            let op = match target.op {
                Op::Relay { request, hops, .. } if chained => {
                    assert_eq!(hops, 1);
                    parse_relay_inner(&host, request).unwrap().0
                }
                op => op,
            };
            assert_eq!(format!("{op:?}"), format!("{checked:?}"));
        }
    }

    /// Nothing revokes what this looks at.
    fn unchanging_auth_check(dir: &std::path::Path) -> (Host, RelayAuthCheck) {
        let paths = Paths::under(dir.join("legion"));
        let host = Host::new(paths.clone(), "relay");
        let check = RelayAuthCheck::new(
            &host,
            Arc::new(ConfigStore::new(paths.config_dir())),
            ActsAs::new(Some("owner"), None, "owner"),
            &StreamServeOptions::default(),
            RelayAuthTarget::Tool(("fs.read", Effect::Read), None),
        );
        (host, check)
    }

    /// The caller loses its right while it takes the second of many pieces, and takes more after.
    #[tokio::test]
    async fn a_long_reply_is_not_passed_on_to_the_end_once_the_right_is_gone() {
        struct Caller(Arc<Mutex<usize>>, CancellationToken);
        impl Write for Caller {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let mut taken = self.0.lock().unwrap();
                *taken += buf.len();
                if *taken > OUTPUT_BUFFER {
                    self.1.cancel();
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (host, auth_check) = unchanging_auth_check(dir.path());
        let taken = Arc::new(Mutex::new(0));
        let caller = Caller(Arc::clone(&taken), auth_check.revoke_token().clone());
        let reply = vec![b'0'; 20 * OUTPUT_BUFFER];
        let passed = pass_on_checked(&reply, &host, &auth_check, &mut BufWriter::new(caller)).await;
        assert_eq!(passed.unwrap_err().code, ErrorCode::Denied);
        assert_eq!(*taken.lock().unwrap(), 2 * OUTPUT_BUFFER);
    }

    /// Whoever waits hears nothing of a line before it is whole, and would take that for a stall.
    #[tokio::test(start_paused = true)]
    async fn a_relay_says_that_a_long_line_is_on_its_way() {
        let dir = tempfile::tempdir().unwrap();
        let (host, auth_check) = unchanging_auth_check(dir.path());
        let (reader, mut writer) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let line = format!("{{\"hashes\":\"{}\"}}\n", "0".repeat(300));
            for piece in line.as_bytes().chunks(1) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                writer.write_all(piece).await.unwrap();
            }
        });
        let mut output = BufWriter::new(Vec::new());
        let started = tokio::time::Instant::now();
        let reply = read_downstream_reply_forwarding_busy(
            &mut AsyncBufReader::new(reader),
            &host,
            "studio",
            &StreamServeOptions::default(),
            MAX_REPLY_LINE,
            &auth_check,
            None,
            None,
            None,
            &mut output,
        )
        .await;
        assert!(matches!(reply, Ok(ReplyLine::Json(..))));
        let took = started.elapsed().as_secs();
        assert!(took > 300, "{took}");
        let said = String::from_utf8(output.into_inner().unwrap()).unwrap();
        let times = said.matches("{\"busy\":true}\n").count() as u64;
        assert_eq!(times, took / HEARTBEAT.as_secs(), "{said}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_relay_sends_a_long_header_on_as_long_as_it_keeps_being_taken() {
        let dir = tempfile::tempdir().unwrap();
        let (host, auth_check) = unchanging_auth_check(dir.path());
        let options = StreamServeOptions::default();
        let header = vec![b' '; 614_110];
        for (piece, limit) in [(4096, None), (0, Some(options.downstream_read_timeout))] {
            let (mut stdin, mut target) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                let mut taken = vec![0; piece];
                while piece > 0 && target.read_exact(&mut taken).await.is_ok() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                tokio::time::sleep(MOST_LINE).await;
                drop(target);
            });
            let mut output = BufWriter::new(Vec::new());
            let started = tokio::time::Instant::now();
            let sent = send_downstream_header(
                &mut stdin,
                &header,
                &host,
                "studio",
                "studio",
                &options,
                &auth_check,
                &mut output,
            )
            .await;
            let took = started.elapsed();
            let said = String::from_utf8(output.into_inner().unwrap()).unwrap();
            if let Some(limit) = limit {
                assert_eq!(sent.unwrap_err().code, ErrorCode::Timeout);
                assert_eq!(took.as_secs(), limit.as_secs());
            } else {
                sent.unwrap();
                assert!(took > options.downstream_read_timeout, "{took:?}");
                let times = said.matches("{\"busy\":true}\n").count() as u64;
                assert_eq!(times, took.as_secs() / HEARTBEAT.as_secs(), "{said}");
            }
        }
    }

    #[test]
    fn a_tunnel_ends_with_what_helps_when_its_role_comes_to_allow_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("legion"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let host = Host::new(paths.clone(), "studio");
        let check = RelayAuthCheck::new(
            &host,
            Arc::new(ConfigStore::new(paths.config_dir())),
            ActsAs::new(None, Some("phone"), "phone"),
            &StreamServeOptions::default(),
            RelayAuthTarget::Tunnel,
        );
        let held = |role: &str| {
            let policy = format!("[principals.phone]\nrole = {role}\n");
            std::fs::write(paths.config_file("policy.toml"), policy).unwrap();
            check.verify_once()
        };
        held("\"some\"\n[roles.some]\nallow = [\"fs.read\"]").unwrap();
        for (role, why, helps) in [
            ("\"nobody\"", "nobody", "role other than nobody"),
            (
                "\"some\"\n[roles.some]\nallow = [\"*\"]\ndeny = [\"effect:future\"]",
                "effect:future",
                "update legion",
            ),
        ] {
            let err = held(role).unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "{role}");
            assert!(err.message.contains(why), "{err:?}");
            assert!(err.hint.as_deref().unwrap().contains(helps), "{err:?}");
        }
    }

    #[test]
    fn relay_auth_check_reuses_config_store_and_detects_live_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("legion"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let policy_path = paths.config_file("policy.toml");
        std::fs::write(
            &policy_path,
            "[roles.reader]\nallow = [\"fs.read\"]\n\n[principals.alice]\nrole = \"reader\"\n",
        )
        .unwrap();

        let host = Host::new(paths.clone(), "relay");
        let config = Arc::new(ConfigStore::new(paths.config_dir()));
        let check = RelayAuthCheck::new(
            &host,
            Arc::clone(&config),
            ActsAs::new(Some("alice"), None, "alice"),
            &StreamServeOptions::default(),
            RelayAuthTarget::Tool(("fs.read", Effect::Read), None),
        );

        // Warm cached config passes repeatedly.
        check.verify_once().expect("initial check must pass");
        check.verify_once().expect("cached recheck must pass");

        // Rewriting policy.toml (with a different size and mtime) must invalidate the cached
        // ConfigStore entry and immediately fail verify_once.
        std::fs::write(
            &policy_path,
            "[roles.reader]\nallow = []\n\n[principals.alice]\nrole = \"reader\"\n# revoked\n",
        )
        .unwrap();
        let err = check
            .verify_once()
            .expect_err("revoked role must be denied immediately");
        assert_eq!(err.code, ErrorCode::Denied);
    }

    /// Both may read, so only the right of the one to act as the other makes the difference.
    #[test]
    fn relay_auth_check_notices_that_the_caller_may_no_longer_act_as_another() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("legion"));
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let policy = |role: &str| {
            std::fs::write(
                paths.config_file("policy.toml"),
                format!(
                    "[roles.r]\nallow = [\"fs.read\"]\n\n\
                     [principals.alice]\nrole = \"{role}\"\n\n[principals.bob]\nrole = \"r\"\n"
                ),
            )
            .unwrap();
        };
        policy("owner");
        let check = RelayAuthCheck::new(
            &Host::new(paths.clone(), "relay"),
            Arc::new(ConfigStore::new(paths.config_dir())),
            ActsAs::new(Some("alice"), Some("bob"), "bob"),
            &StreamServeOptions::default(),
            RelayAuthTarget::Tool(("fs.read", Effect::Read), None),
        );
        check.verify_once().expect("alice may act as bob");
        policy("r");
        let err = check.verify_once().expect_err("she no longer may");
        assert_eq!(err.code, ErrorCode::Denied);
        assert!(err.message.contains("no longer act as bob"), "{err:?}");
    }
}

//! Session pool and [`legion_core::Router`] implementation for reaching other Legion nodes.
//!
//! [`Fleet`] keeps one multiplexed [`Session`] per remote machine, ensures concurrent first calls
//! open only one session, bounds concurrent new connections during fan-outs, remembers the last
//! responding system and SSH OS shape in the state cache, enforces the multi-hop limit, tags
//! routed events with their source machine, and closes every session cleanly on shutdown or drop.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use legion_core::config::ConfigStore;
use legion_core::policy::Policy;
use legion_core::{
    BoxFuture, Call, CancellationToken, ContentError, ContentRequest, Ctx, EventSink,
    MachineEffects, Node, OpenedContent, Paths, RouteOutcome, Router, VERSION, open_local_content,
};
pub use legion_proto::MAX_HOPS;
use legion_proto::{CallParams, Effect, ErrorBody, ErrorCode, Target};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;

use crate::config::{FleetFile, MachineEntry, RemoteOs, ResolvedSystem, Transport};
use crate::connector::{Pipe, Subcommand, ssh_args_for};
use crate::reuse::{self, First, Shared};
use crate::session::{self, CallError, OpenError, Session};
use crate::state::{ReportedNode, StateStore};
use serde::{Deserialize, Serialize};

/// Maximum number of new remote connections opened concurrently during a fan-out or ping.
const MAX_CONCURRENT_CONNECTS: usize = 8;

/// Maximum concurrent active content `legion stream` pipes per target machine (separate from
/// transfers and RPC).
const MAX_CONTENT_PIPES_PER_TARGET: usize = 8;

/// Maximum idle `keep_open` `legion stream` pipes kept warm per target machine for content reads.
const MAX_IDLE_CONTENT_PIPES: usize = 4;

/// How long an idle `keep_open` `legion stream` pipe stays warm before the background reaper
/// closes it.
const IDLE_CONTENT_PIPE_TTL: Duration = Duration::from_secs(60);

/// How often the background reaper checks for expired idle content pipes.
const IDLE_CONTENT_REAP_INTERVAL: Duration = Duration::from_secs(10);

/// Maximum time a content read waits for a pipe from the per-target pool before returning `503`.
const CONTENT_PIPE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(3);

/// Initial bounded window requested on an unbounded remote content read for fast time to first byte.
const INITIAL_REMOTE_CONTENT_WINDOW: u64 = 256 * 1024;

/// Maximum bounded window requested per remote content read before returning the pipe to the pool.
const MAX_REMOTE_CONTENT_WINDOW: u64 = 4 * 1024 * 1024;

/// Tuning options for [`Fleet`], primarily for tests that shorten idle TTLs or acquire timeouts.
#[derive(Clone, Copy, Debug)]
pub struct FleetOptions {
    /// Maximum concurrent active content pipes per target machine.
    pub max_content_pipes_per_target: usize,
    /// Maximum idle warm `keep_open` content pipes retained per target machine.
    pub max_idle_content_pipes: usize,
    /// How long an idle warm content pipe stays open before the background reaper closes it.
    pub idle_content_pipe_ttl: Duration,
    /// How often the background reaper checks for expired idle content pipes.
    pub idle_reap_interval: Duration,
    /// Maximum wait to acquire a content pipe before returning [`ContentError::Busy`].
    pub content_pipe_acquire_timeout: Duration,
}

impl Default for FleetOptions {
    fn default() -> Self {
        Self {
            max_content_pipes_per_target: MAX_CONTENT_PIPES_PER_TARGET,
            max_idle_content_pipes: MAX_IDLE_CONTENT_PIPES,
            idle_content_pipe_ttl: IDLE_CONTENT_PIPE_TTL,
            idle_reap_interval: IDLE_CONTENT_REAP_INTERVAL,
            content_pipe_acquire_timeout: CONTENT_PIPE_ACQUIRE_TIMEOUT,
        }
    }
}

/// Default connect timeout for a single-system machine.
const SINGLE_SYSTEM_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a stream may take to greet when a connection that was there and a new one are tried
/// beside each other: as long as a transfer waits for a first reply, since a machine can be slow to
/// start `legion` however quickly it connects.
const STREAM_GREETING_TIMEOUT: Duration = Duration::from_secs(60);

/// Shorter per-system connect timeout when probing a multi-system machine.
const MULTI_SYSTEM_TIMEOUT: Duration = Duration::from_secs(4);

/// How long another machine gets to answer, which is `limit`.
///
/// Reaching a machine starts at least one process there, and a loaded test machine can need longer
/// for that than anyone would wait for an answer. So a test can give a debug build more time, in
/// seconds, in the environment variable `name`. A program that ships never looks.
pub(crate) fn time_to_answer(name: &str, limit: Duration) -> Duration {
    if cfg!(debug_assertions)
        && let Ok(raw) = std::env::var(name)
        && let Ok(seconds) = raw.trim().parse()
    {
        return Duration::from_secs(seconds);
    }
    limit
}

/// Head start given to the last-responding system of a multi-system machine before probing its
/// sibling systems in parallel.
///
/// 1.5 s covers healthy connection handshakes (SSH + remote `legion rpc` startup + `hello` over
/// Tailscale/WAN, Windows OpenSSH, or busy hosts) so reconnections do not spawn redundant probes
/// against offline siblings, while still leaving 2.5 s of [`MULTI_SYSTEM_TIMEOUT`] for sibling
/// fallback when a remembered system silently blackholes. Fast failures on the remembered system
/// fall through immediately without waiting out the head start.
const REMEMBERED_SYSTEM_HEAD_START: Duration = Duration::from_millis(1500);

/// Reported on a machine entry when the peer answered under a different node name than its fleet
/// name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameMismatch {
    /// Node name reported by the answering machine.
    pub reported: String,
    /// Whether that name was set explicitly in `node.toml` (`Some(true)`), derived from the host
    /// name (`Some(false)`), or unreported by an older node (`None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
}

/// Outcome of probing one machine with [`Fleet::ping`].
#[derive(Clone, Debug)]
pub struct PingOutcome {
    /// Fleet machine name that was probed.
    pub machine: String,
    /// Whether the machine answered `hello`.
    pub reachable: bool,
    /// Node name reported by `hello`, when reachable.
    pub node: Option<String>,
    /// Whether the reported `node` name is explicit in `node.toml` (`Some(true)`), host-derived
    /// (`Some(false)`), or unreported by an older node (`None`).
    pub node_explicit: Option<bool>,
    /// Present when the machine answered under a different node name than `machine`.
    pub name_mismatch: Option<NameMismatch>,
    /// System name that answered, when the machine defines named `[[systems]]`.
    pub system: Option<String>,
    /// Legion version reported by `hello`, when reachable.
    pub version: Option<String>,
    /// Remote operating system, when reachable.
    pub os: Option<String>,
    /// Remote CPU architecture, when reachable.
    pub arch: Option<String>,
    /// Round-trip latency in milliseconds, when reachable.
    pub latency_ms: Option<u64>,
    /// Why the machine could not be reached, when `reachable` is `false`.
    pub error: Option<ErrorBody>,
}

/// Pooled handle to the fleet's remote sessions, implementing [`legion_core::Router`].
///
/// Cloning is cheap and shares the same session pool. Doors call [`Router::shutdown`] (which calls
/// [`Fleet::close`]) before exiting; dropping the last clone also closes sessions synchronously.
#[derive(Clone)]
pub struct Fleet {
    inner: Arc<PoolInner>,
}

impl std::fmt::Debug for Fleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fleet").finish_non_exhaustive()
    }
}

/// An opened downstream `legion stream` pipe for relaying a stream operation to `target`.
pub(crate) struct RelayPipe {
    pub pipe: Pipe,
    /// Immediate next hop machine name (equals `target` when direct, or the `via` relay name).
    pub next_hop: String,
    /// True when `next_hop` is an intermediate `via` relay rather than the final target.
    pub chained: bool,
}

struct PoolInner {
    slots: Mutex<HashMap<String, Arc<MachineSlot>>>,
    connect_permits: Arc<Semaphore>,
    state: StateStore,
    state_dir: PathBuf,
    /// This node's own settings, for what concerns its connections.
    config: ConfigStore,
    options: FleetOptions,
    reaper_started: AtomicBool,
    shutdown: CancellationToken,
    /// Bumped on [`Fleet::close`] so an in-flight connect started before shutdown never installs a
    /// session afterwards.
    generation: AtomicU64,
}

struct MachineSlot {
    /// Serializes opening a new session for this machine so concurrent first calls share one.
    open_lock: tokio::sync::Mutex<()>,
    current: Mutex<Option<LiveEntry>>,
    /// Dedicated content-read pipe pool with per-holder fair sharing, acquire timeout, and warm
    /// `keep_open` pipe reuse.
    content_pipes: Arc<ContentPipePool>,
}

struct IdleContentPipe {
    stdin: tokio::process::ChildStdin,
    reader: tokio::io::BufReader<crate::connector::PipeReader>,
    handle: crate::connector::PipeHandle,
    stderr: Arc<crate::connector::StderrTail>,
    systems_fingerprint: Vec<ResolvedSystem>,
    last_used: Instant,
}

/// Per-target content pipe budget with per-holder fair sharing and warm idle pipe storage.
struct ContentPipePool {
    capacity: usize,
    max_idle: usize,
    idle_ttl: Duration,
    state: Mutex<ContentPipePoolState>,
    notify: Notify,
}

#[derive(Default)]
struct ContentPipePoolState {
    active_total: usize,
    active_by_holder: HashMap<String, usize>,
    waiters_by_holder: HashMap<String, usize>,
    idle: Vec<IdleContentPipe>,
}

struct ContentPipePermit {
    pool: Arc<ContentPipePool>,
    holder: String,
}

impl Drop for ContentPipePermit {
    fn drop(&mut self) {
        {
            let mut state = self
                .pool
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.active_total = state.active_total.saturating_sub(1);
            if let Some(count) = state.active_by_holder.get_mut(&self.holder) {
                if *count <= 1 {
                    state.active_by_holder.remove(&self.holder);
                } else {
                    *count -= 1;
                }
            }
        }
        self.pool.notify.notify_waiters();
    }
}

struct WaiterGuard {
    pool: Arc<ContentPipePool>,
    holder: String,
}

impl WaiterGuard {
    fn register(pool: &Arc<ContentPipePool>, holder: &str) -> Self {
        {
            let mut state = pool
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *state
                .waiters_by_holder
                .entry(holder.to_owned())
                .or_insert(0) += 1;
        }
        Self {
            pool: Arc::clone(pool),
            holder: holder.to_owned(),
        }
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        {
            let mut state = self
                .pool
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(count) = state.waiters_by_holder.get_mut(&self.holder) {
                if *count <= 1 {
                    state.waiters_by_holder.remove(&self.holder);
                } else {
                    *count -= 1;
                }
            }
        }
        self.pool.notify.notify_waiters();
    }
}

impl ContentPipePool {
    #[cfg(test)]
    fn waiter_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .waiters_by_holder
            .values()
            .sum()
    }
    fn new(capacity: usize, max_idle: usize, idle_ttl: Duration) -> Self {
        Self {
            capacity: capacity.max(1),
            max_idle,
            idle_ttl,
            state: Mutex::new(ContentPipePoolState::default()),
            notify: Notify::new(),
        }
    }

    fn can_acquire(state: &ContentPipePoolState, holder: &str, capacity: usize) -> bool {
        if state.active_total >= capacity {
            return false;
        }
        let other_waiting = state
            .waiters_by_holder
            .iter()
            .any(|(other, &count)| other != holder && count > 0);
        if other_waiting {
            let fair_cap = (capacity / 2).max(1);
            let held = state.active_by_holder.get(holder).copied().unwrap_or(0);
            if held >= fair_cap {
                return false;
            }
        }
        true
    }

    async fn acquire(
        self: &Arc<Self>,
        holder: &str,
        machine: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ContentPipePermit, ContentError> {
        if cancel.is_cancelled() {
            return Err(ContentError::Error(
                ErrorBody::new(
                    ErrorCode::Cancelled,
                    format!("Opening content on {machine} was cancelled."),
                )
                .with_machine(machine),
            ));
        }

        // Fast path: grab a permit immediately when capacity and fair-share allow.
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if Self::can_acquire(&state, holder, self.capacity) {
                state.active_total += 1;
                *state.active_by_holder.entry(holder.to_owned()).or_insert(0) += 1;
                return Ok(ContentPipePermit {
                    pool: Arc::clone(self),
                    holder: holder.to_owned(),
                });
            }
        }

        let _waiter = WaiterGuard::register(self, holder);
        let deadline = Instant::now() + timeout;
        let retry_after_secs = timeout.as_secs().max(1);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if Self::can_acquire(&state, holder, self.capacity) {
                    state.active_total += 1;
                    *state.active_by_holder.entry(holder.to_owned()).or_insert(0) += 1;
                    return Ok(ContentPipePermit {
                        pool: Arc::clone(self),
                        holder: holder.to_owned(),
                    });
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ContentError::Busy {
                    retry_after_secs,
                    error: ErrorBody::new(
                        ErrorCode::Busy,
                        format!("All content pipes to {machine} are busy; try again shortly."),
                    )
                    .with_hint("Retry once an active remote content read finishes.")
                    .with_machine(machine),
                });
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(ContentError::Error(
                        ErrorBody::new(
                            ErrorCode::Cancelled,
                            format!("Opening content on {machine} was cancelled."),
                        )
                        .with_machine(machine),
                    ));
                }
                () = tokio::time::sleep(remaining) => {
                    return Err(ContentError::Busy {
                        retry_after_secs,
                        error: ErrorBody::new(
                            ErrorCode::Busy,
                            format!("All content pipes to {machine} are busy; try again shortly."),
                        )
                        .with_hint("Retry once an active remote content read finishes.")
                        .with_machine(machine),
                    });
                }
                () = notified => {}
            }
        }
    }

    fn pop_idle(&self, fingerprint: &[ResolvedSystem]) -> Option<IdleContentPipe> {
        let mut expired = Vec::new();
        let popped = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = Instant::now();
            let mut kept = Vec::with_capacity(state.idle.len());
            for pipe in state.idle.drain(..) {
                if now.saturating_duration_since(pipe.last_used) < self.idle_ttl
                    && pipe.systems_fingerprint == fingerprint
                {
                    kept.push(pipe);
                } else {
                    expired.push(pipe);
                }
            }
            state.idle = kept;
            state.idle.pop()
        };
        drop(expired);
        popped
    }

    fn return_idle(&self, pipe: IdleContentPipe) {
        let mut evicted = Vec::new();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = Instant::now();
            let mut kept = Vec::with_capacity(state.idle.len() + 1);
            for existing in state.idle.drain(..) {
                if now.saturating_duration_since(existing.last_used) < self.idle_ttl {
                    kept.push(existing);
                } else {
                    evicted.push(existing);
                }
            }
            if self.max_idle == 0 {
                evicted.push(pipe);
            } else {
                while kept.len() >= self.max_idle {
                    evicted.push(kept.remove(0));
                }
                kept.push(pipe);
            }
            state.idle = kept;
        }
        drop(evicted);
    }

    fn take_expired_idle(&self) -> Vec<IdleContentPipe> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        let mut kept = Vec::with_capacity(state.idle.len());
        let mut expired = Vec::new();
        for pipe in state.idle.drain(..) {
            if now.saturating_duration_since(pipe.last_used) < self.idle_ttl {
                kept.push(pipe);
            } else {
                expired.push(pipe);
            }
        }
        state.idle = kept;
        expired
    }

    fn drain_all_idle(&self) -> Vec<IdleContentPipe> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut state.idle)
    }
}

#[derive(Clone)]
struct LiveEntry {
    session: Arc<Session>,
    /// Config snapshot that opened this session; if `fleet.toml` changes, the session is replaced.
    systems_fingerprint: Vec<ResolvedSystem>,
    /// The concrete system and OS that succeeded when this session opened (reused by `open_pipe`).
    active_system: ResolvedSystem,
    active_os: Option<RemoteOs>,
}

impl Fleet {
    /// Creates a new session pool using `paths.state_dir()` for its system/OS hint cache.
    pub fn new(paths: &Paths) -> Fleet {
        Self::with_options(paths, FleetOptions::default())
    }

    /// Creates a new session pool with custom [`FleetOptions`].
    pub fn with_options(paths: &Paths, options: FleetOptions) -> Fleet {
        Fleet {
            inner: Arc::new(PoolInner {
                slots: Mutex::new(HashMap::new()),
                connect_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTS)),
                state: StateStore::new(paths.state_dir()),
                state_dir: paths.state_dir().to_path_buf(),
                config: ConfigStore::new(paths.config_dir()),
                options,
                reaper_started: AtomicBool::new(false),
                shutdown: CancellationToken::new(),
                generation: AtomicU64::new(0),
            }),
        }
    }

    fn ensure_idle_reaper(&self) {
        if self
            .inner
            .reaper_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let weak: Weak<PoolInner> = Arc::downgrade(&self.inner);
        let interval = self
            .inner
            .options
            .idle_reap_interval
            .max(Duration::from_millis(10));
        let shutdown = self.inner.shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(interval) => {}
                }
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let slots: Vec<Arc<MachineSlot>> = inner
                    .slots
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .values()
                    .cloned()
                    .collect();
                let mut expired = Vec::new();
                for slot in slots {
                    expired.extend(slot.content_pipes.take_expired_idle());
                }
                for pipe in expired {
                    tokio::spawn(async move {
                        drop(pipe.stdin);
                        drop(pipe.reader);
                        pipe.handle.close(Duration::from_secs(1)).await;
                    });
                }
            }
        });
    }

    /// Gets the live pooled JSON-RPC session for `machine` from inside a tool, opening one if none
    /// is open yet. Concurrent first calls for the same machine share one connect attempt.
    pub async fn session(&self, ctx: &Ctx, machine: &str) -> Result<Arc<Session>, ErrorBody> {
        self.session_for(
            ctx.config(),
            ctx.node_name(),
            machine,
            ctx.cancel_token().clone(),
        )
        .await
    }

    /// Gets the live pooled JSON-RPC session for `machine` using a [`ConfigStore`] directly.
    pub async fn session_for(
        &self,
        config: &ConfigStore,
        here: &str,
        machine: &str,
        cancel: CancellationToken,
    ) -> Result<Arc<Session>, ErrorBody> {
        let fleet_file = config.get::<FleetFile>()?;
        let entry = lookup_machine(&fleet_file, machine, here)?;
        if let Some(relay) = &entry.via {
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                format!("Machine {machine} is reached via relay {relay}, not through a direct session."),
            )
            .with_hint(format!(
                "Use Fleet::call_remote for relayed calls to {machine}, or open a direct session to {relay}."
            ))
            .with_machine(here));
        }
        self.get_or_open(machine, entry, None, cancel)
            .await
            .map(|live| live.session)
    }

    /// Runs a tool call on a remote `machine` from inside a tool, authorising `ctx.principal()`
    /// against this node's live policy, writing one audit line on this node, and forwarding
    /// `ctx.principal()`, `ctx.hops() + 1`, cancellation, and events (tagged with `machine`),
    /// retrying once only if the session died before any byte was written.
    pub async fn call_remote(
        &self,
        ctx: &Ctx,
        machine: &str,
        tool: &str,
        args: Value,
        events: EventSink,
    ) -> Result<Value, ErrorBody> {
        let started = Instant::now();
        let node = ctx.node();
        let here = ctx.node_name();
        let principal = ctx.principal().to_owned();
        let result = self
            .call_remote_checked(ctx, node, here, &principal, machine, tool, &args, events)
            .await;
        node.record_audit_with_device(
            machine.to_owned(),
            Some(principal),
            ctx.door(),
            ctx.device().map(str::to_owned),
            tool.to_owned(),
            &args,
            started,
            &result,
        )
        .await;
        result
    }

    /// Runs a node-to-node tool call on `machine` with this node's own `owner` authority (used by
    /// admin propagation such as `update.publish` so a peer can be notified and pull signed sets
    /// under node authority while recording an audit entry on both nodes).
    pub(crate) async fn call_remote_as_node(
        &self,
        ctx: &Ctx,
        machine: &str,
        tool: &str,
        args: Value,
        events: EventSink,
    ) -> Result<Value, ErrorBody> {
        let started = Instant::now();
        let node = ctx.node();
        let here = ctx.node_name();
        let principal = legion_core::policy::OWNER.to_owned();
        let result = self
            .call_remote_checked(ctx, node, here, &principal, machine, tool, &args, events)
            .await;
        node.record_audit_with_device(
            machine.to_owned(),
            Some(principal),
            ctx.door(),
            ctx.device().map(str::to_owned),
            tool.to_owned(),
            &args,
            started,
            &result,
        )
        .await;
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_remote_checked(
        &self,
        ctx: &Ctx,
        node: &Node,
        here: &str,
        principal: &str,
        machine: &str,
        tool: &str,
        args: &Value,
        events: EventSink,
    ) -> Result<Value, ErrorBody> {
        let auth = authorize_principal_for_tool(node, here, principal, tool)?;
        check_credential_minting_forward(here, tool, args, ctx.credential_expires())?;
        check_paired_device_invite_forward(
            node,
            here,
            machine,
            principal,
            ctx.device(),
            ctx.pairing_id(),
            tool,
        )?;
        let next_hops = ctx.hops().saturating_add(1);
        if next_hops > MAX_HOPS {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "Forwarding {tool} to {machine} exceeded the maximum of {MAX_HOPS} hops (possible routing loop)."
                ),
            )
            .with_hint(
                "Check fleet.toml and node.toml on the machines along the path so they do not forward to each other in a cycle.",
            )
            .with_machine(machine));
        }
        let fleet_file = ctx
            .config()
            .get::<FleetFile>()
            .map_err(|err| ensure_machine(err, here))?;
        let (direct_machine, direct_entry, relayed) = resolve_route(&fleet_file, machine, here)?;
        if relayed && direct_machine == here {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Machine {machine} relays through {here}, which is this node."),
            )
            .with_machine(here));
        }
        if let ForwardAuth::NeedsRemoteEffect { policy, .. } = auth {
            if relayed {
                policy
                    .authorize_name(principal, tool, None, node.paths())
                    .map_err(|err| err.with_machine(here))?;
            } else {
                let effect = self
                    .query_remote_effect(
                        direct_machine,
                        direct_entry,
                        tool,
                        ctx.cancel_token().clone(),
                    )
                    .await?;
                policy
                    .authorize_name(principal, tool, effect, node.paths())
                    .map_err(|err| err.with_machine(here))?;
            }
        }
        let params = CallParams {
            tool: tool.to_owned(),
            args: args.clone(),
            as_principal: Some(principal.to_owned()),
            on: relayed.then(|| Target::One(machine.to_owned())),
            hops: next_hops,
        };
        self.execute_on_machine(
            direct_machine,
            direct_entry,
            machine,
            relayed,
            params,
            ctx.cancel_token().clone(),
            events.for_machine(machine),
        )
        .await
    }

    /// Opens a fresh dedicated pipe to `machine` running a fixed remote [`Subcommand`] (such as
    /// [`Subcommand::Stream`] for `legion stream` bulk file transfer) from inside a tool.
    ///
    /// Authorises `ctx.principal()` against this node's live policy before spawning any pipe and
    /// writes one audit line on this node for the attempt.
    ///
    /// When the machine has multiple systems or an SSH transport with no cached OS shape, the pool
    /// first verifies the active system and OS through [`Fleet::session`] so the pipe targets the
    /// running system directly.
    pub async fn open_pipe(
        &self,
        ctx: &Ctx,
        machine: &str,
        subcommand: Subcommand,
    ) -> Result<Pipe, ErrorBody> {
        let (audit_tool, required_tool, required_effect, sub_name) = match subcommand {
            Subcommand::Stream => ("stream.open", "fs.transfer", Some(Effect::Write), "stream"),
            Subcommand::Rpc => ("rpc.open", "fleet.rpc", None, "rpc"),
        };
        let args = json!({ "subcommand": sub_name });
        self.open_pipe_checked(
            ctx,
            machine,
            subcommand,
            audit_tool,
            &[(required_tool, required_effect)],
            &args,
        )
        .await
    }

    /// Opens a dedicated `legion stream` pipe for `fs.transfer`, checking this node's live policy
    /// for both `fs.transfer` and the stream operation's underlying file tool (`fs.read`,
    /// `fs.write`, or `fs.remove`), and writing one audit line on this node.
    pub(crate) async fn open_stream_pipe(
        &self,
        ctx: &Ctx,
        machine: &str,
        op: &str,
        underlying: &[(&str, Effect)],
        recorded_args: &Value,
    ) -> Result<Pipe, ErrorBody> {
        let audit_tool = format!("stream.{op}");
        let mut required = vec![("fs.transfer", Some(Effect::Write))];
        required.extend(
            underlying
                .iter()
                .map(|(tool, effect)| (*tool, Some(*effect))),
        );
        self.open_pipe_checked(
            ctx,
            machine,
            Subcommand::Stream,
            &audit_tool,
            &required,
            recorded_args,
        )
        .await
    }

    async fn open_pipe_checked(
        &self,
        ctx: &Ctx,
        machine: &str,
        subcommand: Subcommand,
        audit_tool: &str,
        required: &[(&str, Option<Effect>)],
        recorded_args: &Value,
    ) -> Result<Pipe, ErrorBody> {
        let started = Instant::now();
        let node = ctx.node();
        let here = ctx.node_name();
        let principal = ctx.principal().to_owned();
        let result = match authorize_pipe_open(node, here, &principal, required) {
            Ok(()) => {
                self.open_pipe_for(
                    ctx.config(),
                    here,
                    machine,
                    subcommand,
                    ctx.cancel_token().clone(),
                )
                .await
            }
            Err(err) => Err(err),
        };
        let audit_outcome = match &result {
            Ok(_) => Ok(Value::Null),
            Err(err) => Err(err.clone()),
        };
        node.record_audit_with_device(
            machine.to_owned(),
            Some(principal),
            ctx.door(),
            ctx.device().map(str::to_owned),
            audit_tool.to_owned(),
            recorded_args,
            started,
            &audit_outcome,
        )
        .await;
        result
    }

    /// Opens a fresh dedicated pipe to `machine` running `subcommand`, using a [`ConfigStore`]
    /// directly.
    pub async fn open_pipe_for(
        &self,
        config: &ConfigStore,
        here: &str,
        machine: &str,
        subcommand: Subcommand,
        cancel: CancellationToken,
    ) -> Result<Pipe, ErrorBody> {
        if machine == here {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "{machine} is this node; a remote pipe is only needed for another machine."
                ),
            )
            .with_machine(machine));
        }
        let fleet_file = config
            .get::<FleetFile>()
            .map_err(|err| ensure_machine(err, here))?;
        let entry = lookup_machine(&fleet_file, machine, here)?;
        if let Some(relay) = &entry.via {
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                format!("Machine {machine} is reached via relay {relay}, so a direct pipe cannot be opened to it."),
            )
            .with_hint(format!(
                "Run transfers involving {machine} on {relay} instead (for example `legion fs.transfer --on {relay} from=... to=...`), or configure a direct ssh or command transport for {machine} in fleet.toml."
            ))
            .with_machine(here));
        }
        Box::pin(self.spawn_direct_pipe(machine, entry, subcommand, true, cancel)).await
    }

    /// Opens a downstream `legion stream` pipe for relaying a stream operation toward `target`,
    /// following any configured `via` route in `fleet.toml`.
    pub(crate) async fn open_relay_stream_pipe(
        &self,
        config: &ConfigStore,
        here: &str,
        target: &str,
        cancel: CancellationToken,
    ) -> Result<RelayPipe, ErrorBody> {
        let fleet_file = config
            .get::<FleetFile>()
            .map_err(|err| ensure_machine(err, here))?;
        let (direct_machine, direct_entry, relayed) = resolve_route(&fleet_file, target, here)?;
        if relayed && direct_machine == here {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Machine {target} relays through {here}, which is this node."),
            )
            .with_machine(here));
        }
        // What is relayed for a device keeps a connection of its own, which ends with it.
        let pipe = Box::pin(self.spawn_direct_pipe(
            direct_machine,
            direct_entry,
            Subcommand::Stream,
            false,
            cancel,
        ))
        .await?;
        Ok(RelayPipe {
            pipe,
            next_hop: direct_machine.to_owned(),
            chained: relayed,
        })
    }

    /// Its callers keep this on the heap, since it may hold two pipes that are opening at once, and
    /// the main thread has 1 MiB of stack on Windows.
    async fn spawn_direct_pipe(
        &self,
        machine: &str,
        entry: &MachineEntry,
        subcommand: Subcommand,
        reuse: bool,
        cancel: CancellationToken,
    ) -> Result<Pipe, ErrorBody> {
        let systems = entry.resolved_systems();

        // Reuse the verified active system and OS from an already-open session when available.
        let slot = self.slot(machine);
        let known = {
            let guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.as_ref().and_then(|live| {
                (live.session.is_alive() && live.systems_fingerprint == systems)
                    .then(|| (live.active_system.clone(), live.active_os))
            })
        };

        let (system, resolved_os) = if let Some(pair) = known {
            pair
        } else if systems.len() == 1 {
            let only = systems[0].clone();
            match only.transport {
                Transport::Command { .. } => (only, None),
                Transport::Ssh { os: Some(os), .. } => (only, Some(os)),
                Transport::Ssh { os: None, .. } => {
                    if let Some(cached) = self.inner.state.last_os(machine, &only.name) {
                        (only, Some(cached))
                    } else {
                        let live = self
                            .get_or_open(machine, entry, None, cancel.clone())
                            .await?;
                        (live.active_system, live.active_os)
                    }
                }
            }
        } else {
            let live = self
                .get_or_open(machine, entry, None, cancel.clone())
                .await?;
            (live.active_system, live.active_os)
        };

        let _permit = acquire_connect_permit(&self.inner.connect_permits, machine, &cancel).await?;
        match &system.transport {
            Transport::Command { argv } => Pipe::spawn_command(argv, subcommand),
            Transport::Ssh {
                target, program, ..
            } => {
                let os = resolved_os.unwrap_or(RemoteOs::Unix);
                let program = program.as_deref();
                // `legion stream` greets before it is asked; `legion rpc` does not, so a raw pipe
                // to it could not tell a dead connection from a live one.
                let mut shared = None;
                if reuse && subcommand == Subcommand::Stream {
                    let limit = SINGLE_SYSTEM_TIMEOUT;
                    let args = ssh_args_for(target, os, subcommand, program, limit)
                        .map_err(|err| err.with_machine(machine))?;
                    let plan = self.shared(target, &args, subcommand, limit);
                    shared = unless_cancelled(&cancel, machine, plan).await?;
                }
                // Not before, for the reason given in `open_over_ssh`.
                let deadline = Instant::now() + SINGLE_SYSTEM_TIMEOUT;
                let spawn = |shared: Option<&Shared>| {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let args = ssh_args_for(target, os, subcommand, program, left)?;
                    Pipe::spawn_ssh_over(args, shared)
                };
                if let Some(found) = shared.take_if(|shared| shared.was_there()) {
                    let silent_at = Instant::now() + STREAM_GREETING_TIMEOUT;
                    let greets = async |shared: Option<&Shared>| {
                        let mut pipe = spawn(shared)?;
                        let limit = silent_at.saturating_duration_since(Instant::now());
                        let greets = pipe.greets_within(limit).await;
                        Ok::<_, ErrorBody>((pipe, greets))
                    };
                    let ended_there =
                        async |failed: Option<Result<(Pipe, bool), ErrorBody>>| match failed {
                            Some(Ok((mut pipe, _))) => pipe.ended_there().await,
                            _ => false,
                        };
                    let first = found.first(
                        Box::pin(greets(Some(&found))),
                        Box::pin(greets(None)),
                        SINGLE_SYSTEM_TIMEOUT,
                        |opened| matches!(opened, Ok((_, true))),
                    );
                    let opened = match unless_cancelled(&cancel, machine, Box::pin(first)).await? {
                        First::Reused(opened) => {
                            return opened.map_err(|err| err.with_machine(machine)).map(
                                |(mut pipe, _)| {
                                    pipe.hold(found);
                                    pipe
                                },
                            );
                        }
                        First::Fresh(opened, failed) => {
                            let works = matches!(opened, Ok((_, true)));
                            if !works && ended_there(failed).await {
                                found.keep();
                            } else {
                                found.retire();
                            }
                            Some(opened)
                        }
                        First::Dead(failed) => {
                            if ended_there(Some(failed)).await {
                                // The connection is good, and only worth giving up if `legion`
                                // starts over a new one.
                                let again = Box::pin(greets(None));
                                let again = unless_cancelled(&cancel, machine, again).await?;
                                if matches!(again, Ok((_, true))) {
                                    found.retire();
                                } else {
                                    found.keep();
                                }
                                Some(again)
                            } else {
                                shared = found.retire();
                                None
                            }
                        }
                    };
                    if let Some(opened) = opened {
                        let (pipe, greets) = opened.map_err(|err| err.with_machine(machine))?;
                        // One that ended says why to whoever reads it.
                        if !greets && Instant::now() >= silent_at {
                            return Err(ErrorBody::new(
                                ErrorCode::Timeout,
                                format!(
                                    "{machine} did not answer a stream within {} seconds.",
                                    STREAM_GREETING_TIMEOUT.as_secs()
                                ),
                            )
                            .with_machine(machine));
                        }
                        return Ok(pipe);
                    }
                }
                spawn(shared.as_ref()).map(|mut pipe| {
                    if let Some(shared) = shared {
                        pipe.hold(shared);
                    }
                    pipe
                })
            }
        }
        .map_err(|err| err.with_machine(machine))
    }

    /// Opens one fresh `legion stream` pipe for the dedicated content-read pool without consuming
    /// any transfer stream permit.
    async fn spawn_content_pipe(
        &self,
        config: &ConfigStore,
        here: &str,
        machine: &str,
        cancel: CancellationToken,
    ) -> Result<Pipe, ErrorBody> {
        let fleet_file = config
            .get::<FleetFile>()
            .map_err(|err| ensure_machine(err, here))?;
        let entry = lookup_machine(&fleet_file, machine, here)?;
        if let Some(relay) = &entry.via {
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                format!(
                    "Machine {machine} is reached via relay {relay}, so a direct pipe cannot be opened to it."
                ),
            )
            .with_hint(format!(
                "Configure a direct ssh or command transport for {machine} in fleet.toml."
            ))
            .with_machine(here));
        }
        let systems = entry.resolved_systems();
        let slot = self.slot(machine);
        let known = {
            let guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.as_ref().and_then(|live| {
                (live.session.is_alive() && live.systems_fingerprint == systems)
                    .then(|| (live.active_system.clone(), live.active_os))
            })
        };

        let (system, resolved_os) = if let Some(pair) = known {
            pair
        } else if systems.len() == 1 {
            let only = systems[0].clone();
            match only.transport {
                Transport::Command { .. } => (only, None),
                Transport::Ssh { os: Some(os), .. } => (only, Some(os)),
                Transport::Ssh { os: None, .. } => {
                    if let Some(cached) = self.inner.state.last_os(machine, &only.name) {
                        (only, Some(cached))
                    } else {
                        let live = self
                            .get_or_open(machine, entry, None, cancel.clone())
                            .await?;
                        (live.active_system, live.active_os)
                    }
                }
            }
        } else {
            let live = self
                .get_or_open(machine, entry, None, cancel.clone())
                .await?;
            (live.active_system, live.active_os)
        };

        let _permit = acquire_connect_permit(&self.inner.connect_permits, machine, &cancel).await?;
        match &system.transport {
            Transport::Command { argv } => Pipe::spawn_command(argv, Subcommand::Stream),
            Transport::Ssh {
                target, program, ..
            } => {
                let os = resolved_os.unwrap_or(RemoteOs::Unix);
                Pipe::spawn_ssh(
                    target,
                    os,
                    Subcommand::Stream,
                    program.as_deref(),
                    SINGLE_SYSTEM_TIMEOUT,
                )
            }
        }
        .map_err(|err| err.with_machine(machine))
    }

    /// Runs `call` on a single named machine (locally if `machine` is this node, otherwise over
    /// the pooled session, or through an explicit `via` relay).
    ///
    /// Before forwarding, this node authorises the call against its own policy for the caller's
    /// principal and appends one audit line for the forward with the target machine and outcome.
    /// A node never runs a call locally when `machine` is not this node and is missing from
    /// `fleet.toml`: unknown names fail with `not_found` carrying this node's name.
    pub async fn call_machine(
        &self,
        node: &Node,
        machine: &str,
        call: Call,
    ) -> Result<Value, ErrorBody> {
        let here = node.name();
        if machine == here {
            return node.call(call).await;
        }
        let started = Instant::now();
        let auth = match authorize_for_forward(node, &call) {
            Ok(auth) => auth,
            Err((principal, err)) => {
                node.record_audit_with_device(
                    machine.to_owned(),
                    principal,
                    call.door,
                    call.device,
                    call.tool,
                    &call.args,
                    started,
                    &Err(err.clone()),
                )
                .await;
                return Err(err);
            }
        };
        self.call_remote_authorized(node, machine, call, auth, started)
            .await
    }

    async fn call_remote_authorized(
        &self,
        node: &Node,
        machine: &str,
        call: Call,
        auth: ForwardAuth,
        started: Instant,
    ) -> Result<Value, ErrorBody> {
        let here = node.name();
        let door = call.door;
        let device = call.device.clone();
        let tool = call.tool.clone();
        let args = call.args.clone();
        let principal = auth.principal().to_owned();
        let result =
            match check_credential_minting_forward(&here, &tool, &args, call.credential_expires)
                .and_then(|()| {
                    check_paired_device_invite_forward(
                        node,
                        &here,
                        machine,
                        &principal,
                        call.device.as_deref(),
                        call.pairing_id.as_deref(),
                        &tool,
                    )
                })
                .and_then(|()| {
                    node.config()
                        .get::<FleetFile>()
                        .map_err(|err| ensure_machine(err, &here))
                })
                .and_then(|fleet_file| {
                    let (direct_machine, direct_entry, relayed) =
                        resolve_route(&fleet_file, machine, &here)?;
                    Ok((direct_machine.to_owned(), direct_entry.clone(), relayed))
                }) {
                Ok((direct_machine, direct_entry, relayed)) => {
                    let caller = call.caller();
                    let cancel = call.cancel.clone();
                    let forward = self.forward_authorized(
                        node,
                        machine,
                        &direct_machine,
                        &direct_entry,
                        relayed,
                        call,
                        auth,
                    );
                    node.while_allowed(&tool, &caller, &cancel, forward).await
                }
                Err(err) => Err(err),
            };
        node.record_audit_with_device(
            machine.to_owned(),
            Some(principal),
            door,
            device,
            tool,
            &args,
            started,
            &result,
        )
        .await;
        result
    }

    /// Probes one machine with `hello` (or `meta.version` through its relay when configured with
    /// `via`), returning structured reachability and latency data.
    pub async fn ping(
        &self,
        config: &ConfigStore,
        here: &str,
        machine: &str,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> PingOutcome {
        if machine == here {
            return PingOutcome {
                machine: machine.to_owned(),
                reachable: true,
                node: Some(here.to_owned()),
                node_explicit: config
                    .get::<legion_core::config::NodeFile>()
                    .ok()
                    .map(|f| f.name.is_some()),
                name_mismatch: None,
                system: None,
                version: Some(VERSION.to_owned()),
                os: Some(std::env::consts::OS.to_owned()),
                arch: Some(std::env::consts::ARCH.to_owned()),
                latency_ms: Some(0),
                error: None,
            };
        }

        let fleet_file = match config.get::<FleetFile>() {
            Ok(file) => file,
            Err(err) => {
                return ping_failed(machine, ensure_machine(err, here));
            }
        };
        let (direct_machine, direct_entry, relayed) =
            match resolve_route(&fleet_file, machine, here) {
                Ok(route) => route,
                Err(err) => return ping_failed(machine, err),
            };

        let started = Instant::now();
        if relayed {
            if direct_machine == here {
                return ping_failed(
                    machine,
                    ErrorBody::new(
                        ErrorCode::Failed,
                        format!("Machine {machine} relays through {here}, which is this node."),
                    )
                    .with_machine(here),
                );
            }
            let params = CallParams {
                tool: "meta.version".to_owned(),
                args: serde_json::json!({}),
                as_principal: None,
                on: Some(Target::One(machine.to_owned())),
                hops: 1,
            };
            let fut = self.execute_on_machine(
                direct_machine,
                direct_entry,
                machine,
                true,
                params,
                cancel,
                EventSink::discard(),
            );
            return match tokio::time::timeout(timeout, fut).await {
                Ok(Ok(value)) => {
                    let reported = value.get("node").and_then(Value::as_str).map(str::to_owned);
                    let explicit = value.get("node_explicit").and_then(Value::as_bool);
                    let node_id = value
                        .get("node_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(ref rep) = reported {
                        self.inner.state.record_node(
                            machine,
                            ReportedNode {
                                node: rep.clone(),
                                explicit,
                                node_id,
                            },
                        );
                    }
                    let name_mismatch =
                        reported
                            .as_deref()
                            .filter(|rep| *rep != machine)
                            .map(|rep| NameMismatch {
                                reported: rep.to_owned(),
                                explicit,
                            });
                    PingOutcome {
                        machine: machine.to_owned(),
                        reachable: true,
                        node: reported,
                        node_explicit: explicit,
                        name_mismatch,
                        system: None,
                        version: value
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        os: value.get("os").and_then(Value::as_str).map(str::to_owned),
                        arch: value.get("arch").and_then(Value::as_str).map(str::to_owned),
                        latency_ms: Some(
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        ),
                        error: None,
                    }
                }
                Ok(Err(err)) => ping_failed(machine, ensure_machine(err, machine)),
                Err(_) => ping_failed(
                    machine,
                    ErrorBody::new(
                        ErrorCode::Unreachable,
                        format!(
                            "Timed out waiting for {machine} after {}s.",
                            timeout.as_secs_f64()
                        ),
                    )
                    .with_machine(machine),
                ),
            };
        }

        let entry = direct_entry;
        let systems = entry.resolved_systems();
        let slot = self.slot(machine);
        let existing = {
            let guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.as_ref().and_then(|live| {
                (live.session.is_alive() && live.systems_fingerprint == systems)
                    .then(|| live.clone())
            })
        };

        // If a live session is already pooled, send a live hello on it so ping checks real
        // responsiveness rather than returning stale handshake metadata.
        if let Some(live) = existing {
            match live.session.hello(timeout, cancel.clone()).await {
                Ok(hello) => {
                    self.inner
                        .state
                        .record_node(machine, reported_from_hello(&hello));
                    return ping_ok(machine, hello, live.session.info().system.clone(), started);
                }
                Err(CallError::Remote(err) | CallError::Refused(err)) => {
                    return ping_failed(machine, ensure_machine(err, machine));
                }
                Err(CallError::NotWritten(_) | CallError::LostInFlight(_)) => {
                    self.invalidate_if_same(&slot, &live.session);
                }
            }
        }

        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return ping_failed(
                machine,
                ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!(
                        "Timed out waiting for {machine} after {}s.",
                        timeout.as_secs_f64()
                    ),
                )
                .with_machine(machine),
            );
        }

        match self
            .get_or_open(machine, entry, Some(remaining), cancel)
            .await
        {
            Ok(live) => {
                let info = live.session.info();
                self.inner
                    .state
                    .record_node(machine, reported_from_hello(&info.hello));
                ping_ok(machine, info.hello.clone(), info.system.clone(), started)
            }
            Err(err) => ping_failed(machine, ensure_machine(err, machine)),
        }
    }

    /// Last observed node name and explicitness for `machine`, checking persisted state and live
    /// pooled sessions without making any network connections.
    pub(crate) fn last_reported_node(&self, machine: &str) -> Option<ReportedNode> {
        if let Some(cached) = self.inner.state.last_node(machine) {
            return Some(cached);
        }
        let slot = {
            self.inner
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(machine)
                .cloned()
        };
        slot.and_then(|slot| {
            let guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .as_ref()
                .map(|live| reported_from_hello(&live.session.info().hello))
        })
    }

    /// Records the latest known node identity for `machine` in the fleet state cache.
    pub(crate) fn record_reported_node(&self, machine: &str, reported: ReportedNode) {
        self.inner.state.record_node(machine, reported);
    }

    /// Removes any cached reported node name for `machine` (for example after `fleet.add` or
    /// `fleet.remove`).
    pub(crate) fn clear_cached_node(&self, machine: &str) {
        self.inner.state.clear_node(machine);
    }

    #[cfg(test)]
    pub(crate) fn install_test_session(
        &self,
        machine: &str,
        entry: &MachineEntry,
        session: Session,
    ) {
        let systems = entry.resolved_systems();
        let active_system = systems[0].clone();
        let slot = self.slot(machine);
        *slot
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(LiveEntry {
            session: Arc::new(session),
            systems_fingerprint: systems,
            active_system,
            active_os: None,
        });
    }

    /// Probes the live node name, explicitness, and identity of `machine` (via `hello` for direct
    /// peers or `meta.version` for relayed peers), bounded by an optional timeout, and updates the
    /// fleet state cache.
    pub(crate) async fn probe_identity_with_timeout(
        &self,
        ctx: &Ctx,
        machine: &str,
        timeout_override: Option<Duration>,
    ) -> Result<ReportedNode, ErrorBody> {
        let here = ctx.node_name();
        let fleet_file = ctx
            .config()
            .get::<FleetFile>()
            .map_err(|err| ensure_machine(err, here))?;
        let (direct_machine, direct_entry, relayed) = resolve_route(&fleet_file, machine, here)?;
        if relayed {
            let fut = self.call_remote(
                ctx,
                machine,
                "meta.version",
                json!({}),
                EventSink::discard(),
            );
            let value = match timeout_override {
                Some(limit) => tokio::time::timeout(limit, fut).await.map_err(|_| {
                    ErrorBody::new(
                        ErrorCode::Timeout,
                        format!(
                            "Timed out probing {machine} after {:.1}s.",
                            limit.as_secs_f64()
                        ),
                    )
                    .with_machine(machine)
                })??,
                None => fut.await?,
            };
            let node = value
                .get("node")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ErrorBody::new(
                        ErrorCode::Failed,
                        format!("Remote meta.version on {machine} did not report a node name."),
                    )
                    .with_machine(machine)
                })?
                .to_owned();
            let explicit = value.get("node_explicit").and_then(Value::as_bool);
            let node_id = value
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let reported = ReportedNode {
                node,
                explicit,
                node_id,
            };
            self.inner.state.record_node(machine, reported.clone());
            return Ok(reported);
        }

        let cancel = ctx.cancel_token().clone();
        let slot = self.slot(direct_machine);
        let had_existing = {
            let systems = direct_entry.resolved_systems();
            let guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .as_ref()
                .is_some_and(|live| live.session.is_alive() && live.systems_fingerprint == systems)
        };
        let live = self
            .get_or_open(
                direct_machine,
                direct_entry,
                timeout_override,
                cancel.clone(),
            )
            .await
            .map_err(|err| ensure_machine(err, machine))?;
        let hello_timeout = timeout_override.unwrap_or(SINGLE_SYSTEM_TIMEOUT);
        let hello = if had_existing {
            match live.session.hello(hello_timeout, cancel.clone()).await {
                Ok(hello) => hello,
                Err(CallError::NotWritten(_) | CallError::LostInFlight(_)) => {
                    self.invalidate_if_same(&slot, &live.session);
                    let fresh = self
                        .get_or_open(direct_machine, direct_entry, timeout_override, cancel)
                        .await
                        .map_err(|err| ensure_machine(err, machine))?;
                    fresh.session.info().hello.clone()
                }
                Err(CallError::Remote(err) | CallError::Refused(err)) => {
                    return Err(ensure_machine(err, machine));
                }
            }
        } else {
            live.session.info().hello.clone()
        };
        let reported = reported_from_hello(&hello);
        self.inner.state.record_node(machine, reported.clone());
        Ok(reported)
    }

    /// Closes and removes any cached session and idle stream pipes for `machine`, e.g. after
    /// editing `fleet.toml`.
    pub async fn evict(&self, machine: &str) {
        let removed = {
            let mut slots = self
                .inner
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slots.remove(machine)
        };
        if let Some(slot) = removed {
            for pipe in slot.content_pipes.drain_all_idle() {
                drop(pipe.stdin);
                drop(pipe.reader);
                pipe.handle.close(Duration::from_secs(1)).await;
            }
            let session = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(live) = session {
                live.session.close().await;
            }
        }
    }

    /// Closes every open session and idle stream pipe cleanly (EOF on stdin, short wait, then
    /// kill).
    pub async fn close(&self) {
        self.inner.generation.fetch_add(1, Ordering::AcqRel);
        self.inner.shutdown.cancel();
        let slots: Vec<Arc<MachineSlot>> = {
            let mut map = self
                .inner
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.drain().map(|(_, slot)| slot).collect()
        };
        let mut closing = JoinSet::new();
        for slot in slots {
            for pipe in slot.content_pipes.drain_all_idle() {
                closing.spawn(async move {
                    drop(pipe.stdin);
                    drop(pipe.reader);
                    pipe.handle.close(Duration::from_secs(1)).await;
                });
            }
            let live = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(live) = live {
                closing.spawn(async move {
                    live.session.close().await;
                });
            }
        }
        while closing.join_next().await.is_some() {}
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_authorized(
        &self,
        node: &Node,
        machine: &str,
        direct_machine: &str,
        direct_entry: &MachineEntry,
        relayed: bool,
        call: Call,
        auth: ForwardAuth,
    ) -> Result<Value, ErrorBody> {
        let here = node.name();
        if relayed && direct_machine == here {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Machine {machine} relays through {here}, which is this node."),
            )
            .with_machine(&here));
        }

        let next_hops = call.hops.saturating_add(1);
        if next_hops > MAX_HOPS {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "Forwarding {} to {machine} exceeded the maximum of {MAX_HOPS} hops (possible routing loop).",
                    call.tool
                ),
            )
            .with_hint(
                "Check fleet.toml and node.toml on the machines along the path so they do not forward to each other in a cycle.",
            )
            .with_machine(machine));
        }

        let principal = match auth {
            ForwardAuth::Authorized { principal } => principal,
            ForwardAuth::NeedsRemoteEffect { principal, policy } => {
                if relayed {
                    // Cannot inspect the final target's tool list through a relay before forwarding,
                    // so its effect is not known here and only a `*` role may forward it. The last
                    // relay can, and decides by its own policy.
                    policy
                        .authorize_name(&principal, &call.tool, None, node.paths())
                        .map_err(|err| err.with_machine(&here))?;
                    principal
                } else {
                    let effect = self
                        .query_remote_effect(
                            direct_machine,
                            direct_entry,
                            &call.tool,
                            call.cancel.clone(),
                        )
                        .await?;
                    policy
                        .authorize_name(&principal, &call.tool, effect, node.paths())
                        .map_err(|err| err.with_machine(&here))?;
                    principal
                }
            }
        };

        let params = CallParams {
            tool: call.tool,
            args: call.args,
            as_principal: Some(principal),
            // Direct forwards send no `on` so the receiver runs the call locally regardless of
            // what it calls itself. Explicit `via` relays send `on` naming the final target.
            on: relayed.then(|| Target::One(machine.to_owned())),
            hops: next_hops,
        };

        self.execute_on_machine(
            direct_machine,
            direct_entry,
            machine,
            relayed,
            params,
            call.cancel,
            call.events.for_machine(machine),
        )
        .await
    }

    async fn query_remote_effect(
        &self,
        machine: &str,
        entry: &MachineEntry,
        tool: &str,
        cancel: CancellationToken,
    ) -> Result<Option<legion_proto::Effect>, ErrorBody> {
        let slot = self.slot(machine);
        let live = self
            .get_or_open(machine, entry, None, cancel.clone())
            .await
            .map_err(|err| err.with_machine(machine))?;
        match live.session.tool_effect(tool, cancel.clone()).await {
            Ok(effect) => Ok(effect),
            Err(CallError::NotWritten(_)) => {
                self.invalidate_if_same(&slot, &live.session);
                let fresh = self
                    .get_or_open(machine, entry, None, cancel.clone())
                    .await
                    .map_err(|err| err.with_machine(machine))?;
                match fresh.session.tool_effect(tool, cancel).await {
                    Ok(effect) => Ok(effect),
                    Err(CallError::LostInFlight(err) | CallError::NotWritten(err)) => {
                        self.invalidate_if_same(&slot, &fresh.session);
                        Err(err.with_machine(machine))
                    }
                    Err(CallError::Remote(err) | CallError::Refused(err)) => {
                        Err(err.with_machine(machine))
                    }
                }
            }
            Err(CallError::LostInFlight(err)) => {
                self.invalidate_if_same(&slot, &live.session);
                Err(err.with_machine(machine))
            }
            Err(CallError::Remote(err) | CallError::Refused(err)) => Err(err.with_machine(machine)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_on_machine(
        &self,
        direct_machine: &str,
        direct_entry: &MachineEntry,
        target_machine: &str,
        relayed: bool,
        params: CallParams,
        cancel: CancellationToken,
        events: EventSink,
    ) -> Result<Value, ErrorBody> {
        let label_error = |err: ErrorBody| {
            if relayed
                && err.code == ErrorCode::NotFound
                && err.machine.as_deref() == Some(direct_machine)
            {
                err.with_machine(direct_machine)
            } else {
                err.with_machine(target_machine)
            }
        };
        let tool = params.tool.clone();
        let slot = self.slot(direct_machine);
        let mut live = self
            .get_or_open(direct_machine, direct_entry, None, cancel.clone())
            .await
            .map_err(&label_error)?;

        // `device.invite` writes a temporary key to `authorized_keys` and bakes the node's own
        // name into the invite string. Check the target's live name before forwarding (via `hello`
        // on direct hops, or via a read-only `meta.version` along the same route on relayed hops)
        // so a misnamed node is refused without mutating its `authorized_keys`, even through an
        // older relay.
        if tool == "device.invite" {
            if !relayed {
                let hello = match live
                    .session
                    .hello(SINGLE_SYSTEM_TIMEOUT, cancel.clone())
                    .await
                {
                    Ok(hello) => hello,
                    Err(CallError::NotWritten(_)) => {
                        self.invalidate_if_same(&slot, &live.session);
                        live = self
                            .get_or_open(direct_machine, direct_entry, None, cancel.clone())
                            .await
                            .map_err(&label_error)?;
                        live.session.info().hello.clone()
                    }
                    Err(CallError::LostInFlight(err)) => {
                        self.invalidate_if_same(&slot, &live.session);
                        return Err(label_error(err));
                    }
                    Err(CallError::Remote(err) | CallError::Refused(err)) => {
                        return Err(label_error(err));
                    }
                };
                self.inner
                    .state
                    .record_node(target_machine, reported_from_hello(&hello));
                if hello.node != target_machine {
                    return Err(name_mismatch_error(target_machine, &hello.node));
                }
            } else {
                let probe_params = CallParams {
                    tool: "meta.version".to_owned(),
                    args: json!({}),
                    as_principal: params.as_principal.clone(),
                    on: params.on.clone(),
                    hops: params.hops,
                };
                let probe_val = match live
                    .session
                    .call(
                        probe_params.clone(),
                        cancel.clone(),
                        EventSink::discard(),
                        None,
                    )
                    .await
                {
                    Ok(val) => val,
                    Err(CallError::NotWritten(_)) => {
                        self.invalidate_if_same(&slot, &live.session);
                        live = self
                            .get_or_open(direct_machine, direct_entry, None, cancel.clone())
                            .await
                            .map_err(&label_error)?;
                        match live
                            .session
                            .call(probe_params, cancel.clone(), EventSink::discard(), None)
                            .await
                        {
                            Ok(val) => val,
                            Err(CallError::LostInFlight(err) | CallError::NotWritten(err)) => {
                                self.invalidate_if_same(&slot, &live.session);
                                return Err(label_error(err));
                            }
                            Err(CallError::Remote(err) | CallError::Refused(err)) => {
                                return Err(label_error(err));
                            }
                        }
                    }
                    Err(CallError::LostInFlight(err)) => {
                        self.invalidate_if_same(&slot, &live.session);
                        return Err(label_error(err));
                    }
                    Err(CallError::Remote(err) | CallError::Refused(err)) => {
                        return Err(label_error(err));
                    }
                };
                if let Some(reported) = probe_val.get("node").and_then(Value::as_str) {
                    let explicit = probe_val.get("node_explicit").and_then(Value::as_bool);
                    let node_id = probe_val
                        .get("node_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    self.inner.state.record_node(
                        target_machine,
                        ReportedNode {
                            node: reported.to_owned(),
                            explicit,
                            node_id,
                        },
                    );
                    if reported != target_machine {
                        return Err(name_mismatch_error(target_machine, reported));
                    }
                }
            }
        }

        let (used_live, value) = match live
            .session
            .call(params.clone(), cancel.clone(), events.clone(), None)
            .await
        {
            Ok(value) => (live, value),
            Err(CallError::NotWritten(_)) => {
                // Request was never written to the dead session: reopen once and retry.
                self.invalidate_if_same(&slot, &live.session);
                let fresh = self
                    .get_or_open(direct_machine, direct_entry, None, cancel.clone())
                    .await
                    .map_err(&label_error)?;
                match fresh.session.call(params, cancel, events, None).await {
                    Ok(value) => (fresh, value),
                    Err(CallError::LostInFlight(err) | CallError::NotWritten(err)) => {
                        self.invalidate_if_same(&slot, &fresh.session);
                        return Err(label_error(err));
                    }
                    Err(CallError::Remote(err) | CallError::Refused(err)) => {
                        return Err(label_error(err));
                    }
                }
            }
            Err(CallError::LostInFlight(err)) => {
                self.invalidate_if_same(&slot, &live.session);
                return Err(label_error(err));
            }
            Err(CallError::Remote(err) | CallError::Refused(err)) => return Err(label_error(err)),
        };

        self.validate_forwarded_answer(target_machine, relayed, &used_live, &tool, &value)?;
        Ok(value)
    }

    fn validate_forwarded_answer(
        &self,
        target_machine: &str,
        relayed: bool,
        live: &LiveEntry,
        tool: &str,
        value: &Value,
    ) -> Result<(), ErrorBody> {
        if !matches!(tool, "device.endpoint" | "device.invite") {
            return Ok(());
        }
        if let Some(reported) = value.get("node").and_then(Value::as_str) {
            if reported != target_machine {
                let hello = &live.session.info().hello;
                let direct_same = !relayed && hello.node == reported;
                self.inner.state.record_node(
                    target_machine,
                    ReportedNode {
                        node: reported.to_owned(),
                        explicit: direct_same.then_some(hello.node_explicit).flatten(),
                        node_id: direct_same.then_some(hello.node_id.clone()).flatten(),
                    },
                );
                return Err(name_mismatch_error(target_machine, reported));
            }
            return Ok(());
        }
        if !relayed {
            let hello = &live.session.info().hello;
            if hello.node != target_machine {
                self.inner
                    .state
                    .record_node(target_machine, reported_from_hello(hello));
                return Err(name_mismatch_error(target_machine, &hello.node));
            }
        }
        Ok(())
    }

    async fn get_or_open(
        &self,
        machine: &str,
        entry: &MachineEntry,
        timeout_override: Option<Duration>,
        cancel: CancellationToken,
    ) -> Result<LiveEntry, ErrorBody> {
        let systems = entry.resolved_systems();
        if systems.is_empty() {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Machine {machine} in fleet.toml has no configured transport."),
            )
            .with_machine(machine));
        }

        let start_gen = self.inner.generation.load(Ordering::Acquire);
        let slot = self.slot(machine);
        // Fast path: reuse an open, healthy session whose config still matches.
        {
            let guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(live) = guard.as_ref()
                && live.session.is_alive()
                && live.systems_fingerprint == systems
            {
                return Ok(live.clone());
            }
        }

        // Slow path: serialize session opening per machine so concurrent first calls spawn once.
        let _open_guard = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(ErrorBody::new(
                    ErrorCode::Cancelled,
                    format!("Connecting to {machine} was cancelled."),
                )
                .with_machine(machine));
            }
            guard = slot.open_lock.lock() => guard,
        };

        // Re-check now that we hold the per-machine open lock.
        let stale = {
            let mut guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(live) = guard.as_ref()
                && live.session.is_alive()
                && live.systems_fingerprint == systems
            {
                return Ok(live.clone());
            }
            guard.take()
        };
        if let Some(old) = stale {
            old.session.close().await;
        }

        let _permit = acquire_connect_permit(&self.inner.connect_permits, machine, &cancel).await?;

        let (session, active_system, active_os) = self
            .open_machine_systems(machine, &systems, timeout_override, cancel)
            .await?;

        let live = LiveEntry {
            session: Arc::new(session),
            systems_fingerprint: systems,
            active_system,
            active_os,
        };
        if self.inner.generation.load(Ordering::Acquire) == start_gen {
            *slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(live.clone());
            Ok(live)
        } else {
            live.session.close().await;
            Err(ErrorBody::new(
                ErrorCode::Cancelled,
                format!("The fleet session pool shut down while connecting to {machine}."),
            )
            .with_machine(machine))
        }
    }

    async fn open_machine_systems(
        &self,
        machine: &str,
        systems: &[ResolvedSystem],
        timeout_override: Option<Duration>,
        cancel: CancellationToken,
    ) -> Result<(Session, ResolvedSystem, Option<RemoteOs>), ErrorBody> {
        if systems.len() == 1
            && let Some(sys) = systems.first().cloned()
        {
            let timeout = timeout_override.unwrap_or(SINGLE_SYSTEM_TIMEOUT);
            return match self.open_one_system(machine, &sys, timeout, cancel).await {
                Ok((session, worked_os)) => {
                    self.record_connection_state(machine, &session, &sys, worked_os);
                    Ok((session, sys, worked_os))
                }
                Err(OpenError::Unsupported(err))
                | Err(OpenError::Cancelled(err))
                | Err(OpenError::Unreachable { error: err, .. }) => {
                    Err(ensure_machine(err, machine))
                }
            };
        }

        // Probe a multi-system machine concurrently so an offline or secondary dual-boot target
        // does not pay one timeout per configured system. When a configured system answered
        // previously, give it a head start long enough for a healthy handshake so reconnections
        // never spawn redundant sibling probes, while falling through immediately on fast failure.
        let (ordered, has_remembered) = self.order_systems(machine, systems);
        let limit = time_to_answer("LEGION_TEST_SYSTEM_TIMEOUT_S", MULTI_SYSTEM_TIMEOUT);
        let per_system_timeout = match timeout_override {
            Some(total) => total.min(limit),
            None => limit,
        };
        let deadline = Instant::now() + per_system_timeout;

        let probe_cancel = cancel.child_token();
        let mut set: JoinSet<SystemProbeOutcome> = JoinSet::new();
        let mut failures: BTreeMap<usize, (String, ErrorBody)> = BTreeMap::new();
        let mut iter = ordered.into_iter().enumerate();

        if has_remembered && let Some((index, preferred)) = iter.next() {
            let fleet = self.clone();
            let machine_name = machine.to_owned();
            let task_cancel = probe_cancel.child_token();
            set.spawn(async move {
                let res = fleet
                    .open_one_system(&machine_name, &preferred, per_system_timeout, task_cancel)
                    .await;
                (index, preferred, res)
            });

            let head_start = REMEMBERED_SYSTEM_HEAD_START.min(per_system_timeout / 2);
            if let Ok(Some(joined)) = tokio::time::timeout(head_start, set.join_next()).await
                && let Ok((idx, sys, res)) = joined
            {
                match res {
                    Ok((session, worked_os)) => {
                        self.record_connection_state(machine, &session, &sys, worked_os);
                        return Ok((session, sys, worked_os));
                    }
                    Err(OpenError::Unsupported(err)) | Err(OpenError::Cancelled(err)) => {
                        return Err(ensure_machine(err, machine));
                    }
                    Err(OpenError::Unreachable { error, .. }) => {
                        failures.insert(idx, (sys.name, error));
                    }
                }
            }
        }

        let sibling_timeout = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(200).min(per_system_timeout));
        for (index, sys) in iter {
            let fleet = self.clone();
            let machine_name = machine.to_owned();
            let task_cancel = probe_cancel.child_token();
            set.spawn(async move {
                let res = fleet
                    .open_one_system(&machine_name, &sys, sibling_timeout, task_cancel)
                    .await;
                (index, sys, res)
            });
        }

        while let Some(joined) = set.join_next().await {
            let Ok((index, sys, res)) = joined else {
                continue;
            };
            match res {
                Ok((session, worked_os)) => {
                    probe_cancel.cancel();
                    self.record_connection_state(machine, &session, &sys, worked_os);
                    drain_probe_tasks(set);
                    return Ok((session, sys, worked_os));
                }
                Err(OpenError::Unsupported(err)) | Err(OpenError::Cancelled(err)) => {
                    probe_cancel.cancel();
                    drain_probe_tasks(set);
                    return Err(ensure_machine(err, machine));
                }
                Err(OpenError::Unreachable { error, .. }) => {
                    failures.insert(index, (sys.name, error));
                }
            }
        }

        if cancel.is_cancelled() {
            return Err(ErrorBody::new(
                ErrorCode::Cancelled,
                format!("Connecting to {machine} was cancelled."),
            )
            .with_machine(machine));
        }

        let mut ordered_failures: Vec<(String, ErrorBody)> = failures.into_values().collect();
        if ordered_failures.len() == 1
            && let Some((_, err)) = ordered_failures.pop()
        {
            return Err(ensure_machine(err, machine));
        }

        let summary = ordered_failures
            .iter()
            .map(|(name, err)| format!("{name}: {}", err.message))
            .collect::<Vec<_>>()
            .join("; ");
        let hints = ordered_failures
            .iter()
            .filter_map(|(name, err)| err.hint.as_deref().map(|h| format!("{name}: {h}")))
            .collect::<Vec<_>>()
            .join("; ");
        let mut combined = ErrorBody::new(
            ErrorCode::Unreachable,
            format!("None of {machine}'s systems answered ({summary})."),
        )
        .with_machine(machine);
        if !hints.is_empty() {
            combined = combined.with_hint(hints);
        }
        Err(combined)
    }

    async fn open_one_system(
        &self,
        machine: &str,
        sys: &ResolvedSystem,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(Session, Option<RemoteOs>), OpenError> {
        let reported_system = sys.explicit.then(|| sys.name.clone());
        match &sys.transport {
            Transport::Command { argv } => {
                let pipe = Pipe::spawn_command(argv, Subcommand::Rpc).map_err(|err| {
                    OpenError::Unreachable {
                        error: err.with_machine(machine),
                        retry_other_os: false,
                    }
                })?;
                let session =
                    session::open_pipe(pipe, machine, reported_system, timeout, cancel).await?;
                Ok((session, None))
            }
            Transport::Ssh {
                target,
                program,
                os,
            } => {
                let attempts: Vec<RemoteOs> = match *os {
                    Some(hinted) => vec![hinted],
                    None => {
                        let first = self
                            .inner
                            .state
                            .last_os(machine, &sys.name)
                            .unwrap_or_else(|| default_first_os(program.as_deref()));
                        vec![first, first.other()]
                    }
                };
                let mut last_err = None;
                for (index, candidate_os) in attempts.iter().copied().enumerate() {
                    // On the heap, since it may hold two sessions that are opening at once, and the
                    // main thread has 1 MiB of stack on Windows.
                    let opened = Box::pin(self.open_over_ssh(
                        machine,
                        sys,
                        target,
                        program.as_deref(),
                        candidate_os,
                        timeout,
                        &cancel,
                    ));
                    match opened.await {
                        Ok(session) => {
                            let learned_os = if session.info().hello.os == "windows" {
                                RemoteOs::Windows
                            } else {
                                candidate_os
                            };
                            return Ok((session, Some(learned_os)));
                        }
                        Err(err @ OpenError::Unsupported(_))
                        | Err(err @ OpenError::Cancelled(_)) => return Err(err),
                        Err(OpenError::Unreachable {
                            error,
                            retry_other_os,
                        }) => {
                            let has_more = index + 1 < attempts.len();
                            if !retry_other_os || !has_more {
                                return Err(OpenError::Unreachable {
                                    error,
                                    retry_other_os,
                                });
                            }
                            last_err = Some(error);
                        }
                    }
                }
                Err(OpenError::Unreachable {
                    error: last_err.unwrap_or_else(|| {
                        ErrorBody::new(
                            ErrorCode::Unreachable,
                            format!("Could not reach {machine} over ssh."),
                        )
                        .with_machine(machine)
                    }),
                    retry_other_os: false,
                })
            }
        }
    }

    /// Opens a session on `target` as `os` within `timeout`: over the connection another process
    /// left behind if there is one and it answers, or else over a new one.
    #[allow(clippy::too_many_arguments)]
    async fn open_over_ssh(
        &self,
        machine: &str,
        sys: &ResolvedSystem,
        target: &str,
        program: Option<&str>,
        os: RemoteOs,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Session, OpenError> {
        let mut shared = match ssh_args_for(target, os, Subcommand::Rpc, program, timeout) {
            Ok(args) => {
                let plan = self.shared(target, &args, Subcommand::Rpc, timeout);
                unless_cancelled(cancel, machine, plan)
                    .await
                    .map_err(OpenError::Cancelled)?
            }
            // Said when it is spawned.
            Err(_) => None,
        };
        // Only now, since a command in the configuration can take its time and runs again for the
        // connection, which must not have less of it than without the question.
        let deadline = Instant::now() + timeout;
        let open = async |shared: Option<&Shared>| {
            let limit = deadline.saturating_duration_since(Instant::now());
            let pipe = ssh_args_for(target, os, Subcommand::Rpc, program, limit)
                .and_then(|args| Pipe::spawn_ssh_over(args, shared))
                .map_err(|err| OpenError::Unreachable {
                    error: err.with_machine(machine),
                    retry_other_os: false,
                })?;
            let system = sys.explicit.then(|| sys.name.clone());
            session::open_pipe(pipe, machine, system, limit, cancel.clone()).await
        };
        if let Some(found) = shared.take_if(|shared| shared.was_there()) {
            let reached = |opened: &Result<Session, OpenError>| {
                !matches!(opened, Err(OpenError::Unreachable { .. }))
            };
            let first = found.first(
                Box::pin(open(Some(&found))),
                Box::pin(open(None)),
                timeout,
                reached,
            );
            // Who is cancelled learned nothing about the connection, so that must not count as an
            // answer to either of them.
            let first = unless_cancelled(cancel, machine, Box::pin(first))
                .await
                .map_err(OpenError::Cancelled)?;
            let (opened, failed) = match first {
                First::Reused(opened) => return opened,
                First::Fresh(opened, failed) => (Some(opened), failed.filter(ended_there)),
                First::Dead(failed) if ended_there(&failed) => {
                    (Some(Box::pin(open(None)).await), Some(failed))
                }
                First::Dead(_) => (None, None),
            };
            // A connection over which something ended on the machine is good unless a new one gets
            // further, since a login can know more than the one before. If it were given up, each
            // call would leave one more behind.
            if failed.is_some() && matches!(opened, Some(Err(_))) {
                found.keep();
            } else {
                // Nothing but a greeting was sent over it, so a new one may be asked.
                shared = found.retire();
            }
            if let Some(opened) = opened {
                return match failed {
                    Some(failed) => what_counts(failed, opened),
                    None => opened,
                };
            }
        }
        Box::pin(open(shared.as_ref())).await
    }

    /// The connection `ssh` to `target` should share with other processes, if it may.
    async fn shared(
        &self,
        target: &str,
        args: &[String],
        subcommand: Subcommand,
        timeout: Duration,
    ) -> Option<Shared> {
        reuse::plan(
            &self.inner.config,
            &self.inner.state_dir,
            target,
            args,
            subcommand,
            timeout,
        )
        .await
    }

    fn record_connection_state(
        &self,
        machine: &str,
        session: &Session,
        sys: &ResolvedSystem,
        worked_os: Option<RemoteOs>,
    ) {
        let hello = &session.info().hello;
        self.inner.state.record_connection(
            machine,
            reported_from_hello(hello),
            sys.explicit.then_some(sys.name.as_str()),
            worked_os.map(|os| (sys.name.as_str(), os)),
        );
    }

    fn order_systems(
        &self,
        machine: &str,
        systems: &[ResolvedSystem],
    ) -> (Vec<ResolvedSystem>, bool) {
        let Some(last) = self.inner.state.last_system(machine) else {
            return (systems.to_vec(), false);
        };
        let Some(preferred) = systems.iter().find(|s| s.name == last) else {
            return (systems.to_vec(), false);
        };
        let mut ordered = Vec::with_capacity(systems.len());
        ordered.push(preferred.clone());
        for sys in systems {
            if sys.name != last {
                ordered.push(sys.clone());
            }
        }
        (ordered, true)
    }

    fn slot(&self, machine: &str) -> Arc<MachineSlot> {
        let mut map = self
            .inner
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let opts = self.inner.options;
        Arc::clone(map.entry(machine.to_owned()).or_insert_with(|| {
            Arc::new(MachineSlot {
                open_lock: tokio::sync::Mutex::new(()),
                current: Mutex::new(None),
                content_pipes: Arc::new(ContentPipePool::new(
                    opts.max_content_pipes_per_target,
                    opts.max_idle_content_pipes,
                    opts.idle_content_pipe_ttl,
                )),
            })
        }))
    }

    fn invalidate_if_same(&self, slot: &MachineSlot, session: &Arc<Session>) {
        let mut guard = slot
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(&live.session, session))
        {
            guard.take();
        }
    }

    async fn fan_out(&self, node: &Node, call: Call, machines: Vec<String>) -> RouteOutcome {
        let started = Instant::now();
        let here = node.name();
        let auth = match authorize_for_forward(node, &call) {
            Ok(auth) => auth,
            Err((principal, err)) => {
                let mut results = BTreeMap::new();
                for machine in machines {
                    node.record_audit_with_device(
                        machine.clone(),
                        principal.clone(),
                        call.door,
                        call.device.clone(),
                        call.tool.clone(),
                        &call.args,
                        started,
                        &Err(err.clone()),
                    )
                    .await;
                    results.insert(machine, Err(err.clone()));
                }
                return RouteOutcome::Many(results);
            }
        };

        let mut set = JoinSet::new();
        for machine in machines {
            let fleet = self.clone();
            let node = node.clone();
            let here = here.clone();
            let auth = auth.clone();
            let sub_call = Call {
                tool: call.tool.clone(),
                args: call.args.clone(),
                as_principal: call.as_principal.clone(),
                door: call.door,
                pinned: call.pinned.clone(),
                device: call.device.clone(),
                pairing_id: call.pairing_id.clone(),
                cancel: call.cancel.child_token(),
                events: call.events.for_machine(machine.as_str()),
                hops: call.hops,
                credential_expires: call.credential_expires,
                peer: call.peer.clone(),
                carried: call.carried.clone(),
            };
            set.spawn(async move {
                let outcome = if machine == here {
                    node.call(sub_call).await
                } else {
                    fleet
                        .call_remote_authorized(&node, &machine, sub_call, auth, started)
                        .await
                        .map_err(|err| ensure_machine(err, &machine))
                };
                (machine, outcome)
            });
        }

        let mut results = BTreeMap::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((machine, outcome)) = joined {
                results.insert(machine, outcome);
            }
        }
        RouteOutcome::Many(results)
    }
}

#[derive(Clone)]
enum ForwardAuth {
    /// Authorized by this node's own spec of the tool.
    Authorized { principal: String },
    /// Tool does not exist in this node's registry; check the target's reported effect before
    /// sending `call`, whoever calls: not even a `*` role may use a tool whose effect this version
    /// does not know.
    NeedsRemoteEffect {
        principal: String,
        policy: Arc<Policy>,
    },
}

impl ForwardAuth {
    fn principal(&self) -> &str {
        match self {
            ForwardAuth::Authorized { principal }
            | ForwardAuth::NeedsRemoteEffect { principal, .. } => principal,
        }
    }
}

/// Tools that mint or escalate permanent credentials and enforce local expiry checks on
/// [`Call::credential_expires`]. Because the JSON-RPC wire format does not carry
/// `credential_expires`, a forwarding node refuses to forward these calls whenever the caller
/// arrived with an expiring credential.
fn is_credential_minting_forward(tool: &str, args: &Value) -> bool {
    match tool {
        "device.invite" | "token.add" | "device.set" => true,
        "config.write" => match args.get("document").and_then(Value::as_str) {
            Some("devices.toml") => match args.get("content").and_then(Value::as_str) {
                Some(content) => match legion_core::config::parse::<
                    legion_tools::device::registry::DevicesFile,
                >(
                    std::path::Path::new("devices.toml"), content.as_bytes()
                ) {
                    // Allow tombstone-only `devices.toml` (no live entries, at least one
                    // tombstone) so a removal made with an expiring credential still reaches peers.
                    Ok(parsed) => !parsed.devices.is_empty() || parsed.removed.is_empty(),
                    Err(_) => true,
                },
                None => true,
            },
            Some("policy.toml") => true,
            Some(_) => false,
            None => true,
        },
        "fleet.sync" => match args.get("direction") {
            None => false,
            Some(Value::String(dir)) if dir == "status" => false,
            Some(_) => true,
        },
        _ => false,
    }
}

fn check_credential_minting_forward(
    here: &str,
    tool: &str,
    args: &Value,
    credential_expires: Option<jiff::Timestamp>,
) -> Result<(), ErrorBody> {
    let Some(limit) = credential_expires else {
        return Ok(());
    };
    if !is_credential_minting_forward(tool, args) {
        return Ok(());
    }
    Err(ErrorBody::new(
        ErrorCode::Denied,
        format!(
            "The credential this call came with expires at {}, so {here} refuses to forward {tool} to another machine.",
            limit.strftime("%Y-%m-%dT%H:%M:%SZ")
        ),
    )
    .with_hint(format!(
        "Credential expiry is not carried across remote hops; run {tool} directly on the target machine or with a non-expiring credential."
    ))
    .with_machine(here))
}

/// A paired device may create invites only on the machine it is connected to directly, so
/// `paired_by.device` is always known from the session context.
fn check_paired_device_invite_forward(
    node: &Node,
    here: &str,
    machine: &str,
    principal: &str,
    device: Option<&str>,
    pairing_id: Option<&str>,
    tool: &str,
) -> Result<(), ErrorBody> {
    if tool != "device.invite" {
        return Ok(());
    }
    let is_paired_device = pairing_id.is_some()
        || device.is_some()
        || node
            .config()
            .get::<Policy>()
            .ok()
            .is_some_and(|p| p.device_owner(principal).is_some())
        || principal.starts_with(legion_tools::device::registry::DEVICE_PRINCIPAL_PREFIX);
    if !is_paired_device {
        return Ok(());
    }
    Err(ErrorBody::new(
        ErrorCode::Denied,
        format!(
            "A paired device may create pairing invites only on the machine it is connected to directly, not forwarded from {here} to {machine}."
        ),
    )
    .with_hint(format!(
        "Connect directly to {machine} over SSH (for example using its endpoint from `device.endpoint`) and run `device.invite` there."
    ))
    .with_machine(here))
}

fn authorize_for_forward(
    node: &Node,
    call: &Call,
) -> Result<ForwardAuth, (Option<String>, ErrorBody)> {
    let here = node.name();
    let (policy, principal) = node
        .principal_of(call)
        .map_err(|(caller, err)| (caller, err.with_machine(&here)))?;
    authorize_principal_with_policy(node, &here, &policy, &principal, &call.tool)
        .map_err(|err| (Some(principal), err))
}

fn authorize_principal_for_tool(
    node: &Node,
    here: &str,
    principal: &str,
    tool: &str,
) -> Result<ForwardAuth, ErrorBody> {
    let policy = node
        .config()
        .get::<Policy>()
        .map_err(|err| ensure_machine(err, here))?;
    authorize_principal_with_policy(node, here, &policy, principal, tool)
}

fn authorize_principal_with_policy(
    node: &Node,
    here: &str,
    policy: &Arc<Policy>,
    principal: &str,
    tool_name: &str,
) -> Result<ForwardAuth, ErrorBody> {
    if let Some(tool) = node.registry().get(tool_name) {
        if let Err(err) = policy.authorize(principal, tool.spec(), node.paths()) {
            // A caller without `effect:exec` may still cancel a transfer job they started on the
            // target machine. Allow forwarding `job.cancel` when this node does not explicitly deny
            // `job.cancel` by name and allows `fs.transfer`; the target node verifies that the job
            // exists, has `kind: "transfer"`, and belongs to `principal`.
            let may_cancel_own_transfer = tool_name == "job.cancel"
                && !policy.is_denied_by_name(principal, tool_name)
                && policy
                    .authorize_name(principal, "fs.transfer", Some(Effect::Write), node.paths())
                    .is_ok();
            if !may_cancel_own_transfer {
                return Err(err.with_machine(here));
            }
        }
        return Ok(ForwardAuth::Authorized {
            principal: principal.to_owned(),
        });
    }
    // Tool exists only on the target (or does not exist).
    if let Err(denied) = policy.authorize_name(principal, tool_name, None, node.paths())
        && !policy.could_allow_with_remote_effect(principal, tool_name)
    {
        return Err(denied.with_machine(here));
    }
    Ok(ForwardAuth::NeedsRemoteEffect {
        principal: principal.to_owned(),
        policy: Arc::clone(policy),
    })
}

fn authorize_pipe_open(
    node: &Node,
    here: &str,
    principal: &str,
    required: &[(&str, Option<Effect>)],
) -> Result<(), ErrorBody> {
    let policy = node
        .config()
        .get::<Policy>()
        .map_err(|err| ensure_machine(err, here))?;
    for &(tool, effect) in required {
        policy
            .authorize_name(principal, tool, effect, node.paths())
            .map_err(|err| err.with_machine(here))?;
    }
    Ok(())
}

impl Drop for PoolInner {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.shutdown.cancel();
        let slots: Vec<Arc<MachineSlot>> = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain()
            .map(|(_, slot)| slot)
            .collect();
        for slot in slots {
            drop(slot.content_pipes.drain_all_idle());
            let live = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            drop(live);
        }
    }
}

impl Router for Fleet {
    fn call<'a>(
        &'a self,
        node: &'a Node,
        call: Call,
        on: Option<Target>,
    ) -> BoxFuture<'a, RouteOutcome> {
        Box::pin(async move {
            match on {
                None => RouteOutcome::One(node.call(call).await),
                Some(Target::One(machine)) => {
                    RouteOutcome::One(self.call_machine(node, &machine, call).await)
                }
                Some(Target::All) => {
                    let here = node.name();
                    let fleet_file = match node.config().get::<FleetFile>() {
                        Ok(file) => file,
                        Err(err) => return RouteOutcome::One(Err(ensure_machine(err, &here))),
                    };
                    let mut names = Vec::with_capacity(fleet_file.machines.len() + 1);
                    names.push(here.clone());
                    for name in fleet_file.machines.keys() {
                        if name != &here {
                            names.push(name.clone());
                        }
                    }
                    self.fan_out(node, call, names).await
                }
                Some(Target::Many(names)) => {
                    let mut seen = HashSet::new();
                    let mut unique: Vec<String> = names
                        .into_iter()
                        .filter(|name| seen.insert(name.clone()))
                        .collect();
                    if unique.len() == 1 {
                        let machine = unique.pop().unwrap_or_default();
                        RouteOutcome::One(self.call_machine(node, &machine, call).await)
                    } else {
                        self.fan_out(node, call, unique).await
                    }
                }
            }
        })
    }

    fn effects<'a>(
        &'a self,
        node: &'a Node,
        tool: &'a str,
        on: Option<&'a Target>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<MachineEffects, ErrorBody>> {
        Box::pin(async move {
            let here = node.name();
            let machines = match on {
                None => vec![here.clone()],
                Some(Target::One(machine)) => vec![machine.clone()],
                Some(Target::Many(names)) => {
                    let mut seen = HashSet::new();
                    names
                        .iter()
                        .filter(|name| seen.insert(name.as_str()))
                        .cloned()
                        .collect()
                }
                Some(Target::All) => {
                    let fleet_file = node
                        .config()
                        .get::<FleetFile>()
                        .map_err(|err| ensure_machine(err, &here))?;
                    let mut names = vec![here.clone()];
                    names.extend(
                        fleet_file
                            .machines
                            .keys()
                            .filter(|name| **name != here)
                            .cloned(),
                    );
                    names
                }
            };
            // A built-in tool is authorised by this node's own spec wherever it runs; any other
            // tool that runs elsewhere, by the effect the target reports for it.
            let built_in = node.registry().get(tool).map(|tool| tool.effect());
            let mut effects = Vec::with_capacity(machines.len());
            for machine in machines {
                let effect = if machine == here {
                    Some(node.spec(tool)?.effect)
                } else if built_in.is_some() {
                    built_in
                } else {
                    self.remote_effect(node, &here, &machine, tool, cancel.clone())
                        .await?
                };
                effects.push((machine, effect));
            }
            Ok(effects)
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.close())
    }

    fn open_content<'a>(
        &'a self,
        node: &'a Node,
        req: ContentRequest,
    ) -> BoxFuture<'a, Result<OpenedContent, ContentError>> {
        Box::pin(async move {
            let here = node.name();
            match req.machine.as_deref() {
                None => open_local_content(node, &req).await,
                Some(machine) if machine == here => open_local_content(node, &req).await,
                Some(machine) => {
                    let started = Instant::now();
                    let args = json!({
                        "path": req.path,
                        "offset": req.offset,
                        "length": req.length,
                    });
                    let outcome = self.open_remote_content(node, &here, machine, &req).await;
                    if req.audit {
                        let audit_result = match &outcome {
                            Ok(_) => Ok(Value::Null),
                            Err(ContentError::OutOfRange { size }) => Err(ErrorBody::new(
                                ErrorCode::Conflict,
                                format!(
                                    "{} on {machine} cannot be read at byte {}: there are {size} bytes.",
                                    req.path, req.offset
                                ),
                            )),
                            Err(ContentError::Busy { error, .. } | ContentError::Error(error)) => {
                                Err(error.clone())
                            }
                        };
                        node.record_audit(
                            machine.to_owned(),
                            Some(req.principal.clone()),
                            req.door,
                            "content.read".to_owned(),
                            &args,
                            started,
                            &audit_result,
                        )
                        .await;
                    }
                    outcome
                }
            }
        })
    }
}

const REMOTE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
const REMOTE_MAX_REPLY_LINE: usize = 1024 * 1024;
const REMOTE_MAX_DONE_LINE: usize = 256;
const REMOTE_MAX_NOISE_LINES: usize = 64;
const REMOTE_MAX_NOISE_BYTES: usize = 64 * 1024;
const REMOTE_STREAM_BUF: usize = 256 * 1024;

struct ActiveRemotePipe {
    stdin: tokio::process::ChildStdin,
    reader: tokio::io::BufReader<crate::connector::PipeReader>,
    handle: crate::connector::PipeHandle,
    stderr: Arc<crate::connector::StderrTail>,
    systems_fingerprint: Vec<ResolvedSystem>,
    _permit: ContentPipePermit,
}

struct OpenedRemoteWindow {
    ready: crate::stream::GetReady,
    mtime: legion_xfer::Timestamp,
    keep_open: bool,
    pipe: ActiveRemotePipe,
}

type FetchWindowFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<Vec<u8>>> + Send>>;

enum WindowReadState {
    Fetching(FetchWindowFuture),
    Buffered { data: Vec<u8>, pos: usize },
    Idle,
    Finished,
}

struct RemoteWindowContinuation {
    fleet: Fleet,
    node: Node,
    here: String,
    machine: String,
    slot: Arc<MachineSlot>,
    systems_fingerprint: Vec<ResolvedSystem>,
    holder: String,
    principal: String,
    path: String,
    next_offset: u64,
    next_window_bytes: u64,
    expected_size: u64,
    expected_mtime: legion_xfer::Timestamp,
    expected_file_id: Option<u64>,
}

/// Bounded-window reader over pooled remote `keep_open` `legion stream` pipes.
///
/// Each window is drained into memory and its pipe is returned to the pool immediately after the
/// window's `{"done": true}` trailer, so a stalled or slow HTTP client holds zero remote pipes
/// between windows.
struct RemoteWindowedReader {
    state: WindowReadState,
    remaining: u64,
    continuation: Option<RemoteWindowContinuation>,
    cancel: CancellationToken,
}

impl tokio::io::AsyncRead for RemoteWindowedReader {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.cancel.is_cancelled() {
            this.state = WindowReadState::Finished;
            this.remaining = 0;
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "content stream was cancelled",
            )));
        }
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }

        loop {
            match &mut this.state {
                WindowReadState::Finished => return std::task::Poll::Ready(Ok(())),
                WindowReadState::Buffered { data, pos } => {
                    if *pos >= data.len() {
                        this.state = WindowReadState::Idle;
                        continue;
                    }
                    let take = (data.len() - *pos).min(buf.remaining());
                    buf.put_slice(&data[*pos..*pos + take]);
                    *pos += take;
                    this.remaining = this.remaining.saturating_sub(take as u64);
                    if *pos >= data.len() {
                        this.state = if this.remaining == 0 {
                            WindowReadState::Finished
                        } else {
                            WindowReadState::Idle
                        };
                    }
                    return std::task::Poll::Ready(Ok(()));
                }
                WindowReadState::Fetching(fut) => match fut.as_mut().poll(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(Err(err)) => {
                        this.state = WindowReadState::Finished;
                        this.remaining = 0;
                        return std::task::Poll::Ready(Err(err));
                    }
                    std::task::Poll::Ready(Ok(data)) => {
                        if data.is_empty() {
                            this.state = if this.remaining == 0 {
                                WindowReadState::Finished
                            } else {
                                WindowReadState::Idle
                            };
                        } else {
                            this.state = WindowReadState::Buffered { data, pos: 0 };
                        }
                    }
                },
                WindowReadState::Idle => {
                    if this.remaining == 0 {
                        this.state = WindowReadState::Finished;
                        return std::task::Poll::Ready(Ok(()));
                    }
                    let Some(cont) = this.continuation.as_mut() else {
                        this.state = WindowReadState::Finished;
                        this.remaining = 0;
                        return std::task::Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "remote content stream ended before delivering all bytes",
                        )));
                    };
                    let want = this.remaining.min(cont.next_window_bytes);
                    let offset = cont.next_offset;
                    cont.next_offset = cont.next_offset.saturating_add(want);
                    cont.next_window_bytes = cont
                        .next_window_bytes
                        .saturating_mul(2)
                        .min(MAX_REMOTE_CONTENT_WINDOW);

                    let fleet = cont.fleet.clone();
                    let node = cont.node.clone();
                    let here = cont.here.clone();
                    let machine = cont.machine.clone();
                    let slot = Arc::clone(&cont.slot);
                    let systems_fingerprint = cont.systems_fingerprint.clone();
                    let holder = cont.holder.clone();
                    let principal = cont.principal.clone();
                    let path = cont.path.clone();
                    let expected_size = cont.expected_size;
                    let expected_mtime = cont.expected_mtime;
                    let expected_file_id = cont.expected_file_id;
                    let cancel = this.cancel.clone();

                    this.state = WindowReadState::Fetching(Box::pin(async move {
                        let opened = fleet
                            .open_remote_window(
                                node.config(),
                                &here,
                                &machine,
                                &slot,
                                &systems_fingerprint,
                                &holder,
                                &principal,
                                &path,
                                offset,
                                Some(want),
                                &cancel,
                            )
                            .await
                            .map_err(content_error_to_io)?;
                        if opened.ready.size != expected_size
                            || opened.mtime != expected_mtime
                            || opened.ready.file_id != expected_file_id
                        {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "file changed on remote node while streaming",
                            ));
                        }
                        let expected_len = opened.ready.length;
                        drain_window_and_recycle(
                            opened.pipe,
                            slot,
                            opened.keep_open,
                            expected_len,
                            cancel,
                        )
                        .await
                    }));
                }
            }
        }
    }
}

fn content_error_to_io(err: ContentError) -> std::io::Error {
    match err {
        ContentError::OutOfRange { size } => std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("remote file shrank to {size} bytes while streaming"),
        ),
        ContentError::Busy { error, .. } => {
            std::io::Error::new(std::io::ErrorKind::WouldBlock, error.message)
        }
        ContentError::Error(body) => match body.code {
            ErrorCode::Denied => {
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, body.message)
            }
            ErrorCode::Cancelled => {
                std::io::Error::new(std::io::ErrorKind::Interrupted, body.message)
            }
            ErrorCode::Timeout => std::io::Error::new(std::io::ErrorKind::TimedOut, body.message),
            _ => std::io::Error::other(body.message),
        },
    }
}

async fn drain_window_and_recycle(
    mut pipe: ActiveRemotePipe,
    slot: Arc<MachineSlot>,
    keep_open: bool,
    expected_len: u64,
    cancel: CancellationToken,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncBufReadExt;

    let cap = usize::try_from(expected_len).unwrap_or(0);
    let mut data = Vec::with_capacity(cap);
    let mut remaining = expected_len;

    while remaining > 0 {
        let avail = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "content stream was cancelled",
                ));
            }
            res = pipe.reader.fill_buf() => res?,
        };
        if avail.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("remote content stream ended with {remaining} bytes remaining"),
            ));
        }
        let take = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(avail.len());
        data.extend_from_slice(&avail[..take]);
        pipe.reader.consume(take);
        remaining -= take as u64;
    }

    if keep_open {
        let mut trailer = Vec::with_capacity(32);
        loop {
            let avail = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "content stream was cancelled",
                    ));
                }
                res = pipe.reader.fill_buf() => res?,
            };
            if avail.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "remote content stream closed before done frame",
                ));
            }
            if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if trailer.len() + take > REMOTE_MAX_DONE_LINE {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "remote content stream sent extra data instead of done frame",
                    ));
                }
                trailer.extend_from_slice(&avail[..take]);
                pipe.reader.consume(take);
                if !is_done_frame(&trailer) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "remote content stream sent an invalid done frame",
                    ));
                }
                break;
            }
            let n = avail.len();
            if trailer.len() + n > REMOTE_MAX_DONE_LINE {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "remote content stream sent extra bytes past declared length",
                ));
            }
            trailer.extend_from_slice(avail);
            pipe.reader.consume(n);
        }
        // Return the healthy keep_open pipe to the idle pool before releasing the active permit.
        let ActiveRemotePipe {
            stdin,
            reader,
            handle,
            stderr,
            systems_fingerprint,
            _permit,
        } = pipe;
        slot.content_pipes.return_idle(IdleContentPipe {
            stdin,
            reader,
            handle,
            stderr,
            systems_fingerprint,
            last_used: Instant::now(),
        });
        drop(_permit);
    } else {
        let avail = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "content stream was cancelled",
                ));
            }
            res = pipe.reader.fill_buf() => res?,
        };
        if !avail.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "remote content stream sent extra bytes past declared length",
            ));
        }
        drop(pipe);
    }

    Ok(data)
}

impl Fleet {
    async fn open_remote_content(
        &self,
        node: &Node,
        here: &str,
        machine: &str,
        req: &ContentRequest,
    ) -> Result<OpenedContent, ContentError> {
        // Authorise on this node first (every node a forwarded read crosses must allow fs.read).
        let policy = node
            .config()
            .get::<Policy>()
            .map_err(|err| ContentError::Error(ensure_machine(err, here)))?;
        policy
            .authorize_name(&req.principal, "fs.read", Some(Effect::Read), node.paths())
            .map_err(|err| ContentError::Error(err.with_machine(here)))?;

        let fleet_file = node
            .config()
            .get::<FleetFile>()
            .map_err(|err| ContentError::Error(ensure_machine(err, here)))?;
        let entry = lookup_machine(&fleet_file, machine, here).map_err(ContentError::Error)?;
        let systems_fingerprint = entry.resolved_systems();
        let slot = self.slot(machine);
        self.ensure_idle_reaper();

        let holder = req.holder.as_deref().unwrap_or(&req.principal);
        let first_window_len = req.length.map_or(INITIAL_REMOTE_CONTENT_WINDOW, |n| {
            n.min(MAX_REMOTE_CONTENT_WINDOW)
        });
        let opened = self
            .open_remote_window(
                node.config(),
                here,
                machine,
                &slot,
                &systems_fingerprint,
                holder,
                &req.principal,
                &req.path,
                req.offset,
                Some(first_window_len),
                &req.cancel,
            )
            .await?;

        let ready = opened.ready;
        let mtime = opened.mtime;
        let keep_open = opened.keep_open;

        // Zero-length probe (HEAD, If-Range, POST /v1/content, or empty file): validate the
        // trailer/EOF immediately so the warm keep_open pipe returns to the pool right away.
        if ready.length == 0 {
            let drain_res = tokio::time::timeout(
                REMOTE_HANDSHAKE_TIMEOUT,
                drain_window_and_recycle(
                    opened.pipe,
                    Arc::clone(&slot),
                    keep_open,
                    0,
                    req.cancel.clone(),
                ),
            )
            .await;
            match drain_res {
                Ok(Ok(_)) => {
                    return Ok(OpenedContent {
                        size: ready.size,
                        offset: ready.offset,
                        length: 0,
                        mtime_secs: mtime.secs,
                        mtime_nanos: mtime.nanos,
                        file_id: ready.file_id,
                        reader: Box::new(tokio::io::empty()),
                    });
                }
                Ok(Err(err)) => {
                    return Err(ContentError::Error(
                        ErrorBody::new(
                            ErrorCode::Failed,
                            format!("{machine} failed to finish a zero-length stream get: {err}."),
                        )
                        .with_machine(machine),
                    ));
                }
                Err(_) => {
                    return Err(ContentError::Error(
                        ErrorBody::new(
                            ErrorCode::Timeout,
                            format!(
                                "Timed out waiting for {machine} to finish a zero-length stream get."
                            ),
                        )
                        .with_machine(machine),
                    ));
                }
            }
        }

        let total_available = ready.size - ready.offset;
        let total_length = req
            .length
            .map_or(total_available, |n| n.min(total_available));

        let continuation = (ready.length < total_length).then(|| RemoteWindowContinuation {
            fleet: self.clone(),
            node: node.clone(),
            here: here.to_owned(),
            machine: machine.to_owned(),
            slot: Arc::clone(&slot),
            systems_fingerprint,
            holder: holder.to_owned(),
            principal: req.principal.clone(),
            path: req.path.clone(),
            next_offset: ready.offset.saturating_add(ready.length),
            next_window_bytes: first_window_len
                .saturating_mul(2)
                .min(MAX_REMOTE_CONTENT_WINDOW),
            expected_size: ready.size,
            expected_mtime: mtime,
            expected_file_id: ready.file_id,
        });

        let first_len = ready.length;
        let first_pipe = opened.pipe;
        let first_slot = Arc::clone(&slot);
        let first_cancel = req.cancel.clone();
        let first_fut: FetchWindowFuture = Box::pin(async move {
            drain_window_and_recycle(first_pipe, first_slot, keep_open, first_len, first_cancel)
                .await
        });

        Ok(OpenedContent {
            size: ready.size,
            offset: ready.offset,
            length: total_length,
            mtime_secs: mtime.secs,
            mtime_nanos: mtime.nanos,
            file_id: ready.file_id,
            reader: Box::new(RemoteWindowedReader {
                state: WindowReadState::Fetching(first_fut),
                remaining: total_length,
                continuation,
                cancel: req.cancel.clone(),
            }),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_remote_window(
        &self,
        config: &ConfigStore,
        here: &str,
        machine: &str,
        slot: &Arc<MachineSlot>,
        systems_fingerprint: &[ResolvedSystem],
        holder: &str,
        principal: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<OpenedRemoteWindow, ContentError> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let mut header = json!({
            "protocol": crate::stream::STREAM_PROTOCOL,
            "op": "get",
            "path": path,
            "offset": offset,
            "as": principal,
            "keep_open": true,
        });
        if let Some(len) = length {
            header["length"] = json!(len);
        }
        let mut line = header.to_string().into_bytes();
        line.push(b'\n');

        let mut tried_fresh = false;
        loop {
            let permit = slot
                .content_pipes
                .acquire(
                    holder,
                    machine,
                    self.inner.options.content_pipe_acquire_timeout,
                    cancel,
                )
                .await?;

            let (mut stdin, mut reader, handle, stderr, reused) =
                if let Some(idle) = slot.content_pipes.pop_idle(systems_fingerprint) {
                    (idle.stdin, idle.reader, idle.handle, idle.stderr, true)
                } else {
                    tried_fresh = true;
                    let pipe = self
                        .spawn_content_pipe(config, here, machine, cancel.clone())
                        .await
                        .map_err(ContentError::Error)?;
                    let stderr = pipe.stderr_tail().clone();
                    let (stdin, stdout, handle) = pipe.into_parts();
                    (
                        stdin,
                        BufReader::with_capacity(REMOTE_STREAM_BUF, stdout),
                        handle,
                        stderr,
                        false,
                    )
                };

            enum HandshakeFailure {
                BrokenPipe(ContentError),
                ProtocolError(ContentError),
            }

            let handshake = async {
                stdin.write_all(&line).await.map_err(|err| {
                    HandshakeFailure::BrokenPipe(ContentError::Error(
                        ErrorBody::new(
                            ErrorCode::Unreachable,
                            format!("Could not send stream get header to {machine}: {err}."),
                        )
                        .with_machine(machine),
                    ))
                })?;
                stdin.flush().await.map_err(|err| {
                    HandshakeFailure::BrokenPipe(ContentError::Error(
                        ErrorBody::new(
                            ErrorCode::Unreachable,
                            format!("Could not flush stream get header to {machine}: {err}."),
                        )
                        .with_machine(machine),
                    ))
                })?;

                let mut greeted = reused;
                let mut noise_lines = 0usize;
                let mut noise_bytes = 0usize;
                let mut reply_buf = Vec::new();
                loop {
                    reply_buf.clear();
                    let mut total = 0usize;
                    loop {
                        let available = reader.fill_buf().await.map_err(|err| {
                            HandshakeFailure::BrokenPipe(ContentError::Error(
                                ErrorBody::new(
                                    ErrorCode::Unreachable,
                                    format!("Reading stream reply from {machine} failed: {err}."),
                                )
                                .with_machine(machine),
                            ))
                        })?;
                        if available.is_empty() {
                            break;
                        }
                        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                            let take = pos + 1;
                            if total + take > REMOTE_MAX_REPLY_LINE {
                                return Err(HandshakeFailure::ProtocolError(ContentError::Error(
                                    ErrorBody::new(
                                        ErrorCode::Failed,
                                        format!("{machine} sent an oversized stream reply line."),
                                    )
                                    .with_machine(machine),
                                )));
                            }
                            reply_buf.extend_from_slice(&available[..take]);
                            reader.consume(take);
                            total += take;
                            break;
                        }
                        let n = available.len();
                        if total + n > REMOTE_MAX_REPLY_LINE {
                            return Err(HandshakeFailure::ProtocolError(ContentError::Error(
                                ErrorBody::new(
                                    ErrorCode::Failed,
                                    format!("{machine} sent an oversized stream reply line."),
                                )
                                .with_machine(machine),
                            )));
                        }
                        reply_buf.extend_from_slice(available);
                        reader.consume(n);
                        total += n;
                    }
                    if total == 0 {
                        let mut err = ErrorBody::new(
                            ErrorCode::Unreachable,
                            format!("The stream to {machine} closed before answering."),
                        )
                        .with_machine(machine);
                        let text = stderr.text();
                        if !text.is_empty() {
                            err = err.with_hint(format!("Remote stderr: {text}"));
                        }
                        return Err(HandshakeFailure::BrokenPipe(ContentError::Error(err)));
                    }

                    if let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(&reply_buf) {
                        if !greeted {
                            if let Some(spoken) = fields.get("protocol") {
                                if spoken.as_u64()
                                    != Some(u64::from(crate::stream::STREAM_PROTOCOL))
                                {
                                    return Err(HandshakeFailure::ProtocolError(
                                        ContentError::Error(
                                            ErrorBody::new(
                                                ErrorCode::Unsupported,
                                                format!(
                                                    "{machine} speaks stream protocol {spoken}, and this node speaks stream protocol {}.",
                                                    crate::stream::STREAM_PROTOCOL
                                                ),
                                            )
                                            .with_hint(
                                                "Update legion on whichever machine is older.",
                                            )
                                            .with_machine(machine),
                                        ),
                                    ));
                                }
                                greeted = true;
                                continue;
                            }
                        } else if fields.len() == 1
                            && fields.get("busy") == Some(&Value::Bool(true))
                        {
                            continue;
                        } else {
                            if let Some(err_val) = fields.get("error")
                                && let Ok(body) =
                                    serde_json::from_value::<ErrorBody>(err_val.clone())
                            {
                                if body.code == ErrorCode::Conflict
                                    && let Some(actual) = body
                                        .details
                                        .as_ref()
                                        .and_then(|d| d.get("actual"))
                                        .and_then(Value::as_u64)
                                    && body
                                        .details
                                        .as_ref()
                                        .and_then(|d| d.get("requested"))
                                        .is_some()
                                {
                                    return Err(HandshakeFailure::ProtocolError(
                                        ContentError::OutOfRange { size: actual },
                                    ));
                                }
                                return Err(HandshakeFailure::ProtocolError(ContentError::Error(
                                    body.with_machine(machine),
                                )));
                            }
                            if let Ok(ready) = serde_json::from_value::<crate::stream::GetReady>(
                                Value::Object(fields),
                            ) {
                                return Ok(ready);
                            }
                            return Err(HandshakeFailure::ProtocolError(ContentError::Error(
                                ErrorBody::new(
                                    ErrorCode::Failed,
                                    format!(
                                        "{machine} answered stream get with an unexpected line."
                                    ),
                                )
                                .with_machine(machine),
                            )));
                        }
                    }
                    if greeted {
                        return Err(HandshakeFailure::ProtocolError(ContentError::Error(
                            ErrorBody::new(
                                ErrorCode::Failed,
                                format!("{machine} answered stream get with non-JSON output."),
                            )
                            .with_machine(machine),
                        )));
                    }
                    noise_lines += 1;
                    noise_bytes += reply_buf.len();
                    if noise_lines > REMOTE_MAX_NOISE_LINES || noise_bytes > REMOTE_MAX_NOISE_BYTES
                    {
                        return Err(HandshakeFailure::ProtocolError(ContentError::Error(
                            ErrorBody::new(
                                ErrorCode::Unreachable,
                                format!(
                                    "{machine} sent too much non-protocol output before starting legion stream."
                                ),
                            )
                            .with_machine(machine),
                        )));
                    }
                }
            };

            let ready = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    drop(stdin);
                    drop(reader);
                    handle.close(Duration::from_secs(1)).await;
                    return Err(ContentError::Error(
                        ErrorBody::new(
                            ErrorCode::Cancelled,
                            format!("Opening content on {machine} was cancelled."),
                        )
                        .with_machine(machine),
                    ));
                }
                res = tokio::time::timeout(REMOTE_HANDSHAKE_TIMEOUT, handshake) => match res {
                    Ok(Ok(ready)) => ready,
                    Ok(Err(HandshakeFailure::BrokenPipe(err))) => {
                        drop(stdin);
                        drop(reader);
                        handle.close(Duration::from_secs(1)).await;
                        drop(permit);
                        if reused && !tried_fresh {
                            continue;
                        }
                        return Err(err);
                    }
                    Ok(Err(HandshakeFailure::ProtocolError(err))) => {
                        if reused && matches!(err, ContentError::OutOfRange { .. }) {
                            // Keep-open pipe stays healthy after a pre-body range error.
                            slot.content_pipes.return_idle(IdleContentPipe {
                                stdin,
                                reader,
                                handle,
                                stderr,
                                systems_fingerprint: systems_fingerprint.to_vec(),
                                last_used: Instant::now(),
                            });
                        } else {
                            drop(stdin);
                            drop(reader);
                            handle.close(Duration::from_secs(1)).await;
                        }
                        return Err(err);
                    }
                    Err(_) => {
                        drop(stdin);
                        drop(reader);
                        handle.close(Duration::from_secs(1)).await;
                        return Err(ContentError::Error(
                            ErrorBody::new(
                                ErrorCode::Timeout,
                                format!("Timed out waiting for {machine} to answer stream get."),
                            )
                            .with_machine(machine),
                        ));
                    }
                }
            };

            let Some(mtime) = ready.mtime else {
                drop(stdin);
                drop(reader);
                handle.close(Duration::from_secs(1)).await;
                return Err(ContentError::Error(
                    ErrorBody::new(
                        ErrorCode::Unsupported,
                        format!(
                            "{machine} answered stream get without modification time (older legion version)."
                        ),
                    )
                    .with_hint(
                        "Update legion on that machine so it supports random-access content reads.",
                    )
                    .with_machine(machine),
                ));
            };

            if let Err(err) = validate_remote_get_ready(machine, offset, length, &ready) {
                drop(stdin);
                drop(reader);
                handle.close(Duration::from_secs(1)).await;
                return Err(ContentError::Error(err));
            }

            let keep_open = ready.keep_open == Some(true);
            return Ok(OpenedRemoteWindow {
                ready,
                mtime,
                keep_open,
                pipe: ActiveRemotePipe {
                    stdin,
                    reader,
                    handle,
                    stderr,
                    systems_fingerprint: systems_fingerprint.to_vec(),
                    _permit: permit,
                },
            });
        }
    }
}

fn validate_remote_get_ready(
    machine: &str,
    req_offset: u64,
    req_length: Option<u64>,
    ready: &crate::stream::GetReady,
) -> Result<(), ErrorBody> {
    if ready.offset != req_offset || ready.offset > ready.size {
        return Err(ErrorBody::new(
            ErrorCode::Failed,
            format!("{machine} answered stream get with an invalid offset."),
        )
        .with_machine(machine));
    }
    let available = ready.size - ready.offset;
    let expected_len = req_length.map_or(available, |n| n.min(available));
    if ready.length != expected_len {
        return Err(ErrorBody::new(
            ErrorCode::Failed,
            format!("{machine} answered stream get with an unexpected byte length."),
        )
        .with_machine(machine));
    }
    if ready.length > 0 {
        let valid_end = ready
            .offset
            .checked_add(ready.length)
            .and_then(|s| s.checked_sub(1))
            .is_some_and(|end| end < ready.size);
        if !valid_end {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{machine} answered stream get with an overflowing byte range."),
            )
            .with_machine(machine));
        }
    }
    Ok(())
}

fn is_done_frame(line: &[u8]) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(line) else {
        return false;
    };
    map.len() == 1 && map.get("done") == Some(&Value::Bool(true))
}

impl Fleet {
    /// The effect a tool that is not built in has on another machine, as the target reports it:
    /// `None` when the target does not report the tool, or is reached through a relay, whose
    /// final target's tools this node cannot ask for.
    async fn remote_effect(
        &self,
        node: &Node,
        here: &str,
        machine: &str,
        tool: &str,
        cancel: CancellationToken,
    ) -> Result<Option<Effect>, ErrorBody> {
        let fleet_file = node
            .config()
            .get::<FleetFile>()
            .map_err(|err| ensure_machine(err, here))?;
        let (direct_machine, direct_entry, relayed) = resolve_route(&fleet_file, machine, here)?;
        if relayed {
            return Ok(None);
        }
        self.query_remote_effect(direct_machine, direct_entry, tool, cancel)
            .await
    }
}

/// Whether `ssh` got to the machine, but what it ran there ended, as where `legion` is not
/// installed or the machine runs another system than was thought.
fn ended_there<T>(opened: &Result<T, OpenError>) -> bool {
    matches!(
        opened,
        Err(OpenError::Unreachable {
            retry_other_os: true,
            ..
        })
    )
}

/// What to tell of two connections, where something ended on the machine over the `old` one. If
/// nothing was heard of the machine over the `new` one, the old one knows more about it, and about
/// whether to try another system there. Why the new one failed is added, since that can be news.
fn what_counts<T>(old: Result<T, OpenError>, new: Result<T, OpenError>) -> Result<T, OpenError> {
    match (old, new) {
        (
            Err(OpenError::Unreachable {
                error,
                retry_other_os,
            }),
            Err(OpenError::Unreachable {
                error: news,
                retry_other_os: false,
            }),
        ) => {
            // What the machine printed is at the end of a hint, and does not always end a sentence.
            let known = error.hint.iter().map(|hint| {
                let hint = hint.trim_end();
                let end = if hint.ends_with('.') { "" } else { "." };
                format!("{hint}{end}")
            });
            let news = [
                Some(format!("A new connection failed too: {}", news.message)),
                news.hint,
            ];
            let hints: Vec<String> = known.chain(news.into_iter().flatten()).collect();
            Err(OpenError::Unreachable {
                error: error.with_hint(hints.join(" ")),
                retry_other_os,
            })
        }
        (_, new) => new,
    }
}

/// Waits for `work` on a connection to `machine`, or gives it up when the caller does.
async fn unless_cancelled<T>(
    cancel: &CancellationToken,
    machine: &str,
    work: impl Future<Output = T>,
) -> Result<T, ErrorBody> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(connect_cancelled(machine)),
        done = work => Ok(done),
    }
}

fn connect_cancelled(machine: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Cancelled,
        format!("Connecting to {machine} was cancelled."),
    )
    .with_machine(machine)
}

async fn acquire_connect_permit<'a>(
    semaphore: &'a Semaphore,
    machine: &str,
    cancel: &CancellationToken,
) -> Result<tokio::sync::SemaphorePermit<'a>, ErrorBody> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(connect_cancelled(machine)),
        permit = semaphore.acquire() => permit.map_err(|_| {
            ErrorBody::new(
                ErrorCode::Unreachable,
                format!("The fleet session pool is shutting down; cannot connect to {machine}."),
            )
            .with_machine(machine)
        }),
    }
}

fn default_first_os(program: Option<&str>) -> RemoteOs {
    if program.is_some_and(|p| p.contains('\\') || p.contains(':')) {
        RemoteOs::Windows
    } else {
        RemoteOs::Unix
    }
}

fn resolve_route<'a>(
    fleet_file: &'a FleetFile,
    machine: &'a str,
    here: &str,
) -> Result<(&'a str, &'a MachineEntry, bool), ErrorBody> {
    if fleet_file.machine(machine).is_none() {
        return Err(unknown_machine_error(machine, &fleet_file.names(), here));
    }
    fleet_file.resolve_route(machine).map_err(|reason| {
        ErrorBody::new(ErrorCode::Failed, format!("{reason}."))
            .with_hint(
                "Fix the `via` entries in fleet.toml so they name a valid relay without cycles.",
            )
            .with_machine(here)
    })
}

fn lookup_machine<'a>(
    fleet_file: &'a FleetFile,
    machine: &'a str,
    here: &str,
) -> Result<&'a MachineEntry, ErrorBody> {
    fleet_file
        .machine(machine)
        .ok_or_else(|| unknown_machine_error(machine, &fleet_file.names(), here))
}

fn unknown_machine_error(machine: &str, known: &[&str], here: &str) -> ErrorBody {
    let hint = if known.is_empty() {
        format!(
            "No remote machines are listed in fleet.toml (this node is {here}). Add one with fleet.add or edit fleet.toml."
        )
    } else {
        format!(
            "Known machines in fleet.toml: {} (this node is {here}).",
            known.join(", ")
        )
    };
    ErrorBody::new(
        ErrorCode::NotFound,
        format!("There is no machine called {machine} in fleet.toml on {here}."),
    )
    .with_hint(hint)
    .with_machine(here)
    .with_details(json!({
        "reason": "unknown_machine",
        "target": machine,
    }))
}

fn ensure_machine(err: ErrorBody, machine: &str) -> ErrorBody {
    if err.machine.is_none() {
        err.with_machine(machine)
    } else {
        err
    }
}

/// Builds the standard `conflict` error (`details.kind = "name_mismatch"`) when a machine answers
/// under a different node name than its fleet name.
pub(crate) fn name_mismatch_error(expected: &str, reported: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Conflict,
        format!("{expected} calls itself {reported}."),
    )
    .with_hint(format!(
        "Run `legion fleet.sync direction=push machines='[\"{expected}\"]'` to set its name, or set `name = \"{expected}\"` in its node.toml."
    ))
    .with_machine(expected)
    .with_details(json!({
        "kind": "name_mismatch",
        "expected": expected,
        "reported": reported,
    }))
}

/// Whether `err` is a structured node name mismatch refusal (`conflict` with
/// `details.kind == "name_mismatch"`).
pub(crate) fn is_name_mismatch_error(err: &ErrorBody) -> bool {
    err.code == ErrorCode::Conflict
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(Value::as_str)
            == Some("name_mismatch")
}

fn reported_from_hello(hello: &legion_proto::HelloResult) -> ReportedNode {
    ReportedNode {
        node: hello.node.clone(),
        explicit: hello.node_explicit,
        node_id: hello.node_id.clone(),
    }
}

fn ping_ok(
    machine: &str,
    hello: legion_proto::HelloResult,
    system: Option<String>,
    started: Instant,
) -> PingOutcome {
    let name_mismatch = (hello.node != machine).then(|| NameMismatch {
        reported: hello.node.clone(),
        explicit: hello.node_explicit,
    });
    PingOutcome {
        machine: machine.to_owned(),
        reachable: true,
        node: Some(hello.node),
        node_explicit: hello.node_explicit,
        name_mismatch,
        system,
        version: Some(hello.version),
        os: Some(hello.os),
        arch: Some(hello.arch),
        latency_ms: Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        error: None,
    }
}

fn ping_failed(machine: &str, error: ErrorBody) -> PingOutcome {
    PingOutcome {
        machine: machine.to_owned(),
        reachable: false,
        node: None,
        node_explicit: None,
        name_mismatch: None,
        system: None,
        version: None,
        os: None,
        arch: None,
        latency_ms: None,
        error: Some(error),
    }
}

type SystemProbeOutcome = (
    usize,
    ResolvedSystem,
    Result<(Session, Option<RemoteOs>), OpenError>,
);

/// Drains cancelled sibling system probes in the background and closes any session that happened to
/// open right as another system won the race.
fn drain_probe_tasks(mut set: JoinSet<SystemProbeOutcome>) {
    if set.is_empty() {
        return;
    }
    tokio::spawn(async move {
        while let Some(joined) = set.join_next().await {
            if let Ok((_, _, Ok((extra, _)))) = joined {
                extra.close().await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use legion_core::{BoxFuture, Door, NoArgs, Registry, Tool, ToolError};
    use legion_proto::{Effect, HelloResult, Id, PROTOCOL, Request, Response, ToolSpec};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    struct RelayTool {
        spec: ToolSpec,
        fleet: Fleet,
    }

    impl Tool for RelayTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn call<'a>(
            &'a self,
            ctx: &'a Ctx,
            _args: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                self.fleet
                    .call_remote(ctx, "pi", "meta.version", json!({}), EventSink::discard())
                    .await
            })
        }
    }

    #[test]
    fn a_machine_on_the_mesh_is_passed_on_only_as_itself_and_while_it_may_be_here() {
        use legion_core::CallPeer;

        async fn nothing(_: &Ctx, _: NoArgs) -> Result<Value, ToolError> {
            Ok(json!({}))
        }
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            "[principals]\noperator = { role = \"operator\" }\nphone = { role = \"operator\" }\n[roles.operator]\nallow = [\"effect:read\"]\n",
        )
        .unwrap();
        let blocked = dir.path().join("blocked");
        let mut registry = Registry::new();
        registry.add_fn("t.nothing", Effect::Read, "Does nothing.", nothing);
        registry.set_peer_check(
            {
                let blocked = blocked.clone();
                move |peer, _| match blocked.exists() {
                    true => Err(ErrorBody::new(
                        ErrorCode::Denied,
                        format!("{} was blocked.", peer.name),
                    )),
                    false => Ok(()),
                }
            },
            &[],
        );
        let node = Node::new(paths, registry);
        let ask = |requested: &str| {
            let mut call = Call::new(Door::Mesh, "t.nothing", json!({}));
            call.pinned = Some("operator".to_owned());
            call.as_principal = Some(requested.to_owned());
            call.peer = Some(CallPeer {
                name: "pi".to_owned(),
                key: "ab".repeat(32).parse().unwrap(),
                conn: 1,
            });
            authorize_for_forward(&node, &call)
        };
        for own in ["operator", "owner"] {
            match ask(own) {
                Ok(ForwardAuth::Authorized { principal }) => assert_eq!(principal, "operator"),
                _ => panic!("{own}"),
            }
        }
        let Err((caller, error)) = ask("phone") else {
            panic!("it was passed on for somebody with other rights");
        };
        assert_eq!(caller.as_deref(), Some("operator"));
        assert_eq!(error.code, ErrorCode::Denied);
        assert_eq!(error.machine, Some(node.name()));

        std::fs::write(blocked, "").unwrap();
        let Err((_, error)) = ask("operator") else {
            panic!("it was passed on for a machine that was blocked");
        };
        assert_eq!(error.message, "pi was blocked.");
    }

    #[tokio::test]
    async fn call_remote_increments_ctx_hops_and_enforces_max_hops() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(
            paths.config_file("fleet.toml"),
            "[machines.pi]\nssh = \"pi.example\"\n",
        )
        .unwrap();

        let fleet = Fleet::new(&paths);
        let fleet_file = ConfigStore::new(paths.config_dir())
            .get::<FleetFile>()
            .unwrap();
        let entry = fleet_file.machine("pi").unwrap();
        let systems = entry.resolved_systems();

        // Install an in-memory session for `pi` that echoes back `params.hops`.
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await.unwrap().unwrap();
            let hello = Response::ok(
                Some(Id::Number(1)),
                serde_json::to_value(HelloResult {
                    node: "pi".to_owned(),
                    node_explicit: Some(true),
                    node_id: None,
                    version: "0.1.0".to_owned(),
                    build: None,
                    protocol: PROTOCOL,
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    systems: Vec::new(),
                    system: None,
                    boot_id: None,
                })
                .unwrap(),
            );
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();

            while let Ok(Some(line)) = lines.next_line().await {
                let req: Request = serde_json::from_str(&line).unwrap();
                let seen_hops = req.params["hops"].as_u64().unwrap_or(0);
                let result = match req.method.as_str() {
                    "tools" => json!({"tools": []}),
                    _ => json!({"seen_hops": seen_hops}),
                };
                let reply = Response::ok(req.id, result);
                server_w
                    .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
                    .await
                    .unwrap();
                server_w.flush().await.unwrap();
            }
        });

        let session = Session::open_io(
            client_r,
            client_w,
            "pi",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let slot = fleet.slot("pi");
        *slot.current.lock().unwrap() = Some(LiveEntry {
            session: Arc::new(session),
            systems_fingerprint: systems.clone(),
            active_system: systems[0].clone(),
            active_os: None,
        });

        let mut registry = Registry::new();
        registry.add(RelayTool {
            spec: ToolSpec {
                name: "test.relay".to_owned(),
                description: "Calls pi via Fleet::call_remote.".to_owned(),
                effect: Effect::Read,
                input_schema: legion_core::input_schema::<NoArgs>(),
            },
            fleet: fleet.clone(),
        });
        let node = Node::new(paths, registry);

        let mut call0 = Call::new(Door::Cli, "test.relay", json!({}));
        call0.hops = 0;
        let out0 = node.call(call0).await.unwrap();
        assert_eq!(out0["seen_hops"], json!(1));

        let mut call2 = Call::new(Door::Rpc, "test.relay", json!({}));
        call2.hops = 2;
        let out2 = node.call(call2).await.unwrap();
        assert_eq!(out2["seen_hops"], json!(3));

        let mut call_max = Call::new(Door::Rpc, "test.relay", json!({}));
        call_max.hops = MAX_HOPS;
        let err = node.call(call_max).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Failed);
        assert!(err.message.contains("3 hops"), "{}", err.message);

        fleet.close().await;
        server_task.await.unwrap();
    }

    /// Calls the tool it is given on `pi`, as a tool that reaches another machine by itself does.
    struct ReachTool {
        spec: ToolSpec,
        fleet: Fleet,
    }

    impl Tool for ReachTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn call<'a>(
            &'a self,
            ctx: &'a Ctx,
            args: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                let tool = args["tool"].as_str().unwrap();
                self.fleet
                    .call_remote(ctx, "pi", tool, json!({}), EventSink::discard())
                    .await
            })
        }
    }

    /// A machine `pi` whose tools, each a name and an effect, a test can change while the session
    /// with it is open.
    struct ChangingPeer {
        _dir: tempfile::TempDir,
        fleet: Fleet,
        node: Node,
        tools: Arc<Mutex<Vec<(&'static str, &'static str)>>>,
        /// What was asked of it: a method, and the tool of a call.
        asked: Arc<Mutex<Vec<String>>>,
        /// Whether it leaves a request for its tools unanswered.
        silent: Arc<std::sync::atomic::AtomicBool>,
    }

    impl ChangingPeer {
        async fn new() -> ChangingPeer {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            let write = |name: &str, text: &str| {
                std::fs::write(paths.config_file(name), text).unwrap();
            };
            write("node.toml", "name = \"laptop\"\n");
            write("fleet.toml", "[machines.pi]\nssh = \"pi.example\"\n");
            write(
                "policy.toml",
                "[principals.star]\nrole = \"everything\"\n[roles.everything]\nallow = [\"*\"]\n\
                 [principals.reader]\nrole = \"reader\"\n[roles.reader]\nallow = [\"effect:read\"]\n",
            );
            let fleet = Fleet::new(&paths);
            let mut registry = Registry::new();
            registry.add(ReachTool {
                spec: ToolSpec {
                    name: "test.reach".to_owned(),
                    description: "Calls a tool on pi via Fleet::call_remote.".to_owned(),
                    effect: Effect::Read,
                    input_schema: json!({"type": "object"}),
                },
                fleet: fleet.clone(),
            });
            let node = Node::new(paths.clone(), registry);

            let tools = Arc::new(Mutex::new(Vec::new()));
            let asked = Arc::new(Mutex::new(Vec::new()));
            let silent = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (client, server) = tokio::io::duplex(64 * 1024);
            let (client_r, client_w) = tokio::io::split(client);
            let (server_r, mut server_w) = tokio::io::split(server);
            let (serves, logs, quiet) = (tools.clone(), asked.clone(), silent.clone());
            tokio::spawn(async move {
                let mut lines = BufReader::new(server_r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Request = serde_json::from_str(&line).unwrap();
                    let tool = request.params["tool"].as_str().unwrap_or_default();
                    logs.lock()
                        .unwrap()
                        .push(format!("{} {tool}", request.method).trim_end().to_owned());
                    let result = match request.method.as_str() {
                        "hello" => json!({
                            "node": "pi", "node_explicit": true, "version": "0.1.0",
                            "protocol": PROTOCOL, "os": "linux", "arch": "x86_64", "systems": [],
                        }),
                        "tools" if quiet.load(Ordering::SeqCst) => continue,
                        "tools" => {
                            let tools = serves.lock().unwrap();
                            let specs: Vec<Value> = tools
                                .iter()
                                .map(|(name, effect)| {
                                    json!({
                                        "name": name, "description": "", "effect": effect,
                                        "input_schema": {"type": "object"},
                                    })
                                })
                                .collect();
                            json!({"tools": specs})
                        }
                        "call" => json!({"ran": tool}),
                        _ => continue,
                    };
                    let reply = serde_json::to_string(&Response::ok(request.id, result)).unwrap();
                    server_w
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                    server_w.flush().await.unwrap();
                }
            });
            let session = Session::open_io(
                client_r,
                client_w,
                "pi",
                None,
                Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let fleet_file = node.config().get::<FleetFile>().unwrap();
            fleet.install_test_session("pi", fleet_file.machine("pi").unwrap(), session);
            asked.lock().unwrap().clear();
            ChangingPeer {
                _dir: dir,
                fleet,
                node,
                tools,
                asked,
                silent,
            }
        }

        /// What comes of `who` calling a tool on `pi` itself, and of a tool here that does.
        async fn outcomes(&self, who: &str, tool: &str) -> [Result<Value, ErrorCode>; 2] {
            let as_who = |mut call: Call| {
                call.as_principal = Some(who.to_owned());
                call
            };
            let direct = as_who(Call::new(Door::Cli, tool, json!({})));
            let within = as_who(Call::new(Door::Cli, "test.reach", json!({"tool": tool})));
            [
                self.fleet.call_machine(&self.node, "pi", direct).await,
                self.node.call(within).await,
            ]
            .map(|outcome| outcome.map_err(|error| error.code))
        }

        fn take_asked(&self) -> Vec<String> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }
    }

    #[tokio::test]
    async fn nobody_has_a_tool_forwarded_whose_effect_this_version_does_not_know() {
        let peer = ChangingPeer::new().await;
        *peer.tools.lock().unwrap() = vec![("moon.walk", "exec"), ("moon.look", "read")];

        let ran = |tool: &str| Ok(json!({"ran": tool}));
        for who in ["owner", "star"] {
            assert_eq!(
                peer.outcomes(who, "moon.walk").await,
                [ran("moon.walk"), ran("moon.walk")]
            );
        }
        assert_eq!(
            peer.outcomes("reader", "moon.look").await,
            [ran("moon.look"), ran("moon.look")]
        );
        assert_eq!(
            peer.outcomes("reader", "moon.walk").await,
            [Err(ErrorCode::Denied), Err(ErrorCode::Denied)]
        );
        let asked = peer.take_asked();
        assert_eq!(asked[0], "tools");
        assert!(
            asked[1..].iter().all(|what| what.starts_with("call ")),
            "the tools of a session are asked for once: {asked:?}"
        );

        // A tool that the machine has gained since then is no reason to send its call unseen.
        peer.tools.lock().unwrap().push(("moon.shine", "future"));
        for (who, code) in [
            ("owner", ErrorCode::Unsupported),
            ("star", ErrorCode::Denied),
            ("reader", ErrorCode::Denied),
        ] {
            assert_eq!(
                peer.outcomes(who, "moon.shine").await,
                [Err(code), Err(code)],
                "{who}"
            );
        }
        assert_eq!(peer.take_asked(), ["tools"]);

        // What the machine does not list, it answers for itself to whoever may call everything.
        assert_eq!(
            peer.outcomes("owner", "moon.gone").await,
            [ran("moon.gone"), ran("moon.gone")]
        );
        assert_eq!(
            peer.outcomes("reader", "moon.gone").await,
            [Err(ErrorCode::Denied), Err(ErrorCode::Denied)]
        );
        peer.fleet.close().await;
    }

    #[tokio::test]
    async fn a_cancelled_call_does_not_wait_for_the_tools_another_one_asked_for() {
        let peer = ChangingPeer::new().await;
        peer.silent.store(true, Ordering::SeqCst);
        let call = || Call::new(Door::Cli, "moon.walk", json!({}));
        let (first, second) = (call(), call());
        let (stop_first, stop_second) = (first.cancel.clone(), second.cancel.clone());
        let run = |call: Call| {
            let (fleet, node) = (peer.fleet.clone(), peer.node.clone());
            tokio::spawn(async move { fleet.call_machine(&node, "pi", call).await })
        };
        let first = run(first);
        while peer.asked.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let second = run(second);
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop_second.cancel();
        let error = tokio::time::timeout(Duration::from_secs(30), second)
            .await
            .expect("it waits for the first call")
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Cancelled);
        assert!(!first.is_finished());
        stop_first.cancel();
        first.abort();
        peer.fleet.close().await;
    }

    struct PipeOpenTool {
        spec: ToolSpec,
        fleet: Fleet,
        machine: String,
    }

    impl Tool for PipeOpenTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn call<'a>(
            &'a self,
            ctx: &'a Ctx,
            _args: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                let pipe = self
                    .fleet
                    .open_pipe(ctx, &self.machine, Subcommand::Stream)
                    .await?;
                pipe.close(Duration::from_millis(50)).await;
                Ok(json!({"opened": true}))
            })
        }
    }

    struct WriteRelayTool {
        spec: ToolSpec,
        fleet: Fleet,
    }

    impl Tool for WriteRelayTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn call<'a>(
            &'a self,
            ctx: &'a Ctx,
            _args: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                self.fleet
                    .call_remote(
                        ctx,
                        "pi",
                        "fs.write",
                        json!({"path": "~/x", "content": "hi"}),
                        EventSink::discard(),
                    )
                    .await
            })
        }
    }

    struct DummyTool {
        spec: ToolSpec,
    }

    impl Tool for DummyTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn call<'a>(
            &'a self,
            _ctx: &'a Ctx,
            _args: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move { Ok(json!({})) })
        }
    }

    fn read_audit_lines(paths: &Paths) -> Vec<Value> {
        let Ok(text) = std::fs::read_to_string(paths.audit_log()) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn call_remote_and_open_pipe_authorise_and_audit_on_forwarding_node() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"laptop\"\n").unwrap();
        std::fs::write(
            paths.config_file("fleet.toml"),
            "[machines.pi]\nssh = \"pi.example\"\n\n[machines.leaf]\nvia = \"pi\"\n",
        )
        .unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            "[principals.reader]\nrole = \"observer\"\n[roles.observer]\nallow = [\"effect:read\"]\n",
        )
        .unwrap();

        let fleet = Fleet::new(&paths);
        let mut registry = Registry::new();
        registry.add(DummyTool {
            spec: ToolSpec {
                name: "fs.write".to_owned(),
                description: "Dummy write tool.".to_owned(),
                effect: Effect::Write,
                input_schema: legion_core::input_schema::<NoArgs>(),
            },
        });
        registry.add(WriteRelayTool {
            spec: ToolSpec {
                name: "test.write_relay".to_owned(),
                description: "Calls remote fs.write via Fleet::call_remote.".to_owned(),
                effect: Effect::Read,
                input_schema: legion_core::input_schema::<NoArgs>(),
            },
            fleet: fleet.clone(),
        });
        registry.add(PipeOpenTool {
            spec: ToolSpec {
                name: "test.open_pi".to_owned(),
                description: "Opens a stream pipe to pi.".to_owned(),
                effect: Effect::Read,
                input_schema: legion_core::input_schema::<NoArgs>(),
            },
            fleet: fleet.clone(),
            machine: "pi".to_owned(),
        });
        registry.add(PipeOpenTool {
            spec: ToolSpec {
                name: "test.open_leaf".to_owned(),
                description: "Opens a stream pipe to relayed leaf.".to_owned(),
                effect: Effect::Read,
                input_schema: legion_core::input_schema::<NoArgs>(),
            },
            fleet: fleet.clone(),
            machine: "leaf".to_owned(),
        });
        let node = Node::new(paths.clone(), registry);

        // 1. observer may invoke test.write_relay (Read), but Fleet::call_remote refuses
        //    fs.write on the forwarding node and audits it as denied without touching pi.
        let mut call = Call::new(Door::Cli, "test.write_relay", json!({}));
        call.as_principal = Some("reader".to_owned());
        let err = node.call(call).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(err.machine.as_deref(), Some("laptop"));
        let audit = read_audit_lines(&paths);
        assert!(
            audit.iter().any(|e| {
                e["target"] == "pi"
                    && e["tool"] == "fs.write"
                    && e["principal"] == "reader"
                    && e["outcome"] == "denied"
            }),
            "{audit:?}"
        );

        // 2. observer cannot open a stream pipe because it lacks fs.transfer; denied and audited
        //    on laptop without attempting SSH.
        let mut call = Call::new(Door::Cli, "test.open_pi", json!({}));
        call.as_principal = Some("reader".to_owned());
        let err = node.call(call).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(err.machine.as_deref(), Some("laptop"));
        let audit = read_audit_lines(&paths);
        assert!(
            audit.iter().any(|e| {
                e["target"] == "pi"
                    && e["tool"] == "stream.open"
                    && e["principal"] == "reader"
                    && e["outcome"] == "denied"
            }),
            "{audit:?}"
        );

        // 3. owner opening a pipe to a via-relayed machine gets Unsupported with a hint telling
        //    them to run transfers on the relay.
        let call = Call::new(Door::Cli, "test.open_leaf", json!({}));
        let err = node.call(call).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(err.machine.as_deref(), Some("laptop"));
        let hint = err.hint.as_deref().unwrap_or("");
        assert!(hint.contains("pi") && hint.contains("--on pi"), "{err:?}");
        let audit = read_audit_lines(&paths);
        assert!(
            audit.iter().any(|e| {
                e["target"] == "leaf"
                    && e["tool"] == "stream.open"
                    && e["principal"] == "owner"
                    && e["outcome"] == "unsupported"
            }),
            "{audit:?}"
        );

        fleet.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ping_probes_dual_boot_systems_concurrently() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        // The first system hangs while the second answers hello immediately.
        let hello_reply = serde_json::to_string(&Response::ok(
            Some(Id::Number(1)),
            serde_json::to_value(HelloResult {
                node: "dual".to_owned(),
                node_explicit: Some(true),
                node_id: None,
                version: "0.1.0".to_owned(),
                build: None,
                protocol: PROTOCOL,
                os: "windows".to_owned(),
                arch: "x86_64".to_owned(),
                systems: Vec::new(),
                system: Some("windows".to_owned()),
                boot_id: None,
            })
            .unwrap(),
        ))
        .unwrap();
        let respond_script = format!(
            "read -r _line; printf '%s\\n' '{}'; exec sleep 30",
            hello_reply.replace('\'', "'\\''")
        );
        let fleet_toml = format!(
            "[machines.dual]\n\
             [[machines.dual.systems]]\n\
             name = \"linux\"\n\
             command = [\"/bin/sh\", \"-c\", \"exec sleep 30\"]\n\
             [[machines.dual.systems]]\n\
             name = \"windows\"\n\
             command = [\"/bin/sh\", \"-c\", {}]\n",
            serde_json::to_string(&respond_script).unwrap()
        );
        std::fs::write(paths.config_file("fleet.toml"), fleet_toml).unwrap();

        let store = ConfigStore::new(paths.config_dir());
        let fleet = Fleet::new(&paths);

        // Within the time all systems share, a busy machine may not get the second one started.
        let mut tries = 0;
        let (live, live_elapsed) = loop {
            let t_live = Instant::now();
            let live = fleet
                .ping(
                    &store,
                    "tower",
                    "dual",
                    Duration::from_secs(60),
                    CancellationToken::new(),
                )
                .await;
            let elapsed = t_live.elapsed();
            tries += 1;
            if live.reachable || elapsed < MULTI_SYSTEM_TIMEOUT || tries == 10 {
                break (live, elapsed);
            }
        };
        assert!(live.reachable, "{live:?}");
        assert_eq!(live.system.as_deref(), Some("windows"));
        assert!(
            live_elapsed < Duration::from_secs(25),
            "second system waited until the first one ended after 30 s: {live_elapsed:?}"
        );
        fleet.close().await;
    }

    /// Nothing answers here, so the paused clock jumps from one time limit to the next.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn ping_of_a_dead_dual_boot_machine_takes_one_timeout_and_not_two() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        std::fs::write(
            paths.config_file("fleet.toml"),
            "[machines.dead]\n\
             [[machines.dead.systems]]\n\
             name = \"linux\"\n\
             command = [\"/bin/sh\", \"-c\", \"exec sleep 30\"]\n\
             [[machines.dead.systems]]\n\
             name = \"windows\"\n\
             command = [\"/bin/sh\", \"-c\", \"exec sleep 30\"]\n",
        )
        .unwrap();
        let store = ConfigStore::new(paths.config_dir());
        let fleet = Fleet::new(&paths);

        let limit = Duration::from_secs(4);
        let started = tokio::time::Instant::now();
        let dead = fleet
            .ping(&store, "tower", "dead", limit, CancellationToken::new())
            .await;
        let elapsed = started.elapsed();
        assert!(!dead.reachable, "{dead:?}");
        let msg = &dead.error.as_ref().unwrap().message;
        assert!(
            msg.contains("linux") && msg.contains("windows"),
            "combined error should mention both systems: {msg}"
        );
        assert!(
            elapsed >= limit && elapsed < limit * 2,
            "dead dual-boot systems were probed serially: {elapsed:?}"
        );
        fleet.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remembered_system_head_start_avoids_sibling_retry_and_handles_fast_fail_blackhole_and_stale_cache()
     {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        let make_reply_script = |system: &str, os: &str, delay_secs: Option<&str>| {
            let reply = serde_json::to_string(&Response::ok(
                Some(Id::Number(1)),
                serde_json::to_value(HelloResult {
                    node: "dual".to_owned(),
                    node_explicit: Some(true),
                    node_id: None,
                    version: "0.1.0".to_owned(),
                    build: None,
                    protocol: PROTOCOL,
                    os: os.to_owned(),
                    arch: "x86_64".to_owned(),
                    systems: Vec::new(),
                    system: Some(system.to_owned()),
                    boot_id: None,
                })
                .unwrap(),
            ))
            .unwrap();
            let sleep_part = delay_secs
                .map(|d| format!("sleep {d}; "))
                .unwrap_or_default();
            format!(
                "read -r _line; {sleep_part}printf '%s\\n' '{}'; exec cat >/dev/null",
                reply.replace('\'', "'\\''")
            )
        };
        let write_dual_fleet = |linux_script: &str, windows_script: &str| {
            let fleet_toml = format!(
                "[machines.dual]\n\
                 [[machines.dual.systems]]\n\
                 name = \"linux\"\n\
                 command = [\"/bin/sh\", \"-c\", {}]\n\
                 [[machines.dual.systems]]\n\
                 name = \"windows\"\n\
                 command = [\"/bin/sh\", \"-c\", {}]\n",
                serde_json::to_string(linux_script).unwrap(),
                serde_json::to_string(windows_script).unwrap(),
            );
            std::fs::write(paths.config_file("fleet.toml"), fleet_toml).unwrap();
        };

        let store = ConfigStore::new(paths.config_dir());
        let linux_log = paths.state_dir().join("linux-attempts.log");
        let linux_fail = format!(
            "printf 'attempt\\n' >> '{}'; exit 1",
            linux_log.to_string_lossy().replace('\'', "'\\''")
        );
        // "windows" leaves "linux" the time to make its attempt before it answers.
        let windows_slow = format!(
            "while [ ! -s '{}' ]; do sleep 0.02; done; {}",
            linux_log.to_string_lossy().replace('\'', "'\\''"),
            make_reply_script("windows", "windows", Some("0.4"))
        );
        write_dual_fleet(&linux_fail, &windows_slow);
        let attempts = || {
            std::fs::read_to_string(&linux_log)
                .unwrap_or_default()
                .lines()
                .count()
        };
        // Pings the machine with a fresh fleet, checks which system answered and says how long it
        // took. `None` when the time all systems share ran out, as it can on a busy machine.
        let ping = async |winner: &str| {
            let fleet = Fleet::new(&paths);
            let started = Instant::now();
            let ping = fleet
                .ping(
                    &store,
                    "tower",
                    "dual",
                    Duration::from_secs(60),
                    CancellationToken::new(),
                )
                .await;
            let elapsed = started.elapsed();
            fleet.close().await;
            if !ping.reachable && elapsed >= MULTI_SYSTEM_TIMEOUT {
                return None;
            }
            assert!(ping.reachable, "{ping:?}");
            assert_eq!(ping.system.as_deref(), Some(winner));
            Some(elapsed)
        };
        // The same until a system answers. Every try counts the attempts of "linux" anew.
        let answered_ping = async |winner: &str| {
            for _ in 0..10 {
                let _ = std::fs::remove_file(&linux_log);
                if let Some(elapsed) = ping(winner).await {
                    return elapsed;
                }
            }
            panic!("no system ever answered within {MULTI_SYSTEM_TIMEOUT:?}");
        };
        // Whether such a ping can end before a head start would. One that waits for it never does;
        // one that does not may need another try on a busy machine.
        let beats_head_start = async |remembered: &str, winner: &str| {
            for _ in 0..40 {
                std::fs::write(
                    paths.state_dir().join("fleet-cache.json"),
                    format!("{{\"last_system\":{{\"dual\":\"{remembered}\"}}}}"),
                )
                .unwrap();
                if ping(winner)
                    .await
                    .is_some_and(|took| took < REMEMBERED_SYSTEM_HEAD_START)
                {
                    return true;
                }
            }
            false
        };

        // 1. First probe discovers "windows" and persists it; a fresh Fleet then reconnects while
        //    "windows" takes 400 ms to answer hello and must not spawn "linux" a second time.
        answered_ping("windows").await;
        assert_eq!(attempts(), 1);
        let mut within_head_start = false;
        for _ in 0..40 {
            let before = attempts();
            if ping("windows")
                .await
                .is_some_and(|took| took < REMEMBERED_SYSTEM_HEAD_START)
            {
                assert_eq!(
                    attempts(),
                    before,
                    "sibling system was retried while remembered system answered within head start"
                );
                within_head_start = true;
                break;
            }
        }
        assert!(
            within_head_start,
            "the remembered system never answered within its head start"
        );

        // 2. When the remembered system fails fast, fallback probes the sibling immediately without
        //    waiting out the head start, and updates the remembered winner.
        let linux_fast = make_reply_script("linux", "linux", None);
        write_dual_fleet(&linux_fast, "exit 1");
        assert!(
            beats_head_start("windows", "linux").await,
            "fast failure on remembered system waited for head start"
        );
        assert_eq!(
            StateStore::new(paths.state_dir())
                .last_system("dual")
                .as_deref(),
            Some("linux")
        );

        // 3. When the remembered system silently blackholes, fallback still starts after the head
        //    start and succeeds within one timeout, updating the remembered winner.
        let windows_fast = make_reply_script("windows", "windows", None);
        write_dual_fleet("exec sleep 30", &windows_fast);
        let blackhole_elapsed = answered_ping("windows").await;
        assert!(
            blackhole_elapsed >= Duration::from_millis(1300),
            "blackholed remembered system did not receive full head start: {blackhole_elapsed:?}"
        );
        assert_eq!(
            StateStore::new(paths.state_dir())
                .last_system("dual")
                .as_deref(),
            Some("windows")
        );

        // 4. A stale cached system name that no longer exists in fleet.toml must not grant a bogus
        //    head start to the first configured system.
        assert!(
            beats_head_start("removed", "windows").await,
            "stale cached system name delayed parallel fallback"
        );
    }

    #[tokio::test]
    async fn m1_paired_device_cannot_forward_device_invite_to_another_machine() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        std::fs::write(
            paths.config_file("fleet.toml"),
            "[machines.pi]\ncommand = [\"/nonexistent/legion-missing\"]\n",
        )
        .unwrap();
        let pad_id = "88".repeat(16);
        std::fs::write(
            paths.config_file("policy.toml"),
            format!(
                "\
default = \"owner\"

[principals.\"device:pad\"]
role = \"owner\"
device = \"{pad_id}\"
"
            ),
        )
        .unwrap();

        let registry = legion_tools::registry();
        let node = Node::new(paths.clone(), registry);
        let fleet = Fleet::new(&paths);

        // 1. Paired device with pairing_id/device on `device:pad` forwarding `device.invite` to
        //    `pi` must be refused with Denied and a hint to connect directly.
        let mut dev_call = Call::new(
            Door::Ssh,
            "device.invite",
            json!({"name": "child", "role": "observer"}),
        );
        dev_call.pinned = Some("device:pad".to_owned());
        dev_call.device = Some("pad".to_owned());
        dev_call.pairing_id = Some(pad_id.clone());
        let err = fleet.call_machine(&node, "pi", dev_call).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
        assert!(
            err.hint
                .as_deref()
                .is_some_and(|h| h.contains("pi") && h.to_lowercase().contains("connect")),
            "expected hint to connect to pi directly: {err:?}"
        );

        // 2. Paired device pinned to shared `owner` principal (with `pairing_id` set) must also be
        //    refused when forwarding `device.invite`.
        let mut shared_dev_call = Call::new(
            Door::Ssh,
            "device.invite",
            json!({"name": "child", "role": "observer"}),
        );
        shared_dev_call.pinned = Some("owner".to_owned());
        shared_dev_call.device = Some("owner-phone".to_owned());
        shared_dev_call.pairing_id = Some("99".repeat(16));
        let err2 = fleet
            .call_machine(&node, "pi", shared_dev_call)
            .await
            .unwrap_err();
        assert_eq!(err2.code, ErrorCode::Denied, "{err2:?}");

        // 3. Local CLI owner (not a paired device) is NOT blocked by the paired-device guard
        //    (fails reaching missing binary instead of Denied).
        let cli_call = Call::new(
            Door::Cli,
            "device.invite",
            json!({"name": "child", "role": "observer"}),
        );
        let err3 = fleet.call_machine(&node, "pi", cli_call).await.unwrap_err();
        assert_ne!(
            err3.code,
            ErrorCode::Denied,
            "local CLI owner must not be denied forwarding device.invite: {err3:?}"
        );

        fleet.close().await;
    }

    #[tokio::test]
    async fn s5_expiring_credential_allows_only_tombstone_only_devices_write_forward() {
        use jiff::{SignedDuration, Timestamp};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{DeviceTombstone, DevicesFile, FleetDevice};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();
        std::fs::write(
            paths.config_file("fleet.toml"),
            "[machines.pi]\ncommand = [\"/nonexistent/legion-missing\"]\n",
        )
        .unwrap();

        let mut registry = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        crate::sync::register(&mut registry, fleet.clone());
        let node = Node::new(paths.clone(), registry);

        let expires = Some(Timestamp::now() + SignedDuration::from_hours(1));
        let now = Timestamp::now().to_string();

        // 1. Live entry in devices.toml -> Denied on forwarding node.
        let mut with_live = DevicesFile::default();
        with_live.devices.insert(
            "11".repeat(16),
            FleetDevice {
                name: "live".to_owned(),
                public_key: ed25519_public_key_from_seed(&[0x11; 32]),
                principal: "device:live".to_owned(),
                role: Some("observer".to_owned()),
                paired_at: now.clone(),
                paired_on: "tower".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: now.clone(),
                updated_on: "tower".to_owned(),
                name_updated_at: now.clone(),
                name_updated_on: "tower".to_owned(),
                role_updated_at: now.clone(),
                role_updated_on: "tower".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let mut live_call = Call::new(
            Door::Http,
            "config.write",
            json!({"document": "devices.toml", "content": with_live.to_toml_string()}),
        );
        live_call.credential_expires = expires;
        let err_live = fleet
            .call_machine(&node, "pi", live_call)
            .await
            .unwrap_err();
        assert_eq!(err_live.code, ErrorCode::Denied, "{err_live:?}");

        // 2. Empty / invalid devices.toml -> Denied on forwarding node.
        for bad in ["", "not = [valid toml"] {
            let mut bad_call = Call::new(
                Door::Http,
                "config.write",
                json!({"document": "devices.toml", "content": bad}),
            );
            bad_call.credential_expires = expires;
            let err_bad = fleet.call_machine(&node, "pi", bad_call).await.unwrap_err();
            assert_eq!(err_bad.code, ErrorCode::Denied, "{bad:?}: {err_bad:?}");
        }

        // 3. Tombstone-only devices.toml (no live entries, >= 1 tombstone) -> passes forwarding
        //    guard (fails with Unreachable on missing binary rather than Denied).
        let mut tomb_only = DevicesFile::default();
        tomb_only.removed.insert(
            "22".repeat(16),
            DeviceTombstone {
                name: "old".to_owned(),
                principal: "device:old".to_owned(),
                fingerprint: None,
                paired_at: None,
                paired_on: None,
                paired_by: None,
                removed_by: None,
                removed_at: now,
                removed_on: "tower".to_owned(),
            },
        );
        let mut tomb_call = Call::new(
            Door::Http,
            "config.write",
            json!({"document": "devices.toml", "content": tomb_only.to_toml_string()}),
        );
        tomb_call.credential_expires = expires;
        let err_tomb = fleet
            .call_machine(&node, "pi", tomb_call)
            .await
            .unwrap_err();
        assert_ne!(
            err_tomb.code,
            ErrorCode::Denied,
            "tombstone-only devices.toml must pass expiring-credential forward guard: {err_tomb:?}"
        );

        fleet.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_content_rejects_lying_peer_and_queues_concurrent_streams_under_cap() {
        use tokio::io::AsyncReadExt;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        // 1. Misbehaving remote script that responds to `stream` with invalid length, wrong
        //    offset, or extra bytes past declared length depending on requested path.
        let lying_script = dir.path().join("lying-stream.sh");
        std::fs::write(
            &lying_script,
            r#"#!/bin/sh
if [ "$1" != "stream" ]; then
  exit 1
fi
printf '{"protocol":1}\n'
IFS= read -r req || exit 0
case "$req" in
  *wrong_offset*)
    printf '{"size":100,"offset":5,"length":10,"mtime":{"secs":1700000000,"nanos":0},"keep_open":false}\n'
    printf '0123456789'
    ;;
  *wrong_length*)
    printf '{"size":100,"offset":0,"length":50,"mtime":{"secs":1700000000,"nanos":0},"keep_open":false}\n'
    printf '0123456789'
    ;;
  *overflow*)
    printf '{"size":18446744073709551615,"offset":10,"length":18446744073709551615,"mtime":{"secs":1700000000,"nanos":0},"keep_open":false}\n'
    ;;
  *extra_bytes*)
    printf '{"size":10,"offset":0,"length":5,"mtime":{"secs":1700000000,"nanos":0},"keep_open":false}\n'
    printf 'helloEXTRA_UNEXPECTED'
    ;;
  *bad_done*)
    printf '{"size":10,"offset":0,"length":5,"mtime":{"secs":1700000000,"nanos":0},"keep_open":true}\n'
    printf 'helloEXTRA_NOT_DONE\n'
    ;;
  *short_eof*)
    printf '{"size":10,"offset":0,"length":10,"mtime":{"secs":1700000000,"nanos":0},"keep_open":true}\n'
    printf '12345'
    ;;
  *)
    printf '{"size":10,"offset":0,"length":10,"mtime":{"secs":1700000000,"nanos":0},"keep_open":true}\n'
    printf '0123456789{"done":true}\n'
    ;;
esac
"#,
        )
        .unwrap();
        // 2. Slow-open remote script that records concurrent active processes in a counter file
        //    so 12 concurrent opens queue cleanly under MAX_CONTENT_PIPES_PER_TARGET (8).
        let active_dir = dir.path().join("active-streams");
        std::fs::create_dir_all(&active_dir).unwrap();
        let max_file = dir.path().join("max-concurrent.txt");
        let capped_script = dir.path().join("capped-stream.sh");
        std::fs::write(
            &capped_script,
            format!(
                r#"#!/bin/sh
if [ "$1" != "stream" ]; then
  exit 1
fi
marker="{active}/$$"
: > "$marker"
count=$(ls -1 "{active}" | wc -l)
printf '%s\n' "$count" >> "{max}"
printf '{{"protocol":1}}\n'
IFS= read -r _req || true
sleep 0.15
printf '{{"size":4,"offset":0,"length":4,"mtime":{{"secs":1700000000,"nanos":0}},"keep_open":false}}\n'
printf 'OKAY'
rm -f "$marker"
"#,
                active = active_dir.display(),
                max = max_file.display(),
            ),
        )
        .unwrap();

        let fleet_toml = format!(
            "[machines.liar]\ncommand = [\"/bin/sh\", {}, \"rpc\"]\n\
             [machines.capped]\ncommand = [\"/bin/sh\", {}, \"rpc\"]\n",
            serde_json::to_string(&lying_script.to_string_lossy().into_owned()).unwrap(),
            serde_json::to_string(&capped_script.to_string_lossy().into_owned()).unwrap(),
        );
        std::fs::write(paths.config_file("fleet.toml"), fleet_toml).unwrap();

        let node = Node::new(paths.clone(), legion_tools::registry());
        // The peers of the first streams may take long to start and end on a busy machine.
        let fleet = Fleet::with_options(
            &paths,
            FleetOptions {
                content_pipe_acquire_timeout: Duration::from_secs(60),
                ..FleetOptions::default()
            },
        );

        let make_req =
            |machine: &str, path: &str, offset: u64, length: Option<u64>| ContentRequest {
                machine: Some(machine.to_owned()),
                path: path.to_owned(),
                offset,
                length,
                principal: "owner".to_owned(),
                holder: None,
                door: Door::Http,
                audit: false,
                cancel: CancellationToken::new(),
            };

        // Wrong offset / wrong length / overflow rejected before any bytes are delivered.
        for (path, offset, len) in [
            ("/wrong_offset", 0u64, Some(10u64)),
            ("/wrong_length", 0, Some(10)),
            ("/overflow", 10, None),
        ] {
            let err = fleet
                .open_content(&node, make_req("liar", path, offset, len))
                .await
                .err()
                .expect("must fail");
            match err {
                ContentError::Error(body) => assert_eq!(body.code, ErrorCode::Failed, "{path}"),
                other => panic!("unexpected {other:?} for {path}"),
            }
        }

        // Extra bytes past declared length (one-shot and keep_open) fail with InvalidData and
        // never forward any extra bytes beyond the declared 5 bytes.
        for path in ["/extra_bytes", "/bad_done"] {
            let mut opened = fleet
                .open_content(&node, make_req("liar", path, 0, Some(5)))
                .await
                .unwrap();
            let mut buf = Vec::new();
            let err = opened.reader.read_to_end(&mut buf).await.unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{path}: {err}");
            assert!(
                buf.len() <= 5 && b"hello".starts_with(&buf),
                "{path}: must never forward extra bytes, got {buf:?}"
            );
        }

        // Short EOF fails with UnexpectedEof.
        let mut short = fleet
            .open_content(&node, make_req("liar", "/short_eof", 0, Some(10)))
            .await
            .unwrap();
        let mut buf = Vec::new();
        let err = short.reader.read_to_end(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);

        // 12 concurrent streams to `capped` queue cleanly under MAX_CONTENT_PIPES_PER_TARGET (8).
        let mut join = JoinSet::new();
        for _ in 0..12 {
            let fleet = fleet.clone();
            let node = node.clone();
            join.spawn(async move {
                let mut opened = fleet
                    .open_content(
                        &node,
                        ContentRequest {
                            machine: Some("capped".to_owned()),
                            path: "/ok".to_owned(),
                            offset: 0,
                            length: Some(4),
                            principal: "owner".to_owned(),
                            holder: None,
                            door: Door::Http,
                            audit: false,
                            cancel: CancellationToken::new(),
                        },
                    )
                    .await
                    .unwrap();
                let mut out = Vec::new();
                opened.reader.read_to_end(&mut out).await.unwrap();
                assert_eq!(out, b"OKAY");
            });
        }
        while let Some(res) = join.join_next().await {
            res.unwrap();
        }
        let max_seen = std::fs::read_to_string(&max_file)
            .unwrap()
            .lines()
            .filter_map(|l| l.trim().parse::<usize>().ok())
            .max()
            .unwrap_or(0);
        assert!(
            max_seen > 0 && max_seen <= MAX_CONTENT_PIPES_PER_TARGET,
            "expected peak concurrency in 1..={MAX_CONTENT_PIPES_PER_TARGET}, got {max_seen}"
        );

        fleet.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_content_pipe_reaper_closes_expired_pipes_at_ttl() {
        use tokio::io::AsyncReadExt;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        let exited_marker = dir.path().join("pipe-exited.txt");
        let script = dir.path().join("keep-open-stream.sh");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
if [ "$1" != "stream" ]; then
  exit 1
fi
printf '{{"protocol":1}}\n'
while IFS= read -r _req; do
  printf '{{"size":4,"offset":0,"length":4,"mtime":{{"secs":1700000000,"nanos":0}},"keep_open":true}}\n'
  printf 'OKAY{{"done":true}}\n'
done
printf 'closed\n' > "{exited}"
"#,
                exited = exited_marker.display()
            ),
        )
        .unwrap();
        let fleet_toml = format!(
            "[machines.far]\ncommand = [\"/bin/sh\", {}, \"rpc\"]\n",
            serde_json::to_string(&script.to_string_lossy().into_owned()).unwrap(),
        );
        std::fs::write(paths.config_file("fleet.toml"), fleet_toml).unwrap();

        let node = Node::new(paths.clone(), legion_tools::registry());
        let ttl = Duration::from_millis(180);
        let fleet = Fleet::with_options(
            &paths,
            FleetOptions {
                idle_content_pipe_ttl: ttl,
                idle_reap_interval: Duration::from_millis(40),
                ..FleetOptions::default()
            },
        );

        let mut opened = fleet
            .open_content(
                &node,
                ContentRequest {
                    machine: Some("far".to_owned()),
                    path: "/a.bin".to_owned(),
                    offset: 0,
                    length: Some(4),
                    principal: "owner".to_owned(),
                    holder: Some("tok-a:h1".to_owned()),
                    door: Door::Http,
                    audit: false,
                    cancel: CancellationToken::new(),
                },
            )
            .await
            .unwrap();
        let reading = Instant::now();
        let mut out = Vec::new();
        opened.reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"OKAY");

        // Pipe should be warm right after completion, then reaped automatically past TTL without
        // any further request arriving.
        let closed = exited_marker.exists();
        assert!(
            !closed || reading.elapsed() >= ttl,
            "pipe closed before TTL"
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while !exited_marker.exists() {
            assert!(
                Instant::now() < deadline,
                "idle content pipe was not closed by background reaper after TTL"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        fleet.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn content_pipe_pool_enforces_fair_share_and_acquire_timeout() {
        let pool = Arc::new(ContentPipePool::new(4, 2, Duration::from_secs(60)));
        let cancel = CancellationToken::new();

        // Holder A acquires 2 permits (half of 4) and Holder B registers as a waiter while
        // remaining 2 permits are taken by Holder A first (all 4 occupied).
        let a1 = pool
            .acquire("holder-a", "pi", Duration::from_secs(1), &cancel)
            .await
            .unwrap();
        let a2 = pool
            .acquire("holder-a", "pi", Duration::from_secs(1), &cancel)
            .await
            .unwrap();
        let a3 = pool
            .acquire("holder-a", "pi", Duration::from_secs(1), &cancel)
            .await
            .unwrap();
        let a4 = pool
            .acquire("holder-a", "pi", Duration::from_secs(1), &cancel)
            .await
            .unwrap();

        // While all 4 are held, Holder B waiting with a short timeout gets ContentError::Busy
        // with retry_after_secs >= 1.
        let busy = pool
            .acquire("holder-b", "pi", Duration::from_millis(120), &cancel)
            .await
            .err()
            .expect("expected busy timeout");
        match busy {
            ContentError::Busy {
                retry_after_secs,
                error,
            } => {
                assert!(retry_after_secs >= 1);
                assert_eq!(error.code, ErrorCode::Busy);
            }
            other => panic!("expected ContentError::Busy, got {other:?}"),
        }

        // Now Holder B waits while Holder A also tries to grab a 5th permit; when one of Holder
        // A's permits drops (leaving A with 3 >= half=2), Holder A stays blocked and Holder B
        // wins the freed slot immediately.
        let pool_b = Arc::clone(&pool);
        let cancel_b = cancel.clone();
        let b_task = tokio::spawn(async move {
            pool_b
                .acquire("holder-b", "pi", Duration::from_secs(5), &cancel_b)
                .await
        });
        let pool_a = Arc::clone(&pool);
        let cancel_a = cancel.clone();
        let a_extra = tokio::spawn(async move {
            pool_a
                .acquire("holder-a", "pi", Duration::from_millis(400), &cancel_a)
                .await
        });
        let wait_deadline = Instant::now() + Duration::from_secs(60);
        while pool.waiter_count() < 2 {
            assert!(
                Instant::now() < wait_deadline,
                "timed out waiting for holder-b and holder-a extra waiters to register"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(a4);

        let b_permit = b_task.await.unwrap().expect("holder B must win freed slot");
        assert!(
            matches!(a_extra.await.unwrap(), Err(ContentError::Busy { .. })),
            "holder A must not exceed half capacity while holder B was waiting"
        );
        drop((a1, a2, a3, b_permit));
    }

    #[tokio::test]
    async fn transfer_pipe_takes_no_content_permit_and_has_no_per_target_cap() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::create_dir_all(paths.state_dir()).unwrap();

        #[cfg(unix)]
        let cmd_json = r#"["/bin/sh", "-c", "exec cat", "rpc"]"#;
        #[cfg(windows)]
        let cmd_json = r#"["cmd", "/C", "more", "rpc"]"#;

        std::fs::write(
            paths.config_dir().join("fleet.toml"),
            format!("[machines.pi]\ncommand = {cmd_json}\n"),
        )
        .unwrap();

        let config = ConfigStore::new(paths.config_dir());
        let fleet = Fleet::with_options(
            &paths,
            FleetOptions {
                max_content_pipes_per_target: 4,
                max_idle_content_pipes: 2,
                idle_content_pipe_ttl: Duration::from_secs(60),
                idle_reap_interval: Duration::from_secs(60),
                content_pipe_acquire_timeout: Duration::from_millis(100),
            },
        );
        let cancel = CancellationToken::new();

        // Exhaust every content pipe permit on `pi`.
        let slot = fleet.slot("pi");
        let mut content_permits = Vec::new();
        for _ in 0..4 {
            content_permits.push(
                slot.content_pipes
                    .acquire("holder-a", "pi", Duration::from_secs(1), &cancel)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(
            slot.content_pipes
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .active_total,
            4
        );

        // Opening 16 concurrent transfer stream pipes on `pi` succeeds immediately without taking
        // any content permit or hitting any per-target transfer cap.
        let mut pipes = Vec::new();
        for _ in 0..16 {
            let pipe = tokio::time::timeout(
                Duration::from_secs(5),
                fleet.open_pipe_for(&config, "tower", "pi", Subcommand::Stream, cancel.clone()),
            )
            .await
            .expect("transfer pipe open must not block on content pool or per-target cap")
            .unwrap();
            pipes.push(pipe);
        }
        assert_eq!(
            slot.content_pipes
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .active_total,
            4,
            "transfer pipes must not acquire content pool permits"
        );

        for pipe in pipes {
            pipe.close(Duration::from_millis(50)).await;
        }
        drop(content_permits);
        fleet.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_content_window_honors_bounded_range_in_one_frame_and_ramps_unbounded_reads() {
        use tokio::io::AsyncReadExt;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        let log_file = dir.path().join("frames.log");
        let max_win = MAX_REMOTE_CONTENT_WINDOW;
        let init_win = INITIAL_REMOTE_CONTENT_WINDOW;
        let over_max_len = max_win + 1024 * 1024;
        let file_size = usize::try_from(over_max_len + 1024 * 1024).unwrap();
        // Fake `legion stream` script that logs each requested `(offset, length)` and returns
        // zero-filled bytes of the requested size.
        let script = dir.path().join("window-logger.sh");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
if [ "$1" != "stream" ]; then
  exit 1
fi
printf '{{"protocol":1}}\n'
size={file_size}
while IFS= read -r req; do
  off=$(printf '%s' "$req" | sed -n 's/.*"offset":\([0-9]*\).*/\1/p')
  [ -z "$off" ] && off=0
  req_len=$(printf '%s' "$req" | sed -n 's/.*"length":\([0-9]*\).*/\1/p')
  avail=$((size - off))
  [ "$avail" -lt 0 ] && avail=0
  if [ -z "$req_len" ] || [ "$req_len" -gt "$avail" ]; then
    out_len=$avail
  else
    out_len=$req_len
  fi
  printf '%s %s\n' "$off" "$out_len" >> "{log_path}"
  printf '{{"size":%s,"offset":%s,"length":%s,"mtime":{{"secs":1700000000,"nanos":0}},"keep_open":true}}\n' "$size" "$off" "$out_len"
  head -c "$out_len" /dev/zero
  printf '{{"done":true}}\n'
done
"#,
                log_path = log_file.display()
            ),
        )
        .unwrap();
        let fleet_toml = format!(
            "[machines.far]\ncommand = [\"/bin/sh\", {}, \"rpc\"]\n",
            serde_json::to_string(&script.to_string_lossy().into_owned()).unwrap(),
        );
        std::fs::write(paths.config_file("fleet.toml"), fleet_toml).unwrap();

        let node = Node::new(paths.clone(), legion_tools::registry());
        let fleet = Fleet::new(&paths);

        let read_frames = |path: &std::path::Path| -> Vec<(u64, u64)> {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .map(|l| {
                    let mut it = l.split_whitespace();
                    (
                        it.next().unwrap().parse().unwrap(),
                        it.next().unwrap().parse().unwrap(),
                    )
                })
                .collect()
        };

        // 1. Bounded 1 MiB range (<= MAX_REMOTE_CONTENT_WINDOW) must issue exactly ONE frame.
        let mut opened = fleet
            .open_content(
                &node,
                ContentRequest {
                    machine: Some("far".to_owned()),
                    path: "/video.mp4".to_owned(),
                    offset: 131_072,
                    length: Some(1024 * 1024),
                    principal: "owner".to_owned(),
                    holder: None,
                    door: Door::Http,
                    audit: false,
                    cancel: CancellationToken::new(),
                },
            )
            .await
            .unwrap();
        let mut buf = Vec::new();
        opened.reader.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf.len(), 1024 * 1024);
        assert_eq!(read_frames(&log_file), vec![(131_072, 1024 * 1024)]);

        // 2. Bounded range exceeding MAX_REMOTE_CONTENT_WINDOW splits into MAX_REMOTE_CONTENT_WINDOW + remainder.
        std::fs::write(&log_file, "").unwrap();
        let mut opened = fleet
            .open_content(
                &node,
                ContentRequest {
                    machine: Some("far".to_owned()),
                    path: "/video.mp4".to_owned(),
                    offset: 0,
                    length: Some(over_max_len),
                    principal: "owner".to_owned(),
                    holder: None,
                    door: Door::Http,
                    audit: false,
                    cancel: CancellationToken::new(),
                },
            )
            .await
            .unwrap();
        buf.clear();
        opened.reader.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf.len(), usize::try_from(over_max_len).unwrap());
        assert_eq!(
            read_frames(&log_file),
            vec![(0, max_win), (max_win, over_max_len - max_win)]
        );

        // 3. Unbounded full read starts at INITIAL_REMOTE_CONTENT_WINDOW for TTFB, then doubles up
        //    to MAX_REMOTE_CONTENT_WINDOW.
        std::fs::write(&log_file, "").unwrap();
        let mut opened = fleet
            .open_content(
                &node,
                ContentRequest {
                    machine: Some("far".to_owned()),
                    path: "/video.mp4".to_owned(),
                    offset: 0,
                    length: None,
                    principal: "owner".to_owned(),
                    holder: None,
                    door: Door::Http,
                    audit: false,
                    cancel: CancellationToken::new(),
                },
            )
            .await
            .unwrap();
        buf.clear();
        opened.reader.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf.len(), file_size);
        let mut expected_unbounded = Vec::new();
        let mut off = 0u64;
        let mut win = init_win;
        let total = file_size as u64;
        while off < total {
            let take = (total - off).min(win);
            expected_unbounded.push((off, take));
            off += take;
            win = win.saturating_mul(2).min(max_win);
        }
        assert_eq!(read_frames(&log_file), expected_unbounded);

        fleet.close().await;
    }
}

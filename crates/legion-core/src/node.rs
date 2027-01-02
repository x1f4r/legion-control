//! The node: the one place a call is resolved, authorised, run and audited, whichever door it came
//! through.

use std::borrow::Cow;
use std::collections::hash_map::RandomState;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use legion_os::lock::{FileLock, LockMode};
pub use legion_proto::{CANCEL_GRACE, VERSION};
use legion_proto::{
    ErrorBody, ErrorCode, HelloParams, HelloResult, MAX_BEHALF, PROTOCOL, ToolList, ToolSpec,
};
use legion_wire::{PeerKey, canonical_tools, tools_hash};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::audit::{self, AuditLog, AuditPeer, Entry, Outcome};
use crate::config::{ConfigStore, NodeFile, NodeName, write_atomically};
use crate::ctx::{CallPeer, Ctx, Door, EventSink};
use crate::paths::Paths;
use crate::policy::Policy;
use crate::registry::{Registry, SourceCheck};
use crate::tool::Tool;

/// How often a running call looks whether its caller may still use the session, which is as often as
/// a running stream does.
const RECHECK: Duration = Duration::from_secs(2);
/// That it may not is confirmed this many times, this far apart, before it ends a running call, so a
/// file caught half written by an editor does not.
const CONFIRM: (usize, Duration) = (2, Duration::from_millis(200));

static BUILD: OnceLock<&'static str> = OnceLock::new();

/// The source revision this binary was built from (for example `a59ec0d12345` or
/// `a59ec0d12345, modified`), or `None` when built outside git without `LEGION_BUILD_REV`, or when
/// the running program never recorded one.
pub fn build() -> Option<&'static str> {
    BUILD.get().copied()
}

/// Records the source revision for [`build`]. The binary calls it first thing in `main`; the first
/// call wins. The revision is not compiled into this library, because every other crate depends on
/// it and each commit would then rebuild all of them.
pub fn record_build(revision: Option<&'static str>) {
    if let Some(revision) = revision {
        let _ = BUILD.set(revision);
    }
}

/// Formats the `legion --version` line for `version` and optional `build`.
pub fn format_version_line(version: &str, build: Option<&str>) -> String {
    match build.map(str::trim).filter(|b| !b.is_empty()) {
        Some(rev) => format!("legion {version} ({rev})"),
        None => format!("legion {version}"),
    }
}

/// One call, as a door hands it to [`Node::call`].
#[derive(Debug)]
pub struct Call {
    /// The tool's name.
    pub tool: String,
    /// The tool's arguments, as the caller sent them.
    pub args: Value,
    /// The principal the caller asked to act as (`--as`, or `as` in the request).
    pub as_principal: Option<String>,
    /// The door it came through.
    pub door: Door,
    /// The principal the door pinned, when it pinned one: `legion rpc --as`, an ssh key forced to
    /// `legion gate --as`, an HTTP token.
    pub pinned: Option<String>,
    /// The paired device name when the call arrived through `legion gate --as ... --device <name>`.
    pub device: Option<String>,
    /// The paired device's 32-hex pairing identifier when the call arrived through
    /// `legion gate --as ... --pairing <id>`.
    pub pairing_id: Option<String>,
    /// Cancelled by the door when the caller cancels.
    pub cancel: CancellationToken,
    /// Where the call's events go.
    pub events: EventSink,
    /// How many nodes have already forwarded this call; 0 when it started on this node.
    pub hops: u32,
    /// When the credential the call arrived with stops working, when it is one that does: an
    /// HTTP token with an expiry. Whatever the call makes on the caller's behalf, such as another
    /// token, may last no longer.
    pub credential_expires: Option<jiff::Timestamp>,
    /// Who it came from, when it came over the mesh.
    pub peer: Option<CallPeer>,
    /// For whom that one made it: the ids in the field `behalf` of the request.
    pub carried: Vec<PeerKey>,
}

impl Call {
    /// A call acting as whoever the door and the policy say, never cancelled, whose events are
    /// dropped; set the other fields to change that.
    pub fn new(door: Door, tool: impl Into<String>, args: Value) -> Call {
        Call {
            tool: tool.into(),
            args,
            as_principal: None,
            door,
            pinned: None,
            device: None,
            pairing_id: None,
            cancel: CancellationToken::new(),
            events: EventSink::discard(),
            hops: 0,
            credential_expires: None,
            peer: None,
            carried: Vec::new(),
        }
    }

    /// The machines and devices this call is made for: the one it came from, and then those its own
    /// call came from, each once and at most [`MAX_BEHALF`]. Empty for a person or a program on this
    /// machine, and for one that came by ssh.
    ///
    /// What a call creates may outlive it, so this is stored with it, and it goes along when the
    /// call is passed on to a further machine.
    pub fn behalf(&self) -> Vec<PeerKey> {
        let mut ids = Vec::new();
        for id in self
            .peer
            .iter()
            .map(|peer| peer.key)
            .chain(self.carried.iter().copied())
        {
            if ids.len() < MAX_BEHALF && !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    /// Whom the session is for that the call came in.
    pub fn caller(&self) -> Caller {
        Caller {
            pinned: self.pinned.clone(),
            pairing_id: self.pairing_id.clone(),
            peer: self.peer.clone(),
        }
    }
}

/// Whom a session is for, as far as that one can lose the right to it while it is open.
#[derive(Clone, Debug, Default)]
pub struct Caller {
    /// The principal the door pinned.
    pub pinned: Option<String>,
    /// The pairing identifier of a paired device.
    pub pairing_id: Option<String>,
    /// Who it is on the mesh, when it came that way.
    pub peer: Option<CallPeer>,
}

/// A running node. Cloning it is cheap and every clone is the same node, so each concurrent call
/// can hold its own.
#[derive(Clone, Debug)]
pub struct Node {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    paths: Paths,
    registry: Registry,
    config: ConfigStore,
    audit: AuditLog,
    host_name: NodeName,
    node_id: OnceLock<String>,
    /// The hash of the last list of tools, with those of its tools that are not built in. The others
    /// never change while the program runs.
    tools_hash: Mutex<Option<(Vec<ToolSpec>, Arc<str>)>>,
}

impl Node {
    /// A node over these directories offering these tools.
    ///
    /// The state directory is created now if it can be, so the first call has somewhere to write
    /// its audit line; if it cannot, every call says so on stderr and `meta.doctor` says why.
    pub fn new(paths: Paths, registry: Registry) -> Node {
        let _ = audit::create_private_dir_all(paths.state_dir());
        Node {
            inner: Arc::new(Inner {
                config: ConfigStore::new(paths.config_dir()),
                audit: AuditLog::new(&paths),
                host_name: NodeName::from_host(),
                node_id: OnceLock::new(),
                tools_hash: Mutex::new(None),
                paths,
                registry,
            }),
        }
    }

    /// Where the node keeps its files.
    pub fn paths(&self) -> &Paths {
        &self.inner.paths
    }

    /// The tools it offers.
    pub fn registry(&self) -> &Registry {
        &self.inner.registry
    }

    /// Its configuration files.
    pub fn config(&self) -> &ConfigStore {
        &self.inner.config
    }

    /// Its audit log.
    pub fn audit_log(&self) -> &AuditLog {
        &self.inner.audit
    }

    /// The node's name: the one `node.toml` gives, or the host's.
    ///
    /// A `node.toml` that does not parse fails the calls that read its other settings, and
    /// `meta.doctor` reports it; the name falls back to the host's meanwhile, because every call
    /// needs a name to record and a wrong one grants nothing.
    pub fn name(&self) -> String {
        match self.inner.config.get::<NodeFile>() {
            Ok(file) => file
                .name
                .as_ref()
                .map_or_else(|| self.inner.host_name.to_string(), NodeName::to_string),
            Err(_) => self.inner.host_name.to_string(),
        }
    }

    /// Whether `node.toml` sets `name` explicitly (`Some(true)`), omits `name` / does not exist
    /// (`Some(false)`), or could not be parsed (`None`, so callers never overwrite a broken file).
    pub fn name_explicit(&self) -> Option<bool> {
        self.inner
            .config
            .get::<NodeFile>()
            .ok()
            .map(|file| file.name.is_some())
    }

    /// Every tool's spec, sorted by name: built-in tools first, then any reloadable sources.
    /// Built-in tools always win if a source offers the same name.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tool_specs().into_iter().map(Cow::into_owned).collect()
    }

    /// Like [`Self::specs`], borrowing built-ins for callers that only read or serialize them.
    /// Each request still gets a fresh snapshot of every reloadable source.
    pub fn tool_specs(&self) -> Vec<Cow<'_, ToolSpec>> {
        let registry = self.registry();
        let mut specs: Vec<_> = registry.spec_refs().map(Cow::Borrowed).collect();
        let builtins = specs.len();
        for source in registry.sources() {
            specs.extend(
                source
                    .specs(self.paths(), registry)
                    .into_iter()
                    .map(Cow::Owned),
            );
        }
        if specs.len() > builtins {
            // Stable sorting keeps built-ins first, then sources in registration order.
            specs.sort_by(|a, b| a.name.cmp(&b.name));
            specs.dedup_by(|a, b| a.name == b.name);
        }
        specs
    }

    /// The answer to `tools`: [`tool_specs`](Self::tool_specs), or only that the list is the one
    /// whose hash the caller sent. The answer to a caller that sent none has no hash either, and is
    /// what it always was.
    pub fn tool_list(&self, if_hash: Option<&str>) -> ToolList<Cow<'_, ToolSpec>> {
        let tools = self.tool_specs();
        let Some(if_hash) = if_hash else {
            return tools.into();
        };
        let hash = self.hash_of(&tools);
        let same = *hash == *if_hash;
        ToolList {
            tools: if same { Vec::new() } else { tools },
            hash: Some(hash.to_string()),
            same,
        }
    }

    /// The hash the list of tools goes by right now, for a node that tells its peers before they ask
    /// for the list. Worked out once for each state of the registry.
    pub fn tools_hash(&self) -> String {
        self.hash_of(&self.tool_specs()).to_string()
    }

    fn hash_of(&self, tools: &[Cow<'_, ToolSpec>]) -> Arc<str> {
        let added = || {
            tools.iter().filter_map(|tool| match tool {
                Cow::Borrowed(_) => None,
                Cow::Owned(spec) => Some(spec),
            })
        };
        let mut last = self
            .inner
            .tools_hash
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((known, hash)) = &*last
            && known.iter().eq(added())
        {
            return Arc::clone(hash);
        }
        // Read back from the text a peer gets, so that a number which JSON does not carry exactly is
        // here what it is there.
        let text = serde_json::to_vec(&ToolList::from(tools.to_vec())).unwrap_or_default();
        let sent: Value = serde_json::from_slice(&text).unwrap_or_default();
        let hash: Arc<str> = tools_hash(&canonical_tools(&sent)).into();
        *last = Some((added().cloned().collect(), Arc::clone(&hash)));
        hash
    }

    /// One tool's spec, or the `unknown_tool` error a call to it would get.
    pub fn spec(&self, tool: &str) -> Result<ToolSpec, ErrorBody> {
        match self.resolve_tool(tool) {
            Some(found) => Ok(found.spec().clone()),
            None => {
                let name = self.name();
                Err(self.unknown_tool(tool, &name).with_machine(name))
            }
        }
    }

    /// Health checks reported by reloadable tool sources, for `meta.doctor`.
    pub fn source_checks(&self) -> Vec<SourceCheck> {
        let mut checks = Vec::new();
        for source in self.inner.registry.sources() {
            checks.extend(source.checks(&self.inner.paths, &self.inner.registry));
        }
        checks
    }

    /// Looks up a tool in the built-in registry first, then in reloadable sources.
    fn resolve_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if let Some(found) = self.inner.registry.get(name) {
            return Some(Arc::clone(found));
        }
        for source in self.inner.registry.sources() {
            if let Some(found) = source.get(&self.inner.paths, &self.inner.registry, name) {
                return Some(found);
            }
        }
        None
    }

    /// Answers a `hello`, refusing a client that speaks another protocol.
    ///
    /// Includes `node_id` only when the session's principal holds a role with the `admin` effect;
    /// callers without a pinned principal (local / owner SSH `legion rpc`) act as `owner`.
    pub fn hello(&self, params: &HelloParams) -> Result<HelloResult, ErrorBody> {
        self.hello_for(params, None)
    }

    /// Answers a `hello` for an optionally pinned principal (`legion gate --as` / `legion rpc --as`).
    pub fn hello_for(
        &self,
        params: &HelloParams,
        pinned: Option<&str>,
    ) -> Result<HelloResult, ErrorBody> {
        if params.protocol != PROTOCOL {
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                format!(
                    "This node speaks protocol {PROTOCOL}, and {} {} asked for protocol {}.",
                    params.client, params.version, params.protocol
                ),
            )
            .with_hint("Update legion on whichever side is older, so both speak the same protocol.")
            .with_machine(self.name())
            .with_details(serde_json::json!({"supported": [PROTOCOL]})));
        }
        Ok(self.hello_facts(pinned.unwrap_or(crate::policy::OWNER)))
    }

    /// What `hello` answers to a caller with this principal, for a node that says it to its peers
    /// before they ask.
    pub fn hello_facts(&self, principal: &str) -> HelloResult {
        let file = self.inner.config.get::<NodeFile>().ok();
        let system = file
            .as_ref()
            .and_then(|file| file.system.as_ref())
            .map(NodeName::to_string);
        // This system and every one it can restart into, as node.toml names them.
        let mut systems: Vec<String> = system.iter().cloned().collect();
        for target in file.iter().flat_map(|file| file.boot.keys()) {
            if !systems.contains(target) {
                systems.push(target.clone());
            }
        }
        let node_explicit = file.as_ref().map(|file| file.name.is_some());
        let allow_node_id = self.inner.config.get::<Policy>().is_ok_and(|policy| {
            policy
                .grant(principal, &self.inner.paths)
                .allows_effect(legion_proto::Effect::Admin)
        });
        HelloResult {
            node: self.name(),
            node_explicit,
            node_id: allow_node_id.then(|| self.node_id()).flatten(),
            version: VERSION.to_owned(),
            build: build().map(str::to_owned),
            protocol: PROTOCOL,
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            systems,
            system,
            boot_id: self.boot_id(),
        }
    }

    /// Persistent random identifier for this node's state directory (`<state_dir>/node-id`),
    /// created race-safely on first use. Returns `None` if the state directory is not writable.
    pub fn node_id(&self) -> Option<String> {
        if let Some(id) = self.inner.node_id.get() {
            return Some(id.clone());
        }
        let state_dir = self.inner.paths.state_dir();
        let id = load_or_create_node_id(state_dir)?;
        let _ = self.inner.node_id.set(id.clone());
        Some(id)
    }

    /// An identifier of the machine's current boot, which changes on every restart; `None` when
    /// the platform will not say.
    pub fn boot_id(&self) -> Option<String> {
        #[cfg(feature = "testing")]
        if let Some(file) = std::env::var_os("LEGION_TEST_BOOT_ID_FILE") {
            // Read on every call, so a test can change it under a running node.
            return std::fs::read_to_string(file)
                .ok()
                .map(|text| text.trim().to_owned());
        }
        legion_os::procid::boot_id().ok()
    }

    /// Runs one call on this node: decides who it acts as, checks that the policy allows it, runs
    /// the tool, and appends the call to the audit log, whatever came of it.
    ///
    /// `policy.toml` is read for every call, so an edit applies to the next one. A file that does
    /// not parse fails the call; nothing falls back to a default that could allow more. Only a peer
    /// on the mesh whose principal is `owner` still gets in then, to repair it. Whether the caller
    /// may still be here is looked up each time too, for a paired device and for a peer: one that
    /// was removed or is held back is refused, and a call it has running is stopped.
    ///
    /// Cancelling `call.cancel` cancels the tool's context, and the call ends with what the tool
    /// returns within [`CANCEL_GRACE`], or as `cancelled` when it has not returned by then.
    pub async fn call(&self, call: Call) -> Result<Value, ErrorBody> {
        let started = Instant::now();
        let name = self.name();
        let recorded_args = audit::redact(&call.args);
        let tool = call.tool.clone();
        let door = call.door;
        let device = call.device.clone();
        let peer = call.peer.as_ref().map(AuditPeer::from);

        let (principal, result) = self.run(&name, call).await;
        let result = result.map_err(|error| match error.machine {
            Some(_) => error,
            None => error.with_machine(name.clone()),
        });

        self.append_audit_entry(Entry {
            time: audit::now(),
            principal,
            door,
            device,
            peer,
            tool,
            target: name,
            outcome: match &result {
                Ok(_) => Outcome::Ok,
                Err(error) => Outcome::Error(error.code),
            },
            duration: (started.elapsed().as_secs_f64() * 1e6).round() / 1e6,
            args: recorded_args,
            message: result
                .as_ref()
                .err()
                .map(|error| audit::redact_message(&error.message)),
        })
        .await;
        result
    }

    /// Appends one routed or forwarded call to this node's audit log, applying the same redaction
    /// and stderr fallback as [`Node::call`].
    #[allow(clippy::too_many_arguments)]
    pub async fn record_audit(
        &self,
        target: String,
        principal: Option<String>,
        door: Door,
        tool: String,
        args: &Value,
        started: Instant,
        result: &Result<Value, ErrorBody>,
    ) {
        self.record_audit_with_device(target, principal, door, None, tool, args, started, result)
            .await;
    }

    /// Appends one call to this node's audit log, optionally recording the paired `device` name.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_audit_with_device(
        &self,
        target: String,
        principal: Option<String>,
        door: Door,
        device: Option<String>,
        tool: String,
        args: &Value,
        started: Instant,
        result: &Result<Value, ErrorBody>,
    ) {
        self.append_audit_entry(Entry {
            time: audit::now(),
            principal,
            door,
            device,
            peer: None,
            tool,
            target,
            outcome: match result {
                Ok(_) => Outcome::Ok,
                Err(error) => Outcome::Error(error.code),
            },
            duration: (started.elapsed().as_secs_f64() * 1e6).round() / 1e6,
            args: audit::redact(args),
            message: result
                .as_ref()
                .err()
                .map(|error| audit::redact_message(&error.message)),
        })
        .await;
    }

    /// Appends one call to this node's audit log synchronously (for callers already running inside
    /// `spawn_blocking`), applying the same redaction and stderr fallback as
    /// [`Node::record_audit_with_device`].
    #[allow(clippy::too_many_arguments)]
    pub fn record_audit_blocking(
        &self,
        target: String,
        principal: Option<String>,
        door: Door,
        device: Option<String>,
        tool: String,
        args: &Value,
        started: Instant,
        result: &Result<Value, ErrorBody>,
    ) {
        let entry = Entry {
            time: audit::now(),
            principal,
            door,
            device,
            peer: None,
            tool,
            target,
            outcome: match result {
                Ok(_) => Outcome::Ok,
                Err(error) => Outcome::Error(error.code),
            },
            duration: (started.elapsed().as_secs_f64() * 1e6).round() / 1e6,
            args: audit::redact(args),
            message: result
                .as_ref()
                .err()
                .map(|error| audit::redact_message(&error.message)),
        };
        if let Err(error) = self.inner.audit.append(&entry) {
            let problem = format!(
                "legion: the call ran, but it could not be written to the audit log {}: {error}\n",
                self.inner.audit.path().display()
            );
            let _ = std::io::Write::write_all(&mut std::io::stderr(), problem.as_bytes());
        }
    }

    async fn append_audit_entry(&self, entry: Entry) {
        let log = self.inner.audit.clone();
        let written = tokio::task::spawn_blocking(move || log.append(&entry)).await;
        // stderr is for people; a call whose audit line is lost still happened, so it is reported
        // there rather than turned into a failure of the call.
        let problem = match written {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!(
                "legion: the call ran, but it could not be written to the audit log {}: {error}\n",
                self.inner.audit.path().display()
            )),
            Err(error) => Some(format!("legion: writing the audit log failed: {error}\n")),
        };
        if let Some(problem) = problem {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), problem.as_bytes());
        }
    }

    /// Whether whoever a session is for may still ask for anything, which is `Ok` for everybody who is
    /// neither a paired device nor a peer on the mesh.
    ///
    /// Removing a device or a machine, or holding a device back until the owner has confirmed it,
    /// ends its sessions, but one can outlive that: its process could not be ended, or the change
    /// came from another machine. So each request asks, as it asks the policy. [`Node::call`] does so
    /// itself; a door asks before answering anything else, and a router before forwarding a call.
    pub fn check_caller(&self, caller: &Caller) -> Result<(), ErrorBody> {
        let registry = &self.inner.registry;
        let unable = |who: &str| {
            Err(ErrorBody::new(
                ErrorCode::Internal,
                format!(
                    "This node has no way to tell whether the {who} may still use it, so its call is refused."
                ),
            ))
        };
        let device = match (&caller.pairing_id, registry.pairing_check()) {
            (None, _) => Ok(()),
            (Some(id), Some(check)) => check(&self.inner.paths, &self.inner.config, id),
            (Some(_), None) => unable("paired device"),
        };
        device
            .and_then(|()| match (&caller.peer, registry.peer_check()) {
                (None, _) => Ok(()),
                (Some(_), None) => unable("machine it came from"),
                (Some(peer), Some(check)) => match &caller.pinned {
                    Some(principal) => check(peer, principal),
                    // Nobody from the network is the owner for want of another name.
                    None => Err(ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "It was not said who {} is here, so its call is refused.",
                            peer.name
                        ),
                    )),
                },
            })
            .map_err(|error| error.with_machine(self.name()))
    }

    /// Does `work`, which is a call of `tool`, and ends it when its caller may no longer use the
    /// session before it is done: `cancel` is cancelled, and after [`CANCEL_GRACE`] at the latest the
    /// call fails as `denied`, whatever it has come to by then.
    pub async fn while_allowed<T>(
        &self,
        tool: &str,
        caller: &Caller,
        cancel: &CancellationToken,
        work: impl Future<Output = Result<T, ErrorBody>>,
    ) -> Result<T, ErrorBody> {
        let may_end = caller.pairing_id.is_some() || caller.peer.is_some();
        if !may_end || self.inner.registry.finishes(tool) {
            return work.await;
        }
        tokio::pin!(work);
        let mut error = tokio::select! {
            biased;
            result = &mut work => return result,
            error = self.gone(caller) => error,
        };
        cancel.cancel();
        let _ = tokio::time::timeout(CANCEL_GRACE, &mut work).await;
        if error.code == ErrorCode::Denied {
            error.message = format!("{} Its call to {tool} was stopped.", error.message);
        }
        Err(error)
    }

    /// Waits until the caller may no longer use its session, and returns why.
    async fn gone(&self, caller: &Caller) -> ErrorBody {
        let (confirmations, pause) = CONFIRM;
        loop {
            tokio::time::sleep(RECHECK).await;
            let mut checked = self.check_caller(caller);
            for _ in 0..confirmations {
                if checked.is_ok() {
                    break;
                }
                tokio::time::sleep(pause).await;
                checked = self.check_caller(caller);
            }
            if let Err(error) = checked {
                return error;
            }
        }
    }

    /// Who a call acts as on this node, and the policy that says so, if its caller may still ask for
    /// anything. An error comes with the principal to record the call under, once there is one.
    ///
    /// [`Node::call`] asks this itself, and a router before it forwards a call.
    pub fn principal_of(
        &self,
        call: &Call,
    ) -> Result<(Arc<Policy>, String), (Option<String>, ErrorBody)> {
        self.check_caller(&call.caller())
            .map_err(|error| (call.pinned.clone(), error))?;
        let requested = call.as_principal.as_deref();
        let is_device = call.device.is_some() || call.pairing_id.is_some();
        let (policy, principal) = match (&call.peer, call.pinned.as_deref()) {
            (Some(_), Some(pinned)) => {
                let (policy, broken) = Policy::load_or_owner_only(&self.inner.config);
                let principal = if is_device {
                    policy.resolve(requested, Some(pinned))
                } else {
                    policy.resolve_peer(pinned, requested.unwrap_or(pinned))
                };
                // A name may only be unknown because the file that has it cannot be read.
                (policy, principal.map_err(|error| broken.unwrap_or(error)))
            }
            (_, pinned) => {
                let policy = self
                    .inner
                    .config
                    .get::<Policy>()
                    .map_err(|error| (call.pinned.clone(), error))?;
                let principal = policy.resolve(requested, pinned);
                (policy, principal)
            }
        };
        match principal {
            Ok(principal) => Ok((policy, principal)),
            // Recorded as the caller it is, not as whoever it asked to be.
            Err(error) => {
                let caller = call.pinned.as_deref();
                let caller = caller.unwrap_or_else(|| policy.default_principal());
                Err((Some(caller.to_owned()), error))
            }
        }
    }

    /// Everything [`Node::call`] does but the audit: the principal, once known, and the outcome.
    async fn run(&self, name: &str, call: Call) -> (Option<String>, Result<Value, ErrorBody>) {
        let (policy, principal) = match self.principal_of(&call) {
            Ok(found) => found,
            Err((caller, error)) => return (caller, Err(error)),
        };
        let Some(tool) = self.resolve_tool(&call.tool) else {
            return (Some(principal), Err(self.unknown_tool(&call.tool, name)));
        };
        let grant = match tool.authorize(
            &policy,
            &principal,
            call.pairing_id.as_deref(),
            &self.inner.paths,
            &call.args,
        ) {
            Ok(grant) => grant,
            Err(error) => return (Some(principal), Err(error)),
        };
        if call.cancel.is_cancelled() {
            return (Some(principal), Err(cancelled(&call.tool)));
        }

        let behalf = call.behalf();
        let caller = call.caller();
        let ctx = Ctx {
            node: self.clone(),
            name: name.to_owned(),
            door: call.door,
            device: call.device,
            pairing_id: call.pairing_id,
            grant,
            cancel: call.cancel.clone(),
            events: call.events,
            hops: call.hops,
            credential_expires: call.credential_expires,
            peer: call.peer,
            behalf,
        };
        let work = async {
            let work = tool.call(&ctx, call.args);
            tokio::pin!(work);
            tokio::select! {
                result = &mut work => result,
                () = call.cancel.cancelled() => {
                    // The tool sees the same token through its context. A result it had ready when
                    // the cancel came, or returns after cleaning up, is the call's result.
                    match tokio::time::timeout(CANCEL_GRACE, &mut work).await {
                        Ok(result) => result,
                        Err(_) => Err(cancelled(&call.tool)),
                    }
                }
            }
        };
        let result = self
            .while_allowed(&call.tool, &caller, &call.cancel, work)
            .await;
        (Some(principal), result)
    }

    fn unknown_tool(&self, tool: &str, name: &str) -> ErrorBody {
        let family = tool.split('.').next().unwrap_or_default();
        let registry = self.registry();
        let same_family = |known: &str| known.split('.').next() == Some(family);
        let mut siblings: Vec<_> = registry
            .names()
            .filter(|known| same_family(known))
            .map(str::to_owned)
            .collect();
        for source in registry.sources() {
            for spec in source.specs(self.paths(), registry) {
                if same_family(&spec.name) {
                    siblings.push(spec.name);
                }
            }
        }
        siblings.sort_unstable();
        siblings.dedup();
        let hint = if siblings.is_empty() {
            "`legion tools` lists the tools there are.".to_owned()
        } else {
            format!("The {family} tools here are {}.", siblings.join(", "))
        };
        ErrorBody::new(
            ErrorCode::UnknownTool,
            format!("There is no tool called {tool} on {name}."),
        )
        .with_hint(hint)
    }
}

fn cancelled(tool: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Cancelled,
        format!("The call to {tool} was cancelled before it finished."),
    )
}

/// Persistent node identifier stored in `<state_dir>/node-id` (32 lower-case hex characters).
const NODE_ID_FILE: &str = "node-id";
const NODE_ID_LOCK_FILE: &str = "node-id.lock";
const NODE_ID_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

fn valid_node_id(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn generate_node_id(state_dir: &std::path::Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"legion-node-id-v1:");
    for salt in 0u64..4 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(salt);
        hasher.update(&h.finish().to_le_bytes());
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&std::process::id().to_le_bytes());
    hasher.update(state_dir.as_os_str().as_encoded_bytes());
    let hex = hasher.finalize().to_hex();
    hex.as_str()[..32].to_owned()
}

fn load_or_create_node_id(state_dir: &std::path::Path) -> Option<String> {
    let id_path = state_dir.join(NODE_ID_FILE);
    if let Ok(raw) = std::fs::read_to_string(&id_path) {
        let trimmed = raw.trim();
        if valid_node_id(trimmed) {
            return Some(trimmed.to_owned());
        }
    }
    std::fs::create_dir_all(state_dir).ok()?;
    let lock_path = state_dir.join(NODE_ID_LOCK_FILE);
    let _held =
        FileLock::acquire_timeout(&lock_path, LockMode::Exclusive, NODE_ID_LOCK_TIMEOUT).ok()?;
    if let Ok(raw) = std::fs::read_to_string(&id_path) {
        let trimmed = raw.trim();
        if valid_node_id(trimmed) {
            return Some(trimmed.to_owned());
        }
    }
    let generated = generate_node_id(state_dir);
    let content = format!("{generated}\n");
    write_atomically(&id_path, content.as_bytes()).ok()?;
    Some(generated)
}

#[cfg(test)]
mod tests {
    use legion_proto::HelloParams;

    use super::*;

    fn hello_params() -> HelloParams {
        HelloParams {
            client: "test".to_owned(),
            version: "0".to_owned(),
            protocol: PROTOCOL,
        }
    }

    #[test]
    fn hello_names_the_system_its_targets_and_the_boot() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::new(Paths::under(dir.path()), Registry::new());
        let bare = node.hello(&hello_params()).unwrap();
        assert_eq!(bare.node_explicit, Some(false));
        assert!(bare.node_id.as_deref().is_some_and(valid_node_id));
        let second_node = Node::new(Paths::under(dir.path()), Registry::new());
        assert_eq!(second_node.node_id(), bare.node_id);
        let other_dir = tempfile::tempdir().unwrap();
        let other_node = Node::new(Paths::under(other_dir.path()), Registry::new());
        assert_ne!(other_node.node_id(), bare.node_id);
        assert_eq!(bare.build.as_deref(), build());
        assert_eq!(bare.system, None);
        assert!(bare.systems.is_empty());
        assert_eq!(bare.boot_id, node.boot_id());
        if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            assert!(bare.boot_id.is_some_and(|id| !id.is_empty()));
        }

        assert_eq!(format_version_line("0.1.0", None), "legion 0.1.0");
        assert_eq!(
            format_version_line("0.1.0", Some("a59ec0d12345")),
            "legion 0.1.0 (a59ec0d12345)"
        );
        assert_eq!(
            format_version_line("0.1.0", Some("a59ec0d12345, modified")),
            "legion 0.1.0 (a59ec0d12345, modified)"
        );

        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(
            dir.path().join("config").join("node.toml"),
            "system = \"linux\"\nbusy = \"none\"\n[boot.windows]\nefi_label = \"Windows Boot Manager\"\n[boot.linux]\narm = [\"a\"]\nverify = [\"v\"]\n",
        )
        .unwrap();
        let named = node.hello(&hello_params()).unwrap();
        assert_eq!(named.node_explicit, Some(false));
        assert_eq!(named.system.as_deref(), Some("linux"));
        assert_eq!(named.systems, ["linux", "windows"]);

        std::fs::write(
            dir.path().join("config").join("node.toml"),
            "name = \"studio\"\n",
        )
        .unwrap();
        let explicit = node.hello(&hello_params()).unwrap();
        assert_eq!(explicit.node, "studio");
        assert_eq!(explicit.node_explicit, Some(true));

        std::fs::write(dir.path().join("config").join("node.toml"), "name = 3\n").unwrap();
        let broken = node.hello(&hello_params()).unwrap();
        assert_eq!(broken.node_explicit, None);

        // `node_id` is returned only to principals whose role allows `Effect::Admin`.
        std::fs::write(
            dir.path().join("config").join("node.toml"),
            "name = \"studio\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config").join("policy.toml"),
            "[roles.observer]\n\
             allow = [\"effect:read\"]\n\
             [roles.device-operator]\n\
             allow = [\"effect:read\", \"effect:write\"]\n\
             [roles.keeper]\n\
             allow = [\"effect:read\", \"effect:admin\"]\n\
             [principals.viewer]\n\
             role = \"observer\"\n\
             [principals.\"device:phone\"]\n\
             role = \"device-operator\"\n\
             [principals.\"device:admin-pad\"]\n\
             role = \"keeper\"\n",
        )
        .unwrap();
        assert!(
            node.hello_for(&hello_params(), None)
                .unwrap()
                .node_id
                .is_some()
        );
        assert!(
            node.hello_for(&hello_params(), Some("owner"))
                .unwrap()
                .node_id
                .is_some()
        );
        assert!(
            node.hello_for(&hello_params(), Some("device:admin-pad"))
                .unwrap()
                .node_id
                .is_some()
        );
        assert_eq!(
            node.hello_for(&hello_params(), Some("viewer"))
                .unwrap()
                .node_id,
            None
        );
        assert_eq!(
            node.hello_for(&hello_params(), Some("device:phone"))
                .unwrap()
                .node_id,
            None
        );
    }

    #[test]
    fn what_hello_says_is_known_before_anybody_asks() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::new(Paths::under(dir.path()), Registry::new());
        for (principal, pinned) in [("owner", None), ("owner", Some("owner")), ("x", Some("x"))] {
            let asked = node.hello_for(&hello_params(), pinned).unwrap();
            assert_eq!(node.hello_facts(principal), asked);
            assert_eq!(asked.node_id.is_some(), principal == "owner");
        }
    }
}

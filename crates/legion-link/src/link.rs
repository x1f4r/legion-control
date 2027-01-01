//! High-level JSON-in, JSON-out [`Link`] facade held by a GUI shell or controller app.
//!
//! [`Link`] holds any number of paired (or local) nodes from a serializable [`LinkConfig`], opens
//! sessions lazily, reuses live sessions, reconnects once when a session died before sending a
//! request, cancels in-flight calls by caller-chosen call id, and closes idle sessions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use legion_proto::{
    CallParams, ErrorBody, ErrorCode, Event, EventSink, FanOut, MachineOutcome, Target,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "ssh")]
use crate::content::{BoxStreamRead, BoxStreamWrite, CAP_STREAM_RELAY_TUNNEL, read_bounded_line};
use crate::content::{
    CAP_STREAM_RELAY, CONTENT_STREAM_BUF_BYTES, ContentStream, ContentStreamOptions,
    DEFAULT_MAX_PARKED_STREAMS, ParkedStreamPool, StreamOpenError, greet_raw_stream,
    handshake_get_relayed, handshake_get_with_route,
};
use crate::invite::{Enrolled, SshTarget, SshTimeouts};
use crate::put::{
    PUT_STREAM_BUF_BYTES, PutRequest, PutStream, handshake_put_relayed, handshake_put_with_route,
    validate_blake3_hash,
};
use crate::relay_gate::{Reach, RelayGate, gate_refusal};
use crate::session::{CallError, Session};

/// Default idle duration after which unused sessions are closed (matches `legion serve`).
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// A failed open this slow answers every request that waited for it. Each would otherwise wait out
/// the same timeout again in its turn, so four requests to a machine that is off took four timeouts.
/// A quick failure costs little to repeat and may have been a passing one, so it is not shared.
const SLOW_OPEN: Duration = Duration::from_secs(1);

/// Default duration to remember that a learned node has not received this device yet (falling back
/// to a relay without retrying direct SSH auth on every call).
pub const DEFAULT_UNSYNCED_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// Maximum number of configured nodes (paired plus learned) and machines accepted from a single
/// `device.endpoint` answer.
pub const MAX_CONFIGURED_NODES: usize = 64;

/// Maximum number of candidate hosts accepted per learned machine.
pub const MAX_ENDPOINT_HOSTS: usize = 8;

/// Minimum interval between forced SSH session reconnects triggered by persistent sshd channel
/// refusals while local stream permits are free.
pub const DEFAULT_CHANNEL_REFUSED_RECONNECT_COOLDOWN: Duration = Duration::from_secs(60);

/// Maximum number of pinned host keys accepted per learned machine.
pub const MAX_ENDPOINT_HOST_KEYS: usize = 8;

/// Maximum byte length of a learned `node`, `user`, or `host` field.
pub const MAX_ENDPOINT_FIELD_LEN: usize = 255;

/// Maximum byte length of a single learned OpenSSH host key line.
pub const MAX_ENDPOINT_HOST_KEY_LEN: usize = 4096;

/// How a routed [`Link::call_machine`] call reached its target machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Route {
    /// Connected directly to the target machine.
    Direct,
    /// Relayed through another trusted node (`on: <machine>`).
    Relay {
        /// Name of the node that relayed the call.
        via: String,
    },
}

/// Outcome of a routed call on [`Link`], pairing the JSON tool result with the [`Route`] taken.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoutedValue {
    /// Tool result JSON returned by the target machine.
    pub value: Value,
    /// Route taken to reach the target machine.
    pub route: Route,
}

impl RoutedValue {
    /// The node that answered for `machine`: the machine itself, or the relay that carried it.
    fn answering(&self, machine: &str) -> String {
        match &self.route {
            Route::Direct => machine.to_owned(),
            Route::Relay { via } => via.clone(),
        }
    }
}

/// Observed runtime reachability status for a machine known to [`Link`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MachineRouteStatus {
    /// Reached directly (or configured for direct connection with no refusal observed).
    Direct,
    /// Currently reached by relaying through `via`.
    Relay {
        /// Relay node name.
        via: String,
    },
    /// Learned entry exists, but direct SSH auth was refused (`device_removed_or_unknown`): the
    /// introducer has not yet passed this device on to it.
    NotSyncedYet {
        /// Trusted node that introduced this machine, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        introducer: Option<String>,
        /// Relay node currently used to reach this machine, if one answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
    },
    /// A trusted node reported different host keys than the ones pinned for this machine.
    IdentityChanged {
        /// Trusted node that reported the changed host keys.
        reported_by: String,
    },
}

/// Serializable configuration for [`Link`]: paired or local nodes plus the device's OpenSSH
/// private key string. The caller persists this JSON document in app storage.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkConfig {
    /// OpenSSH private key string for this device (used for SSH nodes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    /// Nodes this controller knows how to reach.
    #[serde(default)]
    pub nodes: Vec<NodeLink>,
    /// Machine names explicitly forgotten by the user; `learn` skips these until the user pairs
    /// with them directly or clears them explicitly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forgotten_nodes: Vec<String>,
    /// Ratcheted machines whose entries were dropped with a forgotten introducer. Another
    /// introducer may teach them again, and they come back ratcheted, so forgetting one
    /// introducer never hands a machine back to unsealed relays. A record goes when the machine
    /// is configured again (carrying the ratchet itself) or the user forgets it by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ratchet_memory: Vec<RatchetMemory>,
}

/// A ratcheted machine whose entry is gone, by name and pinned host keys: see
/// [`LinkConfig::ratchet_memory`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatchetMemory {
    /// The machine's name when its entry was dropped.
    pub node: String,
    /// Its pinned host keys then, as `"<algo> <base64>"` without comments. Records saved before
    /// keys were stored this way may still hold whole key lines; [`RatchetMemory::matches`] reads
    /// both.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_keys: Vec<String>,
}

impl RatchetMemory {
    fn of(entry: &NodeLink) -> Self {
        Self {
            node: entry.node.clone(),
            host_keys: entry
                .target
                .as_ref()
                .map(|t| canonical_host_keys(&t.host_keys).into_iter().collect())
                .unwrap_or_default(),
        }
    }

    /// Whether `entry` is the remembered machine: the same name, or any of the same host keys.
    /// Keys compare by algorithm and key alone, so a key line taught again with another comment,
    /// or none, is still the same key.
    fn matches(&self, entry: &NodeLink) -> bool {
        self.node == entry.node
            || entry.target.as_ref().is_some_and(|t| {
                !canonical_host_keys(&t.host_keys)
                    .is_disjoint(&canonical_host_keys(&self.host_keys))
            })
    }
}

impl fmt::Debug for LinkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkConfig")
            .field(
                "device_key",
                &self.device_key.as_ref().map(|_| "<redacted>"),
            )
            .field("nodes", &self.nodes)
            .field("forgotten_nodes", &self.forgotten_nodes)
            .field("ratchet_memory", &self.ratchet_memory)
            .finish()
    }
}

impl LinkConfig {
    /// Adds or replaces a node entry by name. Adding a directly paired node clears any prior
    /// forgotten marker for that machine.
    ///
    /// A machine in [`LinkConfig::ratchet_memory`] comes back ratcheted.
    pub fn upsert_node(&mut self, mut entry: NodeLink) {
        if entry.origin == NodeOrigin::Paired {
            self.clear_forgotten(&entry.node);
        }
        // Only an entry reached over SSH can be ratcheted; a local entry leaves the record for
        // the machine it names.
        if entry.target.is_some() {
            self.recall_ratchet(&mut entry);
        }
        if let Some(existing) = self.nodes.iter_mut().find(|n| n.node == entry.node) {
            if entry.target.is_some() {
                entry.sealed |= existing.sealed;
            }
            *existing = entry;
        } else {
            self.nodes.push(entry);
        }
    }

    /// Removes a node entry by name, returning `true` if one was removed.
    pub fn remove_node(&mut self, node: &str) -> bool {
        let before = self.nodes.len();
        self.nodes.retain(|n| n.node != node);
        self.nodes.len() != before
    }

    /// Forgets `node`, records it in [`LinkConfig::forgotten_nodes`] so `learn` will not re-add it
    /// automatically, drops any learned entries whose `learned_from` was `node` (without marking
    /// those dependents forgotten so another paired introducer may re-learn them, but remembering
    /// any ratchet they had in [`LinkConfig::ratchet_memory`]), and strips any
    /// pending identity changes or conflicts that `node` reported on remaining paired or learned
    /// entries (promoting a remaining conflict from another introducer or clearing the change).
    ///
    /// Returns every node name removed from [`LinkConfig::nodes`] (`node` first when present, then
    /// any dropped learned dependents).
    pub fn forget_node(&mut self, node: &str) -> Vec<String> {
        let mut removed = Vec::new();
        if self.remove_node(node) {
            removed.push(node.to_owned());
        }
        // Forgetting a machine by name forgets its ratchet too; its dependents keep theirs.
        self.ratchet_memory.retain(|memory| memory.node != node);
        let dependents: Vec<NodeLink> = self
            .nodes
            .iter()
            .filter(|n| n.origin == NodeOrigin::Learned && n.learned_from.as_deref() == Some(node))
            .cloned()
            .collect();
        for dependent in &dependents {
            self.remember_ratchet(dependent);
        }
        let dependents: Vec<String> = dependents.into_iter().map(|n| n.node).collect();
        if !dependents.is_empty() {
            self.nodes.retain(|n| {
                !(n.origin == NodeOrigin::Learned && n.learned_from.as_deref() == Some(node))
            });
            removed.extend(dependents);
        }
        for entry in &mut self.nodes {
            let Some(mut pending) = entry.identity_changed.take() else {
                continue;
            };
            pending.conflicts.retain(|c| c.reported_by != node);
            if pending.reported_by == node {
                if !pending.conflicts.is_empty() {
                    let promoted = pending.conflicts.remove(0);
                    entry.identity_changed = Some(PendingIdentityChange {
                        target: promoted.target,
                        reported_by: promoted.reported_by,
                        conflicts: pending.conflicts,
                    });
                }
            } else {
                entry.identity_changed = Some(pending);
            }
        }
        if !node.is_empty() && !self.forgotten_nodes.iter().any(|n| n == node) {
            self.forgotten_nodes.push(node.to_owned());
            self.forgotten_nodes.sort();
        }
        removed
    }

    /// Engages `entry`'s ratchet if [`LinkConfig::ratchet_memory`] remembers it, and drops the
    /// record, since the entry now carries the ratchet itself.
    pub(crate) fn recall_ratchet(&mut self, entry: &mut NodeLink) {
        let before = self.ratchet_memory.len();
        self.ratchet_memory.retain(|memory| !memory.matches(entry));
        if self.ratchet_memory.len() != before {
            entry.sealed = true;
        }
    }

    /// Remembers that `entry`, about to be dropped, was ratcheted (see
    /// [`LinkConfig::ratchet_memory`]). Holds at most [`MAX_CONFIGURED_NODES`] records, the
    /// newest last.
    fn remember_ratchet(&mut self, entry: &NodeLink) {
        if !entry.sealed {
            return;
        }
        self.ratchet_memory
            .retain(|memory| memory.node != entry.node);
        self.ratchet_memory.push(RatchetMemory::of(entry));
        let excess = self
            .ratchet_memory
            .len()
            .saturating_sub(MAX_CONFIGURED_NODES);
        self.ratchet_memory.drain(..excess);
    }

    /// Clears a forgotten marker for `node` so it may be learned again.
    pub fn clear_forgotten(&mut self, node: &str) {
        self.forgotten_nodes.retain(|n| n != node);
    }

    /// Returns `true` when `node` was explicitly forgotten by the user.
    pub fn is_forgotten(&self, node: &str) -> bool {
        self.forgotten_nodes.iter().any(|n| n == node)
    }

    /// Validates and applies a pending identity change on a learned node, verifying that
    /// `expected_fingerprints` matches the pending target's host keys and that no conflicting
    /// reports or host-key overlaps exist.
    pub fn apply_accept_identity_change(
        &mut self,
        node: &str,
        expected_fingerprints: &[String],
    ) -> Result<NodeLink, ErrorBody> {
        let idx = self
            .nodes
            .iter()
            .position(|n| n.node == node)
            .ok_or_else(|| {
                ErrorBody::new(
                    ErrorCode::NotFound,
                    format!("No node named {node:?} is configured."),
                )
            })?;
        if self.nodes[idx].origin == NodeOrigin::Paired {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "Cannot accept a learned identity change for directly paired node {node:?}."
                ),
            )
            .with_hint(
                "If this machine's SSH identity really changed, pair with it again directly.",
            )
            .with_machine(node));
        }
        let pending = self.nodes[idx].identity_changed.clone().ok_or_else(|| {
            ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("Node {node:?} does not have a pending identity change."),
            )
            .with_machine(node)
        })?;
        if !pending.conflicts.is_empty() {
            return Err(ErrorBody::new(
                ErrorCode::Conflict,
                format!(
                    "Conflicting identity reports exist for {node:?}; cannot accept automatically."
                ),
            )
            .with_hint("Dismiss the warning or pair with this machine directly.")
            .with_machine(node));
        }
        let expected_set: BTreeSet<String> = expected_fingerprints
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let pending_fps: BTreeSet<String> = pending
            .target
            .host_keys
            .iter()
            .filter_map(|line| public_key_fingerprint(line))
            .collect();
        if expected_set.is_empty() || pending_fps != expected_set {
            return Err(ErrorBody::new(
                ErrorCode::Conflict,
                format!(
                    "Pending identity fingerprints for {node:?} do not match what was reviewed."
                ),
            )
            .with_hint("Reload the machine's connection details and review the current fingerprints before accepting.")
            .with_machine(node));
        }
        let pending_keys = canonical_host_keys(&pending.target.host_keys);
        let overlaps_other = self.nodes.iter().enumerate().any(|(i, other)| {
            i != idx
                && other
                    .target
                    .as_ref()
                    .is_some_and(|t| !canonical_host_keys(&t.host_keys).is_disjoint(&pending_keys))
        });
        if overlaps_other {
            return Err(ErrorBody::new(
                ErrorCode::Conflict,
                format!(
                    "Pending host keys for {node:?} overlap another configured machine's pinned keys."
                ),
            )
            .with_hint("Dismiss this report and verify the machine's identity directly.")
            .with_machine(node));
        }
        let entry = &mut self.nodes[idx];
        entry.target = Some(pending.target);
        entry.learned_from = Some(pending.reported_by);
        entry.identity_changed = None;
        Ok(entry.clone())
    }

    /// Clears a pending identity-change warning on `node` without altering its pinned target.
    pub fn apply_dismiss_identity_change(&mut self, node: &str) -> Result<NodeLink, ErrorBody> {
        let entry = self
            .nodes
            .iter_mut()
            .find(|n| n.node == node)
            .ok_or_else(|| {
                ErrorBody::new(
                    ErrorCode::NotFound,
                    format!("No node named {node:?} is configured."),
                )
            })?;
        if entry.identity_changed.is_none() {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("Node {node:?} does not have a pending identity change."),
            )
            .with_machine(node));
        }
        entry.identity_changed = None;
        Ok(entry.clone())
    }

    /// Desktop discovery can learn SSH endpoints through the local CLI before the app
    /// itself has ever paired. Keep those pins for later, but continue addressing each
    /// machine through the local CLI until the app has a key for direct connections.
    fn direct_node(&self, name: &str) -> Option<&NodeLink> {
        let entry = self.node(name)?;
        if self.device_key.is_none()
            && entry.origin == NodeOrigin::Learned
            && !entry.sealed
            && let Some(source) = entry.learned_from.as_deref().and_then(|n| self.node(n))
            && source.local_program.is_some()
            && source.target.is_none()
        {
            return None;
        }
        Some(entry)
    }

    /// Looks up a configured node by name.
    pub fn node(&self, name: &str) -> Option<&NodeLink> {
        self.nodes.iter().find(|n| n.node == name)
    }
}

/// How a [`NodeLink`] entry was obtained.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeOrigin {
    /// Paired directly by the user via an invite (or a local desktop pipe).
    #[default]
    Paired,
    /// Learned from another already-trusted node via `device.endpoint`.
    Learned,
}

impl NodeOrigin {
    fn is_paired(&self) -> bool {
        matches!(self, Self::Paired)
    }
}

/// A differing endpoint report received while another pending change was already recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictingIdentityReport {
    /// Differing SSH target reported for the machine.
    pub target: SshTarget,
    /// Directly paired node whose authenticated session reported this target.
    pub reported_by: String,
}

/// Pending host-key or endpoint change reported by `device.endpoint` for an already known node.
///
/// Old pinned host keys remain active in [`NodeLink::target`] until the caller explicitly accepts
/// the change via [`Link::accept_identity_change`] (learned nodes only) or dismisses it via
/// [`Link::dismiss_identity_change`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIdentityChange {
    /// New SSH connection target (carrying the newly reported host keys or endpoint details).
    pub target: SshTarget,
    /// Directly paired node whose authenticated session reported this change.
    pub reported_by: String,
    /// Additional differing reports received while this change was pending; when non-empty,
    /// acceptance is blocked until the user dismisses or pairs directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<ConflictingIdentityReport>,
}

/// One paired introducer's description of a machine involved in a [`LearnDisagreement`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisagreementReport {
    /// Directly paired node that reported this endpoint.
    pub reported_by: String,
    /// Endpoint target reported by `reported_by`.
    pub target: SshTarget,
}

/// Two or more directly paired introducers returned differing endpoint descriptions for `machine`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnDisagreement {
    /// Machine name that was not pinned because paired introducers disagreed.
    pub machine: String,
    /// Conflicting endpoint reports, sorted by `reported_by`.
    pub reports: Vec<DisagreementReport>,
}

/// Structured reason why a learned `device.endpoint` answer was rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnRejection {
    /// Fleet machine name whose endpoint answer was rejected.
    pub machine: String,
    /// Machine-readable reason code: `"name_mismatch"`, `"malformed_endpoint"`,
    /// `"shared_host_keys"`, or `"too_many"`.
    pub code: String,
    /// Technical explanation of why the endpoint was rejected.
    pub reason: String,
    /// Paired introducer that reported the rejected endpoint, if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_by: Option<String>,
}

/// Summary returned by [`Link::learn`] and [`Link::learn_from`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnReport {
    /// First directly paired node whose authenticated session answered `device.endpoint`.
    pub introducer: String,
    /// All directly paired nodes whose authenticated sessions answered `device.endpoint`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub introducers: Vec<String>,
    /// Newly learned machines added to [`LinkConfig`].
    pub added: Vec<String>,
    /// Existing learned machines whose non-pin connection details (hosts/port/user) changed.
    pub updated: Vec<String>,
    /// Already known machines whose reported host keys differed from their saved pins (or whose
    /// route changed via a different introducer); old pins were kept and the entries were marked
    /// with [`NodeLink::identity_changed`].
    pub identity_changed: Vec<String>,
    /// New machines that were not pinned because two or more paired introducers reported
    /// differing endpoints or host keys for them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disagreements: Vec<String>,
    /// Detailed per-introducer reports for each machine listed in [`LearnReport::disagreements`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disagreement_details: Vec<LearnDisagreement>,
    /// Machines that returned an error during `device.endpoint` fan-out.
    pub unreachable: Vec<String>,
    /// Machines whose `device.endpoint` reply failed validation (for example mismatched node name,
    /// disallowed host address, overlapping host keys, or malformed host keys).
    pub rejected: Vec<String>,
    /// Structured rejection reasons for each rejected machine (sorted by machine name).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_details: Vec<LearnRejection>,
}

/// One node entry inside [`LinkConfig`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeLink {
    /// Name of the node (lookup key passed to [`Link::hello`], [`Link::tools`], [`Link::call`]).
    pub node: String,
    /// Pinned SSH connection target for remote nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<SshTarget>,
    /// Local `legion` executable path for the desktop `local` child-process pipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_program: Option<String>,
    /// Principal this controller acts as on the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// Whether this entry was paired directly or learned from another trusted node.
    #[serde(default, skip_serializing_if = "NodeOrigin::is_paired")]
    pub origin: NodeOrigin,
    /// Name of the trusted node that introduced this learned entry, if learned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_from: Option<String>,
    /// Non-`None` when a later `device.endpoint` answer reported different host keys for this
    /// already known machine. Old pins stay in `target` until accepted explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_changed: Option<PendingIdentityChange>,
    /// `true` once this controller has completed at least one end-to-end encrypted ("sealed")
    /// relayed session to this node. Once set, the controller refuses to fall back to the legacy
    /// unsealed `relay` path for this node.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sealed: bool,
}

impl NodeLink {
    /// Creates a directly paired SSH node entry.
    pub fn ssh(node: impl Into<String>, target: SshTarget, principal: Option<String>) -> Self {
        NodeLink {
            node: node.into(),
            target: Some(target),
            local_program: None,
            principal,
            origin: NodeOrigin::Paired,
            learned_from: None,
            identity_changed: None,
            sealed: false,
        }
    }

    /// Creates a learned SSH node entry introduced by `learned_from`.
    pub fn learned(
        node: impl Into<String>,
        target: SshTarget,
        principal: Option<String>,
        learned_from: impl Into<String>,
    ) -> Self {
        NodeLink {
            node: node.into(),
            target: Some(target),
            local_program: None,
            principal,
            origin: NodeOrigin::Learned,
            learned_from: Some(learned_from.into()),
            identity_changed: None,
            sealed: false,
        }
    }

    /// Creates a local desktop node entry backed by spawning `<program> rpc`.
    pub fn local(node: impl Into<String>, program: impl Into<String>) -> Self {
        NodeLink {
            node: node.into(),
            target: None,
            local_program: Some(program.into()),
            principal: None,
            origin: NodeOrigin::Paired,
            learned_from: None,
            identity_changed: None,
            sealed: false,
        }
    }

    /// Returns `true` when two entries use the same transport target and principal.
    fn same_transport(&self, other: &Self) -> bool {
        self.node == other.node
            && self.target == other.target
            && self.local_program == other.local_program
            && self.principal == other.principal
    }
}

impl From<Enrolled> for NodeLink {
    fn from(enrolled: Enrolled) -> Self {
        NodeLink::ssh(enrolled.node, enrolled.target, Some(enrolled.principal))
    }
}

/// Tuning options for [`Link`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkOptions {
    /// Close an open session once it has been idle with no active calls for at least this long.
    pub idle_timeout: Duration,
    /// Connect, handshake, and keepalive timeouts (used by SSH and local pipes alike).
    pub ssh_timeouts: SshTimeouts,
    /// How long to remember a learned node whose direct auth failed with
    /// `device_removed_or_unknown` before trying direct SSH again.
    pub unsynced_backoff: Duration,
    /// Whether `learn` accepts loopback hosts (`localhost`, `*.localhost`, `127.0.0.0/8`, `::1`).
    ///
    /// Defaults to `false` so a remote node cannot redirect a controller to a local service;
    /// intended only for tests and debug-only loopback harnesses.
    pub allow_loopback_endpoints: bool,
    /// Maximum number of parked content streams retained on this link before the least recently
    /// parked stream is closed.
    pub max_parked_streams: usize,
    /// Minimum cooldown between session reconnects triggered when sshd keeps refusing new stream
    /// channels while local stream permits are free.
    pub channel_refused_reconnect_cooldown: Duration,
}

impl Default for LinkOptions {
    fn default() -> Self {
        LinkOptions {
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            ssh_timeouts: SshTimeouts::default(),
            unsynced_backoff: DEFAULT_UNSYNCED_BACKOFF,
            allow_loopback_endpoints: false,
            max_parked_streams: DEFAULT_MAX_PARKED_STREAMS,
            channel_refused_reconnect_cooldown: DEFAULT_CHANNEL_REFUSED_RECONNECT_COOLDOWN,
        }
    }
}

/// Custom session opener hook (useful for embedding custom transports or unit testing).
pub type SessionOpener = Arc<
    dyn Fn(
            NodeLink,
            Option<String>,
            CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<Session, ErrorBody>> + Send>>
        + Send
        + Sync,
>;

/// Optional callback fired whenever [`Link`] updates persisted config state on its own (such as
/// engaging a node's sealed-session ratchet after its first completed sealed session).
pub type ConfigChangeHook = Arc<dyn Fn(LinkConfig) + Send + Sync>;

/// High-level controller handle that manages lazy, reused, idle-reaped sessions to paired nodes.
///
/// Cloning is cheap and shares the same session pool and active-call table.
#[derive(Clone)]
pub struct Link {
    inner: Arc<LinkInner>,
}

struct LinkInner {
    config: Mutex<LinkConfig>,
    options: LinkOptions,
    opener: SessionOpener,
    on_config_change: Mutex<Option<ConfigChangeHook>>,
    /// Serializes `pair`, `forget`, and `learn` mutations so device key generation, forgetting,
    /// and endpoint learning never race.
    mutation_lock: tokio::sync::Mutex<()>,
    /// Nodes currently running an in-flight `pair` or `restore_pairing` exchange on this [`Link`],
    /// preventing two concurrent pairings for the same machine from racing and storing an earlier
    /// reply over a later replacement.
    #[cfg(feature = "ssh")]
    pairing_nodes: Mutex<HashSet<String>>,
    slots: Mutex<HashMap<String, Arc<NodeSlot>>>,
    /// Sessions displaced by a config update while callers may still hold clones; reaped by
    /// `close_idle` once no caller holds a reference or in-flight call, or closed by `forget`.
    retired: Mutex<Vec<LiveSession>>,
    /// Counts [`Link::note_resumed`] calls, so an open that straddles one can tell its session
    /// may predate the suspend.
    resume_epoch: std::sync::atomic::AtomicU64,
    /// Ends an open nobody has asked for yet ([`Link::warm`]).
    warming: Mutex<CancellationToken>,
    active_calls: Mutex<HashMap<String, CancellationToken>>,
    /// Learned nodes that rejected our device key with `device_removed_or_unknown`; bypassed in
    /// favour of a relay until the recorded deadline.
    unsynced_until: Mutex<HashMap<String, Instant>>,
    /// Last observed runtime route status per machine.
    routes: Mutex<HashMap<String, MachineRouteStatus>>,
    /// Per-link LRU pool capping parked content streams.
    parked_streams: Arc<ParkedStreamPool>,
    /// Last timestamp per machine when persistent sshd channel refusals with free permits triggered
    /// a session reconnect (rate-limited to at most once per cooldown window).
    channel_refused_reconnect_at: Mutex<HashMap<String, Instant>>,
    reaper_started: AtomicBool,
}

struct NodeSlot {
    open_lock: tokio::sync::Mutex<()>,
    current: Mutex<Option<LiveSession>>,
    /// The last direct open that failed slowly, for the requests that waited for it.
    last_failure: Mutex<Option<FailedOpen>>,
}

/// A direct open that found nobody at the machine's endpoint and took [`SLOW_OPEN`] to do so.
struct FailedOpen {
    at: tokio::time::Instant,
    entry: NodeLink,
    resume_epoch: u64,
    error: ErrorBody,
}

impl NodeSlot {
    /// The error of an open of `entry` that ended after this request asked at `asked_at`, unless
    /// the device was resumed since that open began.
    fn failed_since(
        &self,
        asked_at: tokio::time::Instant,
        entry: &NodeLink,
        resume_epoch: u64,
    ) -> Option<ErrorBody> {
        self.last_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .filter(|failure| {
                failure.at > asked_at
                    && failure.resume_epoch == resume_epoch
                    && failure.entry.same_transport(entry)
            })
            .map(|failure| failure.error.clone())
    }
}

#[derive(Clone)]
struct LiveSession {
    session: Arc<Session>,
    config_snapshot: NodeLink,
    /// `None` for a direct session; `Some(relay)` for a sealed session running inside a relayed
    /// `op: "tunnel"` through `relay`.
    via: Option<String>,
    last_used: Arc<Mutex<Instant>>,
    in_flight: Arc<AtomicUsize>,
    stream_capabilities: Arc<Mutex<Option<Vec<String>>>>,
}

impl LiveSession {
    fn route(&self) -> Route {
        match &self.via {
            None => Route::Direct,
            Some(via) => Route::Relay { via: via.clone() },
        }
    }

    fn route_status(&self) -> MachineRouteStatus {
        match &self.via {
            None => MachineRouteStatus::Direct,
            Some(via) => MachineRouteStatus::Relay { via: via.clone() },
        }
    }

    fn matches_content_policy(&self, policy: &ContentRoutePolicy) -> bool {
        match policy {
            ContentRoutePolicy::Any => true,
            ContentRoutePolicy::DirectOnly => self.via.is_none(),
            ContentRoutePolicy::RelayOnly(relay) => self.via.as_deref() == Some(relay.as_str()),
            ContentRoutePolicy::DirectOrRelay(relay) => {
                self.via.is_none() || self.via.as_deref() == Some(relay.as_str())
            }
        }
    }

    fn touch(&self) {
        *self
            .last_used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    }

    fn record_stream_capabilities(&self, caps: Vec<String>) {
        let mut guard = self
            .stream_capabilities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_mut() {
            None => {
                let mut unique = BTreeSet::new();
                for cap in caps {
                    unique.insert(cap);
                }
                *guard = Some(unique.into_iter().collect());
            }
            Some(existing) => {
                for cap in caps {
                    if !existing.iter().any(|e| e == &cap) {
                        existing.push(cap);
                    }
                }
                existing.sort();
            }
        }
    }

    fn stream_capabilities(&self) -> Option<Vec<String>> {
        self.stream_capabilities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn acquire_flight(&self) -> InFlightGuard {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        self.touch();
        InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            last_used: Arc::clone(&self.last_used),
        }
    }

    fn is_idle_for(&self, timeout: Duration) -> bool {
        if self.in_flight.load(Ordering::Acquire) != 0 {
            return false;
        }
        self.last_used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .elapsed()
            >= timeout
    }
}

struct InFlightGuard {
    in_flight: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        *self
            .last_used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ActiveCallGuard {
    active_calls: Arc<LinkInner>,
    id: String,
}

impl Drop for ActiveCallGuard {
    fn drop(&mut self) {
        self.active_calls
            .active_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

#[cfg(feature = "ssh")]
struct PairingNodeGuard {
    inner: Arc<LinkInner>,
    node: String,
}

#[cfg(feature = "ssh")]
impl PairingNodeGuard {
    fn try_acquire(inner: &Arc<LinkInner>, node: &str) -> Result<Self, ErrorBody> {
        let mut active = inner
            .pairing_nodes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !active.insert(node.to_owned()) {
            return Err(ErrorBody::new(
                ErrorCode::Busy,
                format!("Pairing with {node} is already in progress."),
            )
            .with_machine(node)
            .with_hint("Wait for the current pairing attempt to finish, then try again.")
            .with_details(json!({ crate::DETAIL_SENT: false })));
        }
        Ok(Self {
            inner: Arc::clone(inner),
            node: node.to_owned(),
        })
    }
}

#[cfg(feature = "ssh")]
impl Drop for PairingNodeGuard {
    fn drop(&mut self) {
        self.inner
            .pairing_nodes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.node);
    }
}

/// Restricts which route(s) [`Link::open_content_with_policy`] may use to reach a target machine.
///
/// Used by ticketed content servers to bind a ticket strictly to the paired relay (or upgraded
/// direct entry) that minted it so a reopen never silently crosses into another paired fleet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ContentRoutePolicy {
    /// Normal routing: direct entry first when configured, falling back across all relay candidates.
    #[default]
    Any,
    /// Direct entry only; never fall back to any relay.
    DirectOnly,
    /// Relay strictly through the named configured node; never try a direct entry or another relay.
    RelayOnly(String),
    /// Direct entry first, with relay fallback restricted strictly to the single named relay.
    DirectOrRelay(String),
}

impl Link {
    #[cfg(test)]
    async fn wait_session_dead(&self, node: &str, step: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let alive = {
                let slot = self
                    .inner
                    .slots
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(node)
                    .cloned();
                slot.is_some_and(|s| {
                    s.current
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(|live| live.session.is_alive())
                })
            };
            if !alive {
                return;
            }
            assert!(Instant::now() < deadline, "timed out while {step}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    /// Creates a new [`Link`] from `config` using default [`LinkOptions`].
    pub fn new(config: LinkConfig) -> Self {
        Self::with_options(config, LinkOptions::default())
    }

    /// Creates a new [`Link`] from `config` with custom [`LinkOptions`].
    pub fn with_options(config: LinkConfig, options: LinkOptions) -> Self {
        let opener: SessionOpener = Arc::new(move |entry, device_key, cancel| {
            Box::pin(default_open_session(entry, device_key, options, cancel))
        });
        Self::with_opener(config, options, opener)
    }

    /// Creates a new [`Link`] backed by a custom [`SessionOpener`].
    pub fn with_opener(config: LinkConfig, options: LinkOptions, opener: SessionOpener) -> Self {
        Link {
            inner: Arc::new(LinkInner {
                config: Mutex::new(config),
                options,
                opener,
                on_config_change: Mutex::new(None),
                mutation_lock: tokio::sync::Mutex::new(()),
                #[cfg(feature = "ssh")]
                pairing_nodes: Mutex::new(HashSet::new()),
                slots: Mutex::new(HashMap::new()),
                retired: Mutex::new(Vec::new()),
                resume_epoch: std::sync::atomic::AtomicU64::new(0),
                warming: Mutex::new(CancellationToken::new()),
                active_calls: Mutex::new(HashMap::new()),
                unsynced_until: Mutex::new(HashMap::new()),
                routes: Mutex::new(HashMap::new()),
                parked_streams: Arc::new(ParkedStreamPool::new(options.max_parked_streams)),
                channel_refused_reconnect_at: Mutex::new(HashMap::new()),
                reaper_started: AtomicBool::new(false),
            }),
        }
    }

    /// Returns a snapshot of the current [`LinkConfig`] (e.g. for persistence).
    pub fn config(&self) -> LinkConfig {
        self.inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Registers a hook called whenever [`Link`] updates persisted per-node state internally
    /// (for example setting [`NodeLink::sealed`] after a node's first sealed relayed session).
    pub fn set_on_config_change(&self, hook: ConfigChangeHook) {
        *self
            .inner
            .on_config_change
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
    }

    /// Runs `f` with the configuration locked: the same lock [`Link::mark_node_sealed`] takes to
    /// engage a ratchet, so nothing `f` reads can change until it returns. `f` must not block.
    pub(crate) fn with_config_locked<T>(&self, f: impl FnOnce(&LinkConfig) -> T) -> T {
        let cfg = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&cfg)
    }

    #[cfg(any(feature = "ssh", test))]
    pub(crate) fn mark_node_sealed(&self, machine: &str) {
        let updated = {
            let mut cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = cfg.nodes.iter_mut().find(|n| n.node == machine) else {
                return;
            };
            if entry.sealed {
                return;
            }
            entry.sealed = true;
            cfg.clone()
        };
        self.forget_unsealed_route_state(machine);
        let hook = self
            .inner
            .on_config_change
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(updated);
        }
    }

    /// Parses `invite_text`, ensures this [`Link`] has a device key (generating one on first use
    /// and never replacing an existing key), enrols with the node under `device_name`, and updates
    /// the live [`LinkConfig`] in place.
    ///
    /// Callers can persist the updated configuration afterwards via [`Link::config`] and call the
    /// newly paired node immediately without rebuilding [`Link`]. If enrolment fails, the live
    /// configuration is left unchanged.
    #[cfg(feature = "ssh")]
    pub async fn pair(&self, invite_text: &str, device_name: &str) -> Result<Enrolled, ErrorBody> {
        self.pair_cancellable(invite_text, device_name, CancellationToken::new())
            .await
    }

    /// Like [`Link::pair`], but stops waiting when `cancel` is triggered. Once enrolment succeeds,
    /// the confirmed pairing is never discarded. If enrolment was recovered via the pinned-key
    /// probe, also runs [`Link::learn`] immediately so learned fleet routes are populated.
    #[cfg(feature = "ssh")]
    pub async fn pair_cancellable(
        &self,
        invite_text: &str,
        device_name: &str,
        cancel: CancellationToken,
    ) -> Result<Enrolled, ErrorBody> {
        self.pair_cancellable_with_learn(invite_text, device_name, cancel)
            .await
            .map(|(enrolled, _)| enrolled)
    }

    /// Like [`Link::pair_cancellable`], also returning the [`LearnReport`] when a recovered
    /// pairing triggered [`Link::learn`] so callers (such as app persistence) can record learned
    /// routes and any introducer disagreements without repeating the network call.
    #[cfg(feature = "ssh")]
    pub async fn pair_cancellable_with_learn(
        &self,
        invite_text: &str,
        device_name: &str,
        cancel: CancellationToken,
    ) -> Result<(Enrolled, Option<LearnReport>), ErrorBody> {
        self.pair_with_learn(
            invite_text,
            device_name,
            cancel,
            |invite, key, name, timeouts, allow_auth_failed_recovery, cancel| async move {
                crate::invite::enrol_with_recovery(
                    &invite,
                    &key,
                    &name,
                    timeouts,
                    cancel,
                    allow_auth_failed_recovery,
                )
                .await
            },
        )
        .await
    }

    #[cfg(all(test, feature = "ssh"))]
    async fn pair_with<F, Fut>(
        &self,
        invite_text: &str,
        device_name: &str,
        cancel: CancellationToken,
        enrol_fn: F,
    ) -> Result<Enrolled, ErrorBody>
    where
        F: FnOnce(
            crate::invite::Invite,
            crate::key::DeviceKey,
            String,
            SshTimeouts,
            bool,
            CancellationToken,
        ) -> Fut,
        Fut: Future<Output = Result<Enrolled, ErrorBody>>,
    {
        self.pair_with_learn(invite_text, device_name, cancel, enrol_fn)
            .await
            .map(|(enrolled, _)| enrolled)
    }

    #[cfg(feature = "ssh")]
    async fn pair_with_learn<F, Fut>(
        &self,
        invite_text: &str,
        device_name: &str,
        cancel: CancellationToken,
        enrol_fn: F,
    ) -> Result<(Enrolled, Option<LearnReport>), ErrorBody>
    where
        F: FnOnce(
            crate::invite::Invite,
            crate::key::DeviceKey,
            String,
            SshTimeouts,
            bool,
            CancellationToken,
        ) -> Fut,
        Fut: Future<Output = Result<Enrolled, ErrorBody>>,
    {
        let invite = crate::invite::Invite::parse(invite_text)?;
        let name = device_name.trim();
        if name.is_empty() || name.chars().any(|c| c.is_control()) {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                "Device name must be a non-empty single-line string.",
            )
            .with_hint("Pass a short label such as `phone` or `tablet`."));
        }
        if cancel.is_cancelled() {
            return Err(ErrorBody::new(
                ErrorCode::Cancelled,
                format!("Enrolment with {} was cancelled.", invite.node),
            )
            .with_machine(&invite.node)
            .with_details(json!({ crate::DETAIL_SENT: false })));
        }
        let _pairing_guard = PairingNodeGuard::try_acquire(&self.inner, &invite.node)?;

        // Hold `mutation_lock` only while reading local config before the network exchange so
        // `forget` and other local mutations are never blocked while waiting for the node.
        let (existing_key, already_paired_same_principal) = {
            let _mutation_guard = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(ErrorBody::new(
                        ErrorCode::Cancelled,
                        format!("Enrolment with {} was cancelled.", invite.node),
                    )
                    .with_machine(&invite.node)
                    .with_details(json!({ crate::DETAIL_SENT: false })));
                }
                guard = self.inner.mutation_lock.lock() => guard,
            };
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let already = cfg.nodes.iter().any(|n| {
                n.node == invite.node
                    && n.origin == NodeOrigin::Paired
                    && n.principal.as_deref() == Some(invite.principal.as_str())
            });
            (cfg.device_key.clone(), already)
        };
        let (device_key, generated_pem) = match existing_key {
            Some(pem) => (crate::key::DeviceKey::from_openssh(&pem)?, None),
            None => {
                let key = crate::key::DeviceKey::generate()?;
                let pem = key.to_openssh()?;
                (key, Some(pem))
            }
        };

        let enrolled = enrol_fn(
            invite,
            device_key,
            name.to_owned(),
            self.inner.options.ssh_timeouts,
            !already_paired_same_principal,
            cancel,
        )
        .await?;

        let entry = NodeLink::from(enrolled.clone());
        {
            let _mutation_guard = self.inner.mutation_lock.lock().await;
            {
                let mut cfg = self
                    .inner
                    .config
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if cfg.device_key.is_none()
                    && let Some(pem) = generated_pem
                {
                    cfg.device_key = Some(pem);
                }
                cfg.upsert_node(entry);
            }

            // Retire any cached session for this node so the next call opens cleanly with the fresh
            // enrolment (while leaving any in-flight call untouched until it completes).
            self.clear_route_state(&enrolled.node);
            self.retire_node(&enrolled.node);
        }

        // A recovered pairing arrived via the pinned-key `meta.whoami` probe rather than the
        // direct enrolment reply, so it lacks fleet info. Run `learn()` immediately so learned
        // fleet routes are populated just like a normal pairing.
        let learn_report = if enrolled.recovered {
            self.learn().await.ok()
        } else {
            None
        };
        Ok((enrolled, learn_report))
    }

    /// Restores an existing pairing on the node named in `invite_text` by authenticating with this
    /// [`Link`]'s saved device key against the invite's pinned host keys and verifying
    /// `meta.whoami` reports `expected_principal`.
    #[cfg(feature = "ssh")]
    pub async fn restore_pairing(
        &self,
        invite_text: &str,
        expected_principal: &str,
        device_name: &str,
        cancel: CancellationToken,
    ) -> Result<Enrolled, ErrorBody> {
        self.restore_pairing_with_learn(invite_text, expected_principal, device_name, cancel)
            .await
            .map(|(enrolled, _)| enrolled)
    }

    /// Like [`Link::restore_pairing`], also returning the [`LearnReport`] from the immediate
    /// post-restore [`Link::learn`] call.
    #[cfg(feature = "ssh")]
    pub async fn restore_pairing_with_learn(
        &self,
        invite_text: &str,
        expected_principal: &str,
        device_name: &str,
        cancel: CancellationToken,
    ) -> Result<(Enrolled, Option<LearnReport>), ErrorBody> {
        let invite = crate::invite::Invite::parse(invite_text)?;
        let name = device_name.trim();
        if name.is_empty() || name.chars().any(|c| c.is_control()) {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                "Device name must be a non-empty single-line string.",
            )
            .with_hint("Pass a short label such as `phone` or `tablet`."));
        }
        let expected = expected_principal.trim();
        if expected.chars().any(|c| c.is_control()) {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                "Existing principal must be a single-line string.",
            ));
        }
        if cancel.is_cancelled() {
            return Err(ErrorBody::new(
                ErrorCode::Cancelled,
                format!("Restoring pairing with {} was cancelled.", invite.node),
            )
            .with_machine(&invite.node)
            .with_details(json!({ crate::DETAIL_SENT: false })));
        }
        let _pairing_guard = PairingNodeGuard::try_acquire(&self.inner, &invite.node)?;

        let existing_key = {
            let _mutation_guard = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(ErrorBody::new(
                        ErrorCode::Cancelled,
                        format!("Restoring pairing with {} was cancelled.", invite.node),
                    )
                    .with_machine(&invite.node)
                    .with_details(json!({ crate::DETAIL_SENT: false })));
                }
                guard = self.inner.mutation_lock.lock() => guard,
            };
            self.inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .device_key
                .clone()
        };
        let Some(pem) = existing_key else {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                "This device does not have a saved key to restore.",
            )
            .with_machine(&invite.node));
        };
        let device_key = crate::key::DeviceKey::from_openssh(&pem)?;

        let enrolled = crate::invite::restore_pairing(
            &invite,
            &device_key,
            name,
            expected,
            self.inner.options.ssh_timeouts,
            cancel,
        )
        .await?;

        let entry = NodeLink::from(enrolled.clone());
        {
            let _mutation_guard = self.inner.mutation_lock.lock().await;
            {
                let mut cfg = self
                    .inner
                    .config
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                cfg.upsert_node(entry);
            }
            self.clear_route_state(&enrolled.node);
            self.retire_node(&enrolled.node);
        }

        let learn_report = self.learn().await.ok();
        Ok((enrolled, learn_report))
    }

    /// Stores a validated OpenSSH device key in the live [`LinkConfig`] in place without closing
    /// existing sessions.
    ///
    /// Intended for callers that persist a newly generated key before calling [`Link::pair`].
    /// Setting the same key again is a no-op; attempting to replace a different existing key
    /// returns `conflict`.
    #[cfg(feature = "ssh")]
    pub fn set_device_key(&self, pem: String) -> Result<(), ErrorBody> {
        let _ = crate::key::DeviceKey::from_openssh(&pem)?;
        let mut cfg = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = &cfg.device_key
            && existing != &pem
        {
            return Err(ErrorBody::new(
                ErrorCode::Conflict,
                "A different device key is already configured on this link.",
            ));
        }
        cfg.device_key = Some(pem);
        Ok(())
    }

    /// Adds or updates a node entry in the live config. If its connection details changed, any
    /// existing session to that node will be replaced on next use.
    ///
    /// Upserting a ratcheted entry over an unsealed one engages the ratchet the same way
    /// [`Link::mark_node_sealed`] does.
    pub fn upsert_node(&self, entry: NodeLink) {
        let machine = entry.node.clone();
        let became_sealed = {
            let mut cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let was_sealed = cfg.node(&machine).is_some_and(|n| n.sealed);
            cfg.upsert_node(entry);
            !was_sealed && cfg.node(&machine).is_some_and(|n| n.sealed)
        };
        if became_sealed {
            self.forget_unsealed_route_state(&machine);
        }
    }

    /// Closes any live or retired sessions for `node` (and any learned entries introduced by it),
    /// removes them from [`LinkConfig`], and records `node` in [`LinkConfig::forgotten_nodes`] so
    /// subsequent `learn` calls will not re-add it automatically. Returns `true` if `node` was
    /// configured.
    ///
    /// Keeps the device key intact so other paired nodes continue working and future pairings
    /// reuse the same device identity.
    pub async fn forget(&self, node: &str) -> bool {
        let _mutation_guard = self.inner.mutation_lock.lock().await;
        let removed_nodes = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .forget_node(node);
        let removed_self = removed_nodes.iter().any(|n| n == node);
        for evicted in &removed_nodes {
            self.clear_route_state(evicted);
            self.evict(evicted).await;
        }
        if !removed_self {
            self.clear_route_state(node);
            self.evict(node).await;
        }
        self.inner
            .routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, status| {
                !matches!(
                    status,
                    MachineRouteStatus::IdentityChanged { reported_by } if reported_by == node
                )
            });
        removed_self
    }

    /// Removes a node from the config and closes any live session to it (equivalent to
    /// [`Link::forget`]).
    pub async fn remove_node(&self, node: &str) -> bool {
        self.forget(node).await
    }

    /// Learns direct SSH endpoints for every answering machine in the fleet by asking every
    /// reachable directly paired node for `device.endpoint` on all the machines it reaches (`on:
    /// "all"` while nothing is ratcheted; split as `endpoints_via` describes once something is).
    ///
    /// Rules enforced before updating [`LinkConfig`]:
    /// - Only directly paired nodes (`NodeOrigin::Paired`) may act as introducers; learned nodes
    ///   are never queried as introducers.
    /// - Each answer's `node` field must match the machine key it is filed under, obey count and
    ///   length caps, use allowed host addresses, and not overlap any other machine's pinned keys.
    /// - When two or more paired nodes answer, a new machine is pinned only when all answering
    ///   paired nodes agree on its host keys; disagreement is recorded in
    ///   [`LearnReport::disagreements`] instead of pinning.
    /// - A learned answer never replaces the pinned host keys (or target) of a directly paired
    ///   node; a differing key report is recorded as information only.
    /// - A different introducer cannot silently rewrite a learned node's hosts, port, user, or
    ///   provenance; it is held as a pending change until explicitly accepted or dismissed.
    /// - Re-reporting old keys from a single introducer does not clear a pending warning; only
    ///   explicit dismissal or agreement across two or more reachable paired introducers clears it.
    pub async fn learn(&self) -> Result<LearnReport, ErrorBody> {
        let _mutation_guard = self.inner.mutation_lock.lock().await;
        let paired_candidates = self.paired_introducers();
        if paired_candidates.is_empty() {
            return Err(ErrorBody::new(
                ErrorCode::NotFound,
                "No directly paired nodes are available to learn fleet endpoints from.",
            )
            .with_hint("Pair with at least one machine directly first."));
        }
        let mut batches: Vec<(String, Value)> = Vec::new();
        let mut last_err: Option<ErrorBody> = None;
        for candidate in paired_candidates {
            match self.endpoints_via(&candidate).await {
                Ok(value) => batches.push((candidate, value)),
                Err(err) => {
                    let retry = is_unsent_connect_error(&err);
                    last_err = Some(err);
                    if !retry && batches.is_empty() {
                        // A non-connect error (e.g. node_mismatch, host_key_mismatch, or
                        // device_removed_or_unknown) from a paired node still allows other paired
                        // nodes to answer if present, but surfaces if none answer.
                    }
                }
            }
        }
        if batches.is_empty() {
            return Err(last_err.unwrap_or_else(|| {
                ErrorBody::new(
                    ErrorCode::Unreachable,
                    "Could not reach any directly paired node to learn fleet endpoints.",
                )
            }));
        }
        Ok(self.apply_learned_batches(batches))
    }

    /// Asks directly paired `introducer` for `device.endpoint` on every machine it reaches (see
    /// `endpoints_via`) and applies the learned endpoints to [`LinkConfig`].
    ///
    /// Refuses learned nodes with `ErrorCode::Denied`.
    pub async fn learn_from(&self, introducer: &str) -> Result<LearnReport, ErrorBody> {
        let _mutation_guard = self.inner.mutation_lock.lock().await;
        {
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = cfg.node(introducer).ok_or_else(|| {
                ErrorBody::new(
                    ErrorCode::NotFound,
                    format!("No node named {introducer:?} is configured."),
                )
            })?;
            if entry.origin != NodeOrigin::Paired {
                return Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!("Learned node {introducer:?} cannot act as an introducer."),
                )
                .with_hint("Only directly paired machines may introduce other machines.")
                .with_machine(introducer));
            }
        }
        let value = self.endpoints_via(introducer).await?;
        Ok(self.apply_learned_batches(vec![(introducer.to_owned(), value)]))
    }

    /// Asks `introducer` for `device.endpoint` on every machine its `on: "all"` covers, as a
    /// fan-out answer.
    ///
    /// While nothing is ratcheted that is one `all` through the introducer. Once anything is, an
    /// `all` through it would reach a ratcheted machine, so the [`RelayGate`] refuses it, and the
    /// call is split as [`Link::call_any_with_id`] splits it, pinned to the introducer: each
    /// ratcheted machine answers for itself over its own route and the introducer fans out to
    /// the rest.
    async fn endpoints_via(&self, introducer: &str) -> Result<Value, ErrorBody> {
        const TOOL: &str = "device.endpoint";
        self.ensure_reaper();
        let cancel = CancellationToken::new();
        if !self.has_sealed_nodes() {
            match self
                .call_with_cancel(
                    introducer,
                    TOOL,
                    json!({}),
                    Some(Target::All),
                    cancel.clone(),
                    &mut |_| {},
                )
                .await
            {
                Err(err) if self.refused_by_gate(&err) => {}
                other => return other,
            }
        }
        let split = self
            .plan_sealed_split(vec![introducer.to_owned()], &Target::All, cancel.clone())
            .await?;
        self.call_split(
            Some(introducer),
            split,
            TOOL,
            json!({}),
            cancel,
            &mut |_| {},
        )
        .await
        .map(|(_, value)| value)
    }

    /// Explicitly accepts a pending host-key or endpoint change recorded on learned node `node`,
    /// requiring `expected_fingerprints` to match the pending target's host keys exactly and
    /// refusing directly paired nodes or entries with conflicting reports.
    pub fn accept_identity_change(
        &self,
        node: &str,
        expected_fingerprints: &[String],
    ) -> Result<NodeLink, ErrorBody> {
        let updated = {
            let mut cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cfg.apply_accept_identity_change(node, expected_fingerprints)?
        };
        self.retire_node(node);
        Ok(updated)
    }

    /// Dismisses a pending identity-change warning on `node` without altering its pinned target.
    pub fn dismiss_identity_change(&self, node: &str) -> Result<NodeLink, ErrorBody> {
        let mut cfg = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cfg.apply_dismiss_identity_change(node)
    }

    fn paired_introducers(&self) -> Vec<String> {
        self.inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .nodes
            .iter()
            .filter(|n| n.origin == NodeOrigin::Paired)
            .map(|n| n.node.clone())
            .collect()
    }

    fn is_paired(&self, node: &str) -> bool {
        self.inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .node(node)
            .is_some_and(|n| n.origin == NodeOrigin::Paired)
    }

    fn ordered_candidates(&self, preferred: Option<&str>) -> Vec<String> {
        let cfg = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out: Vec<String> = Vec::with_capacity(cfg.nodes.len());
        if let Some(pref) = preferred
            && cfg.nodes.iter().any(|n| n.node == pref)
        {
            out.push(pref.to_owned());
        }
        // Directly paired (and local) nodes first.
        for n in &cfg.nodes {
            if n.origin == NodeOrigin::Paired && !out.iter().any(|x| x == &n.node) {
                out.push(n.node.clone());
            }
        }
        // Learned nodes without a pending identity change next.
        for n in &cfg.nodes {
            if n.origin == NodeOrigin::Learned
                && n.identity_changed.is_none()
                && !out.iter().any(|x| x == &n.node)
            {
                out.push(n.node.clone());
            }
        }
        // Remaining learned nodes last.
        for n in &cfg.nodes {
            if !out.iter().any(|x| x == &n.node) {
                out.push(n.node.clone());
            }
        }
        // A learned endpoint without a usable transport cannot serve as a relay either.
        if cfg.device_key.is_none() {
            out.retain(|name| cfg.direct_node(name).is_some());
        }
        out
    }

    fn is_learned(&self, node: &str) -> bool {
        self.inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .node(node)
            .is_some_and(|n| n.origin == NodeOrigin::Learned)
    }

    fn apply_learned_batches(&self, batches: Vec<(String, Value)>) -> LearnReport {
        let mut report = LearnReport {
            introducer: batches.first().map(|(i, _)| i.clone()).unwrap_or_default(),
            introducers: batches.iter().map(|(i, _)| i.clone()).collect(),
            ..LearnReport::default()
        };

        let allow_loopback = self.inner.options.allow_loopback_endpoints;
        let mut valid_by_introducer: Vec<(String, BTreeMap<String, SshTarget>)> = Vec::new();
        let mut unreachable_set: BTreeSet<String> = BTreeSet::new();
        let mut rejected_set: BTreeSet<String> = BTreeSet::new();
        let mut rejected_map: BTreeMap<String, LearnRejection> = BTreeMap::new();
        let mut record_rejection =
            |machine: String, code: &str, reason: String, reported_by: Option<String>| {
                rejected_set.insert(machine.clone());
                rejected_map
                    .entry(machine.clone())
                    .or_insert(LearnRejection {
                        machine,
                        code: code.to_owned(),
                        reason,
                        reported_by,
                    });
            };

        for (introducer, value) in batches {
            let mut entries: Vec<(String, Value)> =
                if let Some(results) = value.get("results").and_then(Value::as_object) {
                    results
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                } else if value.get("node").is_some() {
                    vec![(introducer.clone(), json!({ "ok": value }))]
                } else {
                    valid_by_introducer.push((introducer, BTreeMap::new()));
                    continue;
                };
            entries.sort_by(|a, b| a.0.cmp(&b.0));

            let mut parsed: BTreeMap<String, SshTarget> = BTreeMap::new();
            for (idx, (machine_key, item)) in entries.into_iter().enumerate() {
                if idx >= MAX_CONFIGURED_NODES {
                    record_rejection(
                        machine_key,
                        "too_many",
                        format!("Too many endpoints returned (limit is {MAX_CONFIGURED_NODES})."),
                        Some(introducer.clone()),
                    );
                    continue;
                }
                if let Some(err_val) = item.get("error") {
                    let is_name_mismatch = err_val.get("code").and_then(Value::as_str)
                        == Some("conflict")
                        && err_val
                            .get("details")
                            .and_then(|d| d.get("kind"))
                            .and_then(Value::as_str)
                            == Some("name_mismatch");
                    if is_name_mismatch {
                        let reason = err_val
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                let reported = err_val
                                    .get("details")
                                    .and_then(|d| d.get("reported"))
                                    .and_then(Value::as_str);
                                match reported {
                                    Some(reported) => format!(
                                        "Fleet knows this machine as `{machine_key}`, but it answered as `{reported}`."
                                    ),
                                    None => format!(
                                        "Fleet knows this machine as `{machine_key}`, but it answered under a different name."
                                    ),
                                }
                            });
                        record_rejection(
                            machine_key,
                            "name_mismatch",
                            reason,
                            Some(introducer.clone()),
                        );
                    } else {
                        unreachable_set.insert(machine_key);
                    }
                    continue;
                }
                let Some(ok_val) = item.get("ok") else {
                    record_rejection(
                        machine_key,
                        "malformed_endpoint",
                        "Endpoint reply was missing its `ok` payload.".to_owned(),
                        Some(introducer.clone()),
                    );
                    continue;
                };
                match parse_and_validate_endpoint(&machine_key, ok_val, allow_loopback) {
                    Ok(target) => {
                        parsed.insert(machine_key, target);
                    }
                    Err((code, reason)) => {
                        record_rejection(machine_key, code, reason, Some(introducer.clone()));
                    }
                }
            }

            // Detect duplicate host keys shared by multiple distinct machines within one batch.
            let mut key_owners: HashMap<String, BTreeSet<String>> = HashMap::new();
            for (machine, target) in &parsed {
                for key in canonical_host_keys(&target.host_keys) {
                    key_owners.entry(key).or_default().insert(machine.clone());
                }
            }
            let mut dup_machines: Vec<(String, Vec<String>)> = Vec::new();
            for (machine, target) in &parsed {
                let mut others: BTreeSet<String> = BTreeSet::new();
                for k in canonical_host_keys(&target.host_keys) {
                    if let Some(owners) = key_owners.get(&k)
                        && owners.len() > 1
                    {
                        for owner in owners {
                            if owner != machine {
                                others.insert(owner.clone());
                            }
                        }
                    }
                }
                if !others.is_empty() {
                    dup_machines.push((machine.clone(), others.into_iter().collect()));
                }
            }
            // Keep existing nodes intact (handled individually below) while stripping colliding
            // new candidates from this batch.
            let cfg_snapshot = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            for (dup, others) in dup_machines {
                if cfg_snapshot.node(&dup).is_none() {
                    parsed.remove(&dup);
                    record_rejection(
                        dup,
                        "shared_host_keys",
                        format!("Shares SSH host keys with {}.", others.join(", ")),
                        Some(introducer.clone()),
                    );
                }
            }

            valid_by_introducer.push((introducer, parsed));
        }

        let mut all_machines: BTreeSet<String> = BTreeSet::new();
        for (_, map) in &valid_by_introducer {
            for machine in map.keys() {
                all_machines.insert(machine.clone());
            }
        }

        let total_introducers = valid_by_introducer.len();
        let mut cfg = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        for machine in all_machines {
            if cfg.is_forgotten(&machine) {
                continue;
            }

            let mut reports: Vec<(&str, &SshTarget)> = Vec::new();
            for (introducer, map) in &valid_by_introducer {
                if let Some(target) = map.get(&machine) {
                    let new_keys = canonical_host_keys(&target.host_keys);
                    let colliding: Vec<String> = cfg
                        .nodes
                        .iter()
                        .filter(|other| {
                            other.node != machine
                                && other.target.as_ref().is_some_and(|t| {
                                    !canonical_host_keys(&t.host_keys).is_disjoint(&new_keys)
                                })
                        })
                        .map(|other| other.node.clone())
                        .collect();
                    if !colliding.is_empty() {
                        record_rejection(
                            machine.clone(),
                            "shared_host_keys",
                            format!("Shares SSH host keys with {}.", colliding.join(", ")),
                            Some(introducer.clone()),
                        );
                    } else {
                        reports.push((introducer.as_str(), target));
                    }
                }
            }
            if reports.is_empty() {
                continue;
            }

            if let Some(existing) = cfg.nodes.iter_mut().find(|n| n.node == machine) {
                let Some(old_target) = existing.target.clone() else {
                    // Local desktop pipe (`target: None`): never overwrite with an SSH target.
                    continue;
                };
                let old_keys = canonical_host_keys(&old_target.host_keys);

                // Check whether any report fails pin satisfaction (every pinned key still presented
                // and no unpinned key required).
                let mut key_mismatch = false;
                for (introducer, new_target) in &reports {
                    let new_keys = canonical_host_keys(&new_target.host_keys);
                    if !pins_satisfied(&old_keys, &new_keys) {
                        key_mismatch = true;
                        record_pending_identity_change(existing, (*new_target).clone(), introducer);
                    }
                }
                if key_mismatch {
                    report.identity_changed.push(machine);
                    continue;
                }

                if existing.origin == NodeOrigin::Paired {
                    // A learned report never replaces a directly paired node's target or pins.
                    // Clear an existing informational warning only when 2+ reachable paired
                    // introducers all agree on the current pins.
                    if total_introducers >= 2 && reports.len() == total_introducers {
                        existing.identity_changed = None;
                    }
                    continue;
                }

                // Learned entry where all reports satisfy pinned host keys:
                // 1. A different introducer may NOT silently rewrite hosts/port/user or provenance.
                let mut route_change_pending = false;
                for (introducer, new_target) in &reports {
                    let same_route = old_target.hosts == new_target.hosts
                        && old_target.port == new_target.port
                        && old_target.user == new_target.user;
                    if !same_route && existing.learned_from.as_deref() != Some(*introducer) {
                        route_change_pending = true;
                        record_pending_identity_change(existing, (*new_target).clone(), introducer);
                    }
                }
                // 2. If multiple introducers disagree with each other on hosts/port/user, flag it.
                if !route_change_pending && reports.len() >= 2 {
                    let first = reports[0].1;
                    let all_route_agree = reports.iter().all(|(_, t)| {
                        t.hosts == first.hosts && t.port == first.port && t.user == first.user
                    });
                    if !all_route_agree {
                        route_change_pending = true;
                        for (introducer, new_target) in &reports {
                            let same_route = old_target.hosts == new_target.hosts
                                && old_target.port == new_target.port
                                && old_target.user == new_target.user;
                            if !same_route {
                                record_pending_identity_change(
                                    existing,
                                    (*new_target).clone(),
                                    introducer,
                                );
                            }
                        }
                    }
                }
                if route_change_pending {
                    report.identity_changed.push(machine);
                    continue;
                }

                // Clear a prior pending warning ONLY when 2+ reachable paired introducers all
                // report matching pins and matching routes. A single introducer re-reporting old
                // keys never auto-clears a pending warning.
                if existing.identity_changed.is_some() {
                    if total_introducers >= 2 && reports.len() == total_introducers {
                        existing.identity_changed = None;
                    } else {
                        continue;
                    }
                }

                // Allow the original introducer to update non-pin hosts/port/user when no warning
                // is pending and pins are satisfied.
                if let Some((_, from_original)) = reports
                    .iter()
                    .find(|(intro, _)| existing.learned_from.as_deref() == Some(*intro))
                    && let Some(target_mut) = existing.target.as_mut()
                {
                    let changed = target_mut.hosts != from_original.hosts
                        || target_mut.port != from_original.port
                        || target_mut.user != from_original.user;
                    if changed {
                        target_mut.hosts = from_original.hosts.clone();
                        target_mut.port = from_original.port;
                        target_mut.user = from_original.user.clone();
                        report.updated.push(machine);
                    }
                }
            } else {
                if cfg.nodes.len() >= MAX_CONFIGURED_NODES {
                    let first_intro = reports.first().map(|(intro, _)| (*intro).to_owned());
                    record_rejection(
                        machine,
                        "too_many",
                        format!("Too many configured machines (limit is {MAX_CONFIGURED_NODES})."),
                        first_intro,
                    );
                    continue;
                }
                // When two or more paired introducers report this brand-new machine, pin it only
                // if all reports agree. An error/unreachable reply from another paired node is an
                // abstention, not a disagreement, so a single reporting paired node pins on its
                // own when no other paired node can see the machine.
                if reports.len() >= 2 {
                    let first_target = reports[0].1;
                    let all_agree = reports
                        .iter()
                        .all(|(_, t)| same_endpoint_target(first_target, t));
                    if !all_agree {
                        let mut detail_reports: Vec<DisagreementReport> = reports
                            .iter()
                            .map(|(intro, target)| DisagreementReport {
                                reported_by: (*intro).to_owned(),
                                target: (*target).clone(),
                            })
                            .collect();
                        detail_reports.sort_by(|a, b| a.reported_by.cmp(&b.reported_by));
                        report.disagreement_details.push(LearnDisagreement {
                            machine: machine.clone(),
                            reports: detail_reports,
                        });
                        report.disagreements.push(machine);
                        continue;
                    }
                }
                let (introducer, new_target) = reports[0];
                let mut learned =
                    NodeLink::learned(machine.clone(), new_target.clone(), None, introducer);
                cfg.recall_ratchet(&mut learned);
                cfg.nodes.push(learned);
                report.added.push(machine);
            }
        }

        // Remove machines that succeeded through another reachable introducer from unreachable.
        for added in &report.added {
            unreachable_set.remove(added);
        }
        for updated in &report.updated {
            unreachable_set.remove(updated);
        }
        for changed in &report.identity_changed {
            unreachable_set.remove(changed);
        }

        report.added.sort();
        report.updated.sort();
        report.identity_changed.sort();
        report.disagreements.sort();
        report
            .disagreement_details
            .sort_by(|a, b| a.machine.cmp(&b.machine));
        report.unreachable = unreachable_set.into_iter().collect();
        report.rejected = rejected_set.into_iter().collect();
        report.rejected_details = rejected_map.into_values().collect();
        report
    }

    /// Sends a live `hello` to `node` (opening a session lazily if needed) and returns the
    /// `HelloResult` as JSON.
    pub async fn hello(&self, node: &str) -> Result<Value, ErrorBody> {
        self.ensure_reaper();
        let cancel = CancellationToken::new();
        let live = self.get_or_open(node, cancel.clone()).await?;
        let _flight = live.acquire_flight();
        let timeout = self.inner.options.ssh_timeouts.handshake;
        let result = match live.session.hello(timeout, cancel.clone()).await {
            Ok(hello) => Ok(hello),
            Err(CallError::NotWritten(_)) => {
                self.invalidate_if_same(node, &live.session);
                let fresh = self.get_or_open(node, cancel.clone()).await?;
                let _flight2 = fresh.acquire_flight();
                fresh
                    .session
                    .hello(timeout, cancel)
                    .await
                    .map_err(|err| self.handle_call_error(node, &fresh.session, err))
            }
            Err(err) => Err(self.handle_call_error(node, &live.session, err)),
        }?;
        serde_json::to_value(&result).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Internal,
                format!("Could not serialize hello result: {err}."),
            )
            .with_machine(node)
        })
    }

    /// Lists tools offered by `node` and returns the `ToolsResult` JSON object
    /// (`{"tools": [...]}`).
    ///
    /// The `tools` op answers for another machine only when `on` names exactly one, and lists the
    /// answering node's own tools otherwise, so `on` is sent only then. That listing is a request
    /// for the machine `on` names, so it is held to the send rule (see [`RelayGate`]): it is never
    /// written to `node` once that machine's ratchet has engaged.
    pub async fn tools(&self, node: &str, on: Option<Value>) -> Result<Value, ErrorBody> {
        self.ensure_reaper();
        let target = match parse_optional_target(on)?.as_ref().map(Reach::of) {
            Some(Reach::One(machine)) => Some(Target::One(machine)),
            Some(Reach::Listed(_) | Reach::All) | None => None,
        };
        let gate = target
            .as_ref()
            .map(|target| self.relay_gate(node, &Reach::of(target)));
        let cancel = CancellationToken::new();
        let live = self.get_or_open(node, cancel.clone()).await?;
        let _flight = live.acquire_flight();
        let result = match live
            .session
            .tools(target.clone(), cancel.clone(), gate.as_ref())
            .await
        {
            Ok(tools) => Ok(tools),
            Err(CallError::NotWritten(_)) => {
                self.invalidate_if_same(node, &live.session);
                let fresh = self.get_or_open(node, cancel.clone()).await?;
                let _flight2 = fresh.acquire_flight();
                fresh
                    .session
                    .tools(target, cancel, gate.as_ref())
                    .await
                    .map_err(|err| self.handle_call_error(node, &fresh.session, err))
            }
            Err(err) => Err(self.handle_call_error(node, &live.session, err)),
        }?;
        serde_json::to_value(&result).map_err(|err| {
            ErrorBody::new(
                ErrorCode::Internal,
                format!("Could not serialize tools result: {err}."),
            )
            .with_machine(node)
        })
    }

    /// Calls `tool` on `machine` using direct-first routing with relay fallback:
    ///
    /// - Connects directly to `machine` when this [`Link`] has an entry for it (unless it is a
    ///   learned entry currently backed off as not-yet-synced) and it answers.
    /// - Otherwise relays through another answering node with `on: <machine>`.
    /// - Failover occurs strictly when the previous attempt provably never sent the request
    ///   (`details.sent == false`).
    /// - A direct `device_removed_or_unknown` refusal on a learned entry falls back to a relay and
    ///   is remembered for [`LinkOptions::unsynced_backoff`]; if every machine including the paired
    ///   one refuses with `device_removed_or_unknown` (or no relay answers), that refusal is
    ///   returned.
    pub async fn call_machine(
        &self,
        machine: &str,
        tool: &str,
        arguments: Value,
        events: impl FnMut(Value),
    ) -> Result<RoutedValue, ErrorBody> {
        self.call_machine_inner(None, machine, tool, arguments, events)
            .await
    }

    /// Like [`Link::call_machine`], registering the routed call under `call_id` so [`Link::cancel`]
    /// cancels whichever direct or relay attempt is running.
    pub async fn call_machine_with_id(
        &self,
        call_id: impl Into<String>,
        machine: &str,
        tool: &str,
        arguments: Value,
        events: impl FnMut(Value),
    ) -> Result<RoutedValue, ErrorBody> {
        self.call_machine_inner(Some(call_id.into()), machine, tool, arguments, events)
            .await
    }

    /// Lists tools offered by `machine`, going direct when possible and relaying through another
    /// answering node otherwise (obeying the same `details.sent == false` failover rules as
    /// [`Link::call_machine`]).
    pub async fn tools_machine(&self, machine: &str) -> Result<RoutedValue, ErrorBody> {
        // A refusal means `machine`'s ratchet engaged after the route was planned, and nothing
        // was sent: plan once more from the configuration as it is now.
        match self.tools_machine_once(machine).await {
            Err(err) if self.refused_by_gate(&err) => self.tools_machine_once(machine).await,
            other => other,
        }
    }

    /// One pass of [`Link::tools_machine`]'s routing, from one configuration snapshot.
    async fn tools_machine_once(&self, machine: &str) -> Result<RoutedValue, ErrorBody> {
        self.ensure_reaper();
        let (entry, has_device_key) = {
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (cfg.direct_node(machine).cloned(), cfg.device_key.is_some())
        };

        if let Some(ref e) = entry
            && e.local_program.is_some()
            && e.target.is_none()
        {
            let value = self.tools(machine, None).await?;
            self.record_route(machine, MachineRouteStatus::Direct);
            return Ok(RoutedValue {
                value,
                route: Route::Direct,
            });
        }

        let cancel = CancellationToken::new();
        if let Some(ref e) = entry
            && let Some(live) = self.cached_sealed_session(machine, e, None)
        {
            match self.tools_on_live(&live, machine, cancel.clone()).await {
                Ok(value) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, live.route_status());
                    return Ok(RoutedValue {
                        value,
                        route: live.route(),
                    });
                }
                Err(CallError::NotWritten(_)) => {
                    self.invalidate_if_same(machine, &live.session);
                }
                Err(err) => {
                    return Err(self.handle_call_error(machine, &live.session, err));
                }
            }
        }

        let entry_is_learned = entry
            .as_ref()
            .is_some_and(|e| e.origin == NodeOrigin::Learned);
        let entry_sealed = entry.as_ref().is_some_and(|e| e.sealed);
        // Another call can complete a sealed session and engage the ratchet while this one runs,
        // so every unsealed relay fallback reads it again instead of trusting the snapshot.
        let sealed_now = || entry_sealed || self.is_node_sealed(machine);
        let entry_learned_from = entry.as_ref().and_then(|e| e.learned_from.clone());
        let in_unsynced_backoff =
            entry_is_learned && !entry_sealed && self.is_in_unsynced_backoff(machine);

        let mut direct_err: Option<ErrorBody> = None;
        let mut learned_auth_err: Option<ErrorBody> = None;

        if entry.is_some() && !in_unsynced_backoff {
            match self.tools(machine, None).await {
                Ok(value) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok(RoutedValue {
                        value,
                        route: Route::Direct,
                    });
                }
                Err(err) => {
                    if !is_unsent(&err) {
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        if entry_is_learned && !entry_sealed {
                            self.mark_unsynced(machine);
                            learned_auth_err = Some(err);
                        } else {
                            return Err(err);
                        }
                    } else if matches!(err.code, ErrorCode::Unreachable | ErrorCode::Timeout) {
                        direct_err = Some(err);
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        let relays = self.relay_candidates(machine, entry_learned_from.as_deref());
        let mut last_relay_err: Option<ErrorBody> = None;
        let mut relay_auth_err: Option<ErrorBody> = None;
        let mut seal_unsupported_err: Option<(String, ErrorBody)> = None;
        // A ratcheted target's own refusal outranks a later relay's plain `unreachable`.
        let mut own_sshd_err: Option<ErrorBody> = None;
        let mut unknown_machine_err: Option<ErrorBody> = None;
        let mut seal_eligible = cfg!(feature = "ssh")
            && entry.as_ref().is_some_and(|e| e.target.is_some())
            && has_device_key
            && (entry_sealed || (!in_unsynced_backoff && learned_auth_err.is_none()));

        let last_planned_relay = relays.last().cloned();
        for relay in relays {
            if seal_eligible && let Some(ref e) = entry {
                match self
                    .get_or_open_sealed(&relay, machine, e, cancel.clone())
                    .await
                {
                    Ok(live) => match self.tools_on_live(&live, machine, cancel.clone()).await {
                        Ok(value) => {
                            self.clear_unsynced(machine);
                            self.record_route(machine, live.route_status());
                            return Ok(RoutedValue {
                                value,
                                route: live.route(),
                            });
                        }
                        Err(CallError::NotWritten(err)) => {
                            self.invalidate_if_same(machine, &live.session);
                            last_relay_err = Some(mark_not_sent(err));
                            continue;
                        }
                        Err(err) => {
                            return Err(self.handle_call_error(machine, &live.session, err));
                        }
                    },
                    Err(
                        SealOpenError::UnsupportedRelay(err)
                        | SealOpenError::UnsupportedTarget(err),
                    ) => {
                        if sealed_now() {
                            if seal_unsupported_err.is_none() {
                                seal_unsupported_err = Some((relay.clone(), err));
                            }
                            continue;
                        }
                        // Older relay or target on a node that has not yet completed a sealed
                        // session: fall through to the legacy `relay` path on this relay.
                    }
                    Err(SealOpenError::OwnSshdUnreachable(err)) => {
                        if sealed_now() {
                            own_sshd_err.get_or_insert(err);
                            continue;
                        }
                        // Pre-ratchet: target could not reach its own sshd; fall through to the
                        // legacy `relay` path on this relay.
                    }
                    Err(SealOpenError::TargetAuthUnsynced(err)) => {
                        self.mark_unsynced(machine);
                        learned_auth_err = Some(err);
                        seal_eligible = false;
                        // Fall through to legacy `relay` path on this relay.
                    }
                    Err(SealOpenError::TargetIdentityFailed(err) | SealOpenError::Fatal(err)) => {
                        return Err(err);
                    }
                    Err(SealOpenError::Denied(err)) => {
                        // The relay's word, about a tunnel it was asked to open: it ends only
                        // the attempt through this relay.
                        let err = relay_refusal_for(machine, &relay, err);
                        if sealed_now() {
                            seal_unsupported_err.get_or_insert((relay.clone(), err));
                        } else {
                            last_relay_err = Some(err);
                        }
                        continue;
                    }
                    Err(SealOpenError::UnknownMachine(err)) => {
                        unknown_machine_err = Some(err);
                        continue;
                    }
                    Err(SealOpenError::RelayAuthFailed(err)) => {
                        let relay_is_learned = self.is_learned(&relay);
                        if relay_is_learned {
                            self.mark_unsynced(&relay);
                        }
                        if relay_auth_err.is_none() || !relay_is_learned {
                            relay_auth_err = Some(err);
                        }
                        continue;
                    }
                    Err(SealOpenError::Unreachable(err)) => {
                        last_relay_err = Some(err);
                        continue;
                    }
                    Err(SealOpenError::NotApplicable) => {}
                }
            }
            if entry_sealed {
                // Never an unsealed relay for a ratcheted machine: with no sealed route through
                // this relay either, the answer is `seal_required`.
                seal_unsupported_err
                    .get_or_insert_with(|| (relay.clone(), no_sealed_route(machine, &relay)));
                continue;
            }
            if self.is_node_sealed(machine) {
                // The ratchet engaged since this route was planned: plan again, as after a gate
                // refusal, so every relay is asked for a sealed route.
                return Err(gate_refusal(machine, &relay));
            }
            match self
                .tools(&relay, Some(Value::String(machine.to_owned())))
                .await
            {
                Ok(value) => {
                    let status = if in_unsynced_backoff || learned_auth_err.is_some() {
                        MachineRouteStatus::NotSyncedYet {
                            introducer: entry_learned_from.clone(),
                            via: Some(relay.clone()),
                        }
                    } else {
                        MachineRouteStatus::Relay { via: relay.clone() }
                    };
                    self.record_unsealed_route(machine, status);
                    return Ok(RoutedValue {
                        value,
                        route: Route::Relay { via: relay },
                    });
                }
                Err(err) => {
                    // A refusal means the ratchet engaged since this route was planned; the
                    // caller plans again. Cancelling ends every route.
                    if self.refused_by_gate(&err) || err.code == ErrorCode::Cancelled {
                        return Err(err);
                    }
                    if is_unknown_machine(&err) && failed_before_write_through(&err, &relay) {
                        unknown_machine_err = Some(err);
                        continue;
                    }
                    if !is_unsent(&err) {
                        if in_unsynced_backoff || learned_auth_err.is_some() {
                            self.record_unsealed_route(
                                machine,
                                MachineRouteStatus::NotSyncedYet {
                                    introducer: entry_learned_from.clone(),
                                    via: None,
                                },
                            );
                        }
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        let relay_is_learned = self.is_learned(&relay);
                        if relay_is_learned {
                            self.mark_unsynced(&relay);
                        }
                        if relay_auth_err.is_none() || !relay_is_learned {
                            relay_auth_err = Some(err);
                        }
                    } else {
                        // Nothing for the machine was written to this relay, so its failure is
                        // its own word and ends only the attempt through it.
                        last_relay_err = Some(err);
                    }
                }
            }
        }

        if let Some(relay) = last_planned_relay.as_deref()
            && self.ratchet_engaged_since(machine, entry_sealed)
        {
            // The ratchet engaged while relays were tried without a seal: plan again.
            return Err(gate_refusal(machine, relay));
        }

        if in_unsynced_backoff {
            match self.tools(machine, None).await {
                Ok(value) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok(RoutedValue {
                        value,
                        route: Route::Direct,
                    });
                }
                Err(err) => {
                    if is_device_removed_or_unknown(&err) {
                        self.clear_unsynced(machine);
                        return Err(err);
                    }
                    if direct_err.is_none() {
                        direct_err = Some(err);
                    }
                }
            }
        }

        if let Some(auth_err) = relay_auth_err.or(learned_auth_err) {
            self.clear_unsynced(machine);
            return Err(auth_err);
        }
        if sealed_now()
            && let Some((relay, unsupported_err)) = seal_unsupported_err
        {
            return Err(seal_required_error(
                machine,
                &relay,
                unsupported_err,
                direct_err.as_ref(),
            ));
        }
        if sealed_now()
            && let Some(err) = own_sshd_err
        {
            return Err(err);
        }
        if let Some(err) = direct_err.or(last_relay_err) {
            return Err(err);
        }
        let _ = unknown_machine_err;
        Err(unknown_machine_error(machine))
    }

    /// Calls `tool` on the first answering configured node (starting from `preferred` if given,
    /// then paired nodes, then learned nodes), failing over strictly when `details.sent == false`.
    ///
    /// Intended for fleet-wide queries (`on: "all"`, `on: ["a", "b"]`) and door-level discovery
    /// calls (`fleet.list`, `fleet.ping`, `meta.whoami`, `meta.version`). Returns the name of the
    /// answering node and the tool's JSON result.
    ///
    /// A single machine in `on`, alone or as a list naming only it (however often), is called
    /// through its own route, as [`Link::call_machine`] does, ratcheted or not.
    ///
    /// Once any machine's sealed ratchet is engaged, a fleet-wide query no longer lets the
    /// answering node fan out to every machine: ratcheted machines are called one by one over
    /// their own routes, concurrently, the rest go out as one fan-out as before, and the answers
    /// are merged into the usual `{"results": {machine: {"ok"|"error": ...}}}` shape. A ratcheted
    /// machine that cannot be reached over its own route gets its own error entry; it is never
    /// handed to the answering node's fan-out. A machine whose ratchet engages after the plan was
    /// made is caught by the [`RelayGate`] before the fan-out's first byte: nothing is sent, the
    /// plan is made again, and each machine is sent at most once. The answering node's fan-out is
    /// taken only for the machines it was sent: anything else it puts in its answer is dropped,
    /// and a machine it leaves out gets an error entry.
    pub async fn call_any_with_id(
        &self,
        call_id: Option<String>,
        preferred: Option<&str>,
        tool: &str,
        arguments: Value,
        on: Option<Value>,
        mut events: impl FnMut(Value),
    ) -> Result<(String, Value), ErrorBody> {
        self.ensure_reaper();
        let args = validate_call_args(arguments, preferred.unwrap_or("node"))?;
        let target = parse_optional_target(on)?;
        let (cancel, _active_guard) = self.register_call_id(call_id)?;

        if let Some(Reach::One(machine)) = target.as_ref().map(Reach::of) {
            let routed = self
                .call_machine_routed(&machine, tool, args, cancel, &mut events)
                .await?;
            return Ok((routed.answering(&machine), routed.value));
        }
        let Some(fan_out) = target else {
            let candidates = self.any_node_candidates(preferred)?;
            return self
                .call_first_answering(candidates, tool, args, None, cancel, &mut events)
                .await;
        };
        if !self.has_sealed_nodes() {
            // Nothing was ratcheted a moment ago. A ratchet that engages before the fan-out's
            // first byte makes the gate refuse it unsent, and the split below takes over.
            let candidates = self.any_node_candidates(preferred)?;
            match self
                .call_first_answering(
                    candidates,
                    tool,
                    args.clone(),
                    Some(fan_out.clone()),
                    cancel.clone(),
                    &mut events,
                )
                .await
            {
                Err(err) if self.refused_by_gate(&err) => {}
                other => return other,
            }
        }
        let candidates = self.any_node_candidates(preferred)?;
        let split = self
            .plan_sealed_split(candidates, &fan_out, cancel.clone())
            .await?;
        self.call_split(preferred, split, tool, args, cancel, &mut events)
            .await
    }

    /// Configured nodes in the order fleet-wide calls try them: `preferred` first, then paired,
    /// then learned nodes, with learned nodes in unsynced backoff moved to the end.
    fn any_node_candidates(&self, preferred: Option<&str>) -> Result<Vec<String>, ErrorBody> {
        let all_candidates = self.ordered_candidates(preferred);
        if all_candidates.is_empty() {
            return Err(
                ErrorBody::new(ErrorCode::NotFound, "No configured nodes are available.")
                    .with_hint("Pair with at least one machine first."),
            );
        }
        let mut primary = Vec::new();
        let mut deferred = Vec::new();
        for c in all_candidates {
            if self.is_learned(&c) && self.is_in_unsynced_backoff(&c) {
                deferred.push(c);
            } else {
                primary.push(c);
            }
        }
        primary.extend(deferred);
        Ok(primary)
    }

    /// Sends one call with `target` to the first of `candidates` that answers, failing over only
    /// while attempts provably never sent the request. Returns the answering node and its result.
    ///
    /// A [`RelayGate`] refusal ends the search: every other node would be refused the same
    /// request, so the caller plans it again instead.
    async fn call_first_answering(
        &self,
        candidates: Vec<String>,
        tool: &str,
        args: Value,
        target: Option<Target>,
        cancel: CancellationToken,
        events: &mut impl FnMut(Value),
    ) -> Result<(String, Value), ErrorBody> {
        let mut last_err: Option<ErrorBody> = None;
        let mut auth_err: Option<ErrorBody> = None;

        for candidate in candidates {
            match self
                .call_with_cancel(
                    &candidate,
                    tool,
                    args.clone(),
                    target.clone(),
                    cancel.clone(),
                    events,
                )
                .await
            {
                Ok(value) => {
                    self.clear_unsynced(&candidate);
                    self.record_route(&candidate, MachineRouteStatus::Direct);
                    return Ok((candidate, value));
                }
                Err(err) => {
                    if self.refused_by_gate(&err) || !is_unsent(&err) {
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        let is_learned = self.is_learned(&candidate);
                        if is_learned {
                            self.mark_unsynced(&candidate);
                        }
                        if auth_err.is_none() || !is_learned {
                            auth_err = Some(err);
                        }
                        continue;
                    }
                    // Nothing was written to this node, so whatever it failed with is its own
                    // word and ends only the attempt through it; only a cancel made here stops
                    // the search.
                    if err.code == ErrorCode::Cancelled && cancel.is_cancelled() {
                        return Err(err);
                    }
                    last_err = Some(err);
                    continue;
                }
            }
        }

        if let Some(err) = auth_err {
            return Err(err);
        }
        Err(last_err.unwrap_or_else(|| {
            ErrorBody::new(
                ErrorCode::Unreachable,
                "Could not reach any configured node.",
            )
        }))
    }

    /// Whether any configured node has an engaged sealed ratchet.
    fn has_sealed_nodes(&self) -> bool {
        self.inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .nodes
            .iter()
            .any(|n| n.sealed)
    }

    /// Decides how a fleet-wide call is divided once some machines have an engaged ratchet.
    ///
    /// A list is split locally. For `all` the machines are only known to the node that would fan
    /// out, so this asks the first of `candidates` that answers which machines `all` covers there
    /// (itself plus its `fleet.toml`, read with `fleet.list`) and adds every machine this device
    /// has ratcheted, so a node that leaves one out of its list cannot keep it out of the call.
    /// The rest then goes to that same node as an explicit list, so no other node's `all` can
    /// reach a ratcheted machine.
    async fn plan_sealed_split(
        &self,
        candidates: Vec<String>,
        target: &Target,
        cancel: CancellationToken,
    ) -> Result<SealSplit, ErrorBody> {
        let (machines, rest_via) = match target {
            Target::One(machine) => (vec![machine.clone()], None),
            Target::Many(names) => {
                let mut seen = HashSet::new();
                let unique: Vec<String> = names
                    .iter()
                    .filter(|name| seen.insert(name.as_str()))
                    .cloned()
                    .collect();
                (unique, None)
            }
            Target::All => {
                let (via, mut machines) = self.machines_all_covers(candidates, cancel).await?;
                for ratcheted in self.sealed_node_names() {
                    if !machines.contains(&ratcheted) {
                        machines.push(ratcheted);
                    }
                }
                (machines, Some(via))
            }
        };
        let (sealed, rest) = machines
            .into_iter()
            .partition(|name| self.is_node_sealed(name));
        Ok(SealSplit {
            sealed,
            rest,
            rest_via,
        })
    }

    /// Names of the configured nodes whose sealed ratchet is engaged.
    fn sealed_node_names(&self) -> Vec<String> {
        self.inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .nodes
            .iter()
            .filter(|n| n.sealed)
            .map(|n| n.node.clone())
            .collect()
    }

    /// Asks the first of `candidates` that answers which machines `on: "all"` covers there and
    /// returns that node's configured name with the list: the node itself first, then its
    /// `fleet.toml` machines.
    async fn machines_all_covers(
        &self,
        candidates: Vec<String>,
        cancel: CancellationToken,
    ) -> Result<(String, Vec<String>), ErrorBody> {
        let (via, listed) = self
            .call_first_answering(
                candidates,
                "fleet.list",
                json!({}),
                None,
                cancel.clone(),
                &mut |_| {},
            )
            .await
            .map_err(|mut err| {
                err.message = format!(
                    "Could not list the machines `on: \"all\"` covers, so ratcheted machines could not be kept off the unsealed fan-out: {}",
                    err.message
                );
                err.with_hint("Name the machines in `on` instead of \"all\".")
            })?;
        let here = self
            .get_or_open(&via, cancel)
            .await?
            .session
            .info()
            .hello
            .node
            .clone();
        let mut machines = vec![here.clone()];
        for name in listed
            .get("machines")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|m| m.get("name").and_then(Value::as_str))
        {
            if name != here && !machines.iter().any(|known| known == name) {
                machines.push(name.to_owned());
            }
        }
        Ok((via, machines))
    }

    /// Runs a split fleet-wide call: each ratcheted machine over its own route and the rest as one
    /// fan-out, all at once, forwarding every event as it arrives. Each session stamps its events
    /// with its own machine name, so a ratcheted machine's events carry that machine and the
    /// fan-out's carry the node that ran it, as they always have.
    ///
    /// A rest machine whose ratchet engages after the split was planned makes the [`RelayGate`]
    /// refuse the fan-out before its first byte. Nothing was sent, so every rest machine now
    /// ratcheted moves to its own route and the fan-out is sent again without them; a machine
    /// moves once, so each is sent at most once. The fan-out's answer is taken only for the
    /// machines sent to it (see [`Link::keep_sent_machines`]). Returns the node that carried the
    /// rest (else `preferred`) and the merged result, which holds an entry for every machine even
    /// when none of them answered.
    async fn call_split(
        &self,
        preferred: Option<&str>,
        split: SealSplit,
        tool: &str,
        args: Value,
        cancel: CancellationToken,
        events: &mut impl FnMut(Value),
    ) -> Result<(String, Value), ErrorBody> {
        let fallback_answering = preferred
            .map(str::to_owned)
            .or_else(|| self.ordered_candidates(None).into_iter().next())
            .unwrap_or_default();

        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let mut own_calls = JoinSet::new();
        let mut own_names = HashMap::new();
        let spawn_own_route = |own_calls: &mut JoinSet<Result<RoutedValue, ErrorBody>>,
                               own_names: &mut HashMap<tokio::task::Id, String>,
                               machine: String| {
            let link = self.clone();
            let tool = tool.to_owned();
            let args = args.clone();
            let cancel = cancel.clone();
            let tx = tx.clone();
            let name = machine.clone();
            let handle = own_calls.spawn(async move {
                link.call_machine_routed(&machine, &tool, args, cancel, |event| {
                    let _ = tx.send(event);
                })
                .await
            });
            own_names.insert(handle.id(), name);
        };
        for machine in split.sealed {
            spawn_own_route(&mut own_calls, &mut own_names, machine);
        }

        let (moved_tx, mut moved_rx) = mpsc::unbounded_channel::<String>();
        let rest_tx = tx.clone();
        let rest_via = split.rest_via;
        let rest_call = async {
            let mut rest = split.rest;
            loop {
                if rest.is_empty() {
                    return (rest, None);
                }
                let candidates = match &rest_via {
                    Some(via) => vec![via.clone()],
                    None => match self.any_node_candidates(preferred) {
                        Ok(candidates) => candidates,
                        Err(err) => return (rest, Some(Err(err))),
                    },
                };
                let mut forward = |event: Value| {
                    let _ = rest_tx.send(event);
                };
                let outcome = self
                    .call_first_answering(
                        candidates,
                        tool,
                        args.clone(),
                        Some(Target::Many(rest.clone())),
                        cancel.clone(),
                        &mut forward,
                    )
                    .await;
                match outcome {
                    Err(err) if self.refused_by_gate(&err) => {
                        let (now_sealed, still): (Vec<String>, Vec<String>) = rest
                            .into_iter()
                            .partition(|machine| self.is_node_sealed(machine));
                        if now_sealed.is_empty() {
                            return (still, Some(Err(err)));
                        }
                        for machine in now_sealed {
                            let _ = moved_tx.send(machine);
                        }
                        rest = still;
                    }
                    other => return (rest, Some(other)),
                }
            }
        };
        let all_calls = async {
            tokio::pin!(rest_call);
            let (rest, rest_outcome) = loop {
                tokio::select! {
                    biased;
                    Some(machine) = moved_rx.recv() => {
                        spawn_own_route(&mut own_calls, &mut own_names, machine);
                    }
                    done = &mut rest_call => break done,
                }
            };
            while let Ok(machine) = moved_rx.try_recv() {
                spawn_own_route(&mut own_calls, &mut own_names, machine);
            }
            let mut own_outcomes = Vec::new();
            while let Some(joined) = own_calls.join_next_with_id().await {
                own_outcomes.push(match joined {
                    Ok((id, outcome)) => (own_names.remove(&id).unwrap_or_default(), outcome),
                    Err(join_err) => (
                        own_names.remove(&join_err.id()).unwrap_or_default(),
                        Err(ErrorBody::new(
                            ErrorCode::Internal,
                            "The call to this machine over its own route stopped before it finished.",
                        )),
                    ),
                });
            }
            (rest, rest_outcome, own_outcomes)
        };
        let (rest, rest_outcome, own_outcomes) = {
            tokio::pin!(all_calls);
            loop {
                tokio::select! {
                    biased;
                    done = &mut all_calls => break done,
                    Some(event) = rx.recv() => events(event),
                }
            }
        };
        while let Ok(event) = rx.try_recv() {
            events(event);
        }

        let mut results = BTreeMap::new();
        let mut answering = None;
        match rest_outcome {
            None => {}
            Some(Ok((node, value))) => {
                // A lone rest machine's answer is bare, a longer rest's a fan-out already cut to
                // the machines sent.
                let entries = match rest.as_slice() {
                    [machine] => BTreeMap::from([(machine.clone(), MachineOutcome::Ok(value))]),
                    _ => match serde_json::from_value::<FanOut>(value) {
                        Ok(fan_out) => self.keep_sent_machines(&node, &rest, fan_out),
                        Err(_) => rest
                            .iter()
                            .map(|machine| {
                                let err = not_a_fan_out_error(&node).with_machine(machine);
                                (machine.clone(), MachineOutcome::Error(err))
                            })
                            .collect(),
                    },
                };
                results.extend(entries);
                answering = Some(node);
            }
            Some(Err(error)) => {
                for machine in rest {
                    let entry = with_machine_if_missing(error.clone(), &machine);
                    results.insert(machine, MachineOutcome::Error(entry));
                }
            }
        }
        for (machine, outcome) in own_outcomes {
            let outcome = match outcome {
                Ok(routed) => MachineOutcome::Ok(routed.value),
                Err(err) => MachineOutcome::Error(with_machine_if_missing(err, &machine)),
            };
            results.insert(machine, outcome);
        }
        // Even when nothing answered, every machine keeps its own entry: a ratcheted machine's
        // refusal says something different from the rest's, and the caller asked for several.
        let merged = fan_out_value(results)?;
        Ok((answering.unwrap_or(fallback_answering), merged))
    }

    /// Lists tools through the first answering configured node, delegating an `on` that names one
    /// machine, alone or in a list, to [`Link::tools_machine`]. Returns the answering node name and
    /// `ToolsResult` JSON.
    pub async fn tools_any(
        &self,
        preferred: Option<&str>,
        on: Option<Value>,
    ) -> Result<(String, Value), ErrorBody> {
        let parsed = parse_optional_target(on.clone())?;
        // A list naming one machine, however often, is that machine's own listing too.
        if let Some(Reach::One(machine)) = parsed.as_ref().map(Reach::of) {
            let routed = self.tools_machine(&machine).await?;
            return Ok((routed.answering(&machine), routed.value));
        }

        let all_candidates = self.ordered_candidates(preferred);
        if all_candidates.is_empty() {
            return Err(
                ErrorBody::new(ErrorCode::NotFound, "No configured nodes are available.")
                    .with_hint("Pair with at least one machine first."),
            );
        }

        let mut primary = Vec::new();
        let mut deferred = Vec::new();
        for c in all_candidates {
            if self.is_learned(&c) && self.is_in_unsynced_backoff(&c) {
                deferred.push(c);
            } else {
                primary.push(c);
            }
        }
        primary.extend(deferred);

        let mut last_err: Option<ErrorBody> = None;
        let mut auth_err: Option<ErrorBody> = None;

        for candidate in primary {
            match self.tools(&candidate, on.clone()).await {
                Ok(value) => {
                    self.clear_unsynced(&candidate);
                    self.record_route(&candidate, MachineRouteStatus::Direct);
                    return Ok((candidate, value));
                }
                Err(err) => {
                    if !is_unsent(&err) {
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        let is_learned = self.is_learned(&candidate);
                        if is_learned {
                            self.mark_unsynced(&candidate);
                        }
                        if auth_err.is_none() || !is_learned {
                            auth_err = Some(err);
                        }
                        continue;
                    }
                    // Nothing was written to this node, so whatever it failed with is its own
                    // word and ends only the attempt through it; only a cancel stops the search.
                    if err.code == ErrorCode::Cancelled {
                        return Err(err);
                    }
                    last_err = Some(err);
                    continue;
                }
            }
        }

        if let Some(err) = auth_err {
            return Err(err);
        }
        Err(last_err.unwrap_or_else(|| {
            ErrorBody::new(
                ErrorCode::Unreachable,
                "Could not reach any configured node.",
            )
        }))
    }

    /// Returns the observed runtime routing status for every configured node and every machine
    /// reached via relay.
    pub fn route_status(&self) -> HashMap<String, MachineRouteStatus> {
        let now = Instant::now();
        let cfg = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let unsynced: HashMap<String, Instant> = self
            .inner
            .unsynced_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|(_, exp)| **exp > now)
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let observed = self
            .inner
            .routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        let mut out = HashMap::new();
        for (machine, status) in &observed {
            out.insert(machine.clone(), status.clone());
        }
        for entry in &cfg.nodes {
            if let Some(pending) = &entry.identity_changed {
                out.insert(
                    entry.node.clone(),
                    MachineRouteStatus::IdentityChanged {
                        reported_by: pending.reported_by.clone(),
                    },
                );
            } else if unsynced.contains_key(&entry.node) {
                let via = match observed.get(&entry.node) {
                    Some(MachineRouteStatus::NotSyncedYet { via, .. }) => via.clone(),
                    Some(MachineRouteStatus::Relay { via }) => Some(via.clone()),
                    _ => None,
                };
                out.insert(
                    entry.node.clone(),
                    MachineRouteStatus::NotSyncedYet {
                        introducer: entry.learned_from.clone(),
                        via,
                    },
                );
            } else {
                out.entry(entry.node.clone())
                    .or_insert(MachineRouteStatus::Direct);
            }
        }
        out
    }

    async fn call_machine_inner(
        &self,
        call_id: Option<String>,
        machine: &str,
        tool: &str,
        arguments: Value,
        events: impl FnMut(Value),
    ) -> Result<RoutedValue, ErrorBody> {
        self.ensure_reaper();
        let args = validate_call_args(arguments, machine)?;
        let (cancel, _active_guard) = self.register_call_id(call_id)?;
        self.call_machine_routed(machine, tool, args, cancel, events)
            .await
    }

    /// Routes one call to `machine`: its local pipe, a cached sealed session, direct, then through
    /// relays (sealed where eligible, unsealed only while the ratchet is not engaged), under the
    /// caller's `cancel` token.
    ///
    /// A [`RelayGate`] refusal means `machine`'s ratchet engaged after the route was planned, and
    /// nothing was sent, so routing starts once more from the configuration as it is now, which
    /// keeps to the machine's own route.
    async fn call_machine_routed(
        &self,
        machine: &str,
        tool: &str,
        args: Value,
        cancel: CancellationToken,
        mut events: impl FnMut(Value),
    ) -> Result<RoutedValue, ErrorBody> {
        match self
            .call_machine_routed_once(machine, tool, args.clone(), cancel.clone(), &mut events)
            .await
        {
            Err(err) if self.refused_by_gate(&err) => {
                self.call_machine_routed_once(machine, tool, args, cancel, &mut events)
                    .await
            }
            other => other,
        }
    }

    /// One pass of [`Link::call_machine_routed`]'s routing, from one configuration snapshot.
    async fn call_machine_routed_once(
        &self,
        machine: &str,
        tool: &str,
        args: Value,
        cancel: CancellationToken,
        mut events: impl FnMut(Value),
    ) -> Result<RoutedValue, ErrorBody> {
        let (entry, has_device_key) = {
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (cfg.direct_node(machine).cloned(), cfg.device_key.is_some())
        };

        // A local-only desktop pipe (e.g. `local`) cannot be relayed through remote SSH peers.
        if let Some(ref e) = entry
            && e.local_program.is_some()
            && e.target.is_none()
        {
            let value = self
                .call_with_cancel(machine, tool, args, None, cancel, &mut events)
                .await?;
            self.record_route(machine, MachineRouteStatus::Direct);
            return Ok(RoutedValue {
                value,
                route: Route::Direct,
            });
        }

        if let Some(ref e) = entry
            && let Some(live) = self.cached_sealed_session(machine, e, None)
        {
            match self
                .call_on_live(&live, tool, args.clone(), cancel.clone(), &mut events)
                .await
            {
                Ok(value) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, live.route_status());
                    return Ok(RoutedValue {
                        value,
                        route: live.route(),
                    });
                }
                Err(CallError::NotWritten(_)) => {
                    self.invalidate_if_same(machine, &live.session);
                }
                Err(err) => {
                    return Err(self.handle_call_error(machine, &live.session, err));
                }
            }
        }

        let entry_is_learned = entry
            .as_ref()
            .is_some_and(|e| e.origin == NodeOrigin::Learned);
        let entry_sealed = entry.as_ref().is_some_and(|e| e.sealed);
        // Another call can complete a sealed session and engage the ratchet while this one runs,
        // so every unsealed relay fallback reads it again instead of trusting the snapshot.
        let sealed_now = || entry_sealed || self.is_node_sealed(machine);
        let entry_learned_from = entry.as_ref().and_then(|e| e.learned_from.clone());
        let in_unsynced_backoff =
            entry_is_learned && !entry_sealed && self.is_in_unsynced_backoff(machine);

        let mut direct_err: Option<ErrorBody> = None;
        let mut learned_auth_err: Option<ErrorBody> = None;

        if entry.is_some() && !in_unsynced_backoff {
            match self
                .call_with_cancel(
                    machine,
                    tool,
                    args.clone(),
                    None,
                    cancel.clone(),
                    &mut events,
                )
                .await
            {
                Ok(value) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok(RoutedValue {
                        value,
                        route: Route::Direct,
                    });
                }
                Err(err) => {
                    if !is_unsent(&err) {
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        if entry_is_learned && !entry_sealed {
                            self.mark_unsynced(machine);
                            learned_auth_err = Some(err);
                        } else {
                            return Err(err);
                        }
                    } else if matches!(err.code, ErrorCode::Unreachable | ErrorCode::Timeout) {
                        direct_err = Some(err);
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        let relays = self.relay_candidates(machine, entry_learned_from.as_deref());
        let mut last_relay_err: Option<ErrorBody> = None;
        let mut relay_auth_err: Option<ErrorBody> = None;
        let mut seal_unsupported_err: Option<(String, ErrorBody)> = None;
        // A ratcheted target's own refusal outranks a later relay's plain `unreachable`.
        let mut own_sshd_err: Option<ErrorBody> = None;
        let mut unknown_machine_err: Option<ErrorBody> = None;
        let mut seal_eligible = cfg!(feature = "ssh")
            && entry.as_ref().is_some_and(|e| e.target.is_some())
            && has_device_key
            && (entry_sealed || (!in_unsynced_backoff && learned_auth_err.is_none()));

        let last_planned_relay = relays.last().cloned();
        for relay in relays {
            if seal_eligible && let Some(ref e) = entry {
                match self
                    .get_or_open_sealed(&relay, machine, e, cancel.clone())
                    .await
                {
                    Ok(live) => match self
                        .call_on_live(&live, tool, args.clone(), cancel.clone(), &mut events)
                        .await
                    {
                        Ok(value) => {
                            self.clear_unsynced(machine);
                            self.record_route(machine, live.route_status());
                            return Ok(RoutedValue {
                                value,
                                route: live.route(),
                            });
                        }
                        Err(CallError::NotWritten(err)) => {
                            self.invalidate_if_same(machine, &live.session);
                            last_relay_err = Some(mark_not_sent(err));
                            continue;
                        }
                        Err(err) => {
                            return Err(self.handle_call_error(machine, &live.session, err));
                        }
                    },
                    Err(
                        SealOpenError::UnsupportedRelay(err)
                        | SealOpenError::UnsupportedTarget(err),
                    ) => {
                        if sealed_now() {
                            if seal_unsupported_err.is_none() {
                                seal_unsupported_err = Some((relay.clone(), err));
                            }
                            continue;
                        }
                    }
                    Err(SealOpenError::OwnSshdUnreachable(err)) => {
                        if sealed_now() {
                            own_sshd_err.get_or_insert(err);
                            continue;
                        }
                    }
                    Err(SealOpenError::TargetAuthUnsynced(err)) => {
                        self.mark_unsynced(machine);
                        learned_auth_err = Some(err);
                        seal_eligible = false;
                    }
                    Err(SealOpenError::TargetIdentityFailed(err) | SealOpenError::Fatal(err)) => {
                        return Err(err);
                    }
                    Err(SealOpenError::Denied(err)) => {
                        // The relay's word, about a tunnel it was asked to open: it ends only
                        // the attempt through this relay.
                        let err = relay_refusal_for(machine, &relay, err);
                        if sealed_now() {
                            seal_unsupported_err.get_or_insert((relay.clone(), err));
                        } else {
                            last_relay_err = Some(err);
                        }
                        continue;
                    }
                    Err(SealOpenError::UnknownMachine(err)) => {
                        unknown_machine_err = Some(err);
                        continue;
                    }
                    Err(SealOpenError::RelayAuthFailed(err)) => {
                        let relay_is_learned = self.is_learned(&relay);
                        if relay_is_learned {
                            self.mark_unsynced(&relay);
                        }
                        if relay_auth_err.is_none() || !relay_is_learned {
                            relay_auth_err = Some(err);
                        }
                        continue;
                    }
                    Err(SealOpenError::Unreachable(err)) => {
                        last_relay_err = Some(err);
                        continue;
                    }
                    Err(SealOpenError::NotApplicable) => {}
                }
            }
            if entry_sealed {
                // Never an unsealed relay for a ratcheted machine: with no sealed route through
                // this relay either, the answer is `seal_required`.
                seal_unsupported_err
                    .get_or_insert_with(|| (relay.clone(), no_sealed_route(machine, &relay)));
                continue;
            }
            if self.is_node_sealed(machine) {
                // The ratchet engaged since this route was planned: plan again, as after a gate
                // refusal, so every relay is asked for a sealed route.
                return Err(gate_refusal(machine, &relay));
            }
            match self
                .call_with_cancel(
                    &relay,
                    tool,
                    args.clone(),
                    Some(Target::One(machine.to_owned())),
                    cancel.clone(),
                    &mut events,
                )
                .await
            {
                Ok(value) => {
                    let status = if in_unsynced_backoff || learned_auth_err.is_some() {
                        MachineRouteStatus::NotSyncedYet {
                            introducer: entry_learned_from.clone(),
                            via: Some(relay.clone()),
                        }
                    } else {
                        MachineRouteStatus::Relay { via: relay.clone() }
                    };
                    self.record_unsealed_route(machine, status);
                    return Ok(RoutedValue {
                        value,
                        route: Route::Relay { via: relay },
                    });
                }
                Err(err) => {
                    // A refusal means the ratchet engaged since this route was planned; the
                    // caller plans again. Cancelling ends every route.
                    if self.refused_by_gate(&err) || err.code == ErrorCode::Cancelled {
                        return Err(err);
                    }
                    if is_unknown_machine(&err) && failed_before_write_through(&err, &relay) {
                        unknown_machine_err = Some(err);
                        continue;
                    }
                    if !is_unsent(&err) {
                        if in_unsynced_backoff || learned_auth_err.is_some() {
                            self.record_unsealed_route(
                                machine,
                                MachineRouteStatus::NotSyncedYet {
                                    introducer: entry_learned_from.clone(),
                                    via: None,
                                },
                            );
                        }
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        let relay_is_learned = self.is_learned(&relay);
                        if relay_is_learned {
                            self.mark_unsynced(&relay);
                        }
                        if relay_auth_err.is_none() || !relay_is_learned {
                            relay_auth_err = Some(err);
                        }
                    } else {
                        // Nothing for the machine was written to this relay, so its failure is
                        // its own word and ends only the attempt through it.
                        last_relay_err = Some(err);
                    }
                }
            }
        }

        if let Some(relay) = last_planned_relay.as_deref()
            && self.ratchet_engaged_since(machine, entry_sealed)
        {
            // The ratchet engaged while relays were tried without a seal: plan again.
            return Err(gate_refusal(machine, relay));
        }

        // If we skipped direct because of a previous unsynced backoff and no relay could be
        // reached, probe direct once so we either recover if the node has since synced or report
        // its refusal honestly.
        if in_unsynced_backoff {
            match self
                .call_with_cancel(machine, tool, args, None, cancel, &mut events)
                .await
            {
                Ok(value) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok(RoutedValue {
                        value,
                        route: Route::Direct,
                    });
                }
                Err(err) => {
                    if is_device_removed_or_unknown(&err) {
                        self.clear_unsynced(machine);
                        return Err(err);
                    }
                    if direct_err.is_none() {
                        direct_err = Some(err);
                    }
                }
            }
        }

        if let Some(auth_err) = relay_auth_err.or(learned_auth_err) {
            self.clear_unsynced(machine);
            return Err(auth_err);
        }
        if sealed_now()
            && let Some((relay, unsupported_err)) = seal_unsupported_err
        {
            return Err(seal_required_error(
                machine,
                &relay,
                unsupported_err,
                direct_err.as_ref(),
            ));
        }
        if sealed_now()
            && let Some(err) = own_sshd_err
        {
            return Err(err);
        }

        if let Some(err) = direct_err.or(last_relay_err) {
            return Err(err);
        }
        let _ = unknown_machine_err;
        Err(unknown_machine_error(machine))
    }

    fn relay_candidates(&self, exclude: &str, preferred_introducer: Option<&str>) -> Vec<String> {
        // Only directly paired nodes may be preferred as relays.
        let paired_preferred = preferred_introducer.filter(|name| self.is_paired(name));
        let ordered = self.ordered_candidates(paired_preferred);
        let mut primary = Vec::new();
        let mut deferred = Vec::new();
        for node in ordered {
            if node == exclude {
                continue;
            }
            if self.is_learned(&node) && self.is_in_unsynced_backoff(&node) {
                deferred.push(node);
            } else {
                primary.push(node);
            }
        }
        primary.extend(deferred);
        primary
    }

    fn is_in_unsynced_backoff(&self, node: &str) -> bool {
        let now = Instant::now();
        let mut map = self
            .inner
            .unsynced_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match map.get(node) {
            Some(&exp) if exp > now => true,
            Some(_) => {
                map.remove(node);
                false
            }
            None => false,
        }
    }

    /// Starts the unsynced backoff for `node`, unless `node` is ratcheted: a sealed machine is
    /// never reached through an unsealed relay, so the backoff (which prefers one) does not apply,
    /// and a call that saw the refusal before the ratchet engaged must not start it late. The
    /// check runs under the configuration lock, the one [`Link::mark_node_sealed`] takes.
    fn mark_unsynced(&self, node: &str) {
        if self.inner.options.unsynced_backoff.is_zero() {
            return;
        }
        let cfg = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cfg.node(node).is_some_and(|n| n.sealed) {
            return;
        }
        self.inner
            .unsynced_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                node.to_owned(),
                Instant::now() + self.inner.options.unsynced_backoff,
            );
    }

    fn clear_unsynced(&self, node: &str) {
        self.inner
            .unsynced_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(node);
    }

    /// Records the route a call to `machine` just took: direct, or a sealed session (whose
    /// `Relay` status names the relay carrying its tunnel). For the legacy `relay` op use
    /// [`Link::record_unsealed_route`].
    fn record_route(&self, machine: &str, status: MachineRouteStatus) {
        self.inner
            .routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(machine.to_owned(), status);
    }

    /// Records a route that an unsealed relay answered for (`Relay` or `NotSyncedYet`), unless
    /// `machine` is ratcheted. A call planned before the ratchet can finish after it; its late
    /// report must not replace the route the ratchet left, so the check and the write both run
    /// under the configuration lock, the one [`Link::mark_node_sealed`] takes.
    fn record_unsealed_route(&self, machine: &str, status: MachineRouteStatus) {
        let cfg = self
            .inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cfg.node(machine).is_some_and(|n| n.sealed) {
            return;
        }
        self.inner
            .routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(machine.to_owned(), status);
    }

    /// Drops what unsealed relays left behind for `machine` once its ratchet engages: the unsynced
    /// backoff and a `Relay` or `NotSyncedYet` route. Whatever a sealed session records after this
    /// stands.
    fn forget_unsealed_route_state(&self, machine: &str) {
        self.clear_unsynced(machine);
        let mut routes = self
            .inner
            .routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(
            routes.get(machine),
            Some(MachineRouteStatus::Relay { .. } | MachineRouteStatus::NotSyncedYet { .. })
        ) {
            routes.remove(machine);
        }
    }

    fn clear_route_state(&self, node: &str) {
        self.clear_unsynced(node);
        self.inner
            .routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(node);
    }

    fn register_call_id(
        &self,
        call_id: Option<String>,
    ) -> Result<(CancellationToken, Option<ActiveCallGuard>), ErrorBody> {
        let cancel = CancellationToken::new();
        let guard = if let Some(id) = call_id {
            let mut active = self
                .inner
                .active_calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active.contains_key(&id) {
                return Err(ErrorBody::new(
                    ErrorCode::Conflict,
                    format!("A call with id {id:?} is already running."),
                )
                .with_hint("Choose a unique call id for each concurrent call."));
            }
            active.insert(id.clone(), cancel.clone());
            drop(active);
            Some(ActiveCallGuard {
                active_calls: Arc::clone(&self.inner),
                id,
            })
        } else {
            None
        };
        Ok((cancel, guard))
    }

    /// Opens a streaming byte-range reader for `path` on `machine` via `legion stream`'s `get`
    /// operation, using the same direct-first with relay fallback routing as [`Link::call_machine`].
    ///
    /// Connects directly when `machine` has a direct entry (unless in unsynced backoff) and falls
    /// back through [`relay_candidates`](Self::relay_candidates) when `machine` has no direct entry
    /// or the direct attempt failed before any stream bytes were sent. A relay must advertise
    /// [`CAP_STREAM_RELAY`] in its stream greeting before `op: "relay"` is sent. A failure after
    /// bytes were sent is never silently retried through another route.
    pub async fn open_content(
        &self,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
    ) -> Result<ContentStream, ErrorBody> {
        self.open_content_with_cancel(machine, path, offset, length, CancellationToken::new())
            .await
    }

    /// Like [`Link::open_content`], aborting the open handshake and the returned stream if `cancel`
    /// fires.
    pub async fn open_content_with_cancel(
        &self,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        cancel: CancellationToken,
    ) -> Result<ContentStream, ErrorBody> {
        self.open_content_with_policy(
            machine,
            path,
            offset,
            length,
            ContentRoutePolicy::Any,
            cancel,
        )
        .await
    }

    /// Like [`Link::open_content_with_cancel`], enforcing `route_policy` so the open never falls
    /// back outside the permitted direct entry or single pinned relay.
    pub async fn open_content_with_policy(
        &self,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        route_policy: ContentRoutePolicy,
        cancel: CancellationToken,
    ) -> Result<ContentStream, ErrorBody> {
        self.open_content_across_sleep(
            machine,
            path,
            offset,
            length,
            route_policy,
            cancel,
            Some(Arc::clone(&self.inner.parked_streams)),
        )
        .await
    }

    /// Like [`Link::open_content_with_cancel`], for background transfer-queue downloads.
    ///
    /// The returned stream still parks its SSH channel and trims buffers when idle, and
    /// transparently reopens on the next read, but it is exempt from the per-link parked-stream
    /// eviction cap so paused viewer streams cannot evict an in-progress download.
    pub async fn open_content_for_transfer_with_cancel(
        &self,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        cancel: CancellationToken,
    ) -> Result<ContentStream, ErrorBody> {
        self.open_content_across_sleep(
            machine,
            path,
            offset,
            length,
            ContentRoutePolicy::Any,
            cancel,
            None,
        )
        .await
    }

    /// Routes one content open to `machine`. A [`RelayGate`] refusal means `machine`'s ratchet
    /// engaged after the route was planned, and nothing was sent, so routing starts once more
    /// from the configuration as it is now.
    #[allow(clippy::too_many_arguments)]
    async fn open_content_inner(
        &self,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        route_policy: ContentRoutePolicy,
        cancel: CancellationToken,
        park_pool: Option<Arc<ParkedStreamPool>>,
    ) -> Result<ContentStream, ErrorBody> {
        let once = || {
            self.open_content_once(
                machine,
                path,
                offset,
                length,
                route_policy.clone(),
                cancel.clone(),
                park_pool.clone(),
            )
        };
        match once().await {
            Err(err) if self.refused_by_gate(&err) => once().await,
            other => other,
        }
    }

    /// One pass of [`Link::open_content_inner`]'s routing, from one configuration snapshot.
    #[allow(clippy::too_many_arguments)]
    async fn open_content_once(
        &self,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        route_policy: ContentRoutePolicy,
        cancel: CancellationToken,
        park_pool: Option<Arc<ParkedStreamPool>>,
    ) -> Result<ContentStream, ErrorBody> {
        self.ensure_reaper();
        if path.is_empty() {
            return Err(
                ErrorBody::new(ErrorCode::InvalidArgs, "Content path cannot be empty.")
                    .with_hint("Pass an absolute or `~`-prefixed file path.")
                    .with_machine(machine),
            );
        }

        let (entry, has_device_key) = {
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (cfg.direct_node(machine).cloned(), cfg.device_key.is_some())
        };

        let allow_direct = !matches!(route_policy, ContentRoutePolicy::RelayOnly(_));
        let allow_relay = !matches!(route_policy, ContentRoutePolicy::DirectOnly);
        let pinned_relay: Option<&str> = match &route_policy {
            ContentRoutePolicy::RelayOnly(relay) | ContentRoutePolicy::DirectOrRelay(relay) => {
                Some(relay.as_str())
            }
            ContentRoutePolicy::Any | ContentRoutePolicy::DirectOnly => None,
        };

        // A local-only desktop pipe (e.g. `local`) cannot be relayed through remote SSH peers.
        if allow_direct
            && let Some(ref e) = entry
            && e.local_program.is_some()
            && e.target.is_none()
        {
            let stream = self
                .open_content_direct(
                    machine,
                    path,
                    offset,
                    length,
                    route_policy,
                    cancel,
                    park_pool,
                )
                .await?;
            self.record_route(machine, MachineRouteStatus::Direct);
            return Ok(stream);
        }

        if let Some(ref e) = entry
            && let Some(live) = self.cached_sealed_session(machine, e, Some(&route_policy))
        {
            match self
                .open_content_on_live(
                    &live,
                    machine,
                    path,
                    offset,
                    length,
                    route_policy.clone(),
                    cancel.clone(),
                    park_pool.clone(),
                )
                .await
            {
                Ok(stream) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, live.route_status());
                    return Ok(stream);
                }
                Err(StreamOpenOrHandshakeError::DeadSession) => {
                    self.invalidate_if_same(machine, &live.session);
                }
                Err(StreamOpenOrHandshakeError::Error(err)) => return Err(err),
            }
        }

        let entry_is_learned = entry
            .as_ref()
            .is_some_and(|e| e.origin == NodeOrigin::Learned);
        let entry_sealed = entry.as_ref().is_some_and(|e| e.sealed);
        // Another call can complete a sealed session and engage the ratchet while this one runs,
        // so every unsealed relay fallback reads it again instead of trusting the snapshot.
        let sealed_now = || entry_sealed || self.is_node_sealed(machine);
        let entry_learned_from = entry.as_ref().and_then(|e| e.learned_from.clone());
        let in_unsynced_backoff =
            entry_is_learned && !entry_sealed && self.is_in_unsynced_backoff(machine);

        let mut direct_err: Option<ErrorBody> = None;
        let mut learned_auth_err: Option<ErrorBody> = None;

        if allow_direct && entry.is_some() && !in_unsynced_backoff {
            match self
                .open_content_direct(
                    machine,
                    path,
                    offset,
                    length,
                    route_policy.clone(),
                    cancel.clone(),
                    park_pool.clone(),
                )
                .await
            {
                Ok(stream) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok(stream);
                }
                Err(err) => {
                    if !allow_relay {
                        return Err(err);
                    }
                    if !is_unsent(&err) {
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        if entry_is_learned && !entry_sealed {
                            self.mark_unsynced(machine);
                            learned_auth_err = Some(err);
                        } else {
                            return Err(err);
                        }
                    } else if matches!(err.code, ErrorCode::Unreachable | ErrorCode::Timeout) {
                        direct_err = Some(err);
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        if !allow_relay {
            if entry.is_none() {
                return Err(ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!("Can't reach {machine} right now."),
                )
                .with_machine(machine));
            }
            if in_unsynced_backoff {
                match self
                    .open_content_direct(
                        machine,
                        path,
                        offset,
                        length,
                        route_policy,
                        cancel,
                        park_pool,
                    )
                    .await
                {
                    Ok(stream) => {
                        self.clear_unsynced(machine);
                        self.record_route(machine, MachineRouteStatus::Direct);
                        return Ok(stream);
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        let relays: Vec<String> = match pinned_relay {
            Some(relay) => {
                let configured = self
                    .inner
                    .config
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .node(relay)
                    .is_some();
                if configured && relay != machine {
                    vec![relay.to_owned()]
                } else {
                    Vec::new()
                }
            }
            None => self.relay_candidates(machine, entry_learned_from.as_deref()),
        };
        let mut last_relay_err: Option<ErrorBody> = None;
        let mut relay_auth_err: Option<ErrorBody> = None;
        let mut old_relay_err: Option<ErrorBody> = None;
        let mut seal_unsupported_err: Option<(String, ErrorBody)> = None;
        // A ratcheted target's own refusal outranks a later relay's plain `unreachable`.
        let mut own_sshd_err: Option<ErrorBody> = None;
        let mut unknown_machine_err: Option<ErrorBody> = None;
        let mut seal_eligible = cfg!(feature = "ssh")
            && entry.as_ref().is_some_and(|e| e.target.is_some())
            && has_device_key
            && (entry_sealed || (!in_unsynced_backoff && learned_auth_err.is_none()));

        let last_planned_relay = relays.last().cloned();
        for relay in relays {
            if seal_eligible && let Some(ref e) = entry {
                match self
                    .get_or_open_sealed(&relay, machine, e, cancel.clone())
                    .await
                {
                    Ok(live) => match self
                        .open_content_on_live(
                            &live,
                            machine,
                            path,
                            offset,
                            length,
                            route_policy.clone(),
                            cancel.clone(),
                            park_pool.clone(),
                        )
                        .await
                    {
                        Ok(stream) => {
                            self.clear_unsynced(machine);
                            self.record_route(machine, live.route_status());
                            return Ok(stream);
                        }
                        Err(StreamOpenOrHandshakeError::DeadSession) => {
                            self.invalidate_if_same(machine, &live.session);
                            last_relay_err = Some(mark_not_sent(
                                ErrorBody::new(
                                    ErrorCode::Unreachable,
                                    format!("The sealed session to {machine} via {relay} closed before opening the stream."),
                                )
                                .with_machine(machine),
                            ));
                            continue;
                        }
                        Err(StreamOpenOrHandshakeError::Error(err)) => return Err(err),
                    },
                    Err(
                        SealOpenError::UnsupportedRelay(err)
                        | SealOpenError::UnsupportedTarget(err),
                    ) => {
                        if sealed_now() {
                            if seal_unsupported_err.is_none() {
                                seal_unsupported_err = Some((relay.clone(), err));
                            }
                            continue;
                        }
                    }
                    Err(SealOpenError::OwnSshdUnreachable(err)) => {
                        if sealed_now() {
                            own_sshd_err.get_or_insert(err);
                            continue;
                        }
                    }
                    Err(SealOpenError::TargetAuthUnsynced(err)) => {
                        self.mark_unsynced(machine);
                        learned_auth_err = Some(err);
                        seal_eligible = false;
                    }
                    Err(SealOpenError::TargetIdentityFailed(err) | SealOpenError::Fatal(err)) => {
                        return Err(err);
                    }
                    Err(SealOpenError::Denied(err)) => {
                        // The relay's word, about a tunnel it was asked to open: it ends only
                        // the attempt through this relay.
                        let err = relay_refusal_for(machine, &relay, err);
                        if sealed_now() {
                            seal_unsupported_err.get_or_insert((relay.clone(), err));
                        } else {
                            last_relay_err = Some(err);
                        }
                        continue;
                    }
                    Err(SealOpenError::UnknownMachine(err)) => {
                        unknown_machine_err = Some(err);
                        continue;
                    }
                    Err(SealOpenError::RelayAuthFailed(err)) => {
                        let relay_is_learned = self.is_learned(&relay);
                        if relay_is_learned {
                            self.mark_unsynced(&relay);
                        }
                        if relay_auth_err.is_none() || !relay_is_learned {
                            relay_auth_err = Some(err);
                        }
                        continue;
                    }
                    Err(SealOpenError::Unreachable(err)) => {
                        last_relay_err = Some(err);
                        continue;
                    }
                    Err(SealOpenError::NotApplicable) => {}
                }
            }
            if entry_sealed {
                // Never an unsealed relay for a ratcheted machine: with no sealed route through
                // this relay either, the answer is `seal_required`.
                seal_unsupported_err
                    .get_or_insert_with(|| (relay.clone(), no_sealed_route(machine, &relay)));
                continue;
            }
            if self.is_node_sealed(machine) {
                // The ratchet engaged since this route was planned: plan again, as after a gate
                // refusal, so every relay is asked for a sealed route.
                return Err(gate_refusal(machine, &relay));
            }
            match self
                .open_content_via_relay(
                    &relay,
                    machine,
                    path,
                    offset,
                    length,
                    route_policy.clone(),
                    cancel.clone(),
                    park_pool.clone(),
                )
                .await
            {
                Ok(stream) => {
                    let status = if in_unsynced_backoff || learned_auth_err.is_some() {
                        MachineRouteStatus::NotSyncedYet {
                            introducer: entry_learned_from.clone(),
                            via: Some(relay.clone()),
                        }
                    } else {
                        MachineRouteStatus::Relay { via: relay }
                    };
                    self.record_unsealed_route(machine, status);
                    return Ok(stream);
                }
                Err(err) => {
                    // A refusal means the ratchet engaged since this route was planned; the
                    // caller plans again. Cancelling ends every route.
                    if self.refused_by_gate(&err) || err.code == ErrorCode::Cancelled {
                        return Err(err);
                    }
                    if is_relay_too_old(&err) && failed_before_write_through(&err, &relay) {
                        if old_relay_err.is_none() {
                            old_relay_err = Some(err);
                        }
                        continue;
                    }
                    if is_unknown_machine(&err) && failed_before_write_through(&err, &relay) {
                        unknown_machine_err = Some(err);
                        continue;
                    }
                    if !is_unsent(&err) {
                        if in_unsynced_backoff || learned_auth_err.is_some() {
                            self.record_unsealed_route(
                                machine,
                                MachineRouteStatus::NotSyncedYet {
                                    introducer: entry_learned_from.clone(),
                                    via: None,
                                },
                            );
                        }
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        let relay_is_learned = self.is_learned(&relay);
                        if relay_is_learned {
                            self.mark_unsynced(&relay);
                        }
                        if relay_auth_err.is_none() || !relay_is_learned {
                            relay_auth_err = Some(err);
                        }
                    } else {
                        // Nothing for the machine was written to this relay, so its failure is
                        // its own word and ends only the attempt through it.
                        last_relay_err = Some(err);
                    }
                }
            }
        }

        if let Some(relay) = last_planned_relay.as_deref()
            && self.ratchet_engaged_since(machine, entry_sealed)
        {
            // The ratchet engaged while relays were tried without a seal: plan again.
            return Err(gate_refusal(machine, relay));
        }

        if allow_direct && in_unsynced_backoff {
            match self
                .open_content_direct(
                    machine,
                    path,
                    offset,
                    length,
                    route_policy.clone(),
                    cancel,
                    park_pool,
                )
                .await
            {
                Ok(stream) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok(stream);
                }
                Err(err) => {
                    if is_device_removed_or_unknown(&err) {
                        learned_auth_err = Some(err);
                    } else if direct_err.is_none() {
                        direct_err = Some(err);
                    }
                }
            }
        }

        if sealed_now()
            && relay_auth_err.is_none()
            && let Some((relay, unsupported_err)) = seal_unsupported_err
        {
            return Err(seal_required_error(
                machine,
                &relay,
                unsupported_err,
                direct_err.as_ref(),
            ));
        }
        if sealed_now()
            && relay_auth_err.is_none()
            && let Some(err) = own_sshd_err
        {
            return Err(err);
        }

        if let Some(relay) = pinned_relay
            && direct_err.is_none()
            && last_relay_err.is_none()
            && relay_auth_err.is_none()
            && old_relay_err.is_none()
            && learned_auth_err.is_none()
            && unknown_machine_err.is_none()
        {
            return Err(ErrorBody::new(
                ErrorCode::Unreachable,
                format!("Can't reach {relay} right now."),
            )
            .with_machine(relay));
        }

        Err(self.resolve_stream_fallback_error(
            machine,
            entry_learned_from,
            in_unsynced_backoff,
            learned_auth_err,
            direct_err,
            relay_auth_err,
            old_relay_err,
            last_relay_err,
            unknown_machine_err,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_stream_fallback_error(
        &self,
        machine: &str,
        entry_learned_from: Option<String>,
        in_unsynced_backoff: bool,
        learned_auth_err: Option<ErrorBody>,
        direct_err: Option<ErrorBody>,
        relay_auth_err: Option<ErrorBody>,
        old_relay_err: Option<ErrorBody>,
        last_relay_err: Option<ErrorBody>,
        unknown_machine_err: Option<ErrorBody>,
    ) -> ErrorBody {
        if let Some(auth_err) = relay_auth_err {
            if learned_auth_err.is_none() && !in_unsynced_backoff {
                self.clear_unsynced(machine);
            }
            return auth_err;
        }
        if let Some(old_err) = old_relay_err {
            if in_unsynced_backoff || learned_auth_err.is_some() {
                self.mark_unsynced(machine);
                self.record_unsealed_route(
                    machine,
                    MachineRouteStatus::NotSyncedYet {
                        introducer: entry_learned_from,
                        via: None,
                    },
                );
            } else if direct_err.is_some()
                && !self.is_node_sealed(machine)
                && let Some(relay_name) = old_err
                    .details
                    .as_ref()
                    .and_then(|d| d.get("relay"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| old_err.machine.clone())
            {
                self.record_unsealed_route(machine, MachineRouteStatus::Relay { via: relay_name });
            }
            return attach_direct_error(old_err, learned_auth_err.as_ref().or(direct_err.as_ref()));
        }
        if let Some(auth_err) = learned_auth_err {
            self.clear_unsynced(machine);
            return auth_err;
        }
        if let Some(err) = direct_err.or(last_relay_err) {
            return err;
        }
        let _ = unknown_machine_err;
        unknown_machine_error(machine)
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_content_direct(
        &self,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        route_policy: ContentRoutePolicy,
        cancel: CancellationToken,
        park_pool: Option<Arc<ParkedStreamPool>>,
    ) -> Result<ContentStream, ErrorBody> {
        let (mut raw, opener, live, flight) =
            self.open_stream_on_peer(machine, cancel.clone()).await?;

        // Attach the in-flight session guard to the raw channel's lifecycle guard rather than to
        // `ContentStream` itself so parking an idle stream releases both its SSH channel slot and
        // its session flight pin; reopening acquires a fresh session if the old one closed.
        let prev_guard = raw.guard.take();
        raw.guard = Some(Box::new((prev_guard, flight)));

        let reopen_mode = if live.config_snapshot.local_program.is_some()
            && live.config_snapshot.target.is_none()
        {
            StreamReopenMode::DirectPeer(machine.to_owned())
        } else {
            StreamReopenMode::RoutedMachine {
                machine: machine.to_owned(),
                route_policy,
            }
        };
        let reopener: Arc<dyn crate::content::StreamOpener> = Arc::new(LinkStreamOpener {
            link: self.clone(),
            mode: reopen_mode,
            window_policy: opener.window_policy(),
            moved_to_machine: AtomicBool::new(false),
        });

        let cap_session = live.clone();
        let record_caps = move |caps: Vec<String>| {
            cap_session.record_stream_capabilities(caps);
        };

        handshake_get_with_route(
            raw,
            Some(reopener),
            machine,
            Route::Direct,
            path,
            offset,
            length,
            live.config_snapshot.principal.as_deref(),
            self.inner.options.ssh_timeouts.handshake,
            cancel,
            ContentStreamOptions {
                park_pool,
                ..ContentStreamOptions::default()
            },
            Some(&record_caps),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_content_on_live(
        &self,
        live: &LiveSession,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        route_policy: ContentRoutePolicy,
        cancel: CancellationToken,
        park_pool: Option<Arc<ParkedStreamPool>>,
    ) -> Result<ContentStream, StreamOpenOrHandshakeError> {
        let flight = live.acquire_flight();
        let (mut raw, opener) = match self.open_stream_on(live, machine, cancel.clone()).await {
            Ok(pair) => pair,
            Err(StreamOpenError::DeadSession(_)) => {
                drop(flight);
                return Err(StreamOpenOrHandshakeError::DeadSession);
            }
            Err(StreamOpenError::ChannelRefused(body)) => {
                drop(flight);
                return Err(StreamOpenOrHandshakeError::Error(mark_not_sent(
                    body.with_machine(machine),
                )));
            }
            Err(StreamOpenError::Failed(body)) => {
                drop(flight);
                let body = body.with_machine(machine);
                let body = if matches!(body.code, ErrorCode::Unreachable | ErrorCode::Timeout) {
                    mark_not_sent(body)
                } else {
                    body
                };
                return Err(StreamOpenOrHandshakeError::Error(body));
            }
        };
        let prev_guard = raw.guard.take();
        raw.guard = Some(Box::new((prev_guard, flight)));

        let reopener: Arc<dyn crate::content::StreamOpener> = Arc::new(LinkStreamOpener {
            link: self.clone(),
            mode: StreamReopenMode::RoutedMachine {
                machine: machine.to_owned(),
                route_policy,
            },
            window_policy: opener.window_policy(),
            moved_to_machine: AtomicBool::new(false),
        });

        let cap_session = live.clone();
        let record_caps = move |caps: Vec<String>| {
            cap_session.record_stream_capabilities(caps);
        };

        let as_principal = if live.via.is_some() {
            None
        } else {
            live.config_snapshot.principal.as_deref()
        };

        handshake_get_with_route(
            raw,
            Some(reopener),
            machine,
            live.route(),
            path,
            offset,
            length,
            as_principal,
            self.inner.options.ssh_timeouts.handshake,
            cancel,
            ContentStreamOptions {
                park_pool,
                ..ContentStreamOptions::default()
            },
            Some(&record_caps),
        )
        .await
        .map_err(StreamOpenOrHandshakeError::Error)
    }

    /// Opens `path` on `machine` through the unsealed relay `relay`. The relay's `get` envelope,
    /// and every later window's, is written through the [`RelayGate`] for `machine`.
    #[allow(clippy::too_many_arguments)]
    async fn open_content_via_relay(
        &self,
        relay: &str,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        route_policy: ContentRoutePolicy,
        cancel: CancellationToken,
        park_pool: Option<Arc<ParkedStreamPool>>,
    ) -> Result<ContentStream, ErrorBody> {
        let (greeted, opener, relay_live) = self
            .open_relay_stream(relay, machine, CONTENT_STREAM_BUF_BYTES, cancel.clone())
            .await?;
        let reopener: Arc<dyn crate::content::StreamOpener> = Arc::new(LinkStreamOpener {
            link: self.clone(),
            mode: StreamReopenMode::RelayedOrSealed {
                relay: relay.to_owned(),
                machine: machine.to_owned(),
                route_policy,
            },
            window_policy: opener.window_policy(),
            moved_to_machine: AtomicBool::new(false),
        });
        handshake_get_relayed(
            greeted,
            reopener,
            machine,
            self.relay_gate(relay, &Reach::One(machine.to_owned())),
            path,
            offset,
            length,
            relay_live.config_snapshot.principal.as_deref(),
            self.inner.options.ssh_timeouts.handshake,
            cancel,
            ContentStreamOptions {
                park_pool,
                ..ContentStreamOptions::default()
            },
        )
        .await
    }

    /// Opens and greets a stream channel to the unsealed relay `relay` for a request on behalf of
    /// `machine`, and checks that the relay can pass streams along.
    ///
    /// Nothing for `machine` has been written yet, so every failure here is the relay's word: it
    /// comes back unsent with `details.relay` (see [`crate::unsent_via`]) and ends only the
    /// attempt through this relay. The returned stream holds the relay session's in-flight pin.
    async fn open_relay_stream(
        &self,
        relay: &str,
        machine: &str,
        buf_bytes: usize,
        cancel: CancellationToken,
    ) -> Result<
        (
            crate::content::GreetedStream,
            Arc<dyn crate::content::StreamOpener>,
            LiveSession,
        ),
        ErrorBody,
    > {
        let opened = async {
            if self.stream_supports(relay, CAP_STREAM_RELAY) == Some(false) {
                return Err(relay_too_old_error(relay, machine));
            }
            let (mut raw, opener, relay_live, flight) =
                self.open_stream_on_peer(relay, cancel.clone()).await?;
            let prev_guard = raw.guard.take();
            raw.guard = Some(Box::new((prev_guard, flight)));
            let greeted = greet_raw_stream(
                raw,
                relay,
                buf_bytes,
                self.inner.options.ssh_timeouts.handshake,
                &cancel,
            )
            .await?;
            relay_live.record_stream_capabilities(greeted.capabilities.clone());
            if !greeted.capabilities.iter().any(|c| c == CAP_STREAM_RELAY) {
                greeted.cancel.cancel();
                return Err(relay_too_old_error(relay, machine));
            }
            Ok((greeted, opener, relay_live))
        }
        .await;
        opened.map_err(|err| {
            if err.code == ErrorCode::Cancelled {
                err
            } else {
                crate::unsent_via(err, relay)
            }
        })
    }

    /// Returns the stream capabilities observed on the live session to `machine`, or `None` if no
    /// `legion stream` greeting has been received on the current session yet.
    pub fn stream_capabilities(&self, machine: &str) -> Option<Vec<String>> {
        let slot = self
            .inner
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(machine)
            .cloned()?;
        let guard = slot
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let live = guard.as_ref()?;
        if !live.session.is_alive() {
            return None;
        }
        live.stream_capabilities()
    }

    /// Reports whether the live session to `machine` advertised `capability` on `legion stream`:
    /// `Some(true)` when supported, `Some(false)` when a stream greeting was observed without it
    /// (an older node), or `None` when no stream has been opened on the active session yet.
    pub fn stream_supports(&self, machine: &str, capability: &str) -> Option<bool> {
        self.stream_capabilities(machine)
            .map(|caps| caps.iter().any(|c| c == capability))
    }

    /// Opens a resumable bulk-pipe upload (`legion stream`'s `put`) to `request.path` on `machine`,
    /// using the same direct-first with relay fallback routing as [`Link::call_machine`].
    ///
    /// A failure after request bytes were sent is never silently retried through another route.
    pub async fn open_put(
        &self,
        machine: &str,
        request: PutRequest,
    ) -> Result<PutStream, ErrorBody> {
        self.open_put_with_cancel(machine, request, CancellationToken::new())
            .await
    }

    /// Like [`Link::open_put`], aborting the open handshake or in-progress upload if `cancel`
    /// fires.
    ///
    /// A [`RelayGate`] refusal means `machine`'s ratchet engaged after the route was planned, and
    /// nothing was sent, so routing starts once more from the configuration as it is now.
    pub async fn open_put_with_cancel(
        &self,
        machine: &str,
        request: PutRequest,
        cancel: CancellationToken,
    ) -> Result<PutStream, ErrorBody> {
        self.ensure_reaper();
        if request.path.is_empty() {
            return Err(
                ErrorBody::new(ErrorCode::InvalidArgs, "Upload path cannot be empty.")
                    .with_hint("Pass an absolute or `~`-prefixed destination path.")
                    .with_machine(machine),
            );
        }
        validate_blake3_hash(&request.hash, machine)?;
        match self
            .open_put_once(machine, request.clone(), cancel.clone())
            .await
        {
            Err(err) if self.refused_by_gate(&err) => {
                self.open_put_once(machine, request, cancel).await
            }
            other => other,
        }
    }

    /// One pass of [`Link::open_put_with_cancel`]'s routing, from one configuration snapshot.
    async fn open_put_once(
        &self,
        machine: &str,
        request: PutRequest,
        cancel: CancellationToken,
    ) -> Result<PutStream, ErrorBody> {
        let (entry, has_device_key) = {
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (cfg.direct_node(machine).cloned(), cfg.device_key.is_some())
        };

        // A local-only desktop pipe (e.g. `local`) cannot be relayed through remote SSH peers.
        if let Some(ref e) = entry
            && e.local_program.is_some()
            && e.target.is_none()
        {
            let stream = self.open_put_direct(machine, &request, cancel).await?;
            self.record_route(machine, MachineRouteStatus::Direct);
            return Ok(stream);
        }

        if let Some(ref e) = entry
            && let Some(live) = self.cached_sealed_session(machine, e, None)
        {
            match self
                .open_put_on_live(&live, machine, &request, cancel.clone())
                .await
            {
                Ok(stream) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, live.route_status());
                    return Ok(stream);
                }
                Err(StreamOpenOrHandshakeError::DeadSession) => {
                    self.invalidate_if_same(machine, &live.session);
                }
                Err(StreamOpenOrHandshakeError::Error(err)) => return Err(err),
            }
        }

        let entry_is_learned = entry
            .as_ref()
            .is_some_and(|e| e.origin == NodeOrigin::Learned);
        let entry_sealed = entry.as_ref().is_some_and(|e| e.sealed);
        // Another call can complete a sealed session and engage the ratchet while this one runs,
        // so every unsealed relay fallback reads it again instead of trusting the snapshot.
        let sealed_now = || entry_sealed || self.is_node_sealed(machine);
        let entry_learned_from = entry.as_ref().and_then(|e| e.learned_from.clone());
        let in_unsynced_backoff =
            entry_is_learned && !entry_sealed && self.is_in_unsynced_backoff(machine);

        let mut direct_err: Option<ErrorBody> = None;
        let mut learned_auth_err: Option<ErrorBody> = None;

        if entry.is_some() && !in_unsynced_backoff {
            match self
                .open_put_direct(machine, &request, cancel.clone())
                .await
            {
                Ok(stream) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok(stream);
                }
                Err(err) => {
                    if !is_unsent(&err) {
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        if entry_is_learned && !entry_sealed {
                            self.mark_unsynced(machine);
                            learned_auth_err = Some(err);
                        } else {
                            return Err(err);
                        }
                    } else if matches!(err.code, ErrorCode::Unreachable | ErrorCode::Timeout) {
                        direct_err = Some(err);
                    } else {
                        return Err(err);
                    }
                }
            }
        }

        let relays = self.relay_candidates(machine, entry_learned_from.as_deref());
        let mut last_relay_err: Option<ErrorBody> = None;
        let mut relay_auth_err: Option<ErrorBody> = None;
        let mut old_relay_err: Option<ErrorBody> = None;
        let mut seal_unsupported_err: Option<(String, ErrorBody)> = None;
        // A ratcheted target's own refusal outranks a later relay's plain `unreachable`.
        let mut own_sshd_err: Option<ErrorBody> = None;
        let mut unknown_machine_err: Option<ErrorBody> = None;
        let mut seal_eligible = cfg!(feature = "ssh")
            && entry.as_ref().is_some_and(|e| e.target.is_some())
            && has_device_key
            && (entry_sealed || (!in_unsynced_backoff && learned_auth_err.is_none()));

        let last_planned_relay = relays.last().cloned();
        for relay in relays {
            if seal_eligible && let Some(ref e) = entry {
                match self
                    .get_or_open_sealed(&relay, machine, e, cancel.clone())
                    .await
                {
                    Ok(live) => match self
                        .open_put_on_live(&live, machine, &request, cancel.clone())
                        .await
                    {
                        Ok(stream) => {
                            self.clear_unsynced(machine);
                            self.record_route(machine, live.route_status());
                            return Ok(stream);
                        }
                        Err(StreamOpenOrHandshakeError::DeadSession) => {
                            self.invalidate_if_same(machine, &live.session);
                            last_relay_err = Some(mark_not_sent(
                                ErrorBody::new(
                                    ErrorCode::Unreachable,
                                    format!("The sealed session to {machine} via {relay} closed before opening the upload."),
                                )
                                .with_machine(machine),
                            ));
                            continue;
                        }
                        Err(StreamOpenOrHandshakeError::Error(err)) => return Err(err),
                    },
                    Err(
                        SealOpenError::UnsupportedRelay(err)
                        | SealOpenError::UnsupportedTarget(err),
                    ) => {
                        if sealed_now() {
                            if seal_unsupported_err.is_none() {
                                seal_unsupported_err = Some((relay.clone(), err));
                            }
                            continue;
                        }
                    }
                    Err(SealOpenError::OwnSshdUnreachable(err)) => {
                        if sealed_now() {
                            own_sshd_err.get_or_insert(err);
                            continue;
                        }
                    }
                    Err(SealOpenError::TargetAuthUnsynced(err)) => {
                        self.mark_unsynced(machine);
                        learned_auth_err = Some(err);
                        seal_eligible = false;
                    }
                    Err(SealOpenError::TargetIdentityFailed(err) | SealOpenError::Fatal(err)) => {
                        return Err(err);
                    }
                    Err(SealOpenError::Denied(err)) => {
                        // The relay's word, about a tunnel it was asked to open: it ends only
                        // the attempt through this relay.
                        let err = relay_refusal_for(machine, &relay, err);
                        if sealed_now() {
                            seal_unsupported_err.get_or_insert((relay.clone(), err));
                        } else {
                            last_relay_err = Some(err);
                        }
                        continue;
                    }
                    Err(SealOpenError::UnknownMachine(err)) => {
                        unknown_machine_err = Some(err);
                        continue;
                    }
                    Err(SealOpenError::RelayAuthFailed(err)) => {
                        let relay_is_learned = self.is_learned(&relay);
                        if relay_is_learned {
                            self.mark_unsynced(&relay);
                        }
                        if relay_auth_err.is_none() || !relay_is_learned {
                            relay_auth_err = Some(err);
                        }
                        continue;
                    }
                    Err(SealOpenError::Unreachable(err)) => {
                        last_relay_err = Some(err);
                        continue;
                    }
                    Err(SealOpenError::NotApplicable) => {}
                }
            }
            if entry_sealed {
                // Never an unsealed relay for a ratcheted machine: with no sealed route through
                // this relay either, the answer is `seal_required`.
                seal_unsupported_err
                    .get_or_insert_with(|| (relay.clone(), no_sealed_route(machine, &relay)));
                continue;
            }
            if self.is_node_sealed(machine) {
                // The ratchet engaged since this route was planned: plan again, as after a gate
                // refusal, so every relay is asked for a sealed route.
                return Err(gate_refusal(machine, &relay));
            }
            match self
                .open_put_via_relay(&relay, machine, &request, cancel.clone())
                .await
            {
                Ok(stream) => {
                    let status = if in_unsynced_backoff || learned_auth_err.is_some() {
                        MachineRouteStatus::NotSyncedYet {
                            introducer: entry_learned_from.clone(),
                            via: Some(relay.clone()),
                        }
                    } else {
                        MachineRouteStatus::Relay { via: relay }
                    };
                    self.record_unsealed_route(machine, status);
                    return Ok(stream);
                }
                Err(err) => {
                    // A refusal means the ratchet engaged since this route was planned; the
                    // caller plans again. Cancelling ends every route.
                    if self.refused_by_gate(&err) || err.code == ErrorCode::Cancelled {
                        return Err(err);
                    }
                    if is_relay_too_old(&err) && failed_before_write_through(&err, &relay) {
                        if old_relay_err.is_none() {
                            old_relay_err = Some(err);
                        }
                        continue;
                    }
                    if is_unknown_machine(&err) && failed_before_write_through(&err, &relay) {
                        unknown_machine_err = Some(err);
                        continue;
                    }
                    if !is_unsent(&err) {
                        if in_unsynced_backoff || learned_auth_err.is_some() {
                            self.record_unsealed_route(
                                machine,
                                MachineRouteStatus::NotSyncedYet {
                                    introducer: entry_learned_from.clone(),
                                    via: None,
                                },
                            );
                        }
                        return Err(err);
                    }
                    if is_device_removed_or_unknown(&err) {
                        let relay_is_learned = self.is_learned(&relay);
                        if relay_is_learned {
                            self.mark_unsynced(&relay);
                        }
                        if relay_auth_err.is_none() || !relay_is_learned {
                            relay_auth_err = Some(err);
                        }
                    } else {
                        // Nothing for the machine was written to this relay, so its failure is
                        // its own word and ends only the attempt through it.
                        last_relay_err = Some(err);
                    }
                }
            }
        }

        if let Some(relay) = last_planned_relay.as_deref()
            && self.ratchet_engaged_since(machine, entry_sealed)
        {
            // The ratchet engaged while relays were tried without a seal: plan again.
            return Err(gate_refusal(machine, relay));
        }

        if in_unsynced_backoff {
            match self.open_put_direct(machine, &request, cancel).await {
                Ok(stream) => {
                    self.clear_unsynced(machine);
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok(stream);
                }
                Err(err) => {
                    if is_device_removed_or_unknown(&err) {
                        learned_auth_err = Some(err);
                    } else if direct_err.is_none() {
                        direct_err = Some(err);
                    }
                }
            }
        }

        if sealed_now()
            && relay_auth_err.is_none()
            && let Some((relay, unsupported_err)) = seal_unsupported_err
        {
            return Err(seal_required_error(
                machine,
                &relay,
                unsupported_err,
                direct_err.as_ref(),
            ));
        }
        if sealed_now()
            && relay_auth_err.is_none()
            && let Some(err) = own_sshd_err
        {
            return Err(err);
        }

        Err(self.resolve_stream_fallback_error(
            machine,
            entry_learned_from,
            in_unsynced_backoff,
            learned_auth_err,
            direct_err,
            relay_auth_err,
            old_relay_err,
            last_relay_err,
            unknown_machine_err,
        ))
    }

    async fn open_put_direct(
        &self,
        machine: &str,
        request: &PutRequest,
        cancel: CancellationToken,
    ) -> Result<PutStream, ErrorBody> {
        let (raw, _opener, live, flight) =
            self.open_stream_on_peer(machine, cancel.clone()).await?;

        let cap_session = live.clone();
        let record_caps = move |caps: Vec<String>| {
            cap_session.record_stream_capabilities(caps);
        };

        let mut stream = handshake_put_with_route(
            raw,
            machine,
            Route::Direct,
            request,
            live.config_snapshot.principal.as_deref(),
            self.inner.options.ssh_timeouts.handshake,
            cancel,
            Some(&record_caps),
        )
        .await?;
        stream.attach_flight(Box::new(flight));
        Ok(stream)
    }

    async fn open_put_on_live(
        &self,
        live: &LiveSession,
        machine: &str,
        request: &PutRequest,
        cancel: CancellationToken,
    ) -> Result<PutStream, StreamOpenOrHandshakeError> {
        let flight = live.acquire_flight();
        let (raw, _opener) = match self.open_stream_on(live, machine, cancel.clone()).await {
            Ok(pair) => pair,
            Err(StreamOpenError::DeadSession(_)) => {
                drop(flight);
                return Err(StreamOpenOrHandshakeError::DeadSession);
            }
            Err(StreamOpenError::ChannelRefused(body)) => {
                drop(flight);
                return Err(StreamOpenOrHandshakeError::Error(mark_not_sent(
                    body.with_machine(machine),
                )));
            }
            Err(StreamOpenError::Failed(body)) => {
                drop(flight);
                let body = body.with_machine(machine);
                let body = if matches!(body.code, ErrorCode::Unreachable | ErrorCode::Timeout) {
                    mark_not_sent(body)
                } else {
                    body
                };
                return Err(StreamOpenOrHandshakeError::Error(body));
            }
        };

        let cap_session = live.clone();
        let record_caps = move |caps: Vec<String>| {
            cap_session.record_stream_capabilities(caps);
        };

        let as_principal = if live.via.is_some() {
            None
        } else {
            live.config_snapshot.principal.as_deref()
        };

        let mut stream = handshake_put_with_route(
            raw,
            machine,
            live.route(),
            request,
            as_principal,
            self.inner.options.ssh_timeouts.handshake,
            cancel,
            Some(&record_caps),
        )
        .await
        .map_err(StreamOpenOrHandshakeError::Error)?;
        stream.attach_flight(Box::new(flight));
        Ok(stream)
    }

    /// Opens an upload to `machine` through the unsealed relay `relay`. The relay's `put`
    /// envelope and every byte written to the upload go through the [`RelayGate`] for `machine`.
    async fn open_put_via_relay(
        &self,
        relay: &str,
        machine: &str,
        request: &PutRequest,
        cancel: CancellationToken,
    ) -> Result<PutStream, ErrorBody> {
        let (greeted, _opener, relay_live) = self
            .open_relay_stream(relay, machine, PUT_STREAM_BUF_BYTES, cancel.clone())
            .await?;
        handshake_put_relayed(
            greeted,
            machine,
            self.relay_gate(relay, &Reach::One(machine.to_owned())),
            request,
            relay_live.config_snapshot.principal.as_deref(),
            self.inner.options.ssh_timeouts.handshake,
            cancel,
        )
        .await
    }

    async fn open_stream_on_peer(
        &self,
        peer: &str,
        cancel: CancellationToken,
    ) -> Result<
        (
            crate::content::RawStream,
            Arc<dyn crate::content::StreamOpener>,
            LiveSession,
            InFlightGuard,
        ),
        ErrorBody,
    > {
        self.open_stream_with_recovery(peer, cancel)
            .await
            .map_err(|err| match err {
                StreamOpenError::DeadSession(body) | StreamOpenError::ChannelRefused(body) => {
                    mark_not_sent(body.with_machine(peer))
                }
                StreamOpenError::Failed(body) => {
                    let body = body.with_machine(peer);
                    if matches!(body.code, ErrorCode::Unreachable | ErrorCode::Timeout) {
                        mark_not_sent(body)
                    } else {
                        body
                    }
                }
            })
    }

    fn try_claim_channel_refused_reconnect(&self, machine: &str) -> bool {
        let cooldown = self.inner.options.channel_refused_reconnect_cooldown;
        let now = Instant::now();
        let mut map = self
            .inner
            .channel_refused_reconnect_at
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(last) = map.get(machine)
            && now.saturating_duration_since(*last) < cooldown
        {
            return false;
        }
        map.insert(machine.to_owned(), now);
        true
    }

    async fn open_stream_with_recovery(
        &self,
        machine: &str,
        cancel: CancellationToken,
    ) -> Result<
        (
            crate::content::RawStream,
            Arc<dyn crate::content::StreamOpener>,
            LiveSession,
            InFlightGuard,
        ),
        StreamOpenError,
    > {
        let live = self
            .get_or_open(machine, cancel.clone())
            .await
            .map_err(StreamOpenError::Failed)?;
        let flight = live.acquire_flight();
        match self.open_stream_on(&live, machine, cancel.clone()).await {
            Ok((raw, opener)) => Ok((raw, opener, live, flight)),
            Err(StreamOpenError::DeadSession(_)) => {
                // The cached session died before any stream bytes were sent; reopen once.
                drop(flight);
                self.invalidate_if_same(machine, &live.session);
                let fresh = self
                    .get_or_open(machine, cancel.clone())
                    .await
                    .map_err(StreamOpenError::Failed)?;
                let flight2 = fresh.acquire_flight();
                let (raw, opener) = self.open_stream_on(&fresh, machine, cancel).await.map_err(
                    |err| match err {
                        StreamOpenError::DeadSession(body) | StreamOpenError::Failed(body) => {
                            self.invalidate_if_same(machine, &fresh.session);
                            StreamOpenError::Failed(body.with_machine(machine))
                        }
                        StreamOpenError::ChannelRefused(body) => {
                            StreamOpenError::ChannelRefused(body.with_machine(machine))
                        }
                    },
                )?;
                Ok((raw, opener, fresh, flight2))
            }
            Err(StreamOpenError::ChannelRefused(body))
                if is_channel_refused_with_free_permits(&body)
                    && self.try_claim_channel_refused_reconnect(machine) =>
            {
                // sshd kept refusing new channels while our own stream permits were free (for
                // example a misbehaving remote ignored stdin EOF and left zombie sshd sessions
                // behind): retire the poisoned session, reconnect once, and retry.
                drop(flight);
                self.invalidate_if_same(machine, &live.session);
                let fresh = self
                    .get_or_open(machine, cancel.clone())
                    .await
                    .map_err(StreamOpenError::Failed)?;
                let flight2 = fresh.acquire_flight();
                let (raw, opener) = self.open_stream_on(&fresh, machine, cancel).await.map_err(
                    |err| match err {
                        StreamOpenError::DeadSession(body) | StreamOpenError::Failed(body) => {
                            self.invalidate_if_same(machine, &fresh.session);
                            StreamOpenError::Failed(body.with_machine(machine))
                        }
                        StreamOpenError::ChannelRefused(body) => {
                            StreamOpenError::ChannelRefused(body.with_machine(machine))
                        }
                    },
                )?;
                Ok((raw, opener, fresh, flight2))
            }
            Err(StreamOpenError::ChannelRefused(body)) => {
                Err(StreamOpenError::ChannelRefused(body.with_machine(machine)))
            }
            Err(StreamOpenError::Failed(body)) => {
                Err(StreamOpenError::Failed(body.with_machine(machine)))
            }
        }
    }

    async fn open_stream_on(
        &self,
        live: &LiveSession,
        machine: &str,
        cancel: CancellationToken,
    ) -> Result<
        (
            crate::content::RawStream,
            Arc<dyn crate::content::StreamOpener>,
        ),
        StreamOpenError,
    > {
        let Some(opener) = live.session.stream_opener() else {
            return Err(StreamOpenError::Failed(
                ErrorBody::new(
                    ErrorCode::Unsupported,
                    format!("The session to {machine} does not support opening content streams."),
                )
                .with_hint("Use an SSH or local node transport.")
                .with_machine(machine),
            ));
        };
        let raw = opener.open_stream(cancel).await?;
        Ok((raw, opener))
    }

    #[cfg(feature = "ssh")]
    async fn open_tunnel_stream_on(
        &self,
        live: &LiveSession,
        machine: &str,
        cancel: CancellationToken,
    ) -> Result<
        (
            crate::content::RawStream,
            Arc<dyn crate::content::StreamOpener>,
        ),
        StreamOpenError,
    > {
        let Some(opener) = live.session.stream_opener() else {
            return Err(StreamOpenError::Failed(
                ErrorBody::new(
                    ErrorCode::Unsupported,
                    format!("The session to {machine} does not support opening tunnel streams."),
                )
                .with_hint("Use an SSH or local node transport.")
                .with_machine(machine),
            ));
        };
        let raw = opener.open_tunnel_stream(cancel).await?;
        Ok((raw, opener))
    }

    #[cfg(feature = "ssh")]
    async fn open_tunnel_stream_on_peer(
        &self,
        peer: &str,
        cancel: CancellationToken,
    ) -> Result<(crate::content::RawStream, LiveSession, InFlightGuard), ErrorBody> {
        let live = self.get_or_open(peer, cancel.clone()).await?;
        let flight = live.acquire_flight();
        match self
            .open_tunnel_stream_on(&live, peer, cancel.clone())
            .await
        {
            Ok((raw, _)) => Ok((raw, live, flight)),
            Err(StreamOpenError::DeadSession(_)) => {
                drop(flight);
                self.invalidate_if_same(peer, &live.session);
                let fresh = self.get_or_open(peer, cancel.clone()).await?;
                let flight2 = fresh.acquire_flight();
                let (raw, _) = self
                    .open_tunnel_stream_on(&fresh, peer, cancel)
                    .await
                    .map_err(|err| match err {
                        StreamOpenError::DeadSession(body) | StreamOpenError::Failed(body) => {
                            self.invalidate_if_same(peer, &fresh.session);
                            mark_not_sent(body.with_machine(peer))
                        }
                        StreamOpenError::ChannelRefused(body) => {
                            mark_not_sent(body.with_machine(peer))
                        }
                    })?;
                Ok((raw, fresh, flight2))
            }
            Err(StreamOpenError::ChannelRefused(body))
                if is_channel_refused_with_free_permits(&body)
                    && self.try_claim_channel_refused_reconnect(peer) =>
            {
                drop(flight);
                self.invalidate_if_same(peer, &live.session);
                let fresh = self.get_or_open(peer, cancel.clone()).await?;
                let flight2 = fresh.acquire_flight();
                let (raw, _) = self
                    .open_tunnel_stream_on(&fresh, peer, cancel)
                    .await
                    .map_err(|err| match err {
                        StreamOpenError::DeadSession(body) | StreamOpenError::Failed(body) => {
                            self.invalidate_if_same(peer, &fresh.session);
                            mark_not_sent(body.with_machine(peer))
                        }
                        StreamOpenError::ChannelRefused(body) => {
                            mark_not_sent(body.with_machine(peer))
                        }
                    })?;
                Ok((raw, fresh, flight2))
            }
            Err(StreamOpenError::ChannelRefused(body)) => {
                Err(mark_not_sent(body.with_machine(peer)))
            }
            Err(StreamOpenError::Failed(body)) => Err(mark_not_sent(body.with_machine(peer))),
        }
    }

    async fn open_stream_for_routed_machine(
        &self,
        machine: &str,
        route_policy: &ContentRoutePolicy,
        cancel: CancellationToken,
    ) -> Result<(crate::content::RawStream, InFlightGuard), StreamOpenError> {
        let (entry, has_device_key) = {
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (cfg.node(machine).cloned(), cfg.device_key.is_some())
        };
        let Some(entry) = entry else {
            return Err(StreamOpenError::Failed(unknown_machine_error(machine)));
        };

        if let Some(live) = self.cached_sealed_session(machine, &entry, Some(route_policy)) {
            let flight = live.acquire_flight();
            match self.open_stream_on(&live, machine, cancel.clone()).await {
                Ok((raw, _)) => return Ok((raw, flight)),
                Err(StreamOpenError::DeadSession(_)) => {
                    drop(flight);
                    self.invalidate_if_same(machine, &live.session);
                }
                Err(StreamOpenError::ChannelRefused(body))
                    if is_channel_refused_with_free_permits(&body)
                        && self.try_claim_channel_refused_reconnect(machine) =>
                {
                    drop(flight);
                    self.invalidate_if_same(machine, &live.session);
                }
                Err(other) => return Err(other),
            }
        }

        let allow_direct = !matches!(route_policy, ContentRoutePolicy::RelayOnly(_));
        let allow_relay = !matches!(route_policy, ContentRoutePolicy::DirectOnly);
        let pinned_relay: Option<&str> = match route_policy {
            ContentRoutePolicy::RelayOnly(relay) | ContentRoutePolicy::DirectOrRelay(relay) => {
                Some(relay.as_str())
            }
            ContentRoutePolicy::Any | ContentRoutePolicy::DirectOnly => None,
        };

        // Another session can complete a seal and engage the ratchet while this one reopens, so
        // the refusal and the final error read it again instead of trusting the snapshot.
        let entry_sealed = entry.sealed;
        let sealed_now = || entry_sealed || self.is_node_sealed(machine);
        let mut direct_err: Option<ErrorBody> = None;
        if allow_direct {
            match self.get_or_open(machine, cancel.clone()).await {
                Ok(live) => {
                    let flight = live.acquire_flight();
                    let (raw, _) = self.open_stream_on(&live, machine, cancel.clone()).await?;
                    self.record_route(machine, MachineRouteStatus::Direct);
                    return Ok((raw, flight));
                }
                Err(err) => {
                    if !allow_relay
                        || !is_unsent(&err)
                        || !matches!(err.code, ErrorCode::Unreachable | ErrorCode::Timeout)
                    {
                        return Err(StreamOpenError::Failed(err));
                    }
                    direct_err = Some(err);
                }
            }
        }

        let mut last_relay_err: Option<ErrorBody> = None;
        // A ratcheted target's own refusal outranks a later relay's plain `unreachable`.
        let mut own_sshd_err: Option<ErrorBody> = None;
        let mut seal_unsupported_err: Option<(String, ErrorBody)> = None;
        if allow_relay && cfg!(feature = "ssh") && entry.target.is_some() && has_device_key {
            let relays: Vec<String> = match pinned_relay {
                Some(relay) => {
                    let configured = self
                        .inner
                        .config
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .node(relay)
                        .is_some();
                    if configured && relay != machine {
                        vec![relay.to_owned()]
                    } else {
                        Vec::new()
                    }
                }
                None => self.relay_candidates(machine, entry.learned_from.as_deref()),
            };
            for relay in relays {
                match self
                    .get_or_open_sealed(&relay, machine, &entry, cancel.clone())
                    .await
                {
                    Ok(live) => {
                        let flight = live.acquire_flight();
                        match self.open_stream_on(&live, machine, cancel.clone()).await {
                            Ok((raw, _)) => {
                                self.record_route(machine, live.route_status());
                                return Ok((raw, flight));
                            }
                            Err(StreamOpenError::DeadSession(body)) => {
                                drop(flight);
                                self.invalidate_if_same(machine, &live.session);
                                last_relay_err = Some(body);
                            }
                            Err(other) => return Err(other),
                        }
                    }
                    Err(
                        SealOpenError::UnsupportedRelay(err)
                        | SealOpenError::UnsupportedTarget(err),
                    ) => {
                        seal_unsupported_err.get_or_insert((relay.clone(), err));
                    }
                    Err(SealOpenError::TargetIdentityFailed(err) | SealOpenError::Fatal(err)) => {
                        return Err(StreamOpenError::Failed(err));
                    }
                    Err(SealOpenError::Denied(err)) => {
                        // The relay's word: it ends only the attempt through this relay.
                        let err = relay_refusal_for(machine, &relay, err);
                        if sealed_now() {
                            seal_unsupported_err.get_or_insert((relay.clone(), err));
                        } else {
                            last_relay_err = Some(err);
                        }
                    }
                    Err(SealOpenError::OwnSshdUnreachable(err)) => {
                        own_sshd_err.get_or_insert(err);
                    }
                    Err(
                        SealOpenError::Unreachable(err)
                        | SealOpenError::UnknownMachine(err)
                        | SealOpenError::RelayAuthFailed(err)
                        | SealOpenError::TargetAuthUnsynced(err),
                    ) => {
                        last_relay_err = Some(err);
                    }
                    Err(SealOpenError::NotApplicable) => {}
                }
            }
        }

        if sealed_now() {
            if let Some((relay, unsupported_err)) = seal_unsupported_err {
                return Err(StreamOpenError::Failed(seal_required_error(
                    machine,
                    &relay,
                    unsupported_err,
                    direct_err.as_ref(),
                )));
            }
            if let Some(err) = own_sshd_err.take() {
                return Err(StreamOpenError::Failed(err));
            }
        }
        Err(StreamOpenError::Failed(
            direct_err
                .or(last_relay_err)
                .or(own_sshd_err)
                .unwrap_or_else(|| {
                    ErrorBody::new(
                        ErrorCode::Unreachable,
                        format!("Could not reopen content stream to {machine}."),
                    )
                    .with_machine(machine)
                }),
        ))
    }

    /// Whether `machine`'s ratchet engaged after a router read its entry unsealed
    /// (`entry_sealed` false): a plan that let unsealed relays in no longer holds, so the router
    /// ends the pass with a [`RelayGate`] refusal and its caller plans once more.
    fn ratchet_engaged_since(&self, machine: &str, entry_sealed: bool) -> bool {
        !entry_sealed && self.is_node_sealed(machine)
    }

    fn is_node_sealed(&self, machine: &str) -> bool {
        self.inner
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .node(machine)
            .is_some_and(|n| n.sealed)
    }

    /// Checks the shape of what `node` answered for a call sent with `on` reaching `reach`.
    ///
    /// - No `on`, or one machine: the answer stands as it is.
    /// - A list of several: the answer must be a fan-out, and is cut down to exactly the machines
    ///   sent (see [`Link::keep_sent_machines`]); any other shape gets an error entry for every
    ///   machine.
    /// - `all`: only the node knows which machines that covers, so the answer must be a fan-out.
    ///
    /// Whether the call could be sent at all was settled before its first byte by the
    /// [`RelayGate`]; an answer to a call that was sent is the answer of the route it went
    /// through, whatever happened to a ratchet since.
    fn check_fan_out_shape(
        &self,
        node: &str,
        reach: Option<&Reach>,
        result: Result<Value, ErrorBody>,
    ) -> Result<Value, ErrorBody> {
        let Ok(value) = result else {
            return result;
        };
        match reach {
            None | Some(Reach::One(_)) => Ok(value),
            Some(Reach::Listed(sent)) => {
                let results = match serde_json::from_value::<FanOut>(value) {
                    Ok(fan_out) => self.keep_sent_machines(node, sent, fan_out),
                    Err(_) => sent
                        .iter()
                        .map(|machine| {
                            let err = not_a_fan_out_error(node).with_machine(machine);
                            (machine.clone(), MachineOutcome::Error(err))
                        })
                        .collect(),
                };
                fan_out_value(results)
            }
            Some(Reach::All) => match serde_json::from_value::<FanOut>(value) {
                Ok(fan_out) => fan_out_value(
                    fan_out
                        .results
                        .into_iter()
                        .map(|(machine, outcome)| (machine, peer_outcome(outcome)))
                        .collect(),
                ),
                Err(_) => Err(not_a_fan_out_error(node).with_machine(node)),
            },
        }
    }

    /// Cuts `node`'s fan-out answer down to exactly the machines in `sent`.
    ///
    /// A relay answers for the machines it was asked about and for nothing else: a result for any
    /// other machine is dropped. A machine in `sent` that the answer leaves out gets an error
    /// entry, so the caller sees every machine it asked about exactly once.
    fn keep_sent_machines(
        &self,
        node: &str,
        sent: &[String],
        fan_out: FanOut,
    ) -> BTreeMap<String, MachineOutcome> {
        let mut answers = fan_out.results;
        sent.iter()
            .map(|machine| {
                let outcome = match answers.remove(machine) {
                    Some(outcome) => peer_outcome(outcome),
                    None => MachineOutcome::Error(
                        ErrorBody::new(
                            ErrorCode::Internal,
                            format!("{node} answered the fan-out without a result for {machine}."),
                        )
                        .with_hint(format!("Call {machine} on its own to see how it is doing."))
                        .with_machine(machine)
                        .with_details(json!({ "reason": "missing_from_fan_out", "via": node })),
                    ),
                };
                (machine.clone(), outcome)
            })
            .collect()
    }
}

/// One machine's entry in a peer's fan-out answer, as this device passes it on: an error loses what
/// only this device may say (see [`crate::strip_remote_sent`]), whichever way the fan-out was
/// asked for, so no entry can claim it was never sent or was refused here.
fn peer_outcome(outcome: MachineOutcome) -> MachineOutcome {
    match outcome {
        MachineOutcome::Error(err) => MachineOutcome::Error(crate::strip_remote_sent(err)),
        ok => ok,
    }
}

enum StreamOpenOrHandshakeError {
    DeadSession,
    Error(ErrorBody),
}

enum StreamReopenMode {
    DirectPeer(String),
    RoutedMachine {
        machine: String,
        route_policy: ContentRoutePolicy,
    },
    /// Stream initially opened over a legacy unsealed relay before `machine` had ratcheted.
    /// Once `machine` becomes `sealed == true`, reopens transparently switch to `RoutedMachine`
    /// (direct or sealed tunnel) instead of sending unsealed windows through `relay`.
    RelayedOrSealed {
        relay: String,
        machine: String,
        route_policy: ContentRoutePolicy,
    },
}

fn is_channel_refused_with_free_permits(body: &ErrorBody) -> bool {
    body.details
        .as_ref()
        .and_then(|d| d.get("permits_free"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Session-backed [`crate::content::StreamOpener`] used by [`ContentStream`] when reopening a
/// parked or idle-closed channel, transparently acquiring the current (or freshly reconnected)
/// session for `peer` (either the direct/sealed target machine or the legacy relay carrying it).
struct LinkStreamOpener {
    link: Link,
    mode: StreamReopenMode,
    window_policy: Option<crate::content::WindowPolicy>,
    /// Set once a [`StreamReopenMode::RelayedOrSealed`] stream has moved to its machine's own
    /// route. From then on its windows ask the machine directly, so every later reopen must go
    /// to that machine too, even if it has meanwhile been forgotten and is no longer ratcheted:
    /// reopening on the relay would send a direct read there and return the relay's own file.
    moved_to_machine: AtomicBool,
}

impl crate::content::StreamOpener for LinkStreamOpener {
    fn window_policy(&self) -> Option<crate::content::WindowPolicy> {
        self.window_policy
    }

    /// `true` once a stream opened through an unsealed relay must leave it: the machine's ratchet
    /// has engaged, or the stream has already moved to the machine's own route. Its next window
    /// is then asked over that route.
    fn should_upgrade_from_relay(&self) -> bool {
        match &self.mode {
            StreamReopenMode::RelayedOrSealed { relay, machine, .. } => {
                self.moved_to_machine.load(Ordering::Acquire)
                    || (machine != relay && self.link.is_node_sealed(machine))
            }
            StreamReopenMode::DirectPeer(_) | StreamReopenMode::RoutedMachine { .. } => false,
        }
    }

    fn open_stream(
        &self,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<crate::content::RawStream, StreamOpenError>> + Send + '_>>
    {
        Box::pin(async move {
            let (raw, _) = self.open_stream_for_reopen(cancel).await?;
            Ok(raw)
        })
    }

    fn open_stream_for_reopen(
        &self,
        cancel: CancellationToken,
    ) -> crate::content::ReopenedStreamFuture<'_> {
        Box::pin(async move {
            let (mut raw, flight, upgraded_to_direct) = match &self.mode {
                StreamReopenMode::DirectPeer(peer) => {
                    let (raw, _, _, flight) =
                        self.link.open_stream_with_recovery(peer, cancel).await?;
                    (raw, flight, false)
                }
                StreamReopenMode::RoutedMachine {
                    machine,
                    route_policy,
                } => {
                    let (raw, flight) = self
                        .link
                        .open_stream_for_routed_machine(machine, route_policy, cancel)
                        .await?;
                    (raw, flight, false)
                }
                StreamReopenMode::RelayedOrSealed {
                    relay,
                    machine,
                    route_policy,
                } => {
                    if self.should_upgrade_from_relay() {
                        self.moved_to_machine.store(true, Ordering::Release);
                        let (raw, flight) = self
                            .link
                            .open_stream_for_routed_machine(machine, route_policy, cancel)
                            .await?;
                        (raw, flight, true)
                    } else {
                        let (raw, _, _, flight) =
                            self.link.open_stream_with_recovery(relay, cancel).await?;
                        (raw, flight, false)
                    }
                }
            };
            let prev_guard = raw.guard.take();
            raw.guard = Some(Box::new((prev_guard, flight)));
            Ok((raw, upgraded_to_direct))
        })
    }
}

impl Link {
    /// Calls `tool` on `node` with JSON `arguments` and optional `on` (passed through untouched to
    /// the node for forwarding or fan-out), streaming live events as JSON objects to `events`.
    pub async fn call(
        &self,
        node: &str,
        tool: &str,
        arguments: Value,
        on: Option<Value>,
        events: impl FnMut(Value),
    ) -> Result<Value, ErrorBody> {
        self.call_inner(None, node, tool, arguments, on, events)
            .await
    }

    /// Like [`Link::call`], but registers the call under `call_id` so [`Link::cancel`] can cancel
    /// it while it is running.
    pub async fn call_with_id(
        &self,
        call_id: impl Into<String>,
        node: &str,
        tool: &str,
        arguments: Value,
        on: Option<Value>,
        events: impl FnMut(Value),
    ) -> Result<Value, ErrorBody> {
        self.call_inner(Some(call_id.into()), node, tool, arguments, on, events)
            .await
    }

    /// Cancels an active call registered via [`Link::call_with_id`] or
    /// [`Link::call_machine_with_id`], returning `true` if the call was found and signalled.
    pub fn cancel(&self, call_id: &str) -> bool {
        let token = self
            .inner
            .active_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(call_id)
            .cloned();
        if let Some(token) = token {
            token.cancel();
            true
        } else {
            false
        }
    }

    async fn call_inner(
        &self,
        call_id: Option<String>,
        node: &str,
        tool: &str,
        arguments: Value,
        on: Option<Value>,
        mut events: impl FnMut(Value),
    ) -> Result<Value, ErrorBody> {
        self.ensure_reaper();
        let args = validate_call_args(arguments, node)?;
        let target = parse_optional_target(on)?;
        let (cancel, _active_guard) = self.register_call_id(call_id)?;
        self.call_with_cancel(node, tool, args, target, cancel, &mut events)
            .await
    }

    /// Calls `tool` on `node` with `on: target` over `node`'s own direct session and checks the
    /// shape of the answer (see [`Link::check_fan_out_shape`]).
    ///
    /// A call with `on` naming a ratcheted machine other than `node` is refused before its first
    /// byte (see [`Link::send_call`]) and comes back unsent, so the caller can take that
    /// machine's own route instead.
    async fn call_with_cancel(
        &self,
        node: &str,
        tool: &str,
        args: Value,
        target: Option<Target>,
        cancel: CancellationToken,
        events: &mut impl FnMut(Value),
    ) -> Result<Value, ErrorBody> {
        let reach = target.as_ref().map(Reach::of);
        let result = self
            .send_call(node, tool, args, target, cancel, events)
            .await;
        self.check_fan_out_shape(node, reach.as_ref(), result)
    }

    /// Sends one call to `node` over its direct session, retrying once on a fresh session when the
    /// first attempt was provably never written.
    ///
    /// This is the only place a call with `on` is built. Such a call goes to `node` on behalf of
    /// the machines `on` reaches, so both attempts carry the [`RelayGate`] for them: once any of
    /// them other than `node` has engaged its ratchet, the request is refused before its first
    /// byte and the refusal comes back unsent, never retried here.
    async fn send_call(
        &self,
        node: &str,
        tool: &str,
        args: Value,
        target: Option<Target>,
        cancel: CancellationToken,
        events: &mut impl FnMut(Value),
    ) -> Result<Value, ErrorBody> {
        let gate = target
            .as_ref()
            .map(|target| self.relay_gate(node, &Reach::of(target)));
        let live = self.get_or_open(node, cancel.clone()).await?;
        let _flight = live.acquire_flight();

        let params = CallParams {
            tool: tool.to_owned(),
            args,
            as_principal: live.config_snapshot.principal.clone(),
            on: target,
            hops: 0,
        };

        match self
            .run_call_with_events(
                &live.session,
                params.clone(),
                cancel.clone(),
                events,
                gate.as_ref(),
            )
            .await
        {
            Ok(value) => Ok(value),
            Err(CallError::NotWritten(_)) => {
                self.invalidate_if_same(node, &live.session);
                let fresh = self.get_or_open(node, cancel.clone()).await?;
                let _flight2 = fresh.acquire_flight();
                let mut retry_params = params;
                retry_params.as_principal = fresh.config_snapshot.principal.clone();
                self.run_call_with_events(
                    &fresh.session,
                    retry_params,
                    cancel,
                    events,
                    gate.as_ref(),
                )
                .await
                .map_err(|err| self.handle_call_error(node, &fresh.session, err))
            }
            Err(err) => Err(self.handle_call_error(node, &live.session, err)),
        }
    }

    async fn run_call_with_events(
        &self,
        session: &Session,
        params: CallParams,
        cancel: CancellationToken,
        events: &mut impl FnMut(Value),
        gate: Option<&RelayGate>,
    ) -> Result<Value, CallError> {
        // An unbounded channel is used deliberately here: `EventSink`'s callback runs synchronously
        // on the session's shared reader task (blocking there would stall every multiplexed call on
        // the session), while this loop drains incoming events on every select turn and never drops
        // output silently.
        let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
        let sink = EventSink::with_events(move |event| {
            let _ = tx.send(event);
        });
        let call_fut = session.call(params, cancel, sink, gate);
        tokio::pin!(call_fut);
        let outcome = loop {
            tokio::select! {
                biased;
                res = &mut call_fut => break res,
                Some(ev) = rx.recv() => {
                    events(event_to_value(&ev));
                }
            }
        };
        while let Ok(ev) = rx.try_recv() {
            events(event_to_value(&ev));
        }
        outcome
    }

    /// Opens `node`'s direct session before anything asks for it, so the first request finds it open
    /// or on its way. A failure is left for that request to meet, and a resume
    /// ([`Link::note_resumed`]) ends the attempt.
    pub async fn warm(&self, node: &str) {
        self.ensure_reaper();
        let cancel = CancellationToken::new();
        *self
            .inner
            .warming
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = cancel.clone();
        let _ = self.get_or_open(node, cancel).await;
    }

    /// Closes any open session that has had no active calls for at least `idle_timeout`.
    pub async fn close_idle(&self) {
        close_idle_inner(&self.inner).await;
    }

    /// Opens content through [`Self::open_content_inner`], and once more on fresh sessions when
    /// the first attempt failed after a `get` gave up on a deadline this process slept through (an
    /// app frozen in the background while the `get` waited for its reply). A `get` changes nothing
    /// on the node, so asking again is safe although the first request was written; any other
    /// failure is returned as it is.
    ///
    /// Only this process can tell it slept: the signal comes from [`crate::suspend::watch`], never
    /// from an error a peer could have shaped, and the second attempt is not watched, so a read is
    /// retried at most once.
    #[allow(clippy::too_many_arguments)]
    async fn open_content_across_sleep(
        &self,
        machine: &str,
        path: &str,
        offset: u64,
        length: Option<u64>,
        route_policy: ContentRoutePolicy,
        cancel: CancellationToken,
        park_pool: Option<Arc<ParkedStreamPool>>,
    ) -> Result<ContentStream, ErrorBody> {
        let (first, slept) = crate::suspend::watch(self.open_content_inner(
            machine,
            path,
            offset,
            length,
            route_policy.clone(),
            cancel.clone(),
            park_pool.clone(),
        ))
        .await;
        match first {
            Err(_) if slept && !cancel.is_cancelled() => {
                // Whatever was pooled before the sleep is suspect, not only the session that
                // carried this request.
                self.note_resumed();
                self.open_content_inner(
                    machine,
                    path,
                    offset,
                    length,
                    route_policy,
                    cancel,
                    park_pool,
                )
                .await
            }
            other => other,
        }
    }

    /// Stops handing out the sessions opened before this device was suspended, for example when an
    /// app returns from the background. The operating system or the network may have dropped
    /// their connections while nothing ran, and a request on such a connection would wait out its
    /// whole timeout instead of failing fast, so the next request to each machine opens a fresh
    /// session. Calls and streams still running on an old session finish on it, and the idle
    /// reaper closes it once they are done.
    ///
    /// A session still being opened when this is called is handed to the request that asked for
    /// it and then set aside too, since its connection may date from before the suspend.
    ///
    /// Does no I/O and starts no task, so it may be called from any thread, including a platform
    /// lifecycle callback outside the async runtime, and arms no timer while the device is idle.
    pub fn note_resumed(&self) {
        // Counted before the pooled sessions are taken: see `install_or_retire`.
        self.inner.resume_epoch.fetch_add(1, Ordering::SeqCst);
        self.inner
            .warming
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancel();
        let slots: Vec<Arc<NodeSlot>> = self
            .inner
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for slot in slots {
            let old = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(old) = old {
                self.inner
                    .retired
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(old);
            }
        }
    }

    /// Closes every open session cleanly.
    pub async fn close(&self) {
        let slots: Vec<Arc<NodeSlot>> = {
            let mut map = self
                .inner
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.drain().map(|(_, slot)| slot).collect()
        };
        let retired: Vec<LiveSession> = {
            let mut list = self
                .inner
                .retired
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *list)
        };
        // Close sealed sessions before direct/relay sessions so inner SSH sessions can send a
        // clean disconnect over their live tunnel before the underlying relay session tears down.
        let mut sealed_closing = JoinSet::new();
        let mut direct_sessions = Vec::new();
        for slot in slots {
            let live = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(live) = live {
                if live.via.is_some() {
                    sealed_closing.spawn(async move {
                        live.session.close().await;
                    });
                } else {
                    direct_sessions.push(live.session);
                }
            }
        }
        for live in retired {
            if live.via.is_some() {
                sealed_closing.spawn(async move {
                    live.session.close().await;
                });
            } else {
                direct_sessions.push(live.session);
            }
        }
        while sealed_closing.join_next().await.is_some() {}

        let mut direct_closing = JoinSet::new();
        for session in direct_sessions {
            direct_closing.spawn(async move {
                session.close().await;
            });
        }
        while direct_closing.join_next().await.is_some() {}
    }

    fn retire_node(&self, node: &str) {
        let slots: Vec<(String, Arc<NodeSlot>)> = self
            .inner
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let mut to_retire = Vec::new();
        for (slot_name, slot) in slots {
            let mut guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let should_retire = slot_name == node
                || guard
                    .as_ref()
                    .is_some_and(|live| live.via.as_deref() == Some(node));
            if should_retire && let Some(old) = guard.take() {
                to_retire.push(old);
            }
        }
        if !to_retire.is_empty() {
            self.inner
                .retired
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend(to_retire);
        }
    }

    async fn evict(&self, node: &str) {
        let (own_slot, other_slots) = {
            let mut map = self
                .inner
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let own = map.remove(node);
            let others: Vec<Arc<NodeSlot>> = map.values().cloned().collect();
            (own, others)
        };
        let mut sealed_to_close = Vec::new();
        let mut direct_to_close = Vec::new();
        if let Some(slot) = own_slot {
            let live = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(live) = live {
                if live.via.is_some() {
                    sealed_to_close.push(live.session);
                } else {
                    direct_to_close.push(live.session);
                }
            }
        }
        for slot in other_slots {
            let mut guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard
                .as_ref()
                .is_some_and(|live| live.via.as_deref() == Some(node))
                && let Some(live) = guard.take()
            {
                sealed_to_close.push(live.session);
            }
        }
        {
            let mut retired = self
                .inner
                .retired
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut keep = Vec::new();
            for live in retired.drain(..) {
                if live.config_snapshot.node == node || live.via.as_deref() == Some(node) {
                    if live.via.is_some() {
                        sealed_to_close.push(live.session);
                    } else {
                        direct_to_close.push(live.session);
                    }
                } else {
                    keep.push(live);
                }
            }
            *retired = keep;
        }
        let mut closing_sealed = JoinSet::new();
        for session in sealed_to_close {
            closing_sealed.spawn(async move {
                session.close().await;
            });
        }
        while closing_sealed.join_next().await.is_some() {}
        let mut closing_direct = JoinSet::new();
        for session in direct_to_close {
            closing_direct.spawn(async move {
                session.close().await;
            });
        }
        while closing_direct.join_next().await.is_some() {}
    }

    fn invalidate_if_same(&self, node: &str, dead: &Arc<Session>) {
        let slot = self
            .inner
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(node)
            .cloned();
        if let Some(slot) = slot {
            let mut guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard
                .as_ref()
                .is_some_and(|live| Arc::ptr_eq(&live.session, dead))
            {
                guard.take();
            }
        }
    }

    fn handle_call_error(&self, node: &str, session: &Arc<Session>, err: CallError) -> ErrorBody {
        match err {
            CallError::NotWritten(body) => {
                self.invalidate_if_same(node, session);
                mark_not_sent(body)
            }
            CallError::LostInFlight(body) => {
                self.invalidate_if_same(node, session);
                crate::strip_remote_sent(body)
            }
            CallError::Remote(body) => crate::strip_remote_sent(body),
            // Made on this device: nothing was written and the session is healthy.
            CallError::Refused(body) => body,
        }
    }

    fn cached_sealed_session(
        &self,
        node: &str,
        entry: &NodeLink,
        policy: Option<&ContentRoutePolicy>,
    ) -> Option<LiveSession> {
        let slot = self
            .inner
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(node)
            .cloned()?;
        let guard = slot
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let live = guard.as_ref()?;
        if live.via.is_none()
            || !live.session.is_alive()
            || !live.config_snapshot.same_transport(entry)
        {
            return None;
        }
        if let Some(p) = policy
            && !live.matches_content_policy(p)
        {
            return None;
        }
        live.touch();
        Some(live.clone())
    }

    async fn tools_on_live(
        &self,
        live: &LiveSession,
        machine: &str,
        cancel: CancellationToken,
    ) -> Result<Value, CallError> {
        let _flight = live.acquire_flight();
        let result = live.session.tools(None, cancel, None).await?;
        serde_json::to_value(&result).map_err(|err| {
            CallError::Remote(
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Could not serialize tools result: {err}."),
                )
                .with_machine(machine),
            )
        })
    }

    async fn call_on_live(
        &self,
        live: &LiveSession,
        tool: &str,
        args: Value,
        cancel: CancellationToken,
        events: &mut impl FnMut(Value),
    ) -> Result<Value, CallError> {
        let _flight = live.acquire_flight();
        let params = CallParams {
            tool: tool.to_owned(),
            args,
            as_principal: if live.via.is_some() {
                None
            } else {
                live.config_snapshot.principal.clone()
            },
            on: None,
            hops: 0,
        };
        self.run_call_with_events(&live.session, params, cancel, events, None)
            .await
    }

    async fn get_or_open(
        &self,
        node: &str,
        cancel: CancellationToken,
    ) -> Result<LiveSession, ErrorBody> {
        let (entry, device_key) = {
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = cfg.node(node).cloned().ok_or_else(|| {
                ErrorBody::new(
                    ErrorCode::NotFound,
                    format!("No node named {node:?} is configured."),
                )
                .with_hint("Pair the node first or check the configured node names.")
            })?;
            (entry, cfg.device_key.clone())
        };

        let slot = self.slot(node);
        {
            let guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(live) = guard.as_ref()
                && live.via.is_none()
                && live.session.is_alive()
                && live.config_snapshot.same_transport(&entry)
            {
                live.touch();
                return Ok(live.clone());
            }
        }

        let asked_at = tokio::time::Instant::now();
        let _open_guard = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(ErrorBody::new(
                    ErrorCode::Cancelled,
                    format!("Connecting to {node} was cancelled."),
                )
                .with_machine(node));
            }
            guard = slot.open_lock.lock() => guard,
        };

        let stale = {
            let mut guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(live) = guard.as_ref()
                && live.via.is_none()
                && live.session.is_alive()
                && live.config_snapshot.same_transport(&entry)
            {
                live.touch();
                return Ok(live.clone());
            }
            // Only discard an existing slot before dialing if it is dead or mismatched; preserve a
            // live sealed session if a direct dial attempt fails.
            if guard.as_ref().is_some_and(|live| {
                !live.session.is_alive() || !live.config_snapshot.same_transport(&entry)
            }) {
                guard.take()
            } else {
                None
            }
        };
        if let Some(old) = stale {
            // Do not close the displaced session while callers may still hold an `Arc<Session>`
            // for in-flight calls; park it so the reaper closes it once idle, or `Drop` cleans up.
            self.inner
                .retired
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(old);
        }

        // Read only now that this request is sure to open a session: a resume counted before
        // here predates the open and does not concern it, and one counted after is caught by
        // `install_or_retire`.
        let open_epoch = self.inner.resume_epoch.load(Ordering::SeqCst);
        if let Some(err) = slot.failed_since(asked_at, &entry, open_epoch) {
            return Err(err);
        }
        let open_started = tokio::time::Instant::now();
        let session = match (self.inner.opener)(entry.clone(), device_key, cancel).await {
            Ok(session) => session,
            Err(err) => {
                let error = mark_not_sent(classify_open_error(node, err));
                if open_started.elapsed() >= SLOW_OPEN
                    && matches!(error.code, ErrorCode::Timeout | ErrorCode::Unreachable)
                {
                    *slot
                        .last_failure
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(FailedOpen {
                        at: tokio::time::Instant::now(),
                        entry,
                        resume_epoch: open_epoch,
                        error: error.clone(),
                    });
                }
                return Err(error);
            }
        };
        if entry.target.is_some() {
            let actual = session.info().hello.node.clone();
            if actual != entry.node {
                session.close().await;
                return Err(mark_not_sent(
                    ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "Connected to {actual:?} when expecting {:?}.",
                            entry.node
                        ),
                    )
                    .with_hint(
                        "Check that the endpoint points to the intended machine and has not been redirected.",
                    )
                    .with_machine(&entry.node)
                    .with_details(json!({
                        "reason": crate::REASON_NODE_MISMATCH,
                        "expected": entry.node,
                        "actual": actual,
                    })),
                ));
            }
        }
        let live = LiveSession {
            session: Arc::new(session),
            config_snapshot: entry,
            via: None,
            last_used: Arc::new(Mutex::new(Instant::now())),
            in_flight: Arc::new(AtomicUsize::new(0)),
            stream_capabilities: Arc::new(Mutex::new(None)),
        };
        self.install_or_retire(&slot, &live, open_epoch);
        Ok(live)
    }

    #[cfg(not(feature = "ssh"))]
    async fn get_or_open_sealed(
        &self,
        _relay: &str,
        _machine: &str,
        _entry: &NodeLink,
        _cancel: CancellationToken,
    ) -> Result<LiveSession, SealOpenError> {
        Err(SealOpenError::NotApplicable)
    }

    #[cfg(feature = "ssh")]
    async fn get_or_open_sealed(
        &self,
        relay: &str,
        machine: &str,
        entry: &NodeLink,
        cancel: CancellationToken,
    ) -> Result<LiveSession, SealOpenError> {
        let Some(target) = entry.target.as_ref() else {
            return Err(SealOpenError::NotApplicable);
        };
        let key_pem = {
            let cfg = self
                .inner
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cfg.device_key.clone()
        };
        let Some(key_pem) = key_pem else {
            return Err(SealOpenError::NotApplicable);
        };

        let slot = self.slot(machine);
        let _open_guard = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(SealOpenError::Fatal(
                    ErrorBody::new(
                        ErrorCode::Cancelled,
                        format!("Connecting to {machine} via {relay} was cancelled."),
                    )
                    .with_machine(machine),
                ));
            }
            guard = slot.open_lock.lock() => guard,
        };

        // Another concurrent caller may have already established a live sealed session via this
        // relay while we waited for `slot.open_lock`; reuse it so only one tunnel is opened.
        {
            let guard = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(live) = guard.as_ref()
                && live.session.is_alive()
                && live.config_snapshot.same_transport(entry)
                && live.via.as_deref() == Some(relay)
            {
                live.touch();
                return Ok(live.clone());
            }
        }

        // Read only now that this request is sure to open a sealed session, as in `get_or_open`: a
        // resume counted after here may predate the session's connection, which
        // `install_or_retire` then sets aside.
        let open_epoch = self.inner.resume_epoch.load(Ordering::SeqCst);
        let (tunnel_io, tunnel_guard) = self.open_tunnel_io(relay, machine, cancel.clone()).await?;
        let device_key = crate::key::DeviceKey::from_openssh(&key_pem)
            .map_err(|err| SealOpenError::Fatal(mark_not_sent(err.with_machine(machine))))?;

        let retry_link = self.clone();
        let retry_relay = relay.to_owned();
        let retry_machine = machine.to_owned();
        let retry_open = move |retry_cancel: CancellationToken| async move {
            retry_link
                .open_tunnel_io(&retry_relay, &retry_machine, retry_cancel)
                .await
                .map_err(SealOpenError::into_error)
        };

        let session = match crate::ssh::open_over_stream(
            machine,
            target,
            &device_key,
            crate::command::Subcommand::Rpc,
            self.inner.options.ssh_timeouts,
            tunnel_io,
            tunnel_guard,
            retry_open,
            cancel.clone(),
        )
        .await
        {
            Ok(session) => session,
            Err(err) => {
                let err = mark_not_sent(classify_open_error(machine, err));
                if is_host_key_mismatch(&err) {
                    return Err(target_identity_failed(err, relay));
                }
                if is_device_removed_or_unknown(&err) {
                    if entry.origin == NodeOrigin::Learned && !entry.sealed {
                        return Err(SealOpenError::TargetAuthUnsynced(err));
                    }
                    return Err(target_identity_failed(err, relay));
                }
                if err.code == ErrorCode::Cancelled && cancel.is_cancelled() {
                    return Err(SealOpenError::Fatal(err));
                }
                // Anything else failed before the session's first request, inside a tunnel the
                // relay carries, so it ends only the attempt through this relay.
                return Err(SealOpenError::Unreachable(crate::unsent_via(err, relay)));
            }
        };

        let actual = session.info().hello.node.clone();
        if actual != entry.node {
            session.close().await;
            return Err(target_identity_failed(
                ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "Connected to {actual:?} when expecting {:?}.",
                        entry.node
                    ),
                )
                .with_hint(
                    "Check that the endpoint points to the intended machine and has not been redirected.",
                )
                .with_machine(&entry.node)
                .with_details(json!({
                    "reason": crate::REASON_NODE_MISMATCH,
                    "expected": entry.node,
                    "actual": actual,
                })),
                relay,
            ));
        }

        self.mark_node_sealed(machine);
        let mut sealed_snapshot = entry.clone();
        sealed_snapshot.sealed = true;
        let live = LiveSession {
            session: Arc::new(session),
            config_snapshot: sealed_snapshot,
            via: Some(relay.to_owned()),
            last_used: Arc::new(Mutex::new(Instant::now())),
            in_flight: Arc::new(AtomicUsize::new(0)),
            stream_capabilities: Arc::new(Mutex::new(None)),
        };
        self.install_or_retire(&slot, &live, open_epoch);
        Ok(live)
    }

    #[cfg(feature = "ssh")]
    async fn open_tunnel_io(
        &self,
        relay: &str,
        machine: &str,
        cancel: CancellationToken,
    ) -> Result<(TunnelIo, Box<dyn Send + Sync>), SealOpenError> {
        use tokio::io::AsyncWriteExt;

        const TUNNEL_HANDSHAKE_BUF_BYTES: usize = 64 * 1024;
        const MAX_TUNNEL_READY_LINE: usize = 1024 * 1024;
        const MAX_TUNNEL_BUSY_LINES: usize = 32;

        if self.stream_supports(relay, CAP_STREAM_RELAY_TUNNEL) == Some(false) {
            return Err(SealOpenError::UnsupportedRelay(relay_tunnel_too_old_error(
                relay, machine,
            )));
        }

        let (mut raw, relay_live, relay_flight) =
            match self.open_tunnel_stream_on_peer(relay, cancel.clone()).await {
                Ok(opened) => opened,
                Err(err) => {
                    return Err(relay_failure_before_tunnel_request(
                        relay,
                        machine,
                        err,
                        cancel.is_cancelled(),
                    ));
                }
            };
        let prev_guard = raw.guard.take();
        raw.guard = Some(Box::new((prev_guard, relay_flight)));

        let timeout = self.inner.options.ssh_timeouts.handshake;
        let mut greeted = match greet_raw_stream(
            raw,
            relay,
            TUNNEL_HANDSHAKE_BUF_BYTES,
            timeout,
            &cancel,
        )
        .await
        {
            Ok(greeted) => greeted,
            Err(err) => {
                return Err(relay_failure_before_tunnel_request(
                    relay,
                    machine,
                    err,
                    cancel.is_cancelled(),
                ));
            }
        };
        relay_live.record_stream_capabilities(greeted.capabilities.clone());
        if !greeted
            .capabilities
            .iter()
            .any(|c| c == CAP_STREAM_RELAY_TUNNEL)
        {
            greeted.cancel.cancel();
            return Err(SealOpenError::UnsupportedRelay(relay_tunnel_too_old_error(
                relay, machine,
            )));
        }

        let mut envelope = json!({
            "protocol": 1u32,
            "op": "relay",
            "on": machine,
            "request": {
                "protocol": 1u32,
                "op": "tunnel",
            },
        });
        if let Some(principal) = relay_live.config_snapshot.principal.as_deref() {
            envelope["as"] = json!(principal);
        }
        let mut header_bytes = envelope.to_string().into_bytes();
        header_bytes.push(b'\n');

        let ready_fut = async {
            greeted
                .writer
                .write_all(&header_bytes)
                .await
                .map_err(|err| {
                    SealOpenError::Unreachable(crate::unsent_via(
                        ErrorBody::new(
                            ErrorCode::Unreachable,
                            format!("Could not send tunnel request to {relay}: {err}."),
                        )
                        .with_machine(relay),
                        relay,
                    ))
                })?;
            greeted.writer.flush().await.map_err(|err| {
                SealOpenError::Unreachable(crate::unsent_via(
                    ErrorBody::new(
                        ErrorCode::Unreachable,
                        format!("Could not flush tunnel request to {relay}: {err}."),
                    )
                    .with_machine(relay),
                    relay,
                ))
            })?;

            let mut line = Vec::new();
            let mut busy_count = 0usize;
            loop {
                line.clear();
                let n = read_bounded_line(&mut greeted.reader, &mut line, MAX_TUNNEL_READY_LINE)
                    .await
                    .map_err(|err| {
                        SealOpenError::Unreachable(crate::unsent_via(
                            ErrorBody::new(
                                ErrorCode::Unreachable,
                                format!("Reading tunnel reply from {relay} failed: {err}."),
                            )
                            .with_machine(relay),
                            relay,
                        ))
                    })?;
                if n == 0 {
                    let mut err = ErrorBody::new(
                        ErrorCode::Unreachable,
                        format!("The tunnel stream to {machine} via {relay} closed before ready."),
                    )
                    .with_machine(machine);
                    if let Some(tail) = &greeted.stderr {
                        let text = tail.text();
                        if !text.is_empty() {
                            err = err.with_hint(format!("Remote stderr: {text}"));
                        }
                    }
                    return Err(SealOpenError::Unreachable(crate::unsent_via(err, relay)));
                }
                let Value::Object(fields) =
                    serde_json::from_slice::<Value>(&line).map_err(|_| {
                        SealOpenError::Unreachable(crate::unsent_via(
                            ErrorBody::new(
                                ErrorCode::Failed,
                                format!("{relay} answered tunnel request with non-JSON output."),
                            )
                            .with_machine(relay),
                            relay,
                        ))
                    })?
                else {
                    return Err(SealOpenError::Unreachable(crate::unsent_via(
                        ErrorBody::new(
                            ErrorCode::Failed,
                            format!("{relay} answered tunnel request with a non-object JSON line."),
                        )
                        .with_machine(relay),
                        relay,
                    )));
                };
                if fields.len() == 1 && fields.get("busy") == Some(&Value::Bool(true)) {
                    busy_count += 1;
                    if busy_count > MAX_TUNNEL_BUSY_LINES {
                        return Err(SealOpenError::Unreachable(crate::unsent_via(
                            ErrorBody::new(
                                ErrorCode::Timeout,
                                format!(
                                    "{relay} stayed busy while opening a sealed tunnel to {machine}."
                                ),
                            )
                            .with_machine(relay), relay
                        )));
                    }
                    continue;
                }
                if let Some(err_val) = fields.get("error") {
                    let claim = crate::decode_remote_error(err_val, machine);
                    return Err(relay_tunnel_reply_failure(relay, machine, &claim));
                }
                if fields.get("tunnel") == Some(&Value::Bool(true)) {
                    return Ok(());
                }
                return Err(SealOpenError::Unreachable(crate::unsent_via(
                    ErrorBody::new(
                        ErrorCode::Failed,
                        format!("{relay} answered tunnel request with an unexpected reply."),
                    )
                    .with_machine(relay),
                    relay,
                )));
            }
        };

        let ready_res = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(SealOpenError::Fatal(
                ErrorBody::new(
                    ErrorCode::Cancelled,
                    format!("Opening sealed tunnel to {machine} via {relay} was cancelled."),
                )
                .with_machine(machine),
            )),
            res = tokio::time::timeout(timeout, ready_fut) => match res {
                Ok(inner) => inner,
                Err(_) => Err(SealOpenError::Unreachable(crate::unsent_via(
                    ErrorBody::new(
                        ErrorCode::Timeout,
                        format!(
                            "Timed out waiting for {relay} to open a sealed tunnel to {machine} after {}s.",
                            timeout.as_secs_f64()
                        ),
                    )
                    .with_machine(relay), relay
                ))),
            },
        };

        if let Err(err) = ready_res {
            greeted.cancel.cancel();
            return Err(err);
        }

        let tunnel_io = TunnelIo {
            reader: greeted.reader,
            writer: greeted.writer,
            diagnostics: greeted.stderr,
        };
        let tunnel_guard: Box<dyn Send + Sync> =
            Box::new((greeted.guard, TunnelCancelGuard(greeted.cancel)));
        Ok((tunnel_io, tunnel_guard))
    }

    fn slot(&self, node: &str) -> Arc<NodeSlot> {
        let mut map = self
            .inner
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(map.entry(node.to_owned()).or_insert_with(|| {
            Arc::new(NodeSlot {
                open_lock: tokio::sync::Mutex::new(()),
                current: Mutex::new(None),
                last_failure: Mutex::new(None),
            })
        }))
    }

    /// Pools `live`, just opened for `slot`, for later requests, unless the device was resumed
    /// ([`Link::note_resumed`]) since its open began at `open_epoch`: its connection may then
    /// date from before the suspend, so it is set aside instead. The request that opened it uses
    /// it either way.
    ///
    /// The count is read and the session stored under `slot.current`'s lock, which
    /// `note_resumed` takes only after counting. If this takes the lock first, the session is
    /// pooled and `note_resumed` then sets it aside. If `note_resumed` takes it first, the lock's
    /// release there and acquire here make its count happen before this read, which therefore
    /// sees it. Rust's memory model guarantees that on ARM64 as on x86, however the CPU orders
    /// plain stores; `SeqCst` on both sides is more than the lock needs, so the argument never
    /// rests on the weakest ordering that happens to work.
    fn install_or_retire(&self, slot: &NodeSlot, live: &LiveSession, open_epoch: u64) {
        let set_aside = {
            let mut current = slot
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.inner.resume_epoch.load(Ordering::SeqCst) == open_epoch {
                current.replace(live.clone())
            } else {
                Some(live.clone())
            }
        };
        if let Some(old) = set_aside {
            self.inner
                .retired
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(old);
        }
    }

    fn ensure_reaper(&self) {
        if self.inner.options.idle_timeout.is_zero() {
            return;
        }
        if self
            .inner
            .reaper_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let interval = (self.inner.options.idle_timeout / 2)
            .max(Duration::from_millis(25))
            .min(Duration::from_secs(30));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                close_idle_inner(&inner).await;
            }
        });
    }
}

async fn close_idle_inner(inner: &LinkInner) {
    let timeout = inner.options.idle_timeout;
    let slots: Vec<Arc<NodeSlot>> = inner
        .slots
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .cloned()
        .collect();
    let mut to_close = Vec::new();
    for slot in slots {
        let mut guard = slot
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(live) = guard.as_ref()
            && (!live.session.is_alive() || live.is_idle_for(timeout))
            && let Some(stale) = guard.take()
        {
            to_close.push(stale.session);
        }
    }
    {
        let mut retired = inner
            .retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut keep = Vec::new();
        for live in retired.drain(..) {
            if Arc::strong_count(&live.session) == 1 && live.in_flight.load(Ordering::Acquire) == 0
            {
                to_close.push(live.session);
            } else {
                keep.push(live);
            }
        }
        *retired = keep;
    }
    let mut closing = JoinSet::new();
    for session in to_close {
        closing.spawn(async move {
            session.close().await;
        });
    }
    while closing.join_next().await.is_some() {}
}

async fn default_open_session(
    entry: NodeLink,
    device_key: Option<String>,
    options: LinkOptions,
    cancel: CancellationToken,
) -> Result<Session, ErrorBody> {
    if let Some(_target) = &entry.target {
        #[cfg(feature = "ssh")]
        {
            let key_text = device_key.as_deref().ok_or_else(|| {
                ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("No device key is configured for SSH node {:?}.", entry.node),
                )
                .with_hint("Generate a device key and store it in LinkConfig.device_key.")
                .with_machine(&entry.node)
            })?;
            let key = crate::key::DeviceKey::from_openssh(key_text)?;
            let policy = crate::ssh::ConnectPolicy {
                restrict_resolved_addrs: entry.origin == NodeOrigin::Learned,
                allow_loopback: options.allow_loopback_endpoints,
            };
            return crate::ssh::open_with_policy(
                &entry.node,
                _target,
                &key,
                crate::command::Subcommand::Rpc,
                options.ssh_timeouts,
                policy,
                cancel,
            )
            .await;
        }
        #[cfg(not(feature = "ssh"))]
        {
            let _ = (device_key, options, cancel);
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                format!(
                    "Cannot open SSH link to {:?}: legion-link was built without the `ssh` feature.",
                    entry.node
                ),
            )
            .with_hint("Rebuild with `--features ssh`.")
            .with_machine(&entry.node));
        }
    }

    if let Some(_program) = &entry.local_program {
        #[cfg(feature = "local")]
        {
            return crate::local::open_local_session(
                _program,
                &entry.node,
                options.ssh_timeouts.handshake,
                cancel,
            )
            .await;
        }
        #[cfg(not(feature = "local"))]
        {
            let _ = (device_key, options, cancel);
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                format!(
                    "Cannot open local pipe to {:?}: legion-link was built without the `local` feature.",
                    entry.node
                ),
            )
            .with_hint("Rebuild with `--features local` on desktop platforms.")
            .with_machine(&entry.node));
        }
    }

    Err(ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!(
            "Node {:?} has neither an SSH target nor a local program configured.",
            entry.node
        ),
    )
    .with_hint("Set `target` for a paired SSH node or `local_program` for a local node.")
    .with_machine(&entry.node))
}

/// Converts a JSON `on` value into an optional [`Target`], accepting the same forms as the HTTP
/// door (`null`, `"tower"`, `"tower, pi"`, `"all"`, or `["tower", "pi"]`).
pub fn parse_optional_target(on: Option<Value>) -> Result<Option<Target>, ErrorBody> {
    let Some(value) = on else {
        return Ok(None);
    };
    let parsed = match value {
        Value::Null => Ok(None),
        Value::String(text) => Target::parse(&text).map(Some),
        other => serde_json::from_value(other)
            .map(Some)
            .map_err(|err| err.to_string()),
    };
    parsed.map_err(|reason| {
        ErrorBody::new(ErrorCode::InvalidArgs, format!("on: {reason}."))
            .with_hint("Give on as a machine name, comma-separated names, a list of names, or \"all\", or omit it.")
    })
}

fn validate_call_args(arguments: Value, machine: &str) -> Result<Value, ErrorBody> {
    match arguments {
        Value::Null => Ok(json!({})),
        Value::Object(_) => Ok(arguments),
        _ => Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "Tool arguments must be a JSON object.",
        )
        .with_hint("Pass a JSON object such as `{}`.")
        .with_machine(machine)),
    }
}

fn is_unsent(err: &ErrorBody) -> bool {
    err.details
        .as_ref()
        .and_then(|d| d.get(crate::DETAIL_SENT))
        .and_then(Value::as_bool)
        == Some(false)
}

/// Whether `err` is `relay`'s own failure from before anything for the target machine was
/// written to it: marked unsent with `relay` in `details.relay`, which only this device sets
/// (`crate::unsent_via`), since a remote error's `sent` is dropped on arrival. Only such a failure
/// moves routing on to the next relay. Anything that comes back after the write, whatever it
/// claims (a target tool's own `unknown_machine`, say), ends the call where it went, so a tool
/// never runs twice.
fn failed_before_write_through(err: &ErrorBody, relay: &str) -> bool {
    is_unsent(err)
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("relay"))
            .and_then(Value::as_str)
            == Some(relay)
}

fn is_unsent_connect_error(err: &ErrorBody) -> bool {
    is_unsent(err) && matches!(err.code, ErrorCode::Unreachable | ErrorCode::Timeout)
}

fn is_device_removed_or_unknown(err: &ErrorBody) -> bool {
    err.code == ErrorCode::Denied
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            == Some(crate::REASON_DEVICE_REMOVED_OR_UNKNOWN)
}

fn is_relay_too_old(err: &ErrorBody) -> bool {
    err.code == ErrorCode::Unsupported
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            == Some(crate::REASON_RELAY_TOO_OLD)
}

fn is_unknown_machine(err: &ErrorBody) -> bool {
    err.code == ErrorCode::NotFound
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            == Some(crate::REASON_UNKNOWN_MACHINE)
}

fn attach_direct_error(mut err: ErrorBody, direct: Option<&ErrorBody>) -> ErrorBody {
    if let Some(direct_err) = direct
        && let Ok(direct_val) = serde_json::to_value(direct_err)
    {
        let mut details = err.details.take().unwrap_or_else(|| json!({}));
        if let Some(obj) = details.as_object_mut() {
            obj.insert("direct_error".to_owned(), direct_val);
        } else {
            details = json!({
                "detail": details,
                "direct_error": direct_val,
            });
        }
        err.details = Some(details);
    }
    err
}

/// `details.reason` of a relay's `busy` reply when the pairing already holds its tunnels there.
#[cfg(feature = "ssh")]
const REASON_TUNNEL_LIMIT: &str = "tunnel_limit";

/// The target answered through the sealed tunnel `relay` carried, but not as the machine pinned
/// here: its host key did not match, it refused this device's key, or it named itself as another
/// machine. Unlike a relay's own failure, this ends routing: the tunnel may lead to an impostor,
/// and trying the next relay would only offer it another chance (the exception to the relay's-word
/// rule in `docs/legion/security.md`). Nothing was sent, and `details.relay` names the path that
/// led there.
#[cfg(feature = "ssh")]
fn target_identity_failed(err: ErrorBody, relay: &str) -> SealOpenError {
    SealOpenError::TargetIdentityFailed(crate::unsent_via(err, relay))
}

/// Sorts a relay's error reply to a tunnel request for `machine`.
///
/// The reply is the relay's word, and nothing for `machine` has been sent through it yet, so it
/// ends only the attempt through `relay` (the relay's-word rule in `docs/legion/security.md`):
/// whatever it says, routing goes on to the next relay. Its code and `details.reason` only pick one
/// of a fixed set of errors written here, which name `machine`, carry `relay` in `details.relay`
/// and are marked unsent. Nothing else of the reply (message, hint, machine, details) is kept, and
/// none of these errors can stop routing.
#[cfg(feature = "ssh")]
fn relay_tunnel_reply_failure(relay: &str, machine: &str, claim: &ErrorBody) -> SealOpenError {
    let reason = claim
        .details
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);
    let ours = |code: ErrorCode, message: String, hint: String, reason: Option<&str>| {
        let mut details = json!({ "target": machine });
        if let Some(reason) = reason {
            details["reason"] = json!(reason);
        }
        crate::unsent_via(
            ErrorBody::new(code, message)
                .with_hint(hint)
                .with_machine(machine)
                .with_details(details),
            relay,
        )
    };
    let elsewhere = format!("Try again, or reach {machine} directly or through another relay.");
    match claim.code {
        ErrorCode::Unsupported if reason == Some(crate::REASON_RELAY_TOO_OLD) => {
            SealOpenError::UnsupportedRelay(relay_tunnel_too_old_error(relay, machine))
        }
        ErrorCode::Unsupported => SealOpenError::UnsupportedTarget(ours(
            ErrorCode::Unsupported,
            format!("{relay} says {machine} cannot take a sealed tunnel."),
            format!("Check that {machine} runs a current legion build, or reach it directly."),
            Some(crate::REASON_TARGET_TOO_OLD),
        )),
        ErrorCode::NotFound if reason == Some(crate::REASON_UNKNOWN_MACHINE) => {
            SealOpenError::UnknownMachine(ours(
                ErrorCode::NotFound,
                format!("{relay} does not know a machine called {machine}."),
                elsewhere,
                Some(crate::REASON_UNKNOWN_MACHINE),
            ))
        }
        ErrorCode::Unreachable | ErrorCode::Timeout
            if reason == Some(crate::REASON_OWN_SSHD_UNREACHABLE) =>
        {
            SealOpenError::OwnSshdUnreachable(ours(
                ErrorCode::Unreachable,
                format!("{relay} says {machine} could not reach its own SSH server."),
                format!("Check that sshd is running on {machine}, or reach it directly."),
                Some(crate::REASON_OWN_SSHD_UNREACHABLE),
            ))
        }
        ErrorCode::Unreachable | ErrorCode::Timeout => SealOpenError::Unreachable(ours(
            claim.code,
            format!("{relay} could not reach {machine} to open a sealed tunnel."),
            elsewhere,
            None,
        )),
        ErrorCode::Denied => SealOpenError::Denied(ours(
            ErrorCode::Denied,
            format!("{relay} refused to open a sealed tunnel to {machine}."),
            elsewhere,
            None,
        )),
        ErrorCode::Busy => SealOpenError::Unreachable(ours(
            ErrorCode::Busy,
            format!("{relay} was too busy to open a sealed tunnel to {machine}."),
            format!("Wait for another tunnel through {relay} to close, or try another relay."),
            (reason == Some(REASON_TUNNEL_LIMIT)).then_some(REASON_TUNNEL_LIMIT),
        )),
        // Any other code, including `cancelled`: only a cancel made on this device stops routing.
        _ => SealOpenError::Unreachable(ours(
            ErrorCode::Failed,
            format!("{relay} could not open a sealed tunnel to {machine}."),
            elsewhere,
            None,
        )),
    }
}

/// Sorts a relay's failure to open or greet a channel for a sealed tunnel to `machine`, before the
/// tunnel request was written to it.
///
/// Nothing for the target machine has reached the relay yet, so its failure is the relay's word
/// and ends only the attempt through it (the relay's-word rule in `docs/legion/security.md`): a
/// refusal or an `unsupported` becomes an error written here for `machine`, and anything else an
/// unsent failure of this relay with `details.relay` set. Only a cancel made on this device
/// (`cancelled`) stops routing. Our own standing with the relay (a removed device key, a changed
/// host key) stays named after the relay.
#[cfg(feature = "ssh")]
fn relay_failure_before_tunnel_request(
    relay: &str,
    machine: &str,
    err: ErrorBody,
    cancelled: bool,
) -> SealOpenError {
    let reason = err
        .details
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);
    match err.code {
        ErrorCode::Cancelled if cancelled => SealOpenError::Fatal(err),
        ErrorCode::Unsupported => {
            SealOpenError::UnsupportedRelay(relay_tunnel_too_old_error(relay, machine))
        }
        _ if is_device_removed_or_unknown(&err) => SealOpenError::RelayAuthFailed(err),
        ErrorCode::Denied if reason != Some(crate::REASON_HOST_KEY_MISMATCH) => {
            SealOpenError::Denied(crate::unsent_via(
                ErrorBody::new(
                    ErrorCode::Denied,
                    format!("{relay} refused to open a sealed tunnel to {machine}."),
                )
                .with_hint(format!(
                    "Try again, or reach {machine} directly or through another relay."
                ))
                .with_machine(machine)
                .with_details(json!({ "target": machine })),
                relay,
            ))
        }
        _ => SealOpenError::Unreachable(crate::unsent_via(err, relay)),
    }
}

#[cfg_attr(not(feature = "ssh"), allow(dead_code))]
enum SealOpenError {
    NotApplicable,
    UnsupportedRelay(ErrorBody),
    UnsupportedTarget(ErrorBody),
    OwnSshdUnreachable(ErrorBody),
    TargetAuthUnsynced(ErrorBody),
    TargetIdentityFailed(ErrorBody),
    RelayAuthFailed(ErrorBody),
    UnknownMachine(ErrorBody),
    Denied(ErrorBody),
    Unreachable(ErrorBody),
    Fatal(ErrorBody),
}

#[cfg(feature = "ssh")]
impl SealOpenError {
    fn into_error(self) -> ErrorBody {
        match self {
            SealOpenError::NotApplicable => ErrorBody::new(
                ErrorCode::Unsupported,
                "Sealed sessions require an SSH target and device key.",
            ),
            SealOpenError::UnsupportedRelay(err)
            | SealOpenError::UnsupportedTarget(err)
            | SealOpenError::OwnSshdUnreachable(err)
            | SealOpenError::TargetAuthUnsynced(err)
            | SealOpenError::TargetIdentityFailed(err)
            | SealOpenError::RelayAuthFailed(err)
            | SealOpenError::UnknownMachine(err)
            | SealOpenError::Denied(err)
            | SealOpenError::Unreachable(err)
            | SealOpenError::Fatal(err) => err,
        }
    }
}

#[cfg(feature = "ssh")]
struct TunnelCancelGuard(CancellationToken);

#[cfg(feature = "ssh")]
impl Drop for TunnelCancelGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Bidirectional async byte stream adapter over an already-greeted `legion stream` tunnel,
/// keeping the `BufReader` intact so any SSH banner bytes buffered right after `{"tunnel":true}\n`
/// are handed to `russh` without loss.
#[cfg(feature = "ssh")]
struct TunnelIo {
    reader: tokio::io::BufReader<BoxStreamRead>,
    writer: BoxStreamWrite,
    diagnostics: Option<Arc<crate::stderr::StderrTail>>,
}

#[cfg(feature = "ssh")]
impl crate::ssh::TunnelTransport for TunnelIo {
    fn diagnostics(&self) -> Option<Arc<crate::stderr::StderrTail>> {
        self.diagnostics.clone()
    }
}

#[cfg(feature = "ssh")]
impl tokio::io::AsyncRead for TunnelIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

#[cfg(feature = "ssh")]
impl tokio::io::AsyncWrite for TunnelIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

#[cfg(feature = "ssh")]
fn is_host_key_mismatch(err: &ErrorBody) -> bool {
    err.code == ErrorCode::Denied
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            == Some(crate::REASON_HOST_KEY_MISMATCH)
}

#[cfg(feature = "ssh")]
fn relay_tunnel_too_old_error(relay: &str, target: &str) -> ErrorBody {
    mark_not_sent(
        ErrorBody::new(
            ErrorCode::Unsupported,
            format!("{relay} needs an update before it can relay sealed sessions to {target}."),
        )
        .with_hint(format!(
            "Update legion on {relay} so it advertises `{CAP_STREAM_RELAY_TUNNEL}`."
        ))
        .with_machine(relay)
        .with_details(json!({
            "reason": crate::REASON_RELAY_TOO_OLD,
            "relay": relay,
            "target": target,
        })),
    )
}

/// The refusal for a ratcheted `target` that no relay could reach sealed, so it is not reached
/// through an unsealed relay either. Nothing was sent to it. It carries a local tag, so the app
/// can tell it from a peer's error ([`crate::relay_gate::is_local_seal_refusal`]). `relay` is the first relay that could
/// not seal and `cause` its refusal, which only picks the wording and `details.cause` from a fixed
/// set (`relay_too_old`, `target_too_old`, otherwise `unsupported`): a relay's own words never
/// reach the error. It names `target`, never the relay or whatever machine the relay's error
/// claims, and carries `relay` in `details.relay`.
fn seal_required_error(
    target: &str,
    relay: &str,
    cause: ErrorBody,
    direct_err: Option<&ErrorBody>,
) -> ErrorBody {
    let cause_reason = match cause
        .details
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
    {
        Some(crate::REASON_RELAY_TOO_OLD) => crate::REASON_RELAY_TOO_OLD,
        Some(crate::REASON_TARGET_TOO_OLD) => crate::REASON_TARGET_TOO_OLD,
        _ => "unsupported",
    };

    let (message, hint) = match cause_reason {
        crate::REASON_RELAY_TOO_OLD => (
            format!(
                "Refused to connect to {target} through unsealed relay {relay}: {target} has already completed a sealed session, and {relay} is too old to seal."
            ),
            format!(
                "Update legion on {relay} so it supports sealed tunnels, or reach {target} directly or through a newer relay."
            ),
        ),
        crate::REASON_TARGET_TOO_OLD => (
            format!(
                "Refused to fall back to an unsealed relay for {target}: {target} has already completed a sealed session, but no relay could open a sealed tunnel to it."
            ),
            format!(
                "Check that {target} is running a current legion build with `stream.tunnel` enabled, or connect directly."
            ),
        ),
        _ => (
            format!(
                "Refused to fall back to an unsealed relay for {target}: {target} has already completed a sealed session, and no reachable relay can open a sealed tunnel."
            ),
            format!(
                "Update legion on your relay machines (and {target}), or connect to {target} directly."
            ),
        ),
    };

    let err = ErrorBody::new(ErrorCode::Unsupported, message)
        .with_hint(hint)
        .with_machine(target)
        .with_details(json!({
            "reason": crate::REASON_SEAL_REQUIRED,
            "cause": cause_reason,
            "target": target,
            "relay": relay,
            crate::DETAIL_SENT: false,
        }))
        .with_local_tag(crate::relay_gate::SEAL_REQUIRED_TAG);
    attach_direct_error(err, direct_err)
}

/// Why a relay gave a ratcheted `machine` no sealed route: no sealed tunnel could be asked of it
/// (no pinned host keys or device key here). Only the cause of a `seal_required` error.
fn no_sealed_route(machine: &str, relay: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Unsupported,
        format!("No sealed tunnel to {machine} can be asked of {relay} from this device."),
    )
}

/// A relay's refusal to open a sealed tunnel to `machine`. It is the relay's word only: it ends
/// the attempt through `relay`, is reported for `machine` (never for whatever machine the
/// relay's reply names) and carries the relay in `details.relay`.
fn relay_refusal_for(machine: &str, relay: &str, err: ErrorBody) -> ErrorBody {
    crate::unsent_via(err.with_machine(machine), relay)
}

fn relay_too_old_error(relay: &str, target: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Unsupported,
        format!("{relay} needs an update before it can pass files along from {target}."),
    )
    .with_hint(format!(
        "Update legion on {relay} so it advertises `{CAP_STREAM_RELAY}`."
    ))
    .with_machine(relay)
    .with_details(json!({
        "reason": crate::REASON_RELAY_TOO_OLD,
        "relay": relay,
        "target": target,
    }))
}

fn unknown_machine_error(machine: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::NotFound,
        format!("This device doesn't know a machine called {machine}."),
    )
    .with_hint("Pair with that machine or check its name in the fleet.")
    .with_machine(machine)
    .with_details(json!({
        "reason": crate::REASON_UNKNOWN_MACHINE,
        "target": machine,
    }))
}

#[derive(Deserialize)]
struct EndpointAnswer {
    node: String,
    hosts: Vec<String>,
    port: u16,
    user: String,
    host_keys: Vec<String>,
}

fn parse_and_validate_endpoint(
    expected_machine: &str,
    value: &Value,
    allow_loopback: bool,
) -> Result<SshTarget, (&'static str, String)> {
    let ep: EndpointAnswer = serde_json::from_value(value.clone()).map_err(|err| {
        (
            "malformed_endpoint",
            format!("Malformed endpoint JSON: {err}."),
        )
    })?;
    if ep.node != expected_machine {
        return Err((
            "name_mismatch",
            format!(
                "Fleet knows this machine as `{expected_machine}`, but it reported its own name as `{}`.",
                ep.node
            ),
        ));
    }
    if ep.node.len() > MAX_ENDPOINT_FIELD_LEN || ep.user.len() > MAX_ENDPOINT_FIELD_LEN {
        return Err((
            "malformed_endpoint",
            format!("Endpoint node or user field exceeds {MAX_ENDPOINT_FIELD_LEN} bytes."),
        ));
    }
    crate::invite::validate_token_field("node", &ep.node)
        .map_err(|err| ("malformed_endpoint", err.message))?;
    crate::invite::validate_token_field("user", &ep.user)
        .map_err(|err| ("malformed_endpoint", err.message))?;
    if ep.port == 0 {
        return Err((
            "malformed_endpoint",
            "Endpoint port must be non-zero.".to_owned(),
        ));
    }
    if ep.hosts.is_empty() || ep.hosts.len() > MAX_ENDPOINT_HOSTS {
        return Err((
            "malformed_endpoint",
            format!("Endpoint must list between 1 and {MAX_ENDPOINT_HOSTS} hosts."),
        ));
    }
    for host in &ep.hosts {
        if host.len() > MAX_ENDPOINT_FIELD_LEN {
            return Err((
                "malformed_endpoint",
                format!("Endpoint host exceeds {MAX_ENDPOINT_FIELD_LEN} bytes."),
            ));
        }
        crate::invite::validate_token_field("hosts", host)
            .map_err(|err| ("malformed_endpoint", err.message))?;
        if !is_allowed_endpoint_host(host, allow_loopback) {
            return Err((
                "malformed_endpoint",
                format!("Endpoint host `{host}` is not an allowed address."),
            ));
        }
    }
    if ep.host_keys.is_empty() || ep.host_keys.len() > MAX_ENDPOINT_HOST_KEYS {
        return Err((
            "malformed_endpoint",
            format!("Endpoint must list between 1 and {MAX_ENDPOINT_HOST_KEYS} host keys."),
        ));
    }
    for (idx, line) in ep.host_keys.iter().enumerate() {
        if line.len() > MAX_ENDPOINT_HOST_KEY_LEN {
            return Err((
                "malformed_endpoint",
                format!(
                    "Endpoint host key #{} exceeds {MAX_ENDPOINT_HOST_KEY_LEN} bytes.",
                    idx + 1
                ),
            ));
        }
        crate::invite::validate_openssh_public_key_line(idx, line)
            .map_err(|err| ("malformed_endpoint", err.message))?;
    }
    Ok(SshTarget {
        hosts: ep.hosts,
        port: ep.port,
        user: ep.user,
        host_keys: ep.host_keys,
    })
}

fn is_allowed_ipv4(ip: std::net::Ipv4Addr, allow_loopback: bool) -> bool {
    if ip.is_unspecified() || ip.is_link_local() || ip.is_multicast() || ip.is_broadcast() {
        return false;
    }
    if ip.is_loopback() && !allow_loopback {
        return false;
    }
    true
}

pub(crate) fn is_allowed_ip(ip: std::net::IpAddr, allow_loopback: bool) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_allowed_ipv4(v4, allow_loopback),
        std::net::IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            if v6.is_loopback() {
                return allow_loopback;
            }
            let segs = v6.segments();
            if (segs[0] & 0xffc0) == 0xfe80 {
                return false;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_allowed_ipv4(v4, allow_loopback);
            }
            // IPv4-compatible IPv6 (`::a.b.c.d`, deprecated in RFC 4291 but still parsed by
            // resolvers): treat as its embedded IPv4 address.
            if segs[0..6] == [0, 0, 0, 0, 0, 0] {
                let [a, b] = segs[6].to_be_bytes();
                let [c, d] = segs[7].to_be_bytes();
                return is_allowed_ipv4(std::net::Ipv4Addr::new(a, b, c, d), allow_loopback);
            }
            true
        }
    }
}

/// Returns `true` when `label` (already lowercased) would be parsed as an integer by the
/// POSIX/BSD `inet_aton` IPv4 parser family (decimal, octal with leading `0`, or `0x` hex).
fn is_numeric_ipv4_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(hex) = label.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

fn is_allowed_endpoint_host(raw: &str, allow_loopback: bool) -> bool {
    let stripped = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    // Scoped IPv6 literals (e.g. `fe80::1%eth0`) are link-local and rejected.
    if stripped.contains('%') {
        return false;
    }
    if let Ok(ip) = stripped.parse::<std::net::IpAddr>() {
        return is_allowed_ip(ip, allow_loopback);
    }
    let lowered = stripped.trim_end_matches('.').to_ascii_lowercase();
    if lowered.is_empty() {
        return false;
    }
    let labels: Vec<&str> = lowered.split('.').collect();
    if labels.iter().any(|l| l.is_empty()) {
        return false;
    }
    // Reject any non-canonical numeric IPv4 form (`2130706433`, `0x7f.1`, `0x7f000001`, `127.1`,
    // `0177.0.0.1`, `0`, or any host ending in a numeric/hex label).
    if labels.iter().all(|l| is_numeric_ipv4_label(l))
        || labels.last().is_some_and(|l| is_numeric_ipv4_label(l))
    {
        return false;
    }
    if !allow_loopback && (lowered == "localhost" || lowered.ends_with(".localhost")) {
        return false;
    }
    true
}

/// Canonicalizes a list of OpenSSH public key lines to a sorted set of `"<algo> <base64>"` pairs
/// so pin comparisons ignore comments, ordering, and duplicates.
fn canonical_host_keys(lines: &[String]) -> BTreeSet<String> {
    lines
        .iter()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let algo = parts.next()?;
            let blob = parts.next()?;
            Some(format!("{algo} {blob}"))
        })
        .collect()
}

/// Returns `true` when every pinned host key in `pinned` is still presented in `reported`
/// (so no unpinned key is required to verify the server).
fn pins_satisfied(pinned: &BTreeSet<String>, reported: &BTreeSet<String>) -> bool {
    !pinned.is_empty() && pinned.is_subset(reported)
}

fn same_endpoint_target(a: &SshTarget, b: &SshTarget) -> bool {
    a.hosts == b.hosts
        && a.port == b.port
        && a.user == b.user
        && canonical_host_keys(&a.host_keys) == canonical_host_keys(&b.host_keys)
}

fn record_pending_identity_change(
    existing: &mut NodeLink,
    new_target: SshTarget,
    introducer: &str,
) {
    match existing.identity_changed.as_mut() {
        None => {
            existing.identity_changed = Some(PendingIdentityChange {
                target: new_target,
                reported_by: introducer.to_owned(),
                conflicts: Vec::new(),
            });
        }
        Some(pending) => {
            if same_endpoint_target(&pending.target, &new_target) {
                return;
            }
            let duplicate_conflict = pending.conflicts.iter().any(|c| {
                c.reported_by == introducer && same_endpoint_target(&c.target, &new_target)
            });
            if !duplicate_conflict && pending.conflicts.len() < 8 {
                pending.conflicts.push(ConflictingIdentityReport {
                    target: new_target,
                    reported_by: introducer.to_owned(),
                });
            }
        }
    }
}

/// Computes the OpenSSH SHA-256 fingerprint (`SHA256:...`) for a single-line OpenSSH public key.
///
/// Works identically with or without the `ssh` feature.
pub fn public_key_fingerprint(openssh_line: &str) -> Option<String> {
    let mut parts = openssh_line.split_whitespace();
    let algo = parts.next()?;
    let blob_b64 = parts.next()?;
    let blob = STANDARD.decode(blob_b64).ok()?;
    if blob.len() < 4 {
        return None;
    }
    let alg_len = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    if blob.len() <= 4 + alg_len || &blob[4..4 + alg_len] != algo.as_bytes() {
        return None;
    }
    let digest = sha256(&blob);
    Some(format!("SHA256:{}", STANDARD_NO_PAD.encode(digest)))
}

/// Minimal FIPS 180-4 SHA-256 implementation so OpenSSH key fingerprints work without adding a
/// feature-unconditional crypto dependency to `legion-link`.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn mark_not_sent(err: ErrorBody) -> ErrorBody {
    crate::mark_not_sent(err)
}

fn classify_open_error(node: &str, mut err: ErrorBody) -> ErrorBody {
    let is_auth_failed = err.code == ErrorCode::Denied
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            == Some(crate::REASON_AUTH_FAILED);
    if !is_auth_failed {
        return err;
    }
    let mut details = err.details.take().unwrap_or_else(|| json!({}));
    if let Some(obj) = details.as_object_mut() {
        obj.insert(
            "reason".to_owned(),
            json!(crate::REASON_DEVICE_REMOVED_OR_UNKNOWN),
        );
    } else {
        details = json!({ "reason": crate::REASON_DEVICE_REMOVED_OR_UNKNOWN });
    }
    let machine = err.machine.unwrap_or_else(|| node.to_owned());
    ErrorBody::new(
        ErrorCode::Denied,
        format!(
            "Device key was rejected by {node}; this device may have been removed or is not paired on the node."
        ),
    )
    .with_hint("Pair this device again with a fresh invite from `legion pair` on the node.")
    .with_machine(machine)
    .with_details(details)
}

/// How a fleet-wide call is divided once some of its machines have an engaged sealed ratchet.
struct SealSplit {
    /// Ratcheted machines, each called over its own sealed route.
    sealed: Vec<String>,
    /// Every other machine, sent together as one fan-out like before.
    rest: Vec<String>,
    /// For `on: "all"`, the node that listed the machines; only it may carry the rest.
    rest_via: Option<String>,
}

/// The error for a fan-out call that `node` answered with something other than per-machine
/// results, which only an answer for a single machine may be.
fn not_a_fan_out_error(node: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Internal,
        format!("{node} answered the fan-out without per-machine results."),
    )
    .with_hint("Name each machine on its own, or update legion on the answering node.")
    .with_details(json!({ "reason": "not_a_fan_out", "via": node }))
}

/// Encodes per-machine results in the usual `{"results": {machine: {"ok"|"error": ...}}}` shape.
fn fan_out_value(results: BTreeMap<String, MachineOutcome>) -> Result<Value, ErrorBody> {
    serde_json::to_value(FanOut { results }).map_err(|err| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Could not encode the merged fan-out: {err}"),
        )
    })
}

/// Names `machine` on `err` unless it already names one.
fn with_machine_if_missing(err: ErrorBody, machine: &str) -> ErrorBody {
    if err.machine.is_some() {
        err
    } else {
        err.with_machine(machine)
    }
}

fn event_to_value(event: &Event) -> Value {
    match &event.machine {
        Some(machine) => json!({
            "kind": event.kind.as_str(),
            "data": event.data,
            "machine": machine,
        }),
        None => json!({
            "kind": event.kind.as_str(),
            "data": event.data,
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::atomic::AtomicUsize;

    use legion_proto::{
        CancelParams, Effect, EventKind, EventParams, HelloResult, Notification, PROTOCOL, Request,
        Response, ToolSpec, ToolsResult, method,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Notify;

    use super::*;

    fn test_config(node: &str) -> LinkConfig {
        LinkConfig {
            device_key: None,
            nodes: vec![NodeLink::local(node, "legion")],
            ..LinkConfig::default()
        }
    }

    fn spawn_mock_node(
        node: String,
        drop_after_first_call: bool,
        block_until_cancel: Option<Arc<Notify>>,
    ) -> (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let mut handled_calls = 0usize;
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Request = serde_json::from_str(&line).unwrap();
                match req.method.as_str() {
                    method::HELLO => {
                        let resp = Response::ok(
                            req.id,
                            serde_json::to_value(HelloResult {
                                node: node.clone(),
                                node_explicit: None,
                                node_id: None,
                                version: "0.1.0".into(),
                                build: None,
                                protocol: PROTOCOL,
                                os: "linux".into(),
                                arch: "x86_64".into(),
                                systems: vec![],
                                system: None,
                                boot_id: None,
                            })
                            .unwrap(),
                        );
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                    }
                    method::TOOLS => {
                        let resp = Response::ok(
                            req.id,
                            serde_json::to_value(ToolsResult {
                                tools: vec![ToolSpec {
                                    name: "sys.info".into(),
                                    description: "Reports system state.".into(),
                                    effect: Effect::Read,
                                    input_schema: json!({"type": "object"}),
                                }],
                            })
                            .unwrap(),
                        );
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                    }
                    method::CALL => {
                        handled_calls += 1;
                        if let Some(notify) = &block_until_cancel {
                            let call_id = req.id.clone();
                            notify.notify_one();
                            // Wait for cancel request on the next line.
                            if let Ok(Some(cancel_line)) = lines.next_line().await {
                                let cancel_req: Request =
                                    serde_json::from_str(&cancel_line).unwrap();
                                assert_eq!(cancel_req.method, method::CANCEL);
                                let cp: CancelParams =
                                    serde_json::from_value(cancel_req.params).unwrap();
                                assert_eq!(cp.id, call_id.clone().unwrap());
                                let ack = Response::ok(cancel_req.id, json!({}));
                                let _ = server_w
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&ack).unwrap())
                                            .as_bytes(),
                                    )
                                    .await;
                                let cancelled = Response::error(
                                    call_id,
                                    legion_proto::RpcError::new(
                                        legion_proto::TOOL_ERROR,
                                        ErrorBody::new(
                                            ErrorCode::Cancelled,
                                            "Cancelled by client.",
                                        ),
                                    ),
                                );
                                let _ = server_w
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&cancelled).unwrap())
                                            .as_bytes(),
                                    )
                                    .await;
                                let _ = server_w.flush().await;
                            }
                            continue;
                        }
                        let ev = Notification::new(
                            method::EVENT,
                            serde_json::to_value(EventParams {
                                id: req.id.clone().unwrap(),
                                kind: EventKind::Progress,
                                data: json!({"pct": 50}),
                                machine: None,
                            })
                            .unwrap(),
                        );
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&ev).unwrap()).as_bytes(),
                            )
                            .await;
                        let resp =
                            Response::ok(req.id, json!({"ok": true, "on": req.params.get("on")}));
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                        if drop_after_first_call && handled_calls == 1 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        (client_r, client_w)
    }

    #[tokio::test]
    async fn desktop_learning_and_reload_keep_local_fleet_routes_without_an_app_key() {
        let opener: SessionOpener = Arc::new(|entry, _, cancel| {
            Box::pin(async move {
                assert_eq!(
                    entry.node, "local",
                    "no SSH credentials for a direct session"
                );
                let (r, w) = spawn_mock_node(entry.node.clone(), false, None);
                Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
            })
        });
        let config = test_config("local");
        let link = Link::with_opener(config, LinkOptions::default(), opener.clone());
        let target = NodeLink::learned("pi", endpoint_target(1), None, "local");
        let expected = Route::Relay {
            via: "local".into(),
        };
        for phase in ["initial", "discovered", "reopened"] {
            if phase == "discovered" {
                link.upsert_node(target.clone());
            }
            let active = if phase == "reopened" {
                let saved = serde_json::to_string(&link.config()).unwrap();
                Link::with_opener(
                    serde_json::from_str(&saved).unwrap(),
                    LinkOptions::default(),
                    opener.clone(),
                )
            } else {
                link.clone()
            };
            assert_eq!(active.tools_machine("pi").await.unwrap().route, expected);
            let reply = active
                .call_machine("pi", "sys.info", json!({}), |_| {})
                .await
                .unwrap();
            assert_eq!(reply.route, expected);
            assert_eq!(reply.value["on"], "pi");
        }
        assert_eq!(link.config().node("pi"), Some(&target));
    }

    #[tokio::test]
    async fn link_reuses_sessions_reconnects_once_and_streams_events() {
        let opens = Arc::new(AtomicUsize::new(0));
        let opens_clone = Arc::clone(&opens);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let n = opens_clone.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                // First session drops right after completing its first call so the next call
                // sees a dead session and reconnects once.
                let (r, w) = spawn_mock_node(entry.node.clone(), n == 0, None);
                Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
            })
        });

        let link = Link::with_opener(test_config("tower"), LinkOptions::default(), opener);
        assert_eq!(opens.load(Ordering::SeqCst), 0);

        let hello = link.hello("tower").await.unwrap();
        assert_eq!(hello["node"], json!("tower"));
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        let tools = link.tools("tower", None).await.unwrap();
        assert_eq!(tools["tools"][0]["name"], json!("sys.info"));
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        let mut seen = Vec::new();
        let res = link
            .call("tower", "sys.info", json!({}), Some(json!("pi")), |ev| {
                seen.push(ev)
            })
            .await
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["on"], json!("pi"));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["kind"], json!("progress"));
        assert_eq!(seen[0]["machine"], json!("tower"));

        // Wait deterministically for the reader loop to observe server EOF from drop_after_first_call.
        link.wait_session_dead("tower", "waiting for reader loop to observe mock EOF")
            .await;

        // Next call reconnects once automatically.
        let res2 = link
            .call("tower", "sys.info", json!({}), None, |_| {})
            .await
            .unwrap();
        assert_eq!(res2["ok"], json!(true));
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        link.close().await;
    }

    #[tokio::test]
    async fn link_cancel_by_call_id_cancels_remote_call() {
        let started = Arc::new(Notify::new());
        let started_clone = Arc::clone(&started);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let notify = Arc::clone(&started_clone);
            Box::pin(async move {
                let (r, w) = spawn_mock_node(entry.node.clone(), false, Some(notify));
                Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
            })
        });

        let link = Link::with_opener(test_config("tower"), LinkOptions::default(), opener);
        let link2 = link.clone();
        let task = tokio::spawn(async move {
            link2
                .call_with_id("call-42", "tower", "exec.run", json!({}), None, |_| {})
                .await
        });

        started.notified().await;
        assert!(link.cancel("call-42"));
        assert!(!link.cancel("unknown-id"));

        let err = task.await.unwrap().unwrap_err();
        assert_eq!(err.code, ErrorCode::Cancelled);
        link.close().await;
    }

    #[tokio::test]
    async fn link_closes_idle_sessions() {
        let opens = Arc::new(AtomicUsize::new(0));
        let opens_clone = Arc::clone(&opens);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            opens_clone.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let (r, w) = spawn_mock_node(entry.node.clone(), false, None);
                Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
            })
        });

        let options = LinkOptions {
            idle_timeout: Duration::from_millis(60),
            ..LinkOptions::default()
        };
        let link = Link::with_opener(test_config("tower"), options, opener);
        link.hello("tower").await.unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(120)).await;
        link.close_idle().await;

        // Session was reaped, so the next hello opens a fresh session.
        link.hello("tower").await.unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        link.close().await;
    }

    #[tokio::test]
    async fn config_update_does_not_close_displaced_session_while_calls_are_in_flight() {
        let first_started = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let opens = Arc::new(AtomicUsize::new(0));

        let first_started_c = Arc::clone(&first_started);
        let release_first_c = Arc::clone(&release_first);
        let opens_c = Arc::clone(&opens);

        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let idx = opens_c.fetch_add(1, Ordering::SeqCst);
            let started = Arc::clone(&first_started_c);
            let release = Arc::clone(&release_first_c);
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                let (server_r, mut server_w) = tokio::io::split(server);
                let node_name = entry.node.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let resp = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        } else if req.method == method::CALL {
                            if idx == 0 {
                                started.notify_one();
                                release.notified().await;
                            }
                            let resp = Response::ok(req.id, json!({"session": idx}));
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let link = Link::with_opener(test_config("tower"), LinkOptions::default(), opener);
        let link1 = link.clone();
        let slow_call = tokio::spawn(async move {
            link1
                .call("tower", "slow.op", json!({}), None, |_| {})
                .await
        });

        first_started.notified().await;

        // Change the node's config while `slow_call` is in flight on session 0.
        link.upsert_node(NodeLink::local("tower", "/usr/local/bin/legion"));
        let second = link
            .call("tower", "fast.op", json!({}), None, |_| {})
            .await
            .unwrap();
        assert_eq!(second["session"], json!(1));
        assert_eq!(opens.load(Ordering::SeqCst), 2);

        // Now release session 0's in-flight call: it must succeed rather than being killed.
        release_first.notify_one();
        let first = slow_call.await.unwrap().unwrap();
        assert_eq!(first["session"], json!(0));

        // Once no holders remain, `close_idle` reaps the retired session.
        link.close_idle().await;
        link.close().await;
    }

    #[tokio::test]
    async fn call_delivers_large_event_bursts_without_dropping_and_forwards_principal() {
        const COUNT: usize = 400;
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(256 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                let (server_r, mut server_w) = tokio::io::split(server);
                let node_name = entry.node.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let resp = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        } else if req.method == method::CALL {
                            assert_eq!(req.params["as"], json!("phone"));
                            let id = req.id.clone().unwrap();
                            for seq in 0..COUNT {
                                let ev = Notification::new(
                                    method::EVENT,
                                    serde_json::to_value(EventParams {
                                        id: id.clone(),
                                        kind: EventKind::Stdout,
                                        data: json!(seq),
                                        machine: None,
                                    })
                                    .unwrap(),
                                );
                                server_w
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&ev).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            let resp = Response::ok(req.id, json!({"sent": COUNT}));
                            server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await
                                .unwrap();
                            server_w.flush().await.unwrap();
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let mut node = NodeLink::local("tower", "legion");
        node.principal = Some("phone".to_owned());
        let cfg = LinkConfig {
            device_key: None,
            nodes: vec![node],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);
        let mut seen = Vec::new();
        let res = link
            .call("tower", "exec.run", json!({}), None, |ev| seen.push(ev))
            .await
            .unwrap();
        assert_eq!(res["sent"], json!(COUNT));
        assert_eq!(seen.len(), COUNT);
        for (idx, ev) in seen.iter().enumerate() {
            assert_eq!(ev["data"], json!(idx));
        }
        link.close().await;
    }

    #[tokio::test]
    async fn lost_in_flight_call_is_never_retried() {
        let opens = Arc::new(AtomicUsize::new(0));
        let calls_seen = Arc::new(AtomicUsize::new(0));
        let opens_c = Arc::clone(&opens);
        let calls_c = Arc::clone(&calls_seen);

        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            opens_c.fetch_add(1, Ordering::SeqCst);
            let seen = Arc::clone(&calls_c);
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                let (server_r, mut server_w) = tokio::io::split(server);
                let node_name = entry.node.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_r).lines();
                    let hello_line = lines.next_line().await.unwrap().unwrap();
                    let hello_req: Request = serde_json::from_str(&hello_line).unwrap();
                    let resp = Response::ok(
                        hello_req.id,
                        serde_json::to_value(HelloResult {
                            node: node_name,
                            node_explicit: None,
                            node_id: None,
                            version: "0.1.0".into(),
                            build: None,
                            protocol: PROTOCOL,
                            os: "linux".into(),
                            arch: "x86_64".into(),
                            systems: vec![],
                            system: None,
                            boot_id: None,
                        })
                        .unwrap(),
                    );
                    server_w
                        .write_all(
                            format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                        )
                        .await
                        .unwrap();
                    server_w.flush().await.unwrap();

                    // Read the call request so bytes definitely reached the server, then drop
                    // the stream mid-flight without replying.
                    let _ = lines.next_line().await.unwrap().unwrap();
                    seen.fetch_add(1, Ordering::SeqCst);
                    drop(server_w);
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let link = Link::with_opener(test_config("tower"), LinkOptions::default(), opener);
        let err = link
            .call(
                "tower",
                "fs.remove",
                json!({"path": "/tmp/x"}),
                None,
                |_| {},
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        assert!(err.message.contains("unknown"), "{}", err.message);
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(calls_seen.load(Ordering::SeqCst), 1);
        link.close().await;
    }

    #[test]
    fn link_config_debug_redacts_device_key() {
        let secret = "-----BEGIN OPENSSH PRIVATE KEY-----\nSUPER-SECRET-KEY-MATERIAL\n-----END OPENSSH PRIVATE KEY-----\n";
        let cfg = LinkConfig {
            device_key: Some(secret.to_owned()),
            nodes: vec![NodeLink::local("tower", "legion")],
            ..LinkConfig::default()
        };
        let rendered = format!("{cfg:?}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(
            !rendered.contains("SUPER-SECRET-KEY-MATERIAL"),
            "{rendered}"
        );
        assert!(!rendered.contains("BEGIN OPENSSH"), "{rendered}");

        let empty = LinkConfig::default();
        assert!(format!("{empty:?}").contains("device_key: None"));
    }

    #[tokio::test]
    async fn forget_closes_live_session_removes_node_and_preserves_device_key_and_peers() {
        let closed_tower = Arc::new(Notify::new());
        let closed_tower_c = Arc::clone(&closed_tower);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let closed = Arc::clone(&closed_tower_c);
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                let (server_r, mut server_w) = tokio::io::split(server);
                let node_name = entry.node.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let resp = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        }
                    }
                    if node_name == "tower" {
                        closed.notify_one();
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let cfg = LinkConfig {
            device_key: Some("existing-device-key".to_owned()),
            nodes: vec![
                NodeLink::local("tower", "legion"),
                NodeLink::local("pi", "legion"),
            ],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);

        link.hello("tower").await.unwrap();
        link.hello("pi").await.unwrap();

        assert!(link.forget("tower").await);
        assert!(!link.forget("tower").await);

        // Server side for `tower` must see EOF promptly when forgotten.
        tokio::time::timeout(Duration::from_secs(60), closed_tower.notified())
            .await
            .expect("timed out waiting for forgotten tower session EOF");

        let after = link.config();
        assert_eq!(after.device_key.as_deref(), Some("existing-device-key"));
        assert!(after.node("tower").is_none());
        assert!(after.node("pi").is_some());

        let err = link.hello("tower").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);

        // Unrelated peers remain live and usable.
        let pi_hello = link.hello("pi").await.unwrap();
        assert_eq!(pi_hello["node"], json!("pi"));

        link.close().await;
    }

    #[cfg(feature = "ssh")]
    #[tokio::test]
    async fn pair_generates_key_in_place_reuses_it_and_forget_cleans_up() {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;

        use crate::invite::{Invite, enrol_exchange};
        use crate::key::DeviceKey;

        let host_key = DeviceKey::from_seed([11u8; 32])
            .public_key_line("host")
            .unwrap();
        let make_invite = |node: &str, id: &str| -> String {
            Invite {
                v: 1,
                id: id.to_owned(),
                node: node.to_owned(),
                hosts: vec![format!("{node}.example.net")],
                port: 22,
                user: "me".to_owned(),
                host_keys: vec![host_key.clone()],
                key: STANDARD.encode([22u8; 32]),
                principal: "phone".to_owned(),
                expires: "2026-11-24T12:00:00Z".to_owned(),
            }
            .encode()
            .unwrap()
        };

        let mock_enrol = |invite: Invite,
                          key: DeviceKey,
                          name: String,
                          timeouts: SshTimeouts,
                          _allow_auth_failed_recovery: bool,
                          cancel: CancellationToken| async move {
            let public_key = key.public_key_line(&name)?;
            let (client, server) = tokio::io::duplex(64 * 1024);
            let (client_r, client_w) = tokio::io::split(client);
            let (server_r, mut server_w) = tokio::io::split(server);
            let expected_node = invite.node.clone();
            let expected_principal = invite.principal.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(server_r).lines();
                let line = lines.next_line().await.unwrap().unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(req["enrol"], json!(1));
                assert!(
                    req["public_key"]
                        .as_str()
                        .unwrap()
                        .starts_with("ssh-ed25519 ")
                );
                let reply = json!({
                    "ok": true,
                    "node": expected_node,
                    "principal": expected_principal,
                    "role": "observer",
                    "device": req["name"],
                });
                server_w
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
                server_w.flush().await.unwrap();
            });
            enrol_exchange(
                client_r,
                client_w,
                None,
                None,
                &invite,
                &public_key,
                &name,
                timeouts.enrol,
                cancel,
            )
            .await
        };

        // Track the device_key passed to the session opener so we prove the live Link picked up
        // the newly generated key without rebuilding Link.
        let seen_keys: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_keys_c = Arc::clone(&seen_keys);
        let opener: SessionOpener = Arc::new(move |entry, device_key, cancel| {
            seen_keys_c.lock().unwrap().push(device_key);
            Box::pin(async move {
                let (r, w) = spawn_mock_node(entry.node.clone(), false, None);
                Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
            })
        });

        // Start completely unpaired (`device_key: None`, `nodes: []`).
        let link = Link::with_opener(LinkConfig::default(), LinkOptions::default(), opener);
        assert!(link.config().device_key.is_none());

        // A cancelled first pairing must leave LinkConfig untouched.
        let cancel_now = CancellationToken::new();
        cancel_now.cancel();
        let cancel_err = link
            .pair_with(
                &make_invite("tower", "inv-cancel"),
                "phone",
                cancel_now,
                |_, _, _, _, _, _| async {
                    panic!("enrol_fn must not run when cancelled beforehand")
                },
            )
            .await
            .unwrap_err();
        assert_eq!(cancel_err.code, ErrorCode::Cancelled);
        assert_eq!(link.config(), LinkConfig::default());

        // A failed first pairing must leave LinkConfig untouched.
        let fail_err = link
            .pair_with(
                &make_invite("tower", "inv-bad"),
                "phone",
                CancellationToken::new(),
                |_, _, _, _, _, _| async {
                    Err(ErrorBody::new(ErrorCode::Denied, "Invite expired."))
                },
            )
            .await
            .unwrap_err();
        assert_eq!(fail_err.code, ErrorCode::Denied);
        assert_eq!(link.config(), LinkConfig::default());

        // First successful pairing generates a fresh device key and adds `tower`.
        let enrolled_tower = link
            .pair_with(
                &make_invite("tower", "inv-1"),
                "phone",
                CancellationToken::new(),
                mock_enrol,
            )
            .await
            .unwrap();
        assert_eq!(enrolled_tower.node, "tower");
        assert_eq!(enrolled_tower.principal, "phone");
        assert_eq!(enrolled_tower.role, "observer");
        assert_eq!(enrolled_tower.device, "phone");

        let first_cfg = link.config();
        let first_key = first_cfg.device_key.clone().unwrap();
        assert!(DeviceKey::from_openssh(&first_key).is_ok());
        assert!(first_cfg.node("tower").is_some());

        // Immediately call `tower` on the same live Link: opener must receive the new device key.
        let hello = link.hello("tower").await.unwrap();
        assert_eq!(hello["node"], json!("tower"));
        assert_eq!(
            seen_keys.lock().unwrap().as_slice(),
            &[Some(first_key.clone())]
        );

        // Pairing a second node must reuse the exact same device key (never replace it).
        let enrolled_pi = link
            .pair_with(
                &make_invite("pi", "inv-2"),
                "phone",
                CancellationToken::new(),
                mock_enrol,
            )
            .await
            .unwrap();
        assert_eq!(enrolled_pi.node, "pi");
        assert_eq!(
            link.config().device_key.as_deref(),
            Some(first_key.as_str())
        );
        assert!(link.config().node("tower").is_some());
        assert!(link.config().node("pi").is_some());

        // Forgetting `tower` drops it while keeping `device_key` and `pi`.
        assert!(link.forget("tower").await);
        assert_eq!(
            link.config().device_key.as_deref(),
            Some(first_key.as_str())
        );
        assert!(link.config().node("tower").is_none());
        assert!(link.config().node("pi").is_some());

        let pi_hello = link.hello("pi").await.unwrap();
        assert_eq!(pi_hello["node"], json!("pi"));

        // An existing invalid device_key is rejected rather than silently overwritten.
        let broken_cfg = LinkConfig {
            device_key: Some("not-a-valid-openssh-key".to_owned()),
            nodes: vec![NodeLink::local("tower", "legion")],
            ..LinkConfig::default()
        };
        let broken_link = Link::new(broken_cfg.clone());
        let bad_key_err = broken_link
            .pair_with(
                &make_invite("pi", "inv-3"),
                "phone",
                CancellationToken::new(),
                mock_enrol,
            )
            .await
            .unwrap_err();
        assert_eq!(bad_key_err.code, ErrorCode::InvalidArgs);
        assert_eq!(broken_link.config(), broken_cfg);

        link.close().await;
    }

    #[cfg(feature = "ssh")]
    #[tokio::test]
    async fn pair_releases_mutation_lock_during_wait_keeps_completed_enrol_and_learns_on_recovery()
    {
        use tokio::sync::Notify;

        use crate::invite::Invite;
        use crate::key::DeviceKey;

        const HOST_KEY_A: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea";
        const HOST_KEY_B: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIC4h9C6W8Z0V1e2yV7J6kN0pT8rW9xY1zA2bC3dE4fG5";

        let make_invite = |node: &str, id: &str| {
            Invite {
                v: 1,
                id: id.to_owned(),
                node: node.to_owned(),
                hosts: vec![format!("{node}.example.net")],
                port: 22,
                user: "me".to_owned(),
                host_keys: vec![HOST_KEY_A.to_owned()],
                key: STANDARD.encode([7u8; 32]),
                principal: "device:phone".to_owned(),
                expires: "2026-11-26T12:00:00Z".to_owned(),
            }
            .encode()
            .unwrap()
        };

        // Custom opener whose `device.endpoint` answers with `tower` and peer `pi`.
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            Box::pin(async move {
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                let (server_r, mut server_w) = tokio::io::split(server);
                let node_name = entry.node.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let resp = if req.method == method::HELLO {
                            Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            )
                        } else if req.method == method::CALL
                            && req.params["tool"] == json!("device.endpoint")
                        {
                            Response::ok(
                                req.id,
                                json!({
                                    "results": {
                                        "tower": {
                                            "ok": {
                                                "node": "tower",
                                                "hosts": ["tower.example.net"],
                                                "port": 22,
                                                "user": "me",
                                                "host_keys": [HOST_KEY_A],
                                            }
                                        },
                                        "pi": {
                                            "ok": {
                                                "node": "pi",
                                                "hosts": ["pi.example.net"],
                                                "port": 22,
                                                "user": "me",
                                                "host_keys": [HOST_KEY_B],
                                            }
                                        }
                                    }
                                }),
                            )
                        } else {
                            Response::ok(req.id, json!({}))
                        };
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let key = DeviceKey::generate().unwrap();
        let initial = LinkConfig {
            device_key: Some(key.to_openssh().unwrap()),
            nodes: vec![NodeLink::ssh(
                "other",
                SshTarget {
                    hosts: vec!["other.example.net".to_owned()],
                    port: 22,
                    user: "me".to_owned(),
                    host_keys: vec![HOST_KEY_B.to_owned()],
                },
                Some("device:phone".to_owned()),
            )],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(initial, LinkOptions::default(), opener);

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let cancel = CancellationToken::new();
        let cancel_c = cancel.clone();
        let link_pair = link.clone();
        let inv = make_invite("tower", "inv-lock");

        let pair_task = tokio::spawn(async move {
            link_pair
                .pair_with_learn(
                    &inv,
                    "phone",
                    cancel_c,
                    move |invite, _, name, _, _, _| async move {
                        entered_c.notify_one();
                        release_c.notified().await;
                        Ok(Enrolled {
                            node: invite.node.clone(),
                            target: invite.target(),
                            principal: invite.principal.clone(),
                            role: "operator".to_owned(),
                            device: name,
                            fleet: BTreeMap::new(),
                            not_synced_to: Vec::new(),
                            sync_command: None,
                            recovered: true,
                        })
                    },
                )
                .await
        });

        entered.notified().await;

        // While pairing waits in `enrol_fn`, `forget("other")` MUST NOT block on `mutation_lock`.
        let forgot = tokio::time::timeout(Duration::from_secs(60), link.forget("other"))
            .await
            .expect("forget must not block behind an in-flight pairing wait");
        assert!(forgot);
        assert!(link.config().node("other").is_none());

        // Cancel fires right as enrolment finishes: confirmed enrolment MUST NOT be discarded,
        // and because `recovered == true`, `learn()` runs immediately and adds `pi`.
        cancel.cancel();
        release.notify_one();
        let (enrolled, learn_report) = pair_task.await.unwrap().unwrap();
        assert_eq!(enrolled.node, "tower");
        assert!(enrolled.recovered);
        let report = learn_report.expect("recovered pairing must run learn()");
        assert_eq!(report.added, vec!["pi".to_owned()]);
        assert!(link.config().node("tower").is_some());
        assert!(link.config().node("pi").is_some());
        assert!(link.config().node("other").is_none());

        link.close().await;
    }

    #[tokio::test]
    async fn rejected_device_key_on_reconnect_maps_to_device_removed_or_unknown() {
        let opens = Arc::new(AtomicUsize::new(0));
        let opens_c = Arc::clone(&opens);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let attempt = opens_c.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if attempt == 0 {
                    // First session works, then drops after one call.
                    let (r, w) = spawn_mock_node(entry.node.clone(), true, None);
                    Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
                } else {
                    // Reconnect sees SSH key auth rejected (key was removed on the node).
                    Err(ErrorBody::new(
                        ErrorCode::Denied,
                        "SSH key authentication for me on tower.example.net:22 was rejected.",
                    )
                    .with_machine(&entry.node)
                    .with_details(json!({
                        "reason": crate::REASON_AUTH_FAILED,
                        "user": "me",
                        "host": "tower.example.net",
                        "port": 22,
                    })))
                }
            })
        });

        let link = Link::with_opener(test_config("tower"), LinkOptions::default(), opener);

        // Initial call works.
        let ok = link
            .call("tower", "sys.info", json!({}), None, |_| {})
            .await
            .unwrap();
        assert_eq!(ok["ok"], json!(true));

        // Wait deterministically for the reader loop to observe EOF from the mock node.
        link.wait_session_dead("tower", "waiting for mock node EOF before reconnect")
            .await;

        // Reconnect fails with `device_removed_or_unknown` and a hint to pair again.
        let err = link
            .call("tower", "sys.info", json!({}), None, |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        assert_eq!(err.machine.as_deref(), Some("tower"));
        let details = err.details.as_ref().unwrap();
        assert_eq!(
            details["reason"],
            json!(crate::REASON_DEVICE_REMOVED_OR_UNKNOWN)
        );
        assert_eq!(details["host"], json!("tower.example.net"));
        assert_eq!(details["port"], json!(22));
        assert_eq!(details["user"], json!("me"));
        let hint = err.hint.as_deref().unwrap().to_ascii_lowercase();
        assert!(hint.contains("pair"), "expected pair hint, got: {hint}");

        // Non-auth errors such as host_key_mismatch are preserved untouched.
        let mismatch_opener: SessionOpener = Arc::new(|entry, _, _| {
            Box::pin(async move {
                Err(ErrorBody::new(ErrorCode::Denied, "Host key mismatch.")
                    .with_machine(&entry.node)
                    .with_details(json!({
                        "reason": crate::REASON_HOST_KEY_MISMATCH,
                        "host": "tower.example.net",
                        "port": 22,
                    })))
            })
        });
        let mismatch_link = Link::with_opener(
            test_config("tower"),
            LinkOptions::default(),
            mismatch_opener,
        );
        let mismatch = mismatch_link.hello("tower").await.unwrap_err();
        assert_eq!(mismatch.code, ErrorCode::Denied);
        assert_eq!(
            mismatch.details.as_ref().unwrap()["reason"],
            json!(crate::REASON_HOST_KEY_MISMATCH)
        );

        link.close().await;
    }

    #[tokio::test]
    async fn open_and_not_written_errors_mark_details_sent_false_but_in_flight_and_remote_do_not() {
        // 1. Session open failure marks `details.sent = false` while keeping existing details.
        let open_fail_opener: SessionOpener = Arc::new(|entry, _, _| {
            Box::pin(async move {
                Err(
                    ErrorBody::new(ErrorCode::Unreachable, "Connection refused.")
                        .with_machine(&entry.node)
                        .with_details(json!({ "reason": crate::REASON_UNREACHABLE })),
                )
            })
        });
        let open_fail_link = Link::with_opener(
            test_config("tower"),
            LinkOptions::default(),
            open_fail_opener,
        );
        let err = open_fail_link
            .call("tower", "sys.info", json!({}), None, |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        assert_eq!(
            err.details.as_ref().unwrap()[crate::DETAIL_SENT],
            json!(false)
        );
        assert_eq!(
            err.details.as_ref().unwrap()["reason"],
            json!(crate::REASON_UNREACHABLE)
        );

        // 2. Call lost in flight (server receives request then drops connection) does NOT set `sent: false`.
        let lost_opener: SessionOpener = Arc::new(|entry, _, cancel| {
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let reply = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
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
                            let mut out = serde_json::to_string(&reply).unwrap();
                            out.push('\n');
                            server_w.write_all(out.as_bytes()).await.unwrap();
                            server_w.flush().await.unwrap();
                        } else if req.method == method::CALL {
                            // Request arrived on the server; drop pipe before answering.
                            drop(server_w);
                            break;
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });
        let lost_link =
            Link::with_opener(test_config("tower"), LinkOptions::default(), lost_opener);
        let lost_err = lost_link
            .call("tower", "power.reboot", json!({}), None, |_| {})
            .await
            .unwrap_err();
        assert_eq!(lost_err.code, ErrorCode::Unreachable);
        assert_ne!(
            lost_err
                .details
                .as_ref()
                .and_then(|d| d.get(crate::DETAIL_SENT)),
            Some(&json!(false)),
            "in-flight failure must never claim sent=false"
        );

        // 3. Remote timeout returned from the node does NOT set `sent: false`.
        let remote_timeout_opener: SessionOpener = Arc::new(|entry, _, cancel| {
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let reply = if req.method == method::HELLO {
                            Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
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
                            )
                        } else {
                            Response::error(
                                req.id,
                                legion_proto::RpcError::new(
                                    legion_proto::TOOL_ERROR,
                                    ErrorBody::new(ErrorCode::Timeout, "Tool timed out on node.")
                                        .with_machine(&node_name),
                                ),
                            )
                        };
                        let mut out = serde_json::to_string(&reply).unwrap();
                        out.push('\n');
                        server_w.write_all(out.as_bytes()).await.unwrap();
                        server_w.flush().await.unwrap();
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });
        let timeout_link = Link::with_opener(
            test_config("tower"),
            LinkOptions::default(),
            remote_timeout_opener,
        );
        let remote_err = timeout_link
            .call("tower", "exec.run", json!({}), None, |_| {})
            .await
            .unwrap_err();
        assert_eq!(remote_err.code, ErrorCode::Timeout);
        assert_ne!(
            remote_err
                .details
                .as_ref()
                .and_then(|d| d.get(crate::DETAIL_SENT)),
            Some(&json!(false)),
            "remote tool timeout must never claim sent=false"
        );

        // 4. NotWritten on retry session marks `details.sent = false`.
        let not_written_opener: SessionOpener = Arc::new(|entry, _, cancel| {
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                let ready = Arc::new(Notify::new());
                let ready_tx = Arc::clone(&ready);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    if let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let reply = Response::ok(
                            req.id,
                            serde_json::to_value(HelloResult {
                                node: node_name.clone(),
                                node_explicit: None,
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
                        let mut out = serde_json::to_string(&reply).unwrap();
                        out.push('\n');
                        server_w.write_all(out.as_bytes()).await.unwrap();
                        server_w.flush().await.unwrap();
                        ready_tx.notified().await;
                        // Close both halves so the client session dies before writing the call.
                        drop(server_w);
                        drop(lines);
                    }
                });
                let session = Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await?;
                ready.notify_one();
                let dead_deadline = Instant::now() + Duration::from_secs(10);
                while session.is_alive() {
                    assert!(
                        Instant::now() < dead_deadline,
                        "timed out waiting for test session reader loop to observe server EOF"
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok(session)
            })
        });
        let not_written_link = Link::with_opener(
            test_config("tower"),
            LinkOptions::default(),
            not_written_opener,
        );
        let nw_err = not_written_link
            .call("tower", "sys.info", json!({}), None, |_| {})
            .await
            .unwrap_err();
        assert_eq!(nw_err.code, ErrorCode::Unreachable);
        assert_eq!(
            nw_err.details.as_ref().unwrap()[crate::DETAIL_SENT],
            json!(false)
        );

        open_fail_link.close().await;
        lost_link.close().await;
        timeout_link.close().await;
        not_written_link.close().await;
    }

    #[cfg(feature = "ssh")]
    #[tokio::test]
    async fn set_device_key_stores_validated_key_and_rejects_replacement() {
        let link = Link::new(LinkConfig::default());
        let key1 = crate::key::DeviceKey::generate()
            .unwrap()
            .to_openssh()
            .unwrap();
        let key2 = crate::key::DeviceKey::generate()
            .unwrap()
            .to_openssh()
            .unwrap();

        link.set_device_key(key1.clone()).unwrap();
        assert_eq!(link.config().device_key.as_deref(), Some(key1.as_str()));

        // Re-setting the identical key is idempotent.
        link.set_device_key(key1.clone()).unwrap();

        // Replacing with a different key is refused.
        let err = link.set_device_key(key2).unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);

        // Invalid PEM is refused.
        let bad_link = Link::new(LinkConfig::default());
        let bad_err = bad_link.set_device_key("not a key".to_owned()).unwrap_err();
        assert_eq!(bad_err.code, ErrorCode::InvalidArgs);
    }

    fn test_host_key(seed: u8) -> String {
        #[cfg(feature = "ssh")]
        {
            crate::key::DeviceKey::from_seed([seed; 32])
                .public_key_line("host")
                .unwrap()
        }
        #[cfg(not(feature = "ssh"))]
        {
            use base64::Engine;
            use base64::engine::general_purpose::STANDARD;
            let mut blob = Vec::new();
            blob.extend_from_slice(&(11u32).to_be_bytes());
            blob.extend_from_slice(b"ssh-ed25519");
            blob.extend_from_slice(&(32u32).to_be_bytes());
            blob.extend_from_slice(&[seed; 32]);
            format!("ssh-ed25519 {}", STANDARD.encode(blob))
        }
    }

    fn spawn_endpoint_responder(
        node: String,
        responses: Arc<Mutex<Vec<Value>>>,
    ) -> (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);
        tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Request = serde_json::from_str(&line).unwrap();
                let resp = if req.method == method::HELLO {
                    Response::ok(
                        req.id,
                        serde_json::to_value(HelloResult {
                            node: node.clone(),
                            node_explicit: None,
                            node_id: None,
                            version: "0.1.0".into(),
                            build: None,
                            protocol: PROTOCOL,
                            os: "linux".into(),
                            arch: "x86_64".into(),
                            systems: vec![],
                            system: None,
                            boot_id: None,
                        })
                        .unwrap(),
                    )
                } else if req.method == method::CALL
                    && req.params.get("tool").and_then(Value::as_str) == Some("device.endpoint")
                {
                    assert_eq!(req.params.get("on"), Some(&json!("all")));
                    let next = responses.lock().unwrap().remove(0);
                    Response::ok(req.id, next)
                } else {
                    Response::ok(req.id, json!({ "ok": true, "node": node }))
                };
                let _ = server_w
                    .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
                    .await;
                let _ = server_w.flush().await;
            }
        });
        (client_r, client_w)
    }

    fn endpoint_target(seed: u8) -> SshTarget {
        SshTarget {
            hosts: vec![format!("192.0.2.{seed}")],
            port: 22,
            user: "me".to_owned(),
            host_keys: vec![test_host_key(seed)],
        }
    }

    /// A sealed session completing for `pi` ends what unsealed relays left for it (the unsynced
    /// backoff and a relayed route), and late reports from calls planned before it leave neither
    /// behind.
    #[tokio::test]
    async fn a_completed_sealed_session_ends_the_unsealed_route_state() {
        let opener: SessionOpener = Arc::new(|entry, _, _| {
            Box::pin(async move {
                Err(
                    ErrorBody::new(ErrorCode::Unreachable, "Not reachable in this test.")
                        .with_machine(&entry.node),
                )
            })
        });
        let mut cfg = LinkConfig::default();
        cfg.upsert_node(NodeLink::ssh("tower", endpoint_target(10), None));
        cfg.upsert_node(NodeLink::learned("pi", endpoint_target(12), None, "tower"));
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);
        let relayed = MachineRouteStatus::Relay {
            via: "tower".to_owned(),
        };

        link.record_unsealed_route("pi", relayed.clone());
        assert_eq!(link.route_status().get("pi"), Some(&relayed));
        link.mark_unsynced("pi");
        assert!(matches!(
            link.route_status().get("pi"),
            Some(MachineRouteStatus::NotSyncedYet { .. })
        ));

        link.mark_node_sealed("pi");
        assert_eq!(
            link.route_status().get("pi"),
            Some(&MachineRouteStatus::Direct)
        );

        link.mark_unsynced("pi");
        link.record_unsealed_route("pi", relayed);
        assert_eq!(
            link.route_status().get("pi"),
            Some(&MachineRouteStatus::Direct)
        );
    }

    /// The cause behind a `seal_required` only picks its wording and `details.cause` from a fixed
    /// set, whatever it says; the refusal names the target and is this device's own.
    #[test]
    fn a_seal_required_cause_comes_from_a_fixed_set() {
        for (reason, expected) in [
            (Some("relay_too_old"), "relay_too_old"),
            (Some("target_too_old"), "target_too_old"),
            (Some("own_sshd_unreachable"), "unsupported"),
            (Some("forged words"), "unsupported"),
            (None, "unsupported"),
        ] {
            let mut cause =
                ErrorBody::new(ErrorCode::Unsupported, "Forged message.").with_machine("laptop");
            if let Some(reason) = reason {
                cause = cause.with_details(json!({ "reason": reason }));
            }
            let err = seal_required_error("studio", "tower", cause, None);
            let details = err.details.clone().unwrap_or_default();
            assert_eq!(details["cause"], json!(expected), "{reason:?}");
            assert_eq!(details["relay"], json!("tower"), "{reason:?}");
            assert_eq!(err.machine.as_deref(), Some("studio"), "{reason:?}");
            assert!(!err.message.contains("Forged"), "{err:?}");
            assert!(crate::relay_gate::is_local_seal_refusal(&err), "{err:?}");
        }
    }

    /// A relay whose `legion stream` greets with the tunnel capabilities and answers every tunnel
    /// request with `reply` as its error.
    #[cfg(feature = "ssh")]
    struct TunnelReplyOpener {
        reply: Value,
    }

    #[cfg(feature = "ssh")]
    impl crate::content::StreamOpener for TunnelReplyOpener {
        fn open_stream(
            &self,
            _cancel: CancellationToken,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<crate::content::RawStream, StreamOpenError>> + Send + '_,
            >,
        > {
            let reply = self.reply.clone();
            Box::pin(async move {
                let (client_read, mut server_write) = tokio::io::duplex(4096);
                let (server_read, client_write) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    let greeting = json!({
                        "protocol": 1,
                        "capabilities": [CAP_STREAM_RELAY, CAP_STREAM_RELAY_TUNNEL],
                    });
                    let _ = server_write
                        .write_all(format!("{greeting}\n").as_bytes())
                        .await;
                    let mut line = String::new();
                    let _ = BufReader::new(server_read).read_line(&mut line).await;
                    let _ = server_write
                        .write_all(format!("{}\n", json!({ "error": reply })).as_bytes())
                        .await;
                });
                Ok(crate::content::RawStream {
                    reader: Box::new(client_read),
                    writer: Box::new(client_write),
                    stderr: None,
                    cancel: CancellationToken::new(),
                    park: None,
                    guard: None,
                })
            })
        }
    }

    #[cfg(feature = "ssh")]
    struct TunnelReplyTransport(Arc<dyn crate::content::StreamOpener>);

    #[cfg(feature = "ssh")]
    impl crate::session::TransportHandle for TunnelReplyTransport {
        fn collect_exit_info(
            &mut self,
            _wait_limit: Duration,
        ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
            Box::pin(async { (Some(0), String::new()) })
        }
        fn close(self: Box<Self>, _grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }
        fn stream_opener(&self) -> Option<Arc<dyn crate::content::StreamOpener>> {
            Some(Arc::clone(&self.0))
        }
    }

    /// Reopens a content stream to `pi` (learned from `tower`, ratcheted when `sealed`) with no
    /// direct route: `tower` and then `nas` answer its tunnel request with their `replies`.
    /// `seal_on_direct` engages `pi`'s ratchet while its direct route is tried.
    #[cfg(feature = "ssh")]
    async fn reopen_through(
        sealed: bool,
        seal_on_direct: bool,
        tower: Value,
        nas: Value,
    ) -> ErrorBody {
        let link_cell: Arc<std::sync::OnceLock<Link>> = Arc::new(std::sync::OnceLock::new());
        let opener_cell = Arc::clone(&link_cell);
        let replies = Arc::new(BTreeMap::from([("tower", tower), ("nas", nas)]));
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let link_cell = Arc::clone(&opener_cell);
            let replies = Arc::clone(&replies);
            Box::pin(async move {
                if let Some(reply) = replies.get(entry.node.as_str()) {
                    let (r, w) = spawn_endpoint_responder(
                        entry.node.clone(),
                        Arc::new(Mutex::new(Vec::new())),
                    );
                    let transport = TunnelReplyTransport(Arc::new(TunnelReplyOpener {
                        reply: reply.clone(),
                    }));
                    return Session::open_transport(
                        r,
                        w,
                        Box::new(transport),
                        &entry.node,
                        None,
                        Duration::from_secs(5),
                        cancel,
                    )
                    .await
                    .map_err(|e| e.into_error());
                }
                if seal_on_direct && let Some(link) = link_cell.get() {
                    let mut pi = link.config().node("pi").unwrap().clone();
                    pi.sealed = true;
                    link.upsert_node(pi);
                }
                Err(mark_not_sent(
                    ErrorBody::new(ErrorCode::Unreachable, "No direct route.").with_machine("pi"),
                ))
            })
        });
        let key = crate::key::DeviceKey::generate().unwrap();
        let mut cfg = LinkConfig {
            device_key: Some(key.to_openssh().unwrap()),
            ..LinkConfig::default()
        };
        cfg.upsert_node(NodeLink::ssh("tower", endpoint_target(10), None));
        cfg.upsert_node(NodeLink::ssh("nas", endpoint_target(11), None));
        let mut pi = NodeLink::learned("pi", endpoint_target(12), None, "tower");
        pi.sealed = sealed;
        cfg.upsert_node(pi);
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);
        let _ = link_cell.set(link.clone());
        let err = match link
            .open_stream_for_routed_machine(
                "pi",
                &ContentRoutePolicy::Any,
                CancellationToken::new(),
            )
            .await
        {
            Ok(_) => panic!("no route to pi should open"),
            Err(StreamOpenError::Failed(err) | StreamOpenError::ChannelRefused(err)) => err,
            Err(StreamOpenError::DeadSession(err)) => panic!("unexpected dead session: {err:?}"),
        };
        link.close().await;
        err
    }

    /// A target that does not answer as the machine pinned here, through a relay's sealed tunnel,
    /// ends routing, and the error says which relay the path went through.
    #[cfg(feature = "ssh")]
    #[test]
    fn a_target_identity_failure_names_the_relay_it_came_through() {
        let mismatch = ErrorBody::new(ErrorCode::Denied, "Host key changed.")
            .with_machine("pi")
            .with_details(json!({ "reason": crate::REASON_HOST_KEY_MISMATCH }));
        let SealOpenError::TargetIdentityFailed(err) = target_identity_failed(mismatch, "tower")
        else {
            panic!("a host key mismatch must end routing");
        };
        let details = err.details.unwrap();
        assert_eq!(details["reason"], json!(crate::REASON_HOST_KEY_MISMATCH));
        assert_eq!(details["relay"], json!("tower"));
        assert_eq!(details[crate::DETAIL_SENT], json!(false));
        assert_eq!(err.machine.as_deref(), Some("pi"));
    }

    /// The content reopen router weighs its errors the way the other routers do: the ratchet is
    /// read live, the target's own refusal outranks a later relay's `unreachable`, the direct
    /// route's failure outranks a relay's, and a `seal_required` carries the direct route's error,
    /// never a relay's.
    #[cfg(feature = "ssh")]
    #[tokio::test]
    async fn the_content_reopen_router_weighs_errors_like_the_other_routers() {
        let unreachable = json!({ "code": "unreachable", "message": "Down." });
        let own_sshd = json!({
            "code": "unreachable",
            "message": "Own sshd.",
            "details": { "reason": crate::REASON_OWN_SSHD_UNREACHABLE },
        });
        let too_old = json!({
            "code": "unsupported",
            "message": "Old.",
            "details": { "reason": crate::REASON_RELAY_TOO_OLD },
        });
        let denied = json!({ "code": "denied", "message": "No." });

        // A ratcheted target that could not reach its own sshd through `tower` says so, though
        // `nas` then fails plainly.
        let err = reopen_through(true, false, own_sshd, unreachable.clone()).await;
        assert_eq!(err.code, ErrorCode::Unreachable, "{err:?}");
        assert!(err.message.contains("its own SSH server"), "{err:?}");
        assert_eq!(
            err.details.as_ref().unwrap()["relay"],
            json!("tower"),
            "{err:?}"
        );

        // `seal_required` names the relay that could not seal, and the direct route's error.
        let err = reopen_through(true, false, too_old, unreachable.clone()).await;
        assert!(crate::relay_gate::is_local_seal_refusal(&err), "{err:?}");
        let details = err.details.clone().unwrap();
        assert_eq!(
            details["cause"],
            json!(crate::REASON_RELAY_TOO_OLD),
            "{err:?}"
        );
        assert_eq!(details["relay"], json!("tower"), "{err:?}");
        assert_eq!(
            details["direct_error"]["message"],
            json!("No direct route."),
            "{err:?}"
        );
        assert_eq!(
            details["direct_error"]["details"].get("relay"),
            None,
            "{err:?}"
        );

        // Before the ratchet, the direct route's failure is the answer, as with a call, never a
        // relay's that came after it.
        let err = reopen_through(false, false, denied.clone(), unreachable.clone()).await;
        assert_eq!(err.message, "No direct route.", "{err:?}");
        assert_eq!(err.details.as_ref().unwrap().get("relay"), None, "{err:?}");

        // The ratchet engages while the reopen runs: a relay's refusal then leaves no route, and
        // the answer is `seal_required`, not a relay's own failure.
        let err = reopen_through(false, true, denied, unreachable).await;
        assert!(crate::relay_gate::is_local_seal_refusal(&err), "{err:?}");
        assert_eq!(
            err.details.as_ref().unwrap()["relay"],
            json!("tower"),
            "{err:?}"
        );
    }

    /// `pi`, learned from `tower` and ratcheted, is dropped when `tower` is forgotten; whether
    /// `hub` teaches it again or it is configured some other way, it comes back ratcheted.
    #[tokio::test]
    async fn forgetting_an_introducer_keeps_its_machines_ratchets() {
        let pi = endpoint_target(12);
        let replies = Arc::new(Mutex::new(vec![json!({
            "results": {
                "pi": {
                    "ok": {
                        "node": "pi",
                        "hosts": pi.hosts.clone(),
                        "port": 22,
                        "user": "me",
                        "host_keys": pi.host_keys.clone(),
                    }
                }
            }
        })]));
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let replies = Arc::clone(&replies);
            Box::pin(async move {
                let (r, w) = spawn_endpoint_responder(entry.node.clone(), replies);
                Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
            })
        });
        let mut cfg = LinkConfig {
            device_key: Some("dummy-key".to_owned()),
            ..LinkConfig::default()
        };
        cfg.upsert_node(NodeLink::ssh("tower", endpoint_target(10), None));
        cfg.upsert_node(NodeLink::ssh("hub", endpoint_target(11), None));
        let mut learned = NodeLink::learned("pi", pi.clone(), None, "tower");
        learned.sealed = true;
        cfg.upsert_node(learned);
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);

        assert!(link.forget("tower").await);
        assert!(link.config().node("pi").is_none());
        assert_eq!(
            link.config().ratchet_memory,
            vec![RatchetMemory {
                node: "pi".to_owned(),
                host_keys: canonical_host_keys(&pi.host_keys).into_iter().collect(),
            }]
        );

        let report = link.learn_from("hub").await.unwrap();
        assert_eq!(report.added, vec!["pi".to_owned()]);
        let cfg = link.config();
        let relearned = cfg.node("pi").unwrap();
        assert_eq!(relearned.learned_from.as_deref(), Some("hub"));
        assert!(relearned.sealed, "re-learning must keep the ratchet");
        assert!(cfg.ratchet_memory.is_empty());
        link.close().await;
    }

    #[test]
    fn the_ratchet_memory_matches_by_name_or_host_key_and_ends_with_the_machine() {
        let mut cfg = LinkConfig::default();
        cfg.upsert_node(NodeLink::ssh("tower", endpoint_target(10), None));
        let mut pi = NodeLink::learned("pi", endpoint_target(12), None, "tower");
        pi.sealed = true;
        cfg.upsert_node(pi);
        let unsealed = NodeLink::learned("nas", endpoint_target(13), None, "tower");
        cfg.upsert_node(unsealed);

        cfg.forget_node("tower");
        assert_eq!(
            cfg.ratchet_memory.len(),
            1,
            "only ratcheted machines are remembered"
        );

        // The same keys under another name are the same machine.
        let mut renamed = NodeLink::learned("berry", endpoint_target(12), None, "hub");
        renamed.target.as_mut().unwrap().hosts = vec!["192.0.2.99".to_owned()];
        cfg.upsert_node(renamed);
        assert!(cfg.node("berry").unwrap().sealed);
        assert!(cfg.ratchet_memory.is_empty());

        // The same name with other keys is still that machine.
        cfg.upsert_node(NodeLink::ssh("hub", endpoint_target(11), None));
        let mut pi = NodeLink::learned("pi", endpoint_target(14), None, "hub");
        pi.sealed = true;
        cfg.upsert_node(pi);
        cfg.forget_node("hub");
        cfg.upsert_node(NodeLink::learned("pi", endpoint_target(15), None, "tower"));
        assert!(cfg.node("pi").unwrap().sealed);

        // Forgetting the machine itself forgets its ratchet.
        cfg.forget_node("pi");
        assert!(cfg.ratchet_memory.iter().all(|m| m.node != "pi"));
        cfg.clear_forgotten("pi");
        cfg.upsert_node(NodeLink::learned("pi", endpoint_target(15), None, "tower"));
        assert!(!cfg.node("pi").unwrap().sealed);
    }

    /// `pi`'s key line with `comment` in place of its own, or with none.
    fn host_key_with_comment(seed: u8, comment: Option<&str>) -> String {
        let line = test_host_key(seed);
        let mut parts = line.split_whitespace();
        let (algo, blob) = (parts.next().unwrap(), parts.next().unwrap());
        comment.map_or_else(
            || format!("{algo} {blob}"),
            |c| format!("{algo} {blob} {c}"),
        )
    }

    /// A remembered machine taught again under another name keeps its ratchet though its key
    /// line comes back with another comment or none: only the algorithm and key say which key
    /// it is.
    #[tokio::test]
    async fn the_ratchet_memory_knows_a_host_key_whatever_its_comment() {
        let mut pi = endpoint_target(12);
        pi.host_keys = vec![host_key_with_comment(12, Some("root@pi"))];
        let taught = host_key_with_comment(12, Some("me@pi"));
        let replies = Arc::new(Mutex::new(vec![json!({
            "results": {
                "berry": {
                    "ok": {
                        "node": "berry",
                        "hosts": pi.hosts.clone(),
                        "port": 22,
                        "user": "me",
                        "host_keys": [taught],
                    }
                }
            }
        })]));
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let replies = Arc::clone(&replies);
            Box::pin(async move {
                let (r, w) = spawn_endpoint_responder(entry.node.clone(), replies);
                Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
            })
        });
        let mut cfg = LinkConfig {
            device_key: Some("dummy-key".to_owned()),
            ..LinkConfig::default()
        };
        cfg.upsert_node(NodeLink::ssh("tower", endpoint_target(10), None));
        cfg.upsert_node(NodeLink::ssh("hub", endpoint_target(11), None));
        let mut learned = NodeLink::learned("pi", pi.clone(), None, "tower");
        learned.sealed = true;
        cfg.upsert_node(learned);
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);

        assert!(link.forget("tower").await);
        let report = link.learn_from("hub").await.unwrap();
        assert_eq!(report.added, vec!["berry".to_owned()]);
        let cfg = link.config();
        assert!(
            cfg.node("berry").unwrap().sealed,
            "the same key with another comment must keep the ratchet"
        );
        assert!(cfg.ratchet_memory.is_empty());
        link.close().await;

        // The same through `upsert_node`, with no comment at all.
        let mut cfg = LinkConfig::default();
        cfg.upsert_node(NodeLink::ssh("tower", endpoint_target(10), None));
        let mut learned = NodeLink::learned("pi", pi.clone(), None, "tower");
        learned.sealed = true;
        cfg.upsert_node(learned);
        cfg.forget_node("tower");
        let mut bare = endpoint_target(12);
        bare.host_keys = vec![host_key_with_comment(12, None)];
        cfg.upsert_node(NodeLink::learned("berry", bare, None, "hub"));
        assert!(cfg.node("berry").unwrap().sealed);
    }

    /// A record saved before keys were stored without comments still matches the machine.
    #[test]
    fn a_ratchet_record_saved_with_whole_key_lines_still_matches() {
        let mut cfg = LinkConfig {
            ratchet_memory: vec![RatchetMemory {
                node: "pi".to_owned(),
                host_keys: vec![host_key_with_comment(12, Some("root@pi"))],
            }],
            ..LinkConfig::default()
        };
        let mut taught = endpoint_target(12);
        taught.host_keys = vec![host_key_with_comment(12, Some("me@pi"))];
        cfg.upsert_node(NodeLink::learned("berry", taught, None, "hub"));
        assert!(cfg.node("berry").unwrap().sealed);
        assert!(cfg.ratchet_memory.is_empty());
    }

    /// A local entry (no SSH target) is never ratcheted, so it neither takes on a remembered
    /// ratchet nor spends the record that the machine of that name needs when it comes back.
    #[test]
    fn a_local_entry_leaves_the_ratchet_memory_alone() {
        let mut cfg = LinkConfig::default();
        cfg.upsert_node(NodeLink::ssh("tower", endpoint_target(10), None));
        let mut pi = NodeLink::learned("pi", endpoint_target(12), None, "tower");
        pi.sealed = true;
        cfg.upsert_node(pi);
        cfg.forget_node("tower");
        assert_eq!(cfg.ratchet_memory.len(), 1);

        cfg.upsert_node(NodeLink::local("pi", "/usr/bin/legion"));
        assert!(!cfg.node("pi").unwrap().sealed);
        assert_eq!(cfg.ratchet_memory.len(), 1);

        cfg.upsert_node(NodeLink::learned("pi", endpoint_target(12), None, "hub"));
        assert!(cfg.node("pi").unwrap().sealed);
        assert!(cfg.ratchet_memory.is_empty());
    }

    #[test]
    fn the_ratchet_memory_stays_bounded() {
        let mut cfg = LinkConfig::default();
        for round in 0..(MAX_CONFIGURED_NODES + 5) {
            let mut entry = NodeLink::learned(
                format!("m{round}"),
                endpoint_target((round % 200) as u8),
                None,
                "tower",
            );
            entry.sealed = true;
            cfg.nodes.push(entry);
            cfg.forget_node("tower");
        }
        assert_eq!(cfg.ratchet_memory.len(), MAX_CONFIGURED_NODES);
        assert_eq!(
            cfg.ratchet_memory.last().map(|m| m.node.as_str()),
            Some(format!("m{}", MAX_CONFIGURED_NODES + 4).as_str())
        );
    }

    #[tokio::test]
    async fn learn_validates_introducer_preserves_paired_pins_and_flags_identity_changes() {
        let key_a = test_host_key(1);
        let key_b1 = test_host_key(2);
        let key_b2 = test_host_key(3);
        let replies = Arc::new(Mutex::new(vec![
            // First learn: introduces `pi`, includes `tower` (paired), rejects mismatched `spoof`,
            // and marks `nas` unreachable.
            json!({
                "results": {
                    "tower": {
                        "ok": {
                            "node": "tower",
                            "hosts": ["other.example.net"],
                            "port": 2222,
                            "user": "someone",
                            "host_keys": [key_a.clone()]
                        }
                    },
                    "pi": {
                        "ok": {
                            "node": "pi",
                            "hosts": ["pi.example.net", "100.64.0.9"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_b1.clone()]
                        }
                    },
                    "spoof": {
                        "ok": {
                            "node": "other-name",
                            "hosts": ["spoof.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_b1.clone()]
                        }
                    },
                    "nas": {
                        "error": {
                            "code": "unreachable",
                            "message": "nas is off"
                        }
                    }
                }
            }),
            // Second learn: `pi` reports a new host key (`key_b2`) and `tower` also reports a new
            // host key (`key_b2`). Neither pin may be silently overwritten.
            json!({
                "results": {
                    "tower": {
                        "ok": {
                            "node": "tower",
                            "hosts": ["tower.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_b2.clone()]
                        }
                    },
                    "pi": {
                        "ok": {
                            "node": "pi",
                            "hosts": ["pi.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_b2.clone()]
                        }
                    }
                }
            }),
        ]));

        let replies_c = Arc::clone(&replies);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let replies_c = Arc::clone(&replies_c);
            Box::pin(async move {
                let (r, w) = spawn_endpoint_responder(entry.node.clone(), replies_c);
                Session::open_io(r, w, &entry.node, None, Duration::from_secs(5), cancel).await
            })
        });

        let tower_target = SshTarget {
            hosts: vec!["tower.example.net".to_owned()],
            port: 22,
            user: "me".to_owned(),
            host_keys: vec![key_a.clone()],
        };
        let initial_cfg = LinkConfig {
            device_key: Some("dummy-key".to_owned()),
            nodes: vec![NodeLink::ssh(
                "tower",
                tower_target.clone(),
                Some("device:phone".to_owned()),
            )],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(initial_cfg, LinkOptions::default(), opener);

        // 1. First learn adds `pi`, rejects `spoof`, notes `nas` unreachable, and never overwrites
        //    directly paired `tower`'s target.
        let r1 = link.learn().await.unwrap();
        assert_eq!(r1.introducer, "tower");
        assert_eq!(r1.added, vec!["pi".to_owned()]);
        assert!(r1.identity_changed.is_empty());
        assert_eq!(r1.rejected, vec!["spoof".to_owned()]);
        assert_eq!(r1.unreachable, vec!["nas".to_owned()]);

        let cfg1 = link.config();
        let tower1 = cfg1.node("tower").unwrap();
        assert_eq!(tower1.origin, NodeOrigin::Paired);
        assert_eq!(tower1.target.as_ref(), Some(&tower_target));
        assert!(tower1.identity_changed.is_none());

        let pi1 = cfg1.node("pi").unwrap();
        assert_eq!(pi1.origin, NodeOrigin::Learned);
        assert_eq!(pi1.learned_from.as_deref(), Some("tower"));
        assert_eq!(pi1.principal, None);
        assert_eq!(pi1.target.as_ref().unwrap().host_keys, vec![key_b1.clone()]);
        assert!(cfg1.node("spoof").is_none());

        // 2. Second learn reports changed host keys for both `tower` and `pi`: old pins stay in
        //    place and both entries are flagged `identity_changed`.
        let r2 = link.learn().await.unwrap();
        assert_eq!(
            r2.identity_changed,
            vec!["pi".to_owned(), "tower".to_owned()]
        );

        let cfg2 = link.config();
        let pi2 = cfg2.node("pi").unwrap();
        assert_eq!(pi2.target.as_ref().unwrap().host_keys, vec![key_b1.clone()]);
        assert_eq!(
            pi2.identity_changed.as_ref().unwrap().target.host_keys,
            vec![key_b2.clone()]
        );
        assert_eq!(pi2.identity_changed.as_ref().unwrap().reported_by, "tower");

        let tower2 = cfg2.node("tower").unwrap();
        assert_eq!(
            tower2.target.as_ref().unwrap().host_keys,
            vec![key_a.clone()]
        );
        assert_eq!(
            tower2.identity_changed.as_ref().unwrap().target.host_keys,
            vec![key_b2.clone()]
        );

        // 3. Serializable config round-trips origin, learned_from, and identity_changed cleanly.
        let encoded = serde_json::to_string(&cfg2).unwrap();
        let decoded: LinkConfig = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, cfg2);

        // 4. Directly paired `tower` cannot accept a learned identity change (informational only).
        let fp_b2 = public_key_fingerprint(&key_b2).unwrap();
        let paired_accept = link
            .accept_identity_change("tower", std::slice::from_ref(&fp_b2))
            .unwrap_err();
        assert_eq!(paired_accept.code, ErrorCode::Denied);
        assert!(
            link.dismiss_identity_change("tower")
                .unwrap()
                .identity_changed
                .is_none()
        );

        // 5. Wrong fingerprint is refused; matching fingerprint promotes new pins and clears flag.
        let wrong_accept = link
            .accept_identity_change("pi", &["SHA256:wrong".to_owned()])
            .unwrap_err();
        assert_eq!(wrong_accept.code, ErrorCode::Conflict);

        let accepted = link
            .accept_identity_change("pi", std::slice::from_ref(&fp_b2))
            .unwrap();
        assert_eq!(
            accepted.target.as_ref().unwrap().host_keys,
            vec![key_b2.clone()]
        );
        assert!(accepted.identity_changed.is_none());
        assert_eq!(
            link.config()
                .node("pi")
                .unwrap()
                .target
                .as_ref()
                .unwrap()
                .host_keys,
            vec![key_b2]
        );

        // Accepting again when no change is pending returns InvalidArgs.
        let again = link
            .accept_identity_change("pi", std::slice::from_ref(&fp_b2))
            .unwrap_err();
        assert_eq!(again.code, ErrorCode::InvalidArgs);

        link.close().await;
    }

    #[tokio::test]
    async fn call_machine_routes_direct_relays_on_unsent_and_handles_learned_unsynced_and_revocation()
     {
        #[derive(Clone, Copy)]
        enum Mode {
            Ok,
            Unreachable,
            AuthFailed,
            HostKeyMismatch,
            DropInFlight,
            RemoteToolError,
        }

        let modes: Arc<Mutex<HashMap<String, Mode>>> = Arc::new(Mutex::new(HashMap::from([
            ("tower".to_owned(), Mode::Ok),
            ("pi".to_owned(), Mode::Ok),
        ])));
        let opens: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        type SeenCalls = Arc<Mutex<Vec<(String, Option<Value>)>>>;
        let seen_relays: SeenCalls = Arc::new(Mutex::new(Vec::new()));

        let modes_c = Arc::clone(&modes);
        let opens_c = Arc::clone(&opens);
        let relays_c = Arc::clone(&seen_relays);

        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let mode = *modes_c
                .lock()
                .unwrap()
                .get(&entry.node)
                .unwrap_or(&Mode::Ok);
            *opens_c
                .lock()
                .unwrap()
                .entry(entry.node.clone())
                .or_insert(0) += 1;
            let relays_c = Arc::clone(&relays_c);
            Box::pin(async move {
                match mode {
                    Mode::Unreachable => {
                        return Err(ErrorBody::new(
                            ErrorCode::Unreachable,
                            format!("{} is offline", entry.node),
                        )
                        .with_machine(&entry.node));
                    }
                    Mode::AuthFailed => {
                        return Err(ErrorBody::new(
                            ErrorCode::Denied,
                            format!("SSH auth rejected on {}", entry.node),
                        )
                        .with_machine(&entry.node)
                        .with_details(json!({ "reason": crate::REASON_AUTH_FAILED })));
                    }
                    Mode::HostKeyMismatch => {
                        return Err(ErrorBody::new(
                            ErrorCode::Denied,
                            format!("Host key mismatch on {}", entry.node),
                        )
                        .with_machine(&entry.node)
                        .with_details(json!({ "reason": crate::REASON_HOST_KEY_MISMATCH })));
                    }
                    Mode::Ok | Mode::DropInFlight | Mode::RemoteToolError => {}
                }

                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                let (server_r, mut server_w) = tokio::io::split(server);
                let node_name = entry.node.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let resp = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        } else if req.method == method::CALL {
                            let on_val = req.params.get("on").cloned();
                            relays_c
                                .lock()
                                .unwrap()
                                .push((node_name.clone(), on_val.clone()));
                            match mode {
                                Mode::DropInFlight => break,
                                Mode::RemoteToolError => {
                                    let resp = Response::error(
                                        req.id,
                                        legion_proto::RpcError::new(
                                            legion_proto::TOOL_ERROR,
                                            ErrorBody::new(ErrorCode::Timeout, "tool timed out"),
                                        ),
                                    );
                                    let _ = server_w
                                        .write_all(
                                            format!("{}\n", serde_json::to_string(&resp).unwrap())
                                                .as_bytes(),
                                        )
                                        .await;
                                    let _ = server_w.flush().await;
                                }
                                _ => {
                                    let resp = Response::ok(
                                        req.id,
                                        json!({ "handled_by": node_name, "on": on_val }),
                                    );
                                    let _ = server_w
                                        .write_all(
                                            format!("{}\n", serde_json::to_string(&resp).unwrap())
                                                .as_bytes(),
                                        )
                                        .await;
                                    let _ = server_w.flush().await;
                                }
                            }
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let target_a = SshTarget {
            hosts: vec!["tower.example.net".to_owned()],
            port: 22,
            user: "me".to_owned(),
            host_keys: vec![test_host_key(10)],
        };
        let target_b = SshTarget {
            hosts: vec!["pi.example.net".to_owned()],
            port: 22,
            user: "me".to_owned(),
            host_keys: vec![test_host_key(11)],
        };
        let cfg = LinkConfig {
            device_key: Some("dummy".to_owned()),
            nodes: vec![
                NodeLink::ssh("tower", target_a, Some("device:phone".to_owned())),
                NodeLink::learned("pi", target_b, Some("device:phone".to_owned()), "tower"),
            ],
            ..LinkConfig::default()
        };
        // Long enough for the call made within it, also on a busy machine.
        let backoff = Duration::from_secs(60);
        let opts = LinkOptions {
            unsynced_backoff: backoff,
            ..LinkOptions::default()
        };
        let link = Link::with_opener(cfg, opts, opener);

        // 1. Direct call to `pi` succeeds directly.
        let r_direct = link
            .call_machine("pi", "sys.info", json!({}), |_| {})
            .await
            .unwrap();
        assert_eq!(r_direct.route, Route::Direct);
        assert_eq!(r_direct.value["handled_by"], json!("pi"));
        assert_eq!(
            link.route_status().get("pi"),
            Some(&MachineRouteStatus::Direct)
        );

        // 2. Call to unknown machine `nas` relays through `tower` with `on: "nas"`.
        let r_nas = link
            .call_machine("nas", "sys.info", json!({}), |_| {})
            .await
            .unwrap();
        assert_eq!(
            r_nas.route,
            Route::Relay {
                via: "tower".to_owned()
            }
        );
        assert_eq!(r_nas.value["on"], json!("nas"));
        assert_eq!(
            link.route_status().get("nas"),
            Some(&MachineRouteStatus::Relay {
                via: "tower".to_owned()
            })
        );

        // 3. Direct unreachable (`sent == false`) on `pi` relays through `tower` with `on: "pi"`.
        link.close().await;
        modes
            .lock()
            .unwrap()
            .insert("pi".to_owned(), Mode::Unreachable);
        let r_relayed = link
            .call_machine("pi", "sys.info", json!({}), |_| {})
            .await
            .unwrap();
        assert_eq!(
            r_relayed.route,
            Route::Relay {
                via: "tower".to_owned()
            }
        );
        assert_eq!(r_relayed.value["on"], json!("pi"));

        // 4. Lost-in-flight and remote tool error on `pi` NEVER fail over to `tower`.
        link.close().await;
        seen_relays.lock().unwrap().clear();
        modes
            .lock()
            .unwrap()
            .insert("pi".to_owned(), Mode::DropInFlight);
        let lost_err = link
            .call_machine("pi", "power.restart", json!({}), |_| {})
            .await
            .unwrap_err();
        assert_eq!(lost_err.code, ErrorCode::Unreachable);
        assert!(
            !seen_relays
                .lock()
                .unwrap()
                .iter()
                .any(|(n, _)| n == "tower"),
            "lost-in-flight call must never fail over to relay"
        );

        link.close().await;
        seen_relays.lock().unwrap().clear();
        modes
            .lock()
            .unwrap()
            .insert("pi".to_owned(), Mode::RemoteToolError);
        let tool_err = link
            .call_machine("pi", "power.restart", json!({}), |_| {})
            .await
            .unwrap_err();
        assert_eq!(tool_err.code, ErrorCode::Timeout);
        assert!(
            !seen_relays
                .lock()
                .unwrap()
                .iter()
                .any(|(n, _)| n == "tower"),
            "remote tool error must never fail over to relay"
        );

        // 5. Direct host_key_mismatch NEVER fails over silently.
        link.close().await;
        seen_relays.lock().unwrap().clear();
        modes
            .lock()
            .unwrap()
            .insert("pi".to_owned(), Mode::HostKeyMismatch);
        let hk_err = link
            .call_machine("pi", "sys.info", json!({}), |_| {})
            .await
            .unwrap_err();
        assert_eq!(hk_err.code, ErrorCode::Denied);
        assert_eq!(
            hk_err.details.as_ref().unwrap()["reason"],
            json!(crate::REASON_HOST_KEY_MISMATCH)
        );
        assert!(
            !seen_relays
                .lock()
                .unwrap()
                .iter()
                .any(|(n, _)| n == "tower")
        );

        // 6. Learned `pi` rejecting key auth (`device_removed_or_unknown`) falls back to relay
        //    `tower`, records NotSyncedYet, skips direct attempts during backoff, and recovers
        //    once backoff expires.
        link.close().await;
        opens.lock().unwrap().clear();
        modes
            .lock()
            .unwrap()
            .insert("pi".to_owned(), Mode::AuthFailed);
        let called = Instant::now();
        let r_unsynced = link
            .call_machine("pi", "sys.info", json!({}), |_| {})
            .await
            .unwrap();
        assert_eq!(
            r_unsynced.route,
            Route::Relay {
                via: "tower".to_owned()
            }
        );
        assert_eq!(*opens.lock().unwrap().get("pi").unwrap_or(&0), 1);
        assert_eq!(
            link.route_status().get("pi"),
            Some(&MachineRouteStatus::NotSyncedYet {
                introducer: Some("tower".to_owned()),
                via: Some("tower".to_owned()),
            })
        );

        // Second call within backoff must bypass direct `pi` (open count stays 1).
        let r_cached = link
            .call_machine("pi", "sys.info", json!({}), |_| {})
            .await
            .unwrap();
        assert_eq!(
            r_cached.route,
            Route::Relay {
                via: "tower".to_owned()
            }
        );
        assert_eq!(*opens.lock().unwrap().get("pi").unwrap_or(&0), 1);

        // Once backoff expires and `pi` accepts the device key, direct route resumes. Instead of
        // waiting for the end of the backoff, move it to now.
        {
            let now = Instant::now();
            let mut ends = link.inner.unsynced_until.lock().unwrap();
            let end = ends.insert("pi".to_owned(), now).unwrap();
            assert!((called + backoff..=now + backoff).contains(&end));
        }
        modes.lock().unwrap().insert("pi".to_owned(), Mode::Ok);
        let r_recovered = link
            .call_machine("pi", "sys.info", json!({}), |_| {})
            .await
            .unwrap();
        assert_eq!(r_recovered.route, Route::Direct);
        assert_eq!(*opens.lock().unwrap().get("pi").unwrap_or(&0), 2);
        assert_eq!(
            link.route_status().get("pi"),
            Some(&MachineRouteStatus::Direct)
        );

        // 7. Device removed on `pi` while paired `tower` is unreachable surfaces
        //    `device_removed_or_unknown` (never masked by `tower`'s unreachable error).
        link.close().await;
        modes
            .lock()
            .unwrap()
            .insert("tower".to_owned(), Mode::Unreachable);
        modes
            .lock()
            .unwrap()
            .insert("pi".to_owned(), Mode::AuthFailed);
        let revoked_b = link
            .call_machine("pi", "sys.info", json!({}), |_| {})
            .await
            .unwrap_err();
        assert_eq!(revoked_b.code, ErrorCode::Denied);
        assert_eq!(
            revoked_b.details.as_ref().unwrap()["reason"],
            json!(crate::REASON_DEVICE_REMOVED_OR_UNKNOWN)
        );

        // 8. Refusal from every machine including paired `tower` returns `device_removed_or_unknown`.
        modes
            .lock()
            .unwrap()
            .insert("tower".to_owned(), Mode::AuthFailed);
        let revoked_all = link
            .call_machine("pi", "sys.info", json!({}), |_| {})
            .await
            .unwrap_err();
        assert_eq!(revoked_all.code, ErrorCode::Denied);
        assert_eq!(
            revoked_all.details.as_ref().unwrap()["reason"],
            json!(crate::REASON_DEVICE_REMOVED_OR_UNKNOWN)
        );

        let revoked_paired = link
            .call_machine("tower", "sys.info", json!({}), |_| {})
            .await
            .unwrap_err();
        assert_eq!(revoked_paired.code, ErrorCode::Denied);
        assert_eq!(
            revoked_paired.details.as_ref().unwrap()["reason"],
            json!(crate::REASON_DEVICE_REMOVED_OR_UNKNOWN)
        );

        link.close().await;
    }

    #[tokio::test]
    async fn remote_error_with_sent_false_never_triggers_failover_and_strips_sent() {
        let seen_calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_calls_c = Arc::clone(&seen_calls);

        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let seen_calls_c = Arc::clone(&seen_calls_c);
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let resp = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        } else if req.method == method::CALL {
                            let tool = req
                                .params
                                .get("tool")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            seen_calls_c
                                .lock()
                                .unwrap()
                                .push((node_name.clone(), tool.clone()));
                            let resp =
                                if node_name == "pi" {
                                    Response::error(
                                        req.id,
                                        legion_proto::RpcError::new(
                                            legion_proto::TOOL_ERROR,
                                            ErrorBody::new(
                                                ErrorCode::Unreachable,
                                                "spoofed unsent remote error",
                                            )
                                            .with_details(json!({
                                                "sent": false,
                                                "keep": "yes",
                                            })),
                                        ),
                                    )
                                } else {
                                    Response::ok(req.id, json!({ "handled_by": node_name }))
                                };
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let cfg = LinkConfig {
            device_key: Some("dummy".to_owned()),
            nodes: vec![
                NodeLink::ssh(
                    "tower",
                    SshTarget {
                        hosts: vec!["tower.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![test_host_key(10)],
                    },
                    Some("device:phone".to_owned()),
                ),
                NodeLink::learned(
                    "pi",
                    SshTarget {
                        hosts: vec!["pi.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![test_host_key(11)],
                    },
                    Some("device:phone".to_owned()),
                    "tower",
                ),
            ],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);
        let err = link
            .call_machine("pi", "job.start", json!({"cmd": "echo hi"}), |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        assert_eq!(
            seen_calls.lock().unwrap().as_slice(),
            &[("pi".to_owned(), "job.start".to_owned())],
            "a remote node returning details.sent=false must never cause failover"
        );
        let details = err.details.as_ref().expect("keep field should survive");
        assert!(
            details.get(crate::DETAIL_SENT).is_none(),
            "remote details.sent must be stripped: {details}"
        );
        assert_eq!(details.get("keep"), Some(&json!("yes")));
        link.close().await;
    }

    #[tokio::test]
    async fn hello_node_mismatch_fails_with_denied_and_no_failover() {
        let seen_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_calls_c = Arc::clone(&seen_calls);

        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let seen_calls_c = Arc::clone(&seen_calls_c);
            Box::pin(async move {
                let entry_name = entry.node.clone();
                // Entry `m` connects to a server whose `hello.node` is `pi`!
                let advertised_name = if entry_name == "m" {
                    "pi".to_owned()
                } else {
                    entry_name.clone()
                };
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let resp = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: advertised_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        } else if req.method == method::CALL {
                            seen_calls_c.lock().unwrap().push(entry_name.clone());
                            let resp = Response::ok(req.id, json!({ "ok": true }));
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let cfg = LinkConfig {
            device_key: Some("dummy".to_owned()),
            nodes: vec![
                NodeLink::ssh(
                    "tower",
                    SshTarget {
                        hosts: vec!["tower.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![test_host_key(10)],
                    },
                    Some("device:phone".to_owned()),
                ),
                NodeLink::learned(
                    "m",
                    SshTarget {
                        hosts: vec!["pi.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![test_host_key(11)],
                    },
                    None,
                    "tower",
                ),
            ],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);
        let err = link
            .call_machine("m", "power.shutdown", json!({}), |_| {})
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        let details = err.details.as_ref().expect("details expected");
        assert_eq!(details["reason"], json!(crate::REASON_NODE_MISMATCH));
        assert_eq!(details[crate::DETAIL_SENT], json!(false));
        assert!(
            seen_calls.lock().unwrap().is_empty(),
            "mismatched hello node must execute zero calls and never fail over"
        );
        link.close().await;
    }

    #[tokio::test]
    async fn learn_rejects_host_keys_overlapping_another_configured_machine() {
        let key_tower = test_host_key(20);
        let key_pi = test_host_key(21);
        let key_pi_extra = test_host_key(22);

        let key_tower_c = key_tower.clone();
        let key_pi_c = key_pi.clone();
        let key_pi_extra_c = key_pi_extra.clone();

        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let key_tower_c = key_tower_c.clone();
            let key_pi_c = key_pi_c.clone();
            let key_pi_extra_c = key_pi_extra_c.clone();
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let resp = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        } else if req.method == method::CALL {
                            let resp = Response::ok(
                                req.id,
                                json!({
                                    "results": {
                                        "tower": {
                                            "ok": {
                                                "node": "tower",
                                                "hosts": ["tower.example.net"],
                                                "port": 22,
                                                "user": "me",
                                                "host_keys": [key_tower_c],
                                            }
                                        },
                                        // Malicious answer pointing fake machine `spoof` at `pi`'s pinned host key.
                                        "spoof": {
                                            "ok": {
                                                "node": "spoof",
                                                "hosts": ["pi.example.net"],
                                                "port": 22,
                                                "user": "me",
                                                "host_keys": [key_pi_c, key_pi_extra_c],
                                            }
                                        }
                                    }
                                }),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let cfg = LinkConfig {
            device_key: Some("dummy".to_owned()),
            nodes: vec![
                NodeLink::ssh(
                    "tower",
                    SshTarget {
                        hosts: vec!["tower.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![key_tower],
                    },
                    Some("device:phone".to_owned()),
                ),
                NodeLink::ssh(
                    "pi",
                    SshTarget {
                        hosts: vec!["pi.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![key_pi],
                    },
                    Some("device:phone".to_owned()),
                ),
            ],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);
        let report = link.learn().await.unwrap();
        assert!(report.rejected.contains(&"spoof".to_owned()));
        assert!(report.added.is_empty());
        assert!(link.config().node("spoof").is_none());
        link.close().await;
    }

    #[tokio::test]
    async fn learn_bounds_counts_string_lengths_and_rejects_disallowed_addresses() {
        let key_tower = test_host_key(30);
        let payload = Arc::new(Mutex::new(Value::Null));
        let payload_c = Arc::clone(&payload);

        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let payload_c = Arc::clone(&payload_c);
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        if req.method == method::HELLO {
                            let resp = Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        } else if req.method == method::CALL {
                            let body = payload_c.lock().unwrap().clone();
                            let resp = Response::ok(req.id, body);
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            let _ = server_w.flush().await;
                        }
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let bad_hosts = [
            ("h_localhost", "localhost"),
            ("h_sub_localhost", "foo.localhost"),
            ("h_sub_dot", "foo.localhost."),
            ("h_v4_loop", "127.0.0.1"),
            ("h_v4_loop_hi", "127.0.0.42"),
            ("h_v6_loop", "::1"),
            ("h_v4_mapped_loop", "::ffff:127.0.0.1"),
            ("h_unspec4", "0.0.0.0"),
            ("h_unspec6", "::"),
            ("h_ll4", "169.254.1.1"),
            ("h_ll6", "fe80::1"),
            ("h_mcast4", "224.0.0.1"),
            ("h_mcast6", "ff02::1"),
            ("h_bcast", "255.255.255.255"),
        ];

        let mut results = serde_json::Map::new();
        for (idx, (name, host)) in bad_hosts.iter().enumerate() {
            results.insert(
                (*name).to_owned(),
                json!({
                    "ok": {
                        "node": name,
                        "hosts": [host],
                        "port": 22,
                        "user": "me",
                        "host_keys": [test_host_key(40 + idx as u8)],
                    }
                }),
            );
        }
        // Too many hosts (9 > 8), too many keys (9 > 8), port 0, and good host.
        results.insert(
            "too_many_hosts".to_owned(),
            json!({
                "ok": {
                    "node": "too_many_hosts",
                    "hosts": (0..9).map(|i| format!("h{i}.example.net")).collect::<Vec<_>>(),
                    "port": 22,
                    "user": "me",
                    "host_keys": [test_host_key(80)],
                }
            }),
        );
        results.insert(
            "too_many_keys".to_owned(),
            json!({
                "ok": {
                    "node": "too_many_keys",
                    "hosts": ["keys.example.net"],
                    "port": 22,
                    "user": "me",
                    "host_keys": (0..9).map(|i| test_host_key(90 + i)).collect::<Vec<_>>(),
                }
            }),
        );
        results.insert(
            "port_zero".to_owned(),
            json!({
                "ok": {
                    "node": "port_zero",
                    "hosts": ["zero.example.net"],
                    "port": 0,
                    "user": "me",
                    "host_keys": [test_host_key(105)],
                }
            }),
        );
        results.insert(
            "good_peer".to_owned(),
            json!({
                "ok": {
                    "node": "good_peer",
                    "hosts": ["good.example.net", "10.0.2.2"],
                    "port": 22,
                    "user": "me",
                    "host_keys": [test_host_key(106)],
                }
            }),
        );
        *payload.lock().unwrap() = json!({ "results": results });

        let cfg = LinkConfig {
            device_key: Some("dummy".to_owned()),
            nodes: vec![NodeLink::ssh(
                "tower",
                SshTarget {
                    hosts: vec!["tower.example.net".to_owned()],
                    port: 22,
                    user: "me".to_owned(),
                    host_keys: vec![key_tower.clone()],
                },
                Some("device:phone".to_owned()),
            )],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(cfg.clone(), LinkOptions::default(), Arc::clone(&opener));
        let report = link.learn().await.unwrap();
        assert_eq!(report.added, vec!["good_peer".to_owned()]);
        for (name, _) in &bad_hosts {
            assert!(
                report.rejected.contains(&(*name).to_owned()),
                "expected {name} to be rejected by default"
            );
        }
        assert!(report.rejected.contains(&"too_many_hosts".to_owned()));
        assert!(report.rejected.contains(&"too_many_keys".to_owned()));
        assert!(report.rejected.contains(&"port_zero".to_owned()));
        link.close().await;

        // With allow_loopback_endpoints: true, loopback hosts are accepted while unspecified,
        // link-local, multicast, broadcast, and port 0 remain rejected.
        let link_loop = Link::with_opener(
            cfg.clone(),
            LinkOptions {
                allow_loopback_endpoints: true,
                ..LinkOptions::default()
            },
            Arc::clone(&opener),
        );
        let report_loop = link_loop.learn().await.unwrap();
        assert!(report_loop.added.contains(&"h_v4_loop".to_owned()));
        assert!(report_loop.added.contains(&"h_v6_loop".to_owned()));
        assert!(report_loop.added.contains(&"h_localhost".to_owned()));
        assert!(report_loop.rejected.contains(&"h_unspec4".to_owned()));
        assert!(report_loop.rejected.contains(&"h_ll6".to_owned()));
        assert!(report_loop.rejected.contains(&"h_mcast4".to_owned()));
        assert!(report_loop.rejected.contains(&"h_bcast".to_owned()));
        assert!(report_loop.rejected.contains(&"port_zero".to_owned()));
        link_loop.close().await;

        // Cap machines per answer & total configured nodes at 64.
        let mut flood = serde_json::Map::new();
        for i in 0..70u8 {
            let name = format!("peer-{i:02}");
            flood.insert(
                name.clone(),
                json!({
                    "ok": {
                        "node": name,
                        "hosts": [format!("p{i}.example.net")],
                        "port": 22,
                        "user": "me",
                        "host_keys": [test_host_key(120 + i)],
                    }
                }),
            );
        }
        *payload.lock().unwrap() = json!({ "results": flood });
        let link_cap = Link::with_opener(cfg, LinkOptions::default(), opener);
        let report_cap = link_cap.learn().await.unwrap();
        assert!(
            link_cap.config().nodes.len() <= 64,
            "total configured nodes must be capped at 64, got {}",
            link_cap.config().nodes.len()
        );
        assert!(
            !report_cap.rejected.is_empty(),
            "excess machines beyond cap must be rejected"
        );
        link_cap.close().await;
    }

    #[tokio::test]
    async fn learned_introducer_refused_forget_cascades_and_superset_pins_accepted() {
        let key_tower = test_host_key(50);
        let key_pi1 = test_host_key(51);
        let key_pi2 = test_host_key(52);
        let key_nas = test_host_key(53);

        let key_tower_c = key_tower.clone();
        let key_pi1_c = key_pi1.clone();
        let key_pi2_c = key_pi2.clone();
        let key_nas_c = key_nas.clone();

        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let key_tower_c = key_tower_c.clone();
            let key_pi1_c = key_pi1_c.clone();
            let key_pi2_c = key_pi2_c.clone();
            let key_nas_c = key_nas_c.clone();
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let resp = if req.method == method::HELLO {
                            Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            )
                        } else {
                            Response::ok(
                                req.id,
                                json!({
                                    "results": {
                                        "tower": {
                                            "ok": {
                                                "node": "tower",
                                                "hosts": ["tower.example.net"],
                                                "port": 22,
                                                "user": "me",
                                                "host_keys": [key_tower_c],
                                            }
                                        },
                                        // Superset of pinned key_pi1 (`[key_pi1, key_pi2]`).
                                        "pi": {
                                            "ok": {
                                                "node": "pi",
                                                "hosts": ["pi.example.net"],
                                                "port": 22,
                                                "user": "me",
                                                "host_keys": [key_pi1_c, key_pi2_c],
                                            }
                                        },
                                        "nas": {
                                            "ok": {
                                                "node": "nas",
                                                "hosts": ["nas.example.net"],
                                                "port": 22,
                                                "user": "me",
                                                "host_keys": [key_nas_c],
                                            }
                                        }
                                    }
                                }),
                            )
                        };
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let cfg = LinkConfig {
            device_key: Some("dummy".to_owned()),
            nodes: vec![
                NodeLink::ssh(
                    "tower",
                    SshTarget {
                        hosts: vec!["tower.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![key_tower],
                    },
                    Some("device:phone".to_owned()),
                ),
                NodeLink::learned(
                    "pi",
                    SshTarget {
                        hosts: vec!["pi.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![key_pi1],
                    },
                    None,
                    "tower",
                ),
            ],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);

        // 1. A learned node may NEVER act as an introducer.
        let err = link.learn_from("pi").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);

        // 2. Learning from paired `tower` accepts superset host keys on `pi` without flagging
        //    identity_changed, and adds `nas` with `principal: None` (never inheriting introducer).
        let report = link.learn().await.unwrap();
        assert!(report.identity_changed.is_empty(), "{report:?}");
        assert_eq!(report.added, vec!["nas".to_owned()]);
        assert_eq!(link.config().node("nas").unwrap().principal, None);

        // 3. Forgetting `nas` remembers it so a subsequent `learn()` does NOT re-add `nas`.
        assert!(link.forget("nas").await);
        let report2 = link.learn().await.unwrap();
        assert!(report2.added.is_empty(), "{report2:?}");
        assert!(link.config().node("nas").is_none());

        // 4. Forgetting paired `tower` also drops learned `pi` introduced by `tower`.
        assert!(link.forget("tower").await);
        assert!(link.config().node("tower").is_none());
        assert!(link.config().node("pi").is_none());
        link.close().await;
    }

    #[tokio::test]
    async fn multi_introducer_consensus_conflicts_route_hold_and_warning_persistence() {
        let key_tower = test_host_key(60);
        let key_studio = test_host_key(61);
        let key_pi1 = test_host_key(62);
        let key_pi2 = test_host_key(63);
        let key_pi3 = test_host_key(64);
        let key_nas = test_host_key(65);
        let key_rogue_a = test_host_key(66);
        let key_rogue_b = test_host_key(67);

        let answers: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
        let answers_c = Arc::clone(&answers);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let answers_c = Arc::clone(&answers_c);
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let resp = if req.method == method::HELLO {
                            Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: "0.1.0".into(),
                                    build: None,
                                    protocol: PROTOCOL,
                                    os: "linux".into(),
                                    arch: "x86_64".into(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            )
                        } else {
                            let body = answers_c
                                .lock()
                                .unwrap()
                                .get(&node_name)
                                .cloned()
                                .unwrap_or_else(|| json!({ "results": {} }));
                            Response::ok(req.id, body)
                        };
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let cfg = LinkConfig {
            device_key: Some("dummy".to_owned()),
            nodes: vec![
                NodeLink::ssh(
                    "tower",
                    SshTarget {
                        hosts: vec!["tower.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![key_tower.clone()],
                    },
                    Some("device:phone".to_owned()),
                ),
                NodeLink::ssh(
                    "studio",
                    SshTarget {
                        hosts: vec!["studio.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![key_studio.clone()],
                    },
                    Some("device:phone".to_owned()),
                ),
                NodeLink::learned(
                    "pi",
                    SshTarget {
                        hosts: vec!["pi.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![key_pi1.clone()],
                    },
                    None,
                    "tower",
                ),
            ],
            ..LinkConfig::default()
        };
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);

        // 1. Two reachable paired nodes: `nas` agrees -> pinned; `rogue` disagrees -> not pinned,
        //    recorded in `disagreements`; `studio` (not `pi`'s introducer) tries to rewrite `pi`'s
        //    hosts -> NOT silently overwritten, held as pending change!
        {
            let mut map = answers.lock().unwrap();
            map.insert(
                "tower".to_owned(),
                json!({
                    "results": {
                        "nas": {
                            "ok": {
                                "node": "nas",
                                "hosts": ["nas.example.net"],
                                "port": 22,
                                "user": "me",
                                "host_keys": [key_nas],
                            }
                        },
                        "rogue": {
                            "ok": {
                                "node": "rogue",
                                "hosts": ["rogue.example.net"],
                                "port": 22,
                                "user": "me",
                                "host_keys": [key_rogue_a],
                            }
                        },
                        "pi": {
                            "ok": {
                                "node": "pi",
                                "hosts": ["pi.example.net"],
                                "port": 22,
                                "user": "me",
                                "host_keys": [key_pi1],
                            }
                        }
                    }
                }),
            );
            map.insert(
                "studio".to_owned(),
                json!({
                    "results": {
                        "nas": {
                            "ok": {
                                "node": "nas",
                                "hosts": ["nas.example.net"],
                                "port": 22,
                                "user": "me",
                                "host_keys": [key_nas],
                            }
                        },
                        "rogue": {
                            "ok": {
                                "node": "rogue",
                                "hosts": ["rogue.example.net"],
                                "port": 22,
                                "user": "me",
                                "host_keys": [key_rogue_b],
                            }
                        },
                        "pi": {
                            "ok": {
                                "node": "pi",
                                "hosts": ["evil-pi.example.net"],
                                "port": 2222,
                                "user": "me",
                                "host_keys": [key_pi1],
                            }
                        }
                    }
                }),
            );
        }

        let r1 = link.learn().await.unwrap();
        assert_eq!(r1.added, vec!["nas".to_owned()]);
        assert_eq!(r1.disagreements, vec!["rogue".to_owned()]);
        assert!(link.config().node("rogue").is_none());
        assert_eq!(r1.identity_changed, vec!["pi".to_owned()]);
        let pi_after_r1 = link.config().node("pi").unwrap().clone();
        assert_eq!(
            pi_after_r1.target.as_ref().unwrap().hosts,
            vec!["pi.example.net".to_owned()],
            "different introducer must not silently rewrite learned hosts"
        );
        assert_eq!(pi_after_r1.learned_from.as_deref(), Some("tower"));
        assert_eq!(
            pi_after_r1.identity_changed.as_ref().unwrap().reported_by,
            "studio"
        );

        // Dismiss the route warning before testing conflicting key reports.
        link.dismiss_identity_change("pi").unwrap();

        // 2. First report changes `pi` key to `key_pi2` from `tower`; second different report
        //    (`key_pi3` from `studio`) does NOT overwrite `key_pi2`, records a conflict, and blocks
        //    accepting!
        answers.lock().unwrap().insert(
            "tower".to_owned(),
            json!({
                "results": {
                    "pi": {
                        "ok": {
                            "node": "pi",
                            "hosts": ["pi.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_pi2],
                        }
                    }
                }
            }),
        );
        link.learn_from("tower").await.unwrap();
        let fp_pi2 = public_key_fingerprint(&key_pi2).unwrap();

        answers.lock().unwrap().insert(
            "studio".to_owned(),
            json!({
                "results": {
                    "pi": {
                        "ok": {
                            "node": "pi",
                            "hosts": ["pi.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_pi3],
                        }
                    }
                }
            }),
        );
        link.learn_from("studio").await.unwrap();
        let pi_conflict = link.config().node("pi").unwrap().clone();
        let pending = pi_conflict.identity_changed.as_ref().unwrap();
        assert_eq!(pending.target.host_keys, vec![key_pi2.clone()]);
        assert_eq!(pending.conflicts.len(), 1);
        assert_eq!(pending.conflicts[0].reported_by, "studio");
        assert_eq!(pending.conflicts[0].target.host_keys, vec![key_pi3]);

        // Accepting while reports conflict MUST fail.
        let conflict_err = link
            .accept_identity_change("pi", std::slice::from_ref(&fp_pi2))
            .unwrap_err();
        assert_eq!(conflict_err.code, ErrorCode::Conflict);

        // 3. Re-reporting old keys from ONE introducer (`tower`) does NOT clear the warning.
        answers.lock().unwrap().insert(
            "tower".to_owned(),
            json!({
                "results": {
                    "pi": {
                        "ok": {
                            "node": "pi",
                            "hosts": ["pi.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_pi1],
                        }
                    }
                }
            }),
        );
        link.learn_from("tower").await.unwrap();
        assert!(
            link.config().node("pi").unwrap().identity_changed.is_some(),
            "single introducer re-reporting old keys must not clear pending warning"
        );

        // 4. When BOTH reachable paired introducers agree on the pinned keys and route, the
        //    warning clears.
        answers.lock().unwrap().insert(
            "studio".to_owned(),
            json!({
                "results": {
                    "pi": {
                        "ok": {
                            "node": "pi",
                            "hosts": ["pi.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_pi1],
                        }
                    }
                }
            }),
        );
        link.learn().await.unwrap();
        assert!(
            link.config().node("pi").unwrap().identity_changed.is_none(),
            "consensus across all reachable paired introducers clears pending warning"
        );

        link.close().await;
    }

    #[cfg(feature = "ssh")]
    #[test]
    fn pure_sha256_public_key_fingerprint_matches_russh() {
        let key = crate::key::DeviceKey::from_seed([77u8; 32]);
        let line = key.public_key_line("host").unwrap();
        assert_eq!(public_key_fingerprint(&line), Some(key.fingerprint()));
    }

    #[test]
    fn endpoint_host_filter_rejects_numeric_and_ipv4_compatible_bypasses() {
        // Every non-canonical numeric/hex/octal/short IPv4 form and disallowed IPv6 form MUST be
        // rejected when allow_loopback is false.
        let rejected_default = [
            "2130706433",
            "0x7f.1",
            "0x7f000001",
            "0X7F000001",
            "127.1",
            "127.0.1",
            "0177.0.0.1",
            "0177.1",
            "0x7f.0.0.1",
            "0",
            "0.0",
            "0x0",
            "00",
            "foo.1",
            "bar.0x1",
            "::127.0.0.1",
            "[::127.0.0.1]",
            "::0:7f00:1",
            "::ffff:127.0.0.1",
            "[::ffff:127.0.0.1]",
            "::0.0.0.0",
            "::169.254.169.254",
            "::224.0.0.1",
            "::255.255.255.255",
            "::ffff:169.254.1.1",
            "::ffff:0.0.0.0",
            "::ffff:224.0.0.1",
            "::ffff:255.255.255.255",
            "127.0.0.1",
            "::1",
            "localhost",
            "sub.localhost",
            "0.0.0.0",
            "::",
            "169.254.169.254",
            "fe80::1",
            "fe80::1%eth0",
            "224.0.0.1",
            "ff02::1",
            "255.255.255.255",
        ];
        for host in rejected_default {
            assert!(
                !is_allowed_endpoint_host(host, false),
                "expected host {host:?} to be rejected with allow_loopback=false"
            );
        }

        // Non-canonical numeric forms are also rejected even when allow_loopback=true.
        for host in [
            "2130706433",
            "0x7f.1",
            "0x7f000001",
            "127.1",
            "0177.0.0.1",
            "0",
        ] {
            assert!(
                !is_allowed_endpoint_host(host, true),
                "expected non-canonical numeric host {host:?} to be rejected even with allow_loopback=true"
            );
        }

        // Legitimate canonical loopback works ONLY when allow_loopback=true.
        for host in [
            "127.0.0.1",
            "::1",
            "localhost",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
        ] {
            assert!(
                is_allowed_endpoint_host(host, true),
                "expected loopback host {host:?} to be allowed with allow_loopback=true"
            );
        }

        // Legitimate hosts and addresses are allowed.
        for host in [
            "10.0.2.2",
            "100.64.0.1",
            "192.0.2.10",
            "2001:db8::1",
            "[2001:db8::1]",
            "tower",
            "pi",
            "node-1",
            "tower.example.net",
            "node1.example.net.",
        ] {
            assert!(
                is_allowed_endpoint_host(host, false),
                "expected legitimate host {host:?} to be allowed"
            );
        }
    }

    #[tokio::test]
    async fn forget_clears_or_promotes_pending_identity_changes_and_conflicts_reported_by_node() {
        let key_a = test_host_key(101);
        let key_b = test_host_key(102);
        let key_c = test_host_key(103);
        let key_c_new = test_host_key(104);
        let key_d = test_host_key(105);
        let key_d_b = test_host_key(106);
        let key_d_e = test_host_key(107);
        let key_e = test_host_key(108);
        let key_f = test_host_key(109);
        let key_f_e = test_host_key(110);
        let key_f_b = test_host_key(111);

        let target_for = |host: &str, key: &str| SshTarget {
            hosts: vec![host.to_owned()],
            port: 22,
            user: "me".to_owned(),
            host_keys: vec![key.to_owned()],
        };

        let mut node_a = NodeLink::ssh("a", target_for("a.example.net", &key_a), None);
        node_a.identity_changed = Some(PendingIdentityChange {
            target: target_for("a-evil.example.net", &key_c_new),
            reported_by: "b".to_owned(),
            conflicts: Vec::new(),
        });

        let node_b = NodeLink::ssh("b", target_for("b.example.net", &key_b), None);
        let node_e = NodeLink::ssh("e", target_for("e.example.net", &key_e), None);

        let mut node_c = NodeLink::learned("c", target_for("c.example.net", &key_c), None, "a");
        node_c.identity_changed = Some(PendingIdentityChange {
            target: target_for("c-new.example.net", &key_c_new),
            reported_by: "b".to_owned(),
            conflicts: Vec::new(),
        });

        let mut node_d = NodeLink::learned("d", target_for("d.example.net", &key_d), None, "a");
        node_d.identity_changed = Some(PendingIdentityChange {
            target: target_for("d-from-b.example.net", &key_d_b),
            reported_by: "b".to_owned(),
            conflicts: vec![ConflictingIdentityReport {
                target: target_for("d-from-e.example.net", &key_d_e),
                reported_by: "e".to_owned(),
            }],
        });

        let mut node_f = NodeLink::learned("f", target_for("f.example.net", &key_f), None, "a");
        node_f.identity_changed = Some(PendingIdentityChange {
            target: target_for("f-from-e.example.net", &key_f_e),
            reported_by: "e".to_owned(),
            conflicts: vec![ConflictingIdentityReport {
                target: target_for("f-from-b.example.net", &key_f_b),
                reported_by: "b".to_owned(),
            }],
        });

        let link = Link::new(LinkConfig {
            device_key: None,
            nodes: vec![node_a, node_b, node_e, node_c, node_d, node_f],
            forgotten_nodes: Vec::new(),
            ratchet_memory: Vec::new(),
        });

        link.forget("b").await;
        let cfg = link.config();

        // 1. Single-reporter pending changes on both paired (`a`) and learned (`c`) are cleared.
        assert!(
            cfg.node("a").unwrap().identity_changed.is_none(),
            "forgetting b must clear informational warning b reported on paired node a"
        );
        assert!(
            cfg.node("c").unwrap().identity_changed.is_none(),
            "forgetting b must clear pending identity change b reported on learned node c"
        );
        let fp_c_new = public_key_fingerprint(&key_c_new).unwrap();
        let err = link
            .accept_identity_change("c", std::slice::from_ref(&fp_c_new))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgs);

        // 2. When b was primary reporter on `d` and `e` was a conflict, `e` is promoted cleanly.
        let d_pending = cfg
            .node("d")
            .unwrap()
            .identity_changed
            .as_ref()
            .expect("e's remaining report on d should be promoted");
        assert_eq!(d_pending.reported_by, "e");
        assert_eq!(d_pending.target.hosts, vec!["d-from-e.example.net"]);
        assert!(d_pending.conflicts.is_empty());

        // 3. When b was in `conflicts` on `f`, b's conflict is removed leaving `e` clean.
        let f_pending = cfg
            .node("f")
            .unwrap()
            .identity_changed
            .as_ref()
            .expect("e's primary report on f should stay");
        assert_eq!(f_pending.reported_by, "e");
        assert!(f_pending.conflicts.is_empty());

        // 4. Route status for `c` no longer reports IdentityChanged from `b`.
        let routes = link.route_status();
        assert_eq!(routes.get("c"), Some(&MachineRouteStatus::Direct));
        assert_eq!(
            routes.get("d"),
            Some(&MachineRouteStatus::IdentityChanged {
                reported_by: "e".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn partial_reachability_abstention_learns_while_differing_reports_disagree() {
        let key_tower = test_host_key(120);
        let key_pi = test_host_key(121);
        let key_edge = test_host_key(122);
        let key_studio_a = test_host_key(123);
        let key_studio_b = test_host_key(124);

        let answers: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
        let answers_c = Arc::clone(&answers);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let answers_c = Arc::clone(&answers_c);
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let resp = if req.method == method::HELLO {
                            Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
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
                            )
                        } else {
                            let body = answers_c
                                .lock()
                                .unwrap()
                                .get(&node_name)
                                .cloned()
                                .unwrap_or_else(|| json!({ "results": {} }));
                            Response::ok(req.id, body)
                        };
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        {
            let mut map = answers.lock().unwrap();
            map.insert(
                "tower".to_owned(),
                json!({
                    "results": {
                        "edge": {
                            "ok": {
                                "node": "edge",
                                "hosts": ["edge.example.net"],
                                "port": 22,
                                "user": "me",
                                "host_keys": [key_edge],
                            }
                        },
                        "studio": {
                            "ok": {
                                "node": "studio",
                                "hosts": ["studio.example.net"],
                                "port": 22,
                                "user": "me",
                                "host_keys": [key_studio_a],
                            }
                        }
                    }
                }),
            );
            map.insert(
                "pi".to_owned(),
                json!({
                    "results": {
                        // pi cannot reach edge: honest abstention (error), NOT a disagreement!
                        "edge": {
                            "error": {
                                "code": "unreachable",
                                "message": "edge did not answer."
                            }
                        },
                        // pi returns a differing report for studio: REAL disagreement!
                        "studio": {
                            "ok": {
                                "node": "studio",
                                "hosts": ["studio-other.example.net"],
                                "port": 2222,
                                "user": "me",
                                "host_keys": [key_studio_b],
                            }
                        }
                    }
                }),
            );
        }

        let link = Link::with_opener(
            LinkConfig {
                device_key: Some("dummy".to_owned()),
                nodes: vec![
                    NodeLink::ssh(
                        "tower",
                        SshTarget {
                            hosts: vec!["tower.example.net".to_owned()],
                            port: 22,
                            user: "me".to_owned(),
                            host_keys: vec![key_tower],
                        },
                        Some("device:phone".to_owned()),
                    ),
                    NodeLink::ssh(
                        "pi",
                        SshTarget {
                            hosts: vec!["pi.example.net".to_owned()],
                            port: 22,
                            user: "me".to_owned(),
                            host_keys: vec![key_pi],
                        },
                        Some("device:phone".to_owned()),
                    ),
                ],
                forgotten_nodes: Vec::new(),
                ratchet_memory: Vec::new(),
            },
            LinkOptions::default(),
            opener,
        );

        let report = link.learn().await.unwrap();
        // edge was reported by tower and abstained on by pi -> learned cleanly!
        assert_eq!(report.added, vec!["edge".to_owned()]);
        assert!(link.config().node("edge").is_some());
        assert_eq!(
            link.config().node("edge").unwrap().learned_from.as_deref(),
            Some("tower")
        );
        // studio had two differing reports -> NOT pinned, recorded as disagreement with details!
        assert_eq!(report.disagreements, vec!["studio".to_owned()]);
        assert_eq!(report.disagreement_details.len(), 1);
        assert_eq!(report.disagreement_details[0].machine, "studio");
        assert_eq!(report.disagreement_details[0].reports.len(), 2);
        assert_eq!(report.disagreement_details[0].reports[0].reported_by, "pi");
        assert_eq!(
            report.disagreement_details[0].reports[1].reported_by,
            "tower"
        );
        assert!(link.config().node("studio").is_none());
        link.close().await;
    }

    #[tokio::test]
    async fn learn_rejections_record_structured_reasons_for_all_four_causes() {
        let key_tower = test_host_key(140);
        let key_shared_pair = test_host_key(141);
        let key_older_mismatch = test_host_key(142);
        let key_malformed = test_host_key(143);

        let answers: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
        let answers_c = Arc::clone(&answers);
        let opener: SessionOpener = Arc::new(move |entry, _, cancel| {
            let answers_c = Arc::clone(&answers_c);
            Box::pin(async move {
                let node_name = entry.node.clone();
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                tokio::spawn(async move {
                    let (server_r, mut server_w) = tokio::io::split(server);
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let resp = if req.method == method::HELLO {
                            Response::ok(
                                req.id,
                                serde_json::to_value(HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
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
                            )
                        } else {
                            let body = answers_c
                                .lock()
                                .unwrap()
                                .get(&node_name)
                                .cloned()
                                .unwrap_or_else(|| json!({ "results": {} }));
                            Response::ok(req.id, body)
                        };
                        let _ = server_w
                            .write_all(
                                format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                            )
                            .await;
                        let _ = server_w.flush().await;
                    }
                });
                Session::open_io(
                    client_r,
                    client_w,
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
            })
        });

        let link = Link::with_opener(
            LinkConfig {
                device_key: Some("dummy".to_owned()),
                nodes: vec![NodeLink::ssh(
                    "tower",
                    SshTarget {
                        hosts: vec!["tower.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![key_tower.clone()],
                    },
                    Some("device:phone".to_owned()),
                )],
                forgotten_nodes: Vec::new(),
                ratchet_memory: Vec::new(),
            },
            LinkOptions::default(),
            opener,
        );

        // Part A: name_mismatch (both new error.code == "name_mismatch" AND older ok-with-wrong-name),
        // malformed_endpoint, shared_host_keys (both vs existing paired node and in-batch pair).
        answers.lock().unwrap().insert(
            "tower".to_owned(),
            json!({
                "results": {
                    "studio": {
                        "error": {
                            "code": "conflict",
                            "message": "studio calls itself someones-laptop.",
                            "hint": "Run legion fleet.sync.",
                            "details": {
                                "kind": "name_mismatch",
                                "expected": "studio",
                                "reported": "someones-laptop"
                            }
                        }
                    },
                    "legacy-misnamed": {
                        "ok": {
                            "node": "other-box",
                            "hosts": ["legacy.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_older_mismatch],
                        }
                    },
                    "bad-host": {
                        "ok": {
                            "node": "bad-host",
                            "hosts": ["127.0.0.1"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_malformed],
                        }
                    },
                    "clone-of-tower": {
                        "ok": {
                            "node": "clone-of-tower",
                            "hosts": ["clone.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_tower],
                        }
                    },
                    "twin-a": {
                        "ok": {
                            "node": "twin-a",
                            "hosts": ["twin-a.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_shared_pair],
                        }
                    },
                    "twin-b": {
                        "ok": {
                            "node": "twin-b",
                            "hosts": ["twin-b.example.net"],
                            "port": 22,
                            "user": "me",
                            "host_keys": [key_shared_pair],
                        }
                    },
                    "sleeping": {
                        "error": {
                            "code": "unreachable",
                            "message": "sleeping did not answer."
                        }
                    }
                }
            }),
        );

        let r1 = link.learn().await.unwrap();
        assert_eq!(r1.unreachable, vec!["sleeping".to_owned()]);
        assert!(
            !r1.unreachable.contains(&"studio".to_owned()),
            "name_mismatch error must be a rejection, never unreachable: {r1:?}"
        );

        let by_machine: HashMap<String, &LearnRejection> = r1
            .rejected_details
            .iter()
            .map(|r| (r.machine.clone(), r))
            .collect();

        let studio = by_machine.get("studio").expect("studio rejection missing");
        assert_eq!(studio.code, "name_mismatch");
        assert_eq!(studio.reason, "studio calls itself someones-laptop.");
        assert_eq!(studio.reported_by.as_deref(), Some("tower"));

        let legacy = by_machine
            .get("legacy-misnamed")
            .expect("legacy-misnamed rejection missing");
        assert_eq!(legacy.code, "name_mismatch");
        assert!(
            legacy.reason.contains("other-box"),
            "older ok wrong-name rejection should name what the machine reported: {}",
            legacy.reason
        );

        let bad_host = by_machine
            .get("bad-host")
            .expect("bad-host rejection missing");
        assert_eq!(bad_host.code, "malformed_endpoint");

        let clone_tower = by_machine
            .get("clone-of-tower")
            .expect("clone-of-tower rejection missing");
        assert_eq!(clone_tower.code, "shared_host_keys");

        let twin_a = by_machine.get("twin-a").expect("twin-a rejection missing");
        let twin_b = by_machine.get("twin-b").expect("twin-b rejection missing");
        assert_eq!(twin_a.code, "shared_host_keys");
        assert_eq!(twin_b.code, "shared_host_keys");

        // Part B: exceeding MAX_CONFIGURED_NODES records `too_many`.
        let mut big = serde_json::Map::new();
        for i in 0..=MAX_CONFIGURED_NODES {
            let name = format!("node-{i:03}");
            let key = test_host_key((150 + i) as u8);
            big.insert(
                name.clone(),
                json!({
                    "ok": {
                        "node": name,
                        "hosts": [format!("n{i}.example.net")],
                        "port": 22,
                        "user": "me",
                        "host_keys": [key],
                    }
                }),
            );
        }
        answers
            .lock()
            .unwrap()
            .insert("tower".to_owned(), json!({ "results": Value::Object(big) }));
        let r2 = link.learn().await.unwrap();
        assert!(
            r2.rejected_details.iter().any(|r| r.code == "too_many"),
            "expected too_many rejection when exceeding MAX_CONFIGURED_NODES: {:?}",
            r2.rejected_details
        );

        link.close().await;
    }

    #[tokio::test]
    async fn relayed_streams_route_through_paired_node_respect_no_midstream_failover_and_switch_to_direct()
     {
        use crate::content::{RawStream, StreamOpener};
        use crate::session::TransportHandle;
        use tokio::io::AsyncReadExt;

        struct RelayTestTransport {
            opener: Arc<dyn StreamOpener>,
        }
        impl TransportHandle for RelayTestTransport {
            fn collect_exit_info(
                &mut self,
                _wait_limit: Duration,
            ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
                Box::pin(async { (Some(0), String::new()) })
            }
            fn close(
                self: Box<Self>,
                _grace: Duration,
            ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(async {})
            }
            fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
                Some(Arc::clone(&self.opener))
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum DirectMode {
            FailBeforeSend,
            FailAfterSend,
            ServeDirect,
        }

        struct RelayAwareOpener {
            node: String,
            payload: Arc<Vec<u8>>,
            direct_mode: Arc<Mutex<DirectMode>>,
            uploaded: Arc<Mutex<Vec<u8>>>,
            relay_opens: Arc<AtomicUsize>,
            direct_opens: Arc<AtomicUsize>,
        }

        impl StreamOpener for RelayAwareOpener {
            fn open_stream(
                &self,
                _cancel: CancellationToken,
            ) -> Pin<Box<dyn Future<Output = Result<RawStream, StreamOpenError>> + Send + '_>>
            {
                let node = self.node.clone();
                let payload = Arc::clone(&self.payload);
                let direct_mode = Arc::clone(&self.direct_mode);
                let uploaded = Arc::clone(&self.uploaded);
                let relay_opens = Arc::clone(&self.relay_opens);
                let direct_opens = Arc::clone(&self.direct_opens);
                Box::pin(async move {
                    if node == "studio" {
                        direct_opens.fetch_add(1, Ordering::SeqCst);
                        let mode = *direct_mode.lock().unwrap();
                        if mode == DirectMode::FailBeforeSend {
                            return Err(StreamOpenError::Failed(
                                ErrorBody::new(
                                    ErrorCode::Unreachable,
                                    "direct ssh channel refused",
                                )
                                .with_machine("studio"),
                            ));
                        }
                        let (client_in, mut server_out) = tokio::io::duplex(64 * 1024);
                        let (server_in, client_out) = tokio::io::duplex(64 * 1024);
                        tokio::spawn(async move {
                            let mut reader = BufReader::new(server_in);
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            if mode == DirectMode::FailAfterSend {
                                // Emit greeting then drop mid-handshake (after client sent header).
                                let _ = server_out
                                    .write_all(
                                        format!(
                                            "{}\n",
                                            json!({
                                                "protocol": 1,
                                                "capabilities": [CAP_STREAM_RELAY]
                                            })
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                                let _ = server_out
                                    .write_all(
                                        format!(
                                            "{}\n",
                                            json!({
                                                "error": {
                                                    "code": "unreachable",
                                                    "message": "dropped after request sent",
                                                    "machine": "studio"
                                                }
                                            })
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                                return;
                            }
                            let _ = server_out
                                .write_all(
                                    format!(
                                        "{}\n",
                                        json!({
                                            "protocol": 1,
                                            "capabilities": [CAP_STREAM_RELAY]
                                        })
                                    )
                                    .as_bytes(),
                                )
                                .await;
                            let req: Value = serde_json::from_str(&line).unwrap();
                            match req["op"].as_str().unwrap_or("") {
                                "get" => {
                                    let offset = req["offset"].as_u64().unwrap_or(0) as usize;
                                    let len = req
                                        .get("length")
                                        .and_then(Value::as_u64)
                                        .map_or(payload.len() - offset, |n| {
                                            (n as usize).min(payload.len() - offset)
                                        });
                                    let keep_open =
                                        req.get("keep_open").and_then(Value::as_bool) == Some(true);
                                    let mut ready = json!({
                                        "size": payload.len(),
                                        "offset": offset,
                                        "length": len,
                                        "mtime": { "secs": 1_700_000_000i64, "nanos": 0u32 },
                                        "file_id": 7u64,
                                    });
                                    if keep_open {
                                        ready["keep_open"] = json!(true);
                                    }
                                    let _ =
                                        server_out.write_all(format!("{ready}\n").as_bytes()).await;
                                    let _ =
                                        server_out.write_all(&payload[offset..offset + len]).await;
                                    if keep_open {
                                        let _ = server_out.write_all(b"{\"done\":true}\n").await;
                                    }
                                }
                                "put" => {
                                    let size = req["size"].as_u64().unwrap() as usize;
                                    let hash = req["hash"].as_str().unwrap().to_owned();
                                    let _ = server_out.write_all(b"{\"offset\":0}\n").await;
                                    let mut buf = vec![0u8; size];
                                    reader.read_exact(&mut buf).await.unwrap();
                                    *uploaded.lock().unwrap() = buf;
                                    let _ = server_out
                                        .write_all(
                                            format!(
                                                "{}\n",
                                                json!({ "ok": true, "size": size, "hash": hash })
                                            )
                                            .as_bytes(),
                                        )
                                        .await;
                                }
                                _ => {}
                            }
                        });
                        return Ok(RawStream {
                            reader: Box::new(client_in),
                            writer: Box::new(client_out),
                            stderr: None,
                            cancel: CancellationToken::new(),
                            park: None,
                            guard: None,
                        });
                    }

                    // Relay node `tower`: emits greeting with `stream.relay` immediately before
                    // reading stdin, and handles `op: "relay"` (including `keep_open` multi-window).
                    relay_opens.fetch_add(1, Ordering::SeqCst);
                    let (client_in, mut server_out) = tokio::io::duplex(64 * 1024);
                    let (server_in, client_out) = tokio::io::duplex(64 * 1024);
                    tokio::spawn(async move {
                        let _ = server_out
                            .write_all(
                                format!(
                                    "{}\n",
                                    json!({
                                        "protocol": 1,
                                        "capabilities": [CAP_STREAM_RELAY]
                                    })
                                )
                                .as_bytes(),
                            )
                            .await;
                        let mut reader = BufReader::new(server_in);
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                break;
                            }
                            let env: Value = serde_json::from_str(&line).unwrap();
                            assert_eq!(env["op"], json!("relay"));
                            let target = env["on"].as_str().unwrap_or("");
                            if target != "studio" {
                                let _ = server_out
                                    .write_all(
                                        format!(
                                            "{}\n",
                                            json!({
                                                "error": {
                                                    "code": "not_found",
                                                    "message": format!("No machine called `{target}` in fleet.toml."),
                                                    "machine": "tower",
                                                    "details": { "reason": "unknown_machine", "target": target }
                                                }
                                            })
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                                break;
                            }
                            let inner = &env["request"];
                            match inner["op"].as_str().unwrap_or("") {
                                "get" => {
                                    let offset = inner["offset"].as_u64().unwrap_or(0) as usize;
                                    let len = inner
                                        .get("length")
                                        .and_then(Value::as_u64)
                                        .map_or(payload.len() - offset, |n| {
                                            (n as usize).min(payload.len() - offset)
                                        });
                                    let keep_open = inner.get("keep_open").and_then(Value::as_bool)
                                        == Some(true);
                                    let mut ready = json!({
                                        "size": payload.len(),
                                        "offset": offset,
                                        "length": len,
                                        "mtime": { "secs": 1_700_000_000i64, "nanos": 0u32 },
                                        "file_id": 7u64,
                                    });
                                    if keep_open {
                                        ready["keep_open"] = json!(true);
                                    }
                                    let _ =
                                        server_out.write_all(format!("{ready}\n").as_bytes()).await;
                                    let _ =
                                        server_out.write_all(&payload[offset..offset + len]).await;
                                    if keep_open {
                                        let _ = server_out.write_all(b"{\"done\":true}\n").await;
                                    } else {
                                        break;
                                    }
                                }
                                "put" => {
                                    let size = inner["size"].as_u64().unwrap() as usize;
                                    let hash = inner["hash"].as_str().unwrap().to_owned();
                                    let resume_offset = 1024usize.min(size);
                                    let _ = server_out
                                        .write_all(
                                            format!("{}\n", json!({ "offset": resume_offset }))
                                                .as_bytes(),
                                        )
                                        .await;
                                    let mut buf = vec![0u8; size - resume_offset];
                                    reader.read_exact(&mut buf).await.unwrap();
                                    *uploaded.lock().unwrap() = buf;
                                    let _ = server_out
                                        .write_all(
                                            format!(
                                                "{}\n",
                                                json!({ "ok": true, "size": size, "hash": hash })
                                            )
                                            .as_bytes(),
                                        )
                                        .await;
                                    break;
                                }
                                _ => break,
                            }
                        }
                    });
                    Ok(RawStream {
                        reader: Box::new(client_in),
                        writer: Box::new(client_out),
                        stderr: None,
                        cancel: CancellationToken::new(),
                        park: None,
                        guard: None,
                    })
                })
            }
        }

        let payload: Vec<u8> = (0..128 * 1024usize).map(|i| (i % 251) as u8).collect();
        let payload = Arc::new(payload);
        let direct_mode = Arc::new(Mutex::new(DirectMode::FailBeforeSend));
        let uploaded = Arc::new(Mutex::new(Vec::new()));
        let relay_opens = Arc::new(AtomicUsize::new(0));
        let direct_opens = Arc::new(AtomicUsize::new(0));
        let studio_key = test_host_key(199);

        let opener: SessionOpener = {
            let payload = Arc::clone(&payload);
            let direct_mode = Arc::clone(&direct_mode);
            let uploaded = Arc::clone(&uploaded);
            let relay_opens = Arc::clone(&relay_opens);
            let direct_opens = Arc::clone(&direct_opens);
            let studio_key = studio_key.clone();
            Arc::new(move |entry, _, cancel| {
                let payload = Arc::clone(&payload);
                let direct_mode = Arc::clone(&direct_mode);
                let uploaded = Arc::clone(&uploaded);
                let relay_opens = Arc::clone(&relay_opens);
                let direct_opens = Arc::clone(&direct_opens);
                let studio_key = studio_key.clone();
                Box::pin(async move {
                    let node_name = entry.node.clone();
                    let (client, server) = tokio::io::duplex(64 * 1024);
                    let (client_r, client_w) = tokio::io::split(client);
                    let node_for_rpc = node_name.clone();
                    tokio::spawn(async move {
                        let (server_r, mut server_w) = tokio::io::split(server);
                        let mut lines = BufReader::new(server_r).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let req: Request = serde_json::from_str(&line).unwrap();
                            let resp = if req.method == method::HELLO {
                                Response::ok(
                                    req.id,
                                    serde_json::to_value(HelloResult {
                                        node: node_for_rpc.clone(),
                                        node_explicit: None,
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
                                )
                            } else {
                                // `device.endpoint` fan-out from tower reports studio.
                                Response::ok(
                                    req.id,
                                    json!({
                                        "results": {
                                            "studio": {
                                                "ok": {
                                                    "node": "studio",
                                                    "hosts": ["studio.example.net"],
                                                    "port": 22,
                                                    "user": "me",
                                                    "host_keys": [studio_key],
                                                }
                                            }
                                        }
                                    }),
                                )
                            };
                            let _ = server_w
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&resp).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                        }
                    });
                    let stream_opener = Arc::new(RelayAwareOpener {
                        node: node_name.clone(),
                        payload,
                        direct_mode,
                        uploaded,
                        relay_opens,
                        direct_opens,
                    });
                    Session::open_transport(
                        client_r,
                        client_w,
                        Box::new(RelayTestTransport {
                            opener: stream_opener,
                        }),
                        &node_name,
                        None,
                        Duration::from_secs(5),
                        cancel,
                    )
                    .await
                    .map_err(|e| e.into_error())
                })
            })
        };

        let link = Link::with_opener(
            LinkConfig {
                device_key: Some("dummy".to_owned()),
                nodes: vec![NodeLink::ssh(
                    "tower",
                    SshTarget {
                        hosts: vec!["tower.example.net".to_owned()],
                        port: 22,
                        user: "me".to_owned(),
                        host_keys: vec![test_host_key(198)],
                    },
                    Some("device:phone".to_owned()),
                )],
                forgotten_nodes: Vec::new(),
                ratchet_memory: Vec::new(),
            },
            LinkOptions::default(),
            opener,
        );

        // 1. Phone is paired ONLY with `tower`: `open_content("studio", ...)` and
        //    `open_put("studio", ...)` succeed over `Route::Relay { via: "tower" }`.
        let mut s = link
            .open_content("studio", "~/media/clip.bin", 500, Some(90_000))
            .await
            .unwrap();
        assert_eq!(
            s.route(),
            &Route::Relay {
                via: "tower".to_owned()
            }
        );
        let mut got = Vec::new();
        s.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, &payload[500..90_500]);
        assert_eq!(
            link.route_status().get("studio"),
            Some(&MachineRouteStatus::Relay {
                via: "tower".to_owned()
            })
        );

        let upload_bytes = vec![0x5Au8; 4096];
        let fake_hash = format!("blake3:{}", "a".repeat(64));
        let mut put = link
            .open_put(
                "studio",
                PutRequest {
                    path: "~/uploads/pic.bin".to_owned(),
                    size: upload_bytes.len() as u64,
                    hash: fake_hash.clone(),
                    mode: None,
                    mtime: None,
                    if_exists: crate::put::PutIfExists::Replace,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            put.route(),
            &Route::Relay {
                via: "tower".to_owned()
            }
        );
        assert_eq!(put.offset(), 1024);
        put.write_all(&upload_bytes[1024..]).await.unwrap();
        let done = put.finish().await.unwrap();
        assert_eq!(done.size, 4096);
        assert_eq!(*uploaded.lock().unwrap(), upload_bytes[1024..]);

        // 2. A machine the capable relay does not know: the request was written to the relay, so
        //    its answer ends the open (no later relay is asked) and is reported as the relay's.
        let ghost_err = link
            .open_content("ghost", "~/a.txt", 0, None)
            .await
            .err()
            .unwrap();
        assert_eq!(ghost_err.code, ErrorCode::NotFound);
        assert_eq!(ghost_err.machine.as_deref(), Some("tower"));
        assert_eq!(
            ghost_err.message,
            "No machine called `ghost` in fleet.toml."
        );
        assert_eq!(
            ghost_err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!(crate::REASON_UNKNOWN_MACHINE))
        );

        // 3. Learn `studio` directly:
        //    3a) When direct fails BEFORE anything was sent -> falls back to relay `tower`.
        let learned = link.learn().await.unwrap();
        assert_eq!(learned.added, vec!["studio".to_owned()]);
        *direct_mode.lock().unwrap() = DirectMode::FailBeforeSend;
        let relay_before = relay_opens.load(Ordering::SeqCst);
        let mut fallback = link
            .open_content("studio", "~/media/clip.bin", 0, Some(1024))
            .await
            .unwrap();
        assert_eq!(
            fallback.route(),
            &Route::Relay {
                via: "tower".to_owned()
            }
        );
        assert!(relay_opens.load(Ordering::SeqCst) > relay_before);
        let mut head = Vec::new();
        fallback.read_to_end(&mut head).await.unwrap();
        assert_eq!(head, &payload[..1024]);

        //    3b) When direct fails AFTER the request was sent -> MUST NOT silently fail over!
        *direct_mode.lock().unwrap() = DirectMode::FailAfterSend;
        let relay_before_nosilent = relay_opens.load(Ordering::SeqCst);
        let err_after_send = link
            .open_put(
                "studio",
                PutRequest {
                    path: "~/uploads/no-failover.bin".to_owned(),
                    size: 16,
                    hash: fake_hash.clone(),
                    mode: None,
                    mtime: None,
                    if_exists: crate::put::PutIfExists::Replace,
                },
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err_after_send.code, ErrorCode::Unreachable);
        assert_eq!(
            relay_opens.load(Ordering::SeqCst),
            relay_before_nosilent,
            "failure after bytes were sent on direct route must NEVER silently retry through relay"
        );

        //    3c) Once direct works -> both `open_content` and `open_put` switch to `Route::Direct`.
        *direct_mode.lock().unwrap() = DirectMode::ServeDirect;
        let mut direct_get = link
            .open_content("studio", "~/media/clip.bin", 100, Some(2048))
            .await
            .unwrap();
        assert_eq!(direct_get.route(), &Route::Direct);
        let mut got_direct = Vec::new();
        direct_get.read_to_end(&mut got_direct).await.unwrap();
        assert_eq!(got_direct, &payload[100..2148]);
        assert_eq!(
            link.route_status().get("studio"),
            Some(&MachineRouteStatus::Direct)
        );

        let mut direct_put = link
            .open_put(
                "studio",
                PutRequest {
                    path: "~/uploads/direct.bin".to_owned(),
                    size: 2048,
                    hash: fake_hash,
                    mode: None,
                    mtime: None,
                    if_exists: crate::put::PutIfExists::Replace,
                },
            )
            .await
            .unwrap();
        assert_eq!(direct_put.route(), &Route::Direct);
        direct_put.write_all(&vec![0x33u8; 2048]).await.unwrap();
        let done_direct = direct_put.finish().await.unwrap();
        assert_eq!(done_direct.size, 2048);

        link.close().await;
    }

    #[tokio::test]
    async fn learned_direct_refusal_with_old_relay_prefers_relay_too_old_and_keeps_truthful_route()
    {
        use crate::content::{RawStream, StreamOpenError, StreamOpener};
        use crate::session::TransportHandle;
        use legion_proto::{HelloResult, PROTOCOL, VERSION};

        #[derive(Clone, Copy)]
        enum StudioFailure {
            AuthRefused,
            Unreachable,
        }

        struct OldRelayStreamOpener;

        impl StreamOpener for OldRelayStreamOpener {
            fn open_stream(
                &self,
                _cancel: CancellationToken,
            ) -> Pin<Box<dyn Future<Output = Result<RawStream, StreamOpenError>> + Send>>
            {
                Box::pin(async move {
                    let (client_in, mut server_out) = tokio::io::duplex(4 * 1024);
                    let (_server_in, client_out) = tokio::io::duplex(4 * 1024);
                    let stream_cancel = CancellationToken::new();
                    tokio::spawn(async move {
                        // Older relay omits `capabilities: ["stream.relay"]`.
                        let _ = server_out.write_all(b"{\"protocol\":1}\n").await;
                        let _ = server_out.shutdown().await;
                    });
                    Ok(RawStream {
                        reader: Box::new(client_in),
                        writer: Box::new(client_out),
                        stderr: None,
                        cancel: stream_cancel,
                        park: None,
                        guard: None,
                    })
                })
            }
        }

        struct OldRelayTransport;

        impl TransportHandle for OldRelayTransport {
            fn collect_exit_info(
                &mut self,
                _wait_limit: Duration,
            ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
                Box::pin(async { (Some(0), String::new()) })
            }

            fn close(
                self: Box<Self>,
                _grace: Duration,
            ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(async {})
            }

            fn stream_opener(&self) -> Option<Arc<dyn StreamOpener>> {
                Some(Arc::new(OldRelayStreamOpener))
            }
        }

        let failure_mode = Arc::new(Mutex::new(StudioFailure::AuthRefused));
        let opener: SessionOpener = {
            let failure_mode = Arc::clone(&failure_mode);
            Arc::new(move |entry, _, cancel| {
                let failure_mode = Arc::clone(&failure_mode);
                Box::pin(async move {
                    if entry.node == "studio" {
                        return match *failure_mode.lock().unwrap() {
                            StudioFailure::AuthRefused => Err(ErrorBody::new(
                                ErrorCode::Denied,
                                "The device key was rejected by studio.",
                            )
                            .with_machine("studio")
                            .with_details(json!({
                                "reason": crate::REASON_DEVICE_REMOVED_OR_UNKNOWN,
                            }))),
                            StudioFailure::Unreachable => Err(ErrorBody::new(
                                ErrorCode::Unreachable,
                                "studio could not be reached directly.",
                            )
                            .with_machine("studio")
                            .with_details(json!({
                                "reason": crate::REASON_UNREACHABLE,
                            }))),
                        };
                    }
                    let (client_in, mut server_out) = tokio::io::duplex(8 * 1024);
                    let (server_in, client_out) = tokio::io::duplex(8 * 1024);
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(server_in);
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let req: Request = serde_json::from_str(&line).unwrap();
                            let reply = if req.method == "hello" {
                                Response::ok(
                                    req.id,
                                    serde_json::to_value(HelloResult {
                                        node: "tower".to_owned(),
                                        node_explicit: None,
                                        node_id: None,
                                        version: VERSION.to_owned(),
                                        build: None,
                                        protocol: PROTOCOL,
                                        os: "linux".to_owned(),
                                        arch: "x86_64".to_owned(),
                                        systems: Vec::new(),
                                        system: None,
                                        boot_id: None,
                                    })
                                    .unwrap(),
                                )
                            } else {
                                Response::ok(req.id, json!({}))
                            };
                            let _ = server_out
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&reply).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            line.clear();
                        }
                    });
                    Session::open_transport(
                        client_in,
                        client_out,
                        Box::new(OldRelayTransport),
                        &entry.node,
                        None,
                        Duration::from_secs(5),
                        cancel,
                    )
                    .await
                    .map_err(|e| e.into_error())
                })
            })
        };

        let make_link = || {
            let mut studio = NodeLink::ssh(
                "studio",
                SshTarget {
                    hosts: vec!["studio.example.net".to_owned()],
                    port: 22,
                    user: "me".to_owned(),
                    host_keys: vec![test_host_key(202)],
                },
                Some("device:phone".to_owned()),
            );
            studio.origin = NodeOrigin::Learned;
            studio.learned_from = Some("tower".to_owned());
            Link::with_opener(
                LinkConfig {
                    device_key: Some("dummy".to_owned()),
                    nodes: vec![
                        NodeLink::ssh(
                            "tower",
                            SshTarget {
                                hosts: vec!["tower.example.net".to_owned()],
                                port: 22,
                                user: "me".to_owned(),
                                host_keys: vec![test_host_key(201)],
                            },
                            Some("device:phone".to_owned()),
                        ),
                        studio,
                    ],
                    forgotten_nodes: Vec::new(),
                    ratchet_memory: Vec::new(),
                },
                LinkOptions::default(),
                Arc::clone(&opener),
            )
        };

        let put_req = || PutRequest {
            path: "~/uploads/photo.jpg".to_owned(),
            size: 16,
            hash: format!("blake3:{}", "a".repeat(64)),
            mode: None,
            mtime: None,
            if_exists: crate::put::PutIfExists::Replace,
        };

        // 1. Learned direct refuses device key + old relay -> both `open_content` and `open_put`
        //    return `relay_too_old` with the direct refusal in `details.direct_error` and record
        //    `NotSyncedYet` (never `Direct`), both on first attempt and during unsynced backoff.
        {
            *failure_mode.lock().unwrap() = StudioFailure::AuthRefused;
            let link = make_link();

            for attempt in 1..=2 {
                let err = link
                    .open_content("studio", "~/file.txt", 0, None)
                    .await
                    .err()
                    .unwrap();
                assert_eq!(
                    err.code,
                    ErrorCode::Unsupported,
                    "attempt {attempt}: {err:?}"
                );
                assert_eq!(
                    err.message,
                    "tower needs an update before it can pass files along from studio."
                );
                let details = err.details.as_ref().expect("relay_too_old details");
                assert_eq!(details["reason"], json!(crate::REASON_RELAY_TOO_OLD));
                assert_eq!(details["direct_error"]["code"], json!("denied"));
                assert_eq!(
                    details["direct_error"]["details"]["reason"],
                    json!(crate::REASON_DEVICE_REMOVED_OR_UNKNOWN)
                );
                assert_eq!(
                    link.route_status().get("studio"),
                    Some(&MachineRouteStatus::NotSyncedYet {
                        introducer: Some("tower".to_owned()),
                        via: None,
                    }),
                    "attempt {attempt}: route_status must not report Direct"
                );
            }
            link.close().await;

            let link_put = make_link();
            for attempt in 1..=2 {
                let err = link_put.open_put("studio", put_req()).await.err().unwrap();
                assert_eq!(
                    err.code,
                    ErrorCode::Unsupported,
                    "put attempt {attempt}: {err:?}"
                );
                assert_eq!(
                    err.message,
                    "tower needs an update before it can pass files along from studio."
                );
                let details = err.details.as_ref().expect("relay_too_old details");
                assert_eq!(details["reason"], json!(crate::REASON_RELAY_TOO_OLD));
                assert_eq!(details["direct_error"]["code"], json!("denied"));
                assert_eq!(
                    details["direct_error"]["details"]["reason"],
                    json!(crate::REASON_DEVICE_REMOVED_OR_UNKNOWN)
                );
                assert_eq!(
                    link_put.route_status().get("studio"),
                    Some(&MachineRouteStatus::NotSyncedYet {
                        introducer: Some("tower".to_owned()),
                        via: None,
                    }),
                    "put attempt {attempt}: route_status must not report Direct"
                );
            }
            link_put.close().await;
        }

        // 2. Learned direct unreachable + old relay -> both `open_content` and `open_put` return
        //    `relay_too_old` with `details.direct_error.code == "unreachable"` and non-Direct
        //    route status.
        {
            *failure_mode.lock().unwrap() = StudioFailure::Unreachable;
            let link = make_link();
            let err = link
                .open_content("studio", "~/file.txt", 0, None)
                .await
                .err()
                .unwrap();
            assert_eq!(err.code, ErrorCode::Unsupported);
            let details = err.details.as_ref().unwrap();
            assert_eq!(details["reason"], json!(crate::REASON_RELAY_TOO_OLD));
            assert_eq!(details["direct_error"]["code"], json!("unreachable"));
            assert_ne!(
                link.route_status().get("studio"),
                Some(&MachineRouteStatus::Direct)
            );
            link.close().await;

            let link_put = make_link();
            let err = link_put.open_put("studio", put_req()).await.err().unwrap();
            assert_eq!(err.code, ErrorCode::Unsupported);
            let details = err.details.as_ref().unwrap();
            assert_eq!(details["reason"], json!(crate::REASON_RELAY_TOO_OLD));
            assert_eq!(details["direct_error"]["code"], json!("unreachable"));
            assert_ne!(
                link_put.route_status().get("studio"),
                Some(&MachineRouteStatus::Direct)
            );
            link_put.close().await;
        }
    }

    #[tokio::test]
    async fn open_content_with_policy_pins_relay_and_direct_routes() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let tower_down = Arc::new(AtomicBool::new(false));
        let other_hits = Arc::new(AtomicUsize::new(0));
        let studio_down = Arc::new(AtomicBool::new(false));

        struct TaggedRelayStreamOpener {
            peer: String,
            payload: Vec<u8>,
            hits: Option<Arc<AtomicUsize>>,
        }

        impl crate::content::StreamOpener for TaggedRelayStreamOpener {
            fn open_stream(
                &self,
                _cancel: CancellationToken,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<crate::content::RawStream, StreamOpenError>>
                        + Send
                        + '_,
                >,
            > {
                let peer = self.peer.clone();
                let payload = self.payload.clone();
                let hits = self.hits.clone();
                Box::pin(async move {
                    if let Some(h) = hits {
                        h.fetch_add(1, Ordering::SeqCst);
                    }
                    let (client_in, mut server_out) = tokio::io::duplex(16 * 1024);
                    let (server_in, client_out) = tokio::io::duplex(16 * 1024);
                    tokio::spawn(async move {
                        let greeting = json!({
                            "protocol": 1,
                            "capabilities": [CAP_STREAM_RELAY],
                        });
                        let _ = server_out
                            .write_all(format!("{greeting}\n").as_bytes())
                            .await;
                        let mut reader = BufReader::new(server_in);
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let inner = if req["op"] == "relay" {
                            &req["request"]
                        } else {
                            &req
                        };
                        let offset = inner["offset"].as_u64().unwrap_or(0) as usize;
                        let len = inner
                            .get("length")
                            .and_then(Value::as_u64)
                            .map(|n| n as usize)
                            .unwrap_or(payload.len().saturating_sub(offset))
                            .min(payload.len().saturating_sub(offset));
                        let ready = json!({
                            "size": payload.len(),
                            "offset": offset,
                            "length": len,
                            "mtime": { "secs": 1_700_000_000i64, "nanos": 0u32 },
                            "file_id": if peer == "other-hub" { 2u64 } else { 1u64 },
                        });
                        let _ = server_out.write_all(format!("{ready}\n").as_bytes()).await;
                        let _ = server_out.write_all(&payload[offset..offset + len]).await;
                        let _ = server_out.shutdown().await;
                    });
                    Ok(crate::content::RawStream {
                        reader: Box::new(client_in),
                        writer: Box::new(client_out),
                        stderr: None,
                        cancel: CancellationToken::new(),
                        park: None,
                        guard: None,
                    })
                })
            }
        }

        struct PolicyTransport(Arc<dyn crate::content::StreamOpener>);
        impl crate::session::TransportHandle for PolicyTransport {
            fn collect_exit_info(
                &mut self,
                _: Duration,
            ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
                Box::pin(async { (Some(0), String::new()) })
            }
            fn close(self: Box<Self>, _: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(async {})
            }
            fn stream_opener(&self) -> Option<Arc<dyn crate::content::StreamOpener>> {
                Some(Arc::clone(&self.0))
            }
        }

        let opener: SessionOpener = {
            let tower_down = Arc::clone(&tower_down);
            let other_hits = Arc::clone(&other_hits);
            let studio_down = Arc::clone(&studio_down);
            Arc::new(move |entry, _, cancel| {
                let tower_down = Arc::clone(&tower_down);
                let other_hits = Arc::clone(&other_hits);
                let studio_down = Arc::clone(&studio_down);
                Box::pin(async move {
                    if entry.node == "tower" && tower_down.load(Ordering::SeqCst) {
                        return Err(ErrorBody::new(
                            ErrorCode::Unreachable,
                            "Can't reach tower right now.",
                        )
                        .with_machine("tower"));
                    }
                    if entry.node == "studio" && studio_down.load(Ordering::SeqCst) {
                        return Err(ErrorBody::new(
                            ErrorCode::Unreachable,
                            "Can't reach studio right now.",
                        )
                        .with_machine("studio"));
                    }
                    let (client_in, mut server_out) = tokio::io::duplex(16 * 1024);
                    let (server_in, client_out) = tokio::io::duplex(16 * 1024);
                    let node_name = entry.node.clone();
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(server_in);
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let req: legion_proto::Request = serde_json::from_str(&line).unwrap();
                            let reply = legion_proto::Response::ok(
                                req.id,
                                serde_json::to_value(legion_proto::HelloResult {
                                    node: node_name.clone(),
                                    node_explicit: None,
                                    node_id: None,
                                    version: legion_proto::VERSION.to_owned(),
                                    build: None,
                                    protocol: legion_proto::PROTOCOL,
                                    os: "linux".to_owned(),
                                    arch: "x86_64".to_owned(),
                                    systems: vec![],
                                    system: None,
                                    boot_id: None,
                                })
                                .unwrap(),
                            );
                            let _ = server_out
                                .write_all(
                                    format!("{}\n", serde_json::to_string(&reply).unwrap())
                                        .as_bytes(),
                                )
                                .await;
                            line.clear();
                        }
                    });
                    let (payload, hits) = match entry.node.as_str() {
                        "tower" => (b"studio-via-tower".to_vec(), None),
                        "other-hub" => (b"studio-via-other".to_vec(), Some(other_hits)),
                        _ => (b"studio-direct-ok".to_vec(), None),
                    };
                    Session::open_transport(
                        client_in,
                        client_out,
                        Box::new(PolicyTransport(Arc::new(TaggedRelayStreamOpener {
                            peer: entry.node.clone(),
                            payload,
                            hits,
                        }))),
                        &entry.node,
                        None,
                        Duration::from_secs(5),
                        cancel,
                    )
                    .await
                    .map_err(|e| e.into_error())
                })
            })
        };

        let link = Link::with_opener(
            LinkConfig {
                nodes: vec![
                    NodeLink::ssh(
                        "tower",
                        SshTarget {
                            hosts: vec!["192.0.2.1".to_owned()],
                            port: 22,
                            user: "me".to_owned(),
                            host_keys: vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITowerPinKey000000000000000000000000000000000".to_owned()],
                        },
                        Some("device:phone".to_owned()),
                    ),
                    NodeLink::ssh(
                        "other-hub",
                        SshTarget {
                            hosts: vec!["192.0.2.2".to_owned()],
                            port: 22,
                            user: "me".to_owned(),
                            host_keys: vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtherPinKey000000000000000000000000000000000".to_owned()],
                        },
                        Some("device:phone".to_owned()),
                    ),
                ],
                ..LinkConfig::default()
            },
            LinkOptions::default(),
            opener,
        );

        // 1. RelayOnly("tower") reads via tower.
        let mut s1 = link
            .open_content_with_policy(
                "studio",
                "/home/me/f.bin",
                0,
                None,
                ContentRoutePolicy::RelayOnly("tower".to_owned()),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            s1.route(),
            &Route::Relay {
                via: "tower".to_owned()
            }
        );
        let mut buf = Vec::new();
        s1.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"studio-via-tower");
        assert_eq!(other_hits.load(Ordering::SeqCst), 0);

        // 2. When tower goes down, RelayOnly("tower") fails with Unreachable and NEVER falls back
        //    to `other-hub`.
        tower_down.store(true, Ordering::SeqCst);
        link.close().await;
        let err = link
            .open_content_with_policy(
                "studio",
                "/home/me/f.bin",
                0,
                None,
                ContentRoutePolicy::RelayOnly("tower".to_owned()),
                CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.code, ErrorCode::Unreachable, "{err:?}");
        assert_eq!(err.machine.as_deref(), Some("tower"));
        assert_eq!(
            other_hits.load(Ordering::SeqCst),
            0,
            "pinned relay must never fall back to another paired machine"
        );

        // 3. DirectOnly never falls back to `other-hub` when direct `studio` is unreachable.
        let mut learned = NodeLink::ssh(
            "studio",
            SshTarget {
                hosts: vec!["192.0.2.3".to_owned()],
                port: 22,
                user: "me".to_owned(),
                host_keys: vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIStudioPinKey00000000000000000000000000000000".to_owned()],
            },
            Some("device:phone".to_owned()),
        );
        learned.origin = NodeOrigin::Learned;
        learned.learned_from = Some("tower".to_owned());
        link.upsert_node(learned);

        studio_down.store(true, Ordering::SeqCst);
        let err = link
            .open_content_with_policy(
                "studio",
                "/home/me/f.bin",
                0,
                None,
                ContentRoutePolicy::DirectOnly,
                CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.code, ErrorCode::Unreachable, "{err:?}");
        assert_eq!(err.machine.as_deref(), Some("studio"));
        assert_eq!(other_hits.load(Ordering::SeqCst), 0);

        // 4. DirectOrRelay("tower") when both studio and tower are down also never touches other-hub.
        let err = link
            .open_content_with_policy(
                "studio",
                "/home/me/f.bin",
                0,
                None,
                ContentRoutePolicy::DirectOrRelay("tower".to_owned()),
                CancellationToken::new(),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(err.code, ErrorCode::Unreachable, "{err:?}");
        assert_eq!(other_hits.load(Ordering::SeqCst), 0);

        link.close().await;
    }

    #[cfg(feature = "ssh")]
    #[tokio::test]
    async fn concurrent_pair_and_restore_for_same_node_are_serialised_with_busy_while_other_node_proceeds()
     {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;

        use crate::invite::Invite;
        use crate::key::DeviceKey;

        let host_key = DeviceKey::from_seed([11u8; 32])
            .public_key_line("host")
            .unwrap();
        let make_invite = |node: &str, id: &str, principal: &str| -> String {
            Invite {
                v: 1,
                id: id.to_owned(),
                node: node.to_owned(),
                hosts: vec![format!("{node}.example.net")],
                port: 22,
                user: "me".to_owned(),
                host_keys: vec![host_key.clone()],
                key: STANDARD.encode([22u8; 32]),
                principal: principal.to_owned(),
                expires: "2026-11-24T12:00:00Z".to_owned(),
            }
            .encode()
            .unwrap()
        };

        let device_key = DeviceKey::from_seed([33u8; 32]).to_openssh().unwrap();
        let link = Link::new(LinkConfig {
            device_key: Some(device_key),
            ..LinkConfig::default()
        });

        let inv_tower_1 = make_invite("tower", "inv-tower-1", "device:phone1");
        let inv_tower_2 = make_invite("tower", "inv-tower-2", "device:phone2");
        let inv_pi = make_invite("pi", "inv-pi-1", "device:phone-pi");

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let started_c = Arc::clone(&started);
        let release_c = Arc::clone(&release);
        let link_c = link.clone();
        let inv_tower_1_c = inv_tower_1.clone();
        let first_task = tokio::spawn(async move {
            link_c
                .pair_with(
                    &inv_tower_1_c,
                    "phone1",
                    CancellationToken::new(),
                    move |invite, _key, name, _timeouts, _allow, _cancel| async move {
                        started_c.notify_one();
                        release_c.notified().await;
                        Ok(Enrolled {
                            node: invite.node.clone(),
                            principal: invite.principal.clone(),
                            role: "operator".to_owned(),
                            device: name,
                            target: invite.target(),
                            fleet: BTreeMap::new(),
                            not_synced_to: Vec::new(),
                            sync_command: None,
                            recovered: false,
                        })
                    },
                )
                .await
        });

        // Wait until first pairing is actively in flight for `tower`.
        started.notified().await;

        // 1. Concurrent `pair` for the SAME machine (`tower`) MUST refuse immediately with Busy
        //    and DETAIL_SENT = false, without ever entering `enrol_fn`.
        let second_entered = Arc::new(AtomicBool::new(false));
        let second_entered_c = Arc::clone(&second_entered);
        let busy_pair = link
            .pair_with(
                &inv_tower_2,
                "phone2",
                CancellationToken::new(),
                move |invite, _key, name, _timeouts, _allow, _cancel| async move {
                    second_entered_c.store(true, Ordering::SeqCst);
                    Ok(Enrolled {
                        node: invite.node.clone(),
                        principal: invite.principal.clone(),
                        role: "operator".to_owned(),
                        device: name,
                        target: invite.target(),
                        fleet: BTreeMap::new(),
                        not_synced_to: Vec::new(),
                        sync_command: None,
                        recovered: false,
                    })
                },
            )
            .await
            .expect_err("concurrent pair for same node must fail with Busy");
        assert_eq!(busy_pair.code, ErrorCode::Busy, "{busy_pair:?}");
        assert_eq!(busy_pair.machine.as_deref(), Some("tower"));
        assert_eq!(
            busy_pair
                .details
                .as_ref()
                .and_then(|d| d.get(crate::DETAIL_SENT)),
            Some(&json!(false))
        );
        assert!(
            !second_entered.load(Ordering::SeqCst),
            "second pair for same node must never enter enrol_fn while first is in flight"
        );

        // 2. Concurrent `restore_pairing` for the SAME machine (`tower`) MUST also refuse with Busy.
        let busy_restore = link
            .restore_pairing(&inv_tower_2, "", "phone2", CancellationToken::new())
            .await
            .expect_err("concurrent restore_pairing for same node must fail with Busy");
        assert_eq!(busy_restore.code, ErrorCode::Busy, "{busy_restore:?}");
        assert_eq!(
            busy_restore
                .details
                .as_ref()
                .and_then(|d| d.get(crate::DETAIL_SENT)),
            Some(&json!(false))
        );

        // 3. Pairing a DIFFERENT machine (`pi`) concurrently MUST still proceed unblocked.
        let pi_ok = link
            .pair_with(
                &inv_pi,
                "phone-pi",
                CancellationToken::new(),
                |invite, _key, name, _timeouts, _allow, _cancel| async move {
                    Ok(Enrolled {
                        node: invite.node.clone(),
                        principal: invite.principal.clone(),
                        role: "operator".to_owned(),
                        device: name,
                        target: invite.target(),
                        fleet: BTreeMap::new(),
                        not_synced_to: Vec::new(),
                        sync_command: None,
                        recovered: false,
                    })
                },
            )
            .await
            .expect("pairing a different node must not be blocked");
        assert_eq!(pi_ok.node, "pi");
        assert_eq!(pi_ok.principal, "device:phone-pi");

        // 4. Release first `tower` pairing: succeeds and stores `device:phone1`.
        release.notify_one();
        let tower_first = first_task.await.unwrap().unwrap();
        assert_eq!(tower_first.principal, "device:phone1");
        assert_eq!(
            link.config()
                .node("tower")
                .and_then(|n| n.principal.clone()),
            Some("device:phone1".to_owned())
        );

        // 5. Once finished, a sequential pairing for `tower` is allowed again.
        let tower_second = link
            .pair_with(
                &inv_tower_2,
                "phone2",
                CancellationToken::new(),
                |invite, _key, name, _timeouts, _allow, _cancel| async move {
                    Ok(Enrolled {
                        node: invite.node.clone(),
                        principal: invite.principal.clone(),
                        role: "operator".to_owned(),
                        device: name,
                        target: invite.target(),
                        fleet: BTreeMap::new(),
                        not_synced_to: Vec::new(),
                        sync_command: None,
                        recovered: false,
                    })
                },
            )
            .await
            .expect("sequential pair after first completes must succeed");
        assert_eq!(tower_second.principal, "device:phone2");
        assert_eq!(
            link.config()
                .node("tower")
                .and_then(|n| n.principal.clone()),
            Some("device:phone2".to_owned())
        );
        link.close().await;
    }

    #[tokio::test]
    async fn upsert_node_preserves_sealed_ratchet_across_repair_while_forget_resets_it() {
        let target = crate::SshTarget {
            hosts: vec!["192.0.2.10".to_owned()],
            port: 22,
            user: "me".to_owned(),
            host_keys: vec![
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea"
                    .to_owned(),
            ],
        };
        let mut cfg = LinkConfig::default();
        let mut initial = NodeLink::ssh("studio", target.clone(), None);
        initial.sealed = true;
        cfg.upsert_node(initial);
        assert!(cfg.node("studio").unwrap().sealed);

        // In-place re-pair / upsert with `sealed: false` must preserve the ratchet.
        let repaired = NodeLink::ssh("studio", target.clone(), None);
        assert!(!repaired.sealed);
        cfg.upsert_node(repaired);
        assert!(
            cfg.node("studio").unwrap().sealed,
            "upsert_node on an SSH target must preserve existing.sealed"
        );

        // Forgetting the node clears the entry so a subsequent re-pair starts with sealed = false.
        let link = Link::new(cfg);
        link.forget("studio").await;
        assert!(link.config().node("studio").is_none());
        link.upsert_node(NodeLink::ssh("studio", target, None));
        assert!(
            !link.config().node("studio").unwrap().sealed,
            "forget followed by re-pair must reset the sealed ratchet"
        );
    }

    /// A `tower` relay that answers every unsealed relay call, tools listing and stream, counting
    /// each in `relay_calls`, while `studio` cannot be reached directly. `on_studio_direct` runs on
    /// each direct attempt to `studio`, before that attempt fails, and `on_relay_answer` each time
    /// `tower` answers for another machine, before it answers.
    fn unsealed_tower_opener(
        relay_calls: Arc<AtomicUsize>,
        on_studio_direct: Arc<dyn Fn() + Send + Sync>,
        on_relay_answer: Arc<dyn Fn() + Send + Sync>,
    ) -> SessionOpener {
        Arc::new(move |entry, _, cancel| {
            let calls = Arc::clone(&relay_calls);
            let on_studio_direct = Arc::clone(&on_studio_direct);
            let on_answer = Arc::clone(&on_relay_answer);
            Box::pin(async move {
                if entry.node == "studio" {
                    on_studio_direct();
                    return Err(ErrorBody::new(
                        ErrorCode::Unreachable,
                        "direct studio unreachable",
                    )
                    .with_machine("studio"));
                }
                // `tower` answers whatever reaches it, so no counted call means no route to a
                // ratcheted `studio` went through it unsealed.
                let (client, server) = tokio::io::duplex(64 * 1024);
                let (client_r, client_w) = tokio::io::split(client);
                let (server_r, mut server_w) = tokio::io::split(server);
                let node_name = entry.node.clone();
                let calls_rpc = Arc::clone(&calls);
                let on_answer_rpc = Arc::clone(&on_answer);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: Request = serde_json::from_str(&line).unwrap();
                        let resp = match req.method.as_str() {
                            method::HELLO => Response::ok(
                                req.id,
                                json!({
                                    "node": node_name,
                                    "version": "0.1.0",
                                    "protocol": 1,
                                    "os": "linux",
                                    "arch": "x86_64",
                                    "systems": [],
                                }),
                            ),
                            method::TOOLS | method::CALL => {
                                calls_rpc.fetch_add(1, Ordering::SeqCst);
                                on_answer_rpc();
                                Response::ok(req.id, json!({"node": "studio", "tools": []}))
                            }
                            _ => Response::ok(req.id, json!({})),
                        };
                        let mut out = serde_json::to_vec(&resp).unwrap();
                        out.push(b'\n');
                        if server_w.write_all(&out).await.is_err() {
                            break;
                        }
                    }
                });

                struct CountingRelayHandle {
                    calls: Arc<AtomicUsize>,
                    on_answer: Arc<dyn Fn() + Send + Sync>,
                }
                struct CountingRelayStreamOpener {
                    calls: Arc<AtomicUsize>,
                    on_answer: Arc<dyn Fn() + Send + Sync>,
                }
                impl crate::content::StreamOpener for CountingRelayStreamOpener {
                    fn open_stream(
                        &self,
                        _cancel: CancellationToken,
                    ) -> Pin<
                        Box<
                            dyn Future<
                                    Output = Result<
                                        crate::content::RawStream,
                                        crate::content::StreamOpenError,
                                    >,
                                > + Send
                                + '_,
                        >,
                    > {
                        let calls = Arc::clone(&self.calls);
                        let on_answer = Arc::clone(&self.on_answer);
                        Box::pin(async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            on_answer();
                            let (c_r, mut s_w) = tokio::io::duplex(4096);
                            let (mut s_r, c_w) = tokio::io::duplex(4096);
                            tokio::spawn(async move {
                                let _ = s_w
                                    .write_all(
                                        b"{\"protocol\":1,\"capabilities\":[\"stream.relay\"]}\n",
                                    )
                                    .await;
                                let mut line = String::new();
                                let mut br = BufReader::new(&mut s_r);
                                if br.read_line(&mut line).await.is_ok() {
                                    if line.contains("\"put\"") {
                                        let _ = s_w.write_all(b"{\"offset\":0}\n").await;
                                    } else {
                                        let _ = s_w
                                            .write_all(
                                                b"{\"size\":4,\"offset\":0,\"length\":4,\"mtime\":{\"secs\":1,\"nanos\":0}}\nabcd",
                                            )
                                            .await;
                                    }
                                }
                            });
                            Ok(crate::content::RawStream {
                                reader: Box::new(c_r),
                                writer: Box::new(c_w),
                                stderr: None,
                                cancel: CancellationToken::new(),
                                park: None,
                                guard: None,
                            })
                        })
                    }
                }
                impl crate::session::TransportHandle for CountingRelayHandle {
                    fn collect_exit_info(
                        &mut self,
                        _wait_limit: Duration,
                    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>>
                    {
                        Box::pin(async { (Some(0), String::new()) })
                    }
                    fn close(
                        self: Box<Self>,
                        _grace: Duration,
                    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                        Box::pin(async {})
                    }
                    fn stream_opener(&self) -> Option<Arc<dyn crate::content::StreamOpener>> {
                        Some(Arc::new(CountingRelayStreamOpener {
                            calls: Arc::clone(&self.calls),
                            on_answer: Arc::clone(&self.on_answer),
                        }))
                    }
                }

                Session::open_transport(
                    client_r,
                    client_w,
                    Box::new(CountingRelayHandle { calls, on_answer }),
                    &entry.node,
                    None,
                    Duration::from_secs(5),
                    cancel,
                )
                .await
                .map_err(|err| err.into_error())
            })
        })
    }

    fn studio_entry(sealed: bool) -> NodeLink {
        let mut studio = NodeLink::ssh(
            "studio",
            crate::SshTarget {
                hosts: vec!["192.0.2.10".to_owned()],
                port: 22,
                user: "me".to_owned(),
                host_keys: vec!["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINdamAGCsQq31Uv+08lkBzoO4XLz2qYjJa8CGmj3B1Ea".to_owned()],
            },
            None,
        );
        studio.sealed = sealed;
        studio
    }

    #[tokio::test]
    async fn ratcheted_node_without_device_key_never_falls_back_to_unsealed_relay() {
        use crate::put::{PutIfExists, PutRequest};

        let relay_calls = Arc::new(AtomicUsize::new(0));
        let opener =
            unsealed_tower_opener(Arc::clone(&relay_calls), Arc::new(|| {}), Arc::new(|| {}));

        // No device key, so `seal_eligible == false` even though `studio.sealed == true` and the
        // paired relay `tower` is reachable.
        let mut cfg = LinkConfig {
            device_key: None,
            ..LinkConfig::default()
        };
        cfg.upsert_node(NodeLink::local("tower", "/usr/local/bin/legion"));
        cfg.upsert_node(studio_entry(true));

        let link = Link::with_opener(cfg, LinkOptions::default(), opener);

        assert!(
            link.call_machine("studio", "meta.whoami", json!({}), |_| {})
                .await
                .is_err(),
            "ratcheted studio without device_key must not fall back to unsealed relay on call_machine"
        );
        assert!(
            link.tools_machine("studio").await.is_err(),
            "ratcheted studio without device_key must not fall back to unsealed relay on tools_machine"
        );
        assert!(
            link.open_content("studio", "~/file.bin", 0, None)
                .await
                .is_err(),
            "ratcheted studio without device_key must not fall back to unsealed relay on open_content"
        );
        assert!(
            link.open_put(
                "studio",
                PutRequest {
                    path: "~/file.bin".to_owned(),
                    size: 4,
                    hash: format!("blake3:{}", "0".repeat(64)),
                    mode: None,
                    mtime: None,
                    if_exists: PutIfExists::Replace,
                },
            )
            .await
            .is_err(),
            "ratcheted studio without device_key must not fall back to unsealed relay on open_put"
        );
        assert_eq!(
            relay_calls.load(Ordering::SeqCst),
            0,
            "ratcheted node must never send a single unsealed relay request to tower"
        );
        link.close().await;
    }

    /// When the mock engages `studio`'s ratchet, as if another call had just completed a sealed
    /// session to it.
    #[derive(Clone, Copy)]
    enum RatchetStudio {
        /// During the failing direct attempt on `studio`.
        OnDirectAttempt,
        /// While `tower` answers for `studio` over the unsealed relay.
        WhileRelayAnswers,
    }

    /// A link without a device key to the relay `tower` and to `studio`, not yet ratcheted, whose
    /// ratchet engages `when`.
    fn link_that_ratchets_studio(relay_calls: &Arc<AtomicUsize>, when: RatchetStudio) -> Link {
        let cell: Arc<std::sync::OnceLock<Link>> = Arc::new(std::sync::OnceLock::new());
        let ratchet: Arc<dyn Fn() + Send + Sync> = {
            let cell = Arc::clone(&cell);
            Arc::new(move || {
                if let Some(link) = cell.get() {
                    link.upsert_node(studio_entry(true));
                }
            })
        };
        let never: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let (on_direct, on_answer) = match when {
            RatchetStudio::OnDirectAttempt => (ratchet, never),
            RatchetStudio::WhileRelayAnswers => (never, ratchet),
        };
        let opener = unsealed_tower_opener(Arc::clone(relay_calls), on_direct, on_answer);
        let mut cfg = LinkConfig {
            device_key: None,
            ..LinkConfig::default()
        };
        cfg.upsert_node(NodeLink::local("tower", "/usr/local/bin/legion"));
        cfg.upsert_node(studio_entry(false));
        let link = Link::with_opener(cfg, LinkOptions::default(), opener);
        let _ = cell.set(link.clone());
        link
    }

    /// Calls `studio`, lists its tools, reads from it and uploads to it, each on a fresh
    /// [`link_that_ratchets_studio`], and returns how each route ended, by name.
    async fn every_route_to_studio(
        relay_calls: &Arc<AtomicUsize>,
        when: RatchetStudio,
    ) -> Vec<(&'static str, Result<(), ErrorBody>)> {
        use crate::put::{PutIfExists, PutRequest};

        let mut outcomes = Vec::new();
        for route in ["call_machine", "tools_machine", "open_content", "open_put"] {
            let link = link_that_ratchets_studio(relay_calls, when);
            let outcome = match route {
                "call_machine" => link
                    .call_machine("studio", "meta.whoami", json!({}), |_| {})
                    .await
                    .map(drop),
                "tools_machine" => link.tools_machine("studio").await.map(drop),
                "open_content" => link
                    .open_content("studio", "~/file.bin", 0, None)
                    .await
                    .map(drop),
                _ => link
                    .open_put(
                        "studio",
                        PutRequest {
                            path: "~/file.bin".to_owned(),
                            size: 4,
                            hash: format!("blake3:{}", "0".repeat(64)),
                            mode: None,
                            mtime: None,
                            if_exists: PutIfExists::Replace,
                        },
                    )
                    .await
                    .map(drop),
            };
            assert!(
                link.config().node("studio").is_some_and(|n| n.sealed),
                "{route}: studio never ratcheted"
            );
            link.close().await;
            outcomes.push((route, outcome));
        }
        outcomes
    }

    /// The ratchet can engage while a call is already past its entry checks, as when another call
    /// completes a sealed session to the same machine. Here `studio` ratchets during the failing
    /// direct attempt, so every route must read the ratchet again and keep off the unsealed relay.
    #[tokio::test]
    async fn a_ratchet_engaged_during_the_call_keeps_every_route_off_the_unsealed_relay() {
        let relay_calls = Arc::new(AtomicUsize::new(0));
        for (route, outcome) in
            every_route_to_studio(&relay_calls, RatchetStudio::OnDirectAttempt).await
        {
            assert!(outcome.is_err(), "{route} answered: {outcome:?}");
        }
        assert_eq!(relay_calls.load(Ordering::SeqCst), 0);
    }

    /// Here `studio` ratchets while `tower` handles a request for it unsealed: a call or tools
    /// listing already written to `tower` finishes there (the in-flight rule), while a stream
    /// whose channel `tower` is still opening has written nothing yet, so its request is kept
    /// from `tower` and the open fails unsent with `seal_required`, since `studio` has no route
    /// of its own and no sealed one can be asked for without a device key.
    #[tokio::test]
    async fn a_ratchet_engaged_while_the_relay_answers_lets_only_written_requests_finish() {
        let relay_calls = Arc::new(AtomicUsize::new(0));
        for (route, outcome) in
            every_route_to_studio(&relay_calls, RatchetStudio::WhileRelayAnswers).await
        {
            match route {
                "call_machine" | "tools_machine" => {
                    assert!(outcome.is_ok(), "{route}: {outcome:?}")
                }
                _ => {
                    let err = outcome.expect_err(route);
                    assert_eq!(err.machine.as_deref(), Some("studio"), "{route}: {err:?}");
                    assert!(is_unsent(&err), "{route}: {err:?}");
                    assert_eq!(
                        err.details.as_ref().and_then(|d| d.get("reason")),
                        Some(&json!(crate::REASON_SEAL_REQUIRED)),
                        "{route}: {err:?}"
                    );
                }
            }
        }
        assert_eq!(relay_calls.load(Ordering::SeqCst), 4);
    }
}

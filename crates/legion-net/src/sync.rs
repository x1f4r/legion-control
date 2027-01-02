//! Shared configuration synchronisation across the fleet (`fleet.sync`, `config.list`,
//! `config.read`, `config.write`).
//!
//! Only the shared configuration documents (`devices.toml`, `fleet.toml`, `policy.toml`,
//! `projects.toml`, and validated files under `tools.d/<name>.toml`) may be read, written, or
//! synchronised here; machine-local files such as `node.toml` and `tokens.toml` are always
//! refused.
//!
//! A revision counter cannot distinguish "newer" from "diverged", so each node keeps a small JSON
//! sidecar under `<state_dir>/sync/sidecars/` recording the BLAKE3 content hash last synchronised
//! with each peer. `devices.toml` is a commutative mergeable registry (tombstones always win) that
//! merges cleanly in both directions without conflict and reconciles `device:*` principals and
//! `authorized_keys` on the receiving node. Other writes are validated by the receiving node's own
//! strict loader before replacing anything, backed up to `<state_dir>/sync/backups/`, written
//! atomically, and recorded in the audit log with hashes before and after.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use legion_core::config::{
    InsertNodeName, NodeFile, NodeName, insert_node_name, parse, read_regular_file,
    write_atomically,
};
use legion_core::policy::{OWNER, Policy, describe_unread_rules};
use legion_core::{
    BoxFuture, Ctx, EventSink, LazySpec, NoArgs, Registry, Tool, ToolError, input_schema,
    parse_args,
};
use legion_os::OsError;
use legion_os::lock::{FileLock, LockMode};
use legion_proto::{Effect, ErrorBody, ErrorCode, ToolSpec};
use legion_tools::device::registry::{
    DEVICES_VERSION, DeviceRegistryPushAudit, DevicesFile, MergeApplyError, MergeChange,
    apply_devices_merge_blocking, merge_devices, preserve_local_confirmations,
    rewrite_tombstones_from_local,
};
use legion_tools::device::sessions::{
    DEFAULT_TERMINATE_GRACE, terminate_device_sessions_for_target,
};
use legion_tools::ext::def::parse_toml as parse_extension_toml;
#[cfg(test)]
use legion_tools::fav::FavoriteRecord;
use legion_tools::fav::{
    FavoritesFile, MAX_FAVORITES_BYTES, apply_favorites_merge_blocking, build_time_floor,
    compact_favorites, favorite_id, favorites_size_limit_error, merge_favorites,
    parse_favorites_bytes, rewrite_favorite_incarnation, sanitize_received_favorites,
};
use legion_tools::proj::ProjectsFile;
use legion_xfer::hash::{Hash, hash_bytes};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item};

use crate::config::FleetFile;
use crate::pool::{Fleet, is_name_mismatch_error, name_mismatch_error};
use crate::state::ReportedNode;

/// Fixed shared configuration documents synced across machines.
pub const FIXED_SHARED_DOCUMENTS: [&str; 5] = [
    "devices.toml",
    "favorites.toml",
    "fleet.toml",
    "policy.toml",
    "projects.toml",
];

/// Maximum per-machine timeout accepted by `fleet.sync` (5 minutes).
const MAX_SYNC_TIMEOUT_S: f64 = 300.0;

/// Maximum size of a single configuration document accepted by `config.write` (1 MiB).
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;

/// Longest time to wait for the configuration or sidecar file lock.
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Directory prefix for shared extension tool files.
const TOOLS_D_PREFIX: &str = "tools.d/";

/// Maximum length of a `tools.d` file name (including `.toml`).
const MAX_TOOLS_D_NAME: usize = 128;

/// Registers `config.list`, `config.read`, `config.write`, and `fleet.sync`.
pub(crate) fn register(registry: &mut Registry, fleet: Fleet) {
    registry.add_fn(
        "config.list",
        Effect::Admin,
        "List the shared configuration documents present on this node (devices.toml, favorites.toml, fleet.toml, policy.toml, projects.toml, and files in tools.d/). Machine-local files (node.toml, tokens.toml) are never included.",
        config_list,
    );
    registry.add_fn(
        "config.read",
        Effect::Admin,
        "Read one shared configuration document (devices.toml, favorites.toml, fleet.toml, policy.toml, projects.toml, or tools.d/<name>.toml) and its BLAKE3 content hash. Refuses machine-local files such as node.toml and tokens.toml.",
        config_read,
    );
    registry.add_fn(
        "config.write",
        Effect::Admin,
        "Validate and atomically update one shared configuration document (devices.toml, favorites.toml, fleet.toml, policy.toml, projects.toml, or tools.d/<name>.toml), keeping the previous version as a backup in the state directory and recording the hash before and after in the audit log. Writing devices.toml directly requires the owner role on this node: it merges incoming entries with local paired devices (tombstones always win and rewrite identity fields from matching local entries), reconciles registry-owned device:* principals (marked with `device = \"<pairing id>\"` in policy.toml) without touching shared or unmarked principals, updates authorized_keys, and ends active sessions for newly removed devices. Writing favorites.toml merges incoming entries and tombstones field by field (newer stamp wins, tombstones win and expire after 90 days) without requiring the owner role, strictly validating and size-bounding the file. Writing policy.toml changes who may do what on this machine, so any role allowed to call config.write (including effect:admin) is as strong as owner. A policy.toml with a rule that this version cannot read, such as a misspelt one, is refused unless the file already has that rule or `accept_unread=true` is passed, and is then written with a warning that says what the rule costs. Refuses invalid documents before replacing anything, refuses mismatched expect_hash or expect_absent (when a file already exists) with conflict, and refuses machine-local files such as node.toml and tokens.toml.",
        config_write,
    );
    registry.add(SyncTool::<ConfigSetNameArgs, ConfigSetNameResult, _>::new(
        "config.set_name",
        Effect::Admin,
        "Set `name = \"<name>\"` in this node's `node.toml` when `node.toml` does not exist or omits `name`, keeping every other byte in the file unchanged (preserving a UTF-8 BOM and line endings). When `node.toml` already sets `<name>`, changes nothing. Never writes through symbolic links (refuses with `conflict`, `details.kind = \"linked_config\"`), never overwrites a different explicit `name` (`conflict`, `details.kind = \"name_mismatch\"`), refuses `caller` equal to `name` (`conflict`), and refuses before writing anything if `fleet.toml` exists but cannot be read or parsed. Validates, prepares, and backs up `projects.toml`, `favorites.toml`, and `node.toml` before writing (`projects.toml` and `favorites.toml` first with their own audit entries, `node.toml` last) under lock, moving matching `[projects.<name>.on]` entries and `favorites.toml` entries to the new name without overwriting existing entries or moving entries whose old name is listed as another machine in this node's own `fleet.toml` (reporting moved entries and conflicts). Atomic replacement requires write permission on the config directory rather than on `node.toml`, `projects.toml`, or `favorites.toml` itself, so a read-only regular file in a writable config directory is replaced.",
        fleet.clone(),
        |fleet, ctx, args| Box::pin(config_set_name(fleet, ctx, args)),
    ));
    registry.add(SyncTool::<SyncArgs, SyncResult, _>::new(
        "fleet.sync",
        Effect::Admin,
        "Compare, push, or pull shared configuration documents (devices.toml, favorites.toml, fleet.toml, policy.toml, projects.toml, and tools.d/*.toml) across machines in fleet.toml using per-peer BLAKE3 sync sidecars to detect conflicts, and check each machine's reported node name against its fleet name. Naming is decided only after every target machine has answered so two fleet entries pointing at the same node never race to rename it: when two or more entries report the same `node_id`, none of them renames the node and each reports `ambiguous`. A node that reports no `node_id` (older Legion or an unwritable state directory) is never renamed and reports `name_mismatch`. For unambiguous machines with a `node_id` whose name differs and is host-derived (no explicit `name` in node.toml), `direction=push` sets `name = \"<fleet name>\"` one machine at a time via `config.set_name` (keeping all other bytes unchanged and migrating matching `projects.toml` and `favorites.toml` entries) and reports `set` in `node_names`, or `manual` when `node.toml`, `projects.toml`, or `favorites.toml` is a symbolic link; when the machine has a different explicit `name`, `fleet.sync` reports `name_mismatch` and leaves `node.toml` untouched. In status mode, reports same, changed_here, changed_there, both, only_here, or only_there without importing anything. Pushing or pulling devices.toml requires the owner role on the node doing the writing (for non-owner callers, fleet.sync syncs the other documents and reports devices.toml as skipped with the reason; propagation after local device tools runs node to node with the node's own authority). Paired devices (devices.toml) obey a strict one-way trust rule for live entries: push sends local entries to peers and imports ONLY tombstones back — never a peer's live devices. New or changed live devices from a peer are accepted only via an explicit `fleet.sync direction=pull from=<peer>` run by an owner, or when that peer pushes to this node with owner authority. Tombstones always win and may flow in every direction. Favourites (favorites.toml) merge commutatively in both directions with per-field timestamps and 90-day tombstones without owner-only rules. Removal of a tools.d file is never propagated: push never deletes remote files, pull never deletes local files, and status reports files present on only one side as only_here or only_there. Syncing policy.toml is powerful because it changes who may do what on the receiving machine; every replacement is strictly validated by the receiver before installing, backed up, and recorded in the audit log with its hash before and after. Never syncs whole node.toml or tokens.toml files.",
        fleet,
        |fleet, ctx, args| Box::pin(fleet_sync(fleet, ctx, args)),
    ));
}

struct SyncTool<A, O, F> {
    spec: LazySpec,
    fleet: Fleet,
    handler: F,
    types: PhantomData<fn(A) -> O>,
}

impl<A, O, F> SyncTool<A, O, F>
where
    A: DeserializeOwned + JsonSchema + Send + 'static,
    O: Serialize + 'static,
    F: for<'a> Fn(&'a Fleet, &'a Ctx, A) -> BoxFuture<'a, Result<O, ToolError>>
        + Send
        + Sync
        + 'static,
{
    fn new(name: &str, effect: Effect, description: &str, fleet: Fleet, handler: F) -> Self {
        Self {
            spec: LazySpec::new(name, effect, description, input_schema::<A>),
            fleet,
            handler,
            types: PhantomData,
        }
    }
}

impl<A, O, F> Tool for SyncTool<A, O, F>
where
    A: DeserializeOwned + JsonSchema + Send + 'static,
    O: Serialize + 'static,
    F: for<'a> Fn(&'a Fleet, &'a Ctx, A) -> BoxFuture<'a, Result<O, ToolError>>
        + Send
        + Sync
        + 'static,
{
    fn spec(&self) -> &ToolSpec {
        self.spec.get()
    }

    fn name(&self) -> &str {
        self.spec.name()
    }

    fn effect(&self) -> Effect {
        self.spec.effect()
    }

    fn call<'a>(&'a self, ctx: &'a Ctx, args: Value) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let parsed = parse_args::<A>(self.spec.name(), args)?;
            let out = (self.handler)(&self.fleet, ctx, parsed).await?;
            serde_json::to_value(&out).map_err(|error| {
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!(
                        "{} returned a result that cannot be written as JSON: {error}.",
                        self.spec.name()
                    ),
                )
            })
        })
    }
}

/// Validated shared configuration document identifier.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SharedDocument {
    /// `devices.toml`.
    Devices,
    /// `favorites.toml`.
    Favorites,
    /// `fleet.toml`.
    Fleet,
    /// `policy.toml`.
    Policy,
    /// `projects.toml`.
    Projects,
    /// `tools.d/<name>.toml`, storing only the validated bare file name `<name>.toml`.
    ToolExt(String),
}

impl SharedDocument {
    /// Parses and validates a shared document name, refusing machine-local files and path traversal.
    pub fn parse(name: &str) -> Result<Self, ErrorBody> {
        match name {
            "devices.toml" => Ok(Self::Devices),
            "favorites.toml" => Ok(Self::Favorites),
            "fleet.toml" => Ok(Self::Fleet),
            "policy.toml" => Ok(Self::Policy),
            "projects.toml" => Ok(Self::Projects),
            "node.toml" | "tokens.toml" => Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "{name} belongs to one machine and is not a shared configuration document."
                ),
            )
            .with_hint(
                "Only devices.toml, favorites.toml, fleet.toml, policy.toml, projects.toml, and tools.d/<name>.toml can be synced.",
            )),
            other => {
                if let Some(bare) = other.strip_prefix(TOOLS_D_PREFIX) {
                    if is_valid_tools_d_filename(bare) {
                        return Ok(Self::ToolExt(bare.to_owned()));
                    }
                    return Err(ErrorBody::new(
                        ErrorCode::InvalidArgs,
                        format!(
                            "{other:?} is not a valid tools.d document name: use tools.d/<name>.toml with a bare file name made of ASCII letters, digits, -, _ and internal dots (no leading dot, trailing dot, or `..`)."
                        ),
                    )
                    .with_hint("Name a single .toml file directly under tools.d/, such as tools.d/gpu.free.toml."));
                }
                Err(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("{other:?} is not a shared configuration document."),
                )
                .with_hint(
                    "Allowed shared documents are devices.toml, favorites.toml, fleet.toml, policy.toml, projects.toml, and tools.d/<name>.toml.",
                ))
            }
        }
    }

    /// Canonical wire name (always using forward slash for `tools.d/<name>.toml`).
    pub fn canonical_name(&self) -> String {
        match self {
            Self::Devices => "devices.toml".to_owned(),
            Self::Favorites => "favorites.toml".to_owned(),
            Self::Fleet => "fleet.toml".to_owned(),
            Self::Policy => "policy.toml".to_owned(),
            Self::Projects => "projects.toml".to_owned(),
            Self::ToolExt(bare) => format!("{TOOLS_D_PREFIX}{bare}"),
        }
    }

    /// Location of this document under `config_dir`.
    pub fn config_path(&self, config_dir: &Path) -> PathBuf {
        match self {
            Self::Devices => config_dir.join("devices.toml"),
            Self::Favorites => config_dir.join("favorites.toml"),
            Self::Fleet => config_dir.join("fleet.toml"),
            Self::Policy => config_dir.join("policy.toml"),
            Self::Projects => config_dir.join("projects.toml"),
            Self::ToolExt(bare) => config_dir.join("tools.d").join(bare),
        }
    }

    /// Location of this document's backup file under `state_dir`.
    pub fn backup_path(&self, state_dir: &Path) -> PathBuf {
        let base = state_dir.join("sync").join("backups");
        match self {
            Self::Devices => base.join("devices.toml.bak"),
            Self::Favorites => base.join("favorites.toml.bak"),
            Self::Fleet => base.join("fleet.toml.bak"),
            Self::Policy => base.join("policy.toml.bak"),
            Self::Projects => base.join("projects.toml.bak"),
            Self::ToolExt(bare) => base.join("tools.d").join(format!("{bare}.bak")),
        }
    }

    /// Location of this document's sync sidecar under `state_dir`.
    pub fn sidecar_path(&self, state_dir: &Path) -> PathBuf {
        let base = state_dir.join("sync").join("sidecars");
        match self {
            Self::Devices => base.join("devices.toml.json"),
            Self::Favorites => base.join("favorites.toml.json"),
            Self::Fleet => base.join("fleet.toml.json"),
            Self::Policy => base.join("policy.toml.json"),
            Self::Projects => base.join("projects.toml.json"),
            Self::ToolExt(bare) => base.join("tools.d").join(format!("{bare}.json")),
        }
    }

    /// Validates `content` using this node's own strict loader before replacing anything.
    pub fn validate(
        &self,
        path: &Path,
        content: &str,
        is_builtin: &dyn Fn(&str) -> bool,
    ) -> Result<(), ErrorBody> {
        if *self == Self::Favorites {
            parse_favorites_bytes(path, content.as_bytes())?;
            return Ok(());
        }
        if content.len() > MAX_DOCUMENT_BYTES {
            if *self == Self::Devices {
                return Err(legion_tools::device::registry::devices_size_limit_error(
                    content.len(),
                ));
            }
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "{} exceeds the {} byte configuration limit ({} bytes given).",
                    self.canonical_name(),
                    MAX_DOCUMENT_BYTES,
                    content.len()
                ),
            ));
        }
        match self {
            Self::Devices => {
                parse::<DevicesFile>(path, content.as_bytes())?;
                Ok(())
            }
            Self::Favorites => unreachable!("handled above"),
            Self::Fleet => {
                parse::<FleetFile>(path, content.as_bytes())?;
                Ok(())
            }
            Self::Policy => {
                parse::<Policy>(path, content.as_bytes())?;
                Ok(())
            }
            Self::Projects => {
                parse::<ProjectsFile>(path, content.as_bytes())?;
                Ok(())
            }
            Self::ToolExt(bare) => {
                validate_tools_d_toml(path, bare, &self.canonical_name(), content, is_builtin)
            }
        }
    }
}

fn is_valid_tools_d_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".toml") else {
        return false;
    };
    if stem.is_empty() || name.len() > MAX_TOOLS_D_NAME {
        return false;
    }
    if stem.ends_with('.') || stem.contains("..") {
        return false;
    }
    let starts_ok = stem
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    starts_ok
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn validate_tools_d_toml(
    path: &Path,
    bare: &str,
    canonical_name: &str,
    content: &str,
    is_builtin: &dyn Fn(&str) -> bool,
) -> Result<(), ErrorBody> {
    let def = parse_extension_toml(content.as_bytes(), is_builtin).map_err(|failure| {
        let mut details = json!({"file": path});
        if let Some(line) = failure.line
            && let Some(obj) = details.as_object_mut()
        {
            obj.insert("line".to_owned(), json!(line));
        }
        ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "{} is not a valid extension definition: {}.",
                path.display(),
                failure.reason
            ),
        )
        .with_hint(
            "Fix the extension definition to match `ext.define` rules before writing or syncing.",
        )
        .with_details(details)
    })?;

    let stem = bare.strip_suffix(".toml").unwrap_or(bare);
    if def.name != stem {
        return Err(ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "{canonical_name} defines tool {:?}, which does not match file name stem {:?}.",
                def.name, stem
            ),
        )
        .with_hint(format!(
            "Store this tool at tools.d/{}.toml, or set name = {:?}.",
            def.name, stem
        ))
        .with_details(json!({"file": path, "name": def.name, "stem": stem})));
    }

    if let Some(tools_dir) = path.parent()
        && let Ok(entries) = std::fs::read_dir(tools_dir)
    {
        for entry in entries.flatten() {
            let other_name = entry.file_name();
            let Some(other_str) = other_name.to_str() else {
                continue;
            };
            if !other_str.ends_with(".toml") {
                continue;
            }
            let same_file = other_str == bare
                || (cfg!(any(windows, target_os = "macos"))
                    && other_str.eq_ignore_ascii_case(bare));
            if same_file {
                continue;
            }
            let other_path = entry.path();
            let Ok(Some(other_bytes)) = read_regular_file(&other_path) else {
                continue;
            };
            if let Ok(other_def) = parse_extension_toml(&other_bytes, is_builtin)
                && other_def.name == def.name
            {
                return Err(ErrorBody::new(
                    ErrorCode::Failed,
                    format!(
                        "{canonical_name} defines tool {:?}, which is already defined by {}.",
                        def.name,
                        other_path.display()
                    ),
                )
                .with_hint(
                    "Remove or rename the conflicting file in tools.d/ before installing this tool.",
                )
                .with_details(json!({
                    "file": path,
                    "name": def.name,
                    "existing_file": other_path,
                })));
            }
        }
    }

    Ok(())
}

/// Sync sidecar stored under `<state_dir>/sync/sidecars/<document>.json`.
///
/// Tracks both the most recent sync overall (`last_hash`, `last_peer`, `synced_at`) and the last
/// hash synchronised with each individual peer so multi-machine fleets can detect divergence per
/// peer without relying on revision numbers or clocks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSidecar {
    /// Canonical shared document name.
    pub document: String,
    /// BLAKE3 hash of the bytes last synchronised with any peer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_hash: Option<String>,
    /// Peer involved in the most recent synchronisation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_peer: Option<String>,
    /// RFC 3339 UTC timestamp of the most recent synchronisation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<String>,
    /// Per-peer last-synchronised content hash and timestamp.
    #[serde(default)]
    pub peers: BTreeMap<String, PeerSyncRecord>,
}

/// Last synchronised state recorded for one peer machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSyncRecord {
    /// BLAKE3 hash (`blake3:<hex>`) of the document bytes last agreed with this peer.
    pub hash: String,
    /// RFC 3339 UTC timestamp when the sync completed.
    pub synced_at: String,
}

fn read_sidecar(state_dir: &Path, doc: &SharedDocument) -> Result<SyncSidecar, ErrorBody> {
    let path = doc.sidecar_path(state_dir);
    let Some(bytes) = read_regular_file(&path)? else {
        return Ok(SyncSidecar {
            document: doc.canonical_name(),
            ..Default::default()
        });
    };
    serde_json::from_slice(&bytes).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("Sync sidecar {} is corrupt: {error}.", path.display()),
        )
        .with_hint("Inspect or remove the corrupt sidecar file in the state directory, then sync with force=true if needed.")
    })
}

fn record_sidecar_sync(
    state_dir: &Path,
    doc: &SharedDocument,
    peer: &str,
    hash: &str,
) -> Result<(), ErrorBody> {
    let lock_path = state_dir.join("sync").join("sidecars.lock");
    let _held = acquire_lock(&lock_path, "sync sidecar")?;
    let mut sidecar = read_sidecar(state_dir, doc)?;
    let now = rfc3339_now();
    sidecar.document = doc.canonical_name();
    sidecar.last_hash = Some(hash.to_owned());
    sidecar.last_peer = Some(peer.to_owned());
    sidecar.synced_at = Some(now.clone());
    sidecar.peers.insert(
        peer.to_owned(),
        PeerSyncRecord {
            hash: hash.to_owned(),
            synced_at: now,
        },
    );
    let path = doc.sidecar_path(state_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be created: {error}.", parent.display()),
            )
        })?;
    }
    let encoded = serde_json::to_vec_pretty(&sidecar).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Sync sidecar could not be serialised: {error}."),
        )
    })?;
    write_atomically(&path, &encoded).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "Sync sidecar {} cannot be written: {error}.",
                path.display()
            ),
        )
    })
}

fn acquire_lock(lock_path: &Path, what: &str) -> Result<FileLock, ErrorBody> {
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be created: {error}.", parent.display()),
            )
        })?;
    }
    FileLock::acquire_timeout(lock_path, LockMode::Exclusive, LOCK_TIMEOUT).map_err(|error| {
        match error {
            OsError::TimedOut { .. } => ErrorBody::new(
                ErrorCode::Busy,
                format!("Another call has been updating {what} for too long."),
            )
            .with_hint("Try again in a moment."),
            other => ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be locked: {other}.", lock_path.display()),
            ),
        }
    })
}

fn rfc3339_now() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Lists existing shared configuration documents under `config_dir`.
fn list_local_shared_documents(config_dir: &Path) -> Result<Vec<String>, ErrorBody> {
    let mut found = BTreeSet::new();
    for fixed in FIXED_SHARED_DOCUMENTS {
        if config_dir.join(fixed).is_file() {
            found.insert(fixed.to_owned());
        }
    }
    let tools_d = config_dir.join("tools.d");
    match std::fs::read_dir(&tools_d) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|error| {
                    ErrorBody::new(
                        ErrorCode::Failed,
                        format!("{} cannot be listed: {error}.", tools_d.display()),
                    )
                })?;
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                if is_valid_tools_d_filename(name) && entry.path().is_file() {
                    found.insert(format!("{TOOLS_D_PREFIX}{name}"));
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be listed: {error}.", tools_d.display()),
            ));
        }
    }
    Ok(found.into_iter().collect())
}

/// Reads one shared document from `config_dir`.
fn read_local_document(
    config_dir: &Path,
    doc: &SharedDocument,
) -> Result<ConfigReadResult, ErrorBody> {
    let path = doc.config_path(config_dir);
    let Some(bytes) = read_regular_file(&path)? else {
        return Ok(ConfigReadResult {
            document: doc.canonical_name(),
            exists: false,
            hash: None,
            content: None,
        });
    };
    let content = String::from_utf8(bytes).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} is not valid UTF-8 text: {error}.", path.display()),
        )
    })?;
    let hash = hash_bytes(content.as_bytes()).to_string();
    Ok(ConfigReadResult {
        document: doc.canonical_name(),
        exists: true,
        hash: Some(hash),
        content: Some(content),
    })
}

struct WriteOutcome {
    document: String,
    hash_before: Option<String>,
    hash_after: String,
    backup: Option<String>,
    warnings: Vec<String>,
}

/// What the rules in a `policy.toml` that this version cannot read cost, for whoever puts the file in
/// place. Empty for any other document.
fn unread_rule_warnings(doc: &SharedDocument, path: &Path, content: &str) -> Vec<String> {
    if *doc != SharedDocument::Policy {
        return Vec::new();
    }
    let Ok(policy) = parse::<Policy>(path, content.as_bytes()) else {
        return Vec::new();
    };
    let unread = policy.unread_rules();
    if unread.is_empty() {
        return Vec::new();
    }
    vec![describe_unread_rules(&unread)]
}

/// Refuses a `policy.toml` whose writer gave it a rule this version cannot read and the file does not
/// have yet. Most of those are misspelt, and one in `deny` shuts out every principal of its role,
/// who may be the writer.
///
/// `fleet.sync` comes here too on the machine it pushes to, and can bring a rule of a newer version.
/// It knows the refusal by its `kind` and asks again with `accept_unread`.
fn refuse_new_unread_rules(ctx: &Ctx, content: &str) -> Result<(), ErrorBody> {
    if content.len() > MAX_DOCUMENT_BYTES {
        // Refused for that before anything is written.
        return Ok(());
    }
    let target = SharedDocument::Policy.config_path(ctx.paths().config_dir());
    let given = parse::<Policy>(&target, content.as_bytes())?;
    let current = ctx.config().get::<Policy>().unwrap_or_default();
    let known = current.unread_rules();
    let new: Vec<_> = given
        .unread_rules()
        .into_iter()
        .filter(|rule| !known.contains(rule))
        .collect();
    if new.is_empty() {
        return Ok(());
    }
    Err(ErrorBody::new(
        ErrorCode::InvalidArgs,
        format!(
            "The given {} Nothing was written.",
            describe_unread_rules(&new)
        ),
    )
    .with_hint(
        "Correct the rule. If a newer version of legion knows it, update legion on this machine first, or pass accept_unread=true to write it as it is.",
    )
    .with_details(json!({"kind": UNREAD_RULES_KIND})))
}

/// `details.kind` of the refusal of [`refuse_new_unread_rules`].
const UNREAD_RULES_KIND: &str = "unread_rules";

fn is_unread_rules_refusal(error: &ErrorBody) -> bool {
    error.code == ErrorCode::InvalidArgs
        && error.details.as_ref().and_then(|d| d.get("kind")) == Some(&json!(UNREAD_RULES_KIND))
}

/// Precondition on the existing target document before `config.write` replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WritePrecondition<'a> {
    /// Overwrite whether the document exists or not.
    Any,
    /// Target must exist with this exact BLAKE3 hash.
    Hash(&'a str),
    /// Target must not currently exist.
    Absent,
}

/// Validates, backs up, and atomically writes one shared configuration document.
fn write_local_document_blocking(
    config_dir: &Path,
    state_dir: &Path,
    doc: &SharedDocument,
    content: &str,
    precondition: WritePrecondition<'_>,
    is_builtin: &dyn Fn(&str) -> bool,
) -> Result<WriteOutcome, ErrorBody> {
    if let WritePrecondition::Hash(expected) = precondition {
        expected.parse::<Hash>().map_err(|_| {
            ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("expect_hash {expected:?} is not a valid BLAKE3 hash."),
            )
            .with_hint("Hashes are written blake3:<64 hex digits>.")
        })?;
    }

    let lock_path = state_dir.join("sync").join("config.lock");
    let _held = acquire_lock(&lock_path, "shared configuration")?;

    let target = doc.config_path(config_dir);
    let existing = read_regular_file(&target)?;
    let hash_before = existing.as_deref().map(|b| hash_bytes(b).to_string());

    match precondition {
        WritePrecondition::Any => {}
        WritePrecondition::Hash(expected) => {
            if hash_before.as_deref() != Some(expected) {
                return Err(ErrorBody::new(
                    ErrorCode::Conflict,
                    format!(
                        "{} changed on this node before it could be replaced (expected {expected}, found {}).",
                        doc.canonical_name(),
                        hash_before.as_deref().unwrap_or("missing")
                    ),
                )
                .with_hint("Read the current document again, or pass force=true to overwrite.")
                .with_details(json!({
                    "document": doc.canonical_name(),
                    "expected": expected,
                    "actual": hash_before,
                })));
            }
        }
        WritePrecondition::Absent => {
            if let Some(ref actual) = hash_before {
                return Err(ErrorBody::new(
                    ErrorCode::Conflict,
                    format!(
                        "{} already exists on this node before it could be created (expected absent, found {actual}).",
                        doc.canonical_name(),
                    ),
                )
                .with_hint("Read the current document again, or pass force=true to overwrite.")
                .with_details(json!({
                    "document": doc.canonical_name(),
                    "expected": "absent",
                    "actual": actual,
                })));
            }
        }
    }

    // Validate strictly with the receiving node's own loader BEFORE touching backup or target.
    doc.validate(&target, content, is_builtin)?;

    let backup = if let Some(old_bytes) = existing.as_deref() {
        let backup_path = doc.backup_path(state_dir);
        if let Some(parent) = backup_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                ErrorBody::new(
                    ErrorCode::Failed,
                    format!("{} cannot be created: {error}.", parent.display()),
                )
            })?;
        }
        write_atomically(&backup_path, old_bytes).map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "Backup {} cannot be written: {error}.",
                    backup_path.display()
                ),
            )
        })?;
        Some(backup_path.display().to_string())
    } else {
        None
    };

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be created: {error}.", parent.display()),
            )
        })?;
    }
    write_atomically(&target, content.as_bytes()).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} cannot be written: {error}.", target.display()),
        )
    })?;

    let hash_after = hash_bytes(content.as_bytes()).to_string();
    Ok(WriteOutcome {
        document: doc.canonical_name(),
        hash_before,
        hash_after,
        backup,
        warnings: unread_rule_warnings(doc, &target, content),
    })
}

async fn read_local_document_for_ctx(
    ctx: &Ctx,
    doc: &SharedDocument,
) -> Result<ConfigReadResult, ErrorBody> {
    let config_dir = ctx.paths().config_dir().to_path_buf();
    let doc = doc.clone();
    tokio::task::spawn_blocking(move || read_local_document(&config_dir, &doc))
        .await
        .map_err(|error| {
            ErrorBody::new(
                ErrorCode::Internal,
                format!("Reading local document stopped unexpectedly: {error}."),
            )
        })?
}

async fn apply_local_write(
    ctx: &Ctx,
    doc: SharedDocument,
    content: String,
    expect_hash: Option<String>,
    expect_absent: bool,
    device_registry_push: Option<DeviceRegistryPushAudit>,
) -> Result<WriteOutcome, ErrorBody> {
    if expect_hash.is_some() && expect_absent {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "Cannot set both `expect_hash` and `expect_absent` on config.write.",
        )
        .with_hint("Pass `expect_hash` when replacing an existing file, or `expect_absent=true` when creating a new one."));
    }
    if device_registry_push.is_some() && doc != SharedDocument::Devices {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "`device_registry_push` may only be attached when writing devices.toml.",
        ));
    }
    let started = Instant::now();

    if doc == SharedDocument::Devices {
        if ctx.grant().role() != OWNER {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                "Writing devices.toml directly requires the owner role on this node.",
            )
            .with_hint(
                "Run `config.write devices.toml` as the owner, or manage paired devices through `device.invite`, `device.set`, and `device.remove`.",
            ));
        }
        // Bound raw incoming parse size to protect memory, while allowing valid tombstone-only
        // `devices.toml` payloads slightly above 1 MiB to reach the merge (which never refuses
        // tombstone-only changes for size, and still enforces the 1 MiB tombstone-reserve limit
        // whenever any live entry is added or modified).
        const MAX_DEVICES_PARSE_BYTES: usize = MAX_DOCUMENT_BYTES * 4;
        if content.len() > MAX_DEVICES_PARSE_BYTES {
            return Err(legion_tools::device::registry::devices_size_limit_error(
                content.len(),
            ));
        }
        if let Some(ref expected) = expect_hash {
            expected.parse::<Hash>().map_err(|_| {
                ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("expect_hash {expected:?} is not a valid BLAKE3 hash."),
                )
                .with_hint("Hashes are written blake3:<64 hex digits>.")
            })?;
        }
        let target = doc.config_path(ctx.paths().config_dir());
        let incoming = match parse::<DevicesFile>(&target, content.as_bytes()) {
            Ok(parsed) => parsed,
            Err(_) if content.len() > MAX_DOCUMENT_BYTES => {
                return Err(legion_tools::device::registry::devices_size_limit_error(
                    content.len(),
                ));
            }
            Err(error) => return Err(error),
        };
        let legacy_single_stamp_ids =
            legion_tools::device::registry::legacy_single_stamp_device_ids(&content);
        let node_file = ctx.config().get::<NodeFile>()?;
        let paths = ctx.paths().clone();
        let paths_for_sessions = paths.clone();
        let node_name = ctx.node_name().to_owned();
        let credential_expires = ctx.credential_expires();

        let merge_result = tokio::task::spawn_blocking(move || {
            let check_precondition = |bytes_before: Option<&[u8]>| -> Result<(), ErrorBody> {
                let hash_before = bytes_before.map(|b| hash_bytes(b).to_string());
                match (expect_hash.as_deref(), expect_absent) {
                    (Some(expected), false) => {
                        if hash_before.as_deref() != Some(expected) {
                            return Err(ErrorBody::new(
                                ErrorCode::Conflict,
                                format!(
                                    "devices.toml changed on this node before it could be replaced (expected {expected}, found {}).",
                                    hash_before.as_deref().unwrap_or("missing")
                                ),
                            )
                            .with_hint("Read devices.toml again, or omit expect_hash to merge cleanly.")
                            .with_details(json!({
                                "document": "devices.toml",
                                "expected": expected,
                                "actual": hash_before,
                            })));
                        }
                    }
                    (None, true) => {
                        if let Some(ref actual) = hash_before {
                            return Err(ErrorBody::new(
                                ErrorCode::Conflict,
                                format!(
                                    "devices.toml already exists on this node before it could be created (expected absent, found {actual}).",
                                ),
                            )
                            .with_hint("Read devices.toml again, or omit expect_absent to merge cleanly.")
                            .with_details(json!({
                                "document": "devices.toml",
                                "expected": "absent",
                                "actual": actual,
                            })));
                        }
                    }
                    _ => {}
                }
                Ok(())
            };
            let prepare_incoming =
                |local: &DevicesFile,
                 _live_policy: &Policy,
                 incoming_mut: &mut DevicesFile|
                 -> Result<(), ErrorBody> {
                    if !legacy_single_stamp_ids.is_empty() {
                        return Err(
                            legion_tools::device::registry::legacy_single_stamp_incoming_error(
                                &legacy_single_stamp_ids,
                            ),
                        );
                    }
                    for (id, inc) in &mut incoming_mut.devices {
                        if local.removed.contains_key(id) {
                            continue;
                        }
                        if let Some(prev) = local.devices.get(id) {
                            // Confirmation is ONLY allowed through `device.set confirm=true`,
                            // never through `config.write` (even for owner callers).
                            if (inc.confirmed_by.is_some() || inc.confirmed_at.is_some())
                                && (inc.confirmed_by != prev.confirmed_by
                                    || inc.confirmed_at != prev.confirmed_at)
                            {
                                return Err(ErrorBody::new(
                                    ErrorCode::Denied,
                                    "Setting confirmed_by or confirmed_at through `config.write devices.toml` is not allowed.",
                                )
                                .with_hint("Confirm a quarantined device with `legion device.set id=<pairing_id> confirm=true`."));
                            }
                            // Dropping creator metadata on an existing entry is refused even for
                            // owner callers so quarantine provenance cannot be stripped through
                            // `config.write`.
                            let drops_paired_by =
                                prev.paired_by.is_some() && inc.paired_by.is_none();
                            let drops_creator_device = prev
                                .paired_by
                                .as_ref()
                                .and_then(|p| p.device.as_ref())
                                .is_some()
                                && inc
                                    .paired_by
                                    .as_ref()
                                    .and_then(|p| p.device.as_ref())
                                    .is_none();
                            if drops_paired_by || drops_creator_device {
                                return Err(ErrorBody::new(
                                    ErrorCode::Denied,
                                    "Removing paired_by provenance from an existing paired device via `config.write` is not allowed.",
                                )
                                .with_hint("Keep the existing paired_by metadata intact, or confirm a quarantined device with `device.set confirm=true`."));
                            }
                        } else if inc.confirmed_by.is_some() || inc.confirmed_at.is_some() {
                            return Err(ErrorBody::new(
                                ErrorCode::Denied,
                                "Setting confirmed_by or confirmed_at through `config.write devices.toml` is not allowed.",
                            )
                            .with_hint("Confirm a quarantined device with `legion device.set id=<pairing_id> confirm=true`."));
                        }
                    }
                    Ok(())
                };
            let authorize_change = |change: MergeChange<'_>| -> Result<(), ErrorBody> {
                if let Some(limit) = credential_expires
                    && matches!(change, MergeChange::Live { .. })
                {
                    return Err(ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "The credential this call came with expires at {}, so it cannot add or change live paired devices in devices.toml.",
                            limit.strftime("%Y-%m-%dT%H:%M:%SZ")
                        ),
                    )
                    .with_hint(
                        "Use a local shell or a non-expiring credential to add or change paired devices. Removing (tombstoning) devices is still allowed.",
                    ));
                }
                Ok(())
            };
            apply_devices_merge_blocking(
                &paths,
                &node_name,
                &node_file,
                &incoming,
                check_precondition,
                prepare_incoming,
                authorize_change,
            )
        })
        .await
        .map_err(|error| {
            ErrorBody::new(
                ErrorCode::Internal,
                format!("Updating devices.toml stopped unexpectedly: {error}."),
            )
        })?;

        let merge_outcome = match merge_result {
            Ok(outcome) => outcome,
            Err(MergeApplyError::BeforeSave(err)) => return Err(err),
            Err(MergeApplyError::PartialTombstonesApplied {
                outcome,
                tombstones_changed,
                mut live_error,
            }) => {
                // Always end live sessions and cancel active transfer jobs for any devices removed
                // or newly quarantined by the tombstones that landed.
                for target in &outcome.removed_targets {
                    let _ = terminate_device_sessions_for_target(
                        &paths_for_sessions,
                        target,
                        DEFAULT_TERMINATE_GRACE,
                    )
                    .await;
                    let _ = legion_tools::job::cancel_transfer_jobs_for_device(
                        &paths_for_sessions,
                        &target.device,
                        target.pairing_id.as_deref(),
                        None,
                    )
                    .await;
                }
                let hash_before = outcome
                    .bytes_before
                    .as_deref()
                    .map(|b| hash_bytes(b).to_string());
                let hash_after = hash_bytes(outcome.canonical_toml.as_bytes()).to_string();
                if tombstones_changed {
                    let mut audit_args = json!({
                        "document": "devices.toml",
                        "hash_before": hash_before,
                        "hash_after": hash_after,
                        "backup": outcome.backup,
                        "partial": true,
                        "tombstones_delivered": true,
                        "live_refused": {
                            "code": live_error.code,
                            "message": live_error.message,
                        },
                    });
                    if let Some(ref push_audit) = device_registry_push
                        && let Some(obj) = audit_args.as_object_mut()
                    {
                        obj.insert("device_registry_push".to_owned(), json!(push_audit));
                    }
                    if !outcome.warnings.is_empty()
                        && let Some(obj) = audit_args.as_object_mut()
                    {
                        obj.insert("warnings".to_owned(), json!(outcome.warnings));
                    }
                    ctx.node()
                        .record_audit_with_device(
                            ctx.node_name().to_owned(),
                            Some(ctx.principal().to_owned()),
                            ctx.door(),
                            ctx.device().map(str::to_owned),
                            "config.write.applied".to_owned(),
                            &audit_args,
                            started,
                            &Ok(json!({})),
                        )
                        .await;
                }
                let mut details = match live_error.details.take() {
                    Some(Value::Object(map)) => map,
                    _ => serde_json::Map::new(),
                };
                details.insert("partial".to_owned(), json!(true));
                details.insert("tombstones_delivered".to_owned(), json!(true));
                details.insert("tombstones_changed".to_owned(), json!(tombstones_changed));
                details.insert("hash".to_owned(), json!(hash_after));
                if let Some(backup) = outcome.backup {
                    details.insert("backup".to_owned(), json!(backup));
                }
                if !outcome.warnings.is_empty() {
                    details.insert("warnings".to_owned(), json!(outcome.warnings));
                }
                return Err(live_error.with_details(Value::Object(details)));
            }
            Err(MergeApplyError::AfterSave { error, tombstoned }) => {
                // Always end live sessions and cancel active transfer jobs for every newly
                // tombstoned device whenever devices.toml was saved, even if policy or
                // authorized_keys reconciliation failed afterwards.
                for target in &tombstoned {
                    let _ = terminate_device_sessions_for_target(
                        &paths_for_sessions,
                        target,
                        DEFAULT_TERMINATE_GRACE,
                    )
                    .await;
                    let _ = legion_tools::job::cancel_transfer_jobs_for_device(
                        &paths_for_sessions,
                        &target.device,
                        target.pairing_id.as_deref(),
                        None,
                    )
                    .await;
                }
                return Err(error);
            }
        };

        // End live sessions, open SSH connections, and active transfer jobs for any devices
        // removed or downgraded by the merge.
        for target in &merge_outcome.removed_targets {
            let _ = terminate_device_sessions_for_target(
                &paths_for_sessions,
                target,
                DEFAULT_TERMINATE_GRACE,
            )
            .await;
            let _ = legion_tools::job::cancel_transfer_jobs_for_device(
                &paths_for_sessions,
                &target.device,
                target.pairing_id.as_deref(),
                None,
            )
            .await;
        }
        let _ =
            legion_tools::job::cancel_revoked_transfer_jobs(&paths_for_sessions, None, None).await;

        let hash_before = merge_outcome
            .bytes_before
            .as_deref()
            .map(|b| hash_bytes(b).to_string());
        let hash_after = hash_bytes(merge_outcome.canonical_toml.as_bytes()).to_string();
        let mut audit_args = json!({
            "document": "devices.toml",
            "hash_before": hash_before,
            "hash_after": hash_after,
            "backup": merge_outcome.backup,
        });
        if let Some(ref push_audit) = device_registry_push
            && let Some(obj) = audit_args.as_object_mut()
        {
            obj.insert("device_registry_push".to_owned(), json!(push_audit));
        }
        if !merge_outcome.warnings.is_empty()
            && let Some(obj) = audit_args.as_object_mut()
        {
            obj.insert("warnings".to_owned(), json!(merge_outcome.warnings));
        }
        ctx.node()
            .record_audit_with_device(
                ctx.node_name().to_owned(),
                Some(ctx.principal().to_owned()),
                ctx.door(),
                ctx.device().map(str::to_owned),
                "config.write.applied".to_owned(),
                &audit_args,
                started,
                &Ok(json!({})),
            )
            .await;

        return Ok(WriteOutcome {
            document: "devices.toml".to_owned(),
            hash_before,
            hash_after,
            backup: merge_outcome.backup,
            warnings: merge_outcome.warnings,
        });
    }

    if doc == SharedDocument::Favorites {
        if content.len() > MAX_FAVORITES_BYTES {
            return Err(favorites_size_limit_error(content.len()));
        }
        if let Some(ref expected) = expect_hash {
            expected.parse::<Hash>().map_err(|_| {
                ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("expect_hash {expected:?} is not a valid BLAKE3 hash."),
                )
                .with_hint("Hashes are written blake3:<64 hex digits>.")
            })?;
        }
        let target = doc.config_path(ctx.paths().config_dir());
        let incoming = parse_favorites_bytes(&target, content.as_bytes())?;
        let paths = ctx.paths().clone();
        let merge_outcome = tokio::task::spawn_blocking(move || {
            let check_precondition = |bytes_before: Option<&[u8]>| -> Result<(), ErrorBody> {
                let hash_before = bytes_before.map(|b| hash_bytes(b).to_string());
                match (expect_hash.as_deref(), expect_absent) {
                    (Some(expected), false) => {
                        if hash_before.as_deref() != Some(expected) {
                            return Err(ErrorBody::new(
                                ErrorCode::Conflict,
                                format!(
                                    "favorites.toml changed on this node before it could be replaced (expected {expected}, found {}).",
                                    hash_before.as_deref().unwrap_or("missing")
                                ),
                            )
                            .with_hint("Read favorites.toml again, or omit expect_hash to merge cleanly.")
                            .with_details(json!({
                                "document": "favorites.toml",
                                "expected": expected,
                                "actual": hash_before,
                            })));
                        }
                    }
                    (None, true) => {
                        if let Some(ref actual) = hash_before {
                            return Err(ErrorBody::new(
                                ErrorCode::Conflict,
                                format!(
                                    "favorites.toml already exists on this node before it could be created (expected absent, found {actual}).",
                                ),
                            )
                            .with_hint("Read favorites.toml again, or omit expect_absent to merge cleanly.")
                            .with_details(json!({
                                "document": "favorites.toml",
                                "expected": "absent",
                                "actual": actual,
                            })));
                        }
                    }
                    _ => {}
                }
                Ok(())
            };
            apply_favorites_merge_blocking(&paths, &incoming, check_precondition)
        })
        .await
        .map_err(|error| {
            ErrorBody::new(
                ErrorCode::Internal,
                format!("Updating favorites.toml stopped unexpectedly: {error}."),
            )
        })??;

        let hash_before = merge_outcome
            .bytes_before
            .as_deref()
            .map(|b| hash_bytes(b).to_string());
        let hash_after = hash_bytes(merge_outcome.canonical_toml.as_bytes()).to_string();
        let mut audit_args = json!({
            "document": "favorites.toml",
            "hash_before": hash_before,
            "hash_after": hash_after,
            "backup": merge_outcome.backup,
        });
        if !merge_outcome.warnings.is_empty()
            && let Some(obj) = audit_args.as_object_mut()
        {
            obj.insert("warnings".to_owned(), json!(merge_outcome.warnings));
        }
        ctx.node()
            .record_audit_with_device(
                ctx.node_name().to_owned(),
                Some(ctx.principal().to_owned()),
                ctx.door(),
                ctx.device().map(str::to_owned),
                "config.write.applied".to_owned(),
                &audit_args,
                started,
                &Ok(json!({})),
            )
            .await;

        if merge_outcome
            .favorites
            .entries
            .values()
            .any(|rec| rec.machine == ctx.node_name())
        {
            let paths_id = ctx.paths().clone();
            let merged_favs = merge_outcome.favorites.clone();
            let node_name = ctx.node_name().to_owned();
            let _ = tokio::task::spawn_blocking(move || {
                legion_tools::fav_identity::record_uncaptured_entries_blocking(
                    &paths_id,
                    &merged_favs,
                    &node_name,
                );
            })
            .await;
            legion_tools::fav_identity::spawn_post_merge_refresh(
                ctx.node(),
                ctx.door(),
                ctx.device().map(str::to_owned),
                ctx.credential_expires(),
            );
        }

        return Ok(WriteOutcome {
            document: "favorites.toml".to_owned(),
            hash_before,
            hash_after,
            backup: merge_outcome.backup,
            warnings: merge_outcome.warnings,
        });
    }

    let config_dir = ctx.paths().config_dir().to_path_buf();
    let state_dir = ctx.paths().state_dir().to_path_buf();
    let builtins: BTreeSet<String> = ctx
        .node()
        .registry()
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    let is_policy = doc == SharedDocument::Policy;
    let outcome = tokio::task::spawn_blocking(move || {
        let is_builtin = |name: &str| builtins.contains(name);
        let precondition = match (expect_hash.as_deref(), expect_absent) {
            (Some(hash), false) => WritePrecondition::Hash(hash),
            (None, true) => WritePrecondition::Absent,
            _ => WritePrecondition::Any,
        };
        write_local_document_blocking(
            &config_dir,
            &state_dir,
            &doc,
            &content,
            precondition,
            &is_builtin,
        )
    })
    .await
    .map_err(|error| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Writing configuration stopped unexpectedly: {error}."),
        )
    })??;

    if is_policy {
        let _ = legion_tools::job::cancel_revoked_transfer_jobs(ctx.paths(), None, None).await;
    }

    // Record hashes before and after in the audit log (Node::call redacts `content` and does not
    // record tool results, so policy and config replacements record their before/after hashes here).
    let mut audit_args = json!({
        "document": outcome.document,
        "hash_before": outcome.hash_before,
        "hash_after": outcome.hash_after,
        "backup": outcome.backup,
    });
    if !outcome.warnings.is_empty()
        && let Some(obj) = audit_args.as_object_mut()
    {
        obj.insert("warnings".to_owned(), json!(outcome.warnings));
    }
    ctx.node()
        .record_audit_with_device(
            ctx.node_name().to_owned(),
            Some(ctx.principal().to_owned()),
            ctx.door(),
            ctx.device().map(str::to_owned),
            "config.write.applied".to_owned(),
            &audit_args,
            started,
            &Ok(json!({})),
        )
        .await;

    Ok(outcome)
}

#[derive(Debug, Serialize, Deserialize)]
struct ConfigListResult {
    documents: Vec<String>,
}

async fn config_list(ctx: &Ctx, _args: NoArgs) -> Result<ConfigListResult, ToolError> {
    let config_dir = ctx.paths().config_dir().to_path_buf();
    let documents = tokio::task::spawn_blocking(move || list_local_shared_documents(&config_dir))
        .await
        .map_err(|error| {
            ErrorBody::new(
                ErrorCode::Internal,
                format!("config.list stopped unexpectedly: {error}."),
            )
        })??;
    Ok(ConfigListResult { documents })
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConfigReadArgs {
    /// Shared document name: `devices.toml`, `favorites.toml`, `fleet.toml`, `policy.toml`, `projects.toml`, or `tools.d/<name>.toml`.
    document: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct ConfigReadResult {
    document: String,
    exists: bool,
    hash: Option<String>,
    content: Option<String>,
}

async fn config_read(ctx: &Ctx, args: ConfigReadArgs) -> Result<ConfigReadResult, ToolError> {
    let doc = SharedDocument::parse(&args.document)?;
    read_local_document_for_ctx(ctx, &doc).await
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConfigWriteArgs {
    /// Shared document name: `devices.toml`, `favorites.toml`, `fleet.toml`, `policy.toml`, `projects.toml`, or `tools.d/<name>.toml`.
    document: String,
    /// Full UTF-8 TOML text to validate and write atomically.
    content: String,
    /// Expected BLAKE3 hash (`blake3:<hex>`) of the existing file; fails with `conflict` if different.
    #[serde(default)]
    expect_hash: Option<String>,
    /// Require that the document does not currently exist; fails with `conflict` if already present.
    #[serde(default)]
    expect_absent: bool,
    /// Write a `policy.toml` although it gains rules that this version of legion cannot read. Under
    /// `allow` such a rule grants nothing, and under `deny` it refuses its whole role. Only for a rule
    /// that a newer version knows; the reply warns of what it costs here.
    #[serde(default)]
    accept_unread: bool,
    /// Optional audit metadata attached during a node-to-node device-registry push after a local
    /// device tool (`device.enrol`, `device.set`, or `device.remove`). Valid only for `devices.toml`
    /// and grants no additional permission.
    #[serde(default)]
    device_registry_push: Option<DeviceRegistryPushAudit>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ConfigWriteResult {
    document: String,
    hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

async fn config_write(ctx: &Ctx, args: ConfigWriteArgs) -> Result<ConfigWriteResult, ToolError> {
    let doc = SharedDocument::parse(&args.document)?;
    if doc == SharedDocument::Policy && !args.accept_unread {
        refuse_new_unread_rules(ctx, &args.content)?;
    }
    let outcome = apply_local_write(
        ctx,
        doc,
        args.content,
        args.expect_hash,
        args.expect_absent,
        args.device_registry_push,
    )
    .await?;
    Ok(ConfigWriteResult {
        document: outcome.document,
        hash: outcome.hash_after,
        backup: outcome.backup,
        warnings: outcome.warnings,
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ConfigSetNameArgs {
    /// Node name to write into `node.toml` (lower-case letters, digits, `-` and `_`, starting with
    /// a letter or digit; not `all`).
    name: String,
    /// Optional name of the calling machine (set automatically by `fleet.sync` and
    /// `fleet.install`); refused if it equals `name`.
    #[serde(default)]
    caller: Option<String>,
}

/// A project or favourite entry that could not be migrated during `config.set_name` (because a
/// target entry already existed or `fleet.toml` lists the old name as another machine), so the old
/// entry was kept untouched and reported instead of overwriting it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProjectRenameConflict {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) favorite_id: Option<String>,
    pub(crate) old_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) new_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ConfigSetNameResult {
    pub(crate) node: String,
    pub(crate) previous: String,
    pub(crate) changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) backup: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) moved: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) conflicts: Vec<ProjectRenameConflict>,
}

fn linked_config_error(file_name: &str, target: &str, node_path: &Path) -> ErrorBody {
    let hint = if file_name == "node.toml" {
        format!(
            "Add `name = \"{target}\"` to {} by hand.",
            node_path.display()
        )
    } else {
        format!(
            "Update {file_name} and add `name = \"{target}\"` to {} by hand.",
            node_path.display()
        )
    };
    ErrorBody::new(
        ErrorCode::Conflict,
        format!("{file_name} on this machine is a link; Legion does not write through links."),
    )
    .with_hint(hint)
    .with_details(json!({
        "kind": "linked_config",
        "file": file_name,
        "node": target,
    }))
}

fn is_linked_config_error(err: &ErrorBody) -> bool {
    err.code == ErrorCode::Conflict
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(Value::as_str)
            == Some("linked_config")
}

/// Converts any bare `\n` (not preceded by `\r`) into `\r\n`, preserving existing CRLF endings.
fn normalize_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut prev_cr = false;
    for ch in text.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

struct PlannedProjectsMigration {
    path: PathBuf,
    original_bytes: Vec<u8>,
    updated_bytes: Option<Vec<u8>>,
    moved: Vec<String>,
    conflicts: Vec<ProjectRenameConflict>,
}

/// Reads, validates, and computes any `projects.toml` key migration completely in memory without
/// writing anything. Refuses before any write if `projects.toml` is invalid, unreadable, or a
/// symlink that needs keys moved (or is dangling). Never moves keys under `old_name` when
/// `old_name_in_fleet` is true (listing them in `conflicts` with a sentence instead).
fn plan_projects_migration(
    projects_path: &Path,
    node_path: &Path,
    old_name: &str,
    new_name: &str,
    old_name_in_fleet: bool,
) -> Result<Option<PlannedProjectsMigration>, ErrorBody> {
    if old_name == new_name {
        return Ok(None);
    }
    let meta = match std::fs::symlink_metadata(projects_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be inspected: {error}.", projects_path.display()),
            ));
        }
    };
    let is_symlink = meta.file_type().is_symlink();

    let Some(bytes) = read_regular_file(projects_path)? else {
        if is_symlink {
            return Err(linked_config_error("projects.toml", new_name, node_path));
        }
        return Ok(None);
    };

    let parsed = parse::<ProjectsFile>(projects_path, &bytes)?;
    let has_old = parsed
        .projects
        .values()
        .any(|proj| proj.on.contains_key(old_name));
    if !has_old {
        return Ok(None);
    }

    let text = std::str::from_utf8(&bytes).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} is not UTF-8 text: {error}.", projects_path.display()),
        )
    })?;
    let (bom, body) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let had_crlf = body.contains("\r\n");
    let mut doc: DocumentMut = body.parse().map_err(|error: toml_edit::TomlError| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "{} cannot be parsed for rename migration: {}.",
                projects_path.display(),
                error.message().trim_end_matches('.')
            ),
        )
    })?;

    let mut moved = Vec::new();
    let mut conflicts = Vec::new();
    if let Some(projects_table) = doc
        .as_table_mut()
        .get_mut("projects")
        .and_then(Item::as_table_like_mut)
    {
        for (proj_key, proj_item) in projects_table.iter_mut() {
            let proj_name = proj_key.get().to_owned();
            let Some(on_table) = proj_item
                .as_table_like_mut()
                .and_then(|t| t.get_mut("on"))
                .and_then(Item::as_table_like_mut)
            else {
                continue;
            };
            if !on_table.contains_key(old_name) {
                continue;
            }
            if old_name_in_fleet {
                let old_path = parsed
                    .projects
                    .get(&proj_name)
                    .and_then(|p| p.on.get(old_name))
                    .cloned()
                    .unwrap_or_default();
                let new_path = parsed
                    .projects
                    .get(&proj_name)
                    .and_then(|p| p.on.get(new_name))
                    .cloned();
                conflicts.push(ProjectRenameConflict {
                    project: Some(proj_name.clone()),
                    favorite_id: None,
                    old_path,
                    new_path,
                    reason: Some(format!(
                        "Left {old_name} in projects.{proj_name}.on untouched because fleet.toml lists {old_name} as another machine."
                    )),
                });
                continue;
            }
            if on_table.contains_key(new_name) {
                let old_path = parsed
                    .projects
                    .get(&proj_name)
                    .and_then(|p| p.on.get(old_name))
                    .cloned()
                    .unwrap_or_default();
                let new_path = parsed
                    .projects
                    .get(&proj_name)
                    .and_then(|p| p.on.get(new_name))
                    .cloned();
                conflicts.push(ProjectRenameConflict {
                    project: Some(proj_name),
                    favorite_id: None,
                    old_path,
                    new_path,
                    reason: None,
                });
                continue;
            }
            if let Some(entry_item) = on_table.remove(old_name) {
                on_table.insert(new_name, entry_item);
                moved.push(format!("projects.{proj_name}.on: {old_name} -> {new_name}"));
            }
        }
    }

    if !moved.is_empty() && is_symlink {
        return Err(linked_config_error("projects.toml", new_name, node_path));
    }

    let updated_bytes = if moved.is_empty() {
        None
    } else {
        let mut rendered = doc.to_string();
        if had_crlf {
            rendered = normalize_crlf(&rendered);
        }
        let updated_text = format!("{bom}{rendered}");
        parse::<ProjectsFile>(projects_path, updated_text.as_bytes())?;
        Some(updated_text.into_bytes())
    };

    Ok(Some(PlannedProjectsMigration {
        path: projects_path.to_path_buf(),
        original_bytes: bytes,
        updated_bytes,
        moved,
        conflicts,
    }))
}

struct PlannedFavoritesMigration {
    path: PathBuf,
    original_bytes: Vec<u8>,
    updated_bytes: Option<Vec<u8>>,
    moved: Vec<String>,
    conflicts: Vec<ProjectRenameConflict>,
}

/// Reads, validates, and computes any `favorites.toml` machine-name migration completely in memory
/// without writing anything. Refuses before any write if `favorites.toml` is invalid, unreadable,
/// or a symlink that needs entries moved (or is dangling). Never moves entries under `old_name`
/// when `old_name_in_fleet` is true and never overwrites an existing favourite under `new_name`.
fn plan_favorites_migration(
    favorites_path: &Path,
    node_path: &Path,
    old_name: &str,
    new_name: &str,
    old_name_in_fleet: bool,
) -> Result<Option<PlannedFavoritesMigration>, ErrorBody> {
    if old_name == new_name {
        return Ok(None);
    }
    let meta = match std::fs::symlink_metadata(favorites_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be inspected: {error}.", favorites_path.display()),
            ));
        }
    };
    let is_symlink = meta.file_type().is_symlink();

    let Some(bytes) = read_regular_file(favorites_path)? else {
        if is_symlink {
            return Err(linked_config_error("favorites.toml", new_name, node_path));
        }
        return Ok(None);
    };

    let mut file = parse_favorites_bytes(favorites_path, &bytes)?;
    let matching_ids: Vec<String> = file
        .entries
        .iter()
        .filter(|(_, rec)| rec.machine == old_name)
        .map(|(id, _)| id.clone())
        .collect();
    if matching_ids.is_empty() {
        return Ok(None);
    }

    let now = Timestamp::now();
    let floor = build_time_floor();
    let mut moved = Vec::new();
    let mut conflicts = Vec::new();

    for old_id in matching_ids {
        let Some(old_rec) = file.entries.get(&old_id).cloned() else {
            continue;
        };
        if old_name_in_fleet {
            conflicts.push(ProjectRenameConflict {
                project: None,
                favorite_id: Some(old_id.clone()),
                old_path: old_rec.path.clone(),
                new_path: None,
                reason: Some(format!(
                    "Left favourite {old_id} ({old_name}:{}) untouched because fleet.toml lists {old_name} as another machine.",
                    old_rec.path
                )),
            });
            continue;
        }
        let new_id = favorite_id(new_name, &old_rec.path);
        let existing_target = file.entries.get(&new_id).or_else(|| {
            file.entries
                .values()
                .find(|rec| rec.machine == new_name && rec.path == old_rec.path)
        });
        if let Some(existing) = existing_target {
            conflicts.push(ProjectRenameConflict {
                project: None,
                favorite_id: Some(old_id.clone()),
                old_path: old_rec.path.clone(),
                new_path: Some(existing.path.clone()),
                reason: Some(format!(
                    "Left favourite {old_id} ({old_name}:{}) untouched because a favourite for {} on {new_name} already exists.",
                    old_rec.path, existing.path
                )),
            });
            continue;
        }

        if let Some((migrated_id, _)) = rewrite_favorite_incarnation(
            &mut file,
            &old_id,
            new_name,
            old_rec.path.clone(),
            new_name,
            now,
            floor,
        ) {
            moved.push(format!(
                "favorites.{old_id} -> {migrated_id} ({old_name} -> {new_name}: {})",
                old_rec.path
            ));
        }
    }

    if !moved.is_empty() && is_symlink {
        return Err(linked_config_error("favorites.toml", new_name, node_path));
    }

    let updated_bytes = if moved.is_empty() {
        None
    } else {
        legion_core::Document::validate(&file).map_err(|reason| {
            ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("Migrated favorites.toml is invalid: {reason}."),
            )
        })?;
        let canonical = file.to_toml_string();
        if canonical.len() > MAX_FAVORITES_BYTES {
            return Err(favorites_size_limit_error(canonical.len()));
        }
        Some(canonical.into_bytes())
    };

    Ok(Some(PlannedFavoritesMigration {
        path: favorites_path.to_path_buf(),
        original_bytes: bytes,
        updated_bytes,
        moved,
        conflicts,
    }))
}

fn write_sync_backup(state_dir: &Path, filename: &str, bytes: &[u8]) -> Result<String, ErrorBody> {
    let backup_path = state_dir.join("sync").join("backups").join(filename);
    if let Some(parent) = backup_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be created: {error}.", parent.display()),
            )
        })?;
    }
    write_atomically(&backup_path, bytes).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "Backup {} cannot be written: {error}.",
                backup_path.display()
            ),
        )
    })?;
    Ok(backup_path.display().to_string())
}

struct SetNameAuditCtx {
    node: legion_core::Node,
    principal: String,
    door: legion_core::Door,
    device: Option<String>,
    started: Instant,
}

fn set_local_node_name_blocking(
    config_dir: &Path,
    state_dir: &Path,
    previous_node: &str,
    target: &NodeName,
    audit: &SetNameAuditCtx,
) -> Result<ConfigSetNameResult, ErrorBody> {
    set_local_node_name_with_writer(
        config_dir,
        state_dir,
        previous_node,
        target,
        audit,
        write_atomically,
    )
}

fn set_local_node_name_with_writer(
    config_dir: &Path,
    state_dir: &Path,
    previous_node: &str,
    target: &NodeName,
    audit: &SetNameAuditCtx,
    write_node: impl FnOnce(&Path, &[u8]) -> io::Result<()>,
) -> Result<ConfigSetNameResult, ErrorBody> {
    let lock_path = state_dir.join("sync").join("config.lock");
    let _held = acquire_lock(&lock_path, "node configuration")?;

    let node_path = config_dir.join("node.toml");
    let projects_path = config_dir.join("projects.toml");
    let favorites_path = config_dir.join(<FavoritesFile as legion_core::Document>::FILE);
    let _proj_held = match std::fs::symlink_metadata(&projects_path) {
        Ok(_) => Some(acquire_lock(
            &state_dir.join("projects.lock"),
            "projects.toml",
        )?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be inspected: {error}.", projects_path.display()),
            ));
        }
    };
    let _fav_held = match std::fs::symlink_metadata(&favorites_path) {
        Ok(_) => Some(acquire_lock(
            &state_dir.join("sync").join("favorites.lock"),
            "favorites.toml",
        )?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be inspected: {error}.", favorites_path.display()),
            ));
        }
    };

    // Phase 1: Inspect, read, validate, and compute all new file contents completely in memory
    // before taking backups or writing anything.
    match std::fs::symlink_metadata(&node_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(linked_config_error(
                "node.toml",
                target.as_str(),
                &node_path,
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("{} cannot be inspected: {error}.", node_path.display()),
            ));
        }
    }

    let existing_node = read_regular_file(&node_path)?;
    let updated_node = match insert_node_name(existing_node.as_deref(), &node_path, target)? {
        InsertNodeName::AlreadyMatches => {
            return Ok(ConfigSetNameResult {
                node: target.as_str().to_owned(),
                previous: target.as_str().to_owned(),
                changed: false,
                backup: None,
                moved: Vec::new(),
                conflicts: Vec::new(),
            });
        }
        InsertNodeName::ExplicitMismatch(current) => {
            return Err(ErrorBody::new(
                ErrorCode::Conflict,
                format!(
                    "This node is already explicitly named {current} in node.toml, so it was not renamed to {target}."
                ),
            )
            .with_hint(format!(
                "Edit {} to set `name = \"{target}\"`, or rename this machine in fleet.toml to `{current}`.",
                node_path.display()
            ))
            .with_details(json!({
                "kind": "name_mismatch",
                "expected": target.as_str(),
                "reported": current.as_str(),
                "explicit": true,
            })));
        }
        InsertNodeName::Write(updated) => updated,
    };

    // Never move `projects.toml` or `favorites.toml` entries whose old name is listed in this
    // node's own `fleet.toml` as another machine. If `fleet.toml` exists but cannot be read or
    // parsed, refuse before writing anything so we never guess whether entries belong to another
    // machine.
    let fleet_path = config_dir.join(<FleetFile as legion_core::Document>::FILE);
    let old_name_in_fleet = if previous_node != target.as_str() {
        match read_regular_file(&fleet_path)? {
            Some(bytes) => {
                let fleet_file = parse::<FleetFile>(&fleet_path, &bytes).map_err(|err| {
                    ErrorBody::new(
                        ErrorCode::Failed,
                        format!(
                            "Refusing to rename this node to {target} because {} could not be parsed ({}), so Legion cannot tell whether existing entries belong to another machine.",
                            fleet_path.display(),
                            err.message.trim_end_matches('.')
                        ),
                    )
                    .with_hint("Fix fleet.toml before renaming this node.")
                })?;
                fleet_file.machines.contains_key(previous_node)
            }
            None => false,
        }
    } else {
        false
    };

    let planned_projects = plan_projects_migration(
        &projects_path,
        &node_path,
        previous_node,
        target.as_str(),
        old_name_in_fleet,
    )?;
    let planned_favorites = plan_favorites_migration(
        &favorites_path,
        &node_path,
        previous_node,
        target.as_str(),
        old_name_in_fleet,
    )?;

    // Phase 2: Take all backups BEFORE the first write so a failing backup refuses before anything
    // changes.
    let projects_backup = match planned_projects.as_ref() {
        Some(plan) if plan.updated_bytes.is_some() => Some(write_sync_backup(
            state_dir,
            "projects.toml.bak",
            &plan.original_bytes,
        )?),
        _ => None,
    };
    let favorites_backup = match planned_favorites.as_ref() {
        Some(plan) if plan.updated_bytes.is_some() => Some(write_sync_backup(
            state_dir,
            "favorites.toml.bak",
            &plan.original_bytes,
        )?),
        _ => None,
    };
    let node_backup = match existing_node.as_deref() {
        Some(old_bytes) => Some(write_sync_backup(state_dir, "node.toml.bak", old_bytes)?),
        None => None,
    };

    // Phase 3: Write `projects.toml` and `favorites.toml` first and record an audit entry
    // immediately after each replacement, before touching `node.toml`.
    let mut moved = Vec::new();
    let mut conflicts = Vec::new();
    if let Some(plan) = planned_projects {
        if let Some(updated_proj_bytes) = plan.updated_bytes {
            write_atomically(&plan.path, &updated_proj_bytes).map_err(|error| {
                ErrorBody::new(
                    ErrorCode::Failed,
                    format!("{} cannot be written: {error}.", plan.path.display()),
                )
            })?;
            let proj_audit_args = json!({
                "document": "projects.toml",
                "previous": previous_node,
                "node": target.as_str(),
                "backup": projects_backup,
                "moved": plan.moved,
                "conflicts": plan.conflicts,
            });
            audit.node.record_audit_blocking(
                previous_node.to_owned(),
                Some(audit.principal.clone()),
                audit.door,
                audit.device.clone(),
                "config.set_name.projects_migrated".to_owned(),
                &proj_audit_args,
                audit.started,
                &Ok(json!({})),
            );
        }
        moved.extend(plan.moved);
        conflicts.extend(plan.conflicts);
    }
    if let Some(plan) = planned_favorites {
        if let Some(updated_fav_bytes) = plan.updated_bytes {
            write_atomically(&plan.path, &updated_fav_bytes).map_err(|error| {
                ErrorBody::new(
                    ErrorCode::Failed,
                    format!("{} cannot be written: {error}.", plan.path.display()),
                )
            })?;
            let fav_audit_args = json!({
                "document": "favorites.toml",
                "previous": previous_node,
                "node": target.as_str(),
                "backup": favorites_backup,
                "moved": plan.moved,
                "conflicts": plan.conflicts,
            });
            audit.node.record_audit_blocking(
                previous_node.to_owned(),
                Some(audit.principal.clone()),
                audit.door,
                audit.device.clone(),
                "config.set_name.favorites_migrated".to_owned(),
                &fav_audit_args,
                audit.started,
                &Ok(json!({})),
            );
        }
        moved.extend(plan.moved);
        conflicts.extend(plan.conflicts);
    }

    // Phase 4: Write `node.toml` last and record `config.set_name.applied` immediately.
    std::fs::create_dir_all(config_dir).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} cannot be created: {error}.", config_dir.display()),
        )
    })?;
    write_node(&node_path, &updated_node).map_err(|error| {
        ErrorBody::new(
            ErrorCode::Failed,
            format!("{} cannot be written: {error}.", node_path.display()),
        )
    })?;
    let applied_audit_args = json!({
        "document": "node.toml",
        "previous": previous_node,
        "node": target.as_str(),
        "backup": node_backup,
        "moved": moved,
        "conflicts": conflicts,
    });
    audit.node.record_audit_blocking(
        target.as_str().to_owned(),
        Some(audit.principal.clone()),
        audit.door,
        audit.device.clone(),
        "config.set_name.applied".to_owned(),
        &applied_audit_args,
        audit.started,
        &Ok(json!({})),
    );

    Ok(ConfigSetNameResult {
        node: target.as_str().to_owned(),
        previous: previous_node.to_owned(),
        changed: true,
        backup: node_backup,
        moved,
        conflicts,
    })
}

async fn config_set_name(
    fleet: &Fleet,
    ctx: &Ctx,
    args: ConfigSetNameArgs,
) -> Result<ConfigSetNameResult, ToolError> {
    let target = NodeName::try_from(args.name).map_err(|message| {
        ErrorBody::new(ErrorCode::InvalidArgs, format!("name: {message}."))
            .with_hint("Use lower-case letters, digits, - and _, starting with a letter or digit.")
    })?;
    if args.caller.as_deref() == Some(target.as_str()) {
        return Err(ErrorBody::new(
            ErrorCode::Conflict,
            format!(
                "Refusing to rename this node to {target}, which is the calling machine's own name."
            ),
        )
        .with_hint(
            "Check fleet.toml on the calling machine for a stale or misconfigured entry pointing at itself.",
        )
        .with_details(json!({
            "kind": "caller_name_conflict",
            "target": target.as_str(),
            "caller": target.as_str(),
        })));
    }

    let audit = SetNameAuditCtx {
        node: ctx.node().clone(),
        principal: ctx.principal().to_owned(),
        door: ctx.door(),
        device: ctx.device().map(str::to_owned),
        started: Instant::now(),
    };
    let config_dir = ctx.paths().config_dir().to_path_buf();
    let state_dir = ctx.paths().state_dir().to_path_buf();
    let previous = ctx.node_name().to_owned();
    let target_for_task = target.clone();
    let result = tokio::task::spawn_blocking(move || {
        set_local_node_name_blocking(&config_dir, &state_dir, &previous, &target_for_task, &audit)
    })
    .await
    .map_err(|error| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Updating node.toml stopped unexpectedly: {error}."),
        )
    })??;
    if result.changed {
        fleet.clear_cached_node(target.as_str());
    }
    Ok(result)
}

/// Direction of `fleet.sync`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SyncDirection {
    /// Compare BLAKE3 hashes without writing anything.
    #[default]
    Status,
    /// Send local shared documents to remote machines when they have not diverged.
    Push,
    /// Fetch shared documents from one remote machine when local copies have not diverged.
    Pull,
}

/// Per-document sync status reported by `fleet.sync`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    /// Local and remote bytes have the same hash (or both are absent).
    Same,
    /// Local document was pushed to the remote (or would be under `dry_run`).
    Pushed,
    /// Remote document was pulled locally (or would be under `dry_run`).
    Pulled,
    /// Removals (tombstones) were delivered, while live device changes were refused; see `detail`
    /// and `error`.
    Partial,
    /// Only the local node changed since the last recorded sync with this peer.
    ChangedHere,
    /// Only the remote node changed since the last recorded sync with this peer.
    ChangedThere,
    /// Both nodes differ from the last recorded sync (or both exist with different bytes and no prior sync).
    Both,
    /// The document exists only on this node (not on the remote).
    OnlyHere,
    /// The document exists only on the remote node (not on this node).
    OnlyThere,
    /// The destination changed since the last recorded sync with this peer (or existed without one).
    Conflict,
    /// Skipped for this caller (for example `devices.toml` when the caller does not hold the `owner` role); see `detail`.
    Skipped,
    /// Reading, validating, or writing failed; see `error`.
    Error,
}

/// Arguments of `fleet.sync`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SyncArgs {
    /// Machines to sync with; defaults to all machines in fleet.toml other than this node.
    #[serde(default)]
    machines: Option<Vec<String>>,
    /// Shared documents to sync; defaults to devices.toml, favorites.toml, fleet.toml, policy.toml, projects.toml, and any tools.d/*.toml files.
    #[serde(default)]
    documents: Option<Vec<String>>,
    /// `status` (default, compares hashes only), `push` (local -> remote), or `pull` (remote -> local).
    #[serde(default)]
    direction: SyncDirection,
    /// Source machine to pull from when `direction` is `pull`.
    #[serde(default)]
    from: Option<String>,
    /// Overwrite conflicts without failing (the receiver still validates every document strictly).
    #[serde(default)]
    force: bool,
    /// Report what would happen without modifying any configuration, backup, or sidecar files.
    #[serde(default)]
    dry_run: bool,
    /// Optional per-machine timeout in seconds (up to 300).
    #[serde(default)]
    timeout_s: Option<f64>,
    /// Optional audit metadata attached by this node during an automatic device-registry push after
    /// `device.enrol`, `device.set`, or `device.remove`. Valid only with `direction="push"` and
    /// `documents=["devices.toml"]` as owner.
    #[serde(default)]
    device_registry_push: Option<DeviceRegistryPushAudit>,
}

/// How `fleet.sync` handled a machine whose reported node name differed from its fleet name, or
/// whose target node answered for more than one fleet entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeNameSyncStatus {
    /// The remote node's host-derived name was written into `node.toml` (or would be under
    /// `dry_run`).
    Set,
    /// The remote node reports a different name and was left untouched (explicit in `node.toml`,
    /// no `node_id` from an older node or unwritable state dir, or read-only `status`/`pull`
    /// direction).
    NameMismatch,
    /// More than one fleet entry reported the same `node_id`, so none of them renamed it; see
    /// `other_entries` and `error`.
    Ambiguous,
    /// `node.toml` or `projects.toml` on the remote node is a symbolic link and must be edited by
    /// hand; see `detail` and `error`.
    Manual,
    /// Attempting to write `name` to `node.toml` failed; see `error`.
    Error,
}

/// Where a remote node's reported name came from before sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeNameSource {
    /// Explicitly configured in `node.toml`.
    Explicit,
    /// Derived from the host name (`node.toml` missing or omits `name`).
    Host,
    /// Not reported by the peer (an older node or unparseable `node.toml`).
    Unknown,
}

impl NodeNameSource {
    fn from_explicit(explicit: Option<bool>) -> Self {
        match explicit {
            Some(true) => Self::Explicit,
            Some(false) => Self::Host,
            None => Self::Unknown,
        }
    }
}

#[derive(Debug, Serialize)]
struct NodeNameSyncOutcome {
    status: NodeNameSyncStatus,
    expected: String,
    reported: String,
    source: NodeNameSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_entries: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    moved: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    conflicts: Vec<ProjectRenameConflict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
}

#[derive(Debug, Serialize)]
struct SyncResult {
    node: String,
    direction: SyncDirection,
    dry_run: bool,
    results: BTreeMap<String, BTreeMap<String, DocSyncOutcome>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    node_names: BTreeMap<String, NodeNameSyncOutcome>,
}

#[derive(Debug, Serialize)]
struct DocSyncOutcome {
    status: SyncStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_synced_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
}

async fn fleet_sync(fleet: &Fleet, ctx: &Ctx, args: SyncArgs) -> Result<SyncResult, ToolError> {
    let per_machine_timeout = match args.timeout_s {
        Some(secs) => {
            if !secs.is_finite() || secs <= 0.0 || secs > MAX_SYNC_TIMEOUT_S {
                return Err(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!(
                        "fleet.sync timeout_s must be greater than 0 and at most {MAX_SYNC_TIMEOUT_S}, and {secs} was given."
                    ),
                )
                .with_hint("Give timeout_s as a positive number of seconds up to 300."));
            }
            Some(Duration::from_secs_f64(secs))
        }
        None => None,
    };

    let here = ctx.node_name().to_owned();
    let fleet_file = ctx.config().get::<FleetFile>()?;

    // Validate requested document names up front so disallowed files fail immediately.
    let explicit_docs: Option<Vec<SharedDocument>> = match &args.documents {
        Some(names) => {
            let mut parsed = Vec::with_capacity(names.len());
            for name in names {
                parsed.push(SharedDocument::parse(name)?);
            }
            Some(parsed)
        }
        None => None,
    };

    if args.device_registry_push.is_some() {
        if ctx.grant().role() != OWNER {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                "`device_registry_push` requires the owner role on this node.",
            ));
        }
        if args.direction != SyncDirection::Push
            || explicit_docs.as_deref() != Some(&[SharedDocument::Devices])
        {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                "`device_registry_push` may only be used with direction=\"push\" and documents=[\"devices.toml\"].",
            ));
        }
    }

    let targets = resolve_sync_targets(&fleet_file, &here, &args)?;

    let local_docs = {
        let config_dir = ctx.paths().config_dir().to_path_buf();
        tokio::task::spawn_blocking(move || list_local_shared_documents(&config_dir))
            .await
            .map_err(|error| {
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Listing shared documents stopped unexpectedly: {error}."),
                )
            })??
    };

    let device_push_ref = args.device_registry_push.as_ref();
    let all_skipped_locally = args.direction != SyncDirection::Status
        && ctx.grant().role() != OWNER
        && explicit_docs.as_deref() == Some(&[SharedDocument::Devices]);

    // Step 1: Probe every target machine's identity concurrently before deciding any renames so
    // two fleet entries pointing at the same node never race to name it.
    let probe_results: BTreeMap<String, Result<Option<ReportedNode>, ErrorBody>> =
        if all_skipped_locally {
            BTreeMap::new()
        } else {
            type ProbeBatchItem = (String, Result<Option<ReportedNode>, ErrorBody>);
            let probe_futs: Vec<BoxFuture<'_, ProbeBatchItem>> = targets
                .iter()
                .map(|machine| {
                    let machine = machine.clone();
                    Box::pin(async move {
                        let outcome = match fleet
                            .probe_identity_with_timeout(ctx, &machine, per_machine_timeout)
                            .await
                        {
                            Ok(identity) => Ok(Some(identity)),
                            // On a relayed machine, a principal allowed `config.*` might not be
                            // allowed `meta.version`; keep document sync working.
                            Err(error) if error.code == ErrorCode::Denied => Ok(None),
                            Err(error) => Err(error),
                        };
                        (machine, outcome)
                    }) as BoxFuture<'_, _>
                })
                .collect();
            join_all_concurrent(probe_futs).await.into_iter().collect()
        };

    if ctx.is_cancelled() {
        return Err(ErrorBody::new(
            ErrorCode::Cancelled,
            "The call to fleet.sync was cancelled.",
        ));
    }

    // Step 2 & 3: Group answers by node_id, refuse ambiguous duplicates, and apply unambiguous
    // host-derived renames one at a time.
    let node_names = resolve_and_apply_node_names(
        fleet,
        ctx,
        &here,
        &probe_results,
        args.direction,
        args.dry_run,
        device_push_ref.is_some(),
        per_machine_timeout,
    )
    .await;

    if ctx.is_cancelled() {
        return Err(ErrorBody::new(
            ErrorCode::Cancelled,
            "The call to fleet.sync was cancelled.",
        ));
    }

    // Step 4: Sync shared documents across targets (reusing probe errors for unreachable peers).
    let mut results = BTreeMap::new();
    match args.direction {
        SyncDirection::Pull => {
            // Pull targets exactly one machine so local files are never overwritten by racing peers.
            if let Some(machine) = targets.into_iter().next() {
                let per_doc = match probe_results.get(&machine) {
                    Some(Err(probe_err)) => fallback_doc_outcomes_for_probe_error(
                        explicit_docs.as_deref(),
                        &local_docs,
                        args.direction,
                        ctx.grant().role(),
                        probe_err,
                    ),
                    _ => {
                        sync_one_machine_with_timeout(
                            fleet,
                            ctx,
                            &machine,
                            args.direction,
                            explicit_docs.as_deref(),
                            &local_docs,
                            args.force,
                            args.dry_run,
                            per_machine_timeout,
                            device_push_ref,
                        )
                        .await
                    }
                };
                let any_ok = per_doc.values().any(|o| o.status != SyncStatus::Error);
                results.insert(machine.clone(), per_doc);
                if explicit_docs.is_none() && !args.dry_run && any_ok {
                    crate::updates::pull_missing_sets_from_peer(
                        fleet,
                        ctx,
                        &machine,
                        per_machine_timeout,
                    )
                    .await;
                }
            }
        }
        SyncDirection::Status | SyncDirection::Push => {
            type MachineSyncBatchItem = (String, BTreeMap<String, DocSyncOutcome>);
            let probe_results_ref = &probe_results;
            let futs: Vec<BoxFuture<'_, MachineSyncBatchItem>> = targets
                .into_iter()
                .map(|machine| {
                    let explicit_docs = explicit_docs.as_deref();
                    let local_docs = local_docs.as_slice();
                    Box::pin(async move {
                        let per_doc = match probe_results_ref.get(&machine) {
                            Some(Err(probe_err)) => fallback_doc_outcomes_for_probe_error(
                                explicit_docs,
                                local_docs,
                                args.direction,
                                ctx.grant().role(),
                                probe_err,
                            ),
                            _ => {
                                sync_one_machine_with_timeout(
                                    fleet,
                                    ctx,
                                    &machine,
                                    args.direction,
                                    explicit_docs,
                                    local_docs,
                                    args.force,
                                    args.dry_run,
                                    per_machine_timeout,
                                    device_push_ref,
                                )
                                .await
                            }
                        };
                        (machine, per_doc)
                    }) as BoxFuture<'_, _>
                })
                .collect();
            let synced_peers = join_all_concurrent(futs).await;
            let reachable_for_updates: Vec<String> = if args.direction == SyncDirection::Push
                && explicit_docs.is_none()
                && !args.dry_run
            {
                synced_peers
                    .iter()
                    .filter(|(_, per_doc)| per_doc.values().any(|o| o.status != SyncStatus::Error))
                    .map(|(machine, _)| machine.clone())
                    .collect()
            } else {
                Vec::new()
            };
            for (machine, per_doc) in synced_peers {
                results.insert(machine, per_doc);
            }
            if ctx.is_cancelled() {
                return Err(ErrorBody::new(
                    ErrorCode::Cancelled,
                    "The call to fleet.sync was cancelled.",
                ));
            }
            if !reachable_for_updates.is_empty() {
                let update_futs: Vec<BoxFuture<'_, ()>> = reachable_for_updates
                    .iter()
                    .map(|machine| {
                        Box::pin(crate::updates::propagate_stored_sets_to_peer(
                            fleet,
                            ctx,
                            machine,
                            per_machine_timeout,
                        )) as BoxFuture<'_, ()>
                    })
                    .collect();
                let _ = join_all_concurrent(update_futs).await;
            }
        }
    }

    Ok(SyncResult {
        node: here,
        direction: args.direction,
        dry_run: args.dry_run,
        results,
        node_names,
    })
}

fn fallback_doc_outcomes_for_probe_error(
    explicit_docs: Option<&[SharedDocument]>,
    local_docs: &[String],
    direction: SyncDirection,
    role: &str,
    error: &ErrorBody,
) -> BTreeMap<String, DocSyncOutcome> {
    let mut map = BTreeMap::new();
    for doc in default_doc_list(explicit_docs, local_docs) {
        let outcome = if doc == SharedDocument::Devices
            && direction != SyncDirection::Status
            && role != OWNER
        {
            skipped_devices_outcome()
        } else {
            error_outcome(error.clone())
        };
        map.insert(doc.canonical_name(), outcome);
    }
    map
}

#[allow(clippy::too_many_arguments)]
async fn sync_one_machine_with_timeout(
    fleet: &Fleet,
    ctx: &Ctx,
    machine: &str,
    direction: SyncDirection,
    explicit_docs: Option<&[SharedDocument]>,
    local_docs: &[String],
    force: bool,
    dry_run: bool,
    timeout: Option<Duration>,
    device_registry_push: Option<&DeviceRegistryPushAudit>,
) -> BTreeMap<String, DocSyncOutcome> {
    let fut = sync_one_machine(
        fleet,
        ctx,
        machine,
        direction,
        explicit_docs,
        local_docs,
        force,
        dry_run,
        device_registry_push,
    );
    let Some(limit) = timeout else {
        return fut.await;
    };
    match tokio::time::timeout(limit, fut).await {
        Ok(outcomes) => outcomes,
        Err(_) => {
            let err = ErrorBody::new(
                ErrorCode::Timeout,
                format!(
                    "Timed out syncing with {machine} after {:.1}s.",
                    limit.as_secs_f64()
                ),
            )
            .with_machine(machine);
            let mut map = BTreeMap::new();
            for doc in default_doc_list(explicit_docs, local_docs) {
                map.insert(doc.canonical_name(), error_outcome(err.clone()));
            }
            map
        }
    }
}

fn resolve_sync_targets(
    fleet_file: &FleetFile,
    here: &str,
    args: &SyncArgs,
) -> Result<Vec<String>, ErrorBody> {
    match args.direction {
        SyncDirection::Pull => {
            let source = match (&args.from, &args.machines) {
                (Some(from), Some(machines)) => {
                    if machines.len() != 1 || machines[0] != *from {
                        return Err(ErrorBody::new(
                            ErrorCode::InvalidArgs,
                            "For pull, `from` and `machines` must not name different machines.",
                        )
                        .with_hint("Pass `from` naming the single machine to pull from."));
                    }
                    from.clone()
                }
                (Some(from), None) => from.clone(),
                (None, Some(machines)) if machines.len() == 1 => machines[0].clone(),
                (None, _) => {
                    return Err(ErrorBody::new(
                        ErrorCode::InvalidArgs,
                        "fleet.sync with direction=\"pull\" requires `from` naming one machine.",
                    )
                    .with_hint("Pass `from=<machine>` to choose which machine to pull from."));
                }
            };
            if source == here {
                return Err(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    format!("Cannot pull configuration from {here}, which is this node."),
                ));
            }
            Ok(vec![source])
        }
        SyncDirection::Status | SyncDirection::Push => {
            if args.from.is_some() {
                return Err(ErrorBody::new(
                    ErrorCode::InvalidArgs,
                    "`from` is only used when direction is \"pull\".",
                )
                .with_hint("Use `machines` to select targets for status or push."));
            }
            match &args.machines {
                Some(machines) => {
                    let mut out = Vec::new();
                    let mut seen = BTreeSet::new();
                    for machine in machines {
                        if machine == here {
                            return Err(ErrorBody::new(
                                ErrorCode::InvalidArgs,
                                format!("Cannot sync with {here}, which is this node."),
                            ));
                        }
                        if seen.insert(machine.clone()) {
                            out.push(machine.clone());
                        }
                    }
                    Ok(out)
                }
                None => Ok(fleet_file
                    .machines
                    .keys()
                    .filter(|name| name.as_str() != here)
                    .cloned()
                    .collect()),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn sync_one_machine(
    fleet: &Fleet,
    ctx: &Ctx,
    machine: &str,
    direction: SyncDirection,
    explicit_docs: Option<&[SharedDocument]>,
    local_docs: &[String],
    force: bool,
    dry_run: bool,
    device_registry_push: Option<&DeviceRegistryPushAudit>,
) -> BTreeMap<String, DocSyncOutcome> {
    let docs = match determine_documents_for_machine(fleet, ctx, machine, explicit_docs, local_docs)
        .await
    {
        Ok(docs) => docs,
        Err(error) => {
            let mut map = BTreeMap::new();
            let fallback_docs = default_doc_list(explicit_docs, local_docs);
            for doc in fallback_docs {
                map.insert(doc.canonical_name(), error_outcome(error.clone()));
            }
            return map;
        }
    };

    let mut outcomes = BTreeMap::new();
    for doc in docs {
        let name = doc.canonical_name();
        let outcome = sync_one_document(
            fleet,
            ctx,
            machine,
            &doc,
            direction,
            force,
            dry_run,
            device_registry_push,
        )
        .await;
        outcomes.insert(name, outcome);
    }
    outcomes
}

fn join_machine_names(entries: &[String]) -> String {
    match entries {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_and_apply_node_names(
    fleet: &Fleet,
    ctx: &Ctx,
    here: &str,
    probes: &BTreeMap<String, Result<Option<ReportedNode>, ErrorBody>>,
    direction: SyncDirection,
    dry_run: bool,
    is_device_registry_push: bool,
    per_machine_timeout: Option<Duration>,
) -> BTreeMap<String, NodeNameSyncOutcome> {
    // Only a reported `node_id` proves two fleet entries reached the same Legion node.
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (machine, probe) in probes {
        if let Ok(Some(reported)) = probe
            && let Some(node_id) = reported.node_id.as_deref().filter(|s| !s.is_empty())
        {
            groups
                .entry(node_id.to_owned())
                .or_default()
                .push(machine.clone());
        }
    }

    let mut outcomes = BTreeMap::new();
    let mut ambiguous_machines = BTreeSet::new();
    for entries in groups.values() {
        if entries.len() <= 1 {
            continue;
        }
        let names_joined = join_machine_names(entries);
        let message = format!(
            "{names_joined} answered with the same identity. If they are one machine, remove the entry that is out of date. If they are two machines whose Legion state was copied, delete `node-id` in the state directory of one and sync again."
        );
        let hint = "Remove the out-of-date entry from fleet.toml, or delete `node-id` in one machine's state directory if they are separate machines, then run `legion fleet.sync direction=push` again.";
        for machine in entries {
            ambiguous_machines.insert(machine.clone());
            let Some(Ok(Some(reported))) = probes.get(machine) else {
                continue;
            };
            let others: Vec<String> = entries
                .iter()
                .filter(|other| other.as_str() != machine.as_str())
                .cloned()
                .collect();
            outcomes.insert(
                machine.clone(),
                NodeNameSyncOutcome {
                    status: NodeNameSyncStatus::Ambiguous,
                    expected: machine.clone(),
                    reported: reported.node.clone(),
                    source: NodeNameSource::from_explicit(reported.explicit),
                    backup: None,
                    other_entries: others,
                    moved: Vec::new(),
                    conflicts: Vec::new(),
                    detail: Some(message.clone()),
                    error: Some(
                        ErrorBody::new(ErrorCode::Conflict, message.clone())
                            .with_hint(hint)
                            .with_machine(machine)
                            .with_details(json!({
                                "kind": "ambiguous_fleet_entries",
                                "entries": entries,
                                "expected": machine,
                                "reported": reported.node,
                            })),
                    ),
                },
            );
        }
    }

    // Apply unambiguous renames sequentially (one machine at a time).
    for (machine, probe) in probes {
        if ambiguous_machines.contains(machine) {
            continue;
        }
        let Ok(Some(identity)) = probe else {
            continue;
        };
        if identity.node == *machine {
            continue;
        }
        if ctx.is_cancelled() {
            break;
        }
        let outcome = apply_one_machine_node_name(
            fleet,
            ctx,
            here,
            machine,
            identity,
            direction,
            dry_run,
            is_device_registry_push,
            per_machine_timeout,
        )
        .await;
        outcomes.insert(machine.clone(), outcome);
    }

    outcomes
}

#[allow(clippy::too_many_arguments)]
async fn apply_one_machine_node_name(
    fleet: &Fleet,
    ctx: &Ctx,
    here: &str,
    machine: &str,
    identity: &ReportedNode,
    direction: SyncDirection,
    dry_run: bool,
    is_device_registry_push: bool,
    per_machine_timeout: Option<Duration>,
) -> NodeNameSyncOutcome {
    let reported = identity.node.clone();
    let has_node_id = identity.node_id.as_deref().is_some_and(|s| !s.is_empty());
    match identity.explicit {
        Some(false) if !has_node_id => NodeNameSyncOutcome {
            status: NodeNameSyncStatus::NameMismatch,
            expected: machine.to_owned(),
            reported: reported.clone(),
            source: NodeNameSource::Host,
            backup: None,
            other_entries: Vec::new(),
            moved: Vec::new(),
            conflicts: Vec::new(),
            detail: Some(format!(
                "{machine} calls itself {reported} (host-derived) and did not report a node identity (older Legion or its state directory is not writable); left unchanged."
            )),
            error: Some(
                ErrorBody::new(
                    ErrorCode::Conflict,
                    format!("{machine} calls itself {reported}."),
                )
                .with_hint(format!(
                    "Ensure {machine} runs current Legion with a writable state directory, or set `name = \"{machine}\"` in its node.toml."
                ))
                .with_machine(machine)
                .with_details(json!({
                    "kind": "name_mismatch",
                    "expected": machine,
                    "reported": reported,
                    "reason": "missing_node_id",
                })),
            ),
        },
        Some(false) => {
            if direction == SyncDirection::Push && !is_device_registry_push {
                if dry_run {
                    return NodeNameSyncOutcome {
                        status: NodeNameSyncStatus::Set,
                        expected: machine.to_owned(),
                        reported: reported.clone(),
                        source: NodeNameSource::Host,
                        backup: None,
                        other_entries: Vec::new(),
                        moved: Vec::new(),
                        conflicts: Vec::new(),
                        detail: Some(format!(
                            "Would set `name = \"{machine}\"` in node.toml on {machine} (was host-derived {reported}; dry_run)."
                        )),
                        error: None,
                    };
                }
                let call_fut = fleet.call_remote(
                    ctx,
                    machine,
                    "config.set_name",
                    json!({
                        "name": machine,
                        "caller": here,
                    }),
                    EventSink::discard(),
                );
                let call_res = match per_machine_timeout {
                    Some(limit) => match tokio::time::timeout(limit, call_fut).await {
                        Ok(res) => res,
                        Err(_) => Err(ErrorBody::new(
                            ErrorCode::Timeout,
                            format!(
                                "Timed out setting node name on {machine} after {:.1}s.",
                                limit.as_secs_f64()
                            ),
                        )
                        .with_machine(machine)),
                    },
                    None => call_fut.await,
                };
                match call_res {
                    Ok(value) => match serde_json::from_value::<ConfigSetNameResult>(value) {
                        Ok(written) => {
                            fleet.record_reported_node(
                                machine,
                                ReportedNode {
                                    node: machine.to_owned(),
                                    explicit: Some(true),
                                    node_id: identity.node_id.clone(),
                                },
                            );
                            fleet.evict(machine).await;
                            NodeNameSyncOutcome {
                                status: NodeNameSyncStatus::Set,
                                expected: machine.to_owned(),
                                reported: reported.clone(),
                                source: NodeNameSource::Host,
                                backup: written.backup,
                                other_entries: Vec::new(),
                                moved: written.moved,
                                conflicts: written.conflicts,
                                detail: Some(format!(
                                    "Set `name = \"{machine}\"` in node.toml on {machine} (was host-derived {reported})."
                                )),
                                error: None,
                            }
                        }
                        Err(error) => NodeNameSyncOutcome {
                            status: NodeNameSyncStatus::Error,
                            expected: machine.to_owned(),
                            reported,
                            source: NodeNameSource::Host,
                            backup: None,
                            other_entries: Vec::new(),
                            moved: Vec::new(),
                            conflicts: Vec::new(),
                            detail: None,
                            error: Some(
                                ErrorBody::new(
                                    ErrorCode::Failed,
                                    format!(
                                        "Remote config.set_name returned an unexpected shape: {error}."
                                    ),
                                )
                                .with_machine(machine),
                            ),
                        },
                    },
                    Err(mut error) if is_linked_config_error(&error) => {
                        let file_name = error
                            .details
                            .as_ref()
                            .and_then(|d| d.get("file"))
                            .and_then(Value::as_str)
                            .unwrap_or("node.toml");
                        let message = format!(
                            "{file_name} on {machine} is a link; Legion does not write through links."
                        );
                        error.message = message.clone();
                        NodeNameSyncOutcome {
                            status: NodeNameSyncStatus::Manual,
                            expected: machine.to_owned(),
                            reported,
                            source: NodeNameSource::Host,
                            backup: None,
                            other_entries: Vec::new(),
                            moved: Vec::new(),
                            conflicts: Vec::new(),
                            detail: Some(message),
                            error: Some(error),
                        }
                    }
                    Err(error) if is_name_mismatch_error(&error) => NodeNameSyncOutcome {
                        status: NodeNameSyncStatus::NameMismatch,
                        expected: machine.to_owned(),
                        reported,
                        source: NodeNameSource::Explicit,
                        backup: None,
                        other_entries: Vec::new(),
                        moved: Vec::new(),
                        conflicts: Vec::new(),
                        detail: Some(error.message.clone()),
                        error: Some(error),
                    },
                    Err(error) if error.code == ErrorCode::UnknownTool => NodeNameSyncOutcome {
                        status: NodeNameSyncStatus::NameMismatch,
                        expected: machine.to_owned(),
                        reported: reported.clone(),
                        source: NodeNameSource::Host,
                        backup: None,
                        other_entries: Vec::new(),
                        moved: Vec::new(),
                        conflicts: Vec::new(),
                        detail: Some(format!(
                            "{machine} calls itself {reported}, and does not offer config.set_name; left unchanged."
                        )),
                        error: Some(
                            ErrorBody::new(
                                ErrorCode::Conflict,
                                format!("{machine} calls itself {reported}."),
                            )
                            .with_hint(format!(
                                "Update legion on {machine}, or set `name = \"{machine}\"` in its node.toml."
                            ))
                            .with_machine(machine)
                            .with_details(json!({
                                "kind": "name_mismatch",
                                "expected": machine,
                                "reported": reported,
                                "explicit": false,
                            })),
                        ),
                    },
                    Err(error) => NodeNameSyncOutcome {
                        status: NodeNameSyncStatus::Error,
                        expected: machine.to_owned(),
                        reported,
                        source: NodeNameSource::Host,
                        backup: None,
                        other_entries: Vec::new(),
                        moved: Vec::new(),
                        conflicts: Vec::new(),
                        detail: None,
                        error: Some(error),
                    },
                }
            } else {
                NodeNameSyncOutcome {
                    status: NodeNameSyncStatus::NameMismatch,
                    expected: machine.to_owned(),
                    reported: reported.clone(),
                    source: NodeNameSource::Host,
                    backup: None,
                    other_entries: Vec::new(),
                    moved: Vec::new(),
                    conflicts: Vec::new(),
                    detail: Some(format!(
                        "{machine} calls itself {reported} (host-derived; no explicit name in node.toml). Run `legion fleet.sync direction=push machines='[\"{machine}\"]'` to set it."
                    )),
                    error: Some(name_mismatch_error(machine, &reported)),
                }
            }
        }
        Some(true) => NodeNameSyncOutcome {
            status: NodeNameSyncStatus::NameMismatch,
            expected: machine.to_owned(),
            reported: reported.clone(),
            source: NodeNameSource::Explicit,
            backup: None,
            other_entries: Vec::new(),
            moved: Vec::new(),
            conflicts: Vec::new(),
            detail: Some(format!(
                "{machine} calls itself {reported} (set explicitly in node.toml); left unchanged."
            )),
            error: Some(
                ErrorBody::new(
                    ErrorCode::Conflict,
                    format!("{machine} calls itself {reported}."),
                )
                .with_hint(format!(
                    "Edit node.toml on {machine} to set `name = \"{machine}\"`, or rename the entry in fleet.toml to `{reported}`."
                ))
                .with_machine(machine)
                .with_details(json!({
                    "kind": "name_mismatch",
                    "expected": machine,
                    "reported": reported,
                    "explicit": true,
                })),
            ),
        },
        None => NodeNameSyncOutcome {
            status: NodeNameSyncStatus::NameMismatch,
            expected: machine.to_owned(),
            reported: reported.clone(),
            source: NodeNameSource::Unknown,
            backup: None,
            other_entries: Vec::new(),
            moved: Vec::new(),
            conflicts: Vec::new(),
            detail: Some(format!(
                "{machine} calls itself {reported} and did not report a node identity or whether that name is explicit (older Legion); left unchanged."
            )),
            error: Some(
                ErrorBody::new(
                    ErrorCode::Conflict,
                    format!("{machine} calls itself {reported}."),
                )
                .with_hint(format!(
                    "Update legion on {machine}, or set `name = \"{machine}\"` in its node.toml."
                ))
                .with_machine(machine)
                .with_details(json!({
                    "kind": "name_mismatch",
                    "expected": machine,
                    "reported": reported,
                    "source": "unknown",
                })),
            ),
        },
    }
}

/// Drives borrowed machine-sync futures concurrently on the current task so every remote call
/// goes straight through [`Fleet::call_remote`] with the caller's live [`Ctx`].
pub(crate) async fn join_all_concurrent<T>(futures: Vec<BoxFuture<'_, T>>) -> Vec<T> {
    let mut pending: Vec<Option<BoxFuture<'_, T>>> = futures.into_iter().map(Some).collect();
    let mut done: Vec<Option<T>> = (0..pending.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut remaining = 0;
        for (slot, out) in pending.iter_mut().zip(done.iter_mut()) {
            if let Some(fut) = slot.as_mut() {
                match fut.as_mut().poll(cx) {
                    std::task::Poll::Ready(val) => {
                        *out = Some(val);
                        *slot = None;
                    }
                    std::task::Poll::Pending => remaining += 1,
                }
            }
        }
        if remaining == 0 {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    done.into_iter().flatten().collect()
}

async fn determine_documents_for_machine(
    fleet: &Fleet,
    ctx: &Ctx,
    machine: &str,
    explicit_docs: Option<&[SharedDocument]>,
    local_docs: &[String],
) -> Result<Vec<SharedDocument>, ErrorBody> {
    if let Some(explicit) = explicit_docs {
        return Ok(explicit.to_vec());
    }
    let mut names: BTreeSet<String> = FIXED_SHARED_DOCUMENTS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    for name in local_docs {
        names.insert(name.clone());
    }
    match fleet
        .call_remote(ctx, machine, "config.list", json!({}), EventSink::discard())
        .await
    {
        Ok(value) => {
            if let Ok(listed) = serde_json::from_value::<ConfigListResult>(value) {
                for name in listed.documents {
                    if SharedDocument::parse(&name).is_ok() {
                        names.insert(name);
                    }
                }
            }
        }
        Err(error) if error.code == ErrorCode::UnknownTool => {}
        Err(error) => return Err(error),
    }
    Ok(names
        .into_iter()
        .filter_map(|name| SharedDocument::parse(&name).ok())
        .collect())
}

fn default_doc_list(
    explicit_docs: Option<&[SharedDocument]>,
    local_docs: &[String],
) -> Vec<SharedDocument> {
    if let Some(explicit) = explicit_docs {
        return explicit.to_vec();
    }
    let mut names: BTreeSet<String> = FIXED_SHARED_DOCUMENTS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    for name in local_docs {
        names.insert(name.clone());
    }
    names
        .into_iter()
        .filter_map(|name| SharedDocument::parse(&name).ok())
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn sync_one_document(
    fleet: &Fleet,
    ctx: &Ctx,
    machine: &str,
    doc: &SharedDocument,
    direction: SyncDirection,
    force: bool,
    dry_run: bool,
    device_registry_push: Option<&DeviceRegistryPushAudit>,
) -> DocSyncOutcome {
    if *doc == SharedDocument::Devices {
        return sync_devices_document(
            fleet,
            ctx,
            machine,
            direction,
            dry_run,
            device_registry_push,
        )
        .await;
    }
    if *doc == SharedDocument::Favorites {
        return sync_favorites_document(fleet, ctx, machine, direction, dry_run).await;
    }

    let config_dir = ctx.paths().config_dir().to_path_buf();
    let state_dir = ctx.paths().state_dir().to_path_buf();
    let doc_clone = doc.clone();

    let local =
        match tokio::task::spawn_blocking(move || read_local_document(&config_dir, &doc_clone))
            .await
        {
            Ok(Ok(read)) => read,
            Ok(Err(error)) => return error_outcome(error),
            Err(error) => {
                return error_outcome(ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Reading local document stopped unexpectedly: {error}."),
                ));
            }
        };

    let sidecar_state = state_dir.clone();
    let doc_for_sidecar = doc.clone();
    let sidecar =
        match tokio::task::spawn_blocking(move || read_sidecar(&sidecar_state, &doc_for_sidecar))
            .await
        {
            Ok(Ok(sidecar)) => sidecar,
            Ok(Err(error)) => return error_outcome(error),
            Err(error) => {
                return error_outcome(ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Reading sync sidecar stopped unexpectedly: {error}."),
                ));
            }
        };
    let last_synced_hash = sidecar.peers.get(machine).map(|rec| rec.hash.clone());

    let remote_val = match fleet
        .call_remote(
            ctx,
            machine,
            "config.read",
            json!({"document": doc.canonical_name()}),
            EventSink::discard(),
        )
        .await
    {
        Ok(val) => val,
        Err(error) => return error_outcome(error),
    };
    let remote: ConfigReadResult = match serde_json::from_value(remote_val) {
        Ok(parsed) => parsed,
        Err(error) => {
            return error_outcome(ErrorBody::new(
                ErrorCode::Failed,
                format!("Remote config.read returned an unexpected shape: {error}."),
            ));
        }
    };

    let decision = decide_sync(
        direction,
        local.hash.as_deref(),
        remote.hash.as_deref(),
        last_synced_hash.as_deref(),
        force,
    );

    match decision {
        SyncDecision::Same => {
            if !dry_run
                && direction != SyncDirection::Status
                && let Some(hash) = local.hash.as_deref()
                && last_synced_hash.as_deref() != Some(hash)
            {
                let _ = record_sidecar_async(&state_dir, doc, machine, hash).await;
            }
            DocSyncOutcome {
                status: SyncStatus::Same,
                local_hash: local.hash,
                remote_hash: remote.hash,
                last_synced_hash,
                backup: None,
                detail: None,
                warnings: Vec::new(),
                error: None,
            }
        }
        SyncDecision::Report(status, reason) => DocSyncOutcome {
            status,
            local_hash: local.hash,
            remote_hash: remote.hash,
            last_synced_hash,
            backup: None,
            detail: reason,
            warnings: Vec::new(),
            error: None,
        },
        SyncDecision::Conflict(reason) => DocSyncOutcome {
            status: SyncStatus::Conflict,
            local_hash: local.hash,
            remote_hash: remote.hash,
            last_synced_hash,
            backup: None,
            detail: Some(reason),
            warnings: Vec::new(),
            error: None,
        },
        SyncDecision::Push => {
            let Some(local_content) = local.content else {
                return DocSyncOutcome {
                    status: SyncStatus::OnlyThere,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: Some("Document does not exist locally.".to_owned()),
                    warnings: Vec::new(),
                    error: None,
                };
            };
            let Some(local_hash) = local.hash.clone() else {
                return error_outcome(ErrorBody::new(
                    ErrorCode::Internal,
                    "Local document had content without a hash.",
                ));
            };
            if dry_run {
                return DocSyncOutcome {
                    status: SyncStatus::Pushed,
                    local_hash: Some(local_hash),
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: Some("Would push to remote (dry_run).".to_owned()),
                    warnings: Vec::new(),
                    error: None,
                };
            }
            let mut write_args = json!({
                "document": doc.canonical_name(),
                "content": local_content,
            });
            if !force && let Some(obj) = write_args.as_object_mut() {
                match remote.hash {
                    Some(ref rh) => {
                        obj.insert("expect_hash".to_owned(), json!(rh));
                    }
                    None => {
                        obj.insert("expect_absent".to_owned(), json!(true));
                    }
                }
            }
            let push = async |args: Value| {
                fleet
                    .call_remote(ctx, machine, "config.write", args, EventSink::discard())
                    .await
            };
            let mut reply = push(write_args.clone()).await;
            if reply.as_ref().is_err_and(is_unread_rules_refusal) {
                // This machine may be the one that is a version ahead. What the rules cost there
                // comes back as a warning.
                write_args["accept_unread"] = json!(true);
                reply = push(write_args).await;
            }
            match reply {
                Ok(val) => {
                    let written: ConfigWriteResult = match serde_json::from_value(val) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            return error_outcome(ErrorBody::new(
                                ErrorCode::Failed,
                                format!(
                                    "Remote config.write returned an unexpected shape: {error}."
                                ),
                            ));
                        }
                    };
                    if let Err(error) =
                        record_sidecar_async(&state_dir, doc, machine, &written.hash).await
                    {
                        return error_outcome(error);
                    }
                    DocSyncOutcome {
                        status: SyncStatus::Pushed,
                        local_hash: Some(local_hash),
                        remote_hash: Some(written.hash.clone()),
                        last_synced_hash: Some(written.hash),
                        backup: written.backup,
                        detail: None,
                        warnings: written.warnings,
                        error: None,
                    }
                }
                Err(error) if error.code == ErrorCode::Conflict => DocSyncOutcome {
                    status: SyncStatus::Conflict,
                    local_hash: Some(local_hash),
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: Some(error.message.clone()),
                    warnings: Vec::new(),
                    error: Some(error),
                },
                Err(error) => DocSyncOutcome {
                    status: SyncStatus::Error,
                    local_hash: Some(local_hash),
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: None,
                    warnings: Vec::new(),
                    error: Some(error),
                },
            }
        }
        SyncDecision::Pull => {
            let Some(remote_content) = remote.content else {
                return error_outcome(ErrorBody::new(
                    ErrorCode::Failed,
                    "Remote config.read reported exists=true without content.",
                ));
            };
            let Some(remote_hash) = remote.hash.clone() else {
                return error_outcome(ErrorBody::new(
                    ErrorCode::Failed,
                    "Remote config.read reported exists=true without hash.",
                ));
            };
            if dry_run {
                let target = doc.config_path(ctx.paths().config_dir());
                let is_builtin = |name: &str| ctx.has_builtin(name);
                if let Err(error) = doc.validate(&target, &remote_content, &is_builtin) {
                    return DocSyncOutcome {
                        status: SyncStatus::Error,
                        local_hash: local.hash,
                        remote_hash: Some(remote_hash),
                        last_synced_hash,
                        backup: None,
                        detail: None,
                        warnings: Vec::new(),
                        error: Some(error),
                    };
                }
                return DocSyncOutcome {
                    status: SyncStatus::Pulled,
                    local_hash: local.hash,
                    remote_hash: Some(remote_hash),
                    last_synced_hash,
                    backup: None,
                    detail: Some("Would pull from remote (dry_run).".to_owned()),
                    warnings: unread_rule_warnings(doc, &target, &remote_content),
                    error: None,
                };
            }
            let (expect_hash, expect_absent) = if force {
                (None, false)
            } else {
                match local.hash.clone() {
                    Some(lh) => (Some(lh), false),
                    None => (None, true),
                }
            };
            match apply_local_write(
                ctx,
                doc.clone(),
                remote_content,
                expect_hash,
                expect_absent,
                None,
            )
            .await
            {
                Ok(written) => {
                    if let Err(error) =
                        record_sidecar_async(&state_dir, doc, machine, &written.hash_after).await
                    {
                        return error_outcome(error);
                    }
                    DocSyncOutcome {
                        status: SyncStatus::Pulled,
                        local_hash: Some(written.hash_after.clone()),
                        remote_hash: Some(remote_hash),
                        last_synced_hash: Some(written.hash_after),
                        backup: written.backup,
                        detail: None,
                        warnings: written.warnings,
                        error: None,
                    }
                }
                Err(error) if error.code == ErrorCode::Conflict => DocSyncOutcome {
                    status: SyncStatus::Conflict,
                    local_hash: local.hash,
                    remote_hash: Some(remote_hash),
                    last_synced_hash,
                    backup: None,
                    detail: Some(error.message.clone()),
                    warnings: Vec::new(),
                    error: Some(error),
                },
                Err(error) => DocSyncOutcome {
                    status: SyncStatus::Error,
                    local_hash: local.hash,
                    remote_hash: Some(remote_hash),
                    last_synced_hash,
                    backup: None,
                    detail: None,
                    warnings: Vec::new(),
                    error: Some(error),
                },
            }
        }
    }
}

fn skipped_devices_outcome() -> DocSyncOutcome {
    DocSyncOutcome {
        status: SyncStatus::Skipped,
        local_hash: None,
        remote_hash: None,
        last_synced_hash: None,
        backup: None,
        detail: Some(
            "Syncing devices.toml requires the owner role on this node; skipped for non-owner callers."
                .to_owned(),
        ),
        warnings: Vec::new(),
        error: None,
    }
}

async fn sync_favorites_document(
    fleet: &Fleet,
    ctx: &Ctx,
    machine: &str,
    direction: SyncDirection,
    dry_run: bool,
) -> DocSyncOutcome {
    let doc = SharedDocument::Favorites;
    let state_dir = ctx.paths().state_dir().to_path_buf();

    let local = match read_local_document_for_ctx(ctx, &doc).await {
        Ok(read) => read,
        Err(error) => return error_outcome(error),
    };
    let sidecar_state = state_dir.clone();
    let sidecar = match tokio::task::spawn_blocking(move || {
        read_sidecar(&sidecar_state, &SharedDocument::Favorites)
    })
    .await
    {
        Ok(Ok(sidecar)) => sidecar,
        Ok(Err(error)) => return error_outcome(error),
        Err(error) => {
            return error_outcome(ErrorBody::new(
                ErrorCode::Internal,
                format!("Reading sync sidecar stopped unexpectedly: {error}."),
            ));
        }
    };
    let last_synced_hash = sidecar.peers.get(machine).map(|rec| rec.hash.clone());

    let remote_val = match fleet
        .call_remote(
            ctx,
            machine,
            "config.read",
            json!({"document": "favorites.toml"}),
            EventSink::discard(),
        )
        .await
    {
        Ok(val) => val,
        Err(error) => return error_outcome(error),
    };
    let remote: ConfigReadResult = match serde_json::from_value(remote_val) {
        Ok(parsed) => parsed,
        Err(error) => {
            return error_outcome(ErrorBody::new(
                ErrorCode::Failed,
                format!("Remote config.read returned an unexpected shape: {error}."),
            ));
        }
    };

    let local_path = doc.config_path(ctx.paths().config_dir());
    let local_favs = match local.content.as_deref() {
        Some(text) => match parse_favorites_bytes(&local_path, text.as_bytes()) {
            Ok(parsed) => parsed,
            Err(error) => return error_outcome(error),
        },
        None => FavoritesFile::default(),
    };
    let remote_favs = match remote.content.as_deref() {
        Some(text) => match parse_favorites_bytes(Path::new("favorites.toml"), text.as_bytes()) {
            Ok(parsed) => parsed,
            Err(error) => return error_outcome(error),
        },
        None => FavoritesFile::default(),
    };

    let now = Timestamp::now();
    let (sanitized_remote, mut sync_warnings) = sanitize_received_favorites(&remote_favs, now);
    let mut merged = merge_favorites(&local_favs, &sanitized_remote);
    let compact = compact_favorites(&mut merged);
    if compact.dropped_live_for_size > 0 {
        let noun = if compact.dropped_live_for_size == 1 {
            "oldest-added favourite was"
        } else {
            "oldest-added favourites were"
        };
        sync_warnings.push(format!(
            "favorites.toml reached its 4 MiB size limit, so the {} {noun} dropped to fit.",
            compact.dropped_live_for_size
        ));
    }
    if let Err(reason) = legion_core::Document::validate(&merged) {
        return error_outcome(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("Merged favorites.toml is invalid: {reason}."),
        ));
    }

    if direction == SyncDirection::Status {
        let (status, detail) = if local_favs == remote_favs && local.exists == remote.exists {
            (SyncStatus::Same, None)
        } else if local.exists && !remote.exists {
            (
                SyncStatus::OnlyHere,
                Some(format!("favorites.toml exists here but not on {machine}.")),
            )
        } else if !local.exists && remote.exists {
            (
                SyncStatus::OnlyThere,
                Some(format!("favorites.toml exists on {machine} but not here.")),
            )
        } else if merged == local_favs && merged != remote_favs {
            (
                SyncStatus::ChangedHere,
                Some("Local favorites.toml has newer entries or removals.".to_owned()),
            )
        } else if merged == remote_favs && merged != local_favs {
            (
                SyncStatus::ChangedThere,
                Some(format!(
                    "{machine}'s favorites.toml has newer entries or removals."
                )),
            )
        } else {
            (
                SyncStatus::Both,
                Some(format!(
                    "Both this node and {machine} changed favorites.toml; push or pull merges them cleanly."
                )),
            )
        };
        return DocSyncOutcome {
            status,
            local_hash: local.hash,
            remote_hash: remote.hash,
            last_synced_hash,
            backup: None,
            detail,
            warnings: Vec::new(),
            error: None,
        };
    }

    match direction {
        SyncDirection::Push => {
            let empty_both = !local.exists && !remote.exists;
            let remote_needs_update = !empty_both && (!remote.exists || merged != remote_favs);
            let local_needs_update = !empty_both && (!local.exists || merged != local_favs);

            if !remote_needs_update && !local_needs_update {
                if !dry_run
                    && local.hash == remote.hash
                    && let Some(ref lh) = local.hash
                    && last_synced_hash.as_deref() != Some(lh.as_str())
                {
                    let _ = record_sidecar_async(&state_dir, &doc, machine, lh).await;
                }
                return DocSyncOutcome {
                    status: SyncStatus::Same,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: None,
                    warnings: Vec::new(),
                    error: None,
                };
            }

            if dry_run {
                return DocSyncOutcome {
                    status: SyncStatus::Pushed,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: Some(
                        "Would merge and push favorites.toml to remote (dry_run).".to_owned(),
                    ),
                    warnings: Vec::new(),
                    error: None,
                };
            }

            let merged_toml = merged.to_toml_string();
            let merged_hash = hash_bytes(merged_toml.as_bytes()).to_string();
            let mut final_remote_hash = remote.hash.clone();
            let mut to_merge_locally = merged_toml.clone();

            if remote_needs_update {
                match fleet
                    .call_remote(
                        ctx,
                        machine,
                        "config.write",
                        json!({
                            "document": "favorites.toml",
                            "content": merged_toml,
                        }),
                        EventSink::discard(),
                    )
                    .await
                {
                    Ok(val) => {
                        let written: ConfigWriteResult = match serde_json::from_value(val) {
                            Ok(parsed) => parsed,
                            Err(error) => {
                                return error_outcome(ErrorBody::new(
                                    ErrorCode::Failed,
                                    format!(
                                        "Remote config.write returned an unexpected shape: {error}."
                                    ),
                                ));
                            }
                        };
                        final_remote_hash = Some(written.hash.clone());
                        sync_warnings.extend(written.warnings);
                        if written.hash != merged_hash
                            && let Ok(again_val) = fleet
                                .call_remote(
                                    ctx,
                                    machine,
                                    "config.read",
                                    json!({"document": "favorites.toml"}),
                                    EventSink::discard(),
                                )
                                .await
                            && let Ok(again) = serde_json::from_value::<ConfigReadResult>(again_val)
                            && let Some(again_content) = again.content
                        {
                            to_merge_locally = again_content;
                        }
                    }
                    Err(error) => {
                        return DocSyncOutcome {
                            status: SyncStatus::Error,
                            local_hash: local.hash,
                            remote_hash: remote.hash,
                            last_synced_hash,
                            backup: None,
                            detail: None,
                            warnings: Vec::new(),
                            error: Some(error),
                        };
                    }
                }
            }

            let mut final_local_hash = local.hash.clone();
            let mut local_backup = None;
            if local_needs_update || final_remote_hash.as_deref() != final_local_hash.as_deref() {
                match apply_local_write(ctx, doc.clone(), to_merge_locally, None, false, None).await
                {
                    Ok(written) => {
                        final_local_hash = Some(written.hash_after);
                        local_backup = written.backup;
                        for w in written.warnings {
                            if !sync_warnings.contains(&w) {
                                sync_warnings.push(w);
                            }
                        }
                    }
                    Err(error) => {
                        return DocSyncOutcome {
                            status: SyncStatus::Error,
                            local_hash: final_local_hash,
                            remote_hash: final_remote_hash,
                            last_synced_hash,
                            backup: None,
                            detail: None,
                            warnings: Vec::new(),
                            error: Some(error),
                        };
                    }
                }
            }

            let agreed = final_local_hash
                .as_deref()
                .filter(|lh| final_remote_hash.as_deref() == Some(*lh))
                .map(str::to_owned);
            if let Some(ref hash) = agreed {
                let _ = record_sidecar_async(&state_dir, &doc, machine, hash).await;
            }

            DocSyncOutcome {
                status: SyncStatus::Pushed,
                local_hash: final_local_hash,
                remote_hash: final_remote_hash,
                last_synced_hash: agreed.or(last_synced_hash),
                backup: local_backup,
                detail: None,
                warnings: sync_warnings,
                error: None,
            }
        }
        SyncDirection::Pull => {
            if !remote.exists || (local.exists && merged == local_favs) {
                if !dry_run
                    && local.hash == remote.hash
                    && let Some(ref lh) = local.hash
                    && last_synced_hash.as_deref() != Some(lh.as_str())
                {
                    let _ = record_sidecar_async(&state_dir, &doc, machine, lh).await;
                }
                return DocSyncOutcome {
                    status: SyncStatus::Same,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: None,
                    warnings: Vec::new(),
                    error: None,
                };
            }
            if dry_run {
                return DocSyncOutcome {
                    status: SyncStatus::Pulled,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: Some("Would merge favorites.toml from remote (dry_run).".to_owned()),
                    warnings: Vec::new(),
                    error: None,
                };
            }
            let Some(remote_content) = remote.content else {
                return error_outcome(ErrorBody::new(
                    ErrorCode::Failed,
                    "Remote config.read reported exists=true without content.",
                ));
            };
            match apply_local_write(ctx, doc.clone(), remote_content, None, false, None).await {
                Ok(written) => {
                    if remote.hash.as_deref() == Some(written.hash_after.as_str()) {
                        let _ =
                            record_sidecar_async(&state_dir, &doc, machine, &written.hash_after)
                                .await;
                    }
                    DocSyncOutcome {
                        status: SyncStatus::Pulled,
                        local_hash: Some(written.hash_after.clone()),
                        remote_hash: remote.hash,
                        last_synced_hash: Some(written.hash_after),
                        backup: written.backup,
                        detail: None,
                        warnings: written.warnings,
                        error: None,
                    }
                }
                Err(error) => DocSyncOutcome {
                    status: SyncStatus::Error,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: None,
                    warnings: Vec::new(),
                    error: Some(error),
                },
            }
        }
        SyncDirection::Status => unreachable!("handled above"),
    }
}

async fn sync_devices_document(
    fleet: &Fleet,
    ctx: &Ctx,
    machine: &str,
    direction: SyncDirection,
    dry_run: bool,
    device_registry_push: Option<&DeviceRegistryPushAudit>,
) -> DocSyncOutcome {
    if direction != SyncDirection::Status && ctx.grant().role() != OWNER {
        return skipped_devices_outcome();
    }

    let doc = SharedDocument::Devices;
    let state_dir = ctx.paths().state_dir().to_path_buf();
    let local_file_exists = ctx.paths().config_file("devices.toml").is_file();

    let local = match read_local_document_for_ctx(ctx, &doc).await {
        Ok(read) => read,
        Err(error) => return error_outcome(error),
    };
    let sidecar_state = state_dir.clone();
    let sidecar = match tokio::task::spawn_blocking(move || {
        read_sidecar(&sidecar_state, &SharedDocument::Devices)
    })
    .await
    {
        Ok(Ok(sidecar)) => sidecar,
        Ok(Err(error)) => return error_outcome(error),
        Err(error) => {
            return error_outcome(ErrorBody::new(
                ErrorCode::Internal,
                format!("Reading sync sidecar stopped unexpectedly: {error}."),
            ));
        }
    };
    let last_synced_hash = sidecar.peers.get(machine).map(|rec| rec.hash.clone());

    let remote_val = match fleet
        .call_remote(
            ctx,
            machine,
            "config.read",
            json!({"document": "devices.toml"}),
            EventSink::discard(),
        )
        .await
    {
        Ok(val) => val,
        Err(error) => return error_outcome(error),
    };
    let remote: ConfigReadResult = match serde_json::from_value(remote_val) {
        Ok(parsed) => parsed,
        Err(error) => {
            return error_outcome(ErrorBody::new(
                ErrorCode::Failed,
                format!("Remote config.read returned an unexpected shape: {error}."),
            ));
        }
    };

    let local_path = doc.config_path(ctx.paths().config_dir());
    let local_devices = match local.content.as_deref() {
        Some(text) => match parse::<DevicesFile>(&local_path, text.as_bytes()) {
            Ok(parsed) => parsed,
            Err(error) => return error_outcome(error),
        },
        None => DevicesFile::default(),
    };
    let remote_devices = match remote.content.as_deref() {
        Some(text) => match parse::<DevicesFile>(Path::new("devices.toml"), text.as_bytes()) {
            Ok(parsed) => parsed,
            Err(error) => return error_outcome(error),
        },
        None => DevicesFile::default(),
    };

    let mut remote_for_status = remote_devices.clone();
    rewrite_tombstones_from_local(&local_devices, &mut remote_for_status);
    let merged = merge_devices(&local_devices, &remote_for_status);

    if direction == SyncDirection::Status {
        let (status, detail) = classify_devices_status(
            &local_devices,
            &remote_devices,
            &merged,
            local.exists,
            remote.exists,
            machine,
        );
        return DocSyncOutcome {
            status,
            local_hash: local.hash,
            remote_hash: remote.hash,
            last_synced_hash,
            backup: None,
            detail,
            warnings: Vec::new(),
            error: None,
        };
    }

    match direction {
        SyncDirection::Push => {
            // Trust rule: push sends local entries to the peer and imports ONLY tombstones back —
            // never live device entries from the peer.
            //
            // Confirmations (`confirmed_by`/`confirmed_at`) are node-local and only accepted via
            // `device.set confirm=true`, so strip them before sending; the receiving node
            // preserves its own local confirmation when identity and pairing provenance match
            // (and clears it with a warning otherwise).
            let mut outgoing = local_devices.clone();
            for entry in outgoing.devices.values_mut() {
                entry.confirmed_by = None;
                entry.confirmed_at = None;
            }

            // An expiring credential may push ONLY tombstones to peers (never live device
            // entries), so revocations made with an expiring credential still reach the fleet.
            let mut skipped_live_due_to_expiry = false;
            if ctx.credential_expires().is_some() && !outgoing.devices.is_empty() {
                let mut full_preview = outgoing.clone();
                rewrite_tombstones_from_local(&remote_devices, &mut full_preview);
                let mut full_after = merge_devices(&remote_devices, &full_preview);
                let _ = preserve_local_confirmations(&remote_devices, &mut full_after);
                let mut tombs_only = outgoing.clone();
                tombs_only.devices.clear();
                let mut tombs_preview = tombs_only.clone();
                rewrite_tombstones_from_local(&remote_devices, &mut tombs_preview);
                let mut tombs_after = merge_devices(&remote_devices, &tombs_preview);
                let _ = preserve_local_confirmations(&remote_devices, &mut tombs_after);
                skipped_live_due_to_expiry = full_after != tombs_after;
                outgoing = tombs_only;
            }

            let mut remote_tombstones_only = DevicesFile {
                version: DEVICES_VERSION,
                devices: BTreeMap::new(),
                removed: remote_devices.removed.clone(),
            };
            rewrite_tombstones_from_local(&local_devices, &mut remote_tombstones_only);
            let local_after_tombstones = merge_devices(&local_devices, &remote_tombstones_only);
            let local_needs_tombstones = local_after_tombstones != local_devices;

            let mut outgoing_preview = outgoing.clone();
            rewrite_tombstones_from_local(&remote_devices, &mut outgoing_preview);
            let mut remote_after_push = merge_devices(&remote_devices, &outgoing_preview);
            let _ = preserve_local_confirmations(&remote_devices, &mut remote_after_push);
            let outgoing_is_empty = outgoing.devices.is_empty() && outgoing.removed.is_empty();
            let remote_needs_push =
                remote_after_push != remote_devices || (!remote.exists && !outgoing_is_empty);

            if !local_needs_tombstones && !remote_needs_push {
                if skipped_live_due_to_expiry && let Some(limit) = ctx.credential_expires() {
                    let expiry_err = ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "The credential this call came with expires at {}, so it cannot push live paired devices to {machine}; only tombstones are allowed.",
                            limit.strftime("%Y-%m-%dT%H:%M:%SZ")
                        ),
                    )
                    .with_hint(
                        "Use a local shell or a non-expiring credential to push live paired devices.",
                    );
                    if !outgoing.removed.is_empty() {
                        return DocSyncOutcome {
                            status: SyncStatus::Partial,
                            local_hash: local.hash,
                            remote_hash: remote.hash,
                            last_synced_hash,
                            backup: None,
                            detail: Some(format!(
                                "Removals delivered to {machine}; live device changes were refused: {}",
                                expiry_err.message
                            )),
                            warnings: Vec::new(),
                            error: Some(expiry_err),
                        };
                    }
                    return error_outcome(expiry_err);
                }
                if !dry_run
                    && local.hash == remote.hash
                    && let Some(ref lh) = local.hash
                    && last_synced_hash.as_deref() != Some(lh.as_str())
                {
                    let _ = record_sidecar_async(&state_dir, &doc, machine, lh).await;
                }
                let extra_remote = remote_devices != local_after_tombstones;
                let detail = extra_remote.then(|| {
                    format!(
                        "{machine} has additional live device(s) not imported by push; run `legion fleet.sync direction=pull from={machine} documents='[\"devices.toml\"]'` to import them."
                    )
                });
                return DocSyncOutcome {
                    status: SyncStatus::Same,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail,
                    warnings: Vec::new(),
                    error: None,
                };
            }

            if dry_run {
                return DocSyncOutcome {
                    status: SyncStatus::Pushed,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: Some(
                        "Would push local devices.toml to remote and import only tombstones back (dry_run)."
                            .to_owned(),
                    ),
                    warnings: Vec::new(),
                    error: None,
                };
            }

            let current_local = local_devices.clone();
            let mut current_local_hash = local.hash.clone().unwrap_or_else(|| {
                hash_bytes(local_devices.to_toml_string().as_bytes()).to_string()
            });
            let mut local_backup = None;
            let mut warnings = Vec::new();
            let mut final_remote_hash = remote.hash.clone();
            let mut remote_has_extra_live = remote_after_push.devices.len()
                > current_local.devices.len()
                || remote_after_push
                    .devices
                    .iter()
                    .any(|(id, dev)| current_local.devices.get(id) != Some(dev));
            let mut tombstones_to_import = remote_tombstones_only;
            let mut partial_live_error: Option<ErrorBody> = None;

            // 1. Push our outgoing entries to the peer FIRST so revocation tombstones leave this
            //    node even if a local step or an unrelated entry fails.
            if remote_needs_push && !outgoing_is_empty {
                let outgoing_toml = outgoing.to_toml_string();
                let mut write_args = json!({
                    "document": "devices.toml",
                    "content": outgoing_toml,
                });
                if let Some(push_audit) = device_registry_push
                    && let Some(obj) = write_args.as_object_mut()
                {
                    obj.insert("device_registry_push".to_owned(), json!(push_audit));
                }
                let write_res = fleet
                    .call_remote(
                        ctx,
                        machine,
                        "config.write",
                        write_args,
                        EventSink::discard(),
                    )
                    .await;
                match write_res {
                    Ok(val) => {
                        let written: ConfigWriteResult = match serde_json::from_value(val) {
                            Ok(parsed) => parsed,
                            Err(error) => {
                                return error_outcome(ErrorBody::new(
                                    ErrorCode::Failed,
                                    format!(
                                        "Remote config.write returned an unexpected shape: {error}."
                                    ),
                                ));
                            }
                        };
                        final_remote_hash = Some(written.hash.clone());
                        warnings.extend(written.warnings);
                        // If the remote hash differs from ours, read back ONLY tombstones from
                        // the peer (never live device entries!).
                        if written.hash != current_local_hash
                            && let Ok(again_val) = fleet
                                .call_remote(
                                    ctx,
                                    machine,
                                    "config.read",
                                    json!({"document": "devices.toml"}),
                                    EventSink::discard(),
                                )
                                .await
                            && let Ok(again) = serde_json::from_value::<ConfigReadResult>(again_val)
                            && let Some(again_content) = again.content
                            && let Ok(again_devices) = parse::<DevicesFile>(
                                Path::new("devices.toml"),
                                again_content.as_bytes(),
                            )
                        {
                            let mut extra_tombs = DevicesFile {
                                version: DEVICES_VERSION,
                                devices: BTreeMap::new(),
                                removed: again_devices.removed,
                            };
                            rewrite_tombstones_from_local(&current_local, &mut extra_tombs);
                            tombstones_to_import =
                                merge_devices(&tombstones_to_import, &extra_tombs);
                            remote_has_extra_live = again_devices
                                .devices
                                .iter()
                                .any(|(id, dev)| current_local.devices.get(id) != Some(dev));
                        }
                    }
                    Err(error) => {
                        let receiver_delivered_tombstones = error
                            .details
                            .as_ref()
                            .and_then(|d| d.get("tombstones_delivered"))
                            .and_then(Value::as_bool)
                            == Some(true);
                        if receiver_delivered_tombstones {
                            if let Some(hash) = error
                                .details
                                .as_ref()
                                .and_then(|d| d.get("hash"))
                                .and_then(Value::as_str)
                            {
                                final_remote_hash = Some(hash.to_owned());
                            }
                            if let Some(arr) = error
                                .details
                                .as_ref()
                                .and_then(|d| d.get("warnings"))
                                .and_then(Value::as_array)
                            {
                                warnings.extend(
                                    arr.iter().filter_map(Value::as_str).map(str::to_owned),
                                );
                            }
                            partial_live_error = Some(error);
                        } else if !outgoing.removed.is_empty() && !outgoing.devices.is_empty() {
                            // Compatibility fallback for older peers that do not apply tombstones
                            // when refusing a live entry: send tombstones on their own so
                            // revocation still lands.
                            let tombs_only = DevicesFile {
                                version: DEVICES_VERSION,
                                devices: BTreeMap::new(),
                                removed: outgoing.removed.clone(),
                            };
                            let mut retry_args = json!({
                                "document": "devices.toml",
                                "content": tombs_only.to_toml_string(),
                            });
                            if let Some(push_audit) = device_registry_push
                                && let Some(obj) = retry_args.as_object_mut()
                            {
                                obj.insert("device_registry_push".to_owned(), json!(push_audit));
                            }
                            if let Ok(val) = fleet
                                .call_remote(
                                    ctx,
                                    machine,
                                    "config.write",
                                    retry_args,
                                    EventSink::discard(),
                                )
                                .await
                                && let Ok(written) =
                                    serde_json::from_value::<ConfigWriteResult>(val)
                            {
                                warnings.extend(written.warnings);
                                final_remote_hash = Some(written.hash);
                                partial_live_error = Some(error);
                            } else {
                                return DocSyncOutcome {
                                    status: SyncStatus::Error,
                                    local_hash: Some(current_local_hash),
                                    remote_hash: final_remote_hash,
                                    last_synced_hash,
                                    backup: local_backup,
                                    detail: None,
                                    warnings,
                                    error: Some(error),
                                };
                            }
                        } else {
                            return DocSyncOutcome {
                                status: SyncStatus::Error,
                                local_hash: Some(current_local_hash),
                                remote_hash: final_remote_hash,
                                last_synced_hash,
                                backup: local_backup,
                                detail: None,
                                warnings,
                                error: Some(error),
                            };
                        }
                    }
                }
            }

            // 2. Apply ONLY remote tombstones locally (never remote live entries).
            if merge_devices(&current_local, &tombstones_to_import) != current_local {
                match apply_local_write(
                    ctx,
                    SharedDocument::Devices,
                    tombstones_to_import.to_toml_string(),
                    None,
                    false,
                    device_registry_push.cloned(),
                )
                .await
                {
                    Ok(written) => {
                        local_backup = written.backup;
                        current_local_hash = written.hash_after;
                        warnings.extend(written.warnings);
                    }
                    Err(error) => {
                        return DocSyncOutcome {
                            status: SyncStatus::Error,
                            local_hash: Some(current_local_hash),
                            remote_hash: final_remote_hash,
                            last_synced_hash,
                            backup: None,
                            detail: None,
                            warnings,
                            error: Some(error),
                        };
                    }
                }
            }

            if let Some(live_err) = partial_live_error {
                let detail = format!(
                    "Removals delivered to {machine}; live device changes were refused: {}",
                    live_err.message
                );
                return DocSyncOutcome {
                    status: SyncStatus::Partial,
                    local_hash: Some(current_local_hash),
                    remote_hash: final_remote_hash,
                    last_synced_hash,
                    backup: local_backup,
                    detail: Some(detail),
                    warnings,
                    error: Some(live_err),
                };
            }

            if skipped_live_due_to_expiry && let Some(limit) = ctx.credential_expires() {
                let expiry_err = ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "The credential this call came with expires at {}, so it cannot push live paired devices to {machine}; only tombstones are allowed.",
                        limit.strftime("%Y-%m-%dT%H:%M:%SZ")
                    ),
                )
                .with_hint(
                    "Use a local shell or a non-expiring credential to push live paired devices.",
                );
                return DocSyncOutcome {
                    status: SyncStatus::Partial,
                    local_hash: Some(current_local_hash),
                    remote_hash: final_remote_hash,
                    last_synced_hash,
                    backup: local_backup,
                    detail: Some(format!(
                        "Removals delivered to {machine}; live device changes were refused: {}",
                        expiry_err.message
                    )),
                    warnings,
                    error: Some(expiry_err),
                };
            }

            let converged = final_remote_hash.as_deref() == Some(current_local_hash.as_str());
            if converged
                && let Err(error) =
                    record_sidecar_async(&state_dir, &doc, machine, &current_local_hash).await
            {
                return error_outcome(error);
            }

            let detail = remote_has_extra_live.then(|| {
                format!(
                    "{machine} has additional live device(s) not imported by push; run `legion fleet.sync direction=pull from={machine} documents='[\"devices.toml\"]'` to import them."
                )
            });

            DocSyncOutcome {
                status: SyncStatus::Pushed,
                local_hash: Some(current_local_hash.clone()),
                remote_hash: final_remote_hash,
                last_synced_hash: converged.then_some(current_local_hash).or(last_synced_hash),
                backup: local_backup,
                detail,
                warnings,
                error: None,
            }
        }
        SyncDirection::Pull => {
            let remote_legacy_ids = remote
                .content
                .as_deref()
                .map(legion_tools::device::registry::legacy_single_stamp_device_ids)
                .unwrap_or_default();
            if !remote_legacy_ids.is_empty() {
                let legacy_err = legion_tools::device::registry::legacy_single_stamp_incoming_error(
                    &remote_legacy_ids,
                );
                if !dry_run && !remote_devices.removed.is_empty() {
                    let tombs_only = DevicesFile {
                        version: DEVICES_VERSION,
                        devices: BTreeMap::new(),
                        removed: remote_devices.removed.clone(),
                    };
                    if let Ok(written) = apply_local_write(
                        ctx,
                        SharedDocument::Devices,
                        tombs_only.to_toml_string(),
                        None,
                        false,
                        None,
                    )
                    .await
                    {
                        return DocSyncOutcome {
                            status: SyncStatus::Partial,
                            local_hash: Some(written.hash_after),
                            remote_hash: remote.hash,
                            last_synced_hash,
                            backup: written.backup,
                            detail: Some(format!(
                                "Removals imported from {machine}; live device changes were refused: {}",
                                legacy_err.message
                            )),
                            warnings: written.warnings,
                            error: Some(legacy_err),
                        };
                    }
                }
                return DocSyncOutcome {
                    status: SyncStatus::Error,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: None,
                    warnings: Vec::new(),
                    error: Some(legacy_err),
                };
            }
            // Explicit pull: merges the peer's live devices and tombstones into local `devices.toml`
            // without writing back to the peer. Confirmations are node-local (`device.set`), so
            // strip incoming confirmations; `preserve_local_confirmations` keeps this node's own
            // confirmation when identity and pairing provenance match (and clears + warns otherwise).
            let mut sanitized_remote = remote_devices.clone();
            for entry in sanitized_remote.devices.values_mut() {
                entry.confirmed_by = None;
                entry.confirmed_at = None;
            }
            rewrite_tombstones_from_local(&local_devices, &mut sanitized_remote);
            let mut sanitized_merged = merge_devices(&local_devices, &sanitized_remote);
            let _ = preserve_local_confirmations(&local_devices, &mut sanitized_merged);
            let sanitized_empty =
                sanitized_merged.devices.is_empty() && sanitized_merged.removed.is_empty();
            let local_up_to_date =
                local_devices == sanitized_merged && (sanitized_empty || local_file_exists);
            if local_up_to_date {
                if !dry_run
                    && local.hash == remote.hash
                    && let Some(ref lh) = local.hash
                    && last_synced_hash.as_deref() != Some(lh.as_str())
                {
                    let _ = record_sidecar_async(&state_dir, &doc, machine, lh).await;
                }
                return DocSyncOutcome {
                    status: SyncStatus::Same,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: None,
                    warnings: Vec::new(),
                    error: None,
                };
            }

            if remote.content.is_none() {
                return DocSyncOutcome {
                    status: SyncStatus::OnlyHere,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: Some(format!(
                        "devices.toml does not exist on {machine}; run `legion fleet.sync direction=push machines='[\"{machine}\"]' documents='[\"devices.toml\"]'` to push local devices."
                    )),
                    warnings: Vec::new(),
                    error: None,
                };
            }

            if dry_run {
                return DocSyncOutcome {
                    status: SyncStatus::Pulled,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: Some(format!(
                        "Would merge devices.toml from {machine} into this node (dry_run)."
                    )),
                    warnings: Vec::new(),
                    error: None,
                };
            }

            match apply_local_write(
                ctx,
                SharedDocument::Devices,
                sanitized_remote.to_toml_string(),
                None,
                false,
                None,
            )
            .await
            {
                Ok(written) => {
                    let converged = remote.hash.as_deref() == Some(written.hash_after.as_str());
                    if converged
                        && let Err(error) =
                            record_sidecar_async(&state_dir, &doc, machine, &written.hash_after)
                                .await
                    {
                        return error_outcome(error);
                    }
                    DocSyncOutcome {
                        status: SyncStatus::Pulled,
                        local_hash: Some(written.hash_after.clone()),
                        remote_hash: remote.hash,
                        last_synced_hash: converged
                            .then_some(written.hash_after)
                            .or(last_synced_hash),
                        backup: written.backup,
                        detail: None,
                        warnings: written.warnings,
                        error: None,
                    }
                }
                Err(error)
                    if error
                        .details
                        .as_ref()
                        .and_then(|d| d.get("tombstones_delivered"))
                        .and_then(Value::as_bool)
                        == Some(true) =>
                {
                    let new_local_hash = error
                        .details
                        .as_ref()
                        .and_then(|d| d.get("hash"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or(local.hash);
                    let backup = error
                        .details
                        .as_ref()
                        .and_then(|d| d.get("backup"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let warnings = error
                        .details
                        .as_ref()
                        .and_then(|d| d.get("warnings"))
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let detail = format!(
                        "Removals imported from {machine}; live device changes were refused: {}",
                        error.message
                    );
                    DocSyncOutcome {
                        status: SyncStatus::Partial,
                        local_hash: new_local_hash,
                        remote_hash: remote.hash,
                        last_synced_hash,
                        backup,
                        detail: Some(detail),
                        warnings,
                        error: Some(error),
                    }
                }
                Err(error) => DocSyncOutcome {
                    status: SyncStatus::Error,
                    local_hash: local.hash,
                    remote_hash: remote.hash,
                    last_synced_hash,
                    backup: None,
                    detail: None,
                    warnings: Vec::new(),
                    error: Some(error),
                },
            }
        }
        SyncDirection::Status => unreachable!(),
    }
}

fn classify_devices_status(
    local: &DevicesFile,
    remote: &DevicesFile,
    merged: &DevicesFile,
    local_exists: bool,
    remote_exists: bool,
    machine: &str,
) -> (SyncStatus, Option<String>) {
    if local == remote {
        return (SyncStatus::Same, None);
    }
    if !local_exists && remote_exists {
        return (
            SyncStatus::OnlyThere,
            Some(format!(
                "Run `legion fleet.sync direction=pull from={machine} documents='[\"devices.toml\"]'` to import devices from {machine}."
            )),
        );
    }
    if local_exists && !remote_exists {
        return (
            SyncStatus::OnlyHere,
            Some(format!(
                "Run `legion fleet.sync direction=push machines='[\"{machine}\"]' documents='[\"devices.toml\"]'` to push local devices to {machine}."
            )),
        );
    }
    if merged == local && merged != remote {
        return (
            SyncStatus::ChangedHere,
            Some(format!(
                "Run `legion fleet.sync direction=push machines='[\"{machine}\"]' documents='[\"devices.toml\"]'` to bring {machine} up to date."
            )),
        );
    }
    if merged == remote && merged != local {
        return (
            SyncStatus::ChangedThere,
            Some(format!(
                "Run `legion fleet.sync direction=pull from={machine} documents='[\"devices.toml\"]'` to import devices from {machine} (push never imports a peer's live devices)."
            )),
        );
    }
    (
        SyncStatus::Both,
        Some(format!(
            "Both machines have device changes: push sends local devices to {machine} and imports only tombstones back; run `legion fleet.sync direction=pull from={machine} documents='[\"devices.toml\"]'` to import {machine}'s live devices here."
        )),
    )
}

async fn record_sidecar_async(
    state_dir: &Path,
    doc: &SharedDocument,
    machine: &str,
    hash: &str,
) -> Result<(), ErrorBody> {
    let state_dir = state_dir.to_path_buf();
    let doc = doc.clone();
    let machine = machine.to_owned();
    let hash = hash.to_owned();
    tokio::task::spawn_blocking(move || record_sidecar_sync(&state_dir, &doc, &machine, &hash))
        .await
        .map_err(|error| {
            ErrorBody::new(
                ErrorCode::Internal,
                format!("Updating sync sidecar stopped unexpectedly: {error}."),
            )
        })?
}

fn error_outcome(error: ErrorBody) -> DocSyncOutcome {
    DocSyncOutcome {
        status: SyncStatus::Error,
        local_hash: None,
        remote_hash: None,
        last_synced_hash: None,
        backup: None,
        detail: None,
        warnings: Vec::new(),
        error: Some(error),
    }
}

/// Pure sync decision for one document between local and remote hashes and the last synced hash.
#[derive(Debug, PartialEq, Eq)]
pub enum SyncDecision {
    /// Local and remote match (or both are absent).
    Same,
    /// Non-mutating report (`status` mode, or one-sided presence where push/pull does not delete).
    Report(SyncStatus, Option<String>),
    /// Destination diverged since last sync (or exists with no prior sync) and `force` is false.
    Conflict(String),
    /// Safe (or forced) to push local content to remote.
    Push,
    /// Safe (or forced) to pull remote content to local.
    Pull,
}

/// Decides what `fleet.sync` should do for one `(machine, document)` pair.
pub fn decide_sync(
    direction: SyncDirection,
    local_hash: Option<&str>,
    remote_hash: Option<&str>,
    last_synced_hash: Option<&str>,
    force: bool,
) -> SyncDecision {
    if local_hash == remote_hash {
        return SyncDecision::Same;
    }
    match direction {
        SyncDirection::Status => match (local_hash, remote_hash) {
            (Some(_), None) => SyncDecision::Report(SyncStatus::OnlyHere, None),
            (None, Some(_)) => SyncDecision::Report(SyncStatus::OnlyThere, None),
            (Some(local), Some(remote)) => match last_synced_hash {
                Some(synced) if synced == remote => {
                    SyncDecision::Report(SyncStatus::ChangedHere, None)
                }
                Some(synced) if synced == local => {
                    SyncDecision::Report(SyncStatus::ChangedThere, None)
                }
                Some(_) => SyncDecision::Report(
                    SyncStatus::Both,
                    Some("Both machines changed since the last sync.".to_owned()),
                ),
                None => SyncDecision::Report(
                    SyncStatus::Both,
                    Some(
                        "Both machines have different copies and no prior sync is recorded."
                            .to_owned(),
                    ),
                ),
            },
            (None, None) => SyncDecision::Same,
        },
        SyncDirection::Push => {
            if local_hash.is_none() {
                return SyncDecision::Report(
                    SyncStatus::OnlyThere,
                    Some(
                        "Document does not exist locally; push does not delete remote files."
                            .to_owned(),
                    ),
                );
            }
            if force || remote_hash.is_none() || remote_hash == last_synced_hash {
                SyncDecision::Push
            } else {
                let reason = match last_synced_hash {
                    Some(_) => "Remote document changed since the last sync with this machine; pull first or pass force=true to overwrite.".to_owned(),
                    None => "Remote already has a different copy and no prior sync is recorded; pull first or pass force=true to overwrite.".to_owned(),
                };
                SyncDecision::Conflict(reason)
            }
        }
        SyncDirection::Pull => {
            if remote_hash.is_none() {
                return SyncDecision::Report(
                    SyncStatus::OnlyHere,
                    Some(
                        "Document does not exist on the remote; pull does not delete local files."
                            .to_owned(),
                    ),
                );
            }
            if force || local_hash.is_none() || local_hash == last_synced_hash {
                SyncDecision::Pull
            } else {
                let reason = match last_synced_hash {
                    Some(_) => "Local document changed since the last sync with this machine; push first or pass force=true to overwrite.".to_owned(),
                    None => "Local already has a different copy and no prior sync is recorded; push first or pass force=true to overwrite.".to_owned(),
                };
                SyncDecision::Conflict(reason)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_document_whitelist_refuses_local_files_and_traversal() {
        assert_eq!(
            SharedDocument::parse("devices.toml").unwrap(),
            SharedDocument::Devices
        );
        assert_eq!(
            SharedDocument::parse("fleet.toml").unwrap(),
            SharedDocument::Fleet
        );
        assert_eq!(
            SharedDocument::parse("policy.toml").unwrap(),
            SharedDocument::Policy
        );
        assert_eq!(
            SharedDocument::parse("projects.toml").unwrap(),
            SharedDocument::Projects
        );
        assert_eq!(
            SharedDocument::parse("tools.d/deploy.toml").unwrap(),
            SharedDocument::ToolExt("deploy.toml".to_owned())
        );
        assert_eq!(
            SharedDocument::parse("tools.d/gpu.free.toml").unwrap(),
            SharedDocument::ToolExt("gpu.free.toml".to_owned())
        );
        assert_eq!(
            SharedDocument::parse("tools.d/a.b.c.toml").unwrap(),
            SharedDocument::ToolExt("a.b.c.toml".to_owned())
        );

        let too_long = format!("tools.d/{}.toml", "a".repeat(MAX_TOOLS_D_NAME));
        for rejected in [
            "node.toml",
            "tokens.toml",
            "other.toml",
            "../policy.toml",
            "tools.d/",
            "tools.d/.toml",
            "tools.d/.hidden.toml",
            "tools.d/sub/a.toml",
            "tools.d/sub/a.b.toml",
            "tools.d/a.json",
            "tools.d/a\\b.toml",
            "tools.d/..toml",
            "tools.d/a..toml",
            "tools.d/a..b.toml",
            too_long.as_str(),
        ] {
            let err = SharedDocument::parse(rejected).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgs, "{rejected}");
        }
    }

    #[test]
    fn decide_sync_enforces_sidecar_ancestry_and_force() {
        assert_eq!(
            decide_sync(SyncDirection::Status, Some("h1"), Some("h1"), None, false),
            SyncDecision::Same
        );
        assert_eq!(
            decide_sync(SyncDirection::Status, Some("h1"), None, None, false),
            SyncDecision::Report(SyncStatus::OnlyHere, None)
        );
        assert_eq!(
            decide_sync(SyncDirection::Status, None, Some("h1"), Some("h1"), false),
            SyncDecision::Report(SyncStatus::OnlyThere, None)
        );
        assert_eq!(
            decide_sync(
                SyncDirection::Status,
                Some("h2"),
                Some("h1"),
                Some("h1"),
                false
            ),
            SyncDecision::Report(SyncStatus::ChangedHere, None)
        );
        assert_eq!(
            decide_sync(
                SyncDirection::Status,
                Some("h1"),
                Some("h2"),
                Some("h1"),
                false
            ),
            SyncDecision::Report(SyncStatus::ChangedThere, None)
        );
        assert!(matches!(
            decide_sync(
                SyncDirection::Status,
                Some("h2"),
                Some("h3"),
                Some("h1"),
                false
            ),
            SyncDecision::Report(SyncStatus::Both, Some(_))
        ));
        assert!(matches!(
            decide_sync(SyncDirection::Status, Some("h1"), Some("h2"), None, false),
            SyncDecision::Report(SyncStatus::Both, Some(_))
        ));
        // Push to empty remote succeeds without prior sync.
        assert_eq!(
            decide_sync(SyncDirection::Push, Some("h1"), None, None, false),
            SyncDecision::Push
        );
        // Push when remote still matches last synced hash succeeds.
        assert_eq!(
            decide_sync(
                SyncDirection::Push,
                Some("h2"),
                Some("h1"),
                Some("h1"),
                false
            ),
            SyncDecision::Push
        );
        // Push when remote changed since last sync is a conflict unless forced.
        assert!(matches!(
            decide_sync(
                SyncDirection::Push,
                Some("h2"),
                Some("h3"),
                Some("h1"),
                false
            ),
            SyncDecision::Conflict(_)
        ));
        assert_eq!(
            decide_sync(
                SyncDirection::Push,
                Some("h2"),
                Some("h3"),
                Some("h1"),
                true
            ),
            SyncDecision::Push
        );
        // Pull mirrors push.
        assert_eq!(
            decide_sync(
                SyncDirection::Pull,
                Some("h1"),
                Some("h2"),
                Some("h1"),
                false
            ),
            SyncDecision::Pull
        );
        assert!(matches!(
            decide_sync(
                SyncDirection::Pull,
                Some("h3"),
                Some("h2"),
                Some("h1"),
                false
            ),
            SyncDecision::Conflict(_)
        ));
        assert_eq!(
            decide_sync(
                SyncDirection::Pull,
                Some("h3"),
                Some("h2"),
                Some("h1"),
                true
            ),
            SyncDecision::Pull
        );
    }

    #[test]
    fn local_write_validates_strictly_and_writes_single_backup() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        let state = dir.path().join("state");

        // Invalid policy is refused before creating anything.
        let no_builtins = |_: &str| false;
        let bad = write_local_document_blocking(
            &cfg,
            &state,
            &SharedDocument::Policy,
            "default = 123\n",
            WritePrecondition::Any,
            &no_builtins,
        );
        assert!(bad.is_err());
        assert!(!cfg.join("policy.toml").exists());

        // First valid write with Absent precondition creates the file with no backup.
        let v1 = "default = \"owner\"\n";
        let first = write_local_document_blocking(
            &cfg,
            &state,
            &SharedDocument::Policy,
            v1,
            WritePrecondition::Absent,
            &no_builtins,
        )
        .unwrap();
        assert!(first.backup.is_none());
        assert!(first.hash_before.is_none());

        // Second write with Absent precondition fails with Conflict and leaves v1 intact.
        let already_exists = write_local_document_blocking(
            &cfg,
            &state,
            &SharedDocument::Policy,
            "default = \"owner\"\n# racing\n",
            WritePrecondition::Absent,
            &no_builtins,
        );
        assert_eq!(
            already_exists.err().map(|e| e.code),
            Some(ErrorCode::Conflict)
        );
        assert_eq!(
            std::fs::read_to_string(cfg.join("policy.toml")).unwrap(),
            v1
        );

        // Second valid write with matching expect_hash backs up v1 and replaces atomically.
        let v2 = "default = \"owner\"\n\n[roles.viewer]\nallow = [\"effect:read\"]\n";
        let second = write_local_document_blocking(
            &cfg,
            &state,
            &SharedDocument::Policy,
            v2,
            WritePrecondition::Hash(&first.hash_after),
            &no_builtins,
        )
        .unwrap();
        let backup_path = second.backup.as_deref().unwrap();
        assert_eq!(std::fs::read_to_string(backup_path).unwrap(), v1);
        assert_eq!(
            std::fs::read_to_string(cfg.join("policy.toml")).unwrap(),
            v2
        );

        // Stale expect_hash is refused with Conflict and keeps v2 intact.
        let stale = write_local_document_blocking(
            &cfg,
            &state,
            &SharedDocument::Policy,
            v1,
            WritePrecondition::Hash(&first.hash_after),
            &no_builtins,
        );
        assert_eq!(stale.err().map(|e| e.code), Some(ErrorCode::Conflict));
        assert_eq!(
            std::fs::read_to_string(cfg.join("policy.toml")).unwrap(),
            v2
        );
    }

    #[test]
    fn tools_d_validation_enforces_ext_parser_stem_match_and_no_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        let state = dir.path().join("state");
        let is_builtin = |name: &str| matches!(name, "agent.list" | "config.read");

        let valid = "name = \"demo.hello\"\ndescription = \"Say hello.\"\neffect = \"read\"\ncmd = \"echo hi\"\n";

        // Unknown field is refused by ext.define's strict parser.
        let unknown = format!("{valid}bogus = 1\n");
        let doc = SharedDocument::parse("tools.d/demo.hello.toml").unwrap();
        assert!(
            write_local_document_blocking(
                &cfg,
                &state,
                &doc,
                &unknown,
                WritePrecondition::Any,
                &is_builtin,
            )
            .is_err()
        );

        // Reserved family is refused.
        let reserved_doc = SharedDocument::parse("tools.d/meta.evil.toml").unwrap();
        let reserved =
            "name = \"meta.evil\"\ndescription = \"Evil.\"\neffect = \"read\"\ncmd = \"echo x\"\n";
        let err = write_local_document_blocking(
            &cfg,
            &state,
            &reserved_doc,
            reserved,
            WritePrecondition::Any,
            &is_builtin,
        )
        .err()
        .unwrap();
        assert!(err.message.contains("reserved"), "{err:?}");

        // Built-in shadowing is refused.
        let shadow_doc = SharedDocument::parse("tools.d/agent.list.toml").unwrap();
        let shadow = "name = \"agent.list\"\ndescription = \"Shadow.\"\neffect = \"read\"\ncmd = \"echo x\"\n";
        let err = write_local_document_blocking(
            &cfg,
            &state,
            &shadow_doc,
            shadow,
            WritePrecondition::Any,
            &is_builtin,
        )
        .err()
        .unwrap();
        assert!(err.message.contains("built-in"), "{err:?}");

        // File stem mismatch is refused.
        let wrong_stem = SharedDocument::parse("tools.d/other.toml").unwrap();
        let err = write_local_document_blocking(
            &cfg,
            &state,
            &wrong_stem,
            valid,
            WritePrecondition::Any,
            &is_builtin,
        )
        .err()
        .unwrap();
        assert!(
            err.message.contains("does not match file name stem"),
            "{err:?}"
        );

        // Duplicate tool name already defined in another tools.d file is refused.
        std::fs::create_dir_all(cfg.join("tools.d")).unwrap();
        std::fs::write(cfg.join("tools.d").join("legacy.toml"), valid).unwrap();
        let err = write_local_document_blocking(
            &cfg,
            &state,
            &doc,
            valid,
            WritePrecondition::Any,
            &is_builtin,
        )
        .err()
        .unwrap();
        assert!(err.message.contains("already defined"), "{err:?}");

        // Removing the conflicting file allows writing and updating tools.d/demo.hello.toml.
        std::fs::remove_file(cfg.join("tools.d").join("legacy.toml")).unwrap();
        let first = write_local_document_blocking(
            &cfg,
            &state,
            &doc,
            valid,
            WritePrecondition::Absent,
            &is_builtin,
        )
        .unwrap();
        let updated = "name = \"demo.hello\"\ndescription = \"Say hi.\"\neffect = \"read\"\ncmd = \"echo hi2\"\n";
        write_local_document_blocking(
            &cfg,
            &state,
            &doc,
            updated,
            WritePrecondition::Hash(&first.hash_after),
            &is_builtin,
        )
        .unwrap();
    }

    #[test]
    fn classify_devices_status_distinguishes_all_merge_states() {
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::FleetDevice;

        let empty = DevicesFile::default();
        assert_eq!(
            classify_devices_status(&empty, &empty, &empty, false, false, "node-b").0,
            SyncStatus::Same
        );

        let id_a = "a1".repeat(16);
        let id_b = "b2".repeat(16);
        let dev_a = FleetDevice {
            name: "phone-a".to_owned(),
            public_key: ed25519_public_key_from_seed(&[1u8; 32]),
            principal: "device:phone-a".to_owned(),
            role: Some("observer".to_owned()),
            paired_at: "2026-11-24T10:00:00Z".to_owned(),
            paired_on: "node-a".to_owned(),
            paired_by: None,
            confirmed_by: None,
            confirmed_at: None,
            updated_at: "2026-11-24T10:00:00Z".to_owned(),
            updated_on: "node-a".to_owned(),
            name_updated_at: "2026-11-24T10:00:00Z".to_owned(),
            name_updated_on: "node-a".to_owned(),
            role_updated_at: "2026-11-24T10:00:00Z".to_owned(),
            role_updated_on: "node-a".to_owned(),
            conflict: false,
            role_conflict: false,
        };
        let dev_b = FleetDevice {
            name: "phone-b".to_owned(),
            public_key: ed25519_public_key_from_seed(&[2u8; 32]),
            principal: "device:phone-b".to_owned(),
            role: Some("observer".to_owned()),
            paired_at: "2026-11-24T10:01:00Z".to_owned(),
            paired_on: "node-b".to_owned(),
            paired_by: None,
            confirmed_by: None,
            confirmed_at: None,
            updated_at: "2026-11-24T10:01:00Z".to_owned(),
            updated_on: "node-b".to_owned(),
            name_updated_at: "2026-11-24T10:01:00Z".to_owned(),
            name_updated_on: "node-b".to_owned(),
            role_updated_at: "2026-11-24T10:01:00Z".to_owned(),
            role_updated_on: "node-b".to_owned(),
            conflict: false,
            role_conflict: false,
        };

        let mut only_a = DevicesFile::default();
        only_a.devices.insert(id_a.clone(), dev_a.clone());
        let mut only_b = DevicesFile::default();
        only_b.devices.insert(id_b.clone(), dev_b.clone());
        let both = merge_devices(&only_a, &only_b);

        assert_eq!(
            classify_devices_status(&only_a, &empty, &only_a, true, false, "node-b").0,
            SyncStatus::OnlyHere
        );
        assert_eq!(
            classify_devices_status(&empty, &only_b, &only_b, false, true, "node-b").0,
            SyncStatus::OnlyThere
        );
        assert_eq!(
            classify_devices_status(&both, &only_a, &both, true, true, "node-b").0,
            SyncStatus::ChangedHere
        );
        assert_eq!(
            classify_devices_status(&only_a, &both, &both, true, true, "node-b").0,
            SyncStatus::ChangedThere
        );
        let (st, detail) = classify_devices_status(&only_a, &only_b, &both, true, true, "node-b");
        assert_eq!(st, SyncStatus::Both);
        assert!(detail.is_some());
    }

    #[tokio::test]
    async fn config_write_devices_merges_keeps_tombstones_and_blocks_non_owner_escalation() {
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{DeviceTombstone, FleetDevice};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            "\
default = \"owner\"

[roles.observer]
allow = [\"effect:read\"]

[roles.phone_admin]
allow = [\"effect:read\", \"effect:admin\"]

[principals.tablet]
role = \"phone_admin\"
",
        )
        .unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        let id_live = "11".repeat(16);
        let id_tomb = "22".repeat(16);
        let id_incoming = "33".repeat(16);

        let mut local = DevicesFile::default();
        local.devices.insert(
            id_live.clone(),
            FleetDevice {
                name: "local-phone".to_owned(),
                public_key: ed25519_public_key_from_seed(&[11u8; 32]),
                principal: "device:local-phone".to_owned(),
                role: Some("observer".to_owned()),
                paired_at: "2026-11-24T10:00:00Z".to_owned(),
                paired_on: "box-a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:00:00Z".to_owned(),
                updated_on: "box-a".to_owned(),
                name_updated_at: "2026-11-24T10:00:00Z".to_owned(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: "2026-11-24T10:00:00Z".to_owned(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        local.removed.insert(
            id_tomb.clone(),
            DeviceTombstone {
                name: "revoked-phone".to_owned(),
                principal: "device:revoked-phone".to_owned(),
                fingerprint: None,
                paired_at: Some("2026-11-24T09:00:00Z".to_owned()),
                paired_on: Some("box-a".to_owned()),
                paired_by: None,
                removed_by: None,
                removed_at: "2026-11-24T10:05:00Z".to_owned(),
                removed_on: "box-a".to_owned(),
            },
        );
        std::fs::write(paths.config_file("devices.toml"), local.to_toml_string()).unwrap();

        // Owner writes an incoming file trying to resurrect id_tomb while adding id_incoming:
        // tombstone wins (never dropped), id_incoming is added, and local-phone stays intact.
        let mut incoming = DevicesFile::default();
        incoming.devices.insert(
            id_tomb.clone(),
            FleetDevice {
                name: "revoked-phone".to_owned(),
                public_key: ed25519_public_key_from_seed(&[22u8; 32]),
                principal: "device:revoked-phone".to_owned(),
                role: Some("observer".to_owned()),
                paired_at: "2026-11-24T09:00:00Z".to_owned(),
                paired_on: "box-a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T11:00:00Z".to_owned(),
                updated_on: "box-b".to_owned(),
                name_updated_at: "2026-11-24T11:00:00Z".to_owned(),
                name_updated_on: "box-b".to_owned(),
                role_updated_at: "2026-11-24T11:00:00Z".to_owned(),
                role_updated_on: "box-b".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        incoming.devices.insert(
            id_incoming.clone(),
            FleetDevice {
                name: "peer-phone".to_owned(),
                public_key: ed25519_public_key_from_seed(&[33u8; 32]),
                principal: "device:peer-phone".to_owned(),
                role: Some("observer".to_owned()),
                paired_at: "2026-11-24T10:10:00Z".to_owned(),
                paired_on: "box-b".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:10:00Z".to_owned(),
                updated_on: "box-b".to_owned(),
                name_updated_at: "2026-11-24T10:10:00Z".to_owned(),
                name_updated_on: "box-b".to_owned(),
                role_updated_at: "2026-11-24T10:10:00Z".to_owned(),
                role_updated_on: "box-b".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );

        let write_ok = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({
                    "document": "devices.toml",
                    "content": incoming.to_toml_string(),
                }),
            ))
            .await
            .unwrap();
        assert_eq!(write_ok["document"], json!("devices.toml"));

        let saved: DevicesFile = parse(
            &paths.config_file("devices.toml"),
            &std::fs::read(paths.config_file("devices.toml")).unwrap(),
        )
        .unwrap();
        assert!(saved.devices.contains_key(&id_live));
        assert!(saved.devices.contains_key(&id_incoming));
        assert!(!saved.devices.contains_key(&id_tomb));
        assert!(saved.removed.contains_key(&id_tomb));

        // policy.toml gained device:peer-phone as observer, and authorized_keys has both live keys.
        let pol: Policy = parse(
            &paths.config_file("policy.toml"),
            &std::fs::read(paths.config_file("policy.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(pol.role_of("device:peer-phone").0, "observer");
        let auth_text = std::fs::read_to_string(&auth_keys).unwrap();
        assert!(auth_text.contains("legion-device:local-phone"));
        assert!(auth_text.contains("legion-device:peer-phone"));
        assert!(!auth_text.contains("legion-device:revoked-phone"));

        // Non-owner admin (`tablet`) cannot inject an owner device or revoke another principal's device.
        let mut rogue = saved.clone();
        rogue.devices.insert(
            "44".repeat(16),
            FleetDevice {
                name: "rogue-owner".to_owned(),
                public_key: ed25519_public_key_from_seed(&[44u8; 32]),
                principal: "owner".to_owned(),
                role: Some("owner".to_owned()),
                paired_at: "2026-11-24T10:20:00Z".to_owned(),
                paired_on: "box-b".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:20:00Z".to_owned(),
                updated_on: "box-b".to_owned(),
                name_updated_at: "2026-11-24T10:20:00Z".to_owned(),
                name_updated_on: "box-b".to_owned(),
                role_updated_at: "2026-11-24T10:20:00Z".to_owned(),
                role_updated_on: "box-b".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let mut rogue_call = Call::new(
            Door::Cli,
            "config.write",
            json!({
                "document": "devices.toml",
                "content": rogue.to_toml_string(),
            }),
        );
        rogue_call.pinned = Some("tablet".to_owned());
        let err = node.call(rogue_call).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);

        let mut rogue_revoke = saved.clone();
        rogue_revoke.devices.remove(&id_incoming);
        rogue_revoke.removed.insert(
            id_incoming.clone(),
            DeviceTombstone {
                name: "peer-phone".to_owned(),
                principal: "device:peer-phone".to_owned(),
                fingerprint: None,
                paired_at: None,
                paired_on: None,
                paired_by: None,
                removed_by: None,
                removed_at: "2026-11-24T10:25:00Z".to_owned(),
                removed_on: "box-b".to_owned(),
            },
        );
        let mut revoke_call = Call::new(
            Door::Cli,
            "config.write",
            json!({
                "document": "devices.toml",
                "content": rogue_revoke.to_toml_string(),
            }),
        );
        revoke_call.pinned = Some("tablet".to_owned());
        let err2 = node.call(revoke_call).await.unwrap_err();
        assert_eq!(err2.code, ErrorCode::Denied);
    }

    #[tokio::test]
    async fn expiring_credential_cannot_add_or_change_live_devices_but_may_tombstone() {
        use jiff::SignedDuration;
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{DeviceTombstone, FleetDevice};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            "\
default = \"owner\"

[roles.observer]
allow = [\"effect:read\"]

[principals.\"device:handset\"]
role = \"observer\"
device = \"11111111111111111111111111111111\"
",
        )
        .unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        let id_existing = "11".repeat(16);
        let mut initial = DevicesFile::default();
        initial.devices.insert(
            id_existing.clone(),
            FleetDevice {
                name: "handset".to_owned(),
                public_key: ed25519_public_key_from_seed(&[11u8; 32]),
                principal: "device:handset".to_owned(),
                role: Some("observer".to_owned()),
                paired_at: "2026-11-24T10:00:00Z".to_owned(),
                paired_on: "box-a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:00:00Z".to_owned(),
                updated_on: "box-a".to_owned(),
                name_updated_at: "2026-11-24T10:00:00Z".to_owned(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: "2026-11-24T10:00:00Z".to_owned(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        std::fs::write(paths.config_file("devices.toml"), initial.to_toml_string()).unwrap();

        let expires = Some(Timestamp::now() + SignedDuration::from_hours(1));

        // 1. Adding a new live device through an expiring credential is refused.
        let mut add_live = initial.clone();
        add_live.devices.insert(
            "22".repeat(16),
            FleetDevice {
                name: "backdoor".to_owned(),
                public_key: ed25519_public_key_from_seed(&[22u8; 32]),
                principal: "owner".to_owned(),
                role: Some("owner".to_owned()),
                paired_at: "2026-11-24T10:05:00Z".to_owned(),
                paired_on: "box-a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:05:00Z".to_owned(),
                updated_on: "box-a".to_owned(),
                name_updated_at: "2026-11-24T10:05:00Z".to_owned(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: "2026-11-24T10:05:00Z".to_owned(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let mut add_call = Call::new(
            Door::Http,
            "config.write",
            json!({"document": "devices.toml", "content": add_live.to_toml_string()}),
        );
        add_call.credential_expires = expires;
        let err = node.call(add_call).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{err:?}");

        // 2. Changing an existing live device's role/name through an expiring credential is refused.
        let mut raise_role = initial.clone();
        let entry = raise_role.devices.get_mut(&id_existing).unwrap();
        entry.role = Some("owner".to_owned());
        entry.updated_at = "2026-11-24T10:06:00Z".to_owned();
        entry.role_updated_at = "2026-11-24T10:06:00Z".to_owned();
        let mut change_call = Call::new(
            Door::Http,
            "config.write",
            json!({"document": "devices.toml", "content": raise_role.to_toml_string()}),
        );
        change_call.credential_expires = expires;
        let err2 = node.call(change_call).await.unwrap_err();
        assert_eq!(err2.code, ErrorCode::Denied, "{err2:?}");

        // 3. Tombstoning an existing device through an expiring credential is allowed.
        let mut revoke = DevicesFile::default();
        revoke.removed.insert(
            id_existing.clone(),
            DeviceTombstone {
                name: "handset".to_owned(),
                principal: "device:handset".to_owned(),
                fingerprint: None,
                paired_at: Some("2026-11-24T10:00:00Z".to_owned()),
                paired_on: Some("box-a".to_owned()),
                paired_by: None,
                removed_by: None,
                removed_at: "2026-11-24T10:07:00Z".to_owned(),
                removed_on: "box-a".to_owned(),
            },
        );
        let mut tomb_call = Call::new(
            Door::Http,
            "config.write",
            json!({"document": "devices.toml", "content": revoke.to_toml_string()}),
        );
        tomb_call.credential_expires = expires;
        node.call(tomb_call)
            .await
            .expect("tombstone should be allowed with expiring credential");

        let saved: DevicesFile = parse(
            &paths.config_file("devices.toml"),
            &std::fs::read(paths.config_file("devices.toml")).unwrap(),
        )
        .unwrap();
        assert!(saved.devices.is_empty());
        assert!(saved.removed.contains_key(&id_existing));
    }

    #[tokio::test]
    async fn non_owner_merge_cannot_steal_owner_id_tombstone_absent_id_or_collide_keys() {
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{DeviceTombstone, FleetDevice};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            "\
default = \"owner\"

[roles.phone_admin]
allow = [\"effect:read\", \"effect:admin\"]

[principals.tablet]
role = \"phone_admin\"
",
        )
        .unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        let id_owner = "aa".repeat(16);
        let owner_key = ed25519_public_key_from_seed(&[51u8; 32]);
        let mut local = DevicesFile::default();
        local.devices.insert(
            id_owner.clone(),
            FleetDevice {
                name: "owners-laptop".to_owned(),
                public_key: owner_key.clone(),
                principal: "owner".to_owned(),
                role: Some("owner".to_owned()),
                paired_at: "2026-11-24T10:00:00Z".to_owned(),
                paired_on: "box-a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:00:00Z".to_owned(),
                updated_on: "box-a".to_owned(),
                name_updated_at: "2026-11-24T10:00:00Z".to_owned(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: "2026-11-24T10:00:00Z".to_owned(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        std::fs::write(paths.config_file("devices.toml"), local.to_toml_string()).unwrap();

        // 1. Non-owner admin (`tablet`) cannot overwrite an `owner` pairing id by changing its
        //    principal to `tablet` with a newer timestamp.
        let mut hijack = DevicesFile::default();
        hijack.devices.insert(
            id_owner.clone(),
            FleetDevice {
                name: "hijacked".to_owned(),
                public_key: ed25519_public_key_from_seed(&[52u8; 32]),
                principal: "tablet".to_owned(),
                role: None,
                paired_at: "2026-11-24T10:00:00Z".to_owned(),
                paired_on: "box-a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:05:00Z".to_owned(),
                updated_on: "box-b".to_owned(),
                name_updated_at: "2026-11-24T10:05:00Z".to_owned(),
                name_updated_on: "box-b".to_owned(),
                role_updated_at: "2026-11-24T10:05:00Z".to_owned(),
                role_updated_on: "box-b".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let mut hijack_call = Call::new(
            Door::Cli,
            "config.write",
            json!({"document": "devices.toml", "content": hijack.to_toml_string()}),
        );
        hijack_call.pinned = Some("tablet".to_owned());
        let err = node.call(hijack_call).await.unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::Denied,
            "hijack must be denied: {err:?}"
        );

        // 2. Non-owner admin (`tablet`) cannot plant a tombstone for an id that is not live locally.
        let mut phantom_tomb = DevicesFile::default();
        phantom_tomb.removed.insert(
            "bb".repeat(16),
            DeviceTombstone {
                name: "phantom".to_owned(),
                principal: "tablet".to_owned(),
                fingerprint: None,
                paired_at: None,
                paired_on: None,
                paired_by: None,
                removed_by: None,
                removed_at: "2026-11-24T10:06:00Z".to_owned(),
                removed_on: "box-b".to_owned(),
            },
        );
        let mut tomb_call = Call::new(
            Door::Cli,
            "config.write",
            json!({"document": "devices.toml", "content": phantom_tomb.to_toml_string()}),
        );
        tomb_call.pinned = Some("tablet".to_owned());
        let err2 = node.call(tomb_call).await.unwrap_err();
        assert_eq!(
            err2.code,
            ErrorCode::Denied,
            "tombstone for absent id must be denied for non-owner: {err2:?}"
        );

        // 3. Merging a live entry whose public key is already used by another live entry is refused
        //    with Conflict (even by owner).
        let mut dup_key = DevicesFile::default();
        dup_key.devices.insert(
            "cc".repeat(16),
            FleetDevice {
                name: "duplicate-key-device".to_owned(),
                public_key: owner_key,
                principal: "tablet".to_owned(),
                role: None,
                paired_at: "2026-11-24T10:07:00Z".to_owned(),
                paired_on: "box-b".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:07:00Z".to_owned(),
                updated_on: "box-b".to_owned(),
                name_updated_at: "2026-11-24T10:07:00Z".to_owned(),
                name_updated_on: "box-b".to_owned(),
                role_updated_at: "2026-11-24T10:07:00Z".to_owned(),
                role_updated_on: "box-b".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let err3 = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": dup_key.to_toml_string()}),
            ))
            .await
            .unwrap_err();
        assert_eq!(
            err3.code,
            ErrorCode::Conflict,
            "duplicate live public key in merge must fail with Conflict: {err3:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn devices_merge_writes_tombstone_first_and_ends_sessions_on_failure_after_save() {
        use std::os::unix::fs::PermissionsExt;

        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{DeviceTombstone, FleetDevice};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        let id = "55".repeat(16);
        std::fs::write(
            paths.config_file("policy.toml"),
            format!(
                "default = \"owner\"\n\n[roles.observer]\nallow = [\"effect:read\"]\n\n[principals.\"device:handset\"]\nrole = \"observer\"\ndevice = \"{id}\"\n"
            ),
        )
        .unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        let mut initial = DevicesFile::default();
        initial.devices.insert(
            id.clone(),
            FleetDevice {
                name: "handset".to_owned(),
                public_key: ed25519_public_key_from_seed(&[55u8; 32]),
                principal: "device:handset".to_owned(),
                role: Some("observer".to_owned()),
                paired_at: "2026-11-24T10:00:00Z".to_owned(),
                paired_on: "box-a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: "2026-11-24T10:00:00Z".to_owned(),
                updated_on: "box-a".to_owned(),
                name_updated_at: "2026-11-24T10:00:00Z".to_owned(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: "2026-11-24T10:00:00Z".to_owned(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        std::fs::write(paths.config_file("devices.toml"), initial.to_toml_string()).unwrap();

        let mut revoke = DevicesFile::default();
        revoke.removed.insert(
            id.clone(),
            DeviceTombstone {
                name: "handset".to_owned(),
                principal: "device:handset".to_owned(),
                fingerprint: None,
                paired_at: Some("2026-11-24T10:00:00Z".to_owned()),
                paired_on: Some("box-a".to_owned()),
                paired_by: None,
                removed_by: None,
                removed_at: "2026-11-24T10:05:00Z".to_owned(),
                removed_on: "box-b".to_owned(),
            },
        );

        // 1. Unwritable config/ dir fails BEFORE touching policy.toml or authorized_keys.
        let cfg_dir = paths.config_dir().to_path_buf();
        let policy_before = std::fs::read_to_string(paths.config_file("policy.toml")).unwrap();
        std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let err_unwritable = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": revoke.to_toml_string()}),
            ))
            .await;
        std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(err_unwritable.is_err());
        assert_eq!(
            std::fs::read_to_string(paths.config_file("policy.toml")).unwrap(),
            policy_before
        );

        // 2. Failure AFTER saving devices.toml (authorized_keys is a directory):
        //    devices.toml has the tombstone AND session termination/sweep STILL runs.
        let sess_dir = paths.state_dir().join("device-sessions");
        std::fs::create_dir_all(&sess_dir).unwrap();
        let marker_session = sess_dir.join("handset-999999-1.json");
        std::fs::write(&marker_session, b"{\"stale\":true}\n").unwrap();
        std::fs::create_dir(&auth_keys).unwrap();

        let err_after = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": revoke.to_toml_string()}),
            ))
            .await;
        let _ = std::fs::remove_dir(&auth_keys);
        assert!(err_after.is_err());
        let saved: DevicesFile = parse(
            &paths.config_file("devices.toml"),
            &std::fs::read(paths.config_file("devices.toml")).unwrap(),
        )
        .unwrap();
        assert!(saved.devices.is_empty());
        assert!(saved.removed.contains_key(&id));
        assert!(
            !marker_session.exists(),
            "session termination/sweep must run after devices.toml save even when authorized_keys fails"
        );
    }

    #[tokio::test]
    async fn config_read_devices_does_not_expose_unsaved_adopted_list_and_size_limit_has_way_out() {
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::authkeys::{ForcedCommandShell, PinnedHome, format_device_line};
        use legion_tools::device::keys::{
            ed25519_public_key_from_seed, validate_ed25519_public_key,
        };
        use legion_tools::device::store::{DeviceRecord, DevicesState, save_state};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();

        // Write a matching legacy line + state/devices.json WITHOUT creating devices.toml.
        let id = "ab".repeat(16);
        let key = ed25519_public_key_from_seed(&[81u8; 32]);
        let fp = validate_ed25519_public_key(&key).unwrap().fingerprint;
        let line = format_device_line(
            &legion_core::current_exe().unwrap(),
            "owner",
            &key,
            "legacy-box",
            &id,
            &PinnedHome::from_paths(&paths),
            None,
            ForcedCommandShell::host().unwrap(),
        )
        .unwrap();
        std::fs::write(&auth_keys, format!("{line}\n")).unwrap();
        let mut st = DevicesState::default();
        st.devices.insert(
            "legacy-box".to_owned(),
            DeviceRecord {
                name: "legacy-box".to_owned(),
                principal: "owner".to_owned(),
                added: "2026-11-24T10:00:00Z".to_owned(),
                fingerprint: fp,
                pairing_id: Some(id),
            },
        );
        save_state(&paths, &st).unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        // config.read devices.toml must NOT synthesize an unsaved adopted list.
        let read = node
            .call(Call::new(
                Door::Cli,
                "config.read",
                json!({"document": "devices.toml"}),
            ))
            .await
            .unwrap();
        assert_eq!(read["exists"], json!(false), "{read}");
        assert!(read["content"].is_null(), "{read}");

        // Exceeding MAX_DOCUMENT_BYTES on devices.toml gives a clear error explaining that
        // tombstones are permanent.
        let huge = "a".repeat(MAX_DOCUMENT_BYTES + 16);
        let err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": huge}),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgs);
        assert!(
            err.message.contains("configuration limit")
                && err.hint.as_deref().is_some_and(|h| h.contains("permanent")
                    && h.contains("device.remove")
                    && !h.to_ascii_lowercase().contains("prune")
                    && !h.to_ascii_lowercase().contains("tidy")),
            "expected clear permanent-tombstone size limit error: {err:?}"
        );
    }

    #[tokio::test]
    async fn m1_quarantine_and_removal_cannot_be_bypassed_via_config_write() {
        use jiff::SignedDuration;
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{
            DeviceTombstone, FleetDevice, PairedBy, lock_config, reconcile_device_principals_locked,
        };

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();

        let id_d = "d1".repeat(16);
        let id_e = "e1".repeat(16);
        let id_s = "a1".repeat(16);
        let id_child = "c1".repeat(16);
        std::fs::write(
            paths.config_file("policy.toml"),
            format!(
                "\
default = \"owner\"

[roles.ops]
allow = [\"effect:read\", \"effect:admin\"]

[principals.\"device:d\"]
role = \"ops\"
device = \"{id_d}\"

[principals.shared_ops]
role = \"ops\"
"
            ),
        )
        .unwrap();

        let now = Timestamp::now();
        let t0 = (now - SignedDuration::from_mins(30)).to_string();
        let t1 = (now - SignedDuration::from_mins(20)).to_string();
        let t2 = (now - SignedDuration::from_mins(10)).to_string();
        let t_older = (now - SignedDuration::from_mins(25)).to_string();
        let t_backdated = (now - SignedDuration::from_hours(2)).to_string();

        let mut initial = DevicesFile::default();
        initial.devices.insert(
            id_d.clone(),
            FleetDevice {
                name: "d".to_owned(),
                public_key: ed25519_public_key_from_seed(&[0xd1; 32]),
                principal: "device:d".to_owned(),
                role: Some("ops".to_owned()),
                paired_at: t0.clone(),
                paired_on: "box-a".to_owned(),
                paired_by: Some(PairedBy {
                    principal: "owner".to_owned(),
                    device: None,
                }),
                confirmed_by: None,
                confirmed_at: None,
                updated_at: t0.clone(),
                updated_on: "box-a".to_owned(),
                name_updated_at: t0.clone(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: t0.clone(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        initial.devices.insert(
            id_s.clone(),
            FleetDevice {
                name: "shared-parent".to_owned(),
                public_key: ed25519_public_key_from_seed(&[0xa1; 32]),
                principal: "shared_ops".to_owned(),
                role: None,
                paired_at: t0.clone(),
                paired_on: "box-a".to_owned(),
                paired_by: Some(PairedBy {
                    principal: "owner".to_owned(),
                    device: None,
                }),
                confirmed_by: None,
                confirmed_at: None,
                updated_at: t0.clone(),
                updated_on: "box-a".to_owned(),
                name_updated_at: t0.clone(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: t0.clone(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        std::fs::write(paths.config_file("devices.toml"), initial.to_toml_string()).unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        // 1. Reproduced attack: device `d` (admin-capable role `ops` on marked `device:d`) writes
        //    a new live entry `e` with another key, `principal = "device:d"`, `paired_by` omitted.
        //    Must be refused because `device:d` is marked for `id_d`!
        let mut hijack = DevicesFile::default();
        hijack.devices.insert(
            id_e.clone(),
            FleetDevice {
                name: "e".to_owned(),
                public_key: ed25519_public_key_from_seed(&[0xe1; 32]),
                principal: "device:d".to_owned(),
                role: Some("ops".to_owned()),
                paired_at: t1.clone(),
                paired_on: "box-a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: t1.clone(),
                updated_on: "box-a".to_owned(),
                name_updated_at: t1.clone(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: t1.clone(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let mut hijack_call = Call::new(
            Door::Ssh,
            "config.write",
            json!({"document": "devices.toml", "content": hijack.to_toml_string()}),
        );
        hijack_call.pinned = Some("device:d".to_owned());
        hijack_call.device = Some("d".to_owned());
        hijack_call.pairing_id = Some(id_d.clone());
        let err = node.call(hijack_call).await.unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::Denied,
            "hijack by d must fail: {err:?}"
        );

        // 1b. Even an owner caller cannot assign another pairing id to marked principal `device:d`.
        let owner_hijack_err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": hijack.to_toml_string()}),
            ))
            .await
            .unwrap_err();
        assert_eq!(
            owner_hijack_err.code,
            ErrorCode::Denied,
            "owner merge claiming marked device:d for id_e must fail: {owner_hijack_err:?}"
        );

        // 2. Non-owner paired devices cannot write `devices.toml` at all under the two-writers
        //    rule (only the node's own device tools or an owner-authorised write may write it).
        let make_child = |paired_by: Option<PairedBy>| {
            let mut f = DevicesFile::default();
            f.devices.insert(
                id_child.clone(),
                FleetDevice {
                    name: "child".to_owned(),
                    public_key: ed25519_public_key_from_seed(&[0xc1; 32]),
                    principal: "shared_ops".to_owned(),
                    role: None,
                    paired_at: t1.clone(),
                    paired_on: "box-a".to_owned(),
                    paired_by,
                    confirmed_by: None,
                    confirmed_at: None,
                    updated_at: t1.clone(),
                    updated_on: "box-a".to_owned(),
                    name_updated_at: t1.clone(),
                    name_updated_on: "box-a".to_owned(),
                    role_updated_at: t1.clone(),
                    role_updated_on: "box-a".to_owned(),
                    conflict: false,
                    role_conflict: false,
                },
            );
            f
        };
        let mut non_owner_add = Call::new(
            Door::Ssh,
            "config.write",
            json!({
                "document": "devices.toml",
                "content": make_child(Some(PairedBy {
                    principal: "shared_ops".to_owned(),
                    device: Some(id_s.clone()),
                })).to_toml_string()
            }),
        );
        non_owner_add.pinned = Some("shared_ops".to_owned());
        non_owner_add.device = Some("shared-parent".to_owned());
        non_owner_add.pairing_id = Some(id_s.clone());
        assert_eq!(
            node.call(non_owner_add).await.unwrap_err().code,
            ErrorCode::Denied
        );

        // Seed `id_child` through an owner write so we can verify owner-level invariants below.
        node.call(Call::new(
            Door::Cli,
            "config.write",
            json!({
                "document": "devices.toml",
                "content": make_child(Some(PairedBy {
                    principal: "shared_ops".to_owned(),
                    device: Some(id_s.clone()),
                })).to_toml_string()
            }),
        ))
        .await
        .unwrap();

        let saved: DevicesFile = parse(
            &paths.config_file("devices.toml"),
            &std::fs::read(paths.config_file("devices.toml")).unwrap(),
        )
        .unwrap();
        let base_child = saved.devices[&id_child].clone();

        // 3. Non-owner child cannot rewrite its own fields (even with older or newer updated_at).
        for (label, mutate) in [
            (
                "paired_at newer",
                Box::new(|d: &mut FleetDevice| {
                    d.paired_at = t_backdated.clone();
                    d.updated_at = t2.clone();
                }) as Box<dyn Fn(&mut FleetDevice)>,
            ),
            (
                "paired_at older",
                Box::new(|d: &mut FleetDevice| {
                    d.paired_at = t_backdated.clone();
                    d.updated_at = t_older.clone();
                }),
            ),
            (
                "paired_by",
                Box::new(|d: &mut FleetDevice| {
                    d.paired_by = None;
                    d.updated_at = t2.clone();
                }),
            ),
        ] {
            let mut attempt = DevicesFile::default();
            let mut mutated = base_child.clone();
            mutate(&mut mutated);
            attempt.devices.insert(id_child.clone(), mutated);
            let mut call = Call::new(
                Door::Ssh,
                "config.write",
                json!({"document": "devices.toml", "content": attempt.to_toml_string()}),
            );
            call.pinned = Some("shared_ops".to_owned());
            call.device = Some("child".to_owned());
            call.pairing_id = Some(id_child.clone());
            let err = node.call(call).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "{label}: {err:?}");
        }

        // 4. Owner `config.write` cannot drop `paired_by` or set `confirmed_by`/`confirmed_at`
        //    on an existing entry (confirmation only through `device.set`).
        let mut owner_drop_pb = DevicesFile::default();
        let mut dropped = base_child.clone();
        dropped.paired_by = None;
        dropped.updated_at = t2.clone();
        owner_drop_pb.devices.insert(id_child.clone(), dropped);
        let drop_err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": owner_drop_pb.to_toml_string()}),
            ))
            .await
            .unwrap_err();
        assert_eq!(
            drop_err.code,
            ErrorCode::Denied,
            "owner drop paired_by: {drop_err:?}"
        );

        let confirm_toml = format!(
            "\
version = 1

[devices.{id_child}]
name = \"child\"
public_key = \"{}\"
principal = \"shared_ops\"
paired_at = \"{t1}\"
paired_on = \"box-a\"
paired_by = {{ principal = \"shared_ops\", device = \"{id_s}\" }}
confirmed_by = \"owner\"
confirmed_at = \"{t2}\"
updated_at = \"{t2}\"
updated_on = \"box-a\"
name_updated_at = \"{t1}\"
name_updated_on = \"box-a\"
role_updated_at = \"{t1}\"
role_updated_on = \"box-a\"
",
            base_child.public_key
        );
        let confirm_err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": confirm_toml}),
            ))
            .await
            .unwrap_err();
        assert_eq!(
            confirm_err.code,
            ErrorCode::Denied,
            "owner config.write setting confirmed_by/confirmed_at must fail: {confirm_err:?}"
        );

        // 5. After `d` is tombstoned, reconcile removes `device:d` and NEVER re-creates `device:d`
        //    for a different pairing id `e` (nor does owner `config.write` allow adding `e` on `device:d`).
        let mut tomb_d = DevicesFile::default();
        tomb_d.removed.insert(
            id_d.clone(),
            DeviceTombstone {
                name: "d".to_owned(),
                principal: "device:d".to_owned(),
                fingerprint: None,
                paired_at: Some(t0.clone()),
                paired_on: Some("box-a".to_owned()),
                paired_by: None,
                removed_by: None,
                removed_at: t2.clone(),
                removed_on: "box-a".to_owned(),
            },
        );
        node.call(Call::new(
            Door::Cli,
            "config.write",
            json!({"document": "devices.toml", "content": tomb_d.to_toml_string()}),
        ))
        .await
        .unwrap();

        let reuse_err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": hijack.to_toml_string()}),
            ))
            .await
            .unwrap_err();
        assert_eq!(
            reuse_err.code,
            ErrorCode::Denied,
            "reusing tombstoned device:d for id_e must fail: {reuse_err:?}"
        );

        // Even if a pre-existing file had `e` claiming `device:d` alongside `removed.d`,
        // reconcile_device_principals_locked must never re-create `device:d` for `e`.
        let mut corrupted: DevicesFile = parse(
            &paths.config_file("devices.toml"),
            &std::fs::read(paths.config_file("devices.toml")).unwrap(),
        )
        .unwrap();
        corrupted
            .devices
            .insert(id_e.clone(), hijack.devices[&id_e].clone());
        {
            let _cfg = lock_config(&paths).unwrap();
            let warnings = reconcile_device_principals_locked(&paths, &corrupted).unwrap();
            assert!(
                warnings.iter().any(|w| w.contains("device:d")),
                "expected warning refusing to re-create device:d: {warnings:?}"
            );
        }
        let pol_after: Policy = parse(
            &paths.config_file("policy.toml"),
            &std::fs::read(paths.config_file("policy.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            pol_after.device_owner("device:d"),
            None,
            "reconcile must never re-create device:d for id_e"
        );
    }

    #[tokio::test]
    async fn two_writers_rule_refuses_non_owner_config_write_and_skips_devices_in_fleet_sync() {
        use jiff::SignedDuration;
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{DeviceTombstone, FleetDevice, PairedBy};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(
            paths.config_file("fleet.toml"),
            "[machines.box-b]\ncommand = [\"/nonexistent/legion-does-not-exist\"]\n",
        )
        .unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            "\
default = \"owner\"

[roles.ops]
allow = [\"effect:read\", \"effect:admin\"]

[principals.tablet]
role = \"ops\"
",
        )
        .unwrap();
        let id_x = "61".repeat(16);
        let now = Timestamp::now();
        let now_str = now.to_string();
        let backdated = (now - SignedDuration::from_hours(2)).to_string();

        let mut initial = DevicesFile::default();
        initial.devices.insert(
            id_x.clone(),
            FleetDevice {
                name: "x".to_owned(),
                public_key: ed25519_public_key_from_seed(&[0x61; 32]),
                principal: "tablet".to_owned(),
                role: None,
                paired_at: now_str.clone(),
                paired_on: "box-a".to_owned(),
                paired_by: Some(PairedBy {
                    principal: "owner".to_owned(),
                    device: None,
                }),
                confirmed_by: None,
                confirmed_at: None,
                updated_at: now_str.clone(),
                updated_on: "box-a".to_owned(),
                name_updated_at: now_str.clone(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: now_str.clone(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        std::fs::write(paths.config_file("devices.toml"), initial.to_toml_string()).unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        // 1. Non-owner with effect:admin cannot write its own live entry (or backdated entry) via config.write.
        let mut add_own = DevicesFile::default();
        add_own.devices.insert(
            "62".repeat(16),
            FleetDevice {
                name: "backdated-child".to_owned(),
                public_key: ed25519_public_key_from_seed(&[0x62; 32]),
                principal: "tablet".to_owned(),
                role: None,
                paired_at: backdated,
                paired_on: "box-a".to_owned(),
                paired_by: Some(PairedBy {
                    principal: "tablet".to_owned(),
                    device: Some(id_x.clone()),
                }),
                confirmed_by: None,
                confirmed_at: None,
                updated_at: now_str.clone(),
                updated_on: "box-a".to_owned(),
                name_updated_at: now_str.clone(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: now_str.clone(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let mut add_call = Call::new(
            Door::Ssh,
            "config.write",
            json!({"document": "devices.toml", "content": add_own.to_toml_string()}),
        );
        add_call.pinned = Some("tablet".to_owned());
        add_call.device = Some("x".to_owned());
        add_call.pairing_id = Some(id_x.clone());
        let add_err = node.call(add_call).await.unwrap_err();
        assert_eq!(
            add_err.code,
            ErrorCode::Denied,
            "non-owner config.write devices.toml must always be refused: {add_err:?}"
        );

        // 2. Non-owner cannot tombstone even its own live entry x (or name device:victim) via config.write.
        let mut tomb_x = DevicesFile::default();
        tomb_x.removed.insert(
            id_x.clone(),
            DeviceTombstone {
                name: "victim".to_owned(),
                principal: "device:victim".to_owned(),
                fingerprint: None,
                paired_at: None,
                paired_on: None,
                paired_by: None,
                removed_by: None,
                removed_at: now_str,
                removed_on: "box-a".to_owned(),
            },
        );
        let mut tomb_call = Call::new(
            Door::Ssh,
            "config.write",
            json!({"document": "devices.toml", "content": tomb_x.to_toml_string()}),
        );
        tomb_call.pinned = Some("tablet".to_owned());
        let tomb_err = node.call(tomb_call).await.unwrap_err();
        assert_eq!(
            tomb_err.code,
            ErrorCode::Denied,
            "non-owner tombstone config.write devices.toml must be refused: {tomb_err:?}"
        );

        // 3. Non-owner running fleet.sync (push or pull) reports devices.toml as skipped with reason.
        for (dir_name, args) in [
            (
                "push",
                json!({"direction": "push", "machines": ["box-b"], "documents": ["devices.toml"]}),
            ),
            (
                "pull",
                json!({"direction": "pull", "from": "box-b", "documents": ["devices.toml"]}),
            ),
        ] {
            let mut sync_call = Call::new(Door::Cli, "fleet.sync", args);
            sync_call.pinned = Some("tablet".to_owned());
            let res = node.call(sync_call).await.unwrap();
            let doc_res = &res["results"]["box-b"]["devices.toml"];
            assert_eq!(
                doc_res["status"],
                json!("skipped"),
                "{dir_name}: expected devices.toml to be skipped for non-owner: {res}"
            );
            assert!(
                doc_res["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("owner")),
                "{dir_name}: expected skip reason mentioning owner: {res}"
            );
        }
    }

    #[tokio::test]
    async fn nit2_pull_and_merge_preserve_local_confirmation_on_matching_provenance_else_clear_and_warn()
     {
        use jiff::SignedDuration;
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{DeviceTombstone, FleetDevice, PairedBy};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            "\
default = \"owner\"

[roles.ops]
allow = [\"effect:read\", \"effect:admin\"]

[principals.tablet]
role = \"ops\"
",
        )
        .unwrap();

        let id_parent = "aa".repeat(16);
        let id_child = "bb".repeat(16);
        let now = Timestamp::now();
        let t0 = (now - SignedDuration::from_mins(20)).to_string();
        let t1 = (now - SignedDuration::from_mins(10)).to_string();
        let t2 = (now - SignedDuration::from_mins(5)).to_string();
        let t3 = (now - SignedDuration::from_mins(1)).to_string();
        let child_key_1 = ed25519_public_key_from_seed(&[0xb1; 32]);
        let child_key_2 = ed25519_public_key_from_seed(&[0xb2; 32]);

        // Seed local node with a tombstoned parent and a locally confirmed child.
        let mut local = DevicesFile::default();
        local.removed.insert(
            id_parent.clone(),
            DeviceTombstone {
                name: "parent".to_owned(),
                principal: "tablet".to_owned(),
                fingerprint: None,
                paired_at: Some(t0.clone()),
                paired_on: Some("box-a".to_owned()),
                paired_by: None,
                removed_by: None,
                removed_at: t0.clone(),
                removed_on: "box-a".to_owned(),
            },
        );
        local.devices.insert(
            id_child.clone(),
            FleetDevice {
                name: "child-v1".to_owned(),
                public_key: child_key_1.clone(),
                principal: "tablet".to_owned(),
                role: None,
                paired_at: t0.clone(),
                paired_on: "box-a".to_owned(),
                paired_by: Some(PairedBy {
                    principal: "tablet".to_owned(),
                    device: Some(id_parent.clone()),
                }),
                confirmed_by: Some("owner".to_owned()),
                confirmed_at: Some(t1.clone()),
                updated_at: t1.clone(),
                updated_on: "box-a".to_owned(),
                name_updated_at: t1.clone(),
                name_updated_on: "box-a".to_owned(),
                role_updated_at: t1.clone(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        std::fs::write(paths.config_file("devices.toml"), local.to_toml_string()).unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        // 1. Newer edit arrives with `confirmed_by: None`, renaming `child-v1` -> `child-v2` with
        //    IDENTICAL identity and pairing provenance (`public_key`, `principal`, `paired_at`,
        //    `paired_on`, `paired_by`). Local confirmation MUST be preserved with no warnings.
        let mut rename_incoming = DevicesFile::default();
        rename_incoming.devices.insert(
            id_child.clone(),
            FleetDevice {
                name: "child-v2".to_owned(),
                public_key: child_key_1.clone(),
                principal: "tablet".to_owned(),
                role: None,
                paired_at: t0.clone(),
                paired_on: "box-a".to_owned(),
                paired_by: Some(PairedBy {
                    principal: "tablet".to_owned(),
                    device: Some(id_parent.clone()),
                }),
                confirmed_by: None,
                confirmed_at: None,
                updated_at: t2.clone(),
                updated_on: "box-b".to_owned(),
                name_updated_at: t2.clone(),
                name_updated_on: "box-b".to_owned(),
                role_updated_at: t0.clone(),
                role_updated_on: "box-a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let res1 = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": rename_incoming.to_toml_string()}),
            ))
            .await
            .unwrap();
        assert!(
            res1.get("warnings")
                .and_then(|v| v.as_array())
                .is_none_or(|w| w.is_empty()),
            "matching identity/provenance edit must not warn: {res1}"
        );
        let after1: DevicesFile = parse(
            &paths.config_file("devices.toml"),
            &std::fs::read(paths.config_file("devices.toml")).unwrap(),
        )
        .unwrap();
        let dev1 = &after1.devices[&id_child];
        assert_eq!(dev1.name, "child-v2");
        assert_eq!(
            dev1.confirmed_by.as_deref(),
            Some("owner"),
            "local confirmed_by must survive a newer edit with matching identity & provenance: {dev1:?}"
        );
        assert_eq!(dev1.confirmed_at.as_deref(), Some(t1.as_str()));

        // 2. Newer edit arrives changing `public_key` (identity mismatch): local confirmation MUST
        //    be cleared AND the result MUST warn loudly (and the device returns to quarantine!).
        let mut key_change_incoming = DevicesFile::default();
        key_change_incoming.devices.insert(
            id_child.clone(),
            FleetDevice {
                name: "child-v2".to_owned(),
                public_key: child_key_2,
                principal: "tablet".to_owned(),
                role: None,
                paired_at: t0,
                paired_on: "box-a".to_owned(),
                paired_by: Some(PairedBy {
                    principal: "tablet".to_owned(),
                    device: Some(id_parent),
                }),
                confirmed_by: None,
                confirmed_at: None,
                updated_at: t3.clone(),
                updated_on: "box-b".to_owned(),
                name_updated_at: t3.clone(),
                name_updated_on: "box-b".to_owned(),
                role_updated_at: t3,
                role_updated_on: "box-b".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let res2 = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": key_change_incoming.to_toml_string()}),
            ))
            .await
            .unwrap();
        let warnings2: Vec<&str> = res2["warnings"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert!(
            warnings2
                .iter()
                .any(|w| w.to_ascii_lowercase().contains("confirmation") && w.contains(&id_child)),
            "expected warning when local confirmation is cleared on identity change: {res2}"
        );
        let after2: DevicesFile = parse(
            &paths.config_file("devices.toml"),
            &std::fs::read(paths.config_file("devices.toml")).unwrap(),
        )
        .unwrap();
        let dev2 = &after2.devices[&id_child];
        assert!(
            dev2.conflict,
            "immutable public_key mismatch must mark conflict = true: {dev2:?}"
        );
        assert_eq!(
            dev2.confirmed_by, None,
            "local confirmation must be cleared when incoming entry changes public_key: {dev2:?}"
        );
        assert_eq!(dev2.confirmed_at, None);
    }

    #[tokio::test]
    async fn f2_tombstone_only_merge_into_near_full_peer_succeeds_and_live_addition_breaking_reserve_is_refused()
     {
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{DeviceTombstone, FleetDevice, PairedBy};

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(paths.config_file("policy.toml"), "default = \"owner\"\n").unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        let ts = "2026-11-24T10:00:00Z";
        let live_id = "aa".repeat(16);
        let unseen_id = "cc".repeat(16);
        let make_tomb = |idx: u32, pad_len: usize| DeviceTombstone {
            name: format!("d{idx:04}-{}", "p".repeat(pad_len)),
            principal: "owner".to_owned(),
            fingerprint: Some("SHA256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
            paired_at: Some(ts.to_owned()),
            paired_on: Some("box-a".to_owned()),
            paired_by: None,
            removed_by: None,
            removed_at: ts.to_owned(),
            removed_on: "box-a".to_owned(),
        };

        // 1. Seed peer right under 1 MiB with live device `x`.
        let per_tomb = {
            let mut one = DevicesFile::default();
            one.removed
                .insert(format!("f{:031x}", 0u32), make_tomb(0, 100));
            one.to_toml_string().len() - "version = 1\n".len()
        };
        let mut near_full = DevicesFile::default();
        near_full.devices.insert(
            live_id.clone(),
            FleetDevice {
                name: "x".to_owned(),
                public_key: ed25519_public_key_from_seed(&[0xaa; 32]),
                principal: "owner".to_owned(),
                role: None,
                paired_at: ts.to_owned(),
                paired_on: "a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: ts.to_owned(),
                updated_on: "a".to_owned(),
                name_updated_at: ts.to_owned(),
                name_updated_on: "a".to_owned(),
                role_updated_at: ts.to_owned(),
                role_updated_on: "a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let init_count = ((MAX_DOCUMENT_BYTES - 2500) / per_tomb) as u32;
        for i in 0..init_count {
            near_full
                .removed
                .insert(format!("f{i:031x}"), make_tomb(i, 100));
        }
        let mut idx = init_count;
        loop {
            let mut probe = near_full.clone();
            probe
                .removed
                .insert(format!("f{idx:031x}"), make_tomb(idx, 100));
            if probe.to_toml_string().len() > MAX_DOCUMENT_BYTES - 600 {
                break;
            }
            near_full = probe;
            idx += 1;
        }
        let make_bare_tomb = |i: u32, pad: usize| DeviceTombstone {
            name: format!("b{i:04}-{}", "p".repeat(pad)),
            principal: "owner".to_owned(),
            fingerprint: None,
            paired_at: None,
            paired_on: None,
            paired_by: None,
            removed_by: None,
            removed_at: ts.to_owned(),
            removed_on: "a".to_owned(),
        };
        let bare_len = {
            let mut probe = near_full.clone();
            probe
                .removed
                .insert(format!("f{idx:031x}"), make_bare_tomb(idx, 0));
            probe.to_toml_string().len() - near_full.to_toml_string().len()
        };
        while MAX_DOCUMENT_BYTES - near_full.to_toml_string().len() > bare_len + 115 {
            near_full
                .removed
                .insert(format!("f{idx:031x}"), make_bare_tomb(idx, 10));
            idx += 1;
        }
        let remaining = MAX_DOCUMENT_BYTES - near_full.to_toml_string().len();
        if remaining > bare_len + 10 {
            let pad = (remaining - bare_len - 10).min(115);
            near_full
                .removed
                .insert(format!("f{idx:031x}"), make_bare_tomb(idx, pad));
        }
        std::fs::write(
            paths.config_file("devices.toml"),
            near_full.to_toml_string(),
        )
        .unwrap();

        // Tombstone-only merge turning `x` into a larger tombstone AND adding an unseen tombstone
        // pushes merged bytes strictly > 1 MiB and MUST SUCCEED.
        let mut tomb_only = DevicesFile::default();
        tomb_only.removed.insert(
            live_id.clone(),
            DeviceTombstone {
                name: "x".to_owned(),
                principal: "owner".to_owned(),
                fingerprint: None,
                paired_at: None,
                paired_on: None,
                paired_by: None,
                removed_by: Some(PairedBy {
                    principal: format!("owner-{}", "o".repeat(120)),
                    device: Some("bb".repeat(16)),
                }),
                removed_at: "2026-11-24T10:05:00Z".to_owned(),
                removed_on: "n".repeat(63),
            },
        );
        tomb_only
            .removed
            .insert(unseen_id.clone(), make_tomb(9999, 80));

        node.call(Call::new(
            Door::Cli,
            "config.write",
            json!({
                "document": "devices.toml",
                "content": tomb_only.to_toml_string(),
            }),
        ))
        .await
        .expect("tombstone-only merge into near-full peer MUST never be refused for size");

        let after_bytes = std::fs::read(paths.config_file("devices.toml")).unwrap();
        assert!(
            after_bytes.len() > MAX_DOCUMENT_BYTES,
            "merged tombstone file should exceed 1 MiB (got {})",
            after_bytes.len()
        );
        let after: DevicesFile = parse(&paths.config_file("devices.toml"), &after_bytes).unwrap();
        assert!(after.devices.is_empty());
        assert!(after.removed.contains_key(&live_id));
        assert!(after.removed.contains_key(&unseen_id));

        // 2. Seed peer with ~700 bytes of raw headroom (< worst-case tombstone reserve, > actual
        //    live entry bytes): adding a live entry via config.write MUST be refused!
        let mut reserve_peer = DevicesFile::default();
        let reserve_init = ((MAX_DOCUMENT_BYTES - 2500) / per_tomb) as u32;
        for i in 0..reserve_init {
            reserve_peer
                .removed
                .insert(format!("e{i:031x}"), make_tomb(i, 100));
        }
        let mut r_idx = reserve_init;
        loop {
            let mut probe = reserve_peer.clone();
            probe
                .removed
                .insert(format!("e{r_idx:031x}"), make_tomb(r_idx, 100));
            if probe.to_toml_string().len() > MAX_DOCUMENT_BYTES - 650 {
                break;
            }
            reserve_peer = probe;
            r_idx += 1;
        }
        std::fs::write(
            paths.config_file("devices.toml"),
            reserve_peer.to_toml_string(),
        )
        .unwrap();

        let mut add_live = DevicesFile::default();
        add_live.devices.insert(
            "dd".repeat(16),
            FleetDevice {
                name: "z".to_owned(),
                public_key: ed25519_public_key_from_seed(&[0xdd; 32]),
                principal: "owner".to_owned(),
                role: None,
                paired_at: ts.to_owned(),
                paired_on: "a".to_owned(),
                paired_by: None,
                confirmed_by: None,
                confirmed_at: None,
                updated_at: ts.to_owned(),
                updated_on: "a".to_owned(),
                name_updated_at: ts.to_owned(),
                name_updated_on: "a".to_owned(),
                role_updated_at: ts.to_owned(),
                role_updated_on: "a".to_owned(),
                conflict: false,
                role_conflict: false,
            },
        );
        let err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({
                    "document": "devices.toml",
                    "content": add_live.to_toml_string(),
                }),
            ))
            .await
            .expect_err("adding a live entry that breaks tombstone reserve MUST fail");
        assert_eq!(err.code, ErrorCode::InvalidArgs, "{err:?}");
    }

    #[tokio::test]
    async fn config_write_rejects_non_canonical_rfc9557_and_offset_timestamps() {
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        std::fs::write(&auth_keys, "").unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(paths.config_file("policy.toml"), "default = \"owner\"\n").unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        let key = ed25519_public_key_from_seed(&[0x44; 32]);
        let id = "44".repeat(16);
        for bad_ts in [
            "2026-11-24T10:00:00Z[UTC]",
            "2026-11-24T10:00:00Z[Etc/UTC][u-ca=iso8601]",
            "2026-11-24T12:00:00+02:00",
            "2026-11-24T10:00:00.000Z",
        ] {
            let live_toml = format!(
                "\
version = 1

[devices.{id}]
name = \"phone\"
public_key = \"{key}\"
principal = \"owner\"
paired_at = \"{bad_ts}\"
paired_on = \"box-a\"
updated_at = \"2026-11-24T10:00:00Z\"
updated_on = \"box-a\"
name_updated_at = \"2026-11-24T10:00:00Z\"
name_updated_on = \"box-a\"
role_updated_at = \"2026-11-24T10:00:00Z\"
role_updated_on = \"box-a\"
"
            );
            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.write",
                    json!({"document": "devices.toml", "content": live_toml}),
                ))
                .await
                .expect_err("non-canonical live timestamp must be refused");
            assert!(
                err.message.contains("canonical RFC 3339 UTC"),
                "{bad_ts}: {err:?}"
            );

            let tomb_toml = format!(
                "\
version = 1

[removed.{id}]
name = \"phone\"
principal = \"owner\"
removed_at = \"{bad_ts}\"
removed_on = \"box-a\"
"
            );
            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.write",
                    json!({"document": "devices.toml", "content": tomb_toml}),
                ))
                .await
                .expect_err("non-canonical tombstone timestamp must be refused");
            assert!(
                err.message.contains("canonical RFC 3339 UTC"),
                "{bad_ts}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn config_write_refuses_legacy_single_stamp_entries_while_local_load_still_migrates() {
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::load_devices_raw;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        std::fs::write(&auth_keys, "").unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-a\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(paths.config_file("policy.toml"), "default = \"owner\"\n").unwrap();

        let local_id = "11".repeat(16);
        let local_key = ed25519_public_key_from_seed(&[0x11; 32]);
        let local_legacy = format!(
            "\
version = 1

[devices.{local_id}]
name = \"local-old\"
public_key = \"{local_key}\"
principal = \"owner\"
paired_at = \"2026-11-24T10:00:00Z\"
paired_on = \"box-a\"
updated_at = \"2026-11-24T10:00:00Z\"
updated_on = \"box-a\"
"
        );
        std::fs::write(paths.config_file("devices.toml"), &local_legacy).unwrap();

        // 1. Local load STILL accepts the older single-stamp format for local migration.
        let loaded = load_devices_raw(&paths).unwrap().unwrap();
        assert!(loaded.devices.contains_key(&local_id));
        assert_eq!(
            loaded.devices[&local_id].name_updated_at,
            "2026-11-24T10:00:00Z"
        );
        assert_eq!(
            loaded.devices[&local_id].role_updated_at,
            "2026-11-24T10:00:00Z"
        );

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        // 2. Incoming `config.write` carrying a legacy single-stamp live entry (either omitting
        //    both per-field stamps or omitting just role_updated_*) MUST be refused with a hint
        //    to update the sending machine.
        let incoming_id = "22".repeat(16);
        let incoming_key = ed25519_public_key_from_seed(&[0x22; 32]);
        let cases = [
            (
                "missing both name_updated_* and role_updated_*",
                format!(
                    "\
version = 1

[devices.{incoming_id}]
name = \"peer-old\"
public_key = \"{incoming_key}\"
principal = \"owner\"
paired_at = \"2026-11-24T10:00:00Z\"
paired_on = \"box-b\"
updated_at = \"2026-11-24T10:00:00Z\"
updated_on = \"box-b\"
"
                ),
            ),
            (
                "missing role_updated_* only",
                format!(
                    "\
version = 1

[devices.{incoming_id}]
name = \"peer-old\"
public_key = \"{incoming_key}\"
principal = \"owner\"
paired_at = \"2026-11-24T10:00:00Z\"
paired_on = \"box-b\"
updated_at = \"2026-11-24T10:00:00Z\"
updated_on = \"box-b\"
name_updated_at = \"2026-11-24T10:00:00Z\"
name_updated_on = \"box-b\"
"
                ),
            ),
        ];

        for (label, content) in cases {
            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.write",
                    json!({"document": "devices.toml", "content": content}),
                ))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgs, "{label}: {err:?}");
            assert!(
                err.hint
                    .as_deref()
                    .is_some_and(|h| h.to_ascii_lowercase().contains("update")
                        && h.to_ascii_lowercase().contains("sending machine")),
                "{label}: expected update sending machine hint: {err:?}"
            );
        }

        // Local devices.toml stayed untouched and did not absorb incoming_id.
        let still_local = load_devices_raw(&paths).unwrap().unwrap();
        assert!(!still_local.devices.contains_key(&incoming_id));
        assert!(still_local.devices.contains_key(&local_id));
    }

    #[tokio::test]
    async fn tombstones_land_when_live_entries_are_refused_for_any_reason() {
        use jiff::SignedDuration;
        use legion_core::{Call, Door, Node, Paths};
        use legion_tools::device::keys::ed25519_public_key_from_seed;
        use legion_tools::device::registry::{
            DeviceTombstone, FleetDevice, load_devices_raw, next_updated_timestamp,
        };

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let auth_keys = dir.path().join("authorized_keys");
        std::fs::write(&auth_keys, "").unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let auth_escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("name = \"box-b\"\n[devices]\nauthorized_keys = \"{auth_escaped}\"\n"),
        )
        .unwrap();
        std::fs::write(
            paths.config_file("policy.toml"),
            "default = \"owner\"\n\n[roles.observer]\nallow = [\"effect:read\"]\n",
        )
        .unwrap();

        let mut reg = legion_tools::registry();
        let fleet = Fleet::new(&paths);
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        let t0 = next_updated_timestamp(None).unwrap();
        let t1 = next_updated_timestamp(Some(&t0)).unwrap();

        let make_live = |seed: u8, name: &str, principal: &str, role: Option<&str>| FleetDevice {
            name: name.to_owned(),
            public_key: ed25519_public_key_from_seed(&[seed; 32]),
            principal: principal.to_owned(),
            role: role.map(str::to_owned),
            paired_at: t0.clone(),
            paired_on: "box-b".to_owned(),
            paired_by: None,
            confirmed_by: None,
            confirmed_at: None,
            updated_at: t0.clone(),
            updated_on: "box-b".to_owned(),
            name_updated_at: t0.clone(),
            name_updated_on: "box-b".to_owned(),
            role_updated_at: t0.clone(),
            role_updated_on: "box-b".to_owned(),
            conflict: false,
            role_conflict: false,
        };
        let make_tomb = |name: &str, principal: &str| DeviceTombstone {
            name: name.to_owned(),
            principal: principal.to_owned(),
            fingerprint: None,
            paired_at: Some(t0.clone()),
            paired_on: Some("box-b".to_owned()),
            paired_by: None,
            removed_by: None,
            removed_at: t1.clone(),
            removed_on: "box-a".to_owned(),
        };

        // Seed box-b with live devices: `holder` (`device:phone`), plus x1..x4 to revoke under
        // different live-refusal causes.
        let id_holder = "10".repeat(16);
        let id_x1 = "11".repeat(16);
        let id_x2 = "12".repeat(16);
        let id_x3 = "13".repeat(16);
        let id_x4 = "14".repeat(16);
        let mut seed = DevicesFile::default();
        seed.devices.insert(
            id_holder.clone(),
            make_live(0x10, "phone", "device:phone", Some("observer")),
        );
        seed.devices
            .insert(id_x1.clone(), make_live(0x11, "x1", "owner", None));
        seed.devices
            .insert(id_x2.clone(), make_live(0x12, "x2", "owner", None));
        seed.devices
            .insert(id_x3.clone(), make_live(0x13, "x3", "owner", None));
        seed.devices
            .insert(id_x4.clone(), make_live(0x14, "x4", "owner", None));
        node.call(Call::new(
            Door::Cli,
            "config.write",
            json!({"document": "devices.toml", "content": seed.to_toml_string()}),
        ))
        .await
        .unwrap();
        let ak_before = std::fs::read_to_string(&auth_keys).unwrap();
        for id in [&id_holder, &id_x1, &id_x2, &id_x3, &id_x4] {
            assert!(ak_before.contains(id), "expected {id} active before test");
        }

        // (a) Principal collision (`device:phone` already owned by `id_holder`) + tombstone for x1.
        let id_bad_principal = "a1".repeat(16);
        let mut push_principal = DevicesFile::default();
        push_principal
            .removed
            .insert(id_x1.clone(), make_tomb("x1", "owner"));
        push_principal.devices.insert(
            id_bad_principal.clone(),
            make_live(0xa1, "phone", "device:phone", Some("observer")),
        );
        let err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": push_principal.to_toml_string()}),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("tombstones_delivered")),
            Some(&json!(true)),
            "principal collision must still deliver tombstones: {err:?}"
        );
        let cur = load_devices_raw(&paths).unwrap().unwrap();
        assert!(cur.removed.contains_key(&id_x1) && !cur.devices.contains_key(&id_x1));
        assert!(!cur.devices.contains_key(&id_bad_principal));
        assert!(cur.devices.contains_key(&id_holder));
        assert!(
            !std::fs::read_to_string(&auth_keys)
                .unwrap()
                .contains(&id_x1)
        );

        // (b) Public-key collision (reusing `id_holder`'s key) + tombstone for x2.
        let id_bad_key = "a2".repeat(16);
        let mut push_key = DevicesFile::default();
        push_key
            .removed
            .insert(id_x2.clone(), make_tomb("x2", "owner"));
        push_key.devices.insert(
            id_bad_key.clone(),
            make_live(0x10, "dup-key", "owner", None),
        );
        let err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": push_key.to_toml_string()}),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("tombstones_delivered")),
            Some(&json!(true)),
            "key collision must still deliver tombstones: {err:?}"
        );
        let cur = load_devices_raw(&paths).unwrap().unwrap();
        assert!(cur.removed.contains_key(&id_x2) && !cur.devices.contains_key(&id_x2));
        assert!(!cur.devices.contains_key(&id_bad_key));
        assert!(
            !std::fs::read_to_string(&auth_keys)
                .unwrap()
                .contains(&id_x2)
        );

        // (c) Expiring credential pushing tombstone for x3 + live device z3.
        let id_bad_exp = "a3".repeat(16);
        let mut push_exp = DevicesFile::default();
        push_exp
            .removed
            .insert(id_x3.clone(), make_tomb("x3", "owner"));
        push_exp
            .devices
            .insert(id_bad_exp.clone(), make_live(0xa3, "z3", "owner", None));
        let mut exp_call = Call::new(
            Door::Http,
            "config.write",
            json!({"document": "devices.toml", "content": push_exp.to_toml_string()}),
        );
        exp_call.pinned = Some("owner".to_owned());
        exp_call.credential_expires = Some(Timestamp::now() + SignedDuration::from_hours(1));
        let err = node.call(exp_call).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{err:?}");
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("tombstones_delivered")),
            Some(&json!(true)),
            "expiring credential refusal must still deliver tombstones: {err:?}"
        );
        let cur = load_devices_raw(&paths).unwrap().unwrap();
        assert!(cur.removed.contains_key(&id_x3) && !cur.devices.contains_key(&id_x3));
        assert!(!cur.devices.contains_key(&id_bad_exp));
        assert!(
            !std::fs::read_to_string(&auth_keys)
                .unwrap()
                .contains(&id_x3)
        );

        // (d) Legacy single-stamp live entry + valid tombstone for x4.
        let id_legacy = "a4".repeat(16);
        let legacy_key = ed25519_public_key_from_seed(&[0xa4; 32]);
        let legacy_with_tomb = format!(
            "\
version = 1

[devices.{id_legacy}]
name = \"old-format\"
public_key = \"{legacy_key}\"
principal = \"owner\"
paired_at = \"{t0}\"
paired_on = \"box-a\"
updated_at = \"{t0}\"
updated_on = \"box-a\"

[removed.{id_x4}]
name = \"x4\"
principal = \"owner\"
removed_at = \"{t1}\"
removed_on = \"box-a\"
"
        );
        let err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": legacy_with_tomb}),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgs, "{err:?}");
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("tombstones_delivered")),
            Some(&json!(true)),
            "legacy single-stamp refusal must still deliver tombstones: {err:?}"
        );
        let cur = load_devices_raw(&paths).unwrap().unwrap();
        assert!(cur.removed.contains_key(&id_x4) && !cur.devices.contains_key(&id_x4));
        assert!(!cur.devices.contains_key(&id_legacy));
        assert!(
            !std::fs::read_to_string(&auth_keys)
                .unwrap()
                .contains(&id_x4)
        );

        // (e) Size-limit / tombstone-reserve refusal + valid tombstone for `id_holder`.
        let mut near_full = cur.clone();
        let make_pad_tomb = |idx: u32| DeviceTombstone {
            name: format!("pad-{idx:04}-{}", "p".repeat(100)),
            principal: "owner".to_owned(),
            fingerprint: Some("SHA256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
            paired_at: Some(t0.clone()),
            paired_on: Some("box-b".to_owned()),
            paired_by: None,
            removed_by: None,
            removed_at: t0.clone(),
            removed_on: "box-b".to_owned(),
        };
        let per_tomb = {
            let mut one = DevicesFile::default();
            one.removed
                .insert(format!("f{:031x}", 0u32), make_pad_tomb(0));
            one.to_toml_string().len() - "version = 1\n".len()
        };
        let init_n = ((MAX_DOCUMENT_BYTES - 3500) / per_tomb) as u32;
        for i in 0..init_n {
            near_full
                .removed
                .insert(format!("f{i:031x}"), make_pad_tomb(i));
        }
        let mut idx = init_n;
        loop {
            let mut probe = near_full.clone();
            probe
                .removed
                .insert(format!("f{idx:031x}"), make_pad_tomb(idx));
            if probe.to_toml_string().len() > MAX_DOCUMENT_BYTES - 150 {
                break;
            }
            near_full = probe;
            idx += 1;
        }
        std::fs::write(
            paths.config_file("devices.toml"),
            near_full.to_toml_string(),
        )
        .unwrap();

        let id_big_z = "a5".repeat(16);
        let mut push_size = DevicesFile::default();
        push_size
            .removed
            .insert(id_holder.clone(), make_tomb("phone", "device:phone"));
        push_size
            .devices
            .insert(id_big_z.clone(), make_live(0xa5, "z5", "owner", None));
        assert!(
            legion_tools::device::registry::devices_reserved_bytes(&merge_devices(
                &near_full, &push_size
            )) > MAX_DOCUMENT_BYTES,
            "fixture must exceed tombstone reserve when adding z5"
        );
        let err = node
            .call(Call::new(
                Door::Cli,
                "config.write",
                json!({"document": "devices.toml", "content": push_size.to_toml_string()}),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgs, "{err:?}");
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("tombstones_delivered")),
            Some(&json!(true)),
            "size-limit refusal must still deliver tombstones: {err:?}"
        );
        let after_size = load_devices_raw(&paths).unwrap().unwrap();
        assert!(
            after_size.removed.contains_key(&id_holder)
                && !after_size.devices.contains_key(&id_holder),
            "holder must be tombstoned even when live addition z5 exceeded size limit"
        );
        assert!(
            !after_size.devices.contains_key(&id_big_z),
            "live addition z5 must remain refused"
        );
        assert!(
            !std::fs::read_to_string(&auth_keys)
                .unwrap()
                .contains(&id_holder),
            "holder must be stripped from authorized_keys"
        );
    }

    #[tokio::test]
    async fn config_set_name_atomic_migration_symlinks_crlf_and_caller_conflict() {
        use legion_core::{Call, Door, Node, Paths};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::create_dir_all(paths.state_dir()).unwrap();

        let fleet = Fleet::new(&paths);
        let mut reg = Registry::new();
        register(&mut reg, fleet.clone());
        let node = Node::new(paths.clone(), reg);
        let old_host_name = node.name();
        let target_name = if old_host_name == "studio" {
            "studio-peer"
        } else {
            "studio"
        };

        // 1. Finding D: Refuses `caller` equal to `name`.
        let err = node
            .call(Call::new(
                Door::Cli,
                "config.set_name",
                json!({"name": target_name, "caller": target_name}),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("kind")),
            Some(&json!("caller_name_conflict"))
        );

        // 2. Finding D: A `fleet.toml` entry with the same name does NOT block `config.set_name`.
        std::fs::write(
            paths.config_file("fleet.toml"),
            format!("[machines.{target_name}]\nssh = \"other.example\"\n"),
        )
        .unwrap();
        fleet.record_reported_node(
            target_name,
            ReportedNode {
                node: target_name.to_owned(),
                explicit: Some(true),
                node_id: Some("ffffffffffffffffffffffffffffffff".to_owned()),
            },
        );

        // 3. Finding A: Invalid `projects.toml` fails before touching `node.toml`.
        let orig_node_body = b"\xEF\xBB\xBF[svc]\r\nsudo = true\r\n";
        std::fs::write(paths.config_file("node.toml"), orig_node_body).unwrap();
        std::fs::write(paths.config_file("projects.toml"), "[projects.broken\n").unwrap();
        let err = node
            .call(Call::new(
                Door::Cli,
                "config.set_name",
                json!({"name": target_name}),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Failed, "{err:?}");
        assert_eq!(
            std::fs::read(paths.config_file("node.toml")).unwrap(),
            orig_node_body,
            "invalid projects.toml must leave node.toml untouched"
        );
        std::fs::remove_file(paths.config_file("projects.toml")).unwrap();

        // 4. Finding B: Never writes through symbolic links (node.toml, projects.toml with keys,
        //    or dangling projects.toml), refusing with `conflict` / `linked_config` and exact text.
        #[cfg(unix)]
        {
            let linked_node = dir.path().join("linked-node.toml");
            std::fs::write(&linked_node, b"[svc]\nsudo = false\n").unwrap();
            std::fs::remove_file(paths.config_file("node.toml")).unwrap();
            std::os::unix::fs::symlink(&linked_node, paths.config_file("node.toml")).unwrap();
            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
            assert_eq!(
                err.details.as_ref().and_then(|d| d.get("kind")),
                Some(&json!("linked_config")),
                "{err:?}"
            );
            assert_eq!(
                err.message,
                "node.toml on this machine is a link; Legion does not write through links."
            );
            assert!(
                err.hint
                    .as_deref()
                    .is_some_and(|h| h.contains("by hand") || h.contains("Edit")),
                "{err:?}"
            );
            assert_eq!(
                std::fs::read(&linked_node).unwrap(),
                b"[svc]\nsudo = false\n"
            );
            std::fs::remove_file(paths.config_file("node.toml")).unwrap();

            // Dangling node.toml symlink is also refused with `linked_config`.
            std::os::unix::fs::symlink(
                dir.path().join("missing-node.toml"),
                paths.config_file("node.toml"),
            )
            .unwrap();
            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
            assert_eq!(
                err.details.as_ref().and_then(|d| d.get("kind")),
                Some(&json!("linked_config")),
                "{err:?}"
            );
            std::fs::remove_file(paths.config_file("node.toml")).unwrap();

            // Regular node.toml + symlinked projects.toml with keys to move is refused before
            // touching node.toml.
            std::fs::write(paths.config_file("node.toml"), orig_node_body).unwrap();
            let linked_proj = dir.path().join("linked-projects.toml");
            let linked_proj_body =
                format!("[projects.app]\n[projects.app.on]\n{old_host_name} = \"/work/app\"\n");
            std::fs::write(&linked_proj, &linked_proj_body).unwrap();
            std::os::unix::fs::symlink(&linked_proj, paths.config_file("projects.toml")).unwrap();
            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
            assert_eq!(
                err.details.as_ref().and_then(|d| d.get("kind")),
                Some(&json!("linked_config")),
                "{err:?}"
            );
            assert_eq!(
                err.message,
                "projects.toml on this machine is a link; Legion does not write through links."
            );
            assert_eq!(
                std::fs::read(paths.config_file("node.toml")).unwrap(),
                orig_node_body,
                "symlinked projects.toml refusal must leave node.toml untouched"
            );
            assert_eq!(
                std::fs::read_to_string(&linked_proj).unwrap(),
                linked_proj_body
            );
            std::fs::remove_file(paths.config_file("projects.toml")).unwrap();

            // Dangling projects.toml symlink is also refused before touching node.toml.
            std::os::unix::fs::symlink(
                dir.path().join("missing-projects.toml"),
                paths.config_file("projects.toml"),
            )
            .unwrap();
            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Conflict, "{err:?}");
            assert_eq!(
                err.details.as_ref().and_then(|d| d.get("kind")),
                Some(&json!("linked_config")),
                "{err:?}"
            );
            assert_eq!(
                std::fs::read(paths.config_file("node.toml")).unwrap(),
                orig_node_body
            );
            std::fs::remove_file(paths.config_file("projects.toml")).unwrap();
        }

        // 5. Finding A & D: Regular node.toml (with UTF-8 BOM + CRLF) + projects.toml (with CRLF)
        //    migrates keys, keeps CRLF in projects.toml, keeps BOM+CRLF in node.toml, succeeds
        //    even though `fleet.toml` listed `target_name`, and audits `config.set_name.applied`.
        std::fs::write(paths.config_file("node.toml"), orig_node_body).unwrap();
        let projects_crlf = format!(
            "[projects.app]\r\n\
             description = \"Main app\"\r\n\
             [projects.app.on]\r\n\
             {old_host_name} = \"/work/app\"\r\n\
             tower = \"/srv/app\"\r\n\r\n\
             [projects.dup]\r\n\
             [projects.dup.on]\r\n\
             {old_host_name} = \"/old/dup\"\r\n\
             {target_name} = \"/keep/dup\"\r\n"
        );
        std::fs::write(paths.config_file("projects.toml"), &projects_crlf).unwrap();

        let res = node
            .call(Call::new(
                Door::Cli,
                "config.set_name",
                json!({"name": target_name, "caller": "tower"}),
            ))
            .await
            .unwrap();
        assert_eq!(res["changed"], json!(true), "{res}");
        assert_eq!(res["node"], json!(target_name), "{res}");
        assert_eq!(
            res["moved"],
            json!([format!("projects.app.on: {old_host_name} -> {target_name}")]),
            "{res}"
        );
        assert_eq!(
            res["conflicts"],
            json!([{
                "project": "dup",
                "old_path": "/old/dup",
                "new_path": "/keep/dup"
            }]),
            "{res}"
        );

        let written_node = std::fs::read(paths.config_file("node.toml")).unwrap();
        assert_eq!(
            written_node,
            format!("\u{feff}name = \"{target_name}\"\r\n[svc]\r\nsudo = true\r\n").into_bytes()
        );
        let parsed_node =
            parse::<NodeFile>(&paths.config_file("node.toml"), &written_node).unwrap();
        assert_eq!(
            parsed_node.name.as_ref().map(NodeName::as_str),
            Some(target_name)
        );
        assert!(parsed_node.svc.sudo);

        // projects.toml kept CRLF line endings everywhere (no bare `\n`).
        let written_projects_raw =
            std::fs::read_to_string(paths.config_file("projects.toml")).unwrap();
        assert!(
            written_projects_raw.contains("\r\n"),
            "projects.toml must preserve CRLF: {written_projects_raw:?}"
        );
        assert!(
            !written_projects_raw.replace("\r\n", "").contains('\n'),
            "projects.toml must not introduce bare LF lines: {written_projects_raw:?}"
        );
        let parsed_projects = parse::<ProjectsFile>(
            &paths.config_file("projects.toml"),
            written_projects_raw.as_bytes(),
        )
        .unwrap();
        assert_eq!(
            parsed_projects.path_on("app", target_name),
            Some("/work/app")
        );
        assert_eq!(parsed_projects.path_on("app", &old_host_name), None);
        assert_eq!(parsed_projects.path_on("app", "tower"), Some("/srv/app"));
        assert_eq!(
            parsed_projects.path_on("dup", target_name),
            Some("/keep/dup")
        );
        assert_eq!(
            parsed_projects.path_on("dup", &old_host_name),
            Some("/old/dup")
        );

        // Audit recorded `config.set_name.projects_migrated` BEFORE `config.set_name.applied`.
        let audit_entries: Vec<Value> = std::fs::read_to_string(paths.audit_log())
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let proj_idx = audit_entries
            .iter()
            .position(|e| e["tool"] == json!("config.set_name.projects_migrated"))
            .unwrap_or_else(|| panic!("expected projects_migrated audit: {audit_entries:?}"));
        let applied_idx = audit_entries
            .iter()
            .position(|e| e["tool"] == json!("config.set_name.applied"))
            .unwrap_or_else(|| panic!("expected applied audit: {audit_entries:?}"));
        assert!(
            proj_idx < applied_idx,
            "projects_migrated must be audited before applied: {audit_entries:?}"
        );
        assert_eq!(
            audit_entries[proj_idx]["args"]["previous"],
            json!(old_host_name)
        );
        assert_eq!(audit_entries[proj_idx]["args"]["node"], json!(target_name));
        assert_eq!(
            audit_entries[proj_idx]["args"]["moved"],
            json!([format!("projects.app.on: {old_host_name} -> {target_name}")])
        );

        // 6. Item 1: Already-matches path changes NOTHING, even when `fleet.toml` lists another
        //    machine matching the host name and `projects.toml` has keys under that name.
        std::fs::write(
            paths.config_file("fleet.toml"),
            format!("[machines.{old_host_name}]\nssh = \"other.example\"\n"),
        )
        .unwrap();
        let other_machine_projects = format!(
            "[projects.app]\n[projects.app.on]\n{old_host_name} = \"/srv/on-other-machine\"\n"
        );
        std::fs::write(paths.config_file("projects.toml"), &other_machine_projects).unwrap();
        let noop = node
            .call(Call::new(
                Door::Cli,
                "config.set_name",
                json!({"name": target_name}),
            ))
            .await
            .unwrap();
        assert_eq!(noop["changed"], json!(false), "{noop}");
        assert!(noop.get("moved").is_none(), "{noop}");
        assert!(noop.get("conflicts").is_none(), "{noop}");
        assert_eq!(
            std::fs::read_to_string(paths.config_file("projects.toml")).unwrap(),
            other_machine_projects,
            "already-matches must never move another machine's keys"
        );

        // 7. Finding B: Symlinked `projects.toml` with NO keys to move still allows renaming
        //    regular `node.toml` without touching `projects.toml`.
        #[cfg(unix)]
        {
            let dir2 = tempfile::tempdir().unwrap();
            let paths2 = Paths::under(dir2.path());
            std::fs::create_dir_all(paths2.config_dir()).unwrap();
            std::fs::create_dir_all(paths2.state_dir()).unwrap();
            let fleet2 = Fleet::new(&paths2);
            let mut reg2 = Registry::new();
            register(&mut reg2, fleet2);
            let node2 = Node::new(paths2.clone(), reg2);
            let linked_proj2 = dir2.path().join("other-projects.toml");
            let proj2_body = "[projects.other]\n[projects.other.on]\ntower = \"/srv/other\"\n";
            std::fs::write(&linked_proj2, proj2_body).unwrap();
            std::os::unix::fs::symlink(&linked_proj2, paths2.config_file("projects.toml")).unwrap();
            let ok = node2
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap();
            assert_eq!(ok["changed"], json!(true), "{ok}");
            assert!(
                std::fs::symlink_metadata(paths2.config_file("projects.toml"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read_to_string(&linked_proj2).unwrap(), proj2_body);
        }
    }

    #[tokio::test]
    async fn config_set_name_protects_fleet_keys_completes_half_state_and_audits_partial_writes() {
        use legion_core::{Call, Door, Node, Paths};

        let host_name = NodeName::from_host().to_string();
        let target_name = if host_name == "studio" {
            "studio-peer"
        } else {
            "studio"
        };

        // 1. Item 1: Ordinary rename when `fleet.toml` lists the host-derived old name as another
        //    machine leaves those project keys untouched, reports them in `conflicts` with a
        //    sentence, and still writes `name = "<target>"` to `node.toml`.
        {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::create_dir_all(paths.state_dir()).unwrap();
            std::fs::write(
                paths.config_file("fleet.toml"),
                format!("[machines.{host_name}]\nssh = \"other.example\"\n"),
            )
            .unwrap();
            let orig_proj =
                format!("[projects.app]\n[projects.app.on]\n{host_name} = \"/srv/on-other\"\n");
            std::fs::write(paths.config_file("projects.toml"), &orig_proj).unwrap();

            let fleet = Fleet::new(&paths);
            let mut reg = Registry::new();
            register(&mut reg, fleet);
            let node = Node::new(paths.clone(), reg);

            let res = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap();
            assert_eq!(res["changed"], json!(true), "{res}");
            assert!(res.get("moved").is_none(), "{res}");
            assert_eq!(res["conflicts"][0]["project"], json!("app"), "{res}");
            assert_eq!(
                res["conflicts"][0]["old_path"],
                json!("/srv/on-other"),
                "{res}"
            );
            assert!(
                res["conflicts"][0]["reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("fleet.toml") && r.contains(&host_name)),
                "{res}"
            );
            assert_eq!(
                std::fs::read_to_string(paths.config_file("projects.toml")).unwrap(),
                orig_proj
            );
            let parsed_node = parse::<NodeFile>(
                &paths.config_file("node.toml"),
                &std::fs::read(paths.config_file("node.toml")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                parsed_node.name.as_ref().map(NodeName::as_str),
                Some(target_name)
            );
        }

        // 2. Item 1: Crash half-state ("keys already moved to target, node.toml still unset") is
        //    cleanly completed by a second ordinary `config.set_name` call.
        {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::create_dir_all(paths.state_dir()).unwrap();
            let moved_proj =
                format!("[projects.app]\n[projects.app.on]\n{target_name} = \"/work/app\"\n");
            std::fs::write(paths.config_file("projects.toml"), &moved_proj).unwrap();
            std::fs::write(paths.config_file("node.toml"), "[svc]\nsudo = false\n").unwrap();

            let fleet = Fleet::new(&paths);
            let mut reg = Registry::new();
            register(&mut reg, fleet);
            let node = Node::new(paths.clone(), reg);

            let res = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap();
            assert_eq!(res["changed"], json!(true), "{res}");
            assert!(res.get("moved").is_none(), "{res}");
            assert_eq!(
                std::fs::read_to_string(paths.config_file("projects.toml")).unwrap(),
                moved_proj
            );
            let parsed_node = parse::<NodeFile>(
                &paths.config_file("node.toml"),
                &std::fs::read(paths.config_file("node.toml")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                parsed_node.name.as_ref().map(NodeName::as_str),
                Some(target_name)
            );
        }

        // 3. Item 2: Failing `node.toml.bak` (made a directory) fails BEFORE writing
        //    `projects.toml` or `node.toml` and writes no migration or applied audit entry.
        {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::create_dir_all(
                paths
                    .state_dir()
                    .join("sync")
                    .join("backups")
                    .join("node.toml.bak"),
            )
            .unwrap();
            let orig_node = "[svc]\nsudo = false\n";
            let orig_proj =
                format!("[projects.app]\n[projects.app.on]\n{host_name} = \"/work/app\"\n");
            std::fs::write(paths.config_file("node.toml"), orig_node).unwrap();
            std::fs::write(paths.config_file("projects.toml"), &orig_proj).unwrap();

            let fleet = Fleet::new(&paths);
            let mut reg = Registry::new();
            register(&mut reg, fleet);
            let node = Node::new(paths.clone(), reg);

            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Failed, "{err:?}");
            assert_eq!(
                std::fs::read_to_string(paths.config_file("projects.toml")).unwrap(),
                orig_proj,
                "failing node.toml.bak must refuse before rewriting projects.toml"
            );
            assert_eq!(
                std::fs::read_to_string(paths.config_file("node.toml")).unwrap(),
                orig_node
            );
            let audit_text = std::fs::read_to_string(paths.audit_log()).unwrap_or_default();
            assert!(
                !audit_text.contains("config.set_name.projects_migrated")
                    && !audit_text.contains("config.set_name.applied"),
                "no write audit may be recorded when backups fail before writes: {audit_text}"
            );
        }

        // 4. Item 2: If `projects.toml` succeeds and `node.toml` write fails afterward, an audit
        //    entry ALREADY records what moved in `projects.toml` (and no `.applied` entry exists).
        {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::create_dir_all(paths.state_dir()).unwrap();
            let orig_node = "[svc]\nsudo = false\n";
            let orig_proj =
                format!("[projects.app]\n[projects.app.on]\n{host_name} = \"/work/app\"\n");
            std::fs::write(paths.config_file("node.toml"), orig_node).unwrap();
            std::fs::write(paths.config_file("projects.toml"), &orig_proj).unwrap();

            let fleet = Fleet::new(&paths);
            let mut reg = Registry::new();
            register(&mut reg, fleet);
            let node = Node::new(paths.clone(), reg);
            let audit = SetNameAuditCtx {
                node: node.clone(),
                principal: "owner".to_owned(),
                door: Door::Cli,
                device: None,
                started: Instant::now(),
            };
            let target = NodeName::try_from(target_name.to_owned()).unwrap();
            let err = set_local_node_name_with_writer(
                paths.config_dir(),
                paths.state_dir(),
                &host_name,
                &target,
                &audit,
                |_path, _bytes| Err(io::Error::other("simulated disk failure on node.toml")),
            )
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::Failed, "{err:?}");

            // `projects.toml` was written and audited; `node.toml` stayed untouched.
            let parsed_proj = parse::<ProjectsFile>(
                &paths.config_file("projects.toml"),
                &std::fs::read(paths.config_file("projects.toml")).unwrap(),
            )
            .unwrap();
            assert_eq!(parsed_proj.path_on("app", target_name), Some("/work/app"));
            assert_eq!(
                std::fs::read_to_string(paths.config_file("node.toml")).unwrap(),
                orig_node
            );
            let audit_entries: Vec<Value> = std::fs::read_to_string(paths.audit_log())
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            let migrated = audit_entries
                .iter()
                .find(|e| e["tool"] == json!("config.set_name.projects_migrated"))
                .unwrap_or_else(|| {
                    panic!(
                        "expected projects_migrated audit after partial write: {audit_entries:?}"
                    )
                });
            assert_eq!(migrated["args"]["previous"], json!(host_name));
            assert_eq!(migrated["args"]["node"], json!(target_name));
            assert_eq!(
                migrated["args"]["moved"],
                json!([format!("projects.app.on: {host_name} -> {target_name}")])
            );
            assert!(
                !audit_entries
                    .iter()
                    .any(|e| e["tool"] == json!("config.set_name.applied")),
                "applied audit must not be recorded when node.toml write fails: {audit_entries:?}"
            );
        }

        // 5. Item 4: An unparseable `fleet.toml` refuses `config.set_name` before writing
        //    `node.toml`, `projects.toml`, or `favorites.toml`.
        {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::create_dir_all(paths.state_dir()).unwrap();
            std::fs::write(paths.config_file("fleet.toml"), "[machines.broken\n").unwrap();
            let orig_node = "[svc]\nsudo = false\n";
            let orig_proj =
                format!("[projects.app]\n[projects.app.on]\n{host_name} = \"/work/app\"\n");
            let mut favs = FavoritesFile::default();
            let old_fav_id = favorite_id(&host_name, "/work/photos");
            favs.entries.insert(
                old_fav_id.clone(),
                FavoriteRecord {
                    machine: host_name.clone(),
                    path: "/work/photos".to_owned(),
                    kind: legion_tools::fav::FavoriteKind::Dir,
                    label: Some("Photos".to_owned()),
                    pinned: true,
                    added_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    added_by: "owner".to_owned(),
                    updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    updated_on: host_name.clone(),
                    label_updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    label_updated_on: host_name.clone(),
                    pinned_updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    pinned_updated_on: host_name.clone(),
                },
            );
            let orig_fav = favs.to_toml_string();
            std::fs::write(paths.config_file("node.toml"), orig_node).unwrap();
            std::fs::write(paths.config_file("projects.toml"), &orig_proj).unwrap();
            std::fs::write(paths.config_file("favorites.toml"), &orig_fav).unwrap();

            let fleet = Fleet::new(&paths);
            let mut reg = Registry::new();
            register(&mut reg, fleet);
            let node = Node::new(paths.clone(), reg);

            let err = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Failed, "{err:?}");
            assert!(
                err.message.contains("fleet.toml") && err.message.contains("could not be parsed"),
                "expected clear sentence naming fleet.toml: {err:?}"
            );
            assert_eq!(
                std::fs::read_to_string(paths.config_file("node.toml")).unwrap(),
                orig_node
            );
            assert_eq!(
                std::fs::read_to_string(paths.config_file("projects.toml")).unwrap(),
                orig_proj
            );
            assert_eq!(
                std::fs::read_to_string(paths.config_file("favorites.toml")).unwrap(),
                orig_fav
            );
        }

        // 6. Item 2: `favorites.toml` entries keyed by the node's old name are migrated under lock
        //    with tombstones for old ids, never overwrite existing entries on the target name,
        //    leave entries owned by another `fleet.toml` machine untouched, and audit
        //    `config.set_name.favorites_migrated` before `config.set_name.applied`.
        {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::create_dir_all(paths.state_dir()).unwrap();

            let old_move_id = favorite_id(&host_name, "/work/photos");
            let new_move_id = favorite_id(target_name, "/work/photos");
            let old_dup_id = favorite_id(&host_name, "/work/docs");
            let new_dup_id = favorite_id(target_name, "/work/docs");
            let other_id = favorite_id("tower", "/srv/data");
            let make_rec =
                |machine: &str, path: &str, label: Option<&str>, pinned: bool| FavoriteRecord {
                    machine: machine.to_owned(),
                    path: path.to_owned(),
                    kind: legion_tools::fav::FavoriteKind::Dir,
                    label: label.map(str::to_owned),
                    pinned,
                    added_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    added_by: "owner".to_owned(),
                    updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    updated_on: machine.to_owned(),
                    label_updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    label_updated_on: machine.to_owned(),
                    pinned_updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    pinned_updated_on: machine.to_owned(),
                };
            let mut favs = FavoritesFile::default();
            favs.entries.insert(
                old_move_id.clone(),
                make_rec(&host_name, "/work/photos", Some("Photos"), true),
            );
            favs.entries.insert(
                old_dup_id.clone(),
                make_rec(&host_name, "/work/docs", Some("Old Docs"), false),
            );
            favs.entries.insert(
                new_dup_id.clone(),
                make_rec(target_name, "/work/docs", Some("Keep Docs"), true),
            );
            favs.entries.insert(
                other_id.clone(),
                make_rec("tower", "/srv/data", None, false),
            );
            std::fs::write(paths.config_file("favorites.toml"), favs.to_toml_string()).unwrap();

            let fleet = Fleet::new(&paths);
            let mut reg = Registry::new();
            register(&mut reg, fleet);
            let node = Node::new(paths.clone(), reg);

            let res = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap();
            assert_eq!(res["changed"], json!(true), "{res}");
            assert_eq!(
                res["moved"],
                json!([format!(
                    "favorites.{old_move_id} -> {new_move_id} ({host_name} -> {target_name}: /work/photos)"
                )]),
                "{res}"
            );
            assert_eq!(
                res["conflicts"][0]["favorite_id"],
                json!(old_dup_id),
                "{res}"
            );
            assert_eq!(
                res["conflicts"][0]["old_path"],
                json!("/work/docs"),
                "{res}"
            );
            assert_eq!(
                res["conflicts"][0]["new_path"],
                json!("/work/docs"),
                "{res}"
            );

            let after = parse_favorites_bytes(
                &paths.config_file("favorites.toml"),
                &std::fs::read(paths.config_file("favorites.toml")).unwrap(),
            )
            .unwrap();
            assert!(
                !after.entries.contains_key(&old_move_id)
                    && after.removed.contains_key(&old_move_id),
                "moved favourite must leave a tombstone for its old id: {after:?}"
            );
            let moved_rec = after
                .entries
                .get(&new_move_id)
                .expect("new favourite entry");
            assert_eq!(moved_rec.machine, target_name);
            assert_eq!(moved_rec.path, "/work/photos");
            assert_eq!(moved_rec.label.as_deref(), Some("Photos"));
            assert!(moved_rec.pinned);
            assert_eq!(
                after
                    .entries
                    .get(&new_dup_id)
                    .and_then(|r| r.label.as_deref()),
                Some("Keep Docs"),
                "existing favourite on target name must not be overwritten"
            );
            assert!(
                after.entries.contains_key(&old_dup_id),
                "conflicting old favourite must stay untouched"
            );
            assert!(after.entries.contains_key(&other_id));

            let audit_entries: Vec<Value> = std::fs::read_to_string(paths.audit_log())
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            let fav_idx = audit_entries
                .iter()
                .position(|e| e["tool"] == json!("config.set_name.favorites_migrated"))
                .unwrap_or_else(|| panic!("expected favorites_migrated audit: {audit_entries:?}"));
            let applied_idx = audit_entries
                .iter()
                .position(|e| e["tool"] == json!("config.set_name.applied"))
                .unwrap();
            assert!(fav_idx < applied_idx, "{audit_entries:?}");
        }

        // 7. Item 2: `favorites.toml` entries under a name `fleet.toml` gives to another machine
        //    are left untouched and reported in `conflicts`.
        {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::create_dir_all(paths.state_dir()).unwrap();
            std::fs::write(
                paths.config_file("fleet.toml"),
                format!("[machines.{host_name}]\nssh = \"other.example\"\n"),
            )
            .unwrap();
            let old_fav_id = favorite_id(&host_name, "/srv/other");
            let mut favs = FavoritesFile::default();
            favs.entries.insert(
                old_fav_id.clone(),
                FavoriteRecord {
                    machine: host_name.clone(),
                    path: "/srv/other".to_owned(),
                    kind: legion_tools::fav::FavoriteKind::Dir,
                    label: None,
                    pinned: false,
                    added_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    added_by: "owner".to_owned(),
                    updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    updated_on: host_name.clone(),
                    label_updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    label_updated_on: host_name.clone(),
                    pinned_updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                    pinned_updated_on: host_name.clone(),
                },
            );
            let orig_fav = favs.to_toml_string();
            std::fs::write(paths.config_file("favorites.toml"), &orig_fav).unwrap();

            let fleet = Fleet::new(&paths);
            let mut reg = Registry::new();
            register(&mut reg, fleet);
            let node = Node::new(paths.clone(), reg);

            let res = node
                .call(Call::new(
                    Door::Cli,
                    "config.set_name",
                    json!({"name": target_name}),
                ))
                .await
                .unwrap();
            assert_eq!(res["changed"], json!(true), "{res}");
            assert!(res.get("moved").is_none(), "{res}");
            assert_eq!(
                res["conflicts"][0]["favorite_id"],
                json!(old_fav_id),
                "{res}"
            );
            assert!(
                res["conflicts"][0]["reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("fleet.toml") && r.contains(&host_name)),
                "{res}"
            );
            assert_eq!(
                std::fs::read_to_string(paths.config_file("favorites.toml")).unwrap(),
                orig_fav
            );
        }
    }

    #[tokio::test]
    async fn favorites_config_write_captures_identities_synchronously_while_debounced() {
        use legion_core::{Call, Door, Node, Paths};
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let notes = home.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        std::fs::write(paths.config_file("node.toml"), "name = \"tower\"\n").unwrap();

        let target_file = notes.join("synced-doc.md");
        std::fs::write(&target_file, b"hello").unwrap();

        // Pre-stamp `last_pass_unix_ms` to now so `spawn_post_merge_refresh` is debounced,
        // ensuring only the synchronous post-merge identity capture records `id` (kills U2).
        let sc = legion_tools::fav_identity::IdentitySidecar {
            last_pass_unix_ms: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            ),
            ..Default::default()
        };
        legion_tools::fav_identity::save_sidecar(&paths, &sc).unwrap();

        let path_str = target_file.to_string_lossy().into_owned();
        let id = favorite_id("tower", &path_str);
        let mut favs = FavoritesFile::default();
        favs.entries.insert(
            id.clone(),
            FavoriteRecord {
                machine: "tower".to_owned(),
                path: path_str,
                kind: legion_tools::fav::FavoriteKind::File,
                label: None,
                pinned: false,
                added_at: "2026-11-24T10:00:00.000Z".to_owned(),
                added_by: "owner".to_owned(),
                updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                updated_on: "pi".to_owned(),
                label_updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                label_updated_on: "pi".to_owned(),
                pinned_updated_at: "2026-11-24T10:00:00.000Z".to_owned(),
                pinned_updated_on: "pi".to_owned(),
            },
        );
        let content = favs.to_toml_string();

        let fleet = Fleet::new(&paths);
        let mut reg = Registry::new();
        register(&mut reg, fleet);
        let node = Node::new(paths.clone(), reg);

        node.call(Call::new(
            Door::Cli,
            "config.write",
            json!({
                "document": "favorites.toml",
                "content": content,
            }),
        ))
        .await
        .unwrap();

        let after = legion_tools::fav_identity::load_sidecar(&paths);
        assert!(
            after.entries.contains_key(&id),
            "favorites.toml merge must synchronously record identity for newly synced local entries"
        );
    }
}
